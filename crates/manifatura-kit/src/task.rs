//! The [`TASK_TOOL`] tool: hands a self-contained task to another agent, a subagent, and returns
//! its report.
//!
//! A subagent can do anything its agent's tools allow: explore and report, or carry out one part
//! of a larger change. Each call opens a child session ([`ToolCx::child`]) in the same runtime and
//! store, sends the task as its first prompt and waits for the reply; several calls in one batch
//! run in parallel unless the tool is [`sequential`](Task::sequential). The child starts with
//! none of the parent's conversation, so whatever it reads and searches stays out of the parent's
//! context: only its final reply comes back, as the tool's result. Aborting the parent's turn
//! aborts the child.
//!
//! A [`Subagent`] is an agent of its own ([`Subagent::new`]), one built from the calling
//! session's agent when the task starts ([`Subagent::shaped`]: its hooks and current tools,
//! with instructions of its own and fewer tools), or a fork, the calling session's own agent
//! ([`Subagent::like_parent`]): the same instructions, tools and hooks, with a
//! [`brief`](Subagent::brief) before the task saying what its role is. A fork sends the same
//! system prompt and tool declarations, so a provider that caches processed prompts reuses
//! the parent's for it; a child with a prompt or tools of its own does not. A subagent can also
//! be written as Markdown ([`agents::Definition`](crate::agents::Definition)).
//!
//! ```no_run
//! # fn demo(mut tools: Vec<manifatura_core::Tool>) {
//! use manifatura_core::Agent;
//! use manifatura_kit::context::SystemPrompt;
//! use manifatura_kit::task::{Subagent, Task};
//!
//! let explore = Subagent::like_parent(
//!     "explore",
//!     "Answers one question about the code by searching and reading it.",
//! )
//! .brief("You are exploring the code for another agent. Report what you found, with path:line.");
//! // The task tool joins the others, so the prompt carries its guideline.
//! tools.push(Task::new([explore]).tool());
//! let instructions = SystemPrompt::new("You are a coding agent.").tools(&tools).build();
//! let agent = Agent::new(instructions).tools(tools);
//! # }
//! ```
//!
//! A child's tool calls go through its agent's hooks, so approvals ask as they do for the parent;
//! "always" answers are shared both ways ([`Task::share_state`]). Each call appears in the
//! parent's events as an `action.log` line, and [`Task::on_event`] sees every child event.
//! Subagents nest only as deep as [`Task::max_depth`], one level by default: a child's depth is
//! in its [`Lineage`](manifatura_core::Lineage).

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use manifatura_core::{
    Abort, Agent, Effort, Entry, Error, Event, Hooks, Message, Record, Role, Session, SessionId,
    SessionStatus, Tool, ToolChoice, ToolCx, ToolHandler, ToolOutcome, ToolResult, ToolSpec, hook,
    new_id,
};
use serde_json::{Value, json};

use crate::agents::{Definition, keep_tools};

/// The name of the tool that starts a subagent.
pub const TASK_TOOL: &str = "task";

/// The kind of the custom record that opens every child session the task tool starts: the
/// parent's id, the task call's id and the subagent's name.
pub const CUSTOM_KIND: &str = "subagent";

/// The most model calls a subagent makes when it sets no limit of its own: enough for a
/// thorough search or a focused change, and a bound on a child that loses its way.
pub const DEFAULT_MAX_STEPS: usize = 50;

/// The default limit for a subagent's report, in bytes.
pub const DEFAULT_MAX_RESULT_BYTES: usize = 16 * 1024;

/// Builds a child's agent from its parent's, as the parent session runs it when the task starts.
type Shape = Arc<dyn Fn(Agent) -> Result<Agent, String> + Send + Sync>;

/// Where a child's agent comes from.
#[derive(Clone)]
enum Source {
    /// The calling session's own agent.
    Parent,
    /// An agent of its own.
    Own(Agent),
    /// Built from the calling session's agent when the task starts.
    Shaped(Shape),
}

impl std::fmt::Debug for Source {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Source::Parent => f.write_str("Parent"),
            Source::Own(agent) => f.debug_tuple("Own").field(agent).finish(),
            Source::Shaped(_) => f.write_str("Shaped"),
        }
    }
}

