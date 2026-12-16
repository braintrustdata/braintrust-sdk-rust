mod support;

use support::MockServer;

use braintrust_sdk_rust::{BraintrustClient, BraintrustError, SpanLog, TokenProvider};
use serde_json::{json, Value};
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, ResponseTemplate};

#[tokio::test]
async fn submits_with_bearer_token() {
    let server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/api/project/register"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "project": { "id": "proj" }
        })))
        .mount(&server)
        .await;

    Mock::given(method("POST"))
        .and(path("/logs3"))
        .and(header("authorization", "Bearer secret-token"))
        .respond_with(ResponseTemplate::new(200).set_body_string("{}"))
        .mount(&server)
        .await;

    let client = BraintrustClient::builder()
        .api_key("test-key")
        .user_agent("bt/0.20.0")
        .api_url(server.uri())
        .app_url(server.uri())
        .build()
        .await
        .expect("client");

    let span = client
        .span_builder_with_credentials("secret-token", "org")
        .project_name("demo")
        .build();
    span.log(
        SpanLog::builder()
            .input(Value::String("input".into()))
            .build(),
    );
    span.flush().await.expect("flush");
    client.flush().await.expect("client flush");

    let requests = server.received_requests().await.unwrap();
    let logs3 = requests
        .iter()
        .find(|request| request.url.path() == "/logs3")
        .expect("logs3 request");
    let has_expected_user_agent = logs3
        .headers
        .get("user-agent")
        .is_some_and(|value| value.to_str().is_ok_and(|value| value == "bt/0.20.0"));
    assert!(has_expected_user_agent);

    let logs_calls = requests
        .into_iter()
        .filter(|req| req.url.path() == "/logs3")
        .count();
    assert_eq!(logs_calls, 1);
}

#[tokio::test]
async fn preparation_failure_reaches_write_and_covering_flush() {
    // Preparation failure terminates the logical batch, then is forgotten.
    let server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/api/project/register"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&server)
        .await;

    let client = BraintrustClient::builder()
        .api_key("test-key")
        .api_url(server.uri())
        .app_url(server.uri())
        .build()
        .await
        .expect("client");

    let span = client
        .span_builder_with_credentials("secret-token", "org")
        .project_name("demo")
        .build();

    let completion = span.log(
        SpanLog::builder()
            .input(Value::String("input".into()))
            .build(),
    );

    assert!(span.flush().await.is_err());
    assert!(matches!(
        completion.await,
        Err(braintrust_sdk_rust::WriteError::Delivery(_))
    ));
    client
        .flush()
        .await
        .expect("old failures must not poison a later flush");
}

#[tokio::test]
async fn automatic_delivery_reports_backend_rejection_through_completion() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/project/register"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "project": { "id": "proj" }
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/logs3"))
        .respond_with(ResponseTemplate::new(401).set_body_string("login expired"))
        .mount(&server)
        .await;

    let client = BraintrustClient::builder()
        .skip_login(true)
        .api_url(server.uri())
        .app_url(server.uri())
        .build()
        .await
        .unwrap();
    let span = client
        .span_builder_with_credentials("secret-token", "org")
        .project_name("demo")
        .build();
    let completion = span.log(SpanLog::builder().input(json!("input")).build());
    assert!(
        matches!(completion.await, Err(braintrust_sdk_rust::WriteError::Delivery(error))
        if matches!(error.cause().downcast_ref::<BraintrustError>(), Some(BraintrustError::Api { status: 401, .. })))
    );
    client
        .flush()
        .await
        .expect("completed background failure is retired");
}

#[tokio::test]
async fn tracked_stateless_update_reports_automatic_delivery_failure() {
    use braintrust_sdk_rust::{SpanComponents, SpanObjectType, WriteError};
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/logs3"))
        .respond_with(ResponseTemplate::new(401))
        .mount(&server)
        .await;
    let client = BraintrustClient::builder()
        .skip_login(true)
        .api_url(server.uri())
        .app_url(server.uri())
        .build()
        .await
        .unwrap();
    let exported = {
        let mut components = SpanComponents::new(SpanObjectType::ProjectLogs);
        components.object_id = Some("project".into());
        components.row_id = Some("row".parse().unwrap());
        components.span_id = Some("span".parse().unwrap());
        components.root_span_id = Some("root".parse().unwrap());
        components
    }
    .to_str();
    let completion = client
        .update_span_with_credentials(
            "token",
            "org",
            &exported,
            SpanLog::builder().input(json!("input")).build(),
        )
        .unwrap();
    assert!(matches!(completion.await, Err(WriteError::Delivery(_))));
    client.flush().await.expect("completed failure is retired");
}

