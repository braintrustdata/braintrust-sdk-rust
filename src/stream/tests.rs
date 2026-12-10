use super::*;
use serde_json::{json, Value};

fn text(message: &ChatMessage) -> Option<&str> {
    message.content().and_then(MessageContent::as_text)
}

fn accumulate(chunks: impl IntoIterator<Item = Value>) -> AccumulatedChatCompletion {
    let mut stream = ChatCompletionAccumulator::new();
    for chunk in chunks {
        stream.push(chunk);
    }
    stream.current_value()
}

#[test]
fn aggregates_content_from_streaming_values() {
    let chunks = vec![
        json!({
            "id": "chunk1",
            "model": "gpt-4",
            "choices": [{
                "index": 0,
                "delta": { "role": "assistant", "content": "Hello" }
            }],
            "created": 1
        }),
        json!({
            "id": "chunk2",
            "model": "gpt-4",
            "choices": [{
                "index": 0,
                "delta": { "content": " world" }
            }],
            "created": 1
        }),
        json!({
            "id": "chunk3",
            "model": "gpt-4",
            "choices": [{
                "index": 0,
                "delta": { "content": "!" },
                "finish_reason": "stop"
            }],
            "created": 1
        }),
    ];

    let mut stream = ChatCompletionAccumulator::new();
    for chunk in chunks {
        stream.push(chunk);
    }

    let finalized = stream.final_value();

    // Check output is array of choices
    assert_eq!(finalized.output().len(), 1);

    let choice = &finalized.output()[0];
    assert_eq!(choice.index(), 0);
    assert_eq!(choice.message().role(), Some("assistant"));
    assert_eq!(text(choice.message()), Some("Hello world!"));
    assert_eq!(choice.finish_reason(), Some("stop"));

    // Check metadata
    assert_eq!(finalized.metadata().model(), Some("gpt-4"));
}

#[test]
fn aggregates_usage_from_final_chunk() {
    let chunks = vec![
        json!({
            "id": "chunk1",
            "model": "gpt-4",
            "choices": [{
                "index": 0,
                "delta": { "role": "assistant", "content": "Hi" },
                "finish_reason": "stop"
            }],
            "created": 1
        }),
        json!({
            "id": "chunk2",
            "model": "gpt-4",
            "choices": [],
            "created": 1,
            "usage": {
                "prompt_tokens": 10,
                "completion_tokens": 5
            }
        }),
    ];

    let mut stream = ChatCompletionAccumulator::new();
    for chunk in chunks {
        stream.push(chunk);
    }

    let finalized = stream.final_value();

    let usage = finalized.usage().expect("should have usage");
    assert_eq!(usage.prompt_tokens(), Some(10));
    assert_eq!(usage.completion_tokens(), Some(5));
    assert_eq!(usage.total_tokens(), Some(15));
}

#[test]
fn aggregates_usage_with_input_output_token_aliases() {
    let chunks = vec![
        json!({
            "id": "chunk1",
            "model": "gpt-4.1",
            "choices": [{
                "index": 0,
                "delta": { "role": "assistant", "content": "Hi" },
                "finish_reason": "stop"
            }],
            "created": 1
        }),
        json!({
            "id": "chunk2",
            "model": "gpt-4.1",
            "choices": [],
            "created": 1,
            "usage": {
                "input_tokens": 12,
                "output_tokens": 7
            }
        }),
    ];

    let mut stream = ChatCompletionAccumulator::new();
    for chunk in chunks {
        stream.push(chunk);
    }

    let finalized = stream.final_value();
    let usage = finalized.usage().expect("should have usage");

    assert_eq!(usage.prompt_tokens(), Some(12));
    assert_eq!(usage.completion_tokens(), Some(7));
    assert_eq!(usage.total_tokens(), Some(19));
}

