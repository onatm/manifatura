//! `JsonlStore` against the `Store` contract.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use manifatura_core::Store;
use manifatura_core::testing::StoreChecks;
use manifatura_store::JsonlStore;

/// A new, empty directory, removed when the last handle on it is dropped.
struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[tokio::test]
async fn jsonl_store_keeps_the_store_contract() {
    let report = StoreChecks::new(|| {
        static N: AtomicUsize = AtomicUsize::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("mf-store-conf-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let dir = Arc::new(TempDir(dir));
        // Each handle is a new store on the directory, as another process would open it.
        move || Arc::new(JsonlStore::new(&dir.0).unwrap()) as Arc<dyn Store>
    })
    .deletes()
    .shared()
    .run()
    .await;
    report.assert_passed();
    assert_eq!(report.passed().count(), 12, "{report:?}");
}
