mod support;
use braintrust_sdk_rust::{wrap_stream_with_span, BraintrustClient, StreamRecording};
use futures::{stream, StreamExt};
use serde_json::{json, Value};
use std::time::Duration;
use support::MockServer;
use wiremock::{
    matchers::{method, path},
    Mock, ResponseTemplate,
};

async fn client(server: &MockServer) -> BraintrustClient {
    Mock::given(method("POST"))
        .and(path("/api/project/register"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"project":{"id":"test-project"}})),
        )
        .mount(server)
        .await;
    Mock::given(method("POST"))
        .and(path("/logs3"))
        .respond_with(ResponseTemplate::new(200))
        .mount(server)
        .await;
    BraintrustClient::builder()
        .skip_login(true)
        .api_url(server.uri())
        .app_url(server.uri())
        .build()
        .await
        .unwrap()
}
async fn rows(server: &MockServer) -> Vec<Value> {
    server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|r| r.url.path() == "/logs3")
        .flat_map(|r| {
            serde_json::from_slice::<Value>(&r.body).unwrap()["rows"]
                .as_array()
                .unwrap()
                .clone()
        })
        .collect()
}
// Error values need only Display; original provider items survive.
struct ProviderError;
impl std::fmt::Display for ProviderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("rate limited: retry later")
    }
}
fn openai() -> StreamRecording {
    StreamRecording::openai_chat_completions()
}

#[tokio::test]
async fn exhaustion_finalizes_once_after_role_only_and_usage_only_chunks() {
    let server = MockServer::start().await;
    let client = client(&server).await;
    let span = client
        .span_builder_with_credentials("token", "org")
        .project_name("test-project")
        .build();
    let chunks = vec![
        json!({"choices":[{"delta":{"role":"assistant"}}]}),
        json!({"usage":{"prompt_tokens":3}}),
        json!({"choices":[{"delta":{"content":"hello"}}]}),
        json!({"usage":{"prompt_tokens":3,"completion_tokens":2}}),
    ];
    let mut wrapped = wrap_stream_with_span(
        stream::iter(chunks.clone().into_iter().map(Ok::<_, ProviderError>)),
        span.clone(),
        openai(),
    );
    for expected in chunks {
        assert_eq!(wrapped.next().await.map(|r| r.ok()), Some(Some(expected)));
    }
    assert!(wrapped.next().await.is_none());
    let end = span.end_time().unwrap();
    assert!(wrapped.next().await.is_none());
    drop(wrapped);
    client.shutdown(Duration::from_secs(5)).await.unwrap();
    assert_eq!(span.end_time(), Some(end));
    let rows = rows(&server).await;
    assert!(rows
        .iter()
        .any(|r| r["output"][0]["message"]["content"] == "hello"));
    assert!(rows
        .iter()
        .any(|r| r["metrics"]["completion_tokens"].as_f64() == Some(2.0)));
    assert!(rows
        .iter()
        .any(|r| r["metrics"].get("time_to_first_token").is_some()));
    assert!(rows.iter().any(|r| r["metadata"]["provider"] == "openai"));
    assert!(rows.iter().all(|r| r["span_attributes"]["type"] == "llm"));
}

#[tokio::test]
async fn stream_recording_preserves_an_explicit_span_type_opt_out() {
    let server = MockServer::start().await;
    let client = client(&server).await;
    let span = client
        .span_builder_with_credentials("token", "org")
        .project_name("test-project")
        .span_type(None)
        .build();
    let chunks = stream::iter([Ok::<_, ProviderError>(
        json!({"choices":[{"delta":{"content":"hello"}}]}),
    )]);

    wrap_stream_with_span(chunks, span, openai())
        .collect::<Vec<_>>()
        .await;
    client.shutdown(Duration::from_secs(5)).await.unwrap();

    let rows = rows(&server).await;
    assert!(rows.iter().any(|row| row["metrics"]["end"].is_number()));
    assert!(rows
        .iter()
        .all(|row| row["span_attributes"].get("type").is_none()));
}

#[tokio::test]
async fn records_typed_items_with_configured_provider_and_ttft_from_span_start() {
    #[derive(serde::Serialize)]
    struct Chunk {
        choices: Vec<Value>,
    }
    let server = MockServer::start().await;
    let client = client(&server).await;
    let start = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64()
        - 5.0;
    let span = client
        .span_builder_with_credentials("token", "org")
        .project_name("test-project")
        .span_type(braintrust_sdk_rust::SpanType::Task)
        .start_time(start)
        .build();
    let chunk = Chunk {
        choices: vec![json!({"index":0,"delta":{"content":"hi"}})],
    };
    let wrapped = wrap_stream_with_span(
        stream::iter([Ok::<_, ProviderError>(chunk)]),
        span,
        openai().with_provider("groq"),
    );
    assert_eq!(wrapped.collect::<Vec<_>>().await.len(), 1);
    client.shutdown(Duration::from_secs(5)).await.unwrap();
    let rows = rows(&server).await;
    assert!(rows.iter().all(|r| r["span_attributes"]["type"] == "task"));
    let ttft = rows
        .iter()
        .find_map(|r| r["metrics"]["time_to_first_token"].as_f64())
        .unwrap();
    assert!(ttft >= 5.0, "TTFT {ttft} must count from span start");
    assert!(rows.iter().any(|r| r["metadata"]["provider"] == "groq"));
    assert!(rows
        .iter()
        .any(|r| r["output"][0]["message"]["content"] == "hi"));
}

