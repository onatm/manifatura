//! The loop (pi's structure): stream, run tools, repeat. Every decision is a hook's; see
//! [`hook`](crate::hook) for the points and what each returns.

use std::panic::AssertUnwindSafe;
use std::sync::Arc;

use futures_util::{FutureExt, StreamExt};
use serde_json::Value;
use tokio::sync::oneshot;

use crate::compact::{CompactCx, CompactPlan, CompactReport, Compactor};
use crate::context::Live;
use crate::event::{Event, Outcome};
use crate::hook::{self, CompactDecision, Next, Recover, ToolDecision};
use crate::hooks::HookCx;
use crate::provider::Abort;
use crate::record::{Entry, Record, StoreError, new_id};
use crate::runtime::{Error, Queued, Reply, Runtime, Shared, Source};
use crate::tool::{Tool, ToolCx, ToolFailure, ToolOutcome, ToolResult, Writes};
use crate::types::{
    Content, ErrorKind, Message, ModelCall, ModelRequest, ProviderError, Response, Role,
    StopReason, StreamEvent, Timing, ToolCall, ToolSpec, Usage,
};

pub(crate) struct TurnJob {
    pub id: String,
    pub input: String,
    pub abort: Abort,
    /// For a child's turn: aborting this aborts the turn.
    pub link: Option<Abort>,
    pub done: oneshot::Sender<Result<Reply, Error>>,
}

/// Why a turn stopped early.
enum Stop {
    Failed(Error),
    Aborted,
}

impl Stop {
    fn failed(reason: impl Into<String>) -> Self {
        Stop::Failed(Error::Failed(reason.into()))
    }
}

impl From<StoreError> for Stop {
    fn from(e: StoreError) -> Self {
        Stop::Failed(Error::Store(e))
    }
}

impl From<Error> for Stop {
    fn from(e: Error) -> Self {
        match e {
            Error::Aborted => Stop::Aborted,
            e => Stop::Failed(e),
        }
    }
}

pub(crate) async fn run(
    shared: &Arc<Shared>,
    live: &mut Live,
    job: &TurnJob,
) -> Result<Reply, Error> {
    let turn = job.id.as_str();
    let cx = shared.cx(live, Some(turn), None, &job.abort);
    shared
        .emit(&cx, Event::TurnStarted { turn: turn.into() })
        .await;
    let mut usage = Usage::default();
    let (outcome, error, last) = match body(shared, live, job, &mut usage).await {
        Ok(last) => (Outcome::Completed, None, last),
        Err(Stop::Failed(e)) => (Outcome::Failed, Some(e), None),
        // A hook that failed the turn and aborted it, to stop a running call, gave a reason:
        // the turn fails with it rather than ending as aborted.
        Err(Stop::Aborted) => match shared.ops.lock().unwrap().fail.take() {
            Some(reason) => (Outcome::Failed, Some(Error::Failed(reason)), None),
            None => (Outcome::Aborted, None, None),
        },
    };
    let cx = shared.cx(live, Some(turn), None, &job.abort);
    shared
        .emit(
            &cx,
            Event::TurnCompleted {
                turn: turn.into(),
                outcome,
                error: error.as_ref().map(Error::reason),
                usage: usage.clone(),
            },
        )
        .await;
    match (outcome, error) {
        (_, Some(e)) => Err(e),
        (Outcome::Aborted, None) => Err(Error::Aborted),
        _ => Ok(Reply {
            turn: turn.into(),
            text: last.as_ref().map(Message::text).unwrap_or_default(),
            message: last,
            usage,
        }),
    }
}

