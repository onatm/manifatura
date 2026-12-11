//! An env whose files are in memory, which can fail an operation on a path on purpose.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;

use manifatura_core::{DirEntry, Env, ExecSpec, FileKind, Process, Stat};

/// An operation of an [`Env`], for [`MemoryEnv::fail`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum EnvOp {
    /// [`Env::read`], and `read_tail` and `read_range` through it.
    Read,
    /// [`Env::write`].
    Write,
    /// [`Env::stat`].
    Stat,
    /// [`Env::list`].
    List,
    /// [`Env::remove`].
    Remove,
    /// [`Env::exec`], for the program its `argv` starts with.
    Exec,
}

/// An env whose files are in memory, for tests of tools, hooks and apps. Clones share the
/// same files.
///
/// Relative paths resolve against `cwd`, and `.` and `..` are resolved by their names. `cwd`,
/// `/tmp` (its [`temp_dir`](Env::temp_dir)) and every ancestor of a file are directories.
/// `exec` refuses with [`io::ErrorKind::Unsupported`], and `is_local` is false.
///
/// ```
/// use manifatura_testing::MemoryEnv;
///
/// let env = MemoryEnv::new("/repo").file("src/main.rs", "fn main() {}").dir("target");
/// assert_eq!(env.read_text("/repo/src/main.rs").as_deref(), Some("fn main() {}"));
/// ```
#[derive(Clone)]
pub struct MemoryEnv {
    cwd: PathBuf,
    temp: PathBuf,
    state: Arc<Mutex<State>>,
    yields: bool,
}

#[derive(Default)]
struct State {
    files: BTreeMap<PathBuf, (Vec<u8>, u128)>,
    dirs: BTreeSet<PathBuf>,
    failures: Vec<(EnvOp, PathBuf, io::ErrorKind)>,
}

impl State {
    fn add_dir(&mut self, path: &Path) {
        self.dirs.extend(path.ancestors().map(Path::to_path_buf));
    }

    fn failure(&self, op: EnvOp, path: &Path) -> io::Result<()> {
        match self.failures.iter().find(|(o, p, _)| *o == op && p == path) {
            Some((_, _, kind)) => Err(io::Error::new(
                *kind,
                format!("{op:?} of {} failed on purpose", path.display()),
            )),
            None => Ok(()),
        }
    }

    fn kind(&self, path: &Path) -> Option<FileKind> {
        if self.files.contains_key(path) {
            Some(FileKind::File)
        } else if self.dirs.contains(path) {
            Some(FileKind::Dir)
        } else {
            None
        }
    }
}

fn now() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos())
}

/// `path` with `.` and `..` resolved by their names, as the env has no links.
fn normal(path: &Path) -> PathBuf {
    let mut out = PathBuf::from("/");
    for c in path.components() {
        match c {
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(name) => out.push(name),
            Component::RootDir | Component::CurDir | Component::Prefix(_) => {}
        }
    }
    out
}

impl MemoryEnv {
    /// An env with no files, whose workspace is `cwd`, an absolute path.
    pub fn new(cwd: impl Into<PathBuf>) -> Self {
        let cwd = normal(&cwd.into());
        let temp = PathBuf::from("/tmp");
        let mut state = State::default();
        state.add_dir(&cwd);
        state.add_dir(&temp);
        Self {
            cwd,
            temp,
            state: Arc::new(Mutex::new(state)),
            yields: false,
        }
    }

    /// Makes every file operation yield to the runtime before it runs, as a real filesystem's
    /// await does, so calls made together interleave. Without it, each operation finishes
    /// when first polled, and a race between concurrent calls never shows.
    pub fn yielding(mut self) -> Self {
        self.yields = true;
        self
    }

    async fn pause(&self) {
        if self.yields {
            tokio::task::yield_now().await;
        }
    }

    /// Adds a file, and its parent directories. A relative path is in `cwd`.
    pub fn file(self, path: impl AsRef<Path>, contents: impl Into<Vec<u8>>) -> Self {
        let path = self.path(path.as_ref());
        let mut state = self.lock();
        if let Some(parent) = path.parent() {
            state.add_dir(parent);
        }
        state.files.insert(path, (contents.into(), now()));
        drop(state);
        self
    }

