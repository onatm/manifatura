//! The `AGENTS.md` convention: instruction files found from the repository root down to the
//! working directory, and a system prompt built around them.
//!
//! Files further down, in the directories the agent reaches as it works, can follow as notes:
//! see [`ContextFiles::nested`].
//!
//! Everything is read through the session's [`Env`], so discovery works wherever the env
//! points. What only the app knows (the user's own file, the home directory, today's date) it
//! passes in.
//!
//! The agent's tools are chosen first, built-ins by name or tools of its own, so that the prompt
//! can carry their [guidelines](manifatura_core::Tool::guideline):
//!
//! ```no_run
//! # async fn demo(env: &dyn manifatura_core::Env, tools: Vec<manifatura_core::Tool>) {
//! use manifatura_core::Agent;
//! use manifatura_kit::context::{ContextFiles, SystemPrompt};
//!
//! // e.g. manifatura_tools::file_tools(), plus tools of the agent's own
//! let files = ContextFiles::new()
//!     .user_file("/home/me/.config/myagent/AGENTS.md")
//!     .home("/home/me")
//!     .max_bytes(16 * 1024)
//!     .load(env)
//!     .await;
//! let instructions = SystemPrompt::new("You are a coding agent in a terminal.")
//!     .tools(&tools)
//!     .guideline("When the task is done, say briefly what you changed.")
//!     .context_files(&files)
//!     .cwd(env.cwd())
//!     .date("2026-11-23")
//!     .build();
//! let agent = Agent::new(instructions).tools(tools);
//! # }
//! ```

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};

use manifatura_core::{Env, Hooks, Tool, ToolCall, hook};
use serde::{Deserialize, Serialize};

/// The file names looked for in each directory, in order; the first that exists is used.
pub const DEFAULT_NAMES: &[&str] = &["AGENTS.md", "CLAUDE.md"];

/// The default limit for one file's text, in bytes.
pub const DEFAULT_MAX_BYTES: usize = 64 * 1024;

/// One instruction file and its text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContextFile {
    /// Where the file was found.
    pub path: PathBuf,
    /// Its text, cut at the limit if it was longer.
    pub text: String,
}

/// Which instruction files to load.
///
/// The order is the user's file, then one file per directory from the root down to the working
/// directory, so more specific files come later. The root is the nearest ancestor of the working
/// directory that holds `.git`, or [`home`](Self::home) if that comes first; with neither above
/// it, only the working directory itself is searched.
#[derive(Clone, Debug)]
pub struct ContextFiles {
    names: Vec<String>,
    user_file: Option<PathBuf>,
    home: Option<PathBuf>,
    max_bytes: usize,
}

impl Default for ContextFiles {
    fn default() -> Self {
        Self {
            names: DEFAULT_NAMES.iter().map(|n| n.to_string()).collect(),
            user_file: None,
            home: None,
            max_bytes: DEFAULT_MAX_BYTES,
        }
    }
}

impl ContextFiles {
    /// `AGENTS.md`, else `CLAUDE.md`, in each directory, up to 64 KiB each; no user file.
    pub fn new() -> Self {
        Self::default()
    }

    /// The file names to look for in each directory, in order of preference
    /// (default [`DEFAULT_NAMES`]).
    pub fn names<S: Into<String>>(mut self, names: impl IntoIterator<Item = S>) -> Self {
        self.names = names.into_iter().map(Into::into).collect();
        self
    }

    /// A file of the user's own, loaded before the project's (e.g. `~/.config/app/AGENTS.md`).
    pub fn user_file(mut self, path: impl Into<PathBuf>) -> Self {
        self.user_file = Some(path.into());
        self
    }

    /// Where the walk up from the working directory stops when no repository is found first.
    pub fn home(mut self, path: impl Into<PathBuf>) -> Self {
        self.home = Some(path.into());
        self
    }

    /// The most text kept from one file, in bytes (default [`DEFAULT_MAX_BYTES`]). Longer files
    /// are cut at a character boundary and marked `[truncated]`.
    pub fn max_bytes(mut self, bytes: usize) -> Self {
        self.max_bytes = bytes;
        self
    }