async fn body(
    shared: &Arc<Shared>,
    live: &mut Live,
    job: &TurnJob,
    usage: &mut Usage,
) -> Result<Option<Message>, Stop> {
    let turn = job.id.as_str();
    let abort = &job.abort;
    let agent = &shared.agent;

    // Calls an earlier turn or process left without a result get one first, so the context
    // stays a valid conversation.
    answer_unfinished(shared, live, turn, abort).await?;

    let prompt = Queued {
        id: job.id.clone(),
        text: job.input.clone(),
        source: Source::Prompt,
    };
    if record_input(shared, live, turn, abort, vec![prompt])
        .await?
        .is_empty()
    {
        return Ok(None);
    }
    let cx = shared.cx(live, Some(turn), None, abort);
    shared.hooks.run(hook::TurnStart, &cx).await;

    // `step` numbers the turn's model calls for hooks; `since_input` counts them toward
    // `max_steps`, since the last message that resets it (`Source::resets_steps`).
    let mut step = 0;
    let mut since_input = 0;
    let mut failures = 0;
    loop {
        flush(shared, live, Some(turn), abort).await?;
        if abort.is_aborted() {
            return Err(Stop::Aborted);
        }
        let Some(model) = shared.model(live) else {
            return Err(Stop::failed(
                "no model configured: use Agent::model or RuntimeBuilder::model",
            ));
        };
        if let Some(max) = agent.max_steps
            && since_input >= max
        {
            return Err(Stop::failed(format!(
                "stopped after {max} model calls without finishing"
            )));
        }
        step += 1;
        since_input += 1;

        let cx = shared.cx(live, Some(turn), Some(step), abort);
        let s = shared
            .hooks
            .run(
                hook::Step {
                    instructions: agent.instructions.clone(),
                    tools: agent.tools.clone(),
                },
                &cx,
            )
            .await;
        // Notes and state a `Step` hook wrote reach this step's request.
        flush(shared, live, Some(turn), abort).await?;
        let mut cx = shared.cx(live, Some(turn), Some(step), abort);
        cx.tools = Arc::from(s.tools.as_slice());
        let specs: Vec<ToolSpec> = s
            .tools
            .iter()
            .filter(|t| !t.is_deferred())
            .map(|t| t.spec().clone())
            .collect();
        let context = shared
            .hooks
            .run(
                hook::Context {
                    messages: live.request_messages(agent.reasoning),
                },
                &cx,
            )
            .await;
        let mut request = ModelRequest::new(model, context.messages)
            .system(s.instructions.clone())
            .tools(specs);
        request.max_tokens = agent.max_tokens;
        request.reasoning = live.reasoning.unwrap_or(agent.reasoning);
        let mut request = shared
            .hooks
            .run(hook::Request { request }, &cx)
            .await
            .request;
        for_model(&mut request.messages, &request.model);
        let model = request.model.clone();
        let window = shared.window(&request.model);
        // Measured once: the estimate after the response needs it only if the provider
        // reports no usage.
        let prompt = shared.prompt_tokens(&request.system, &request.tools);
        live.prompt = Some(prompt);
        shared
            .emit(
                &cx,
                Event::StepStarted {
                    turn: turn.into(),
                    step,
                    context_tokens: live.estimate(shared.estimator(), prompt),
                    context_window: window,
                },
            )
            .await;

        let Some((mut resp, timing)) = stream(shared, &cx, turn, request, abort).await else {
            return Err(Stop::Aborted);
        };
        stamp_origin(&mut resp.message, &model);
        *usage += resp.usage.clone();
        // A reply cut off in the middle of a tool call failed: its calls are incomplete.
        if resp.stop == StopReason::Length && !resp.message.tool_calls().is_empty() {
            resp.stop = StopReason::Error(ProviderError::new(
                ErrorKind::OutputLimit,
                "the reply reached the output token limit in the middle of a tool call",
            ));
        }
        match &resp.stop {
            StopReason::Error(e) => {
                failures += 1;
                // What a failed call used still counts toward the session's spend.
                if resp.usage != Usage::default() {
                    let call = ModelCall {
                        model: model.clone(),
                        usage: resp.usage.clone(),
                        timing,
                    };
                    append(shared, live, vec![Record::ModelCall { call }]).await?;
                }
                let r = shared
                    .hooks
                    .run(
                        hook::ModelError {
                            error: e.clone(),
                            attempt: failures,
                        },
                        &cx,
                    )
                    .await;
                // A retry is a model call like any other, so `max_steps`, when set, bounds a
                // hook that always retries; at the limit the turn fails with the model's error.
                if r == Recover::Retry && agent.max_steps.is_none_or(|max| since_input < max) {
                    // Hooks see the retried step's number again; compaction a hook asked for
                    // runs first.
                    step -= 1;
                    continue;
                }
                return Err(Stop::Failed(Error::Model(e.clone())));
            }
            StopReason::Aborted => {
                let text: Vec<Content> = resp
                    .message
                    .content
                    .into_iter()
                    .filter(|c| matches!(c, Content::Text { .. }))
                    .collect();
                let mut records = Vec::new();
                if !text.is_empty() {
                    let message = Message::new(Role::Assistant, text);
                    records.push(Record::Message { message });
                }
                // What a stopped call used still counts toward the session's spend.
                if resp.usage != Usage::default() {
                    records.push(Record::ModelCall {
                        call: ModelCall {
                            model: model.clone(),
                            usage: resp.usage,
                            timing,
                        },
                    });
                }
                if !records.is_empty() {
                    append(shared, live, records).await?;
                }
                return Err(Stop::Aborted);
            }
            _ => {}
        }

        let resp = shared
            .hooks
            .run(
                hook::Response {
                    message: resp.message,
                    usage: resp.usage,
                    stop: resp.stop,
                },
                &cx,
            )
            .await;
        let message = resp.message;
        // Kept beside the reply, so the context's size and what the call used survive a reopen.
        let call = ModelCall {
            model: model.clone(),
            usage: resp.usage.clone(),
            timing,
        };
        let records = vec![
            Record::Message {
                message: message.clone(),
            },
            Record::ModelCall { call: call.clone() },
        ];
        append(shared, live, records).await?;
        shared
            .emit(
                &cx,
                Event::MessageAppended {
                    turn: turn.into(),
                    message: message.clone(),
                    call: Some(call),
                },
            )
            .await;
        shared
            .hooks
            .run(
                hook::StepEnd {
                    usage: resp.usage,
                    context_tokens: live.estimate(shared.estimator(), prompt),
                    context_window: window,
                },
                &cx,
            )
            .await;

        let calls = message.tool_calls();
        let finished = if calls.is_empty() {
            true
        } else {
            let batch = run_tools(shared, live, &cx, turn, &calls, &s.tools).await;
            let terminate = batch.terminate;
            commit(shared, live, &cx, turn, batch).await?;
            terminate
        };
        if !finished {
            let steered = std::mem::take(&mut shared.queue.lock().unwrap().steer);
            let recorded = record_input(shared, live, turn, abort, steered).await?;
            if recorded.iter().any(|s| s.resets_steps()) {
                since_input = 0;
            }
            continue;
        }

        let tools = cx.tools.clone();
        let mut cx = shared.cx(live, Some(turn), Some(step), abort);
        cx.tools = tools;
        let next = shared
            .hooks
            .run(
                hook::TurnEnd {
                    message: message.clone(),
                    usage: usage.clone(),
                },
                &cx,
            )
            .await;
        let mut more = match next {
            Next::Continue(text) => vec![Queued {
                id: new_id(),
                text,
                source: Source::Continuation,
            }],
            Next::Done => Vec::new(),
        };
        loop {
            {
                let mut queue = shared.queue.lock().unwrap();
                more.append(&mut queue.steer);
                // Stop accepting steers in the same breath as finding none: one that arrives
                // after this is refused, so its sender can start a new turn instead.
                if more.is_empty() {
                    queue.running = None;
                }
            }
            if more.is_empty() {
                flush(shared, live, Some(turn), abort).await?;
                return Ok(Some(message));
            }
            let recorded =
                record_input(shared, live, turn, abort, std::mem::take(&mut more)).await?;
            if recorded.iter().any(|s| s.resets_steps()) {
                since_input = 0;
            }
            // Every one dropped by an `Input` hook: end, unless a steer arrived meanwhile.
            if !recorded.is_empty() {
                break;
            }
        }
    }
}

