mod support;
use std::sync::Arc;
use support::MockServer;

use braintrust_sdk_rust::{
    BraintrustClient, DeliveryError, EnqueueError, FlushError, ParentSpanInfo, SpanBuilder,
    SpanLog, WriteError,
};
use serde_json::{json, Value};
use wiremock::{
    matchers::{method, path},
    Mock, ResponseTemplate,
};

async fn client(server: &MockServer) -> BraintrustClient {
    BraintrustClient::builder()
        .skip_login(true)
        .api_url(server.uri())
        .app_url(server.uri())
        .build()
        .await
        .unwrap()
}
fn span_builder(client: &BraintrustClient) -> SpanBuilder {
    client
        .span_builder_with_credentials("token", "org")
        .parent_info(ParentSpanInfo::project_logs("project"))
}
async fn delivery_error(
    completion: braintrust_sdk_rust::Completion<braintrust_sdk_rust::DeliveryReceipt, WriteError>,
) -> Arc<DeliveryError> {
    assert!(completion.is_ok(), "observation was issued successfully");
    match completion.await {
        Err(WriteError::Delivery(error)) => error,
        other => panic!("expected delivery error, got {other:?}"),
    }
}

#[tokio::test]
async fn repeated_ends_share_a_retired_failure_without_replaying_or_poisoning_fresh_work() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/logs3"))
        .respond_with(ResponseTemplate::new(401))
        .with_priority(1)
        .up_to_n_times(1)
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/logs3"))
        .respond_with(ResponseTemplate::new(204))
        .with_priority(2)
        .expect(1)
        .mount(&server)
        .await;
    let client = client(&server).await;
    let finished = span_builder(&client).start_time(100.0).build();
    let first = finished.end_with_time(123.0);
    let second = finished.clone().end_with_time(456.0);
    let flush = client.flush();
    let error = delivery_error(first).await;
    assert!(Arc::ptr_eq(&error, &delivery_error(second).await));
    match flush.await {
        Err(FlushError::Delivery(failure)) => {
            assert_eq!(failure.failed(), 1);
            assert!(Arc::ptr_eq(&error, failure.cause()));
        }
        other => panic!("expected failed flush, got {other:?}"),
    }
    assert_eq!(client.flush().await.unwrap().delivered(), 0);
    assert!(Arc::ptr_eq(&error, &delivery_error(finished.end()).await));
    assert_eq!(finished.end_time(), Some(123.0));
    let fresh = span_builder(&client).build();
    fresh.end().await.unwrap();
    assert_eq!(client.flush().await.unwrap().delivered(), 0);
    let weak = Arc::downgrade(&error);
    drop(error);
    drop(finished);
    assert!(
        weak.upgrade().is_none(),
        "only the live finished span may retain its outcome"
    );
    assert_eq!(
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.url.path() == "/logs3")
            .count(),
        2
    );
}

#[tokio::test]
async fn finishing_a_parent_does_not_finish_its_child_and_explicit_updates_remain_independent() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/logs3"))
        .respond_with(ResponseTemplate::new(204))
        .expect(4)
        .mount(&server)
        .await;
    let client = client(&server).await;
    let parent = span_builder(&client).start_time(1.0).build();
    let context = parent.export().unwrap();
    let exported = context.to_str();
    let child = client
        .span_builder_with_credentials("token", "org")
        .parent_info(context.to_parent_span_info().unwrap())
        .start_time(2.0)
        .build();
    parent.end_with_time(10.0).await.unwrap();
    assert_eq!(child.end_time(), None);
    child
        .log(
            SpanLog::builder()
                .input(json!("child still active"))
                .build(),
        )
        .await
        .unwrap();
    child.end_with_time(20.0).await.unwrap();
    client
        .update_span_with_credentials(
            "token",
            "org",
            &exported,
            SpanLog::builder().output(json!("explicit patch")).build(),
        )
        .unwrap();
    client.flush().await.unwrap();
    let bodies: Vec<Value> = server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|r| r.url.path() == "/logs3")
        .map(|r| serde_json::from_slice(&r.body).unwrap())
        .collect();
    assert_eq!(bodies[1]["rows"][0]["input"], "child still active");
    assert!(bodies[1]["rows"][0]["metrics"].get("end").is_none());
    assert_eq!(bodies[2]["rows"][0]["metrics"]["start"], 2.0);
    assert_eq!(bodies[2]["rows"][0]["metrics"]["end"], 20.0, "{bodies:?}");
    assert_eq!(bodies[3]["rows"][0]["id"], parent.row_id().as_str());
    assert_eq!(bodies[3]["rows"][0]["output"], "explicit patch");
    assert_eq!(parent.end_time(), Some(10.0));
}