    /// The directories searched, root first. Each is checked through `env`.
    pub async fn dirs(&self, env: &dyn Env) -> Vec<PathBuf> {
        let cwd = env.cwd();
        let mut dirs = Vec::new();
        let mut rooted = false;
        for dir in cwd.ancestors() {
            dirs.push(dir.to_path_buf());
            if self.home.as_deref() == Some(dir) || exists(env, &dir.join(".git")).await {
                rooted = true;
                break;
            }
        }
        if !rooted {
            dirs.truncate(1);
        }
        dirs.reverse();
        dirs
    }

    /// The files found, in prompt order. Missing or unreadable files are skipped, as is a file
    /// whose text was already loaded (a symlink to another, say).
    pub async fn load(&self, env: &dyn Env) -> Vec<ContextFile> {
        let mut candidates: Vec<PathBuf> = self.user_file.iter().cloned().collect();
        for dir in self.dirs(env).await {
            for name in &self.names {
                let path = dir.join(name);
                if is_file(env, &path).await {
                    candidates.push(path);
                    break;
                }
            }
        }
        let mut out: Vec<ContextFile> = Vec::new();
        for path in candidates {
            let Ok(bytes) = env.read(&path).await else {
                continue;
            };
            let text = truncate(String::from_utf8_lossy(&bytes).into_owned(), self.max_bytes);
            if text.trim().is_empty() || out.iter().any(|f| f.path == path || f.text == text) {
                continue;
            }
            out.push(ContextFile { path, text });
        }
        out
    }
}

const NESTED_KEY: &str = "kit.context.nested";

/// What [`ContextFiles::nested`] has looked at in a session.
#[derive(Debug, Default, Serialize, Deserialize)]
struct Reached {
    /// Directories already searched, including those searched when the session started.
    searched: BTreeSet<PathBuf>,
    /// The repository the session started in, when it did.
    #[serde(default)]
    repository: Option<PathBuf>,
    /// Directories in other repositories looked at for a pointer only, after a read there.
    #[serde(default)]
    glanced: BTreeSet<PathBuf>,
}

/// What [`ContextFiles::nested`] found after a call: files to send, and files only to point at.
#[derive(Debug, Default)]
struct Found {
    files: Vec<ContextFile>,
    /// Instruction files in other repositories the agent only read, with their line counts.
    pointers: Vec<(PathBuf, usize)>,
}

/// A path a tool call touched, as [`ContextFiles::nested`] is told it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Touch {
    /// Looked at: read, searched or listed.
    Read(PathBuf),
    /// Changed, or where a command ran.
    Change(PathBuf),
}

impl Touch {
    fn path(&self) -> &Path {
        match self {
            Self::Read(path) | Self::Change(path) => path,
        }
    }
}

/// One lock per session that has calls finishing now.
#[derive(Default)]
struct SessionLocks(
    std::sync::Mutex<
        std::collections::HashMap<manifatura_core::SessionId, Weak<tokio::sync::Mutex<()>>>,
    >,
);

impl SessionLocks {
    fn get(&self, session: &manifatura_core::SessionId) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self.0.lock().unwrap();
        locks.retain(|_, l| l.strong_count() > 0);
        if let Some(l) = locks.get(session).and_then(Weak::upgrade) {
            return l;
        }
        let l = Arc::new(tokio::sync::Mutex::new(()));
        locks.insert(session.clone(), Arc::downgrade(&l));
        l
    }
}

