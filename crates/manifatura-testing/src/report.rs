//! What a run of conformance checks found, and how each check is run.

use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::time::Duration;

use futures_util::FutureExt;
use futures_util::future::BoxFuture;

/// How long one check may take before it fails as hung.
pub(crate) const CHECK_LIMIT: Duration = Duration::from_secs(30);

/// What a run of [`EnvChecks`](crate::EnvChecks) or [`StoreChecks`](crate::StoreChecks) found:
/// each check passed, failed or was skipped.
#[derive(Clone, Debug, Default)]
pub struct Report {
    passed: Vec<String>,
    failures: Vec<Failure>,
    skipped: Vec<Skipped>,
}

/// A check that failed, and why.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Failure {
    /// The check's name.
    pub check: String,
    /// What it found.
    pub reason: String,
}

/// A check that did not run, and why.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Skipped {
    /// The check's name.
    pub check: String,
    /// Why it did not run.
    pub reason: String,
}

impl Report {
    /// Panics with every failed check and why: for a `#[test]`.
    #[track_caller]
    pub fn assert_passed(&self) {
        if self.failures.is_empty() {
            return;
        }
        let list: Vec<String> = self
            .failures
            .iter()
            .map(|f| format!("- {}: {}", f.check, f.reason))
            .collect();
        panic!(
            "{} of {} checks failed:\n{}",
            self.failures.len(),
            self.passed.len() + self.failures.len(),
            list.join("\n")
        );
    }

    /// The checks that passed, by name.
    pub fn passed(&self) -> impl Iterator<Item = &str> {
        self.passed.iter().map(String::as_str)
    }

    /// The checks that failed.
    pub fn failures(&self) -> impl Iterator<Item = &Failure> {
        self.failures.iter()
    }

    /// The checks that did not run.
    pub fn skipped(&self) -> impl Iterator<Item = &Skipped> {
        self.skipped.iter()
    }

    pub(crate) fn skip(&mut self, check: &str, reason: impl Into<String>) {
        self.skipped.push(Skipped {
            check: check.into(),
            reason: reason.into(),
        });
    }

    /// Runs one check, catching a panic and a hang as failures.
    pub(crate) async fn run(&mut self, check: &str, body: impl Future<Output = Outcome>) {
        let caught = AssertUnwindSafe(body).catch_unwind();
        let outcome = match tokio::time::timeout(CHECK_LIMIT, caught).await {
            Ok(Ok(outcome)) => outcome,
            Ok(Err(panic)) => Err(Fail::Failed(format!(
                "panicked: {}",
                panic_message(panic.as_ref())
            ))),
            Err(_) => Err(Fail::Failed(format!(
                "did not finish within {}s",
                CHECK_LIMIT.as_secs()
            ))),
        };
        match outcome {
            Ok(()) => self.passed.push(check.into()),
            Err(Fail::Failed(reason)) => self.failures.push(Failure {
                check: check.into(),
                reason,
            }),
            Err(Fail::Skipped(reason)) => self.skip(check, reason),
        }
    }
}

/// A panic's message, when it has one.
fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "a panic with no message".to_string()
    }
}

/// How a check ended, when it did not pass.
pub(crate) enum Fail {
    Failed(String),
    Skipped(String),
}

impl From<String> for Fail {
    fn from(reason: String) -> Self {
        Fail::Failed(reason)
    }
}

impl From<std::io::Error> for Fail {
    fn from(e: std::io::Error) -> Self {
        Fail::Failed(format!("unexpected error: {e} ({:?})", e.kind()))
    }
}

pub(crate) type Outcome = Result<(), Fail>;

/// A check's body, boxed so checks fit in one list.
pub(crate) type Check<T> = fn(T) -> BoxFuture<'static, Outcome>;

/// Fails the check with a message unless `cond` holds.
macro_rules! ensure {
    ($cond:expr, $($msg:tt)+) => {
        if !$cond {
            return Err($crate::report::Fail::Failed(format!($($msg)+)));
        }
    };
}

/// Fails the check unless `left == right`, saying what was compared.
macro_rules! ensure_eq {
    ($left:expr, $right:expr, $what:expr) => {{
        let (left, right) = (&$left, &$right);
        if left != right {
            return Err($crate::report::Fail::Failed(format!(
                "{}: got {:?}, expected {:?}",
                $what, left, right
            )));
        }
    }};
}

pub(crate) use {ensure, ensure_eq};
