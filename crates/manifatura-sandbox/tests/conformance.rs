//! `Sandbox<Local>` against the `Env` contract.

#![cfg(any(target_os = "macos", target_os = "linux"))]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use manifatura_core::testing::{EnvChecks, Fresh};
use manifatura_sandbox::Sandbox;
use manifatura_tools::Local;

/// A new, empty workspace, removed when dropped.
struct Workspace(PathBuf);

impl Drop for Workspace {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn workspace() -> Workspace {
    static N: AtomicUsize = AtomicUsize::new(0);
    let n = N.fetch_add(1, Ordering::Relaxed);
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("mf-sbx-conf-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    Workspace(std::fs::canonicalize(dir).unwrap())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_sandbox_keeps_the_env_contract() {
    EnvChecks::new(|| async {
        let ws = workspace();
        Fresh::new(Sandbox::new(Local::new(&ws.0).unwrap()).unwrap()).keep(ws)
    })
    .run()
    .await
    .assert_passed();
}
