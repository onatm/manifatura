//! An `Env` that is not this machine: a Docker container, reached through the `docker` CLI.
//! The file tools and `exec_command` run unchanged; every read, write and command goes through
//! `docker exec`. `docs/environments.md` walks through it.
//!
//! - Paths are the container's: the workspace is `/workspace` in it, the scratch directory a
//!   `mktemp -d` in its `/tmp`.
//! - A command runs under a small `sh` wrapper that writes its output to the files the
//!   `ExecSpec` names, inside the container, and starts it in a session of its own with
//!   `setsid`, recording its process group id. Stopping the `docker exec` client would not stop
//!   the command, so `kill` and `interrupt` signal that group from a second `docker exec`.
//! - Missing files are `io::ErrorKind::NotFound`, as they are for `Local`.
//!
//! The example starts a `debian:stable-slim` container (removed when it ends), or uses a running
//! one named by `CONTAINER`, and runs a prompt in it:
//!
//! ```sh
//! MANIFATURA_MODEL=llamacpp/qwen3.5-9b cargo run --example container-env
//! CONTAINER=my-dev-box cargo run --example container-env -- "What is in the workspace?"
//! ```
//!
//! Its tests drive the tools with a scripted model, so they need Docker but no model:
//!
//! ```sh
//! cargo test -p manifatura-examples --example container-env
//! ```

use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;

use manifatura::tools::exec::Exec;
use manifatura::{
    Agent, DirEntry, Env, Event, ExecSpec, FileKind, Process, Runtime, SessionId, Stat,
    async_trait, providers, tools,
};
use tokio::io::AsyncWriteExt;

const DOCKER: &str = "docker";
const IMAGE: &str = "debian:stable-slim";
const WORKSPACE: &str = "/workspace";

/// A running container as an [`Env`]. It needs `sh` and GNU coreutils and findutils in the
/// container (`stat -c`, `find -printf`, `setsid` from util-linux), as Debian and Ubuntu
/// images have; BusyBox images (Alpine) spell some of these differently.
#[derive(Debug)]
struct Container {
    id: String,
    cwd: PathBuf,
    temp: PathBuf,
    /// Started by [`Container::start`], so removed when dropped.
    owned: bool,
}

