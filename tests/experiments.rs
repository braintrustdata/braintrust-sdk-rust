mod support;

use support::MockServer;

use braintrust_sdk_rust::{
    BraintrustClient, BraintrustError, ExperimentBuilderError, ExperimentLogOptions, Feedback,
    SpanLog,
};
use serde_json::{json, Map, Value};
use wiremock::matchers::{method, path};
use wiremock::{Mock, ResponseTemplate};

#[tokio::test]
async fn experiment_log_flushes_to_logs_endpoint() {
    let server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/api/experiment/register"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "project": { "id": "proj-id", "name": "test-project" },
            "experiment": { "id": "exp-id", "name": "test-experiment" }
        })))
        .expect(1)
        .mount(&server)
        .await;

    Mock::given(method("POST"))
        .and(path("/logs3"))
        .respond_with(ResponseTemplate::new(200).set_body_string("{}"))
        .mount(&server)
        .await;

    let client = BraintrustClient::builder()
        .api_key("token")
        .app_url(server.uri())
        .api_url(server.uri())
        .environment("ci", Some("test"))
        .span_origin(
            braintrust_sdk_rust::SpanOrigin::builder()
                .name("experiment-client")
                .build(),
        )
        .build()
        .await
        .expect("client");

    let experiment = client
        .experiment_builder_with_credentials("token", "org-id")
        .project_name("test-project")
        .experiment_name("test-experiment")
        .build()
        .expect("build experiment");

    let _id = experiment
        .log(
            SpanLog::builder()
                .name("arithmetic")
                .input(json!({"question": "What is 2+2?"}))
                .output(json!({"answer": "4"}))
                .expected(json!({"answer": "4"}))
                .score("accuracy", 1.0)
                .context(Map::from_iter([(
                    "source".into(),
                    json!({"nested": [1, true]}),
                )]))
                .span_attribute("custom_attribute", json!({"key": "value"}))
                .build(),
        )
        .await
        .unwrap();

    experiment.flush().await.expect("flush");
    client.flush().await.expect("client flush");

    let logs_requests: Vec<_> = server
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .filter(|request| request.url.path() == "/logs3")
        .collect();
    assert!(!logs_requests.is_empty(), "expected logs request");

    let body: Value = serde_json::from_slice(&logs_requests[0].body).expect("json body");
    assert_eq!(body["api_version"], 2);
    let row = body["rows"]
        .as_array()
        .and_then(|rows| rows.first())
        .expect("row");
    assert_eq!(row["experiment_id"], "exp-id");
    assert_eq!(row["span_attributes"]["name"], "arithmetic");
    assert_eq!(row["span_attributes"]["type"], "eval");
    assert_eq!(
        row["span_attributes"]["custom_attribute"],
        json!({"key": "value"})
    );
    assert_eq!(row["context"]["source"], json!({"nested": [1, true]}));
    assert_eq!(row["context"]["span_origin"]["name"], "experiment-client");
    assert_eq!(
        row["context"]["span_origin"]["environment"],
        json!({"type":"ci", "name":"test"})
    );
}

#[tokio::test]
async fn experiment_builder_requires_project_name() {
    support::use_dedicated_runtime();
    let client = BraintrustClient::builder()
        .api_key("token")
        .api_url("https://api.braintrust.dev")
        .build()
        .await
        .expect("client");

    let result = client
        .experiment_builder_with_credentials("token", "org-id")
        .experiment_name("test-experiment")
        .build();

    assert!(result.is_err());
}

#[tokio::test]
async fn experiment_tags_are_registered_and_must_be_unique() {
    let server = experiment_server(registered()).await;
    let client = BraintrustClient::builder()
        .app_url(server.uri())
        .api_url(server.uri())
        .build_without_login()
        .unwrap();
    let builder = client
        .experiment_builder_with_credentials("token", "org-id")
        .project_name("test-project");

    let duplicate = builder.clone().tags(vec!["a".into()]).tag("a").build();
    assert!(matches!(
        duplicate,
        Err(ExperimentBuilderError::DuplicateTag { tag, .. }) if tag == "a"
    ));

    let experiment = builder.tags(vec!["a".into()]).tag("b").build().unwrap();
    experiment.project().await.unwrap();
    let requests = server.received_requests().await.unwrap();
    let registration: Value = requests
        .iter()
        .find(|request| request.url.path() == "/api/experiment/register")
        .map(|request| serde_json::from_slice(&request.body).unwrap())
        .unwrap();
    assert_eq!(registration["tags"], json!(["a", "b"]));
}

