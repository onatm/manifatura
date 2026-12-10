//! What a session has that its records don't show yet, for [`Session::watch`](crate::Session::watch).

use serde_json::Value;

use crate::error::Panicked;
use crate::event::Event;
use crate::hook::InputKind;
use crate::runtime::SessionStatus;
use crate::tool::{ToolOutcome, ToolResult};
use crate::types::Role;

/// What a session has that its records don't show yet, as
/// [`Session::watch`](crate::Session::watch) gives it beside the events from that moment.
#[derive(Clone, Debug, Default, PartialEq)]
#[non_exhaustive]
pub struct InFlight {
    /// The last entry recorded on the current branch whose event was sent before this was
    /// taken: everything up to it is in the store, and no event after this names it. `None`
    /// before anything was recorded.
    pub leaf: Option<String>,
    /// The session's status.
    pub status: SessionStatus,
    /// The running turn, if one runs.
    pub turn: Option<TurnInFlight>,
    /// Prompts and steers waiting, in order.
    pub queued: Vec<QueuedInput>,
    /// What panicked, if the session takes no more jobs.
    pub closed: Option<Panicked>,
}

/// The running turn, as far as its records don't show it yet.
#[derive(Clone, Debug, Default, PartialEq)]
#[non_exhaustive]
pub struct TurnInFlight {
    /// The turn's id.
    pub id: String,
    /// The model call it is on, from 1; 0 before its first.
    pub step: usize,
    /// What has streamed of the reply being written.
    pub text: String,
    /// What has streamed of the reasoning for it.
    pub reasoning: String,
    /// The calls of the open tool batch: started, or finished and waiting for the batch to be
    /// recorded.
    pub calls: Vec<CallInFlight>,
}

/// A tool call of the open batch.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct CallInFlight {
    /// The call's id.
    pub id: String,
    /// The tool's name.
    pub name: String,
    /// The call's input, after `ToolCall` hooks; `null` for a call refused before it ran.
    pub input: Value,
    /// Custom records it wrote, recorded with its batch.
    pub custom: Vec<CustomInFlight>,
    /// Its result, once it has one, recorded with its batch.
    pub result: Option<CallResult>,
}

/// A custom record a running tool wrote, not recorded yet.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct CustomInFlight {
    /// The entry it will be recorded as.
    pub entry: String,
    /// What the data is.
    pub kind: String,
    /// The data.
    pub data: Value,
}

/// How a call of the open batch ended, as [`Event::ActionResult`] said.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct CallResult {
    /// What the tool did.
    pub outcome: ToolOutcome,
    /// What the model got.
    pub sent: ToolResult,
    /// Milliseconds it ran.
    pub duration_ms: u64,
}

/// A prompt or steer waiting to be placed.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct QueuedInput {
    /// Its id, as [`Event::InputQueued`] gave it.
    pub id: String,
    /// Where it comes from.
    pub kind: InputKind,
    /// Its text, before `Input` hooks.
    pub text: String,
}

impl InFlight {
    /// Follows `event`. The leaf and status are set by whoever sends it.
    pub(crate) fn apply(&mut self, event: &Event) {
        match event {
            Event::TurnStarted { turn } => {
                self.turn = Some(TurnInFlight {
                    id: turn.clone(),
                    ..TurnInFlight::default()
                });
            }
            Event::TurnCompleted { .. } => self.turn = None,
            Event::InputQueued { id, kind, text, .. } => self.queued.push(QueuedInput {
                id: id.clone(),
                kind: *kind,
                text: text.clone(),
            }),
            Event::InputPlaced { id, .. } | Event::InputDropped { id, .. } => {
                self.queued.retain(|q| q.id != *id);
            }
            Event::SessionClosed { reason } => self.closed = Some(reason.clone()),
            Event::Custom {
                entry,
                call_id: Some(call_id),
                kind,
                data,
                ..
            } => {
                if let Some(c) = self
                    .turn
                    .as_mut()
                    .and_then(|t| t.calls.iter_mut().find(|c| c.id == *call_id))
                {
                    c.custom.push(CustomInFlight {
                        entry: entry.clone(),
                        kind: kind.clone(),
                        data: data.clone(),
                    });
                }
            }
            _ => {}
        }
        let Some(t) = self.turn.as_mut() else { return };
        match event {
            Event::StepStarted { step, .. } => {
                t.step = *step;
                t.text.clear();
                t.reasoning.clear();
            }
            Event::TextDelta { text, .. } => t.text.push_str(text),
            Event::ReasoningDelta { text, .. } => t.reasoning.push_str(text),
            Event::MessageDropped { .. } => {
                t.text.clear();
                t.reasoning.clear();
            }
            Event::MessageAppended { message, .. } => match message.role {
                Role::Assistant => {
                    t.text.clear();
                    t.reasoning.clear();
                }
                Role::Tool => t.calls.clear(),
                _ => {}
            },
            Event::ActionStarted {
                call_id,
                name,
                input,
                ..
            } => t.calls.push(CallInFlight {
                id: call_id.clone(),
                name: name.clone(),
                input: input.clone(),
                custom: Vec::new(),
                result: None,
            }),
            Event::ActionResult {
                call_id,
                name,
                outcome,
                sent,
                duration_ms,
                ..
            } => {
                let result = CallResult {
                    outcome: outcome.clone(),
                    sent: sent.clone(),
                    duration_ms: *duration_ms,
                };
                match t.calls.iter_mut().find(|c| c.id == *call_id) {
                    Some(c) => c.result = Some(result),
                    None => t.calls.push(CallInFlight {
                        id: call_id.clone(),
                        name: name.clone(),
                        input: Value::Null,
                        custom: Vec::new(),
                        result: Some(result),
                    }),
                }
            }
            _ => {}
        }
    }
}
