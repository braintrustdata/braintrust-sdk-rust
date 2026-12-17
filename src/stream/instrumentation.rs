//! Stream polling and span lifecycle, independent of provider accumulation.
use super::format::FormatAccumulator;
use super::StreamRecording;
use crate::{
    span::epoch_secs, Completion, DeliveryReceipt, SpanHandle, SpanLog, SpanType, WriteError,
};
use futures::Stream;
use serde::Serialize;
use std::{
    fmt,
    pin::Pin,
    task::{Context, Poll},
    time::{Duration, Instant},
};

const UPDATE_CHUNKS: usize = 10;
const UPDATE_INTERVAL: Duration = Duration::from_secs(1);

/// Yield the original stream items while recording output, usage and timing on
/// `span`, interpreting items as `recording.format()`.
///
/// Items may be raw JSON values or typed provider SDK chunks; anything that
/// serializes to the provider's JSON shape works. `metadata.provider` is logged
/// immediately. The span is recorded as `llm` unless its builder explicitly
/// selected a span type or opted out with `span_type(None)`.
/// `time_to_first_token` is measured from the span's start, so
/// start the span before sending the request. Provider errors are yielded
/// unchanged and their message is logged as the span's error.
///
/// Provider exhaustion submits the final span and returns immediately.
/// Call [`RecordedStream::finish`] to observe its delivery. Dropping the
/// stream early submits the partial output and final span.
///
/// ```no_run
/// use braintrust_sdk_rust::{wrap_stream_with_span, SpanHandle, StreamRecording};
/// use futures::{Stream, StreamExt};
///
/// async fn forward<E: std::fmt::Display>(
///     span: SpanHandle,
///     chunks: impl Stream<Item = Result<serde_json::Value, E>>,
/// ) -> Result<(), E> {
///     let recording = StreamRecording::openai_chat_completions();
///     let mut stream = wrap_stream_with_span(chunks, span, recording);
///     while let Some(chunk) = stream.next().await {
///         let _chunk = chunk?; // Forward each chunk to the caller.
///     }
///     Ok(())
/// }
/// ```
pub fn wrap_stream_with_span<S, T, E>(
    stream: S,
    span: SpanHandle,
    recording: StreamRecording,
) -> RecordedStream<S>
where
    S: Stream<Item = Result<T, E>>,
    T: Serialize,
    E: fmt::Display,
{
    drop(
        span.log_with_default_span_type(
            SpanLog::builder()
                .metadata_entry("provider", recording.provider())
                .build(),
            Some(SpanType::Llm),
        ),
    );
    let started = span.start_time().unwrap_or_else(epoch_secs);
    RecordedStream {
        inner: Box::pin(stream),
        recorder: Recorder {
            span: Some(span),
            state: FormatAccumulator::new(recording.format()),
            started,
            last_update: Instant::now(),
            ttft: false,
        },
        delivery: None,
    }
}

struct Recorder {
    span: Option<SpanHandle>,
    state: FormatAccumulator,
    /// Span start, in seconds since the Unix epoch.
    started: f64,
    last_update: Instant,
    ttft: bool,
}

impl Recorder {
    fn push(&mut self, item: &impl Serialize) {
        let Some(span) = &self.span else {
            return;
        };
        let value = match serde_json::to_value(item) {
            Ok(value) => value,
            Err(error) => {
                tracing::warn!(%error, "Stream item could not be recorded");
                return;
            }
        };
        let before = self.state.chunk_count();
        let produced = self.state.push(value);
        if produced && !self.ttft {
            self.ttft = true;
            let elapsed = (epoch_secs() - self.started).max(0.0);
            drop(
                span.log(
                    SpanLog::builder()
                        .metric("time_to_first_token", elapsed)
                        .build(),
                ),
            );
        }
        let count = self.state.chunk_count();
        if count == before {
            return; // keep-alive marker
        }
        if count.is_multiple_of(UPDATE_CHUNKS) || self.last_update.elapsed() > UPDATE_INTERVAL {
            if let Some(output) = self.state.partial_output() {
                drop(span.log(SpanLog {
                    output: Some(output),
                    ..Default::default()
                }));
            }
            self.last_update = Instant::now();
        }
    }

    fn fail(&self, error: &impl fmt::Display) {
        if let Some(span) = &self.span {
            drop(span.log(SpanLog::builder().error(error.to_string()).build()));
        }
    }

    // Submission is synchronous so Drop can finish accepted partial output too.
    fn finish(&mut self) -> Option<Completion<DeliveryReceipt, WriteError>> {
        let span = self.span.take()?;
        if let Some(log) = self.state.final_log() {
            drop(span.log(log));
        }
        Some(span.end())
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        drop(self.finish());
    }
}

/// A provider stream recorded on a span; see [`wrap_stream_with_span`].
///
/// Yields the inner stream's items unchanged. The span ends when the stream is
/// exhausted or dropped.
#[must_use = "streams do nothing unless polled; dropping ends the span"]
pub struct RecordedStream<S> {
    inner: Pin<Box<S>>,
    recorder: Recorder,
    delivery: Option<Completion<DeliveryReceipt, WriteError>>,
}

impl<S> fmt::Debug for RecordedStream<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RecordedStream")
            .field("finished", &self.delivery.is_some())
            .finish_non_exhaustive()
    }
}

impl<S> RecordedStream<S> {
    /// Stop reading the provider stream and observe the final span write.
    ///
    /// If the provider already reached EOF, this returns the completion for the
    /// write submitted at EOF. Otherwise it submits the partial output and ends
    /// the span immediately. Await the completion to confirm delivery or use
    /// [`Completion::submission`] to check admission.
    pub fn finish(mut self) -> Completion<DeliveryReceipt, WriteError> {
        // The recorder owns a span until finish() consumes it and stores the
        // returned completion in delivery.
        self.delivery
            .take()
            .or_else(|| self.recorder.finish())
            .expect("a recorded stream owns its span or its delivery completion")
    }
}

impl<S, T, E> Stream for RecordedStream<S>
where
    S: Stream<Item = Result<T, E>>,
    T: Serialize,
    E: fmt::Display,
{
    type Item = Result<T, E>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        if this.delivery.is_some() {
            return Poll::Ready(None);
        }
        match this.inner.as_mut().poll_next(cx) {
            Poll::Ready(Some(item)) => {
                match &item {
                    Ok(value) => this.recorder.push(value),
                    Err(error) => this.recorder.fail(error),
                }
                Poll::Ready(Some(item))
            }
            Poll::Pending => Poll::Pending,
            Poll::Ready(None) => {
                this.delivery = this.recorder.finish();
                Poll::Ready(None)
            }
        }
    }
}
