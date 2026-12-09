//! `Local`, and `Sandbox<Local>`, against the `Env` contract.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use manifatura_core::testing::{EnvChecks, Fresh};
use manifatura_tools::Local;

/// A new, empty directory, removed when dropped.
struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        static N: AtomicUsize = AtomicUsize::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("mf-conf-{name}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(std::fs::canonicalize(dir).unwrap())
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn terminals(checks: EnvChecks) -> EnvChecks {
    if cfg!(feature = "pty") {
        checks
    } else {
        checks.without_tty()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn local_keeps_the_env_contract() {
    terminals(EnvChecks::new(|| async {
        let dir = TempDir::new("local");
        Fresh::new(Local::new(dir.path()).unwrap()).keep(dir)
    }))
    .run()
    .await
    .assert_passed();
}