impl Container {
    /// Starts a container from `image`, kept alive by `sleep infinity`, and removed when the
    /// `Container` is dropped. `--init` puts a small init in it that reaps the processes a
    /// killed command leaves behind.
    async fn start(image: &str) -> io::Result<Self> {
        let out = tokio::process::Command::new(DOCKER)
            .args(["run", "--detach", "--rm", "--init", "--workdir", WORKSPACE])
            .args([image, "sleep", "infinity"])
            .stdin(Stdio::null())
            .output()
            .await?;
        if !out.status.success() {
            return Err(io::Error::other(format!(
                "docker run: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
        let id = String::from_utf8_lossy(&out.stdout).trim().to_string();
        let mut container = Self::attach(&id, WORKSPACE).await?;
        container.owned = true;
        Ok(container)
    }

    /// Uses a running container, with `cwd` (created if missing) as the workspace and a fresh
    /// scratch directory.
    async fn attach(id: &str, cwd: &str) -> io::Result<Self> {
        let out = docker_sh(
            id,
            r#"mkdir -p -- "$1" && mktemp -d /tmp/mf-XXXXXX"#,
            &[cwd],
            None,
        )
        .await?;
        Ok(Self {
            id: id.to_string(),
            cwd: PathBuf::from(cwd),
            temp: PathBuf::from(String::from_utf8_lossy(&out).trim()),
            owned: false,
        })
    }

    /// Runs one of the scripts below on `path`, resolved against the workspace.
    async fn on(
        &self,
        script: &str,
        path: &Path,
        args: &[&str],
        input: Option<&[u8]>,
    ) -> io::Result<Vec<u8>> {
        let path = self.resolve(path);
        let mut all = vec![arg(&path)?];
        all.extend_from_slice(args);
        docker_sh(&self.id, script, &all, input).await
    }
}

impl Drop for Container {
    fn drop(&mut self) {
        if self.owned {
            let _ = std::process::Command::new(DOCKER)
                .args(["rm", "--force", &self.id])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }
}

// Exit codes the file scripts use for the errors the tools tell apart.
const NOT_FOUND: i32 = 10;
const IS_DIR: i32 = 11;
const NOT_DIR: i32 = 12;

/// The whole file.
const READ: &str = r#"[ -e "$1" ] || exit 10; [ -d "$1" ] && exit 11; exec cat -- "$1""#;
/// The file's length on the first line, then up to `$3` bytes from byte `$2` (1-based).
const READ_RANGE: &str = r#"[ -e "$1" ] || exit 10; [ -d "$1" ] && exit 11
wc -c < "$1"; tail -c +"$2" -- "$1" | head -c "$3""#;
/// The file's length on the first line, then its last `$2` bytes.
const READ_TAIL: &str = r#"[ -e "$1" ] || exit 10; [ -d "$1" ] && exit 11
wc -c < "$1"; tail -c "$2" -- "$1""#;
/// Standard input into the file, creating its parent directories.
const WRITE: &str = r#"[ -d "$1" ] && exit 11
mkdir -p -- "$(dirname -- "$1")" && cat > "$1""#;
/// `kind|size|mtime`, following links, as `Local` does.
const STAT: &str = r#"[ -e "$1" ] || exit 10; exec stat -L -c '%F|%s|%.9Y' -- "$1""#;
/// One `<type letter><name>` per entry, NUL-separated; entries that are links are reported as
/// links (`l`).
const LIST: &str = r#"[ -e "$1" ] || exit 10; [ -d "$1" ] || exit 12
exec find -H "$1" -mindepth 1 -maxdepth 1 -printf '%y%f\0'"#;
const REMOVE: &str = r#"[ -e "$1" ] || [ -L "$1" ] || exit 10
if [ -d "$1" ] && [ ! -L "$1" ]; then
  if [ "$2" = 1 ]; then exec rm -rf -- "$1"; else exec rmdir -- "$1"; fi
fi
exec rm -f -- "$1""#;

/// Runs a command: `$1` the process-group file, `$2` the directory, `$3` and `$4` the output
/// files, then the command. The output files are opened first (as fds 4 and 5, one open file
/// when they are the same, so the streams interleave), so a failed `cd` lands in them too.
/// `setsid` makes the command the leader of a new process group, whose id it writes to `$1`
/// before it `exec`s the command: that group is what `kill` signals. The command runs in the
/// foreground, not with `&`, which would start it with `SIGINT` ignored and `/dev/null` as
/// its input. The wrapper exits with its code, 128 + n for a signal, which `docker exec`
/// passes on.
const RUN: &str = r#"pgid=$1 dir=$2 out=$3 err=$4; shift 4
if [ "$out" = "$err" ]; then exec 4>"$out" 5>&4; else exec 4>"$out" 5>"$err"; fi
cd -- "$dir" 2>&5 || exit 1
setsid -w sh -c 'echo $$ > "$0" && exec "$@"' "$pgid" "$@" >&4 2>&5 4>&- 5>&-
code=$?
rm -f -- "$pgid"
exit $code"#;

/// Sends signal `$2` to the process group in `$1`, waiting up to 5 s for the file: a command
/// killed as it starts may not have written it yet.
const SIGNAL: &str = r#"i=0
while [ ! -s "$1" ]; do
  i=$((i + 1)); [ $i -gt 50 ] && exit 0
  sleep 0.1
done
kill -s "$2" -- "-$(cat -- "$1")""#;

/// Runs `script` with `sh -c` in the container. The arguments are passed as `$1`, `$2`, …,
/// so nothing is quoted into the script. Exit codes the scripts use map to `io::ErrorKind`s.
async fn docker_sh(
    id: &str,
    script: &str,
    args: &[&str],
    input: Option<&[u8]>,
) -> io::Result<Vec<u8>> {
    let mut child = tokio::process::Command::new(DOCKER)
        .args(["exec", "--interactive", id, "sh", "-c", script, "sh"])
        .args(args)
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    if let (Some(bytes), Some(mut stdin)) = (input, child.stdin.take()) {
        // A script that fails early stops reading; its exit code says why.
        let _ = stdin.write_all(bytes).await;
    }
    let out = child.wait_with_output().await?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    let path = args.first().copied().unwrap_or_default();
    match out.status.code() {
        Some(0) => Ok(out.stdout),
        Some(NOT_FOUND) => Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("{path}: no such file or directory"),
        )),
        Some(IS_DIR) => Err(io::Error::new(
            io::ErrorKind::IsADirectory,
            format!("{path}: is a directory"),
        )),
        Some(NOT_DIR) => Err(io::Error::new(
            io::ErrorKind::NotADirectory,
            format!("{path}: not a directory"),
        )),
        _ => Err(io::Error::other(format!(
            "in container {id}: {} ({})",
            stderr.trim(),
            out.status
        ))),
    }
}

/// A path as a `docker exec` argument, which must be UTF-8.
fn arg(path: &Path) -> io::Result<&str> {
    path.to_str().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{}: not UTF-8", path.display()),
        )
    })
}

