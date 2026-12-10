//! Conformance checks for an [`Env`]: every promise the trait's docs make, run against any
//! implementation.

use std::any::Any;
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use futures_util::future::BoxFuture;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::report::{Check, Outcome, Report, ensure, ensure_eq};
use manifatura_core::{Env, ExecSpec, FileKind, Process, SpawnSpec, TtySize};

/// A new env for one check, and anything to keep alive until the check ends: a temporary
/// directory, a container.
pub struct Fresh {
    env: Arc<dyn Env>,
    keep: Vec<Box<dyn Any + Send>>,
}

impl Fresh {
    /// A fresh env, whose workspace is empty and writable.
    pub fn new(env: impl Env + 'static) -> Self {
        Self {
            env: Arc::new(env),
            keep: Vec::new(),
        }
    }

    /// Keeps `guard` alive until the check ends, and drops it after the env.
    pub fn keep(mut self, guard: impl Send + 'static) -> Self {
        self.keep.push(Box::new(guard));
        self
    }
}

impl std::fmt::Debug for Fresh {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Fresh")
            .field("env", &self.env.describe())
            .finish_non_exhaustive()
    }
}

/// Checks that an [`Env`] keeps the contract its trait's docs state, for an implementation in
/// this repository or in another one. Each check runs against a fresh env; a check that
/// panics or hangs fails with a reason, and the others still run.
///
/// The checks for commands run `sh`, `printf`, `cat`, `sleep` and `ln` in the env, so an env
/// with commands needs a POSIX shell and those programs.
///
/// ```no_run
/// # async fn f() {
/// use manifatura_testing::{EnvChecks, Fresh, MemoryEnv};
///
/// EnvChecks::new(|| async { Fresh::new(MemoryEnv::new("/w")) })
///     .without_commands()
///     .without_spawn()
///     .run()
///     .await
///     .assert_passed();
/// # }
/// ```
pub struct EnvChecks {
    fresh: Box<dyn Fn() -> BoxFuture<'static, Fresh> + Send + Sync>,
    commands: bool,
    tty: bool,
    spawn: bool,
    symlinks: bool,
}

impl std::fmt::Debug for EnvChecks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EnvChecks")
            .field("commands", &self.commands)
            .field("tty", &self.tty)
            .field("spawn", &self.spawn)
            .field("symlinks", &self.symlinks)
            .finish_non_exhaustive()
    }
}

/// What a check needs of the env, besides files.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Need {
    Files,
    Commands,
    NoCommands,
    Tty,
    NoTty,
    Spawn,
    NoSpawn,
    Symlinks,
}

type EnvCheck = Check<Arc<dyn Env>>;

macro_rules! check {
    ($need:expr, $name:ident) => {
        (stringify!($name), $need, |env| Box::pin($name(env)) as _)
    };
}

fn checks() -> Vec<(&'static str, Need, EnvCheck)> {
    use Need::*;
    vec![
        check!(Files, relative_paths_resolve_against_cwd),
        check!(Files, temp_dir_can_be_written),
        check!(Files, describe_is_not_empty),
        check!(Files, a_local_envs_paths_are_on_this_machine),
        check!(Files, write_creates_parents_and_replaces),
        check!(Files, bytes_come_back_as_written),
        check!(Files, a_missing_path_is_not_found),
        check!(Files, stat_gives_kind_and_size),
        check!(Files, list_gives_every_entry_with_its_kind),
        check!(Files, a_directory_with_entries_is_removed_only_recursively),
        check!(Files, read_tail_gives_the_end_and_the_length),
        check!(
            Files,
            read_range_gives_the_bytes_from_an_offset_and_the_length
        ),
        check!(Commands, argv_is_passed_without_a_shell),
        check!(Commands, the_exit_code_is_returned),
        check!(Commands, stdout_and_stderr_go_to_their_files),
        check!(Commands, one_file_for_both_streams_keeps_their_order),
        check!(Commands, stdin_is_delivered_then_closed),
        check!(Commands, cwd_and_variables_apply),
        check!(Commands, kill_stops_the_command_and_what_it_started),
        check!(Commands, dropping_a_process_stops_it_and_what_it_started),
        check!(Commands, kill_right_after_exec_stops_the_command),
        check!(Commands, interrupt_ends_a_command_with_128_plus_2),
        check!(NoCommands, exec_is_refused),
        check!(Tty, a_terminal_takes_input_and_prints_to_stdout),
        check!(NoTty, a_tty_spec_is_refused),
        check!(Spawn, a_spawned_program_answers_and_stops),
        check!(NoSpawn, spawn_is_refused_as_unsupported),
        check!(Symlinks, list_reports_a_link_and_stat_and_read_follow_it),
        check!(Symlinks, removing_a_link_leaves_its_target),
    ]
}

