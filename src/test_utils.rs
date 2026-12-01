use std::sync::{Arc, Mutex};

use async_trait::async_trait;

use crate::log_queue::Credential;
use crate::span::{SpanBuilder, SpanHandle};
use crate::types::{ParentSpanInfo, SpanPayload};

use crate::span::SpanSubmitter;

#[derive(Clone, Default)]
pub(crate) struct TestSpanCollector {
    inner: Arc<Mutex<Vec<CapturedSpan>>>,
}

impl TestSpanCollector {
    pub fn push(&self, span: CapturedSpan) {
        self.inner.lock().unwrap().push(span);
    }

    pub fn spans(&self) -> Vec<CapturedSpan> {
        self.inner.lock().unwrap().clone()
    }

    #[allow(dead_code)]
    pub fn len(&self) -> usize {
        self.inner.lock().unwrap().len()
    }

    #[allow(dead_code)]
    pub fn clear(&self) {
        self.inner.lock().unwrap().clear();
    }
}

#[derive(Clone, Debug)]
pub(crate) struct CapturedSpan {
    #[allow(dead_code)]
    pub token: String,
    pub payload: SpanPayload,
    pub parent: Option<ParentSpanInfo>,
}

#[derive(Clone)]
pub(crate) struct MockBraintrustClient {
    collector: TestSpanCollector,
}

impl MockBraintrustClient {
    pub fn new() -> (Arc<Self>, TestSpanCollector) {
        let collector = TestSpanCollector::default();
        let submitter = Arc::new(Self {
            collector: collector.clone(),
        });
        (submitter, collector)
    }
}

#[async_trait]
impl SpanSubmitter for MockBraintrustClient {
    fn submit(
        &self,
        credential: Credential,
        payload: SpanPayload,
        parent_info: Option<ParentSpanInfo>,
        outcome: Option<crate::internal::write_outcome::WriteOutcome>,
    ) -> crate::Completion<crate::DeliveryReceipt, crate::WriteError> {
        let Credential::Token(token) = credential else {
            panic!("expected a static test credential");
        };
        self.collector.push(CapturedSpan {
            token: token.to_string(),
            payload,
            parent: parent_info,
        });
        let (sender, completion) = crate::Completion::pair();
        let _ = crate::internal::write_outcome::WriteResponder::new(sender, outcome)
            .send(Ok(crate::DeliveryReceipt::new()));
        completion
    }

    fn flush(&self) -> crate::Completion<crate::FlushReport, crate::FlushError> {
        let (sender, completion) = crate::Completion::pair();
        let _ = sender.send(Ok(crate::FlushReport::default()));
        completion
    }
}

pub(crate) fn mock_span_builder() -> (SpanBuilder<MockBraintrustClient>, TestSpanCollector) {
    let (submitter, collector) = MockBraintrustClient::new();
    let builder = SpanBuilder::new(submitter, "test-token", "org-id");
    (builder, collector)
}

pub(crate) fn build_test_span() -> (SpanHandle<MockBraintrustClient>, TestSpanCollector) {
    let (builder, collector) = mock_span_builder();
    (builder.build(), collector)
}
