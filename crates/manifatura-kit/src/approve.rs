//! Approvals: asking someone (a TUI prompt, a chat button, a policy function) before an
//! [`Action`] happens: a tool call, or anything else an app asks about. [`approve`] and its
//! siblings ask before tool calls through a callback; [`Approvals`] keeps each question as a
//! pending request with an id, which any client can list and answer.

use std::collections::HashSet;
use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use manifatura_core::{Abort, Hooks, SessionId, ToolCall, hook};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// What is asked about: a tool call, or anything an app asks to authorize
/// ([`hook::Authorize`]), such as a connection to a host. A policy decides actions, and a person
/// approves them.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Action {
    /// The tool's name, or the name an app gives the action, such as `connect`.
    pub name: String,
    /// Another name rules may use for it, such as `mcp__server__tool` for an MCP tool.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alias: Option<String>,
    /// Its input: a tool call's arguments, or what the app says about the action.
    #[serde(default)]
    pub input: Value,
    /// The call's id, when the action is a tool call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_id: Option<String>,
    /// What to show a person, when the name and input don't say it: `connect to docs.rs:443`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    /// What a grant for it would cover, as the code that asks proposes it, in its resources'
    /// terms (`docs.rs`); empty to leave that to the policy.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub grants: Vec<String>,
}

impl Action {
    /// The action `name`, with `input`.
    pub fn new(name: impl Into<String>, input: Value) -> Self {
        Self {
            name: name.into(),
            alias: None,
            input,
            call_id: None,
            summary: None,
            grants: Vec::new(),
        }
    }

    /// The other name rules may use for it.
    pub fn alias(mut self, alias: impl Into<String>) -> Self {
        self.alias = Some(alias.into());
        self
    }

    /// What to show a person.
    pub fn summary(mut self, summary: impl Into<String>) -> Self {
        self.summary = Some(summary.into());
        self
    }

    /// Proposes what a grant would cover: the resource patterns to keep, such as a host.
    pub fn grant<S: Into<String>>(mut self, grants: impl IntoIterator<Item = S>) -> Self {
        self.grants = grants.into_iter().map(Into::into).collect();
        self
    }

    /// Whether it is a tool call.
    pub fn is_call(&self) -> bool {
        self.call_id.is_some()
    }
}

impl From<&ToolCall> for Action {
    fn from(call: &ToolCall) -> Self {
        Self {
            call_id: Some(call.id.clone()),
            ..Self::new(call.name.clone(), call.input.clone())
        }
    }
}

impl From<ToolCall> for Action {
    fn from(call: ToolCall) -> Self {
        Self::from(&call)
    }
}
use tokio::sync::{broadcast, oneshot};

/// What the person said.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum Answer {
    /// Allow this call only.
    Allow,
    /// Allow this call, and later calls in the same scope for the rest of the session. The
    /// hook decides the scope: the tool for [`approve`], the exact call for [`approve_when`],
    /// whatever its `scope` function says for [`approve_by`].
    AllowAlways,
    /// Allow this call, and keep the grants the request offers ([`Request::grants`], such as
    /// a rule) beyond this session. Where none is offered,
    /// it is [`Answer::AllowAlways`]. Where the request offers [`places`](Request::places),
    /// it is kept in the first.
    AllowAndRemember,
    /// As [`Answer::AllowAndRemember`], kept in the named one of the request's
    /// [`places`](Request::places).
    AllowAndRememberIn(String),
    /// Refuse the call; the reason, if any, goes back to the model.
    Deny(Option<String>),
}

impl Answer {
    /// Whether the call may run.
    pub fn allows(&self) -> bool {
        !matches!(self, Answer::Deny(_))
    }
}

/// The session state key that remembers an [`Answer::AllowAlways`] for `scope`.
pub fn approval_key(scope: &str) -> String {
    format!("approval.{scope}")
}

/// Asks `asker` before any call of the named tools. "Always" allows the tool.
pub fn approve<S, F, Fut>(tools: impl IntoIterator<Item = S>, asker: F) -> Hooks
where
    S: Into<String>,
    F: Fn(ToolCall) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Answer> + Send + 'static,
{
    let names: HashSet<String> = tools.into_iter().map(Into::into).collect();
    approve_by(
        move |call: &ToolCall| names.contains(&call.name),
        |call: &ToolCall| call.name.clone(),
        asker,
    )
}

/// Asks `asker` before calls for which `when` is true (e.g. a shell command matching a
/// pattern). "Always" allows only the same call again: the same tool with the same input.
pub fn approve_when<P, F, Fut>(when: P, asker: F) -> Hooks
where
    P: Fn(&ToolCall) -> bool + Send + Sync + 'static,
    F: Fn(ToolCall) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Answer> + Send + 'static,
{
    approve_by(when, call_scope, asker)
}

