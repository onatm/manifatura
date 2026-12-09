//! `MemoryStore` against the `Store` contract.

use std::sync::Arc;

use manifatura_core::testing::StoreChecks;
use manifatura_core::{MemoryStore, Store};

#[tokio::test]
async fn memory_store_keeps_the_store_contract() {
    let report = StoreChecks::new(|| {
        // One store for the check: "opening it again" is another handle on the same memory.
        let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
        move || store.clone()
    })
    .deletes()
    .run()
    .await;
    report.assert_passed();
    let (passed, skipped) = (report.passed().count(), report.skipped().count());
    assert_eq!((passed, skipped), (11, 2), "{report:?}");
}
