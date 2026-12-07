use manifatura_core::{Abort, SessionId, ToolCall};
use manifatura_kit::{Action, Answer, ApprovalEvent, Approvals, Request};
use serde_json::json;

fn request() -> Request {
    Request::new(
        SessionId::from("s"),
        ToolCall {
            id: "c1".into(),
            name: "exec_command".into(),
            input: json!({"cmd": "make"}),
        },
    )
    .reason("why")
}

#[tokio::test]
async fn a_request_waits_until_any_client_answers_it() {
    let approvals = Approvals::new();
    let mut events = approvals.subscribe();
    let asking = {
        let a = approvals.clone();
        tokio::spawn(async move { a.ask(request(), &Abort::new()).await })
    };
    let ApprovalEvent::Requested(r) = events.recv().await.unwrap() else {
        panic!("expected a request")
    };
    assert_eq!(r.reason.as_deref(), Some("why"));
    assert_eq!(r.scope, "exec_command {\"cmd\":\"make\"}");
    assert_eq!(approvals.pending(), vec![r.clone()]);

    assert!(approvals.answer(&r.id, Answer::AllowAlways));
    assert!(
        !approvals.answer(&r.id, Answer::Deny(None)),
        "the first answer wins"
    );
    assert_eq!(asking.await.unwrap(), Answer::AllowAlways);
    assert!(matches!(
        events.recv().await.unwrap(),
        ApprovalEvent::Answered {
            answer: Answer::AllowAlways,
            ..
        }
    ));
    assert!(approvals.pending().is_empty());
}

#[tokio::test]
async fn an_abort_cancels_the_request_and_denies() {
    let approvals = Approvals::new();
    let mut events = approvals.subscribe();
    let abort = Abort::new();
    let asking = {
        let (a, abort) = (approvals.clone(), abort.clone());
        tokio::spawn(async move { a.ask(request(), &abort).await })
    };
    let ApprovalEvent::Requested(r) = events.recv().await.unwrap() else {
        panic!("expected a request")
    };
    abort.abort();
    assert!(matches!(asking.await.unwrap(), Answer::Deny(Some(_))));
    assert!(
        matches!(events.recv().await.unwrap(), ApprovalEvent::Cancelled { id, .. } if id == r.id)
    );
    assert!(!approvals.answer(&r.id, Answer::Allow));
}

#[tokio::test]
async fn an_action_that_is_not_a_tool_call_is_asked_about_the_same_way() {
    let approvals = Approvals::new();
    let mut events = approvals.subscribe();
    let action = Action::new("connect", json!({"host": "docs.rs", "port": 443}))
        .summary("connect to docs.rs:443")
        .grant(["docs.rs"]);
    let asking = {
        let a = approvals.clone();
        let action = action.clone();
        tokio::spawn(async move {
            a.ask(Request::new(SessionId::from("s"), action), &Abort::new())
                .await
        })
    };
    let ApprovalEvent::Requested(r) = events.recv().await.unwrap() else {
        panic!("expected a request")
    };
    assert_eq!(r.action, action);
    assert!(!r.action.is_call());
    assert_eq!(r.scope, "connect {\"host\":\"docs.rs\",\"port\":443}");
    approvals.answer(&r.id, Answer::Allow);
    assert_eq!(asking.await.unwrap(), Answer::Allow);
    // A client reads it as it was sent, the call id and empty fields left out.
    let sent = serde_json::to_value(&r.action).unwrap();
    assert_eq!(
        sent,
        json!({"name": "connect", "input": {"host": "docs.rs", "port": 443},
               "summary": "connect to docs.rs:443", "grants": ["docs.rs"]})
    );
}

#[test]
fn a_tool_call_is_an_action_named_by_its_tool() {
    let call = ToolCall {
        id: "c1".into(),
        name: "exec_command".into(),
        input: json!({"cmd": "make"}),
    };
    let action = Action::from(&call);
    assert_eq!(action.name, "exec_command");
    assert_eq!(action.call_id.as_deref(), Some("c1"));
    assert!(action.is_call() && action.grants.is_empty());
}