/// Asks `asker` before calls for which `when` is true; "always" allows later calls whose
/// `scope` is the same. The scope is what the person agreed to, so a UI should show it:
///
/// ```
/// # use manifatura_core::ToolCall;
/// // Edits are allowed per tool, commands one at a time.
/// let scope = |call: &ToolCall| match call.name.as_str() {
///     "exec_command" => manifatura_kit::call_scope(call),
///     tool => tool.to_string(),
/// };
/// # let _ = scope;
/// ```
///
/// Each scope is kept in session state under [`approval_key`], so hooks with different
/// scopes do not answer for each other. While waiting, an aborted turn denies the call.
pub fn approve_by<P, K, F, Fut>(when: P, scope: K, asker: F) -> Hooks
where
    P: Fn(&ToolCall) -> bool + Send + Sync + 'static,
    K: Fn(&ToolCall) -> String + Send + Sync + 'static,
    F: Fn(ToolCall) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Answer> + Send + 'static,
{
    let when = Arc::new(when);
    let scope = Arc::new(scope);
    let asker = Arc::new(asker);
    Hooks::new().on(move |e: hook::ToolCall, cx| {
        let (when, scope, asker) = (when.clone(), scope.clone(), asker.clone());
        async move {
            if !when(&e.call) {
                return hook::ToolDecision::Run(e);
            }
            let key = approval_key(&scope(&e.call));
            if cx.state::<bool>(&key) == Some(true) {
                return hook::ToolDecision::Run(e);
            }
            let answer = tokio::select! {
                a = asker(e.call.clone()) => a,
                _ = cx.abort().aborted() => {
                    return hook::ToolDecision::Deny("aborted while waiting for approval".into());
                }
            };
            match answer {
                Answer::Allow => hook::ToolDecision::Run(e),
                Answer::AllowAlways | Answer::AllowAndRemember | Answer::AllowAndRememberIn(_) => {
                    cx.set_state(key, true);
                    hook::ToolDecision::Run(e)
                }
                Answer::Deny(reason) => hook::ToolDecision::Deny(reason.unwrap_or_default()),
            }
        }
    })
}

/// The scope of exactly this call: its tool and its input.
pub fn call_scope(call: &ToolCall) -> String {
    format!("{} {}", call.name, call.input)
}

/// A question waiting for an answer: which action, in which session, and what an answer covers.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Request {
    /// Its id, for [`Approvals::answer`].
    pub id: String,
    /// The session the action is in.
    pub session: SessionId,
    /// The top-level session it comes from: `session` itself, or the root of the subagent
    /// asking ([`Lineage::root`](manifatura_core::Lineage::root)). A client showing a task
    /// filters on it.
    pub root: SessionId,
    /// When it was asked, in milliseconds since the Unix epoch; set by [`Approvals::ask`].
    #[serde(default)]
    pub asked_ms: u64,
    /// What is asked about: a tool call ([`Action::is_call`]) or another action.
    pub action: Action,
    /// What [`Answer::AllowAlways`] allows for the rest of the session; show it to the person.
    pub scope: String,
    /// Why it asks, if there is more to say than the call: a rule that asks, the model's
    /// justification for running a command outside the sandbox.
    pub reason: Option<String>,
    /// The grants [`Answer::AllowAndRemember`] keeps beyond the session, such as rules like
    /// `exec_command(git commit)`; empty when there is none to offer.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub grants: Vec<String>,
    /// Where it may be kept, such as `this workspace` or `everywhere`, for
    /// [`Answer::AllowAndRememberIn`]; empty when there is one place, or none to choose.
    #[serde(default)]
    pub places: Vec<String>,
    /// The agent making the call, such as a subagent's name, when it is worth saying.
    #[serde(default)]
    pub agent: Option<String>,
}

impl Request {
    /// A request about `action` (such as a [`ToolCall`]) in `session`, whose "always" covers
    /// the same action again: the same name and input.
    pub fn new(session: SessionId, action: impl Into<Action>) -> Self {
        let action = action.into();
        Self {
            id: String::new(),
            root: session.clone(),
            asked_ms: 0,
            session,
            scope: format!("{} {}", action.name, action.input),
            action,
            reason: None,
            grants: Vec::new(),
            places: Vec::new(),
            agent: None,
        }
    }

    /// A request about `action` from the session a hook runs in, with its root.
    pub fn from_hook(cx: &manifatura_core::HookCx, action: impl Into<Action>) -> Self {
        let mut r = Self::new(cx.session_id().clone(), action);
        if let Some(l) = cx.lineage() {
            r.root = l.root.clone();
        }
        r
    }

