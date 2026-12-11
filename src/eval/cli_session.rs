//! Bounded live CLI ordering; no retained per-run outcomes.
use super::{EvalRunError, EvalSummary, ReportError};
use crate::{Completion, EnqueueError, ExecutionError};
use futures::{
    future::{BoxFuture, Shared},
    FutureExt,
};
use std::{
    fmt,
    sync::{Arc, Mutex},
};
use tokio::sync::Notify;

/// Failure to configure or initialize a CLI session.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum BtInitError {
    #[error(transparent)]
    Client(#[from] crate::BraintrustError),
    #[error(transparent)]
    Execution(#[from] ExecutionError),
    #[error(transparent)]
    Admission(#[from] EnqueueError),
    #[error("invalid BT_EVAL_FILTER_PARSED: {0}")]
    Filters(#[source] serde_json::Error),
    #[error("invalid pattern in CLI filter {index}: {source}")]
    #[non_exhaustive]
    FilterPattern {
        index: usize,
        #[source]
        source: regex::Error,
    },
    #[error("failed to connect to CLI SSE {transport}: {source}")]
    #[non_exhaustive]
    Sse {
        transport: &'static str,
        #[source]
        source: std::io::Error,
    },
}

/// CLI run failure. Detailed computation/recording results remain available.
#[non_exhaustive]
pub enum BtEvalError<I, O, E = O> {
    Run(EvalRunError<I, O, E>),
    #[non_exhaustive]
    CaseFailures {
        summary: Box<EvalSummary<I, O, E>>,
    },
    /// A previous evaluation failed with terminate-on-failure enabled.
    Stopped,
}
impl<I, O, E> fmt::Debug for BtEvalError<I, O, E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Run(error) => f.debug_tuple("Run").field(error).finish(),
            Self::CaseFailures { summary } => f
                .debug_struct("CaseFailures")
                .field("failed_cases", &summary.failed_cases)
                .finish(),
            Self::Stopped => f.write_str("Stopped"),
        }
    }
}
impl<I, O, E> fmt::Display for BtEvalError<I, O, E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Run(error) => error.fmt(f),
            Self::CaseFailures { summary } => write!(
                f,
                "Evaluator '{}' failed with {} error(s)",
                summary.name, summary.failed_cases
            ),
            Self::Stopped => f.write_str("CLI evaluation session stopped after a previous failure"),
        }
    }
}
impl<I: 'static, O: 'static, E: 'static> std::error::Error for BtEvalError<I, O, E> {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Run(error) => Some(error),
            _ => None,
        }
    }
}
impl<I, O, E> From<EvalRunError<I, O, E>> for BtEvalError<I, O, E> {
    fn from(error: EvalRunError<I, O, E>) -> Self {
        Self::Run(error)
    }
}
impl<I, O, E> From<ExecutionError> for BtEvalError<I, O, E> {
    fn from(error: ExecutionError) -> Self {
        Self::Run(error.into())
    }
}
impl<I, O, E> From<EnqueueError> for BtEvalError<I, O, E> {
    fn from(error: EnqueueError) -> Self {
        Self::Run(error.into())
    }
}