#[tokio::test]
async fn final_admission_rejection_is_visible_and_keeps_the_chosen_timestamp() {
    let server = MockServer::start().await;
    let client = client(&server).await;
    let span = span_builder(&client).start_time(100.0).build();
    client
        .shutdown(std::time::Duration::from_secs(1))
        .await
        .unwrap();
    let end = span.end_with_time(123.0);
    assert!(matches!(
        &*end,
        Err(WriteError::Admission(EnqueueError::Closed))
    ));
    assert!(matches!(
        end.await,
        Err(WriteError::Admission(EnqueueError::Closed))
    ));
    assert!(matches!(
        span.end_with_time(999.0).await,
        Err(WriteError::Admission(EnqueueError::Closed))
    ));
    assert_eq!(span.end_time(), Some(123.0));
    span.log(SpanLog::builder().input(json!("ignored")).build())
        .await
        .unwrap();
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn named_experiment_span_keeps_its_initial_name_in_the_final_snapshot() {
    let server = MockServer::start().await;
    Mock::given(method("POST")).and(path("/api/experiment/register"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"project":{"id":"project","name":"p"},"experiment":{"id":"experiment","name":"e"}})))
        .expect(1).mount(&server).await;
    Mock::given(method("POST"))
        .and(path("/logs3"))
        .respond_with(ResponseTemplate::new(204))
        .expect(1)
        .mount(&server)
        .await;
    let client = client(&server).await;
    let experiment = client
        .experiment_builder_with_credentials("token", "org")
        .project_name("p")
        .build()
        .unwrap();
    let span = experiment
        .start_span()
        .await
        .unwrap()
        .name("original")
        .start_time(100.0)
        .build();
    span.end_with_time(123.0).await.unwrap();
    span.log(SpanLog::builder().name("too late").build())
        .await
        .unwrap();
    let requests = server.received_requests().await.unwrap();
    let request = requests.iter().find(|r| r.url.path() == "/logs3").unwrap();
    let body: Value = serde_json::from_slice(&request.body).unwrap();
    assert_eq!(body["rows"][0]["span_attributes"]["name"], "original");
    assert_eq!(body["rows"][0]["metrics"]["start"], 100.0);
    assert_eq!(body["rows"][0]["metrics"]["end"], 123.0);
}

#[tokio::test]
async fn backfilled_span_keeps_its_creation_date_through_completion() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/logs3"))
        .respond_with(ResponseTemplate::new(204))
        .expect(2)
        .mount(&server)
        .await;
    let client = client(&server).await;
    let start = 1_704_067_200.0;
    let span = client
        .span_builder_with_credentials("token", "org")
        .parent_info(ParentSpanInfo::project_logs("project"))
        .created_at("2024-01-01T00:00:00Z".parse().unwrap())
        .start_time(start)
        .build();

    span.log(SpanLog::builder().input(json!("historical work")).build())
        .await
        .unwrap();
    span.end_with_time(start + 2.0).await.unwrap();

    let requests = server.received_requests().await.unwrap();
    let uploads: Vec<Value> = requests
        .iter()
        .filter(|request| request.url.path() == "/logs3")
        .map(|request| serde_json::from_slice(&request.body).unwrap())
        .collect();
    assert_eq!(uploads.len(), 2);
    for body in uploads {
        let row = &body["rows"][0];
        assert_eq!(row["created"], "2024-01-01T00:00:00Z");
        assert_eq!(row["metrics"]["start"], start);
    }
}