    /// The top-level session it comes from, when `session` is a subagent's.
    pub fn root(mut self, root: SessionId) -> Self {
        self.root = root;
        self
    }

    /// What "always" allows for the rest of the session.
    pub fn scope(mut self, scope: impl Into<String>) -> Self {
        self.scope = scope.into();
        self
    }

    /// Why it asks.
    pub fn reason(mut self, reason: impl Into<String>) -> Self {
        self.reason = Some(reason.into());
        self
    }

    /// The grants "allow and remember" keeps beyond the session.
    pub fn grants<S: Into<String>>(mut self, grants: impl IntoIterator<Item = S>) -> Self {
        self.grants = grants.into_iter().map(Into::into).collect();
        self
    }

    /// The agent making the call.
    pub fn agent(mut self, agent: impl Into<String>) -> Self {
        self.agent = Some(agent.into());
        self
    }

    /// The places what it remembers may be kept, to choose from.
    pub fn places<S: Into<String>>(mut self, places: impl IntoIterator<Item = S>) -> Self {
        self.places = places.into_iter().map(Into::into).collect();
        self
    }
}

/// What happens to requests, for the clients that show them.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
#[non_exhaustive]
// A request is the point of the event; events are few, so it is kept whole, not boxed.
#[allow(clippy::large_enum_variant)]
pub enum ApprovalEvent {
    /// A request is waiting.
    Requested(Request),
    /// A request was answered.
    Answered {
        /// The request's id.
        id: String,
        /// Its session.
        session: SessionId,
        /// The answer.
        answer: Answer,
    },
    /// A request is no longer waiting, unanswered: its turn was aborted, or whatever asked
    /// went away.
    Cancelled {
        /// The request's id.
        id: String,
        /// Its session.
        session: SessionId,
    },
}

/// Pending approval requests, answerable from anywhere: a terminal prompt, a web page, another
/// person's client. A hook asks through it and waits; clients see each request through
/// [`watch`](Self::watch) and answer it by id with [`answer`](Self::answer). Cheap to clone; one is usually shared by a runtime's sessions.
///
/// ```no_run
/// # use manifatura_core::{Agent, ToolCall};
/// use manifatura_kit::{Answer, ApprovalEvent, Approvals};
///
/// let approvals = Approvals::new();
/// let agent = Agent::new("…").hooks(approvals.approve_by(|call: &ToolCall| call.name == "exec_command", manifatura_kit::call_scope));
///
/// let mut events = approvals.subscribe();
/// # async {
/// while let Ok(ApprovalEvent::Requested(r)) = events.recv().await {
///     approvals.answer(&r.id, Answer::Allow); // after asking someone
/// }
/// # };
/// ```
///
/// Requests live in memory: a process that stops leaves none behind, and the turns that
/// waited on them are interrupted.
#[derive(Clone)]
pub struct Approvals(Arc<Inner>);

struct Inner {
    /// In the order asked. Events are sent under this lock, so [`Approvals::watch`] takes the
    /// requests and subscribes in one breath.
    pending: Mutex<Vec<Pending>>,
    events: broadcast::Sender<ApprovalEvent>,
    /// Numbers each ask, so an asker going away cancels only its own request, not one asked
    /// again under the same id.
    asks: AtomicU64,
}

struct Pending {
    request: Request,
    reply: oneshot::Sender<Answer>,
    ask: u64,
}

impl std::fmt::Debug for Approvals {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Approvals")
            .field("pending", &self.0.pending.lock().unwrap().len())
            .finish()
    }
}

impl Default for Approvals {
    fn default() -> Self {
        Self::new()
    }
}

impl Approvals {
    /// No requests yet.
    pub fn new() -> Self {
        Self(Arc::new(Inner {
            pending: Mutex::new(Vec::new()),
            asks: AtomicU64::new(0),
            events: broadcast::channel(256).0,
        }))
    }

    /// Requests as they come and go. A client that shows them takes [`watch`](Self::watch).
    pub fn subscribe(&self) -> broadcast::Receiver<ApprovalEvent> {
        self.0.events.subscribe()
    }

    /// The requests waiting, in the order they were asked, and the approval events from that
    /// moment, taken together: no event falls between the two, and none is in both. A client
    /// that falls behind the events calls this again. A [`ApprovalEvent::Requested`] for an id
    /// already waiting replaces it.
    pub fn watch(&self) -> (Vec<Request>, broadcast::Receiver<ApprovalEvent>) {
        let pending = self.0.pending.lock().unwrap();
        let events = self.0.events.subscribe();
        (pending.iter().map(|p| p.request.clone()).collect(), events)
    }

    /// The requests waiting now, in the order they were asked.
    pub fn pending(&self) -> Vec<Request> {
        self.watch().0
    }