#[tokio::test]
async fn experiment_log_feedback_sends_merge_event() {
    let server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/api/experiment/register"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "project": { "id": "proj-id", "name": "test-project" },
            "experiment": { "id": "exp-id", "name": "test-experiment" }
        })))
        .expect(1)
        .mount(&server)
        .await;

    Mock::given(method("POST"))
        .and(path("/logs3"))
        .respond_with(ResponseTemplate::new(200).set_body_string("{}"))
        .mount(&server)
        .await;

    let client = BraintrustClient::builder()
        .api_key("token")
        .app_url(server.uri())
        .api_url(server.uri())
        .build()
        .await
        .expect("client");

    let experiment = client
        .experiment_builder_with_credentials("token", "org-id")
        .project_name("test-project")
        .build()
        .expect("build experiment");

    // Log an event
    let id = experiment
        .log(SpanLog::builder().input(json!("test input")).build())
        .await
        .unwrap();

    // Log feedback on the event
    experiment
        .log_feedback(
            &id,
            Feedback::builder()
                .score("human_rating", 0.9)
                .comment("Good response")
                .build(),
        )
        .await
        .unwrap();

    experiment.flush().await.expect("flush");
    client.flush().await.expect("client flush");

    // Verify at least one logs request was made
    let logs_requests: Vec<_> = server
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .filter(|request| request.url.path() == "/logs3")
        .collect();
    assert!(!logs_requests.is_empty(), "expected logs requests");
}

#[tokio::test]
async fn experiment_summarize_returns_summary() {
    let server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/api/experiment/register"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "project": { "id": "proj-id", "name": "test-project" },
            "experiment": { "id": "exp-id", "name": "test-experiment" }
        })))
        .mount(&server)
        .await;

    Mock::given(method("POST"))
        .and(path("/logs3"))
        .respond_with(ResponseTemplate::new(200).set_body_string("{}"))
        .mount(&server)
        .await;

    // Mock base experiment fetch - return 400 (no base experiment)
    Mock::given(method("POST"))
        .and(path("/api/base_experiment/get_id"))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({
            "error": "No base experiment"
        })))
        .mount(&server)
        .await;

    // Mock experiment comparison
    Mock::given(method("GET"))
        .and(path("/experiment-comparison2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "scores": {
                "accuracy": {
                    "score": 0.95,
                    "diff": 0.05,
                    "improvements": 10,
                    "regressions": 2
                }
            },
            "metrics": {}
        })))
        .mount(&server)
        .await;

    let client = BraintrustClient::builder()
        .api_key("token")
        .app_url(server.uri())
        .api_url(server.uri())
        .build()
        .await
        .expect("client");

    let experiment = client
        .experiment_builder_with_credentials("token", "org-id")
        .project_name("test-project")
        .experiment_name("my-experiment")
        .build()
        .expect("build experiment");

    // Log an event first
    experiment
        .log(SpanLog::builder().input(json!("test")).build())
        .await
        .unwrap();

    let summary = experiment.summarize().await.expect("summarize");

    assert_eq!(summary.project_name(), "test-project");
    assert_eq!(summary.experiment_name(), "test-experiment");
    assert_eq!(summary.project_id(), Some("proj-id"));
    assert_eq!(summary.experiment_id(), Some("exp-id"));

    // Verify scores from comparison API
    let scores = summary.scores();
    assert!(scores.contains_key("accuracy"));
    let accuracy_score = scores.get("accuracy").unwrap();
    assert_eq!(accuracy_score.score(), 0.95);
    assert_eq!(accuracy_score.diff(), Some(0.05));
    assert_eq!(accuracy_score.improvements(), Some(10));
    assert_eq!(accuracy_score.regressions(), Some(2));
}

async fn experiment_server(register: ResponseTemplate) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/experiment/register"))
        .respond_with(register)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/logs3"))
        .respond_with(ResponseTemplate::new(200).set_body_string("{}"))
        .mount(&server)
        .await;
    server
}
fn registered() -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(json!({
        "project": { "id": "proj-id", "name": "test-project" },
        "experiment": { "id": "exp-id", "name": "test-experiment" }
    }))
}
async fn uploaded_rows(server: &MockServer) -> Vec<Value> {
    server
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .filter(|request| request.url.path() == "/logs3")
        .flat_map(|request| {
            let body: Value = serde_json::from_slice(&request.body).unwrap();
            body["rows"].as_array().unwrap().clone()
        })
        .collect()
}

