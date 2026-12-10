//! Scoped delivery observations shared by client and resource facades.
use crate::{
    Completion, EnqueueError, ExecutionError, FlushError, FlushFailure, FlushReport, WriteError,
};
use std::collections::{BTreeSet, HashSet};
use std::sync::{Arc, Mutex, Weak};
use tokio::sync::oneshot;

/// Cumulative counts of rows the log queue discarded instead of uploading.
///
/// Counts only grow over the life of the client, so callers can export them as
/// monotonic counters.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct DroppedRows {
    /// Rejected because the queue was full or already closed.
    pub queue_full: u64,
    /// Discarded because the row could not be prepared or serialized for upload.
    pub preparation_failed: u64,
    /// Discarded after an upload failed and any retries were exhausted.
    pub upload_failed: u64,
}

#[derive(Clone, Debug)]
pub(crate) struct DeliveryError {
    shared: Arc<crate::DeliveryError>,
}
impl DeliveryError {
    pub(crate) fn new(source: anyhow::Error) -> Self {
        Self {
            shared: Arc::new(crate::DeliveryError { source }),
        }
    }
    pub fn write_error(&self) -> WriteError {
        WriteError::Delivery(self.shared.clone())
    }
}
pub(crate) type Notification = (
    oneshot::Sender<Result<FlushReport, FlushError>>,
    Result<FlushReport, FlushError>,
);
struct Waiter {
    shutdown: bool,
    cutoff: u64,
    delivered: u64,
    failed: u64,
    error: Option<WriteError>,
    sender: oneshot::Sender<Result<FlushReport, FlushError>>,
}
/// The first failure among writes admitted to, or rejected by, a scope after
/// the watch opened. Unlike a flush, it keeps failures of writes that finished
/// before anyone asked about them.
#[derive(Default)]
pub(crate) struct FailureWatch {
    state: Mutex<WatchState>,
}
#[derive(Default)]
struct WatchState {
    pending: HashSet<u64>,
    error: Option<WriteError>,
}
impl FailureWatch {
    /// The first recorded failure, if any.
    pub(crate) fn error(&self) -> Option<WriteError> {
        self.state.lock().unwrap().error.clone()
    }
    fn fail(&self, error: &WriteError) {
        self.state
            .lock()
            .unwrap()
            .error
            .get_or_insert_with(|| error.clone());
    }
}

#[derive(Default)]
struct State {
    pending: BTreeSet<u64>,
    waiters: Vec<Waiter>,
    watches: Vec<Weak<FailureWatch>>,
    drops: DroppedRows,
    closed: bool,
    terminal: Option<ExecutionError>,
}
pub(crate) struct Observation {
    parent: Option<Arc<Observation>>,
    state: Mutex<State>,
}
impl Observation {
    pub fn new(parent: Option<Arc<Self>>) -> Self {
        Self {
            parent,
            state: Mutex::new(State::default()),
        }
    }
    pub fn includes(&self, target: &Arc<Self>) -> bool {
        std::ptr::eq(self, Arc::as_ptr(target))
            || self.parent.as_ref().is_some_and(|p| p.includes(target))
    }
    pub fn closed(&self) -> bool {
        self.state.lock().unwrap().closed || self.parent.as_ref().is_some_and(|p| p.closed())
    }
    fn terminal(&self) -> Option<ExecutionError> {
        self.state
            .lock()
            .unwrap()
            .terminal
            .or_else(|| self.parent.as_ref().and_then(|p| p.terminal()))
    }
    pub fn root(&self) -> &Self {
        self.parent.as_deref().map_or(self, Self::root)
    }

    pub fn close(&self) {
        self.state.lock().unwrap().closed = true;
    }

    pub fn time_out(&self) {
        self.state.lock().unwrap().terminal = Some(ExecutionError::TimedOut);
    }