/// Runs the `Input` hooks on each message in order, and records each one they keep, after
/// what its hooks wrote. Returns where each recorded message came from.
async fn record_input(
    shared: &Arc<Shared>,
    live: &mut Live,
    turn: &str,
    abort: &Abort,
    inputs: Vec<Queued>,
) -> Result<Vec<Source>, Stop> {
    let mut recorded = Vec::new();
    for input in inputs {
        let cx = shared.cx(live, Some(turn), None, abort);
        let kept = shared
            .hooks
            .run(hook::Input { text: input.text }, &cx)
            .await;
        flush(shared, live, Some(turn), abort).await?;
        if let Some(kept) = kept {
            push_user(shared, live, vec![kept.text]).await?;
            recorded.push(input.source);
        }
    }
    Ok(recorded)
}

/// Streams one model call, forwarding deltas. `None` means the turn was aborted before the
/// provider returned a response.
/// Keeps provider state only where `model` wrote it: other models get a thinking block's
/// readable text, and a block with neither is left out.
fn for_model(messages: &mut [Message], model: &str) {
    for m in messages {
        m.content.retain_mut(|c| match c {
            Content::Thinking { text, native } => {
                if native
                    .as_ref()
                    .is_some_and(|n| n.origin.as_deref() != Some(model))
                {
                    *native = None;
                }
                !text.is_empty() || native.is_some()
            }
            _ => true,
        });
    }
}