#[test]
fn aggregates_tool_calls_from_streaming_values() {
    let chunks = vec![
        json!({
            "id": "chunk1",
            "model": "gpt-4o",
            "choices": [{
                "index": 0,
                "delta": {
                    "role": "assistant",
                    "tool_calls": [{
                        "index": 0,
                        "id": "call_abc",
                        "type": "function",
                        "function": {
                            "name": "get_weather",
                            "arguments": "{\"location\":\""
                        }
                    }]
                }
            }],
            "created": 1
        }),
        json!({
            "id": "chunk2",
            "model": "gpt-4o",
            "choices": [{
                "index": 0,
                "delta": {
                    "tool_calls": [{
                        "index": 0,
                        "function": {
                            "arguments": "NYC\",\"unit\":\""
                        }
                    }]
                }
            }],
            "created": 1
        }),
        json!({
            "id": "chunk3",
            "model": "gpt-4o",
            "choices": [{
                "index": 0,
                "delta": {
                    "tool_calls": [{
                        "index": 0,
                        "function": {
                            "arguments": "celsius\"}"
                        }
                    }]
                },
                "finish_reason": "tool_calls"
            }],
            "created": 1
        }),
    ];

    let mut stream = ChatCompletionAccumulator::new();
    for chunk in chunks {
        stream.push(chunk);
    }

    let finalized = stream.final_value();
    let choice = &finalized.output()[0];
    let tool_calls = choice
        .message()
        .tool_calls()
        .expect("should aggregate tool calls");

    assert_eq!(tool_calls.len(), 1);
    assert_eq!(tool_calls[0].id(), "call_abc");
    assert_eq!(tool_calls[0].call_type(), "function");
    assert_eq!(tool_calls[0].function().name(), "get_weather");
    assert_eq!(
        tool_calls[0].function().arguments(),
        "{\"location\":\"NYC\",\"unit\":\"celsius\"}"
    );
    assert_eq!(choice.finish_reason(), Some("tool_calls"));
}

#[test]
fn aggregates_detailed_usage_from_final_chunk() {
    let chunks = vec![
        json!({
            "id": "chunk1",
            "model": "o4-mini",
            "choices": [{
                "index": 0,
                "delta": { "role": "assistant", "content": "Reasoned answer" },
                "finish_reason": "stop"
            }],
            "created": 1
        }),
        json!({
            "id": "chunk2",
            "model": "o4-mini",
            "choices": [],
            "created": 1,
            "usage": {
                "input_tokens": 100,
                "output_tokens": 50,
                "input_tokens_details": {
                    "audio_tokens": 3,
                    "cached_tokens": 20,
                    "cache_creation_tokens": 5
                },
                "output_tokens_details": {
                    "audio_tokens": 2,
                    "reasoning_tokens": 17
                },
                "accepted_prediction_tokens": 11,
                "rejected_prediction_tokens": 4
            }
        }),
    ];

    let mut stream = ChatCompletionAccumulator::new();
    for chunk in chunks {
        stream.push(chunk);
    }

    let finalized = stream.final_value();
    let usage = finalized.usage().expect("should have usage");

    assert_eq!(usage.prompt_tokens(), Some(100));
    assert_eq!(usage.completion_tokens(), Some(50));
    assert_eq!(usage.total_tokens(), Some(150));
    assert_eq!(usage.completion_reasoning_tokens(), Some(17));
    assert_eq!(usage.reasoning_tokens(), None);

    let prompt_details = usage
        .prompt_tokens_details()
        .expect("should have prompt token details");
    assert_eq!(prompt_details.audio_tokens(), Some(3));
    assert_eq!(prompt_details.cached_tokens(), Some(20));
    assert_eq!(prompt_details.cache_creation_tokens(), Some(5));

    let completion_details = usage
        .completion_tokens_details()
        .expect("should have completion token details");
    assert_eq!(completion_details.audio_tokens(), Some(2));
    assert_eq!(completion_details.reasoning_tokens(), Some(17));
    assert_eq!(completion_details.accepted_prediction_tokens(), Some(11));
    assert_eq!(completion_details.rejected_prediction_tokens(), Some(4));
}

#[test]
fn skips_keep_alive_markers() {
    let mut stream = ChatCompletionAccumulator::new();

    // Push a keep-alive marker
    stream.push(json!({"_keep_alive": true}));

    assert!(stream.is_empty());
}

#[test]
fn caches_finalized_result() {
    let chunk = json!({
        "id": "chunk1",
        "model": "gpt-4",
        "choices": [{
            "index": 0,
            "delta": { "role": "assistant", "content": "test" }
        }],
        "created": 1
    });

    let mut stream = ChatCompletionAccumulator::new();
    stream.push(chunk);

    // First call computes - extract content and drop borrow
    let first_content = {
        let first = stream.final_value();
        first
            .output()
            .first()
            .and_then(|c| text(c.message()).map(String::from))
    };

    // Second call returns cached
    let second_content = {
        let second = stream.final_value();
        second
            .output()
            .first()
            .and_then(|c| text(c.message()).map(String::from))
    };

    assert_eq!(first_content, second_content);
    assert_eq!(first_content, Some("test".to_string()));
}