impl EnvChecks {
    /// Checks the envs `fresh` gives: a new one over an empty, writable workspace for each
    /// check, with anything to keep alive until the check ends.
    pub fn new<F, Fut>(fresh: F) -> Self
    where
        F: Fn() -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Fresh> + Send + 'static,
    {
        Self {
            fresh: Box::new(move || Box::pin(fresh())),
            commands: true,
            tty: true,
            spawn: true,
            symlinks: true,
        }
    }

    /// The env runs no commands: `exec` is expected to refuse with an error, and the checks of
    /// commands, terminals and links are skipped.
    pub fn without_commands(mut self) -> Self {
        self.commands = false;
        self.tty = false;
        self.symlinks = false;
        self
    }

    /// The env has no terminals: a [`tty`](ExecSpec::tty) spec is expected to be refused.
    pub fn without_tty(mut self) -> Self {
        self.tty = false;
        self
    }

    /// The env cannot [`spawn`](Env::spawn): it is expected to refuse with
    /// [`io::ErrorKind::Unsupported`].
    pub fn without_spawn(mut self) -> Self {
        self.spawn = false;
        self
    }

    /// The env has no symbolic links, so the checks of links are skipped. With links (the
    /// default), they are made with `ln -s`, and `list` is expected to report one as
    /// [`FileKind::Symlink`] while `stat` and `read` follow it.
    pub fn without_symlinks(mut self) -> Self {
        self.symlinks = false;
        self
    }

    /// Runs every check and reports what each found.
    pub async fn run(self) -> Report {
        let mut report = Report::default();
        for (name, need, check) in checks() {
            let skip = match need {
                Need::Files => None,
                Need::Commands if !self.commands => Some("the env runs no commands"),
                Need::NoCommands if self.commands => Some("the env runs commands"),
                Need::Tty if !self.tty => Some("the env has no terminals"),
                Need::NoTty if self.tty => Some("the env has terminals"),
                Need::NoTty if !self.commands => Some("the env runs no commands"),
                Need::Spawn if !self.spawn => Some("the env cannot spawn"),
                Need::NoSpawn if self.spawn => Some("the env can spawn"),
                Need::Symlinks if !self.symlinks => Some("the env has no links"),
                _ => None,
            };
            if let Some(reason) = skip {
                report.skip(name, reason);
                continue;
            }
            let fresh = &self.fresh;
            report
                .run(name, async move {
                    let Fresh { env, keep } = fresh().await;
                    let outcome = check(env).await;
                    drop(keep);
                    outcome
                })
                .await;
        }
        report
    }
}

// Helpers.

fn spec(env: &dyn Env, argv: &[&str]) -> ExecSpec {
    ExecSpec {
        argv: argv.iter().map(|s| s.to_string()).collect(),
        stdout: env.temp_dir().join("check-out"),
        stderr: env.temp_dir().join("check-err"),
        ..Default::default()
    }
}

async fn text(env: &dyn Env, path: &Path) -> Result<String, io::Error> {
    Ok(String::from_utf8_lossy(&env.read(path).await?).into_owned())
}

/// Runs `spec` to its end and gives its exit code.
async fn run(env: &dyn Env, spec: ExecSpec) -> Result<i32, io::Error> {
    env.exec(spec).await?.wait().await
}

fn kind_of(e: &io::Error) -> io::ErrorKind {
    e.kind()
}

/// A command that starts a child which, a second later, writes `marker`; then waits long.
fn starts_a_child(env: &dyn Env) -> ExecSpec {
    spec(
        env,
        &["sh", "-c", "(sleep 1; echo late > marker) & sleep 30"],
    )
}

