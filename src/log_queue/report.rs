use super::observation::DeliveryError;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

pub(super) struct Loss {
    pub submissions: Vec<usize>,
    pub preparation: bool,
}
type BatchSubmissions = Arc<[Vec<usize>]>;

/// A batch being uploaded.
pub(super) struct Upload {
    /// Each row's submissions, in batch order.
    pub submissions: BatchSubmissions,
    /// How many leading rows have been delivered so far.
    pub delivered: Arc<AtomicUsize>,
    /// Set once the batch must not be sent again, whether or not it was delivered.
    pub sent: Arc<AtomicBool>,
}

#[derive(Clone)]
pub(super) enum Outcome {
    Pending,
    Delivered,
    Failed(DeliveryError),
}

/// Outcomes recorded as a job progresses, so a job that is dropped part-way
/// can requeue exactly the submissions that have no outcome yet.
pub(super) struct Report {
    pub outcomes: Vec<Outcome>,
    pub losses: Vec<Loss>,
    pub ready: Vec<usize>,
    pub uploads: Vec<Upload>,
}
impl Report {
    pub fn new(count: usize) -> Self {
        Self {
            outcomes: vec![Outcome::Pending; count],
            losses: Vec::new(),
            ready: Vec::new(),
            uploads: Vec::new(),
        }
    }
    /// Settle rows whose request already succeeded or may not be repeated, so a
    /// job dropped mid-upload does not send them again.
    pub fn settle_sent(&mut self) {
        for upload in std::mem::take(&mut self.uploads) {
            let delivered = upload.delivered.load(Ordering::Acquire);
            for submissions in upload.submissions.iter().take(delivered) {
                self.settle(submissions.iter().copied());
            }
            if upload.sent.load(Ordering::Acquire) {
                let error = DeliveryError::new(anyhow::anyhow!(
                    "the upload was interrupted and may not be sent again"
                ));
                for submissions in upload.submissions.iter().skip(delivered) {
                    self.failed(submissions.clone(), &error, false);
                }
            }
        }
    }
    pub fn settle(&mut self, submissions: impl IntoIterator<Item = usize>) {
        for index in submissions {
            if matches!(self.outcomes[index], Outcome::Pending) {
                self.outcomes[index] = Outcome::Delivered;
                self.ready.push(index);
            }
        }
    }
    pub fn failed(&mut self, submissions: Vec<usize>, error: &DeliveryError, preparation: bool) {
        self.fail_submissions(&submissions, error);
        self.losses.push(Loss {
            submissions,
            preparation,
        });
    }

    pub fn fail_submissions(&mut self, submissions: &[usize], error: &DeliveryError) {
        for &index in submissions {
            if matches!(self.outcomes[index], Outcome::Pending) {
                self.ready.push(index);
            }
            self.outcomes[index] = Outcome::Failed(error.clone());
        }
    }
}