/// An agent offered through the [`TASK_TOOL`] tool.
#[derive(Clone, Debug)]
pub struct Subagent {
    name: String,
    description: String,
    agent: Source,
    brief: Option<String>,
    max_steps: Option<usize>,
    model: Option<String>,
    effort: Option<Effort>,
}

impl Subagent {
    /// A subagent that runs `agent`, whose instructions say what it does. It is recorded under
    /// `name`.
    pub fn new(name: impl Into<String>, description: impl Into<String>, agent: Agent) -> Self {
        Self {
            agent: Source::Own(agent),
            ..Self::like_parent(name, description)
        }
    }

    /// A subagent whose agent `shape` builds from the calling session's agent when the task
    /// starts: that agent's tools as they are then (servers connected since included), its
    /// hooks, and the session's model and effort. `shape` gives it instructions of its own,
    /// fewer tools, and so on; an error stops the task with that message.
    pub fn shaped(
        name: impl Into<String>,
        description: impl Into<String>,
        shape: impl Fn(Agent) -> Result<Agent, String> + Send + Sync + 'static,
    ) -> Self {
        Self {
            agent: Source::Shaped(Arc::new(shape)),
            ..Self::like_parent(name, description)
        }
    }

    /// The same subagent built by `shape` instead, as [`shaped`](Self::shaped) describes: for a
    /// host that builds a definition's agent itself, keeping the definition's other settings.
    pub fn shape(
        mut self,
        shape: impl Fn(Agent) -> Result<Agent, String> + Send + Sync + 'static,
    ) -> Self {
        self.agent = Source::Shaped(Arc::new(shape));
        self
    }

    /// A subagent that runs the calling session's own agent: its instructions, tools, model
    /// settings and hooks. Give it a [`brief`](Self::brief) saying what its role is.
    pub fn like_parent(name: impl Into<String>, description: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            description: description.into(),
            agent: Source::Parent,
            brief: None,
            max_steps: None,
            model: None,
            effort: None,
        }
    }

    /// The model the child runs on. Unset, a child like its parent runs on the model its
    /// parent session uses now.
    pub fn model(mut self, model: impl Into<String>) -> Self {
        self.model = Some(model.into());
        self
    }

    /// The reasoning effort the child runs at. Unset, a child like its parent reasons as its
    /// parent session does now.
    pub fn effort(mut self, effort: Effort) -> Self {
        self.effort = Some(effort);
        self
    }

    /// Text sent before the task in the child's first prompt: its role, how to work, what to
    /// report.
    pub fn brief(mut self, text: impl Into<String>) -> Self {
        let text = text.into();
        self.brief = (!text.trim().is_empty()).then(|| text.trim().to_string());
        self
    }

    /// The most model calls the child makes (default [`DEFAULT_MAX_STEPS`], or
    /// [`Task::default_max_steps`]; applied with [`MaxSteps`](crate::MaxSteps)), the last of them for its
    /// report: from halfway on, each request tells the child which step it is on, and on the
    /// last one it may not call tools ([`ToolChoice::Off`]) and is asked to write its reply
    /// from what it has found.
    pub fn max_steps(mut self, n: usize) -> Self {
        self.max_steps = Some(n.max(1));
        self
    }

    /// A subagent from a [`Definition`]. By default it is an agent of its own, built from the
    /// calling session's when the task starts: the body is its instructions, and it keeps only
    /// the tools its `tools` patterns name ([`tool_matches`](crate::tool_matches)), or all of them without `tools`.
    /// With `fork`, it runs the calling session's own agent, and the body becomes the brief.
    /// Its `max_steps`, `model` and `effort` apply either way. Its `rules` and
    /// `agents_md` are the host's to apply; a host that builds the instructions itself replaces
    /// this agent with [`shape`](Self::shape).
    pub fn from_definition(def: Definition) -> Self {
        let mut sub = match def.fork {
            true => Self::like_parent(def.name, def.description).brief(def.body),
            false => {
                let (body, tools) = (def.body, def.tools);
                Self::shaped(def.name, def.description, move |parent| {
                    Ok(keep_tools(parent, tools.as_deref()).with_instructions(body.clone()))
                })
            }
        };
        if let Some(n) = def.max_steps {
            sub = sub.max_steps(n);
        }
        sub.model = def.model;
        sub.effort = def.effort;
        sub
    }

    /// The same subagent with this model or effort, where they are given: for settings kept
    /// apart from the definition, such as an app's config.
    pub fn with(mut self, model: Option<String>, effort: Option<Effort>) -> Self {
        if model.is_some() {
            self.model = model;
        }
        if effort.is_some() {
            self.effort = effort;
        }
        self
    }

    /// The name the parent calls it by.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// What it is for, as the parent's tool description lists it.
    pub fn description(&self) -> &str {
        &self.description
    }
}

