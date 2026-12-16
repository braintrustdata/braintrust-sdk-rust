//! A background login publishes one terminal outcome to every operation that
//! depends on it.
mod support;

use braintrust_sdk_rust::{BraintrustClient, BraintrustError, ExecutionError, FlushError};
use serde_json::{json, Map, Value};
use std::sync::Arc;
use std::time::Duration;
use support::MockServer;
use wiremock::{
    matchers::{method, path},
    Mock, ResponseTemplate,
};

/// Far below the 30 second login timeout, so a pass shows the outcome was
/// published rather than timed out.
const PROMPTLY: Duration = Duration::from_secs(5);

fn row(id: &str) -> Map<String, Value> {
    json!({"id": id, "project_id": "project", "log_id": "g"})
        .as_object()
        .unwrap()
        .clone()
}

async fn background_client(server: &MockServer) -> BraintrustClient {
    BraintrustClient::builder()
        .api_key("test-key")
        .app_url(server.uri())
        .api_url(server.uri())
        .build()
        .await
        .unwrap()
}

async fn promptly<T>(operation: impl std::future::Future<Output = T>) -> T {
    tokio::time::timeout(PROMPTLY, operation)
        .await
        .expect("the login outcome must arrive before the login timeout")
}

/// The shared failure behind a failed login-dependent operation.
fn login_failure<T>(result: Result<T, BraintrustError>) -> Arc<BraintrustError> {
    match result {
        Err(BraintrustError::Resource(failure)) => failure,
        Err(error) => panic!("expected the shared login failure, got {error:?}"),
        Ok(_) => panic!("expected the operation to fail"),
    }
}

fn api_status(error: &BraintrustError) -> Option<u16> {
    match error {
        BraintrustError::Api { status, .. } => Some(*status),
        _ => None,
    }
}

#[tokio::test]
async fn login_debug_redacts_the_key_and_keeps_routing_information() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/apikey/login"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "org_info": [{"id": "probe-org-id", "name": "probe-org-name"}]
        })))
        .expect(1)
        .mount(&server)
        .await;
    let client = background_client(&server).await;
    let login = promptly(client.wait_for_login()).await.unwrap();

    assert_eq!(login.api_key().as_deref(), Some("test-key"));
    let debug = format!("{login:?}");
    assert!(!debug.contains("test-key"));
    assert!(debug.contains("probe-org-id"));
    assert!(debug.contains("probe-org-name"));
    assert!(debug.contains(&server.uri()));
}

#[tokio::test]
async fn rejected_login_reaches_every_waiter_and_pending_write_without_retrying() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/apikey/login"))
        .respond_with(
            ResponseTemplate::new(401)
                .set_delay(Duration::from_millis(200))
                .set_body_string("invalid api key"),
        )
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/logs3"))
        .respond_with(ResponseTemplate::new(200).set_body_string("{}"))
        .expect(0)
        .mount(&server)
        .await;
    let client = background_client(&server).await;

    // All of these start while the login request is still in flight.
    let first = client.wait_for_login();
    let second = client.wait_for_login();
    let builder = client.span_builder();
    let write = client.log_rows([row("pending")]);
    let flush = client.flush();

    let (first, second, builder, write, flush) =
        promptly(async { futures::join!(first, second, builder, write, flush) }).await;
    let first = login_failure(first);
    assert_eq!(api_status(&first), Some(401));
    assert!(Arc::ptr_eq(&first, &login_failure(second)));
    assert!(Arc::ptr_eq(&first, &login_failure(builder)));
    assert!(Arc::ptr_eq(&first, &login_failure(write)));
    let Err(FlushError::Delivery(failure)) = flush else {
        panic!("flush must report the pending write, got {flush:?}");
    };
    assert_eq!(failure.failed(), 1);
    let cause = failure.cause().cause().downcast_ref::<BraintrustError>();
    assert_eq!(cause.and_then(api_status), Some(401));

    // The failure is kept: later callers get it without logging in again.
    let later = promptly(client.wait_for_login()).await;
    assert!(Arc::ptr_eq(&first, &login_failure(later)));
    assert!(!client.is_logged_in());
}

#[tokio::test]
async fn unknown_organization_fails_login_without_retrying() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/apikey/login"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"org_info": [{"id": "org-1", "name": "Other"}]})),
        )
        .expect(1)
        .mount(&server)
        .await;
    let client = BraintrustClient::builder()
        .api_key("test-key")
        .app_url(server.uri())
        .api_url(server.uri())
        .org_name("Missing")
        .build()
        .await
        .unwrap();

    let error = login_failure(promptly(client.wait_for_login()).await);
    assert!(
        matches!(&*error, BraintrustError::InvalidConfig(message) if message.contains("Missing"))
    );
}

#[tokio::test]
async fn transient_login_failures_are_retried_until_a_terminal_one() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/apikey/login"))
        .respond_with(ResponseTemplate::new(503))
        .up_to_n_times(2)
        .expect(2)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/apikey/login"))
        .respond_with(ResponseTemplate::new(403))
        .expect(1)
        .mount(&server)
        .await;
    let client = background_client(&server).await;

    let error = login_failure(promptly(client.wait_for_login()).await);
    assert_eq!(api_status(&error), Some(403));
}

#[tokio::test]
async fn shutdown_ends_a_pending_login_for_its_waiters() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/apikey/login"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(Duration::from_secs(60))
                .set_body_json(json!({"org_info": [{"id": "org-1", "name": "org"}]})),
        )
        .mount(&server)
        .await;

    // With nothing to drain, the login ends as soon as shutdown starts.
    let client = background_client(&server).await;
    let waiting = client.wait_for_login();
    let builder = client.span_builder();
    client.shutdown(Duration::from_secs(5)).await.unwrap();
    let (waiting, builder) = promptly(async { futures::join!(waiting, builder) }).await;
    let error = login_failure(waiting);
    assert!(error
        .to_string()
        .contains("shut down before login finished"));
    assert!(Arc::ptr_eq(&error, &login_failure(builder)));

    // A pending write keeps the login running until the shutdown deadline.
    let client = background_client(&server).await;
    let write = client.log_rows([row("pending")]);
    let waiting = client.wait_for_login();
    assert!(matches!(
        promptly(client.shutdown(Duration::from_millis(100))).await,
        Err(braintrust_sdk_rust::ShutdownError::Execution(
            ExecutionError::TimedOut
        ))
    ));
    assert!(promptly(write).await.is_err());
    let error = login_failure(promptly(waiting).await);
    assert!(error
        .to_string()
        .contains("shut down before login finished"));
}

#[tokio::test]
async fn derived_facade_shutdown_leaves_the_shared_login_running() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/apikey/login"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(Duration::from_millis(200))
                .set_body_json(json!({"org_info": [{"id": "org-1", "name": "org"}]})),
        )
        .expect(1)
        .mount(&server)
        .await;
    let client = background_client(&server).await;

    client
        .project("project")
        .shutdown(Duration::from_secs(1))
        .await
        .unwrap();
    let state = promptly(client.wait_for_login()).await.unwrap();
    assert_eq!(state.org_id().as_deref(), Some("org-1"));
}
