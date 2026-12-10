//! Selection of the provider format a recorded stream carries.
use super::ChatCompletionAccumulator;
use crate::{types::usage_metrics_to_map, SpanLog};
use serde_json::Value;

/// Wire format of the items a recorded stream yields.
///
/// More formats may be added without a breaking change.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum StreamFormat {
    /// OpenAI Chat Completions chunks (`chat.completion.chunk`), including
    /// OpenAI-compatible APIs. Output is logged as an array of choices, one per
    /// choice `index`, each with an assistant `message`.
    OpenAiChatCompletions,
}

impl StreamFormat {
    fn default_provider(self) -> &'static str {
        match self {
            Self::OpenAiChatCompletions => "openai",
        }
    }
}

/// How [`wrap_stream_with_span`](super::wrap_stream_with_span) interprets a
/// stream and labels its span.
///
/// ```
/// use braintrust_sdk_rust::{StreamFormat, StreamRecording};
///
/// let openai = StreamRecording::openai_chat_completions();
/// assert_eq!(openai.provider(), "openai");
///
/// // An OpenAI-compatible gateway prices calls itself.
/// let groq = StreamRecording::new(StreamFormat::OpenAiChatCompletions).with_provider("groq");
/// assert_eq!(groq.provider(), "groq");
/// ```
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StreamRecording {
    format: StreamFormat,
    provider: String,
}

impl StreamRecording {
    /// Record `format`, with the format's own provider as `metadata.provider`.
    pub fn new(format: StreamFormat) -> Self {
        Self {
            format,
            provider: format.default_provider().to_string(),
        }
    }

    /// Record OpenAI Chat Completions chunks from provider `openai`.
    pub fn openai_chat_completions() -> Self {
        Self::new(StreamFormat::OpenAiChatCompletions)
    }

    /// Set `metadata.provider`: the provider, gateway or reseller whose pricing
    /// applies to the call.
    pub fn with_provider(mut self, provider: impl Into<String>) -> Self {
        self.provider = provider.into();
        self
    }

    /// The format of the stream's items.
    pub fn format(&self) -> StreamFormat {
        self.format
    }

    /// The provider recorded as `metadata.provider`.
    pub fn provider(&self) -> &str {
        &self.provider
    }
}

/// Format-specific accumulation behind a recorded stream.
pub(super) enum FormatAccumulator {
    OpenAiChatCompletions(ChatCompletionAccumulator),
}

impl FormatAccumulator {
    pub(super) fn new(format: StreamFormat) -> Self {
        match format {
            StreamFormat::OpenAiChatCompletions => {
                Self::OpenAiChatCompletions(ChatCompletionAccumulator::new())
            }
        }
    }

    /// Apply one item; returns whether it carried generated output.
    pub(super) fn push(&mut self, item: Value) -> bool {
        match self {
            Self::OpenAiChatCompletions(state) => state.push_chunk(item),
        }
    }

    pub(super) fn chunk_count(&self) -> usize {
        match self {
            Self::OpenAiChatCompletions(state) => state.chunk_count(),
        }
    }

    /// Output received so far, for incremental span updates.
    pub(super) fn partial_output(&self) -> Option<Value> {
        match self {
            Self::OpenAiChatCompletions(state) => {
                serde_json::to_value(state.current_value().output()).ok()
            }
        }
    }

    /// Final output, metadata and usage metrics; `None` if nothing was received.
    pub(super) fn final_log(&mut self) -> Option<SpanLog> {
        match self {
            Self::OpenAiChatCompletions(state) => {
                if state.is_empty() {
                    return None;
                }
                let finalized = state.final_value();
                let mut builder =
                    SpanLog::builder().maybe_output(serde_json::to_value(finalized.output()).ok());
                if let Some(metadata) = finalized.metadata().to_map() {
                    builder = builder.metadata(metadata);
                }
                if let Some(usage) = finalized.usage() {
                    builder = builder.metrics(usage_metrics_to_map(usage.clone()));
                }
                Some(builder.build())
            }
        }
    }
}