    /// Answers the request `id`. `false` when no request by that id waits (answered already,
    /// or cancelled): the first answer wins.
    pub fn answer(&self, id: &str, answer: Answer) -> bool {
        let mut pending = self.0.pending.lock().unwrap();
        let Some(i) = pending.iter().position(|p| p.request.id == id) else {
            return false;
        };
        let Pending { request, reply, .. } = pending.remove(i);
        let _ = self.0.events.send(ApprovalEvent::Answered {
            id: id.to_string(),
            session: request.session,
            answer: answer.clone(),
        });
        reply.send(answer).is_ok()
    }

    /// Asks: adds `request` (given a fresh id, and the time) to the pending ones, announces it,
    /// and waits for an answer. When `abort` fires first, the request is cancelled and the
    /// answer is a denial. A request whose asker goes away unanswered is cancelled too.
    pub async fn ask(&self, mut request: Request, abort: &Abort) -> Answer {
        request.id = manifatura_core::new_id();
        request.asked_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as u64);
        let (tx, rx) = oneshot::channel();
        let ask = self.0.asks.fetch_add(1, Ordering::Relaxed);
        let waiting = Waiting {
            approvals: self,
            ask,
            session: request.session.clone(),
        };
        {
            let mut pending = self.0.pending.lock().unwrap();
            let entry = Pending {
                request: request.clone(),
                reply: tx,
                ask,
            };
            match pending.iter().position(|p| p.request.id == request.id) {
                Some(i) => pending[i] = entry,
                None => pending.push(entry),
            }
            let _ = self.0.events.send(ApprovalEvent::Requested(request));
        }
        tokio::select! {
            a = rx => a.unwrap_or(Answer::Deny(Some("the approval was dropped".into()))),
            _ = abort.aborted() => {
                drop(waiting);
                Answer::Deny(Some("aborted while waiting for approval".into()))
            }
        }
    }

    /// Takes the request of `ask` off the pending ones, unanswered, and tells clients.
    fn cancel(&self, ask: u64, session: &SessionId) {
        let mut pending = self.0.pending.lock().unwrap();
        if let Some(i) = pending.iter().position(|p| p.ask == ask) {
            let p = pending.remove(i);
            let _ = self.0.events.send(ApprovalEvent::Cancelled {
                id: p.request.id,
                session: session.clone(),
            });
        }
    }

    /// A `ToolCall` hook that asks through these approvals before calls for which `when` is
    /// true; "always" allows later calls whose `scope` is the same, for the rest of the session
    /// (as [`approve_by`]). Each answer is recorded in the session as a custom `approval`
    /// record.
    pub fn approve_by<P, K>(&self, when: P, scope: K) -> Hooks
    where
        P: Fn(&ToolCall) -> bool + Send + Sync + 'static,
        K: Fn(&ToolCall) -> String + Send + Sync + 'static,
    {
        let approvals = self.clone();
        let when = Arc::new(when);
        let scope = Arc::new(scope);
        Hooks::new().on(move |e: hook::ToolCall, cx| {
            let (approvals, when, scope) = (approvals.clone(), when.clone(), scope.clone());
            async move {
                if !when(&e.call) {
                    return hook::ToolDecision::Run(e);
                }
                let scope = scope(&e.call);
                let key = approval_key(&scope);
                if cx.state::<bool>(&key) == Some(true) {
                    return hook::ToolDecision::Run(e);
                }
                let request = Request::from_hook(&cx, e.call.clone()).scope(scope);
                let answer = approvals.ask(request, cx.abort()).await;
                record(&cx, &Action::from(&e.call), &answer);
                match answer {
                    Answer::Deny(reason) => hook::ToolDecision::Deny(reason.unwrap_or_default()),
                    Answer::AllowAlways
                    | Answer::AllowAndRemember
                    | Answer::AllowAndRememberIn(_) => {
                        cx.set_state(key, true);
                        hook::ToolDecision::Run(e)
                    }
                    _ => hook::ToolDecision::Run(e),
                }
            }
        })
    }
}

/// A request being asked: cancelled if its asker goes away before an answer.
struct Waiting<'a> {
    approvals: &'a Approvals,
    ask: u64,
    session: SessionId,
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        self.approvals.cancel(self.ask, &self.session);
    }
}

/// Records an answer in the session, as a custom `approval` record the model never sees: the
/// action's name, the call's id when it is a tool call, and the answer.
pub fn record(cx: &manifatura_core::HookCx, action: &Action, answer: &Answer) {
    let mut data = serde_json::json!({ "action": action.name, "answer": answer });
    if let Some(id) = &action.call_id {
        data["call_id"] = id.clone().into();
    }
    cx.custom("approval", data);
}