/// Records `model` as the origin of the provider state in a reply.
fn stamp_origin(message: &mut Message, model: &str) {
    for c in &mut message.content {
        if let Content::Thinking {
            native: Some(n), ..
        } = c
            && n.origin.is_none()
        {
            n.origin = Some(model.to_string());
        }
    }
}

async fn stream(
    shared: &Shared,
    cx: &HookCx,
    turn: &str,
    req: ModelRequest,
    abort: &Abort,
) -> Option<(Response, Timing)> {
    // A level the model does not take fails here rather than at the provider.
    if let Some(info) = shared.rt.provider.model_info(&req.model)
        && let Err(e) = info.check(req.reasoning)
    {
        return Some((Response::failed(e), Timing::default()));
    }
    let sent = std::time::Instant::now();
    let ms = |at: std::time::Instant| at.duration_since(sent).as_millis() as u64;
    let mut first_token_ms = None;
    let mut stream = shared.rt.provider.stream(req, abort.clone());
    loop {
        let ev = tokio::select! {
            ev = stream.next() => ev,
            _ = abort.aborted() => return None,
        };
        if matches!(
            ev,
            Some(
                StreamEvent::TextDelta(_)
                    | StreamEvent::ReasoningDelta(_)
                    | StreamEvent::ToolCallStarted { .. }
            )
        ) {
            first_token_ms.get_or_insert_with(|| ms(std::time::Instant::now()));
        }
        let event = match ev {
            None => {
                return Some((
                    Response::error(
                        crate::types::ErrorKind::Other,
                        "provider stream ended without a final response",
                    ),
                    Timing::default(),
                ));
            }
            Some(StreamEvent::Done(r)) => {
                let timing = Timing {
                    first_token_ms,
                    total_ms: ms(std::time::Instant::now()),
                };
                return Some((r, timing));
            }
            Some(StreamEvent::MessageStarted { phase }) => Event::MessageStarted {
                turn: turn.into(),
                phase,
            },
            Some(StreamEvent::TextDelta(text)) => Event::TextDelta {
                turn: turn.into(),
                text,
            },
            Some(StreamEvent::ReasoningDelta(text)) => Event::ReasoningDelta {
                turn: turn.into(),
                text,
            },
            Some(StreamEvent::ToolCallStarted { .. }) => continue,
        };
        shared.emit(cx, event).await;
    }
}