#[tokio::test]
async fn feedback_is_not_overwritten_by_a_later_flush() {
    let server = experiment_server(registered()).await;
    let client = BraintrustClient::builder()
        .app_url(server.uri())
        .api_url(server.uri())
        .build_without_login()
        .unwrap();
    let experiment = client
        .experiment_builder_with_credentials("token", "org-id")
        .project_name("test-project")
        .build()
        .unwrap();
    let id = experiment
        .log(SpanLog::builder().score("accuracy", 0.2).build())
        .await
        .unwrap();
    experiment
        .log_feedback(&id, Feedback::builder().score("accuracy", 0.9).build())
        .await
        .unwrap();
    experiment.flush().await.unwrap();
    let scores: Vec<_> = uploaded_rows(&server)
        .await
        .into_iter()
        .filter_map(|row| row["scores"]["accuracy"].as_f64())
        .collect();
    assert_eq!(scores.last(), Some(&0.9), "uploaded scores: {scores:?}");
}

#[tokio::test]
async fn flush_covers_writes_started_before_it_even_if_not_awaited() {
    let server = experiment_server(registered()).await;
    let client = BraintrustClient::builder()
        .app_url(server.uri())
        .api_url(server.uri())
        .build_without_login()
        .unwrap();
    let experiment = client
        .experiment_builder_with_credentials("token", "org-id")
        .project_name("test-project")
        .build()
        .unwrap();
    // Started, never awaited; the write first waits for registration.
    drop(experiment.log(SpanLog::builder().input(json!("not awaited")).build()));
    experiment.flush().await.unwrap();
    let rows = uploaded_rows(&server).await;
    assert!(
        rows.iter().any(|row| row["input"] == "not awaited"),
        "{rows:?}"
    );
}

#[tokio::test]
async fn a_failed_registration_is_not_retried_by_every_write() {
    let server = experiment_server(ResponseTemplate::new(500)).await;
    let client = BraintrustClient::builder()
        .app_url(server.uri())
        .api_url(server.uri())
        .build_without_login()
        .unwrap();
    let experiment = client
        .experiment_builder_with_credentials("token", "org-id")
        .project_name("test-project")
        .build()
        .unwrap();
    for _ in 0..3 {
        experiment
            .log(SpanLog::builder().input(json!("row")).build())
            .await
            .unwrap_err();
    }
    let registrations = server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|request| request.url.path() == "/api/experiment/register")
        .count();
    assert_eq!(registrations, 1);
}

#[tokio::test]
async fn client_flush_covers_experiment_log_during_registration() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/experiment/register"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(std::time::Duration::from_millis(200))
                .set_body_json(json!({
                    "project": {"id":"proj-id","name":"test-project"},
                    "experiment": {"id":"exp-id","name":"test-experiment"}
                })),
        )
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/logs3"))
        .respond_with(ResponseTemplate::new(200).set_body_string("{}"))
        .mount(&server)
        .await;
    let client = BraintrustClient::builder()
        .app_url(server.uri())
        .api_url(server.uri())
        .build_without_login()
        .unwrap();
    let experiment = client
        .experiment_builder_with_credentials("token", "org-id")
        .project_name("test-project")
        .build()
        .unwrap();
    let write = experiment.log(SpanLog::builder().input(json!("pending")).build());
    let report = client.flush().await.unwrap();
    write.await.unwrap();
    assert_eq!(report.delivered(), 1);
}

#[tokio::test]
async fn client_shutdown_drains_experiment_log_during_registration() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/experiment/register"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(std::time::Duration::from_millis(100))
                .set_body_json(json!({
                    "project":{"id":"proj-id","name":"test-project"},
                    "experiment":{"id":"exp-id","name":"test-experiment"}
                })),
        )
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/logs3"))
        .respond_with(ResponseTemplate::new(200).set_body_string("{}"))
        .mount(&server)
        .await;
    let client = BraintrustClient::builder()
        .app_url(server.uri())
        .api_url(server.uri())
        .build_without_login()
        .unwrap();
    let experiment = client
        .experiment_builder_with_credentials("token", "org-id")
        .project_name("test-project")
        .build()
        .unwrap();
    let write = experiment.log(SpanLog::builder().input(json!("pending")).build());
    let report = client
        .shutdown(std::time::Duration::from_secs(5))
        .await
        .unwrap();
    write.await.unwrap();
    assert_eq!(report.delivered(), 1);
}

