//! What the model reads for a tool call that has no result of its tool's own.

use manifatura_core::{Hooks, ToolFailure, ToolResult, hook};

/// A `ToolResult` hook that words every [`ToolFailure`] as an error result the model can act on:
/// an unknown tool lists the tools there are, invalid input gives the parser's message, a denial
/// gives its reason ("this call was denied" when it has none), and an interrupted call says to
/// check what it did before trying again. Core writes none of this; without such a hook a
/// failure reaches the model as an error result with no text.
///
/// A tool's own results, errors included, pass as they are. A hook added before this one sees
/// the failure first, and can word some failures its own way:
///
/// ```
/// use manifatura_core::{Agent, ToolFailure, ToolResult, hook};
/// use manifatura_kit as kit;
///
/// let agent = Agent::new("…")
///     // In this app only a person denies without a reason.
///     .on(|mut e: hook::ToolResult, _cx| async move {
///         if matches!(&e.result, Err(ToolFailure::Denied { reason }) if reason.is_empty()) {
///             e.result = Ok(ToolResult::error("the user denied this call"));
///         }
///         e
///     })
///     .hooks(kit::tool_failures());
/// ```
///
/// Chat Completions and the Responses API have no mark for an error result, so there the model
/// reads only the words; an app on them that wants a failure read as one says so in its own
/// hook, such as by starting each error result with `Error: `.
pub fn tool_failures() -> Hooks {
    Hooks::new().on(|mut e: hook::ToolResult, _cx| async move {
        if let Err(failure) = &e.result {
            e.result = Ok(ToolResult::error(say(&e.call.name, failure)));
        }
        e
    })
}

/// What the model reads for `failure` of a call to `tool`.
fn say(tool: &str, failure: &ToolFailure) -> String {
    match failure {
        ToolFailure::Unknown { known } => {
            format!("unknown tool `{tool}`; the tools are: {}", known.join(", "))
        }
        ToolFailure::InvalidInput { error: Some(error) } => {
            format!("invalid input for `{tool}`: {error}")
        }
        ToolFailure::InvalidInput { error: None } => format!("invalid input for `{tool}`"),
        ToolFailure::Denied { reason } if reason.trim().is_empty() => "this call was denied".into(),
        ToolFailure::Denied { reason } => reason.clone(),
        ToolFailure::Panicked { .. } => format!("`{tool}` failed unexpectedly"),
        ToolFailure::Output { error } => {
            format!("the output of `{tool}` could not be read: {error}")
        }
        ToolFailure::Interrupted => {
            "interrupted before it finished; check what it did before trying again".into()
        }
        other => other.to_string(),
    }
}