/// `path` without `.` and `..` components, without touching the file system.
fn normalize(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

impl ContextFiles {
    /// Hooks that load instruction files from the directories the agent reaches as it works,
    /// beyond those searched when the session started, and send each new one to the model as a
    /// note the first time.
    ///
    /// After each successful tool call, `paths` names the files or directories the call touched,
    /// relative to the working directory or absolute, as a [`Touch::Read`] or a
    /// [`Touch::Change`]; an app knows which of its tools' inputs are paths, and which tools
    /// change things. From each, the directories up to one already searched are searched,
    /// stopping after a repository root (a `.git`) and before [`home`](Self::home). So with the
    /// working directory at the root of a repository, reading `apps/web/src/main.rs` finds
    /// `apps/web/AGENTS.md`; working from a folder of repositories, reading
    /// `shop/src/main.rs` finds `shop/AGENTS.md`.
    ///
    /// When the session started inside a repository, another repository's files are sent only
    /// after a change there: code read there for reference is not the work that its
    /// instructions govern. A read there sends a one-line pointer to the file instead, once, so
    /// the agent can read it before it plans changes there. Paths are compared without `.` and
    /// `..` components.
    ///
    /// The same file names, limit and repeat rules apply as for [`load`](Self::load). The
    /// directories searched are kept in session state, so a reopened session does not send a
    /// file again; after a compaction they are forgotten, and files are sent again as they are
    /// reached.
    pub fn nested(self, paths: impl Fn(&ToolCall) -> Vec<Touch> + Send + Sync + 'static) -> Hooks {
        let files = Arc::new(self);
        let paths = Arc::new(paths);
        // Calls in one batch finish together: each hook reads, searches and writes its session's
        // state in turn, so none overwrites what another found. Sessions don't wait on each
        // other; a session's lock lives while its calls hold it.
        let locks: Arc<SessionLocks> = Arc::default();
        Hooks::new()
            .on(move |e: hook::ToolResult, cx| {
                let files = files.clone();
                let paths = paths.clone();
                let lock = locks.get(cx.session_id());
                async move {
                    // Only what a tool did: a failed or refused call reached nothing.
                    if !matches!(&e.result, Ok(r) if !r.is_error) {
                        return e;
                    }
                    let targets = paths(&e.call);
                    if targets.is_empty() {
                        return e;
                    }
                    let env = cx.env().clone();
                    let _turn = lock.lock().await;
                    let mut reached = match cx.state::<Reached>(NESTED_KEY) {
                        Some(reached) => reached,
                        None => {
                            let dirs = files.dirs(&*env).await;
                            let mut repository = None;
                            if let Some(root) = dirs.first()
                                && exists(&*env, &root.join(".git")).await
                            {
                                repository = Some(root.clone());
                            }
                            Reached {
                                searched: dirs.into_iter().collect(),
                                repository,
                                glanced: BTreeSet::new(),
                            }
                        }
                    };
                    let found = files.reach(&*env, &targets, &mut reached).await;
                    cx.set_state(NESTED_KEY, &reached);
                    if !found.files.is_empty() || !found.pointers.is_empty() {
                        cx.note(nested_section(&found));
                    }
                    e
                }
            })
            .on(|_: hook::Compacted, cx| async move { cx.clear_state(NESTED_KEY) })
    }

    /// The new files under `targets`, marking what was searched in `reached`.
    async fn reach(&self, env: &dyn Env, targets: &[Touch], reached: &mut Reached) -> Found {
        let mut candidates = Vec::new();
        let mut glimpsed = Vec::new();
        // Files read by these calls, so no pointer names a file the agent is reading.
        let mut read = BTreeSet::new();
        for touch in targets {
            let target = normalize(&env.cwd().join(touch.path()));
            if matches!(touch, Touch::Read(_)) {
                read.insert(target.clone());
            }
            // A read in another repository only points at its files.
            let glance = matches!(touch, Touch::Read(_))
                && reached
                    .repository
                    .as_ref()
                    .is_some_and(|repository| !target.starts_with(repository));
            let start = match env.stat(&target).await {
                Ok(Some(stat)) if stat.kind == manifatura_core::FileKind::Dir => target.as_path(),
                _ => target.parent().unwrap_or(&target),
            };
            let mut fresh = Vec::new();
            for dir in start.ancestors() {
                if reached.searched.contains(dir)
                    || (glance && reached.glanced.contains(dir))
                    || self.home.as_deref() == Some(dir)
                {
                    break;
                }
                fresh.push(dir.to_path_buf());
                if exists(env, &dir.join(".git")).await {
                    break;
                }
            }
            for dir in fresh.into_iter().rev() {
                for name in &self.names {
                    let path = dir.join(name);
                    if is_file(env, &path).await {
                        if glance {
                            glimpsed.push(path);
                        } else {
                            candidates.push(path);
                        }
                        break;
                    }
                }
                if glance {
                    reached.glanced.insert(dir);
                } else {
                    reached.searched.insert(dir);
                }
            }
        }
        if candidates.is_empty() && glimpsed.is_empty() {
            return Found::default();
        }
        // The files in the system prompt, so the same text is not sent twice.
        let loaded = self.load(env).await;
        let mut found = Found::default();
        for path in candidates {
            let Ok(bytes) = env.read(&path).await else {
                continue;
            };
            let text = truncate(String::from_utf8_lossy(&bytes).into_owned(), self.max_bytes);
            if text.trim().is_empty()
                || loaded
                    .iter()
                    .chain(&found.files)
                    .any(|f| f.path == path || f.text == text)
            {
                continue;
            }
            found.files.push(ContextFile { path, text });
        }
        for path in glimpsed {
            let Ok(bytes) = env.read(&path).await else {
                continue;
            };
            let text = String::from_utf8_lossy(&bytes);
            if read.contains(&path)
                || text.trim().is_empty()
                || loaded.iter().any(|f| f.text.trim() == text.trim())
            {
                continue;
            }
            found.pointers.push((path, text.lines().count()));
        }
        found
    }
}

/// Files found by [`ContextFiles::nested`] as a note: each applies to the files under its
/// directory. Files in repositories the agent only read are pointed at, one line each.
fn nested_section(found: &Found) -> String {
    let mut out = String::from("# Project context\n");
    if !found.files.is_empty() {
        out.push_str(
            "\nInstructions from context files in the directories you are working in. Follow \
             each for the files under its directory, together with the earlier project context; \
             more specific (deeper) files take precedence.\n",
        );
        for f in &found.files {
            out.push_str(&format!("\n## {}\n\n{}\n", f.path.display(), f.text.trim()));
        }
    }
    if !found.pointers.is_empty() {
        out.push_str(
            "\nOther repositories you are reading have instructions of their own. Read them \
             before you plan or make changes there:\n",
        );
        for (path, lines) in &found.pointers {
            let s = if *lines == 1 { "" } else { "s" };
            out.push_str(&format!("- {} ({lines} line{s})\n", path.display()));
        }
    }
    out
}

async fn exists(env: &dyn Env, path: &Path) -> bool {
    matches!(env.stat(path).await, Ok(Some(_)))
}

async fn is_file(env: &dyn Env, path: &Path) -> bool {
    matches!(env.stat(path).await, Ok(Some(s)) if s.kind == manifatura_core::FileKind::File)
}

fn truncate(mut text: String, max: usize) -> String {
    if text.len() > max {
        let cut = text.floor_char_boundary(max);
        text.truncate(cut);
        text.push_str("\n[truncated]");
    }
    text
}

/// The context files as a prompt section: a heading, a line on precedence, then each file
/// under its path. Empty when there are none.
pub fn section(files: &[ContextFile]) -> String {
    if files.is_empty() {
        return String::new();
    }
    let mut out = String::from(
        "# Project context\n\nInstructions from context files. Follow them; more specific \
         (deeper) files take precedence.\n",
    );
    for f in files {
        out.push_str(&format!("\n## {}\n\n{}\n", f.path.display(), f.text.trim()));
    }
    out
}

/// A system prompt in pi's order: base text, guidelines, context files, extra sections, then
/// the working environment.
///
/// Nothing in it changes during a session unless the app rebuilds it, which keeps a provider's
/// prompt cache valid; pass the date at day granularity for the same reason.
#[derive(Clone, Debug, Default)]
pub struct SystemPrompt {
    base: String,
    guidelines: Vec<String>,
    context: String,
    sections: Vec<String>,
    environment: Vec<(String, String)>,
}

impl SystemPrompt {
    /// A prompt that starts with `base`, the agent's own instructions.
    pub fn new(base: impl Into<String>) -> Self {
        Self {
            base: base.into(),
            ..Self::default()
        }
    }

    /// The [guidelines](Tool::guideline) of these tools, in order, skipping deferred tools
    /// (the model does not see them) and repeats. Pass the tools the agent registers.
    pub fn tools(mut self, tools: &[Tool]) -> Self {
        for g in tools
            .iter()
            .filter(|t| !t.is_deferred())
            .filter_map(Tool::guideline)
        {
            if !self.guidelines.iter().any(|have| have == g) {
                self.guidelines.push(g.to_string());
            }
        }
        self
    }

    /// A bullet under "Guidelines", for advice that belongs to no one tool.
    pub fn guideline(mut self, text: impl Into<String>) -> Self {
        self.guidelines.push(text.into());
        self
    }

    /// Several [`guideline`](Self::guideline)s.
    pub fn guidelines<S: Into<String>>(mut self, texts: impl IntoIterator<Item = S>) -> Self {
        self.guidelines.extend(texts.into_iter().map(Into::into));
        self
    }

    /// The files [`ContextFiles::load`] found, as [`section`] renders them.
    pub fn context_files(mut self, files: &[ContextFile]) -> Self {
        self.context = section(files);
        self
    }

    /// Any other text, after the context files (e.g. a prompt the user appends, or the catalog
    /// of `manifatura-skills`). Empty text adds nothing.
    pub fn section(mut self, text: impl Into<String>) -> Self {
        let text = text.into();
        if !text.trim().is_empty() {
            self.sections.push(text);
        }
        self
    }

    /// `Working directory: …` at the end.
    pub fn cwd(self, cwd: &Path) -> Self {
        self.fact("Working directory", cwd.display().to_string())
    }

    /// `Current date: …` at the end.
    pub fn date(self, date: impl Into<String>) -> Self {
        self.fact("Current date", date)
    }

    /// Another `label: value` line at the end (e.g. `Environment`, `Platform`).
    pub fn fact(mut self, label: impl Into<String>, value: impl Into<String>) -> Self {
        self.environment.push((label.into(), value.into()));
        self
    }

    /// The prompt: the base, the guidelines, the context files, the sections, then the facts.
    pub fn build(&self) -> String {
        let mut out = self.base.trim_end().to_string();
        out.push('\n');
        if !self.guidelines.is_empty() {
            out.push_str("\nGuidelines:\n");
            for g in &self.guidelines {
                out.push_str(&format!("- {}\n", g.trim()));
            }
        }
        if !self.context.is_empty() {
            out.push('\n');
            out.push_str(&self.context);
        }
        for s in &self.sections {
            out.push('\n');
            out.push_str(s.trim());
            out.push('\n');
        }
        if !self.environment.is_empty() {
            out.push('\n');
            for (label, value) in &self.environment {
                out.push_str(&format!("{label}: {value}\n"));
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncation_keeps_whole_characters() {
        assert_eq!(truncate("héllo".into(), 2), "h\n[truncated]");
        assert_eq!(truncate("short".into(), 64), "short");
    }

    #[test]
    fn the_prompt_comes_in_order_and_skips_empty_parts() {
        let files = [ContextFile {
            path: "/r/AGENTS.md".into(),
            text: "Use tabs.\n".into(),
        }];
        let prompt = SystemPrompt::new("Base.")
            .guideline("Read first.")
            .context_files(&files)
            .section("Extra.")
            .cwd(Path::new("/r"))
            .date("2026-11-23")
            .build();
        assert_eq!(
            prompt,
            "Base.\n\nGuidelines:\n- Read first.\n\n# Project context\n\nInstructions from \
             context files. Follow them; more specific (deeper) files take precedence.\n\n\
             ## /r/AGENTS.md\n\nUse tabs.\n\nExtra.\n\nWorking directory: /r\nCurrent date: \
             2026-11-23\n"
        );
        assert_eq!(SystemPrompt::new("Base.").build(), "Base.\n");
    }

    #[test]
    fn guidelines_come_from_the_offered_tools_once_each() {
        let tool = |name: &str, guideline: &str| {
            Tool::new(name, "x")
                .guideline(guideline)
                .run_json(serde_json::json!({"type": "object"}), |_, _| async {
                    Ok("")
                })
        };
        let tools = [
            tool("a", "Use a."),
            tool("b", "Use a."),
            tool("hidden", "Never shown.").with_deferred(true),
            Tool::new("plain", "x").run_json(serde_json::json!({}), |_, _| async { Ok("") }),
            tool("c", "Use c."),
        ];
        let prompt = SystemPrompt::new("Base.").tools(&tools).build();
        assert_eq!(prompt, "Base.\n\nGuidelines:\n- Use a.\n- Use c.\n");
    }
}
