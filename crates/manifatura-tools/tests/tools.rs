use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use manifatura_agent::{DirEntry, Env, ExecSpec, Process, Stat, Tool, ToolCx, ToolResult};
use manifatura_tools::Local;
use manifatura_tools::*;
use serde_json::{Value, json};

struct Ws {
    dir: PathBuf,
    env: Arc<dyn Env>,
}

impl Ws {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("mf-tools-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let env: Arc<dyn Env> = Arc::new(Local::new(&dir).unwrap());
        Self {
            dir: std::fs::canonicalize(&dir).unwrap(),
            env,
        }
    }

    fn file(&self, rel: &str, text: &str) {
        let p = self.dir.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }

    fn text(&self, rel: &str) -> String {
        std::fs::read_to_string(self.dir.join(rel)).unwrap()
    }

    async fn call(&self, tool: &Tool, input: Value) -> ToolResult {
        tool.call(input, ToolCx::detached("c").with_env(self.env.clone()))
            .await
    }
}

impl Drop for Ws {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[tokio::test]
async fn read_numbers_lines_and_pages() {
    let ws = Ws::new("read");
    let read = read();
    let body: String = (1..=5).map(|i| format!("l{i}\n")).collect();
    ws.file("a.txt", &body);
    let r = ws
        .call(&read, json!({"path": "a.txt", "offset": 2, "limit": 2}))
        .await;
    assert!(!r.is_error);
    assert!(
        r.output.starts_with("     2\tl2\n     3\tl3\n"),
        "{}",
        r.output
    );
    assert!(r.output.contains("Use offset=4 to continue"));
    // A workspace path without its leading slash still resolves.
    let stripped = ws
        .dir
        .join("a.txt")
        .to_str()
        .unwrap()
        .trim_start_matches('/')
        .to_string();
    assert!(!ws.call(&read, json!({"path": stripped})).await.is_error);
    let r = ws.call(&read, json!({"path": "missing.txt"})).await;
    assert!(r.is_error && r.output.contains("not found"));
    let r = ws.call(&read, json!({"path": "."})).await;
    assert!(r.is_error && r.output.contains("directory"));
}

#[tokio::test]
async fn grep_and_glob_respect_gitignore() {
    let ws = Ws::new("search");
    ws.file(".gitignore", "target/\n");
    ws.file("src/main.rs", "fn main() {\n    println!(\"hello\");\n}\n");
    ws.file("src/lib.rs", "pub fn hello() {}\n");
    ws.file("target/out.rs", "hello from build output\n");
    let r = ws.call(&grep(), json!({"pattern": "hello"})).await;
    assert!(r.output.contains("src/main.rs:2:"), "{}", r.output);
    assert!(r.output.contains("src/lib.rs:1:"));
    assert!(!r.output.contains("target/"));
    let r = ws
        .call(
            &grep(),
            json!({"pattern": "HELLO", "ignore_case": true, "glob": "*.rs", "path": "src/lib.rs"}),
        )
        .await;
    assert_eq!(r.output.trim(), "src/lib.rs:1: pub fn hello() {}");
    let r = ws.call(&grep(), json!({"pattern": "("})).await;
    assert!(r.is_error);

    let r = ws.call(&glob(), json!({"pattern": "**/*.rs"})).await;
    let mut found: Vec<&str> = r.output.lines().collect();
    found.sort();
    assert_eq!(found, ["src/lib.rs", "src/main.rs"]);
}

#[tokio::test]
async fn script_tool_gets_json_on_stdin() {
    let ws = Ws::new("script");
    let t = ScriptTool::new(
        "shout",
        "Upper-case text.",
        json!({"type": "object", "properties": {"text": {"type": "string"}}}),
        vec!["sh".into(), "-c".into(), "tr a-z A-Z".into()],
    )
    .build();
    let r = ws.call(&t, json!({"text": "hi"})).await;
    assert_eq!(r.output, "{\"TEXT\":\"HI\"}");
    let fail = ScriptTool::new(
        "f",
        "fails",
        json!({"type": "object"}),
        vec!["sh".into(), "-c".into(), "echo bad >&2; exit 4".into()],
    )
    .build();
    let r = ws.call(&fail, json!({})).await;
    assert!(
        r.is_error && r.output.starts_with("exit code 4\nbad"),
        "{}",
        r.output
    );
}

#[test]
fn file_tools_offer_one_writer_and_no_shell() {
    let defaults = file_tools();
    assert_eq!(
        defaults.iter().map(Tool::name).collect::<Vec<_>>(),
        ["read", "grep", "glob", "apply_patch"]
    );
    assert_eq!(by_name(&["read", "apply_patch"]).unwrap().len(), 2);
    for name in ["edit", "bash", "exec_command", "write_stdin"] {
        assert!(by_name(&[name]).is_err());
    }
}

/// `Local`, but reporting itself as remote, so tools take their `Env`-only paths.
struct Remote(Local);

#[async_trait::async_trait]
impl Env for Remote {
    fn cwd(&self) -> &Path {
        self.0.cwd()
    }
    fn temp_dir(&self) -> &Path {
        self.0.temp_dir()
    }
    fn describe(&self) -> String {
        "remote (test)".into()
    }
    fn is_local(&self) -> bool {
        false
    }
    async fn exec(&self, spec: ExecSpec) -> std::io::Result<Box<dyn Process>> {
        self.0.exec(spec).await
    }
    async fn read(&self, path: &Path) -> std::io::Result<Vec<u8>> {
        self.0.read(path).await
    }
    async fn write(&self, path: &Path, bytes: &[u8]) -> std::io::Result<()> {
        self.0.write(path, bytes).await
    }
    async fn stat(&self, path: &Path) -> std::io::Result<Option<Stat>> {
        self.0.stat(path).await
    }
    async fn list(&self, path: &Path) -> std::io::Result<Vec<DirEntry>> {
        self.0.list(path).await
    }
    async fn remove(&self, path: &Path, recursive: bool) -> std::io::Result<()> {
        self.0.remove(path, recursive).await
    }
}

fn remote(name: &str) -> Ws {
    let mut ws = Ws::new(name);
    ws.env = Arc::new(Remote(Local::new(&ws.dir).unwrap()));
    ws
}

#[tokio::test]
async fn remote_glob_counts_every_match() {
    let ws = remote("remote-glob-many");
    for i in 0..503 {
        ws.file(&format!("f{i:03}.txt"), "");
    }
    let r = ws.call(&glob(), json!({"pattern": "*.txt"})).await;
    let lines: Vec<&str> = r.output.lines().collect();
    assert_eq!(lines.len(), 501, "{}", r.output);
    assert_eq!(lines[0], "f000.txt");
    assert_eq!(
        lines[500],
        "[3 more not shown; in path order; use a narrower pattern]"
    );

    // A short list is newest first, as with a local env.
    let ws = remote("remote-glob-few");
    ws.file("old.txt", "");
    std::thread::sleep(Duration::from_millis(20));
    ws.file("new.txt", "");
    let r = ws.call(&glob(), json!({"pattern": "*.txt"})).await;
    assert_eq!(r.output, "new.txt\nold.txt");
}

#[tokio::test]
async fn apply_patch_adds_updates_moves_and_deletes_or_changes_nothing() {
    let ws = Ws::new("patch");
    let patch = apply_patch_with_preview();
    assert!(patch.spec().format.is_text());
    ws.file("src/a.rs", "fn a() {\n    old();\n}\n");
    ws.file("gone.txt", "bye\n");
    ws.file("keep.txt", "keep\n");

    let r = ws
        .call(
            &patch,
            json!({ "input": "*** Begin Patch\n\
                *** Add File: notes/new.md\n+# New\n\
                *** Update File: src/a.rs\n*** Move to: src/b.rs\n@@ fn a() {\n-    old();\n+    new();\n\
                *** Delete File: gone.txt\n\
                *** End Patch" }),
        )
        .await;
    assert!(!r.is_error, "{}", r.output);
    assert_eq!(
        r.output,
        "Success. Updated the following files:\nA notes/new.md\nM src/b.rs\nD gone.txt"
    );
    assert_eq!(ws.text("notes/new.md"), "# New\n");
    let display = r.display.unwrap();
    assert_eq!(
        display["patch_v1"][1]["hunks"][0],
        json!({
            "old": 1, "new": 1, "lines": [" fn a() {", "-    old();", "+    new();", " }"]
        })
    );
    assert_eq!(display["patch_v1"][2]["hunks"][0]["lines"], json!(["-bye"]));
    assert_eq!(ws.text("src/b.rs"), "fn a() {\n    new();\n}\n");
    assert!(!ws.dir.join("src/a.rs").exists() && !ws.dir.join("gone.txt").exists());

    // The second update fails, so the first is not written either.
    let r = ws
        .call(
            &patch,
            json!({ "input": "*** Begin Patch\n\
                *** Update File: keep.txt\n@@\n-keep\n+changed\n\
                *** Update File: src/b.rs\n@@\n-missing();\n+x();\n\
                *** End Patch" }),
        )
        .await;
    assert!(
        r.is_error
            && r.output
                .contains("failed to find the expected lines in src/b.rs")
    );
    assert_eq!(ws.text("keep.txt"), "keep\n");
    assert!(r.display.is_none());

    let r = ws
        .call(
            &patch,
            json!({ "input": "*** Begin Patch\n*** Update File: nope.rs\n@@\n-a\n+b\n*** End Patch" }),
        )
        .await;
    assert!(r.is_error && r.output.contains("file not found: nope.rs"));
}

#[tokio::test]
async fn a_spawned_program_talks_over_its_pipes() {
    use manifatura_agent::{Env, SpawnSpec};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let dir = std::env::temp_dir().join(format!("mf-spawn-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let env = manifatura_tools::Local::new(&dir).unwrap();
    let mut spawned = env
        .spawn(
            SpawnSpec::new(["/bin/sh", "-c", "read line; echo \"got $line $GREETING\""])
                .env("GREETING", "hi"),
        )
        .await
        .unwrap();
    spawned.stdin.write_all(b"ping\n").await.unwrap();
    let mut out = BufReader::new(spawned.stdout).lines();
    let line = out.next_line().await.unwrap().unwrap();
    assert_eq!(line, "got ping hi");
    assert_eq!(spawned.process.wait().await.unwrap(), 0);
    let _ = std::fs::remove_dir_all(dir);
}