#[tokio::test]
async fn submission_and_flush_can_be_issued_without_a_call_site_runtime() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/project/register"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"project":{"id":"proj"}})))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/logs3"))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;
    let client = BraintrustClient::builder()
        .skip_login(true)
        .api_url(server.uri())
        .app_url(server.uri())
        .build()
        .await
        .unwrap();
    let span = client
        .span_builder_with_credentials("token", "org")
        .project_name("demo")
        .build();
    let (write, flush) = std::thread::spawn(move || {
        let write = span.log(SpanLog::builder().input(json!("input")).build());
        let flush = client.flush();
        assert!(write.is_ok());
        assert!(flush.is_ok());
        (write, flush)
    })
    .join()
    .unwrap();
    write.await.unwrap();
    assert_eq!(flush.await.unwrap().delivered(), 1);
}

#[tokio::test]
async fn a_failing_token_provider_is_retried_before_rows_are_dropped() {
    struct FailsOnce(std::sync::atomic::AtomicUsize);
    #[async_trait::async_trait]
    impl TokenProvider for FailsOnce {
        async fn token(&self) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
            match self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst) {
                0 => Err("token service unavailable".into()),
                _ => Ok("token".into()),
            }
        }
    }
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/logs3"))
        .and(header("authorization", "Bearer token"))
        .respond_with(ResponseTemplate::new(200).set_body_string("{}"))
        .expect(1)
        .mount(&server)
        .await;
    let client = BraintrustClient::builder()
        .api_url(server.uri())
        .app_url(server.uri())
        .build_without_login()
        .unwrap();
    let provider = std::sync::Arc::new(FailsOnce(Default::default()));
    let mut writes = client.log_rows_with_token_provider(
        provider.clone(),
        "org",
        None,
        [json!({"id": "row", "project_id": "p"})
            .as_object()
            .unwrap()
            .clone()],
    );
    assert!(writes[0].submission().is_ok());
    assert_eq!(client.flush().await.unwrap().delivered(), 1);
    writes.pop().unwrap().await.unwrap();
    assert_eq!(client.dropped_rows().upload_failed, 0);
    assert_eq!(provider.0.load(std::sync::atomic::Ordering::SeqCst), 2);
}

#[tokio::test]
async fn raw_row_completions_distinguish_partial_admission_from_delivery() {
    use braintrust_sdk_rust::{EnqueueError, WriteError};
    use std::time::Duration;

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/logs3"))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;
    let client = BraintrustClient::builder()
        .api_url(server.uri())
        .with_queue_max_size(1)
        .with_batch_linger(Duration::from_secs(60))
        .build_without_login()
        .unwrap();
    let rows = ["accepted", "rejected"].map(|id| {
        json!({"id": id, "project_id": "project", "log_id": "g"})
            .as_object()
            .unwrap()
            .clone()
    });

    let writes = client.log_rows_with_credentials("token", "org", None, rows);
    let [accepted, rejected]: [_; 2] = writes.try_into().unwrap();
    assert!(accepted.submission().is_ok());
    assert!(matches!(
        rejected.submission(),
        Err(WriteError::Admission(EnqueueError::Full))
    ));
    assert_eq!(client.flush().await.unwrap().delivered(), 1);
    accepted.await.unwrap();
    assert!(matches!(
        rejected.await,
        Err(WriteError::Admission(EnqueueError::Full))
    ));
    let requests = server.received_requests().await.unwrap();
    let upload = requests.iter().find(|r| r.url.path() == "/logs3").unwrap();
    let body: Value = serde_json::from_slice(&upload.body).unwrap();
    assert_eq!(body["rows"].as_array().unwrap().len(), 1);
    assert_eq!(body["rows"][0]["id"], "accepted");
}

#[tokio::test]
async fn credentialed_update_reports_full_and_closed_through_submission() {
    use braintrust_sdk_rust::{EnqueueError, SpanComponents, SpanObjectType, WriteError};
    use std::time::Duration;

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/logs3"))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;
    let client = BraintrustClient::builder()
        .api_url(server.uri())
        .with_queue_max_size(1)
        .with_batch_linger(Duration::from_secs(60))
        .build_without_login()
        .unwrap();
    let mut components = SpanComponents::new(SpanObjectType::ProjectLogs);
    components.object_id = Some("project".into());
    components.row_id = Some("row".parse().unwrap());
    let exported = components.to_str();
    let update =
        || client.update_span_with_credentials("token", "org", &exported, SpanLog::default());

    let accepted = update().unwrap();
    assert!(accepted.submission().is_ok());
    let full = update().unwrap();
    assert!(matches!(
        full.submission(),
        Err(WriteError::Admission(EnqueueError::Full))
    ));
    assert!(matches!(
        full.await,
        Err(WriteError::Admission(EnqueueError::Full))
    ));
    assert_eq!(
        client
            .shutdown(Duration::from_secs(5))
            .await
            .unwrap()
            .delivered(),
        1
    );
    accepted.await.unwrap();

    let closed = update().unwrap();
    assert!(matches!(
        closed.submission(),
        Err(WriteError::Admission(EnqueueError::Closed))
    ));
    assert!(matches!(
        closed.await,
        Err(WriteError::Admission(EnqueueError::Closed))
    ));
    assert!(matches!(
        client.update_span_with_credentials("token", "org", "invalid", SpanLog::default()),
        Err(BraintrustError::InvalidConfig(_))
    ));
}