type StateWrites = Vec<(String, Value)>;

/// What one call wrote through its [`ToolCx`]: state, then custom records.
#[derive(Default)]
struct CallWrites {
    state: StateWrites,
    custom: StateWrites,
}

struct Batch {
    /// One result per call, in call order.
    results: Vec<Content>,
    writes: StateWrites,
    custom: StateWrites,
    terminate: bool,
}

enum Plan {
    Done(ToolCall, ToolOutcome),
    Run(ToolCall, Tool),
}

/// Runs the `ToolCall` hooks in call order, then the calls still to run (in parallel, except
/// sequential tools), each followed by its `ToolResult` hooks.
async fn run_tools(
    shared: &Arc<Shared>,
    live: &Live,
    cx: &HookCx,
    turn: &str,
    calls: &[ToolCall],
    tools: &[Tool],
) -> Batch {
    let mut plans = Vec::with_capacity(calls.len());
    for call in calls {
        let e = hook::ToolCall {
            call: call.clone(),
            tool: tools.iter().find(|t| t.name() == call.name).cloned(),
        };
        let plan = match shared.hooks.run(e, cx).await {
            ToolDecision::Run(e) => {
                let mut c = e.call;
                c.id = call.id.clone();
                resolve(c, tools)
            }
            ToolDecision::Deny(reason) => {
                Plan::Done(call.clone(), Err(ToolFailure::Denied { reason }))
            }
            ToolDecision::Result(r) => Plan::Done(call.clone(), Ok(r)),
        };
        plans.push(plan);
    }

    let mut done: Vec<Option<(ToolResult, CallWrites)>> = (0..calls.len()).map(|_| None).collect();
    let mut group = Vec::new();
    for (i, p) in plans.iter().enumerate() {
        match p {
            Plan::Done(call, r) => {
                let r = finish(shared, cx, turn, call, r.clone(), 0).await;
                done[i] = Some((r, CallWrites::default()));
            }
            Plan::Run(call, tool) => {
                let fut = run_one(shared, live, cx, turn, i, call, tool);
                if tool.is_sequential() {
                    for (j, r, w) in futures_util::future::join_all(group.drain(..)).await {
                        done[j] = Some((r, w));
                    }
                    let (j, r, w) = fut.await;
                    done[j] = Some((r, w));
                } else {
                    group.push(fut);
                }
            }
        }
    }
    for (j, r, w) in futures_util::future::join_all(group).await {
        done[j] = Some((r, w));
    }

    let mut batch = Batch {
        results: Vec::with_capacity(calls.len()),
        writes: Vec::new(),
        custom: Vec::new(),
        terminate: false,
    };
    for (call, d) in calls.iter().zip(done) {
        let (r, w) = d.expect("every planned call has a result");
        batch.terminate |= r.terminate;
        batch.writes.extend(w.state);
        batch.custom.extend(w.custom);
        batch.results.push(Content::ToolResult {
            call_id: call.id.clone(),
            output: r.output,
            is_error: r.is_error,
        });
    }
    batch
}

/// The tool a call names (deferred tools included), and a JSON object input.
fn resolve(call: ToolCall, tools: &[Tool]) -> Plan {
    let Some(tool) = tools.iter().find(|t| t.name() == call.name) else {
        let known = tools.iter().map(|t| t.name().to_string()).collect();
        return Plan::Done(call, Err(ToolFailure::Unknown { known }));
    };
    if !call.input.is_object() {
        return Plan::Done(call, Err(ToolFailure::InvalidInput { error: None }));
    }
    Plan::Run(call, tool.clone())
}