// Paths.

async fn relative_paths_resolve_against_cwd(env: Arc<dyn Env>) -> Outcome {
    env.write(Path::new("rel/a.txt"), b"a").await?;
    let absolute = env.cwd().join("rel/a.txt");
    ensure_eq!(
        env.read(&absolute).await?,
        b"a".to_vec(),
        "the file written by a relative path, read by its absolute one"
    );
    ensure_eq!(
        env.resolve(Path::new("rel/a.txt")),
        absolute,
        "resolve of a relative path"
    );
    ensure_eq!(
        env.resolve(&absolute),
        absolute,
        "resolve of an absolute path"
    );
    Ok(())
}

async fn temp_dir_can_be_written(env: Arc<dyn Env>) -> Outcome {
    let path = env.temp_dir().join("check-temp");
    env.write(&path, b"t").await?;
    ensure_eq!(
        env.read(&path).await?,
        b"t".to_vec(),
        "the file in temp_dir"
    );
    Ok(())
}

async fn describe_is_not_empty(env: Arc<dyn Env>) -> Outcome {
    ensure!(!env.describe().trim().is_empty(), "describe is empty");
    Ok(())
}

async fn a_local_envs_paths_are_on_this_machine(env: Arc<dyn Env>) -> Outcome {
    if !env.is_local() {
        return Err(crate::report::Fail::Skipped("the env is not local".into()));
    }
    env.write(Path::new("local.txt"), b"here").await?;
    let path = env.cwd().join("local.txt");
    let read = std::fs::read(&path).map_err(|e| format!("std::fs::read({path:?}): {e}"))?;
    ensure_eq!(read, b"here".to_vec(), "the file read through std::fs");
    Ok(())
}

// Files.

async fn write_creates_parents_and_replaces(env: Arc<dyn Env>) -> Outcome {
    env.write(Path::new("a/b/c.txt"), b"one").await?;
    env.write(Path::new("a/b/c.txt"), b"two").await?;
    ensure_eq!(
        env.read(Path::new("a/b/c.txt")).await?,
        b"two".to_vec(),
        "after two writes"
    );
    let dir = env.stat(Path::new("a/b")).await?.map(|s| s.kind);
    ensure_eq!(dir, Some(FileKind::Dir), "the parent written into");
    Ok(())
}

async fn bytes_come_back_as_written(env: Arc<dyn Env>) -> Outcome {
    let mut bytes: Vec<u8> = (0..=255).collect();
    bytes.extend("ünïcode, and invalid UTF-8: ".as_bytes());
    bytes.extend([0xff, 0xfe, 0x00, b'\r', b'\n']);
    env.write(Path::new("bytes"), &bytes).await?;
    ensure_eq!(
        env.read(Path::new("bytes")).await?,
        bytes,
        "the bytes read back"
    );
    let empty = Path::new("empty");
    env.write(empty, b"").await?;
    ensure_eq!(env.read(empty).await?, Vec::<u8>::new(), "an empty file");
    Ok(())
}

async fn a_missing_path_is_not_found(env: Arc<dyn Env>) -> Outcome {
    let missing = Path::new("missing");
    ensure_eq!(env.stat(missing).await?, None, "stat of a missing path");
    let read = env.read(missing).await.err().map(|e| kind_of(&e));
    ensure_eq!(
        read,
        Some(io::ErrorKind::NotFound),
        "read of a missing path"
    );
    let list = env.list(missing).await.err().map(|e| kind_of(&e));
    ensure_eq!(
        list,
        Some(io::ErrorKind::NotFound),
        "list of a missing path"
    );
    let remove = env.remove(missing, false).await.err().map(|e| kind_of(&e));
    ensure_eq!(
        remove,
        Some(io::ErrorKind::NotFound),
        "remove of a missing path"
    );
    Ok(())
}