#[test]
fn snapshots_follow_new_chunks_and_preserve_sparse_tool_indices() {
    let mut stream = ChatCompletionAccumulator::new();
    stream.push(json!({"choices":[{"delta":{"content":"first", "tool_calls":[{"index":7,"id":"tool-seven","type":"function","function":{"name":"lookup","arguments":"{\"query\":"}}]}}]}));
    assert_eq!(
        text(stream.final_value().output()[0].message()),
        Some("first")
    );
    stream.push(json!({"choices":[{"delta":{"content":" second", "tool_calls":[{"index":7,"function":{"arguments":"\"value\"}"}}]}}]}));
    let snapshot = stream.final_value();
    let message = snapshot.output()[0].message();
    assert_eq!(text(message), Some("first second"));
    let calls = message.tool_calls().unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].id(), "tool-seven");
    assert_eq!(calls[0].function().arguments(), "{\"query\":\"value\"}");
}

#[test]
fn ignores_unknown_and_malformed_chunks_without_losing_valid_output() {
    let mut stream = ChatCompletionAccumulator::new();
    for chunk in [
        json!(null),
        json!({"unknown": true}),
        json!({"choices":"invalid"}),
        json!({"choices":[{"delta":{"content":"valid"}}]}),
        json!({"usage":{"prompt_tokens":4294967295_u64, "completion_tokens":1}}),
    ] {
        stream.push(chunk);
    }
    let snapshot = stream.current_value();
    assert_eq!(text(snapshot.output()[0].message()), Some("valid"));
    assert_eq!(snapshot.usage().unwrap().total_tokens(), None);
    assert_eq!(stream.chunk_count(), 5);
}

#[test]
fn builders_preserve_defaults_conveniences_and_wire_format() {
    let function = FunctionCall::builder()
        .name("lookup")
        .arguments("{}")
        .build();
    let tool = ToolCall::builder().id("call-1").function(function).build();
    assert_eq!(tool.call_type(), "function");
    assert_eq!(ToolCall::builder().build().call_type(), "function");
    assert_eq!(
        serde_json::to_value(ChatMessage::builder().build()).unwrap(),
        json!({"content": null})
    );
    let choice = OutputChoice::builder()
        .message(
            ChatMessage::builder()
                .role("assistant")
                .tool_calls(vec![tool])
                .build(),
        )
        .finish_reason("tool_calls")
        .build();
    let finalized = AccumulatedChatCompletion::builder()
        .output(vec![OutputChoice::builder().build()])
        .add_output(choice)
        .metadata(
            StreamMetadata::builder()
                .extra_field("discarded", true)
                .extra(std::collections::HashMap::new())
                .model("test-model")
                .extra_field("custom", 42)
                .build(),
        )
        .build();
    assert_eq!(
        serde_json::to_value(finalized.output()).unwrap(),
        json!([
            {"index":0,"message":{"content":null},"logprobs":null},
            {"index":0,"message":{"role":"assistant","content":null,"tool_calls":[
                {"id":"call-1","type":"function","function":{"name":"lookup","arguments":"{}"}}
            ]},"logprobs":null,"finish_reason":"tool_calls"}
        ])
    );
    assert_eq!(
        serde_json::to_value(finalized.metadata()).unwrap(),
        json!({"model":"test-model","custom":42})
    );
    let collision = StreamMetadata::builder()
        .model("original")
        .extra_field("model", "extra")
        .build();
    assert_eq!(collision.to_map().unwrap()["model"], "extra");
    let empty = AccumulatedChatCompletion::builder().build();
    assert!(empty.output().is_empty());
    assert!(empty.usage().is_none());
    assert!(empty.metadata().is_empty());
}

#[test]
fn orders_interleaved_tool_calls_by_index() {
    let mut stream = ChatCompletionAccumulator::new();
    stream.push(json!({"choices":[{"delta":{"tool_calls":[
        {"index":7,"id":"seven","function":{"arguments":"a"}},
        {"index":2,"id":"two","function":{"arguments":"x"}}
    ]}}]}));
    stream.push(json!({"choices":[{"delta":{"tool_calls":[
        {"index":2,"function":{"arguments":"y"}},
        {"index":7,"function":{"arguments":"b"}}
    ]}}]}));
    let calls = stream.final_value().output()[0]
        .message()
        .tool_calls()
        .unwrap();
    assert_eq!(
        calls
            .iter()
            .map(|c| (c.id(), c.function().arguments()))
            .collect::<Vec<_>>(),
        vec![("two", "xy"), ("seven", "ab")]
    );
}

