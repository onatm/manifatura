//! Session titles: a model names a session from its first request, as coding agents name their
//! sessions in their lists, and the name is kept as its label
//! ([`Session::set_label`](manifatura_agent::Session::set_label)), which stores list
//! ([`SessionMeta::label`](manifatura_agent::SessionMeta::label)).
//!
//! ```no_run
//! # async fn run(session: manifatura_agent::Session) {
//! use manifatura_kit::Titler;
//!
//! // While the first turn runs: a small model names it, else the request's first line does.
//! let title = Titler::new().model("small-model").label(&session, "fix the login redirect").await;
//! // `Title::Generated`, or `Title::FirstLine` with why the model's was not used.
//! # }
//! ```

use futures_util::StreamExt;
use manifatura_agent::{
    Abort, Effort, Message, ModelRequest, Provider, Session, StopReason, StreamEvent,
};

/// The longest title [`Titler`] keeps, in characters (default).
pub const TITLE_MAX_CHARS: usize = 36;

/// The longest first line [`first_line`] makes a title of, in characters.
pub const FIRST_LINE_MAX_CHARS: usize = 60;

/// How much of the request the model sees, in characters.
const REQUEST_MAX_CHARS: usize = 2_000;

/// The instructions [`Titler`] gives the model, for titles of at most `max_chars` characters.
pub fn title_prompt(max_chars: usize) -> String {
    format!(
        "Generate a concise, single-line task title of at most {max_chars} characters and under \
         five words where possible, for the request the user sends. Start with an imperative \
         verb. Capitalize only the first word unless the user's language, proper nouns, acronyms, \
         or code terms require otherwise. Preserve ticket references exactly. Write in the \
         user's language. Do not use quotes, markdown, or trailing punctuation. Do not answer \
         the request; reply with the title only."
    )
}

/// The title [`Titler::label`] gave a session, and where it came from.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Title {
    /// The model wrote it.
    Generated(String),
    /// The request's first line ([`first_line`]), because the model gave none; the reason is kept.
    FirstLine {
        /// The title.
        title: String,
        /// Why the model's was not used.
        problem: String,
    },
}

impl Title {
    /// The title itself.
    pub fn text(&self) -> &str {
        match self {
            Title::Generated(title) | Title::FirstLine { title, .. } => title,
        }
    }
}

/// Asks a model for a session's title.
#[derive(Clone, Debug)]
pub struct Titler {
    model: Option<String>,
    effort: Effort,
    max_chars: usize,
}

impl Default for Titler {
    fn default() -> Self {
        Self {
            model: None,
            effort: Effort::Low,
            max_chars: TITLE_MAX_CHARS,
        }
    }
}

impl Titler {
    /// The session's model at low effort, titles of at most [`TITLE_MAX_CHARS`].
    pub fn new() -> Self {
        Self::default()
    }

    /// The model that writes titles (default: the session's); a small one is enough.
    pub fn model(mut self, model: impl Into<String>) -> Self {
        self.model = Some(model.into());
        self
    }

    /// The reasoning effort it writes at (default low).
    pub fn effort(mut self, effort: Effort) -> Self {
        self.effort = effort;
        self
    }

    /// The longest title kept, in characters; a longer one is cut at a word.
    pub fn max_chars(mut self, n: usize) -> Self {
        self.max_chars = n.max(1);
        self
    }

    /// A title for `request` from `model` on `provider`.
    pub async fn title(
        &self,
        provider: &dyn Provider,
        model: &str,
        request: &str,
        abort: &Abort,
    ) -> Result<String, String> {
        let request: String = request.trim().chars().take(REQUEST_MAX_CHARS).collect();
        if request.is_empty() {
            return Err("nothing to name".into());
        }
        let req = ModelRequest::new(model, vec![Message::user(request)])
            .system(title_prompt(self.max_chars))
            .max_tokens(64)
            .reasoning(self.effort);
        let mut stream = provider.stream(req, abort.clone());
        while let Some(event) = stream.next().await {
            if let StreamEvent::Done(done) = event {
                return match done.stop {
                    StopReason::Error(e) => Err(e.message),
                    StopReason::Aborted => Err("aborted".into()),
                    _ => tidy(&done.message.text(), self.max_chars)
                        .ok_or_else(|| "the model returned no title".into()),
                };
            }
        }
        Err("the provider stream ended without a response".into())
    }