async fn stat_gives_kind_and_size(env: Arc<dyn Env>) -> Outcome {
    env.write(Path::new("d/five"), b"12345").await?;
    let file = env.stat(Path::new("d/five")).await?;
    ensure_eq!(
        file.map(|s| (s.kind, s.len)),
        Some((FileKind::File, 5)),
        "stat of a 5-byte file"
    );
    let dir = env.stat(Path::new("d")).await?.map(|s| s.kind);
    ensure_eq!(dir, Some(FileKind::Dir), "stat of a directory");
    Ok(())
}

async fn list_gives_every_entry_with_its_kind(env: Arc<dyn Env>) -> Outcome {
    for path in ["d/f1", "d/f2", "d/sub/x"] {
        env.write(Path::new(path), b"x").await?;
    }
    let mut entries: Vec<(String, FileKind)> = env
        .list(Path::new("d"))
        .await?
        .into_iter()
        .map(|e| (e.name, e.kind))
        .collect();
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    ensure_eq!(
        entries,
        vec![
            ("f1".to_string(), FileKind::File),
            ("f2".to_string(), FileKind::File),
            ("sub".to_string(), FileKind::Dir),
        ],
        "the entries of a directory"
    );
    Ok(())
}

async fn a_directory_with_entries_is_removed_only_recursively(env: Arc<dyn Env>) -> Outcome {
    env.write(Path::new("d/sub/f"), b"f").await?;
    env.write(Path::new("file"), b"f").await?;
    ensure!(
        env.remove(Path::new("d"), false).await.is_err(),
        "a directory with entries was removed without `recursive`"
    );
    ensure!(
        env.stat(Path::new("d/sub/f")).await?.is_some(),
        "a refused remove took the directory's entries"
    );
    env.remove(Path::new("d"), true).await?;
    ensure_eq!(
        env.stat(Path::new("d")).await?,
        None,
        "a directory removed recursively"
    );
    env.remove(Path::new("file"), false).await?;
    ensure_eq!(env.stat(Path::new("file")).await?, None, "a removed file");
    env.write(Path::new("empty/x"), b"").await?;
    env.remove(Path::new("empty/x"), false).await?;
    env.remove(Path::new("empty"), false).await?;
    ensure_eq!(
        env.stat(Path::new("empty")).await?,
        None,
        "an empty directory removed"
    );
    Ok(())
}

// Reading part of a file.

async fn read_tail_gives_the_end_and_the_length(env: Arc<dyn Env>) -> Outcome {
    env.write(Path::new("digits"), b"0123456789").await?;
    let (bytes, len) = env.read_tail(Path::new("digits"), 4).await?;
    ensure_eq!((bytes, len), (b"6789".to_vec(), 10), "read_tail(4)");
    let (bytes, len) = env.read_tail(Path::new("digits"), 100).await?;
    ensure_eq!((bytes, len), (b"0123456789".to_vec(), 10), "read_tail(100)");
    Ok(())
}

async fn read_range_gives_the_bytes_from_an_offset_and_the_length(env: Arc<dyn Env>) -> Outcome {
    let path = Path::new("digits");
    env.write(path, b"0123456789").await?;
    ensure_eq!(
        env.read_range(path, 2, 3).await?,
        (b"234".to_vec(), 10),
        "read_range(2, 3)"
    );
    ensure_eq!(
        env.read_range(path, 8, 10).await?,
        (b"89".to_vec(), 10),
        "read_range(8, 10)"
    );
    ensure_eq!(
        env.read_range(path, 20, 5).await?,
        (Vec::new(), 10),
        "read_range past the end"
    );
    Ok(())
}

// Commands.

async fn argv_is_passed_without_a_shell(env: Arc<dyn Env>) -> Outcome {
    let s = spec(&*env, &["printf", "%s|", "a b", "c;d", "$HOME", "*"]);
    let out = s.stdout.clone();
    ensure_eq!(run(&*env, s).await?, 0, "the exit code of printf");
    ensure_eq!(
        text(&*env, &out).await?,
        "a b|c;d|$HOME|*|",
        "what printf was given"
    );
    Ok(())
}

async fn the_exit_code_is_returned(env: Arc<dyn Env>) -> Outcome {
    ensure_eq!(
        run(&*env, spec(&*env, &["sh", "-c", "exit 3"])).await?,
        3,
        "the exit code of `exit 3`"
    );
    Ok(())
}