    /// Adds a directory, and its parents.
    pub fn dir(self, path: impl AsRef<Path>) -> Self {
        let path = self.path(path.as_ref());
        self.lock().add_dir(&path);
        self
    }

    /// Makes `op` on `path` fail with `error`, every time. For [`EnvOp::Exec`], `path` is the
    /// program, the first word of `argv`, as it is written there.
    pub fn fail(self, op: EnvOp, path: impl AsRef<Path>, error: io::ErrorKind) -> Self {
        let path = match op {
            EnvOp::Exec => path.as_ref().to_path_buf(),
            _ => self.path(path.as_ref()),
        };
        self.lock().failures.push((op, path, error));
        self
    }

    /// A file's contents as text, if it exists and is UTF-8.
    pub fn read_text(&self, path: impl AsRef<Path>) -> Option<String> {
        let path = self.path(path.as_ref());
        let state = self.lock();
        let (bytes, _) = state.files.get(&path)?;
        String::from_utf8(bytes.clone()).ok()
    }

    fn path(&self, path: &Path) -> PathBuf {
        normal(&self.resolve(path))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl std::fmt::Debug for MemoryEnv {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let state = self.lock();
        f.debug_struct("MemoryEnv")
            .field("cwd", &self.cwd)
            .field("files", &state.files.keys().collect::<Vec<_>>())
            .finish_non_exhaustive()
    }
}

#[async_trait]
impl Env for MemoryEnv {
    fn cwd(&self) -> &Path {
        &self.cwd
    }

    fn temp_dir(&self) -> &Path {
        &self.temp
    }

    fn describe(&self) -> String {
        "memory".into()
    }

    fn is_local(&self) -> bool {
        false
    }

