//! Recording of streamed LLM responses on spans.
//!
//! [`wrap_stream_with_span`] yields a provider stream's items unchanged while
//! logging the assembled output, usage metrics, `time_to_first_token`, and
//! `metadata.model`/`metadata.provider` on a span. [`StreamRecording`] selects
//! the item format; [`ChatCompletionAccumulator`] assembles OpenAI Chat
//! Completions chunks without a span.
mod accumulator;
mod format;
mod instrumentation;
mod provider;
#[cfg(test)]
mod tests;
mod types;

use accumulator::Accumulator;
pub use format::{StreamFormat, StreamRecording};
pub use instrumentation::{wrap_stream_with_span, RecordedStream};
use serde_json::Value;
pub use types::*;

/// Assembles OpenAI Chat Completions chunks into an [`AccumulatedChatCompletion`].
///
/// Each chunk is applied once without retaining raw provider responses. Choices
/// are kept separate by their `index`; tool calls keep the streamed name and
/// argument string. `final_value` caches a snapshot until another chunk is
/// pushed. Keep-alive markers are not counted.
#[derive(Clone, Debug, Default)]
pub struct ChatCompletionAccumulator {
    state: Accumulator,
    chunks: usize,
    finalized: Option<AccumulatedChatCompletion>,
}

impl ChatCompletionAccumulator {
    pub fn new() -> Self {
        Self::default()
    }

    /// Parse and apply a raw chunk. Unknown or malformed chunks are counted but
    /// otherwise ignored.
    pub fn push(&mut self, chunk: Value) {
        self.push_chunk(chunk);
    }

    /// Apply a chunk; returns whether it carried generated output.
    pub(crate) fn push_chunk(&mut self, chunk: Value) -> bool {
        if chunk.get("_keep_alive").is_some() {
            return false;
        }
        self.chunks += 1;
        self.finalized = None;
        serde_json::from_value(chunk).is_ok_and(|chunk| self.state.apply(chunk))
    }

    /// Return a cached snapshot, recomputing it after the next pushed chunk.
    pub fn final_value(&mut self) -> &AccumulatedChatCompletion {
        self.finalized.get_or_insert_with(|| self.state.snapshot())
    }

    /// Return an owned snapshot of the output received so far.
    pub fn current_value(&self) -> AccumulatedChatCompletion {
        self.state.snapshot()
    }

    pub fn is_empty(&self) -> bool {
        self.chunks == 0
    }

    pub fn chunk_count(&self) -> usize {
        self.chunks
    }
}