async fn stdout_and_stderr_go_to_their_files(env: Arc<dyn Env>) -> Outcome {
    let s = spec(&*env, &["sh", "-c", "echo out; echo err >&2"]);
    let (out, err) = (s.stdout.clone(), s.stderr.clone());
    run(&*env, s).await?;
    ensure_eq!(text(&*env, &out).await?, "out\n", "stdout");
    ensure_eq!(text(&*env, &err).await?, "err\n", "stderr");
    Ok(())
}

async fn one_file_for_both_streams_keeps_their_order(env: Arc<dyn Env>) -> Outcome {
    let mut s = spec(
        &*env,
        &["sh", "-c", "echo 1; echo 2 >&2; echo 3; echo 4 >&2"],
    );
    s.stderr = s.stdout.clone();
    let out = s.stdout.clone();
    run(&*env, s).await?;
    ensure_eq!(
        text(&*env, &out).await?,
        "1\n2\n3\n4\n",
        "both streams in one file"
    );
    Ok(())
}

async fn stdin_is_delivered_then_closed(env: Arc<dyn Env>) -> Outcome {
    let mut s = spec(&*env, &["cat"]);
    s.stdin = Some(b"hello".to_vec());
    let out = s.stdout.clone();
    // `cat` ends only when its input is closed.
    ensure_eq!(run(&*env, s).await?, 0, "the exit code of cat");
    ensure_eq!(text(&*env, &out).await?, "hello", "what cat was given");
    Ok(())
}

async fn cwd_and_variables_apply(env: Arc<dyn Env>) -> Outcome {
    env.write(Path::new("sub/.keep"), b"").await?;
    let mut s = spec(&*env, &["sh", "-c", "pwd; printf %s \"$MF_CHECK\""]);
    s.cwd = Some(PathBuf::from("sub"));
    s.env = vec![("MF_CHECK".into(), "v".into())];
    let out = s.stdout.clone();
    run(&*env, s).await?;
    let text = text(&*env, &out).await?;
    let (dir, var) = text.split_once('\n').unwrap_or((&text, ""));
    ensure!(dir.ends_with("/sub"), "pwd in cwd `sub` printed {dir:?}");
    ensure_eq!(var, "v", "the variable set in the spec");
    Ok(())
}

async fn kill_stops_the_command_and_what_it_started(env: Arc<dyn Env>) -> Outcome {
    let mut p = env.exec(starts_a_child(&*env)).await?;
    tokio::time::sleep(Duration::from_millis(200)).await;
    p.kill();
    tokio::time::timeout(Duration::from_secs(5), p.wait())
        .await
        .map_err(|_| "wait did not return after kill".to_string())??;
    tokio::time::sleep(Duration::from_millis(1500)).await;
    ensure_eq!(
        env.stat(Path::new("marker")).await?,
        None,
        "the file a killed command's child writes after a second"
    );
    Ok(())
}

async fn dropping_a_process_stops_it_and_what_it_started(env: Arc<dyn Env>) -> Outcome {
    let p: Box<dyn Process> = env.exec(starts_a_child(&*env)).await?;
    tokio::time::sleep(Duration::from_millis(200)).await;
    drop(p);
    tokio::time::sleep(Duration::from_millis(1500)).await;
    ensure_eq!(
        env.stat(Path::new("marker")).await?,
        None,
        "the file a dropped command's child writes after a second"
    );
    Ok(())
}

async fn kill_right_after_exec_stops_the_command(env: Arc<dyn Env>) -> Outcome {
    let mut p = env.exec(spec(&*env, &["sleep", "30"])).await?;
    p.kill();
    tokio::time::timeout(Duration::from_secs(5), p.wait())
        .await
        .map_err(|_| "wait did not return after a kill right after exec".to_string())??;
    Ok(())
}

async fn interrupt_ends_a_command_with_128_plus_2(env: Arc<dyn Env>) -> Outcome {
    let mut p = env.exec(spec(&*env, &["sleep", "30"])).await?;
    tokio::time::sleep(Duration::from_millis(200)).await;
    p.interrupt();
    let code = tokio::time::timeout(Duration::from_secs(5), p.wait())
        .await
        .map_err(|_| "wait did not return after interrupt".to_string())??;
    ensure_eq!(code, 130, "the exit code of an interrupted `sleep`");
    Ok(())
}