/// What a running child did, for [`Task::on_event`].
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Progress {
    /// The session that called the task tool.
    pub parent: SessionId,
    /// The id of the task tool call.
    pub call_id: String,
    /// The subagent's name.
    pub agent: String,
    /// The child session.
    pub child: SessionId,
    /// Status from the child session itself, including its resolved model and reasoning effort.
    pub status: SessionStatus,
    /// The child's event.
    pub event: Event,
}

type Observer = Arc<dyn Fn(&Progress) + Send + Sync>;

/// The subagents a session can start, and how; [`tool`](Self::tool) makes the task tool.
#[derive(Clone)]
pub struct Task {
    list: Vec<Subagent>,
    max_depth: usize,
    max_result_bytes: usize,
    share: Vec<String>,
    sequential: bool,
    observer: Option<Observer>,
    default_max_steps: usize,
}

impl std::fmt::Debug for Task {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Task")
            .field("list", &self.list)
            .field("max_depth", &self.max_depth)
            .field("max_result_bytes", &self.max_result_bytes)
            .field("share", &self.share)
            .field("sequential", &self.sequential)
            .finish_non_exhaustive()
    }
}

impl Task {
    /// These subagents, nesting one level deep and sharing approvals.
    pub fn new(list: impl IntoIterator<Item = Subagent>) -> Self {
        Self {
            list: list.into_iter().collect(),
            max_depth: 1,
            max_result_bytes: DEFAULT_MAX_RESULT_BYTES,
            share: vec![crate::approval_key("")],
            sequential: false,
            observer: None,
            default_max_steps: DEFAULT_MAX_STEPS,
        }
    }

    /// The most model calls of a subagent that sets no limit (default [`DEFAULT_MAX_STEPS`]).
    pub fn default_max_steps(mut self, n: usize) -> Self {
        self.default_max_steps = n.max(1);
        self
    }

    /// The subagents, in order.
    pub fn list(&self) -> &[Subagent] {
        &self.list
    }

    /// How deep subagents nest: at depth `n` a task call is refused. 1, the default, lets only
    /// top-level sessions start subagents.
    pub fn max_depth(mut self, n: usize) -> Self {
        self.max_depth = n;
        self
    }

    /// The longest report, in bytes; a longer one is cut, with a note.
    pub fn max_result_bytes(mut self, n: usize) -> Self {
        self.max_result_bytes = n;
        self
    }

    /// Session state keys starting with any of `prefixes` are copied into the child when it
    /// starts, and what it sets of them back into the parent when it ends. The default shares
    /// approvals (`approval.`), so "always" answers hold across the two.
    pub fn share_state<S: Into<String>>(mut self, prefixes: impl IntoIterator<Item = S>) -> Self {
        self.share = prefixes.into_iter().map(Into::into).collect();
        self
    }

    /// Task calls in one batch run one after another, not in parallel: for a provider that
    /// serves one request at a time.
    pub fn sequential(mut self) -> Self {
        self.sequential = true;
        self
    }

    /// Calls `f` with every event of every child, e.g. to show what a subagent is doing.
    pub fn on_event(mut self, f: impl Fn(&Progress) + Send + Sync + 'static) -> Self {
        self.observer = Some(Arc::new(f));
        self
    }

