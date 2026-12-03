//! Writes started on one resource, in call order, so a later write can wait for
//! earlier ones and a flush covers every write started before it.
use std::sync::Arc;

/// Writes still being submitted, so a flush covers every write started before
/// it, including ones waiting for registration.
#[derive(Default)]
pub(crate) struct Writes {
    state: std::sync::Mutex<(u64, std::collections::BTreeSet<u64>)>,
    finished: tokio::sync::Notify,
}
impl Writes {
    pub(crate) fn start(self: &Arc<Self>) -> Write {
        let mut state = self.state.lock().unwrap();
        let id = state.0;
        state.0 += 1;
        state.1.insert(id);
        Write(self.clone(), id)
    }
    /// Identifies the writes started so far.
    pub(crate) fn cutoff(&self) -> u64 {
        self.state.lock().unwrap().0
    }
    /// Wait until every write started before `cutoff` has been submitted.
    pub(crate) async fn wait(&self, cutoff: u64) {
        loop {
            let finished = self.finished.notified();
            tokio::pin!(finished);
            finished.as_mut().enable();
            if self
                .state
                .lock()
                .unwrap()
                .1
                .first()
                .is_none_or(|id| *id >= cutoff)
            {
                return;
            }
            finished.await;
        }
    }
}
/// Held by a write until its row has been submitted, however it ends.
pub(crate) struct Write(Arc<Writes>, u64);
impl Write {
    /// This write's position in call order.
    pub(crate) fn index(&self) -> u64 {
        self.1
    }
    /// Wait until every write started before this one has been submitted.
    pub(crate) async fn wait_for_earlier(&self) {
        self.0.wait(self.1).await;
    }
}
impl Drop for Write {
    fn drop(&mut self) {
        self.0.state.lock().unwrap().1.remove(&self.1);
        self.0.finished.notify_waiters();
    }
}