async fn exec_is_refused(env: Arc<dyn Env>) -> Outcome {
    ensure!(
        env.exec(spec(&*env, &["true"])).await.is_err(),
        "an env without commands ran one"
    );
    Ok(())
}

// Terminals.

async fn a_terminal_takes_input_and_prints_to_stdout(env: Arc<dyn Env>) -> Outcome {
    let mut s = spec(&*env, &["sh", "-c", "read x; echo \"got $x\""]);
    s.tty = Some(TtySize::new(24, 80));
    let out = s.stdout.clone();
    let mut p = env.exec(s).await?;
    let mut input = p
        .take_input()
        .ok_or("a command in a terminal gave no input".to_string())?;
    input.write(b"hi\r").await?;
    ensure_eq!(p.wait().await?, 0, "the exit code");
    let text = text(&*env, &out).await?;
    ensure!(
        text.contains("got hi"),
        "the terminal's output was {text:?}"
    );
    Ok(())
}

async fn a_tty_spec_is_refused(env: Arc<dyn Env>) -> Outcome {
    let mut s = spec(&*env, &["true"]);
    s.tty = Some(TtySize::new(24, 80));
    ensure!(
        env.exec(s).await.is_err(),
        "an env without terminals ran a command in one"
    );
    Ok(())
}

// Spawned programs.

async fn a_spawned_program_answers_and_stops(env: Arc<dyn Env>) -> Outcome {
    let mut spawned = env.spawn(SpawnSpec::new(["cat"])).await?;
    spawned.stdin.write_all(b"ping\n").await?;
    spawned.stdin.flush().await?;
    let mut back = [0u8; 5];
    spawned.stdout.read_exact(&mut back).await?;
    ensure_eq!(&back, b"ping\n", "what cat sent back");
    spawned.process.kill();
    tokio::time::timeout(Duration::from_secs(5), spawned.process.wait())
        .await
        .map_err(|_| "wait did not return after kill".to_string())??;
    Ok(())
}

async fn spawn_is_refused_as_unsupported(env: Arc<dyn Env>) -> Outcome {
    let kind = env
        .spawn(SpawnSpec::new(["cat"]))
        .await
        .err()
        .map(|e| e.kind());
    ensure_eq!(kind, Some(io::ErrorKind::Unsupported), "spawn's error");
    Ok(())
}

// Links.

async fn link(env: &dyn Env) -> Outcome {
    env.write(Path::new("target.txt"), b"t").await?;
    let code = run(env, spec(env, &["ln", "-s", "target.txt", "link"])).await?;
    ensure_eq!(code, 0, "the exit code of `ln -s`");
    Ok(())
}

async fn list_reports_a_link_and_stat_and_read_follow_it(env: Arc<dyn Env>) -> Outcome {
    link(&*env).await?;
    let listed = env
        .list(env.cwd())
        .await?
        .into_iter()
        .find(|e| e.name == "link")
        .map(|e| e.kind);
    ensure_eq!(
        listed,
        Some(FileKind::Symlink),
        "the link, as list gives it"
    );
    let stat = env.stat(Path::new("link")).await?.map(|s| (s.kind, s.len));
    ensure_eq!(stat, Some((FileKind::File, 1)), "stat of the link");
    ensure_eq!(
        env.read(Path::new("link")).await?,
        b"t".to_vec(),
        "read of the link"
    );
    Ok(())
}

async fn removing_a_link_leaves_its_target(env: Arc<dyn Env>) -> Outcome {
    link(&*env).await?;
    env.remove(Path::new("link"), false).await?;
    let listed: Vec<String> = env
        .list(env.cwd())
        .await?
        .into_iter()
        .map(|e| e.name)
        .collect();
    ensure!(
        !listed.contains(&"link".to_string()),
        "the link is still listed"
    );
    ensure_eq!(
        env.read(Path::new("target.txt")).await?,
        b"t".to_vec(),
        "the link's target"
    );
    Ok(())
}
