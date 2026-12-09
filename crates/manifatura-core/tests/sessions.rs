//! Sessions in one runtime fail on their own: a provider or a store that fails for one
//! session leaves the others running, and a session whose handles are all dropped finishes
//! its turn and then lets go of the store.

use std::sync::Arc;
use std::sync::atomic::{AtomicIsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use futures_util::StreamExt;
use futures_util::stream::BoxStream;
use manifatura_core::testing::{FailingStore, reply};
use manifatura_core::*;
use tokio::sync::Notify;

/// A provider that does what the conversation's first message says: `hang` answers only when
/// aborted, `panic` panics, `error` fails, `wait` answers once `gate` is opened, and anything
/// else answers "ok".
struct ByPrompt {
    gate: Arc<Notify>,
}

impl ByPrompt {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            gate: Arc::new(Notify::new()),
        })
    }
}

impl Provider for ByPrompt {
    fn stream(&self, req: ModelRequest, abort: Abort) -> BoxStream<'static, StreamEvent> {
        let first = req.messages.first().map(Message::text).unwrap_or_default();
        let gate = self.gate.clone();
        match first.as_str() {
            "panic" => panic!("the provider broke"),
            "error" => futures_util::stream::iter([StreamEvent::Done(Response::error(
                ErrorKind::Server,
                "the provider is down",
            ))])
            .boxed(),
            "hang" => futures_util::stream::once(async move {
                abort.aborted().await;
                StreamEvent::Done(reply(Vec::new(), StopReason::Aborted))
            })
            .boxed(),
            "wait" => futures_util::stream::once(async move {
                gate.notified().await;
                StreamEvent::Done(reply(vec![Content::text("done waiting")], StopReason::Stop))
            })
            .boxed(),
            _ => futures_util::stream::iter([StreamEvent::Done(reply(
                vec![Content::text("ok")],
                StopReason::Stop,
            ))])
            .boxed(),
        }
    }
}

fn runtime(p: Arc<dyn Provider>, store: Arc<dyn Store>) -> Runtime {
    Runtime::builder()
        .provider(p)
        .store(store)
        .model("m")
        .build()
}

#[tokio::test]
async fn a_provider_that_hangs_panics_or_fails_for_one_session_holds_up_no_other() {
    let rt = runtime(ByPrompt::new(), Arc::new(MemoryStore::new()));
    let agent = Agent::new("x");
    let hanging = rt.session(&agent, SessionId::from("hang"));
    let stuck = hanging.prompt("hang").await.unwrap();
    let panicked = rt
        .session(&agent, SessionId::from("panic"))
        .prompt("panic")
        .await
        .unwrap();
    let failed = rt
        .session(&agent, SessionId::from("error"))
        .prompt("error")
        .await
        .unwrap();

    let fine = rt.session(&agent, SessionId::from("fine"));
    let r = tokio::time::timeout(Duration::from_secs(5), async {
        fine.prompt("hi").await.unwrap().wait().await
    })
    .await
    .expect("a healthy session answers while the others misbehave");
    assert_eq!(r.unwrap().text, "ok");

    assert!(matches!(panicked.wait().await, Err(Error::Failed(m)) if m.contains("panicked")));
    assert!(matches!(failed.wait().await, Err(Error::Model(e)) if e.kind == ErrorKind::Server));
    // The hanging session is still running, and stops when asked.
    assert!(hanging.is_running());
    stuck.abort();
    assert!(matches!(stuck.wait().await, Err(Error::Aborted)));
}

#[tokio::test]
async fn a_store_that_fails_for_one_session_fails_no_other() {
    let store = Arc::new(FailingStore::new(MemoryStore::new()));
    store.break_session(&SessionId::from("broken"));
    let rt = runtime(ByPrompt::new(), store.clone());
    let agent = Agent::new("x");

    let broken = rt.session(&agent, SessionId::from("broken"));
    // Reading the session fails, as it is first opened, or its first write does.
    let e = match broken.prompt("hi").await {
        Err(e) => e,
        Ok(turn) => turn.wait().await.unwrap_err(),
    };
    assert!(matches!(e, Error::Store(_)), "{e:?}");

    let fine = rt.session(&agent, SessionId::from("fine"));
    assert_eq!(
        fine.prompt("hi").await.unwrap().wait().await.unwrap().text,
        "ok"
    );
    let kept = store.load(&SessionId::from("fine")).await.unwrap();
    assert!(
        kept.iter()
            .any(|e| matches!(&e.record, Record::Message { message } if message.text() == "ok"))
    );
}

/// A store that counts the claims it holds.
struct Counting {
    inner: MemoryStore,
    held: AtomicIsize,
}

#[async_trait]
impl Store for Counting {
    async fn append(&self, session: &SessionId, entries: &[Entry]) -> Result<(), StoreError> {
        self.inner.append(session, entries).await
    }
    async fn load(&self, session: &SessionId) -> Result<Vec<Entry>, StoreError> {
        self.inner.load(session).await
    }
    async fn list(&self) -> Result<Vec<SessionMeta>, StoreError> {
        self.inner.list().await
    }
    async fn claim(&self, _: &SessionId) -> Result<(), StoreError> {
        self.held.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
    async fn release(&self, _: &SessionId) {
        self.held.fetch_sub(1, Ordering::SeqCst);
    }
}

#[tokio::test]
async fn dropping_every_handle_mid_turn_finishes_the_turn_then_releases_the_claim() {
    let provider = ByPrompt::new();
    let store = Arc::new(Counting {
        inner: MemoryStore::new(),
        held: AtomicIsize::new(0),
    });
    let rt = runtime(provider.clone(), store.clone());
    let id = SessionId::from("dropped");
    let session = rt.session(&Agent::new("x"), id.clone());
    let turn = session.prompt("wait").await.unwrap();
    // Wait until the model call is under way, then let go of everything.
    tokio::time::timeout(Duration::from_secs(5), async {
        while store.held.load(Ordering::SeqCst) == 0 || !session.is_running() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    drop(turn);
    drop(session);
    assert_eq!(store.held.load(Ordering::SeqCst), 1, "still held mid-turn");

    provider.gate.notify_one();
    tokio::time::timeout(Duration::from_secs(5), async {
        while store.held.load(Ordering::SeqCst) != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the claim is released once the turn is done");
    // The turn finished: its reply is stored.
    let kept = store.load(&id).await.unwrap();
    assert!(kept.iter().any(
        |e| matches!(&e.record, Record::Message { message } if message.text() == "done waiting")
    ));
}

#[tokio::test]
async fn a_scripted_step_that_panics_fails_only_its_own_call() {
    let p = manifatura_core::testing::ScriptedProvider::new()
        .with(|_| panic!("step broke"))
        .text("still scripted");
    let rt = runtime(Arc::new(p.clone()), Arc::new(MemoryStore::new()));
    let agent = Agent::new("x");
    let first = rt.session(&agent, SessionId::from("a"));
    assert!(first.prompt("go").await.unwrap().wait().await.is_err());
    let second = rt.session(&agent, SessionId::from("b"));
    let r = second.prompt("go").await.unwrap().wait().await.unwrap();
    assert_eq!(r.text, "still scripted");
    assert_eq!(p.requests().len(), 2);
}