/// Failure to join a CLI session or write its list output.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum BtFinishError {
    #[error(transparent)]
    Execution(#[from] ExecutionError),
    #[error(transparent)]
    Output(#[from] ReportError),
}

type Barrier = Shared<BoxFuture<'static, ()>>;
#[derive(Clone)]
pub(crate) struct Session {
    state: Arc<Mutex<State>>,
    changed: Arc<Notify>,
}
struct State {
    all_passed: bool,
    stopped_after: Option<u64>,
    next: u64,
    active: std::collections::BTreeSet<u64>,
    terminate: bool,
}
impl Session {
    pub fn new(terminate: bool) -> Self {
        Self {
            state: Arc::new(Mutex::new(State {
                all_passed: true,
                stopped_after: None,
                next: 0,
                active: Default::default(),
                terminate,
            })),
            changed: Arc::new(Notify::new()),
        }
    }
    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
    pub fn all_passed(&self) -> bool {
        self.state().all_passed
    }
    pub fn stopped(&self) -> bool {
        self.state().stopped_after.is_some()
    }
    pub fn should_skip(&self, sequence: u64) -> bool {
        self.state()
            .stopped_after
            .is_some_and(|failed| sequence > failed)
    }
    pub fn fail(&self) {
        let sequence = self.state().next;
        self.fail_at(sequence);
    }
    pub fn fail_at(&self, sequence: u64) {
        let mut state = self.state();
        state.all_passed = false;
        if state.terminate {
            state.stopped_after = Some(
                state
                    .stopped_after
                    .map_or(sequence, |previous| previous.min(sequence)),
            );
        }
    }
    /// Reserve call order before dispatching a CLI run.
    pub fn reserve<I, O, E>(&self) -> Result<(Barrier, Ticket), BtEvalError<I, O, E>> {
        let mut state = self.state();
        if state.stopped_after.is_some() {
            return Err(BtEvalError::Stopped);
        }
        if state.active.len() >= 1024 {
            return Err(BtEvalError::from(EnqueueError::Full));
        }
        let sequence = state.next;
        state.next = sequence
            .checked_add(1)
            .ok_or_else(|| BtEvalError::from(EnqueueError::Full))?;
        state.active.insert(sequence);
        let previous = self.barrier(sequence);
        Ok((
            previous,
            Ticket {
                session: self.clone(),
                completed: false,
                sequence,
            },
        ))
    }
    fn barrier(&self, cutoff: u64) -> Barrier {
        let session = self.clone();
        async move {
            loop {
                let changed = session.changed.notified();
                tokio::pin!(changed);
                changed.as_mut().enable();
                if session
                    .state()
                    .active
                    .first()
                    .is_none_or(|id| *id >= cutoff)
                {
                    return;
                }
                changed.await;
            }
        }
        .boxed()
        .shared()
    }
    pub fn tail(&self) -> Barrier {
        self.barrier(self.state().next)
    }
}
pub(crate) struct Ticket {
    session: Session,
    completed: bool,
    sequence: u64,
}
impl Ticket {
    pub fn sequence(&self) -> u64 {
        self.sequence
    }
    pub fn complete(mut self, failed: bool) {
        if failed {
            self.session.fail_at(self.sequence);
        }
        self.completed = true;
    }
}
impl Drop for Ticket {
    fn drop(&mut self) {
        if !self.completed {
            self.session.fail_at(self.sequence);
        }
        self.session.state().active.remove(&self.sequence);
        self.session.changed.notify_waiters();
    }
}
pub(crate) fn ready<T, E>(value: T) -> Completion<T, E> {
    let (sender, completion) = Completion::pair();
    let _ = sender.send(Ok(value));
    completion
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn retiring_a_successor_cannot_bypass_an_unfinished_predecessor() {
        let session = Session::new(false);
        let (_, first) = session.reserve::<(), (), ()>().unwrap();
        let (_, second) = session.reserve::<(), (), ()>().unwrap();
        drop(second);
        let mut tail = session.tail();
        assert!(futures::poll!(&mut tail).is_pending());
        first.complete(false);
        tail.await;
        assert!(!session.all_passed());
    }
    #[test]
    fn pending_tickets_are_bounded_and_release_capacity() {
        let session = Session::new(false);
        let mut tickets: Vec<_> = (0..1024)
            .map(|_| session.reserve::<(), (), ()>().unwrap().1)
            .collect();
        assert!(session.reserve::<(), (), ()>().is_err());
        tickets.pop().unwrap().complete(false);
        session.reserve::<(), (), ()>().unwrap().1.complete(false);
        for ticket in tickets {
            ticket.complete(false);
        }
        assert!(session.state().active.is_empty());
    }
}