/// Splits `<length>\n<bytes>`, what `READ_RANGE` and `READ_TAIL` print.
fn with_len(mut out: Vec<u8>) -> io::Result<(Vec<u8>, u64)> {
    let nl = out
        .iter()
        .position(|&b| b == b'\n')
        .ok_or_else(|| io::Error::other("no length"))?;
    let len = std::str::from_utf8(&out[..nl])
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .ok_or_else(|| io::Error::other("bad length"))?;
    out.drain(..=nl);
    Ok((out, len))
}

/// A command running in the container.
struct ContainerProcess {
    /// The `docker exec` client: it exits with the command's code.
    client: tokio::process::Child,
    container: String,
    /// The file holding the command's process group id, in the container.
    pgid: String,
    exit: Option<i32>,
}

impl ContainerProcess {
    /// Signals the command's process group, from another `docker exec`. `kill` cannot wait,
    /// so a thread runs it; `wait` returns once the signal has stopped the command.
    fn signal(&self, signal: &str) {
        if self.exit.is_some() {
            return; // Already exited: its group id may belong to something else now.
        }
        let mut cmd = std::process::Command::new(DOCKER);
        cmd.args(["exec", &self.container, "sh", "-c", SIGNAL, "sh"])
            .args([self.pgid.as_str(), signal])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        std::thread::spawn(move || cmd.status());
    }
}

#[async_trait]
impl Process for ContainerProcess {
    /// None: the command's pid is the container's, and known only to the wrapper.
    fn id(&self) -> Option<u32> {
        None
    }

    async fn wait(&mut self) -> io::Result<i32> {
        if let Some(code) = self.exit {
            return Ok(code);
        }
        let status = self.client.wait().await?;
        // The wrapper reports a signal as 128 + n; so does this, if the client itself was
        // killed.
        let code = status.code().unwrap_or_else(|| {
            use std::os::unix::process::ExitStatusExt;
            status.signal().map_or(-1, |s| 128 + s)
        });
        self.exit = Some(code);
        Ok(code)
    }

    fn kill(&mut self) {
        self.signal("KILL");
    }

    fn interrupt(&mut self) {
        self.signal("INT");
    }
}

/// A dropped command stops, with everything it started, as `kill` stops it.
impl Drop for ContainerProcess {
    fn drop(&mut self) {
        self.kill();
    }
}

#[async_trait]
impl Env for Container {
    fn cwd(&self) -> &Path {
        &self.cwd
    }

    fn temp_dir(&self) -> &Path {
        &self.temp
    }

    fn describe(&self) -> String {
        format!("docker container {}", &self.id[..self.id.len().min(12)])
    }

    /// Its paths are the container's: grep and glob walk them through `list` and `read`.
    fn is_local(&self) -> bool {
        false
    }