    /// The task tool.
    pub fn tool(&self) -> Tool {
        let mut description = String::from(
            "Hand a self-contained task to a subagent and get its report back. The subagent does \
             not see this conversation, so the prompt must say everything it needs: the goal, \
             what is already known, and what to report. Only its final reply comes back. The \
             report is the subagent's work, not the user's words.\n\nSubagents:",
        );
        for s in &self.list {
            description.push_str(&format!("\n- {}: {}", s.name, s.description));
        }
        let names: Vec<&str> = self.list.iter().map(|s| s.name.as_str()).collect();
        let spec = ToolSpec::new(
            TASK_TOOL,
            description,
            json!({
                "type": "object",
                "properties": {
                    "agent": { "type": "string", "enum": names, "description": "The subagent." },
                    "description": {
                        "type": "string",
                        "description": "The task in a few words, shown to the user."
                    },
                    "prompt": { "type": "string", "description": "The complete task." }
                },
                "required": ["agent", "prompt"]
            }),
        );
        let sequential = self.sequential;
        Tool::from_handler(spec, TaskCall(Arc::new(self.clone())))
            .with_sequential(sequential)
            .with_keep_results(true)
            .with_guideline(
                "Use `task` for a part of the work that stands on its own: answering a \
                 question that takes searching and reading many files, or carrying out a \
                 well-defined piece of a larger change. Several task calls in one reply run \
                 together, so give each its own part. Do small steps yourself. A report is \
                 evidence for your answer: keep the parts that decide your conclusion, such as \
                 a table of what was affected, counts, first-occurrence times, identifiers and \
                 links, instead of reducing them to a phrase like \"several services\".",
            )
    }
}

/// The session that started `entries`' session: from its [`Lineage`](manifatura_core::Lineage),
/// or, for a session written before sessions had one, from its [`CUSTOM_KIND`] record. `None`
/// for a top-level session.
pub fn parent(entries: &[Entry]) -> Option<SessionId> {
    if let Some(lineage) = manifatura_core::lineage(entries) {
        return Some(lineage.parent.clone());
    }
    entries.iter().find_map(|e| match &e.record {
        Record::Custom { kind, data } if kind == CUSTOM_KIND => {
            data["parent"].as_str().map(SessionId::from)
        }
        _ => None,
    })
}

struct TaskCall(Arc<Task>);

#[async_trait]
impl ToolHandler for TaskCall {
    async fn call(&self, input: Value, cx: ToolCx) -> ToolOutcome {
        Ok(self.run(input, cx).await)
    }
}

impl TaskCall {
    async fn run(&self, input: Value, cx: ToolCx) -> ToolResult {
        let Some(prompt) = input["prompt"].as_str().filter(|p| !p.trim().is_empty()) else {
            return ToolResult::error("missing `prompt`: the complete task");
        };
        let status = cx
            .runtime()
            .session(cx.agent(), cx.session_id().clone())
            .status();
        let origin = Caller {
            spawn: Spawn::Call(&cx),
            session: cx.session_id().clone(),
            depth: cx.lineage().map_or(0, |l| l.depth),
            agent: cx.agent().clone(),
            model: status.model,
            effort: status.reasoning,
            call_id: cx.call_id().to_string(),
            state: cx.state_map(),
            abort: cx.abort().clone(),
            log: &|line| cx.log(line),
        };
        let name = input["agent"].as_str().unwrap_or_default();
        let (result, writes) = self.0.start(name, prompt, origin).await;
        for (key, value) in writes {
            cx.set_state(key, value);
        }
        result
    }
}

/// Where a child is started from: a task call, or an app ([`Task::run`]).
struct Caller<'a> {
    spawn: Spawn<'a>,
    session: SessionId,
    /// How deep the caller's session is.
    depth: u32,
    agent: Agent,
    /// What the parent session runs on now.
    model: Option<String>,
    effort: Option<Effort>,
    call_id: String,
    state: BTreeMap<String, Value>,
    abort: Abort,
    log: &'a (dyn Fn(String) + Send + Sync),
}