    /// Watch writes admitted to or rejected by this scope from now on.
    pub fn watch(&self) -> Arc<FailureWatch> {
        let watch = Arc::new(FailureWatch::default());
        let mut state = self.state.lock().unwrap();
        state.watches.retain(|watch| watch.strong_count() > 0);
        state.watches.push(Arc::downgrade(&watch));
        watch
    }
    fn live_watches(state: &State) -> impl Iterator<Item = Arc<FailureWatch>> + '_ {
        state.watches.iter().filter_map(Weak::upgrade)
    }

    pub fn accept(&self, sequence: u64) {
        let mut state = self.state.lock().unwrap();
        state.pending.insert(sequence);
        for watch in Self::live_watches(&state) {
            watch.state.lock().unwrap().pending.insert(sequence);
        }
        drop(state);
        if let Some(parent) = &self.parent {
            parent.accept(sequence);
        }
    }
    #[cfg(test)]
    pub fn finish(
        &self,
        sequence: u64,
        error: Option<&DeliveryError>,
        preparation: u64,
        upload: u64,
    ) {
        {
            let mut state = self.state.lock().unwrap();
            state.drops.preparation_failed += preparation;
            state.drops.upload_failed += upload;
        }
        self.finish_write(sequence, error.map(DeliveryError::write_error).as_ref());
    }
    #[cfg(test)]
    pub fn finish_write(&self, sequence: u64, error: Option<&WriteError>) {
        let mut notifications = Vec::new();
        self.retire(sequence, error, &mut notifications);
        for (sender, result) in notifications {
            let _ = sender.send(result);
        }
    }
    pub fn retire(
        &self,
        sequence: u64,
        error: Option<&WriteError>,
        notifications: &mut Vec<Notification>,
    ) {
        let mut state = self.state.lock().unwrap();
        if !state.pending.remove(&sequence) {
            return;
        }
        for watch in Self::live_watches(&state) {
            let watched = watch.state.lock().unwrap().pending.remove(&sequence);
            if let (true, Some(error)) = (watched, error) {
                watch.fail(error);
            }
        }
        let waiters = std::mem::take(&mut state.waiters);
        for mut waiter in waiters {
            if waiter.sender.is_closed() {
                continue;
            }
            if sequence <= waiter.cutoff {
                if let Some(error) = error {
                    waiter.failed += 1;
                    if waiter.error.is_none() {
                        waiter.error = Some(error.clone());
                    }
                } else {
                    waiter.delivered += 1;
                }
            }
            if state.pending.range(..=waiter.cutoff).next().is_none() {
                let result = match waiter.error {
                    Some(WriteError::Delivery(cause)) => Err(FlushError::Delivery(FlushFailure {
                        failed: waiter.failed,
                        cause,
                    })),
                    Some(WriteError::Execution(error)) => Err(FlushError::Execution(error)),
                    Some(WriteError::Admission(error)) => Err(FlushError::Admission(error)),
                    // Invalid scores are rejected before a write is queued, so
                    // no retired write carries one.
                    Some(WriteError::InvalidScore(_)) | None => Ok(FlushReport {
                        delivered: waiter.delivered,
                    }),
                };
                notifications.push((waiter.sender, result));
            } else {
                state.waiters.push(waiter);
            }
        }
        drop(state);
        if let Some(parent) = &self.parent {
            parent.retire(sequence, error, notifications);
        }
    }
    pub fn record_loss(&self, preparation: bool, visited: &mut HashSet<usize>) {
        if !visited.insert(self as *const Self as usize) {
            return;
        }
        let mut state = self.state.lock().unwrap();
        if preparation {
            state.drops.preparation_failed += 1;
        } else {
            state.drops.upload_failed += 1;
        }
        drop(state);
        if let Some(parent) = &self.parent {
            parent.record_loss(preparation, visited);
        }
    }
    /// Report a write rejected before admission, such as for an invalid score,
    /// to live watches. Nothing was reserved or queued, so no row is counted.
    pub fn reject(&self, error: &WriteError) {
        let state = self.state.lock().unwrap();
        for watch in Self::live_watches(&state) {
            watch.fail(error);
        }
        drop(state);
        if let Some(parent) = &self.parent {
            parent.reject(error);
        }
    }
    /// Count a write rejected at admission.
    pub fn queue_full(&self, error: EnqueueError) {
        let mut state = self.state.lock().unwrap();
        state.drops.queue_full += 1;
        for watch in Self::live_watches(&state) {
            watch.fail(&WriteError::Admission(error));
        }
        drop(state);
        if let Some(parent) = &self.parent {
            parent.queue_full(error);
        }
    }
    pub fn dropped_rows(&self) -> DroppedRows {
        self.state.lock().unwrap().drops
    }
    pub fn len(&self) -> usize {
        self.state.lock().unwrap().pending.len()
    }
    pub fn barrier(&self, cutoff: u64, shutdown: bool) -> Completion<FlushReport, FlushError> {
        let (sender, mut completion) = Completion::pair();
        let terminal = self.terminal();
        let closed = self.closed();
        let mut state = self.state.lock().unwrap();
        state.waiters.retain(|w| !w.sender.is_closed());
        if let Some(error) = terminal {
            completion.record_issuance(Err(error.into()));
        } else if closed && !shutdown {
            completion.record_issuance(Err(EnqueueError::Closed.into()));
        } else if (shutdown && state.waiters.iter().any(|w| w.shutdown))
            || (!shutdown && state.waiters.len() >= 1024)
        {
            completion.record_issuance(Err(EnqueueError::Full.into()));
        } else if state.pending.range(..=cutoff).next().is_none() {
            let _ = sender.send(Ok(FlushReport::default()));
        } else {
            state.waiters.push(Waiter {
                shutdown,
                cutoff,
                delivered: 0,
                failed: 0,
                error: None,
                sender,
            });
        }
        completion
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn failed() -> WriteError {
        DeliveryError::new(anyhow::anyhow!("rejected")).write_error()
    }

    #[test]
    fn a_watch_keeps_failures_of_writes_admitted_or_rejected_after_it_opened() {
        let observation = Observation::new(None);
        observation.accept(1);
        let watch = observation.watch();
        observation.retire(1, Some(&failed()), &mut Vec::new());
        assert!(watch.error().is_none(), "write 1 started before the watch");

        observation.accept(2);
        observation.retire(2, None, &mut Vec::new());
        assert!(watch.error().is_none());
        observation.accept(3);
        observation.retire(3, Some(&failed()), &mut Vec::new());
        assert!(matches!(watch.error(), Some(WriteError::Delivery(_))));

        let rejected = observation.watch();
        observation.queue_full(EnqueueError::Closed);
        assert!(matches!(
            rejected.error(),
            Some(WriteError::Admission(EnqueueError::Closed))
        ));
    }

    #[test]
    fn a_parent_watch_sees_failures_of_its_child_scopes() {
        let parent = Arc::new(Observation::new(None));
        let child = Observation::new(Some(parent.clone()));
        let watch = parent.watch();
        child.accept(1);
        child.retire(1, Some(&failed()), &mut Vec::new());
        assert!(watch.error().is_some());
    }
}