    async fn exec(&self, spec: ExecSpec) -> io::Result<Box<dyn Process>> {
        if spec.tty.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "this env has no terminals",
            ));
        }
        // `spec.unsandboxed` is ignored: the container is not a sandbox around another env,
        // so there is no outside for a command to run in.
        if spec.argv.is_empty() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "empty argv"));
        }
        let dir = self.resolve(spec.cwd.as_deref().unwrap_or(&self.cwd));
        let pgid = self
            .temp
            .join(format!("pgid-{}", &manifatura::new_id()[..12]));
        let mut cmd = tokio::process::Command::new(DOCKER);
        cmd.args(["exec", "--interactive"]);
        // Values show in this machine's process list while `docker exec` runs; a secret
        // belongs in the container's own environment instead.
        cmd.arg("--env").arg(format!("TMPDIR={}", arg(&self.temp)?));
        for (name, value) in &spec.env {
            cmd.arg("--env").arg(format!("{name}={value}"));
        }
        cmd.args([&self.id, "sh", "-c", RUN, "sh"])
            .args([arg(&pgid)?, arg(&dir)?])
            .args([
                arg(&self.resolve(&spec.stdout))?,
                arg(&self.resolve(&spec.stderr))?,
            ])
            .args(&spec.argv)
            .stdin(if spec.stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        let mut client = cmd.spawn()?;
        if let (Some(input), Some(mut pipe)) = (spec.stdin, client.stdin.take()) {
            // A command may exit without reading its input; that is not an error here.
            tokio::spawn(async move {
                let _ = pipe.write_all(&input).await;
            });
        }
        Ok(Box::new(ContainerProcess {
            client,
            container: self.id.clone(),
            pgid: arg(&pgid)?.to_string(),
            exit: None,
        }))
    }

    async fn read(&self, path: &Path) -> io::Result<Vec<u8>> {
        self.on(READ, path, &[], None).await
    }

    async fn read_range(&self, path: &Path, offset: u64, max: u64) -> io::Result<(Vec<u8>, u64)> {
        let from = (offset + 1).to_string();
        let out = self
            .on(READ_RANGE, path, &[&from, &max.to_string()], None)
            .await?;
        with_len(out)
    }

    async fn read_tail(&self, path: &Path, max: u64) -> io::Result<(Vec<u8>, u64)> {
        let out = self.on(READ_TAIL, path, &[&max.to_string()], None).await?;
        with_len(out)
    }

    async fn write(&self, path: &Path, bytes: &[u8]) -> io::Result<()> {
        self.on(WRITE, path, &[], Some(bytes)).await.map(drop)
    }

    async fn stat(&self, path: &Path) -> io::Result<Option<Stat>> {
        let out = match self.on(STAT, path, &[], None).await {
            Ok(out) => String::from_utf8_lossy(&out).trim().to_string(),
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        let bad = || io::Error::other(format!("unexpected stat output: {out}"));
        let mut fields = out.split('|');
        let (Some(kind), Some(len), Some(mtime)) = (fields.next(), fields.next(), fields.next())
        else {
            return Err(bad());
        };
        let kind = match kind {
            "regular file" | "regular empty file" => FileKind::File,
            "directory" => FileKind::Dir,
            "symbolic link" => FileKind::Symlink,
            _ => FileKind::Other,
        };
        // `%.9Y` is seconds with nine decimals.
        let (secs, nanos) = mtime.split_once('.').unwrap_or((mtime, "0"));
        let secs: u128 = secs.parse().map_err(|_| bad())?;
        let nanos: u128 = nanos.parse().map_err(|_| bad())?;
        Ok(Some(Stat {
            kind,
            len: len.parse().map_err(|_| bad())?,
            modified: secs * 1_000_000_000 + nanos,
        }))
    }

    async fn list(&self, path: &Path) -> io::Result<Vec<DirEntry>> {
        let out = self.on(LIST, path, &[], None).await?;
        let mut entries: Vec<DirEntry> = out
            .split(|&b| b == 0)
            .filter_map(|e| e.split_first())
            .map(|(kind, name)| DirEntry {
                name: String::from_utf8_lossy(name).into_owned(),
                kind: match kind {
                    b'f' => FileKind::File,
                    b'd' => FileKind::Dir,
                    b'l' => FileKind::Symlink,
                    _ => FileKind::Other,
                },
            })
            .collect();
        entries.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(entries)
    }

    async fn remove(&self, path: &Path, recursive: bool) -> io::Result<()> {
        let recursive = if recursive { "1" } else { "0" };
        self.on(REMOVE, path, &[recursive], None).await.map(drop)
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let prompt = std::env::args().skip(1).collect::<Vec<_>>().join(" ");
    let prompt = if prompt.is_empty() {
        "Write hello.sh, which prints the kernel's name and the distribution from \
         /etc/os-release, run it, and tell me what it printed."
            .into()
    } else {
        prompt
    };

    let container = match std::env::var("CONTAINER") {
        Ok(id) => Container::attach(&id, WORKSPACE).await?,
        Err(_) => Container::start(IMAGE).await?,
    };
    eprintln!("[{}]", container.describe());

    // The tools are the usual ones; only the env differs. Exec picks its shell by looking at
    // this machine, so name the container's.
    let exec = Exec::new().shell("/bin/bash");
    let agent = Agent::new("You are a coding agent working in a Linux container.")
        .tools(tools::file_tools())
        .tools(exec.tools())
        .hooks(exec.hooks());
    let rt = Runtime::builder()
        .provider(providers::from_env()?)
        .env(container)
        .build();

    let mut turn = rt.session(&agent, SessionId::new()).prompt(prompt).await?;
    while let Some(event) = turn.next_event().await {
        match event {
            Event::TextDelta { text, .. } => {
                print!("{text}");
                io::stdout().flush()?;
            }
            Event::ActionStarted { name, input, .. } => eprintln!("\n[{name}] {input}"),
            _ => {}
        }
    }
    turn.wait().await?;
    println!();
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use manifatura::serde_json::json;
    use manifatura::testing::ScriptedProvider;

    use super::*;

    /// Whether Docker runs here. Without it the tests pass without doing anything, unless
    /// `MANIFATURA_DOCKER_TESTS=1` (as in CI) says it must.
    fn docker() -> bool {
        let up = std::process::Command::new(DOCKER)
            .args(["info", "--format", "{{.ServerVersion}}"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if !up {
            assert!(
                std::env::var("MANIFATURA_DOCKER_TESTS").as_deref() != Ok("1"),
                "MANIFATURA_DOCKER_TESTS=1, but docker is not running"
            );
            eprintln!("skipped: docker is not running");
        }
        up
    }

    /// Whether a process whose command line contains `needle` runs in the container.
    async fn running(c: &Container, needle: &str) -> bool {
        let ps = r#"for p in /proc/[0-9]*; do tr '\0' ' ' < "$p/cmdline"; echo; done"#;
        let out = docker_sh(&c.id, ps, &[], None).await.unwrap();
        String::from_utf8_lossy(&out)
            .lines()
            // Leave out the scripts looking for it.
            .any(|l| l.starts_with(needle))
    }

    /// Waits up to 10 s for `needle` to start (`true`) or stop running.
    async fn until(c: &Container, needle: &str, up: bool) {
        for _ in 0..100 {
            if running(c, needle).await == up {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("`{needle}` running: expected {up}");
    }

    fn spec(c: &Container, argv: &[&str]) -> ExecSpec {
        ExecSpec {
            argv: argv.iter().map(|a| a.to_string()).collect(),
            stdout: c.temp_dir().join("out"),
            stderr: c.temp_dir().join("err"),
            ..Default::default()
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn keeps_the_env_contract() {
        if !docker() {
            return;
        }
        manifatura::testing::EnvChecks::new(|| async {
            manifatura::testing::Fresh::new(Container::start(IMAGE).await.unwrap())
        })
        .without_tty()
        .without_spawn()
        .run()
        .await
        .assert_passed();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn files_round_trip_and_report_what_is_missing() {
        if !docker() {
            return;
        }
        let c = Container::start(IMAGE).await.unwrap();
        let bytes: Vec<u8> = (0..=255).collect();
        c.write(Path::new("a/b/bin"), &bytes).await.unwrap();
        assert_eq!(
            c.read(Path::new("/workspace/a/b/bin")).await.unwrap(),
            bytes
        );
        let stat = c.stat(Path::new("a/b/bin")).await.unwrap().unwrap();
        assert_eq!((stat.kind, stat.len), (FileKind::File, 256));
        assert!(stat.modified > 1_600_000_000 * 1_000_000_000);
        assert_eq!(
            c.stat(Path::new("a")).await.unwrap().unwrap().kind,
            FileKind::Dir
        );
        assert_eq!(c.stat(Path::new("nope")).await.unwrap(), None);

        c.write(Path::new("t.txt"), b"0123456789").await.unwrap();
        let range = c.read_range(Path::new("t.txt"), 2, 3).await.unwrap();
        assert_eq!(range, (b"234".to_vec(), 10));
        let past = c.read_range(Path::new("t.txt"), 20, 3).await.unwrap();
        assert_eq!(past, (Vec::new(), 10));
        let tail = c.read_tail(Path::new("t.txt"), 4).await.unwrap();
        assert_eq!(tail, (b"6789".to_vec(), 10));

        let names: Vec<(String, FileKind)> = c
            .list(Path::new("."))
            .await
            .unwrap()
            .into_iter()
            .map(|e| (e.name, e.kind))
            .collect();
        assert_eq!(
            names,
            [
                ("a".into(), FileKind::Dir),
                ("t.txt".into(), FileKind::File)
            ]
        );

        let kind = |r: io::Result<Vec<u8>>| r.unwrap_err().kind();
        assert_eq!(
            kind(c.read(Path::new("nope")).await),
            io::ErrorKind::NotFound
        );
        assert_eq!(
            kind(c.read(Path::new("a")).await),
            io::ErrorKind::IsADirectory
        );
        let listed = c.list(Path::new("t.txt")).await.unwrap_err().kind();
        assert_eq!(listed, io::ErrorKind::NotADirectory);
        let missing = c.remove(Path::new("nope"), false).await.unwrap_err();
        assert_eq!(missing.kind(), io::ErrorKind::NotFound);

        assert!(c.remove(Path::new("a"), false).await.is_err(), "not empty");
        c.remove(Path::new("a"), true).await.unwrap();
        c.remove(Path::new("t.txt"), false).await.unwrap();
        assert!(c.list(Path::new(".")).await.unwrap().is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn exec_writes_output_in_the_container_and_reports_the_exit_code() {
        if !docker() {
            return;
        }
        let c = Container::start(IMAGE).await.unwrap();
        c.write(Path::new("sub/x"), b"").await.unwrap();
        let mut s = spec(
            &c,
            &[
                "sh",
                "-c",
                "echo $GREETING $TMPDIR $(pwd); cat; echo oops >&2; exit 3",
            ],
        );
        s.cwd = Some("sub".into());
        s.env = vec![("GREETING".into(), "hi there".into())];
        s.stdin = Some(b"from stdin".to_vec());
        let mut p = c.exec(s).await.unwrap();
        assert_eq!(p.wait().await.unwrap(), 3);
        let out = c.read(&c.temp_dir().join("out")).await.unwrap();
        let expected = format!("hi there {} /workspace/sub\nfrom stdin", c.temp.display());
        assert_eq!(String::from_utf8_lossy(&out), expected);
        let err = c.read(&c.temp_dir().join("err")).await.unwrap();
        assert_eq!(err, b"oops\n");

        // One file for both streams keeps them in order.
        let mut s = spec(&c, &["sh", "-c", "echo 1; echo 2 >&2; echo 3"]);
        s.stderr = s.stdout.clone();
        assert_eq!(c.exec(s).await.unwrap().wait().await.unwrap(), 0);
        let out = c.read(&c.temp_dir().join("out")).await.unwrap();
        assert_eq!(out, b"1\n2\n3\n");

        // A program or a directory that is not there fails as a shell says so: in the exit
        // code and the output, not as an error from `exec`.
        let missing = spec(&c, &["no-such-program"]);
        assert_eq!(c.exec(missing).await.unwrap().wait().await.unwrap(), 127);
        let mut nowhere = spec(&c, &["true"]);
        nowhere.cwd = Some("no-such-dir".into());
        assert_eq!(c.exec(nowhere).await.unwrap().wait().await.unwrap(), 1);
        let err = c.read(&c.temp_dir().join("err")).await.unwrap();
        assert!(String::from_utf8_lossy(&err).contains("no-such-dir"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn kill_and_interrupt_stop_the_command_and_what_it_started() {
        if !docker() {
            return;
        }
        let c = Container::start(IMAGE).await.unwrap();
        let mut p = c
            .exec(spec(&c, &["sh", "-c", "sleep 71 & sleep 72; echo done"]))
            .await
            .unwrap();
        until(&c, "sleep 72", true).await;
        p.kill();
        let code = tokio::time::timeout(Duration::from_secs(20), p.wait())
            .await
            .expect("the killed command did not exit")
            .unwrap();
        assert_eq!(code, 128 + 9);
        until(&c, "sleep 71", false).await;
        until(&c, "sleep 72", false).await;

        let mut p = c.exec(spec(&c, &["sleep", "73"])).await.unwrap();
        until(&c, "sleep 73", true).await;
        p.interrupt();
        let code = tokio::time::timeout(Duration::from_secs(20), p.wait())
            .await
            .expect("the interrupted command did not exit")
            .unwrap();
        assert_eq!(code, 128 + 2);

        // Killed before the wrapper has started: the signal waits for it.
        let mut p = c.exec(spec(&c, &["sleep", "74"])).await.unwrap();
        p.kill();
        let code = tokio::time::timeout(Duration::from_secs(20), p.wait())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(code, 128 + 9);
    }

    fn agent(exec: &Exec) -> Agent {
        Agent::new("test")
            .tools(tools::file_tools())
            .tools(exec.tools())
            .hooks(exec.hooks())
    }

    /// Every tool result of a turn, in order: (tool, output, is_error).
    async fn results(mut turn: manifatura::Turn) -> Vec<(String, String, bool)> {
        let mut out = Vec::new();
        while let Some(event) = turn.next_event().await {
            if let Event::ActionResult {
                name,
                output,
                is_error,
                ..
            } = event
            {
                out.push((name, output, is_error));
            }
        }
        // An aborted turn ends with an error; its results are what the tests look at.
        let _ = turn.wait().await;
        out
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_tools_work_in_the_container() {
        if !docker() {
            return;
        }
        let c = Arc::new(Container::start(IMAGE).await.unwrap());
        let patch = "*** Begin Patch\n*** Add File: notes/hello.txt\n+hello from the agent\n\
                     +second line\n*** End Patch\n";
        let p = ScriptedProvider::new()
            .call("apply_patch", json!({ "input": patch }))
            .call("read", json!({ "path": "notes/hello.txt" }))
            .call("grep", json!({ "pattern": "second" }))
            .call("glob", json!({ "pattern": "**/*.txt" }))
            .call(
                "exec_command",
                json!({ "cmd": "cat notes/hello.txt; echo \"$(uname -s) $PWD\"; exit 3" }),
            )
            .call(
                "exec_command",
                json!({ "cmd": "echo started; sleep 75", "yield_time_ms": 250 }),
            )
            // Ctrl-C takes a `docker exec` to deliver: give it longer than the default 250 ms.
            .call(
                "write_stdin",
                json!({ "session_id": 2, "chars": "\u{3}", "yield_time_ms": 10000 }),
            )
            .call("read", json!({ "path": "missing.txt" }))
            .text("done");
        let exec = Exec::new().shell("/bin/bash");
        let rt = Runtime::builder()
            .provider(p)
            .env(c.clone())
            .model("m")
            .build();
        let turn = rt
            .session(&agent(&exec), SessionId::new())
            .prompt("go")
            .await
            .unwrap();
        let r = results(turn).await;
        let names: Vec<&str> = r.iter().map(|(n, ..)| n.as_str()).collect();
        assert_eq!(
            names,
            [
                "apply_patch",
                "read",
                "grep",
                "glob",
                "exec_command",
                "exec_command",
                "write_stdin",
                "read"
            ]
        );
        for (name, output, is_error) in &r[..7] {
            assert!(!is_error, "{name}: {output}");
        }
        assert_eq!(
            c.read(Path::new("notes/hello.txt")).await.unwrap(),
            b"hello from the agent\nsecond line\n"
        );
        assert!(r[1].1.contains("hello from the agent"), "{}", r[1].1);
        assert!(
            r[2].1.contains("notes/hello.txt:2: second line"),
            "{}",
            r[2].1
        );
        assert!(r[3].1.contains("notes/hello.txt"), "{}", r[3].1);
        assert!(r[4].1.contains("Process exited with code 3"), "{}", r[4].1);
        assert!(
            r[4].1
                .ends_with("hello from the agent\nsecond line\nLinux /workspace\n"),
            "{}",
            r[4].1
        );
        assert!(
            r[5].1.contains("Process running with session ID 2"),
            "{}",
            r[5].1
        );
        assert!(
            r[6].1.contains("Process exited with code 130"),
            "{}",
            r[6].1
        );
        assert!(!running(&c, "sleep 75").await);
        let (_, missing, is_error) = &r[7];
        assert!(*is_error && missing.contains("file not found"), "{missing}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn aborting_the_turn_kills_its_command() {
        if !docker() {
            return;
        }
        let c = Arc::new(Container::start(IMAGE).await.unwrap());
        let p = ScriptedProvider::new()
            .call(
                "exec_command",
                json!({ "cmd": "sleep 76 & sleep 77", "yield_time_ms": 30000 }),
            )
            .text("never asked");
        let exec = Exec::new().shell("/bin/bash");
        let rt = Runtime::builder()
            .provider(p)
            .env(c.clone())
            .model("m")
            .build();
        let turn = rt
            .session(&agent(&exec), SessionId::new())
            .prompt("go")
            .await
            .unwrap();
        until(&c, "sleep 77", true).await;
        turn.abort();
        let r = tokio::time::timeout(Duration::from_secs(20), results(turn))
            .await
            .expect("the aborted turn did not end");
        assert!(r[0].2 && r[0].1.contains("aborted"), "{r:?}");
        until(&c, "sleep 76", false).await;
        until(&c, "sleep 77", false).await;
    }
}
