//! Retained output state, separate from polling and span lifecycle.
use super::provider::{StreamChoice, StreamChunk, StreamToolCall};
use super::{
    AccumulatedChatCompletion, ChatMessage, FunctionCall, OutputChoice, StreamMetadata, ToolCall,
};
use crate::UsageMetrics;
use std::collections::BTreeMap;

/// A tool call assembled from partial deltas. The name and argument string are
/// recorded exactly as streamed; arguments may be malformed JSON.
#[derive(Clone, Debug, Default)]
struct ToolCallState {
    id: Option<String>,
    call_type: Option<String>,
    name: String,
    arguments: String,
}

impl ToolCallState {
    fn build(&self) -> ToolCall {
        let function = FunctionCall::builder()
            .name(self.name.clone())
            .arguments(self.arguments.clone())
            .build();
        ToolCall::builder()
            .maybe_id(self.id.clone())
            .maybe_call_type(self.call_type.clone())
            .function(function)
            .build()
    }
}

/// One choice of a chat completion, keyed by its `index` in the stream.
#[derive(Clone, Debug, Default)]
struct ChoiceState {
    role: Option<String>,
    content: Option<String>,
    reasoning_content: Option<String>,
    refusal: Option<String>,
    finish_reason: Option<String>,
    tool_calls: BTreeMap<usize, ToolCallState>,
}

impl ChoiceState {
    /// Apply one delta; returns whether it carried generated output.
    fn apply(&mut self, choice: StreamChoice) -> bool {
        if let Some(reason) = choice.finish_reason.filter(|r| !r.is_empty()) {
            self.finish_reason = Some(reason);
        }
        let Some(delta) = choice.delta else {
            return false;
        };
        if self.role.is_none() {
            self.role = delta.role;
        }
        let mut produced = false;
        for (target, fragment) in [
            (&mut self.content, delta.content),
            (&mut self.reasoning_content, delta.reasoning_content),
            (&mut self.refusal, delta.refusal),
        ] {
            if let Some(fragment) = fragment.filter(|f| !f.is_empty()) {
                target.get_or_insert_with(String::new).push_str(&fragment);
                produced = true;
            }
        }
        for call in delta.tool_calls.unwrap_or_default() {
            produced = true;
            let index = self.tool_call_index(&call);
            let entry = self.tool_calls.entry(index).or_default();
            if call.id.is_some() {
                entry.id = call.id;
            }
            if call.call_type.is_some() {
                entry.call_type = call.call_type;
            }
            if let Some(function) = call.function {
                if let Some(name) = function.name {
                    entry.name = name;
                }
                if let Some(arguments) = function.arguments {
                    entry.arguments.push_str(&arguments);
                }
            }
        }
        produced
    }

    /// Some OpenAI-compatible providers omit `index` on tool call deltas. Match
    /// an existing id first; a delta without an id continues the latest call.
    fn tool_call_index(&self, call: &StreamToolCall) -> usize {
        if let Some(index) = call.index {
            return index;
        }
        if let Some(id) = &call.id {
            if let Some((&index, _)) = self
                .tool_calls
                .iter()
                .find(|(_, existing)| existing.id.as_ref() == Some(id))
            {
                return index;
            }
        }
        let Some((&last, latest)) = self.tool_calls.last_key_value() else {
            return 0;
        };
        match (&call.id, &latest.id) {
            (Some(id), Some(latest_id)) if id != latest_id => last.saturating_add(1),
            _ => last,
        }
    }

    fn build(&self, index: usize) -> OutputChoice {
        let tool_calls = (!self.tool_calls.is_empty())
            .then(|| self.tool_calls.values().map(ToolCallState::build).collect());
        let message = ChatMessage::builder()
            .role(self.role.clone().unwrap_or_else(|| "assistant".to_string()))
            .maybe_content(self.content.clone())
            .maybe_reasoning_content(self.reasoning_content.clone())
            .maybe_refusal(self.refusal.clone())
            .maybe_tool_calls(tool_calls)
            .build();
        OutputChoice::builder()
            .index(index)
            .message(message)
            .maybe_finish_reason(self.finish_reason.clone())
            .build()
    }
}

#[derive(Clone, Debug, Default)]
pub(super) struct Accumulator {
    model: Option<String>,
    usage: Option<UsageMetrics>,
    choices: BTreeMap<usize, ChoiceState>,
}

impl Accumulator {
    /// Apply one chunk; returns whether it carried generated output.
    pub(super) fn apply(&mut self, chunk: StreamChunk) -> bool {
        if self.model.is_none() {
            self.model = chunk.model;
        }
        if let Some(usage) = chunk.usage.as_ref().and_then(serde_json::Value::as_object) {
            self.usage = Some(crate::usage::openai_usage(usage));
        }
        let mut produced = false;
        for choice in chunk.choices {
            produced |= self.choices.entry(choice.index).or_default().apply(choice);
        }
        produced
    }

    pub(super) fn snapshot(&self) -> AccumulatedChatCompletion {
        let metadata = StreamMetadata::builder()
            .maybe_model(self.model.clone())
            .build();
        // A stream without choices still records one empty assistant choice.
        let output = if self.choices.is_empty() {
            vec![ChoiceState::default().build(0)]
        } else {
            self.choices
                .iter()
                .map(|(&index, choice)| choice.build(index))
                .collect()
        };
        AccumulatedChatCompletion::builder()
            .output(output)
            .maybe_usage(self.usage.clone())
            .metadata(metadata)
            .build()
    }
}