    async fn exec(&self, spec: ExecSpec) -> io::Result<Box<dyn Process>> {
        if let Some(program) = spec.argv.first() {
            self.lock().failure(EnvOp::Exec, Path::new(program))?;
        }
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "a memory env runs no commands",
        ))
    }

    async fn read(&self, path: &Path) -> io::Result<Vec<u8>> {
        self.pause().await;
        let path = self.path(path);
        let state = self.lock();
        state.failure(EnvOp::Read, &path)?;
        match state.files.get(&path) {
            Some((bytes, _)) => Ok(bytes.clone()),
            None if state.dirs.contains(&path) => Err(io::ErrorKind::IsADirectory.into()),
            None => Err(io::ErrorKind::NotFound.into()),
        }
    }

    async fn write(&self, path: &Path, bytes: &[u8]) -> io::Result<()> {
        self.pause().await;
        let path = self.path(path);
        let mut state = self.lock();
        state.failure(EnvOp::Write, &path)?;
        if state.dirs.contains(&path) {
            return Err(io::ErrorKind::IsADirectory.into());
        }
        let parent = path.parent().unwrap_or(Path::new("/"));
        if parent.ancestors().any(|a| state.files.contains_key(a)) {
            return Err(io::ErrorKind::NotADirectory.into());
        }
        state.add_dir(parent);
        state.files.insert(path, (bytes.to_vec(), now()));
        Ok(())
    }

    async fn stat(&self, path: &Path) -> io::Result<Option<Stat>> {
        self.pause().await;
        let path = self.path(path);
        let state = self.lock();
        state.failure(EnvOp::Stat, &path)?;
        Ok(match state.files.get(&path) {
            Some((bytes, modified)) => Some(Stat {
                kind: FileKind::File,
                len: bytes.len() as u64,
                modified: *modified,
            }),
            None if state.dirs.contains(&path) => Some(Stat {
                kind: FileKind::Dir,
                len: 0,
                modified: 0,
            }),
            None => None,
        })
    }

    async fn list(&self, path: &Path) -> io::Result<Vec<DirEntry>> {
        self.pause().await;
        let path = self.path(path);
        let state = self.lock();
        state.failure(EnvOp::List, &path)?;
        match state.kind(&path) {
            Some(FileKind::Dir) => {}
            Some(_) => return Err(io::ErrorKind::NotADirectory.into()),
            None => return Err(io::ErrorKind::NotFound.into()),
        }
        let children = state
            .files
            .keys()
            .map(|p| (p, FileKind::File))
            .chain(state.dirs.iter().map(|p| (p, FileKind::Dir)));
        Ok(children
            .filter(|(p, _)| p.parent() == Some(&path))
            .filter_map(|(p, kind)| {
                let name = p.file_name()?.to_string_lossy().into_owned();
                Some(DirEntry { name, kind })
            })
            .collect())
    }

    async fn remove(&self, path: &Path, recursive: bool) -> io::Result<()> {
        self.pause().await;
        let path = self.path(path);
        let mut state = self.lock();
        state.failure(EnvOp::Remove, &path)?;
        match state.kind(&path) {
            Some(FileKind::Dir) => {
                let inside = |p: &PathBuf| p != &path && p.starts_with(&path);
                let empty = !state.files.keys().any(inside) && !state.dirs.iter().any(inside);
                if !empty && !recursive {
                    return Err(io::ErrorKind::DirectoryNotEmpty.into());
                }
                state.files.retain(|p, _| !p.starts_with(&path));
                state.dirs.retain(|p| !p.starts_with(&path));
                Ok(())
            }
            Some(_) => {
                state.files.remove(&path);
                Ok(())
            }
            None => Err(io::ErrorKind::NotFound.into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn files_are_written_read_listed_and_removed() {
        let env = MemoryEnv::new("/w").file("a/b.txt", "b");
        assert_eq!(env.read(Path::new("a/b.txt")).await.unwrap(), b"b");
        assert_eq!(
            env.read(Path::new("/w/x/../a/./b.txt")).await.unwrap(),
            b"b"
        );
        env.write(Path::new("c/d/e"), &[0xff]).await.unwrap();
        assert_eq!(env.read(Path::new("/w/c/d/e")).await.unwrap(), [0xff]);
        let mut names: Vec<_> = env
            .list(Path::new("/w"))
            .await
            .unwrap()
            .into_iter()
            .map(|e| (e.name, e.kind))
            .collect();
        names.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(
            names,
            [("a".into(), FileKind::Dir), ("c".into(), FileKind::Dir)]
        );
        let stat = env.stat(Path::new("a/b.txt")).await.unwrap().unwrap();
        assert_eq!((stat.kind, stat.len), (FileKind::File, 1));
        assert_eq!(env.stat(Path::new("nope")).await.unwrap(), None);

        let err = env.remove(Path::new("c"), false).await.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::DirectoryNotEmpty);
        env.remove(Path::new("c"), true).await.unwrap();
        assert_eq!(env.stat(Path::new("c/d")).await.unwrap(), None);
        let err = env.read(Path::new("c/d/e")).await.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
        let err = env.write(Path::new("a/b.txt/f"), b"").await.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotADirectory);
    }

    #[tokio::test]
    async fn an_operation_fails_when_told_to_and_commands_are_refused() {
        let env = MemoryEnv::new("/w")
            .file("a", "a")
            .fail(EnvOp::Read, "a", io::ErrorKind::PermissionDenied)
            .fail(EnvOp::Exec, "git", io::ErrorKind::NotFound);
        let err = env.read(Path::new("/w/a")).await.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        // Only the operation named fails.
        assert!(env.stat(Path::new("a")).await.unwrap().is_some());
        let exec = |argv: &[&str]| ExecSpec {
            argv: argv.iter().map(|s| s.to_string()).collect(),
            ..Default::default()
        };
        let err = env.exec(exec(&["git", "status"])).await.err().unwrap();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
        let err = env.exec(exec(&["ls"])).await.err().unwrap();
        assert_eq!(err.kind(), io::ErrorKind::Unsupported);
    }

    #[tokio::test]
    async fn keeps_the_env_contract_for_files() {
        crate::EnvChecks::new(|| async { crate::Fresh::new(MemoryEnv::new("/w")) })
            .without_commands()
            .without_spawn()
            .run()
            .await
            .assert_passed();
    }
}