#[tokio::test]
async fn experiment_flush_reports_failure_of_write_waiting_for_registration() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/experiment/register"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(std::time::Duration::from_millis(100))
                .set_body_json(json!({
                    "project":{"id":"proj-id","name":"test-project"},
                    "experiment":{"id":"exp-id","name":"test-experiment"}
                })),
        )
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/logs3"))
        .respond_with(ResponseTemplate::new(400).set_body_string("rejected"))
        .mount(&server)
        .await;
    let client = BraintrustClient::builder()
        .app_url(server.uri())
        .api_url(server.uri())
        .build_without_login()
        .unwrap();
    let experiment = client
        .experiment_builder_with_credentials("token", "org-id")
        .project_name("test-project")
        .build()
        .unwrap();
    let write = experiment.log(SpanLog::builder().input(json!("pending")).build());
    let flush = experiment.flush();
    write.await.unwrap();
    assert!(flush.await.is_err());
}

#[tokio::test]
async fn traced_ends_and_flushes_its_root_span_when_the_callback_panics() {
    use futures::FutureExt;
    let server = experiment_server(registered()).await;
    let client = BraintrustClient::builder()
        .app_url(server.uri())
        .api_url(server.uri())
        .build_without_login()
        .unwrap();
    let experiment = client
        .experiment_builder_with_credentials("token", "org-id")
        .project_name("test-project")
        .build()
        .unwrap();
    let traced = experiment.traced(|span| async move {
        span.log(SpanLog::builder().input(json!("before panic")).build());
        if true {
            panic!("boom");
        }
    });
    let payload = std::panic::AssertUnwindSafe(traced)
        .catch_unwind()
        .await
        .expect_err("the callback's panic resumes in the awaiter");
    assert_eq!(payload.downcast_ref::<&str>(), Some(&"boom"));
    // The root was ended and flushed before the panic resumed.
    let rows = uploaded_rows(&server).await;
    let root = rows
        .iter()
        .find(|row| row["error"] == "callback panicked: boom")
        .unwrap_or_else(|| panic!("no root row recorded the panic: {rows:?}"));
    assert!(root["metrics"]["end"].is_number(), "{root:?}");
    assert!(
        rows.iter().any(|row| row["input"] == "before panic"),
        "{rows:?}"
    );
}

#[tokio::test]
async fn traced_root_spans_are_eval_typed_and_their_children_untyped() {
    let server = experiment_server(registered()).await;
    let client = BraintrustClient::builder()
        .app_url(server.uri())
        .api_url(server.uri())
        .build_without_login()
        .unwrap();
    let experiment = client
        .experiment_builder_with_credentials("token", "org-id")
        .project_name("test-project")
        .build()
        .unwrap();
    experiment.traced(|_root| async {}).await.unwrap();
    let parent = experiment.clone();
    experiment
        .traced_with(
            |span| span.name("checkout"),
            |root| async move {
                let parent_info = root.export().unwrap().to_parent_span_info().unwrap();
                let child = parent.start_span().await.unwrap();
                let child = child.parent_info(parent_info).name("child").build();
                child.end().await.unwrap();
            },
        )
        .await
        .unwrap();

    let rows = uploaded_rows(&server).await;
    let attributes = |name: &str| {
        rows.iter()
            .find(|row| row["span_attributes"]["name"] == name)
            .unwrap_or_else(|| panic!("no {name} row: {rows:?}"))["span_attributes"]
            .clone()
    };
    assert_eq!(attributes("root")["type"], "eval");
    assert_eq!(attributes("checkout")["type"], "eval");
    assert!(attributes("child").get("type").is_none(), "{rows:?}");
}

#[tokio::test]
async fn top_level_log_after_spans_is_rejected_unless_allowed() {
    let server = experiment_server(registered()).await;
    let client = BraintrustClient::builder()
        .app_url(server.uri())
        .api_url(server.uri())
        .build_without_login()
        .unwrap();
    let experiment = client
        .experiment_builder_with_credentials("token", "org-id")
        .project_name("test-project")
        .build()
        .unwrap();
    let span = experiment.start_span().await.unwrap().build();

    let rejected = experiment.log(SpanLog::builder().input(json!("rejected")).build());
    assert!(matches!(
        rejected.submission(),
        Err(BraintrustError::LogMixedWithSpans)
    ));
    assert!(matches!(
        rejected.await,
        Err(BraintrustError::LogMixedWithSpans)
    ));
    let allowed = ExperimentLogOptions::default().allow_concurrent_with_spans(true);
    experiment
        .log_with_options(SpanLog::builder().input(json!("allowed")).build(), allowed)
        .await
        .unwrap();
    span.end().await.unwrap();
    experiment.flush().await.unwrap();

    let rows = uploaded_rows(&server).await;
    assert!(
        rows.iter().all(|row| row["input"] != "rejected"),
        "{rows:?}"
    );
    assert!(rows.iter().any(|row| row["input"] == "allowed"), "{rows:?}");
}