async fn run_one(
    shared: &Arc<Shared>,
    live: &Live,
    cx: &HookCx,
    turn: &str,
    i: usize,
    call: &ToolCall,
    tool: &Tool,
) -> (usize, ToolResult, CallWrites) {
    let writes: Writes = Arc::default();
    let custom: Writes = Arc::default();
    let waited: Arc<std::sync::atomic::AtomicU64> = Arc::default();
    let tcx = ToolCx {
        call_id: call.id.clone(),
        session: shared.id.clone(),
        abort: cx.abort.clone(),
        state: live.state.clone(),
        writes: writes.clone(),
        custom: custom.clone(),
        env: shared.env().clone(),
        runtime: Runtime::from_inner(shared.rt.clone()),
        agent: shared.agent.clone(),
        lineage: shared.lineage().cloned(),
        turn: Some(turn.to_string()),
        hooks: Some(cx.clone()),
        waited: waited.clone(),
        log: {
            let events = shared.events.clone();
            let (turn, call_id) = (turn.to_string(), call.id.clone());
            Arc::new(move |text| {
                let _ = events.send(Event::ActionLog {
                    turn: turn.clone(),
                    call_id: call_id.clone(),
                    text,
                });
            })
        },
    };
    shared
        .emit(
            cx,
            Event::ActionStarted {
                turn: turn.into(),
                call_id: call.id.clone(),
                name: call.name.clone(),
                input: call.input.clone(),
            },
        )
        .await;
    let started = std::time::Instant::now();
    let abort = cx.abort.clone();
    let grace = shared.agent.abort_grace;
    let r = tokio::select! {
        r = AssertUnwindSafe(tool.call(call.input.clone(), tcx)).catch_unwind() => {
            r.unwrap_or_else(|payload| {
                Err(ToolFailure::Panicked {
                    message: crate::hooks::panic_message(payload.as_ref()),
                })
            })
        }
        // With a grace period set, a tool that doesn't stop when the turn is aborted doesn't
        // hold the turn.
        _ = async {
            match grace {
                Some(grace) => {
                    abort.aborted().await;
                    tokio::time::sleep(grace).await;
                }
                None => std::future::pending().await,
            }
        } => Err(ToolFailure::Interrupted),
    };
    // How long it ran: not the time its hooks took to answer, such as a person approving.
    let ran_ms = (started.elapsed().as_millis() as u64)
        .saturating_sub(waited.load(std::sync::atomic::Ordering::Relaxed));
    // Reported as the call ends, so a UI has them with its result; saved with the batch.
    let custom = std::mem::take(&mut *custom.lock().unwrap());
    emit_custom(shared, cx, turn, custom.clone()).await;
    let r = finish(shared, cx, turn, call, r, ran_ms).await;
    let w = CallWrites {
        state: std::mem::take(&mut *writes.lock().unwrap()),
        custom,
    };
    (i, r, w)
}

/// Runs the `ToolResult` hooks for one call and reports what the model will read. A failure
/// no hook answered is an error result with no text.
async fn finish(
    shared: &Shared,
    cx: &HookCx,
    turn: &str,
    call: &ToolCall,
    result: ToolOutcome,
    ran_ms: u64,
) -> ToolResult {
    let e = hook::ToolResult {
        call: call.clone(),
        result,
    };
    let r = shared
        .hooks
        .run(e, cx)
        .await
        .result
        .unwrap_or_else(|_| ToolResult::error(""));
    shared
        .emit(
            cx,
            Event::ActionResult {
                turn: turn.into(),
                call_id: call.id.clone(),
                name: call.name.clone(),
                output: r.output.clone(),
                is_error: r.is_error,
                duration_ms: ran_ms,
            },
        )
        .await;
    r
}