#[test]
fn tool_calls_keep_streamed_name_and_raw_arguments() {
    // Argument keys named `name`/`arguments` must not replace the call itself.
    let snapshot = accumulate([
        json!({"choices":[{"index":0,"delta":{"role":"assistant","tool_calls":[
            {"index":0,"id":"call-1","type":"function",
             "function":{"name":"lookup","arguments":"{\"name\":\"Paris\","}}
        ]}}]}),
        json!({"choices":[{"index":0,"delta":{"tool_calls":[
            {"index":0,"function":{"arguments":"\"arguments\":\"x\"}"}}
        ]}}]}),
        json!({"choices":[{"index":0,"delta":{"tool_calls":[
            {"index":1,"id":"call-2","type":"function","function":{"name":"broken","arguments":"{not json"}}
        ]}}]}),
    ]);
    let calls = snapshot.output()[0].message().tool_calls().unwrap();
    assert_eq!(calls[0].function().name(), "lookup");
    assert_eq!(
        calls[0].function().arguments(),
        r#"{"name":"Paris","arguments":"x"}"#
    );
    assert_eq!(calls[1].function().name(), "broken");
    assert_eq!(calls[1].function().arguments(), "{not json");
}

#[test]
fn keeps_each_choice_separate_by_index() {
    let snapshot = accumulate([
        json!({"choices":[
            {"index":1,"delta":{"role":"assistant","content":"Hi"}},
            {"index":0,"delta":{"role":"assistant","content":"Hel"}}
        ]}),
        json!({"choices":[{"index":0,"delta":{"content":"lo"},"finish_reason":"stop"}]}),
        json!({"choices":[{"index":1,"delta":{"content":"!"},"finish_reason":"length"}]}),
    ]);
    assert_eq!(
        serde_json::to_value(snapshot.output()).unwrap(),
        json!([
            {"index":0,"message":{"role":"assistant","content":"Hello"},"logprobs":null,"finish_reason":"stop"},
            {"index":1,"message":{"role":"assistant","content":"Hi!"},"logprobs":null,"finish_reason":"length"}
        ])
    );
}

#[test]
fn tool_only_output_records_null_content() {
    let snapshot = accumulate([json!({"choices":[{"index":0,"delta":{
        "role":"assistant","content":"",
        "tool_calls":[{"index":0,"id":"call-1","type":"function","function":{"name":"lookup","arguments":"{}"}}]
    }}]})]);
    let message = serde_json::to_value(snapshot.output()[0].message()).unwrap();
    assert_eq!(message["content"], Value::Null);
    assert!(message.as_object().unwrap().contains_key("content"));
}

#[test]
fn records_reasoning_and_refusal_text() {
    let snapshot = accumulate([
        json!({"choices":[{"index":0,"delta":{"role":"assistant","reasoning_content":"Think"}}]}),
        json!({"choices":[{"index":0,"delta":{"reasoning_content":"ing","refusal":"No."}}]}),
    ]);
    let message = snapshot.output()[0].message();
    assert_eq!(message.content(), None);
    assert_eq!(message.reasoning_content(), Some("Thinking"));
    assert_eq!(message.refusal(), Some("No."));
}

#[test]
fn tool_calls_without_index_follow_ids() {
    let snapshot = accumulate([
        json!({"choices":[{"delta":{"tool_calls":[{"id":"a","function":{"name":"one","arguments":"{"}}]}}]}),
        json!({"choices":[{"delta":{"tool_calls":[{"function":{"arguments":"}"}}]}}]}),
        json!({"choices":[{"delta":{"tool_calls":[{"id":"b","function":{"name":"two","arguments":"[]"}}]}}]}),
    ]);
    let calls = snapshot.output()[0].message().tool_calls().unwrap();
    assert_eq!(
        calls
            .iter()
            .map(|c| (c.id(), c.function().name(), c.function().arguments()))
            .collect::<Vec<_>>(),
        vec![("a", "one", "{}"), ("b", "two", "[]")]
    );
}

#[test]
fn message_content_supports_text_and_parts() {
    let parts = MessageContent::from(vec![json!({"type":"text","text":"hi"})]);
    assert_eq!(parts.as_text(), None);
    assert_eq!(
        serde_json::to_value(ChatMessage::builder().content(parts).build()).unwrap(),
        json!({"content":[{"type":"text","text":"hi"}]})
    );
    assert_eq!(MessageContent::from("hi").as_text(), Some("hi"));
}
