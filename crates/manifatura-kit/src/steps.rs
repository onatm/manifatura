//! A limit on model calls: core has none, so a turn runs until the model finishes, a hook
//! stops it, or it is aborted.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use manifatura_core::hook::InputKind;
use manifatura_core::{Event, Hooks, SessionId, hook};
use serde_json::json;

/// Ends a turn that makes more than `n` model calls since the last prompt or steer, as
/// [`Error::Stopped`](manifatura_core::Error::Stopped) with kind `"max_steps"` and data
/// `{"limit": n}`. See [`MaxSteps`].
pub fn max_steps(n: usize) -> Hooks {
    MaxSteps::new(n).hooks()
}

/// A limit on model calls per turn, and a count other hooks can read, such as one that warns
/// the model as the limit nears.
///
/// The count goes up before each model call, a retried one included, and starts again at a
/// prompt or a person's steer ([`InputKind::Prompt`], [`InputKind::Steer`]). A hook's steer
/// or continuation leaves it as it is, so a hook can't keep a turn going past the limit. The
/// count is kept in memory, per session, while its turn runs; nothing is recorded.
///
/// ```
/// use manifatura_core::Agent;
/// use manifatura_kit::MaxSteps;
///
/// let steps = MaxSteps::new(40);
/// let agent = Agent::new("…").hooks(steps.hooks());
/// ```
#[derive(Clone, Debug)]
pub struct MaxSteps {
    limit: usize,
    counts: Arc<Mutex<HashMap<SessionId, usize>>>,
}

impl MaxSteps {
    /// A limit of `n` model calls; at least 1.
    pub fn new(n: usize) -> Self {
        Self {
            limit: n.max(1),
            counts: Arc::default(),
        }
    }

    /// The limit.
    pub fn limit(&self) -> usize {
        self.limit
    }

    /// The model calls `session`'s running turn has made since its last prompt or steer, the
    /// one about to be made included; `0` when no turn of it is running.
    pub fn count(&self, session: &SessionId) -> usize {
        self.counts
            .lock()
            .unwrap()
            .get(session)
            .copied()
            .unwrap_or(0)
    }

    /// The hooks that count and stop.
    pub fn hooks(&self) -> Hooks {
        let (input, step, done) = (self.clone(), self.clone(), self.clone());
        Hooks::new()
            .on(move |e: hook::Input, cx| {
                let steps = input.clone();
                async move {
                    if matches!(e.kind, InputKind::Prompt | InputKind::Steer) {
                        steps
                            .counts
                            .lock()
                            .unwrap()
                            .insert(cx.session_id().clone(), 0);
                    }
                    Some(e)
                }
            })
            .on(move |e: hook::Step, cx| {
                let steps = step.clone();
                async move {
                    let count = {
                        let mut counts = steps.counts.lock().unwrap();
                        let count = counts.entry(cx.session_id().clone()).or_default();
                        *count += 1;
                        *count
                    };
                    if count > steps.limit {
                        cx.stop("max_steps", json!({ "limit": steps.limit }));
                    }
                    e
                }
            })
            .on(move |e: Event, cx| {
                let steps = done.clone();
                async move {
                    if let Event::TurnCompleted { .. } = e {
                        steps.counts.lock().unwrap().remove(cx.session_id());
                    }
                }
            })
    }
}