#[tokio::test]
async fn top_level_log_is_rejected_as_soon_as_traced_is_called() {
    let server = experiment_server(registered()).await;
    let client = BraintrustClient::builder()
        .app_url(server.uri())
        .api_url(server.uri())
        .build_without_login()
        .unwrap();
    let experiment = client
        .experiment_builder_with_credentials("token", "org-id")
        .project_name("test-project")
        .build()
        .unwrap();
    let (release, released) = tokio::sync::oneshot::channel::<()>();
    let traced = experiment.traced(|_span| async move {
        let _ = released.await;
    });
    // Without yielding, so the traced operation may not have started yet.
    let rejected = experiment.log(SpanLog::builder().input(json!("rejected")).build());
    assert!(matches!(
        rejected.submission(),
        Err(BraintrustError::LogMixedWithSpans)
    ));
    let _ = release.send(());
    traced.await.unwrap();

    let rows = uploaded_rows(&server).await;
    assert!(
        rows.iter().all(|row| row["input"] != "rejected"),
        "{rows:?}"
    );
}

#[tokio::test]
async fn dropping_a_traced_completion_does_not_cancel_its_callback() {
    let server = experiment_server(registered()).await;
    let client = BraintrustClient::builder()
        .app_url(server.uri())
        .api_url(server.uri())
        .build_without_login()
        .unwrap();
    let experiment = client
        .experiment_builder_with_credentials("token", "org-id")
        .project_name("test-project")
        .build()
        .unwrap();
    let (finished, ran) = tokio::sync::oneshot::channel();
    drop(experiment.traced(|span| async move {
        span.log(SpanLog::builder().input(json!("unobserved")).build());
        let _ = finished.send(());
    }));
    tokio::time::timeout(std::time::Duration::from_secs(5), ran)
        .await
        .unwrap()
        .unwrap();
    // The callback signals before `traced` ends its root, so keep flushing until
    // the unobserved operation has delivered the finished span.
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        client.flush().await.unwrap();
        let rows = uploaded_rows(&server).await;
        if rows
            .iter()
            .any(|row| row["input"] == "unobserved" && row["metrics"]["end"].is_number())
        {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "{rows:?}");
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn client_flush_reports_the_registration_failure_of_a_waiting_write() {
    let server = experiment_server(
        ResponseTemplate::new(403)
            .set_delay(std::time::Duration::from_millis(100))
            .set_body_string("denied"),
    )
    .await;
    let client = BraintrustClient::builder()
        .app_url(server.uri())
        .api_url(server.uri())
        .build_without_login()
        .unwrap();
    let experiment = client
        .experiment_builder_with_credentials("token", "org-id")
        .project_name("test-project")
        .build()
        .unwrap();
    let write = experiment.log(SpanLog::builder().input(json!("pending")).build());
    let flush = client.flush();
    write.await.unwrap_err();
    let Err(braintrust_sdk_rust::FlushError::Delivery(failure)) = flush.await else {
        panic!("the flush must report the write that failed registration");
    };
    assert!(matches!(
        failure
            .cause()
            .cause()
            .downcast_ref::<braintrust_sdk_rust::BraintrustError>(),
        Some(braintrust_sdk_rust::BraintrustError::Api { status: 403, .. })
    ));
}

#[tokio::test]
async fn traced_reports_a_callback_write_that_failed_before_its_flush() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/experiment/register"))
        .respond_with(registered())
        .mount(&server)
        .await;
    // The callback's own write fails; the root's final write then succeeds.
    Mock::given(method("POST"))
        .and(path("/logs3"))
        .respond_with(ResponseTemplate::new(400).set_body_string("rejected"))
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/logs3"))
        .respond_with(ResponseTemplate::new(200).set_body_string("{}"))
        .mount(&server)
        .await;
    let client = BraintrustClient::builder()
        .app_url(server.uri())
        .api_url(server.uri())
        .build_without_login()
        .unwrap();
    let experiment = client
        .experiment_builder_with_credentials("token", "org-id")
        .project_name("test-project")
        .build()
        .unwrap();
    let result = experiment
        .traced(|span| async move {
            // The callback ignores its write's failure, which finishes before
            // `traced` flushes.
            span.log(SpanLog::builder().input(json!("lost")).build())
                .await
                .unwrap_err();
        })
        .await;
    assert!(result.is_err(), "traced must report the failed write");
    assert_eq!(uploaded_rows(&server).await.len(), 2);
}