    /// Names `session` after `request`: the model's title, or when that fails the request's first
    /// line, saved as the session's label. The title it saved and where it came from, or why it
    /// saved none.
    pub async fn label(&self, session: &Session, request: &str) -> Result<Title, String> {
        let title = self.suggest(session, request).await?;
        session
            .set_label(title.text())
            .await
            .map_err(|e| e.to_string())?;
        Ok(title)
    }

    /// Suggests a title using the session's context without writing to the session.
    pub async fn suggest(&self, session: &Session, request: &str) -> Result<Title, String> {
        let runtime = session.runtime();
        let provider = runtime.provider();
        let model = self
            .model
            .clone()
            .or_else(|| session.status().model)
            .or_else(|| provider.default_model());
        let generated = match model {
            Some(model) => {
                self.title(provider.as_ref(), &model, request, &Abort::new())
                    .await
            }
            None => Err("no model to ask".into()),
        };
        match generated {
            Ok(title) => Ok(Title::Generated(title)),
            Err(problem) => match first_line(request) {
                Some(title) => Ok(Title::FirstLine { title, problem }),
                None => Err(problem),
            },
        }
    }
}

/// The first line of `request`, shortened to [`FIRST_LINE_MAX_CHARS`]: a title to show until a
/// model's is ready, and when none comes.
pub fn first_line(request: &str) -> Option<String> {
    let line = request.lines().map(str::trim).find(|l| !l.is_empty())?;
    let line = line.split_whitespace().collect::<Vec<_>>().join(" ");
    Some(cut(&line, FIRST_LINE_MAX_CHARS))
}

/// A model's reply as a title: its first line, without quotes, markdown or trailing punctuation,
/// cut to `max` characters.
fn tidy(reply: &str, max: usize) -> Option<String> {
    let line = reply.lines().map(str::trim).find(|l| !l.is_empty())?;
    let line = line.trim_start_matches(['#', '*', '-', ' ']);
    let line = match line.get(..6) {
        Some(head) if head.eq_ignore_ascii_case("title:") => line[6..].trim_start(),
        _ => line,
    };
    let line = line
        .trim_matches(['"', '\'', '`', '*', '“', '”', '‘', '’'])
        .trim_end_matches(['.', '!', '?', ':', ';', ','])
        .trim();
    let line = line.split_whitespace().collect::<Vec<_>>().join(" ");
    (!line.is_empty()).then(|| cut(&line, max))
}

/// `text` within `max` characters, cut at a word with an ellipsis when it is longer.
fn cut(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let head: String = text.chars().take(max.saturating_sub(1)).collect();
    let head = match head.rfind(' ') {
        Some(at) if at > head.len() / 2 => head[..at].to_owned(),
        _ => head,
    };
    format!("{}…", head.trim_end())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reply_becomes_one_short_line() {
        assert_eq!(
            tidy("\"Fix the login redirect.\"\n", 36).as_deref(),
            Some("Fix the login redirect")
        );
        assert_eq!(
            tidy("## Add OAuth to MCP servers\nmore", 36).as_deref(),
            Some("Add OAuth to MCP servers")
        );
        assert_eq!(
            tidy("Refactor the session store so that it keeps labels", 36).as_deref(),
            Some("Refactor the session store so that…")
        );
        assert_eq!(tidy("Title: Fix CI", 36).as_deref(), Some("Fix CI"));
        assert_eq!(tidy(" \n ", 36), None);
    }

    #[test]
    fn the_first_line_names_a_request_until_a_title_comes() {
        assert_eq!(
            first_line("\n  why does   `cargo test` fail?\nlogs below").as_deref(),
            Some("why does `cargo test` fail?")
        );
        let long = "a ".repeat(80);
        assert!(first_line(&long).unwrap().chars().count() <= FIRST_LINE_MAX_CHARS);
        assert_eq!(first_line("   "), None);
    }
}