/// Gives every call the context ends with and no result an [`ToolFailure::Interrupted`]
/// outcome, through the `ToolResult` hooks, and records the results as one batch.
async fn answer_unfinished(
    shared: &Arc<Shared>,
    live: &mut Live,
    turn: &str,
    abort: &Abort,
) -> Result<(), Stop> {
    let calls = live.unanswered();
    if calls.is_empty() {
        return Ok(());
    }
    let cx = shared.cx(live, Some(turn), None, abort);
    let mut results = Vec::with_capacity(calls.len());
    for call in &calls {
        let r = finish(shared, &cx, turn, call, Err(ToolFailure::Interrupted), 0).await;
        results.push(Content::ToolResult {
            call_id: call.id.clone(),
            output: r.output,
            is_error: r.is_error,
        });
    }
    let batch = Batch {
        results,
        writes: Vec::new(),
        custom: Vec::new(),
        terminate: false,
    };
    commit(shared, live, &cx, turn, batch).await?;
    Ok(())
}

/// Records a finished tool batch with its state writes.
async fn commit(
    shared: &Shared,
    live: &mut Live,
    cx: &HookCx,
    turn: &str,
    batch: Batch,
) -> Result<(), StoreError> {
    let Batch {
        results,
        writes,
        custom,
        ..
    } = batch;
    let message = Message::new(Role::Tool, results);
    let mut records = vec![Record::Message {
        message: message.clone(),
    }];
    records.extend(
        writes
            .into_iter()
            .map(|(key, value)| Record::State { key, value }),
    );
    records.extend(
        custom
            .iter()
            .cloned()
            .map(|(kind, data)| Record::Custom { kind, data }),
    );
    append(shared, live, records).await?;
    shared
        .emit(
            cx,
            Event::MessageAppended {
                turn: turn.into(),
                message,
                call: None,
            },
        )
        .await;
    Ok(())
}

/// Emits [`Event::Custom`] for custom records.
async fn emit_custom(shared: &Shared, cx: &HookCx, turn: &str, custom: StateWrites) {
    for (kind, data) in custom {
        shared
            .emit(
                cx,
                Event::Custom {
                    turn: turn.into(),
                    kind,
                    data,
                },
            )
            .await;
    }
}

async fn push_user(shared: &Shared, live: &mut Live, texts: Vec<String>) -> Result<(), StoreError> {
    let records = texts
        .into_iter()
        .map(|t| Record::Message {
            message: Message::user(t),
        })
        .collect();
    append(shared, live, records).await
}

/// Appends records in order, chaining tree records onto the current leaf.
pub(crate) async fn append(
    shared: &Shared,
    live: &mut Live,
    records: Vec<Record>,
) -> Result<(), StoreError> {
    if records.is_empty() {
        return Ok(());
    }
    // Chained here, applied only once stored: the context never holds an entry the store may not.
    let mut leaf = live.leaf.clone();
    let mut entries = Vec::with_capacity(records.len());
    for r in records {
        let meta = r.is_meta();
        let e = Entry::new(if meta { None } else { leaf.clone() }, r);
        if !meta {
            leaf = Some(e.id.clone());
        }
        entries.push(e);
    }
    if let Err(e) = shared.store(&entries).await {
        // Some of the batch may be stored: the session reads the store again before its next job.
        shared.mark_stale();
        return Err(e);
    }
    for e in &entries {
        live.apply(e);
    }
    shared.publish_status(live);
    Ok(())
}