/// What opens the child.
enum Spawn<'a> {
    Call(&'a ToolCx),
    App(&'a Session),
}

impl Task {
    /// Runs the subagent `agent` on `prompt` as a child of `parent`, as a task call would, for an
    /// app that starts one itself, such as a `/explore` command. The result is what the task
    /// call would return; the app decides how the parent learns of it (e.g. in its next
    /// prompt). `log` gets the lines a task call logs, and `abort` stops the child.
    ///
    /// `parent` must be idle: its state is read and written around the run.
    pub async fn run(
        &self,
        parent: &Session,
        agent: &str,
        prompt: &str,
        abort: &Abort,
        log: impl Fn(String) + Send + Sync,
    ) -> ToolResult {
        if parent.is_running() {
            return ToolResult::error("the parent session is running a turn");
        }
        let state = match parent.state_map().await {
            Ok(state) => state,
            Err(e) => return ToolResult::error(format!("could not read the parent session: {e}")),
        };
        let depth = match parent.lineage().await {
            Ok(lineage) => lineage.map_or(0, |l| l.depth),
            Err(e) => return ToolResult::error(format!("could not read the parent session: {e}")),
        };
        let origin = Caller {
            spawn: Spawn::App(parent),
            session: parent.id().clone(),
            depth,
            agent: parent.agent().clone(),
            model: parent.status().model,
            effort: parent.status().reasoning,
            call_id: format!("run-{}", &new_id()[..8]),
            state,
            abort: abort.clone(),
            log: &log,
        };
        let (result, writes) = self.start(agent, prompt, origin).await;
        for (key, value) in writes {
            if let Err(e) = parent.set_state(key, value).await {
                return ToolResult::error(format!("could not update the parent session: {e}"));
            }
        }
        result
    }

    /// Runs one child to its end: the result, and the shared state to write back to the parent.
    async fn start(
        &self,
        name: &str,
        prompt: &str,
        origin: Caller<'_>,
    ) -> (ToolResult, Vec<(String, Value)>) {
        let fail = |text: String| (ToolResult::error(text), Vec::new());
        if prompt.trim().is_empty() {
            return fail("missing `prompt`: the complete task".into());
        }
        let Some(sub) = self.list.iter().find(|s| s.name == name) else {
            let names: Vec<&str> = self.list.iter().map(|s| s.name.as_str()).collect();
            return fail(format!(
                "unknown subagent `{name}`; the subagents are: {}",
                names.join(", ")
            ));
        };
        if origin.depth as usize >= self.max_depth {
            return fail(
                "a subagent cannot start another subagent here; do this task yourself".into(),
            );
        }

        // A child like its parent, or built from it, runs on what its parent session runs on now.
        let parent_agent = || {
            let mut agent = origin.agent.clone();
            if let Some(model) = &origin.model {
                agent = agent.model(model.clone());
            }
            if let Some(effort) = origin.effort {
                agent = agent.reasoning(effort);
            }
            agent
        };
        let mut agent = match &sub.agent {
            Source::Own(agent) => agent.clone(),
            Source::Parent => parent_agent(),
            Source::Shaped(shape) => match shape(parent_agent()) {
                Ok(agent) => agent,
                Err(error) => return fail(format!("cannot start subagent `{name}`: {error}")),
            },
        };
        agent = agent.name(sub.name.clone());
        if let Some(model) = &sub.model {
            agent = agent.model(model.clone());
        }
        if let Some(effort) = sub.effort {
            agent = agent.reasoning(effort);
        }
        let steps = crate::MaxSteps::new(sub.max_steps.unwrap_or(self.default_max_steps));
        agent = agent.hooks(steps.hooks()).hooks(budget(steps));
        let parent = origin.session;
        let child = match origin.spawn {
            Spawn::Call(cx) => cx.child(&agent),
            Spawn::App(session) => match session.child(&agent).await {
                Ok(child) => child,
                Err(e) => return fail(format!("could not start subagent `{name}`: {e}")),
            },
        };
        let child_id = child.id().clone();

        let setup = async {
            child
                .append_custom(
                    CUSTOM_KIND,
                    json!({ "parent": parent.as_str(), "call_id": origin.call_id, "agent": sub.name }),
                )
                .await?;
            for (key, value) in &origin.state {
                if self.shares(key) {
                    child.set_state(key.clone(), value.clone()).await?;
                }
            }
            Ok::<_, Error>(())
        };
        if let Err(e) = setup.await {
            return fail(format!("could not start subagent `{name}`: {e}"));
        }

        let text = match &sub.brief {
            Some(brief) => format!("{brief}\n\n{prompt}"),
            None => prompt.to_string(),
        };
        let mut turn = match child.prompt(text).await {
            Ok(turn) => turn,
            Err(e) => return fail(format!("could not start subagent `{name}`: {e}")),
        };
        let abort = turn.abort_handle();
        let mut aborted = false;
        loop {
            let event = tokio::select! {
                e = turn.next_event() => e,
                _ = origin.abort.aborted(), if !aborted => {
                    aborted = true;
                    abort.abort();
                    continue;
                }
            };
            let Some(event) = event else { break };
            if let Event::ActionStarted { name, input, .. } = &event {
                (origin.log)(action_line(name, input));
            }
            if let Some(observe) = &self.observer {
                observe(&Progress {
                    parent: parent.clone(),
                    call_id: origin.call_id.clone(),
                    agent: sub.name.clone(),
                    child: child_id.clone(),
                    status: child.status(),
                    event,
                });
            }
        }
        let result = turn.wait().await;

        // What the child set of the shared state goes back to the parent.
        let mut writes = Vec::new();
        if let Ok(state) = child.state_map().await {
            for (key, value) in state {
                if self.shares(&key) && origin.state.get(&key) != Some(&value) {
                    writes.push((key, value));
                }
            }
        }

        let result = match result {
            Ok(reply) if reply.text.trim().is_empty() => {
                ToolResult::ok(format!("subagent `{name}` finished without a reply"))
            }
            Ok(reply) => ToolResult::ok(cut(&reply.text, self.max_result_bytes)),
            Err(Error::Aborted) => ToolResult::error(format!("subagent `{name}` was aborted")),
            Err(e) => {
                let last = child
                    .history()
                    .await
                    .ok()
                    .and_then(|h| {
                        h.iter()
                            .rev()
                            .find(|m| m.role == Role::Assistant && !m.text().trim().is_empty())
                            .map(|m| m.text())
                    })
                    .unwrap_or_default();
                let mut out = format!("subagent `{name}` stopped before finishing: {e}");
                if !last.trim().is_empty() {
                    out.push_str("\n\nIts last reply:\n");
                    out.push_str(&cut(&last, self.max_result_bytes));
                }
                ToolResult::error(out)
            }
        };
        (result, writes)
    }

    fn shares(&self, key: &str) -> bool {
        self.share.iter().any(|p| key.starts_with(p.as_str()))
    }
}

/// What the child is told on its last step.
const LAST_STEP: &str = "This is your last step, and tools are off for it. Write your final reply now \
                         from what you have found, and say what you did not get to.";

/// Tells the child which step it is on from halfway through its limit, and makes the last one
/// a reply without tool calls. Only this request carries the note; the session keeps none.
fn budget(steps: crate::MaxSteps) -> Hooks {
    let n = steps.limit();
    let at_request = steps.clone();
    Hooks::new()
        .on(move |mut e: hook::Context, cx| {
            let step = steps.count(cx.session_id());
            async move {
                if step >= n {
                    e.messages.push(Message::system_note(LAST_STEP));
                } else if step * 2 > n {
                    e.messages.push(Message::system_note(format!(
                        "Step {step} of {n}. Keep the last step for your reply."
                    )));
                }
                e
            }
        })
        .on(move |mut e: hook::Request, cx| {
            let last = at_request.count(cx.session_id()) >= n;
            async move {
                if last {
                    e.request.tool_choice = ToolChoice::Off;
                }
                e
            }
        })
}

/// A child's tool call as one line: the tool and its input, cut to 200 characters.
fn action_line(name: &str, input: &Value) -> String {
    let input = input.to_string();
    let mut line = format!("{name} {input}");
    if line.chars().count() > 200 {
        line = line.chars().take(199).collect::<String>() + "…";
    }
    line
}

/// `text` cut to `max` bytes at a character boundary, with a note.
fn cut(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_string();
    }
    let end = (0..=max)
        .rev()
        .find(|&i| text.is_char_boundary(i))
        .unwrap_or(0);
    format!(
        "{}\n[… the report goes on for {} more bytes, left out …]",
        &text[..end],
        text.len() - end
    )
}