#[tokio::test]
async fn early_drop_submits_partial_output_and_error_without_waiting_for_eof() {
    let server = MockServer::start().await;
    let client = client(&server).await;
    let span = client
        .span_builder_with_credentials("token", "org")
        .project_name("test-project")
        .build();
    let inner = stream::iter(vec![
        Ok(json!({"choices":[{"delta":{"content":"partial"}}]})),
        Err(ProviderError),
    ])
    .chain(stream::pending());
    let mut wrapped = wrap_stream_with_span(inner, span.clone(), openai());
    assert!(matches!(wrapped.next().await, Some(Ok(_))));
    assert!(matches!(wrapped.next().await, Some(Err(ProviderError))));
    drop(wrapped);
    assert!(span.end_time().is_some());
    client.shutdown(Duration::from_secs(5)).await.unwrap();
    let rows = rows(&server).await;
    assert!(rows
        .iter()
        .any(|r| r["output"][0]["message"]["content"] == "partial"));
    assert!(rows
        .iter()
        .any(|r| r["error"] == "rate limited: retry later"));
    assert!(rows.iter().any(|r| r["metrics"].get("end").is_some()));
}

#[tokio::test]
async fn role_only_stream_does_not_record_time_to_first_token() {
    let server = MockServer::start().await;
    let client = client(&server).await;
    let span = client
        .span_builder_with_credentials("token", "org")
        .project_name("test-project")
        .build();
    let wrapped = wrap_stream_with_span(
        stream::iter([Ok::<_, ProviderError>(
            json!({"choices":[{"delta":{"role":"assistant"}}]}),
        )]),
        span,
        openai(),
    );
    let _ = wrapped.collect::<Vec<_>>().await;
    client.shutdown(Duration::from_secs(5)).await.unwrap();
    assert!(rows(&server)
        .await
        .iter()
        .all(|r| r["metrics"].get("time_to_first_token").is_none()));
}

#[tokio::test]
async fn provider_eof_does_not_wait_for_span_delivery() {
    use std::sync::Arc;
    struct Gate {
        entered: tokio::sync::Notify,
        release: tokio::sync::Semaphore,
    }
    #[async_trait::async_trait]
    impl braintrust_sdk_rust::TokenProvider for Gate {
        async fn token(&self) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
            self.entered.notify_one();
            self.release.acquire().await.unwrap().forget();
            Ok("token".into())
        }
    }
    let server = MockServer::start().await;
    let client = client(&server).await;
    let gate = Arc::new(Gate {
        entered: tokio::sync::Notify::new(),
        release: tokio::sync::Semaphore::new(0),
    });
    let span = client
        .span_builder_with_token_provider(gate.clone(), "org")
        .project_name("test-project")
        .build();
    let mut wrapped = wrap_stream_with_span(
        stream::iter([Ok::<_, ProviderError>(
            json!({"choices":[{"delta":{"content":"hello"}}]}),
        )]),
        span.clone(),
        openai(),
    );
    assert!(matches!(wrapped.next().await, Some(Ok(_))));
    gate.entered.notified().await;
    assert!(matches!(
        futures::poll!(wrapped.next()),
        std::task::Poll::Ready(None)
    ));
    assert!(matches!(
        futures::poll!(wrapped.next()),
        std::task::Poll::Ready(None)
    ));

    let mut delivery = wrapped.finish();
    assert!(delivery.submission().is_ok());
    assert!(futures::poll!(&mut delivery).is_pending());
    gate.release.add_permits(16);
    delivery.await.unwrap();
    assert!(rows(&server)
        .await
        .iter()
        .any(|row| row["id"] == span.row_id().as_str() && row["metrics"]["end"].is_number()));
}

#[tokio::test]
async fn finish_reports_final_delivery_failure_after_provider_eof() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/logs3"))
        .respond_with(ResponseTemplate::new(401))
        .mount(&server)
        .await;
    let client = client(&server).await;
    let span = client
        .span_builder_with_credentials("token", "org")
        .project_name("test-project")
        .build();
    let mut wrapped = wrap_stream_with_span(
        stream::empty::<Result<Value, ProviderError>>(),
        span,
        openai(),
    );
    assert!(wrapped.next().await.is_none());
    assert!(matches!(
        wrapped.finish().await,
        Err(braintrust_sdk_rust::WriteError::Delivery(_))
    ));
}

#[tokio::test]
async fn finish_before_eof_delivers_partial_output_without_polling_the_provider_again() {
    let server = MockServer::start().await;
    let client = client(&server).await;
    let span = client
        .span_builder_with_credentials("token", "org")
        .project_name("test-project")
        .build();
    let inner = stream::iter([Ok::<_, ProviderError>(json!({
        "choices": [{"delta": {"content": "partial"}}]
    }))])
    .chain(stream::poll_fn(|_| {
        panic!("finish must not poll the provider again")
    }));
    let row_id = span.row_id().clone();
    let mut wrapped = wrap_stream_with_span(inner, span, openai());
    assert!(matches!(wrapped.next().await, Some(Ok(_))));

    wrapped.finish().await.unwrap();

    assert!(rows(&server).await.iter().any(|row| {
        row["id"] == row_id.as_str()
            && row["metrics"]["end"].is_number()
            && row["output"][0]["message"]["content"] == "partial"
    }));
}