/// Applies what hooks asked for (state, custom records, notes) and runs a compaction one asked
/// for. Called only where no tool batch is open. Compactions asked for while compacting are
/// dropped.
pub(crate) async fn flush(
    shared: &Arc<Shared>,
    live: &mut Live,
    turn: Option<&str>,
    abort: &Abort,
) -> Result<(), Error> {
    for pass in 0..2 {
        let ops = std::mem::take(&mut *shared.ops.lock().unwrap());
        let mut records: Vec<Record> = ops
            .writes
            .into_iter()
            .map(|(key, value)| Record::State { key, value })
            .collect();
        records.extend(
            ops.custom
                .iter()
                .cloned()
                .map(|(kind, data)| Record::Custom { kind, data }),
        );
        records.extend(ops.notes.into_iter().map(|t| Record::Message {
            message: Message::system_note(t),
        }));
        append(shared, live, records).await?;
        if !ops.custom.is_empty() {
            let cx = shared.cx(live, turn, None, abort);
            emit_custom(shared, &cx, turn.unwrap_or_default(), ops.custom).await;
        }
        if let Some(reason) = ops.fail
            && turn.is_some()
        {
            return Err(Error::Failed(reason));
        }
        match ops.compact {
            Some((compactor, focus)) if pass == 0 => {
                compact(shared, live, compactor, focus, turn, abort).await?;
            }
            _ => break,
        }
    }
    Ok(())
}

/// Summarises the context before the recent window: plans the cut, runs `BeforeCompact`, asks
/// the compactor (unless a hook gave a summary), records the compaction and runs `Compacted`.
pub(crate) async fn compact(
    shared: &Arc<Shared>,
    live: &mut Live,
    compactor: Arc<dyn Compactor>,
    focus: Option<String>,
    turn: Option<&str>,
    abort: &Abort,
) -> Result<CompactReport, Error> {
    let Some(model) = shared.model(live) else {
        return Err(Error::Failed("no model configured".into()));
    };
    let system = shared.agent.instructions.clone();
    let prompt = shared.prompt_tokens(&system, &[]);
    let tokens_before = live.estimate(shared.estimator(), prompt);
    let mut report = CompactReport {
        summarized: false,
        tokens_before,
        tokens_after: tokens_before,
    };
    let keep = compactor
        .keep_recent_tokens()
        .min(live.messages_tokens(shared.estimator()) / 4);
    let Some(cut) = live.cut_point(shared.estimator(), keep) else {
        return Ok(report);
    };
    let plan = CompactPlan {
        messages: live.messages[..cut].to_vec(),
        previous_summary: live.summary.clone(),
        first_kept: live.ids[cut].clone(),
        tokens_before,
        focus,
    };
    let cx = shared.cx(live, turn, None, abort);
    let first_kept = plan.first_kept.clone();
    let (first_kept, summary) = match shared.hooks.run(hook::BeforeCompact { plan }, &cx).await {
        CompactDecision::Cancel => return Ok(report),
        CompactDecision::Summary(s) => (first_kept, s),
        CompactDecision::Proceed(e) => {
            let plan = e.plan;
            if !live
                .ids
                .iter()
                .any(|id| !id.is_empty() && *id == plan.first_kept)
            {
                return Err(Error::Failed(format!(
                    "compaction: no message {} in the context",
                    plan.first_kept
                )));
            }
            let ccx = CompactCx {
                provider: shared.rt.provider.clone(),
                model,
                abort: abort.clone(),
            };
            let summary = compactor
                .summarize(&plan, &ccx)
                .await
                .map_err(|e| Error::Failed(format!("compaction failed: {e}")))?;
            (plan.first_kept, summary)
        }
    };
    append(
        shared,
        live,
        vec![Record::Compaction {
            summary: summary.clone(),
            first_kept: first_kept.clone(),
            tokens_before,
            details: None,
        }],
    )
    .await?;
    report.summarized = true;
    report.tokens_after = live.estimate(shared.estimator(), prompt);
    let cx = shared.cx(live, turn, None, abort);
    shared
        .hooks
        .run(
            hook::Compacted {
                summary,
                first_kept,
                tokens_before,
                tokens_after: report.tokens_after,
            },
            &cx,
        )
        .await;
    shared
        .emit(
            &cx,
            Event::Compacted {
                turn: turn.unwrap_or_default().into(),
                tokens_before,
                tokens_after: report.tokens_after,
            },
        )
        .await;
    Ok(report)
}
