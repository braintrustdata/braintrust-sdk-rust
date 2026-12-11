//! Feedback matches the other Braintrust SDKs on the wire for every target:
//! scores, expected and tags are an identity-preserving merge attributed to
//! the feedback source, and a comment is its own row pointing at the original.
mod support;

use support::MockServer;

use braintrust_sdk_rust::{
    BraintrustClient, BraintrustError, Feedback, FeedbackSource, ParentSpanInfo, SpanComponents,
    SpanLog, SpanObjectType,
};
use serde_json::{json, Map, Value};
use wiremock::matchers::{method, path};
use wiremock::{Mock, ResponseTemplate};

fn experiment(client: &BraintrustClient) -> braintrust_sdk_rust::Experiment {
    client
        .experiment_builder_with_credentials("token", "org-id")
        .project_name("test-project")
        .build()
        .unwrap()
}

async fn server() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/apikey/login"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"org_info": [
                {"id": "org-id", "name": "org-name", "api_url": server.uri()}
            ]})),
        )
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/project/register"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "project": { "id": "proj-id" }
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/apikey/login"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"org_info": [
                {"id": "org-id", "name": "org-name", "api_url": server.uri()}
            ]})),
        )
        .mount(&server)
        .await;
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
    server
}

fn offline_client(server: &MockServer) -> BraintrustClient {
    BraintrustClient::builder()
        .app_url(server.uri())
        .api_url(server.uri())
        .build_without_login()
        .expect("client")
}

async fn logged_in_client(server: &MockServer) -> BraintrustClient {
    BraintrustClient::builder()
        .api_key("key")
        .app_url(server.uri())
        .api_url(server.uri())
        .build()
        .await
        .expect("client")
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

/// Span rows carry trace identity; feedback rows never do.
fn span_rows(rows: &[Value]) -> Vec<&Value> {
    rows.iter()
        .filter(|row| row.get("span_id").is_some())
        .collect()
}

fn feedback_rows(rows: &[Value]) -> Vec<Value> {
    rows.iter()
        .filter(|row| row.get("span_id").is_none())
        .cloned()
        .collect()
}

/// A comment row's fresh id and creation time cannot be predicted; check and
/// remove them so the rest of the row can be compared exactly.
fn without_comment_identity(mut row: Value, original: &str) -> Value {
    let object = row.as_object_mut().unwrap();
    let id = object.remove("id").unwrap();
    assert!(id.is_string() && id != original, "comment id {id}");
    assert!(object.remove("created").unwrap().is_string());
    row
}

fn full_feedback() -> Feedback {
    Feedback::builder()
        .score("accuracy", 0.0)
        .score("helpfulness", 1.0)
        .expected(json!({"answer": "4"}))
        .tag("reviewed")
        .comment("Good response")
        .metadata_entry("user_id", "alice")
        .source(FeedbackSource::App)
        .build()
}

#[tokio::test]
async fn experiment_feedback_merges_scores_and_adds_a_comment_row() {
    let server = server().await;
    let client = offline_client(&server);
    let experiment = experiment(&client);
    let id = experiment
        .log(SpanLog::builder().input(json!("question")).build())
        .await
        .unwrap();
    experiment.log_feedback(&id, full_feedback()).await.unwrap();
    experiment.flush().await.unwrap();

    let rows = uploaded_rows(&server).await;
    // The original row is sent unchanged, and feedback is never folded into it.
    let original = span_rows(&rows);
    assert_eq!(original.len(), 1, "{rows:?}");
    assert_eq!(original[0]["id"], id.as_str());
    assert_eq!(original[0]["_audit_source"], "api");
    assert!(original[0]["root_span_id"].is_string());
    assert!(original[0].get("scores").is_none());

    let feedback = feedback_rows(&rows);
    assert_eq!(feedback.len(), 2, "{feedback:?}");
    assert_eq!(
        feedback[0],
        json!({
            "id": id,
            "_is_merge": true,
            "experiment_id": "exp-id",
            "org_id": "org-id",
            "scores": {"accuracy": 0.0, "helpfulness": 1.0},
            "expected": {"answer": "4"},
            "tags": ["reviewed"],
            "_audit_source": "app",
            "_audit_metadata": {"user_id": "alice"},
        })
    );
    assert_eq!(
        without_comment_identity(feedback[1].clone(), id.as_str()),
        json!({
            "experiment_id": "exp-id",
            "org_id": "org-id",
            "origin": {"id": id},
            "comment": {"text": "Good response"},
            "_audit_source": "app",
            "_audit_metadata": {"user_id": "alice"},
        })
    );
}

#[tokio::test]
async fn experiment_update_span_leaves_trace_identity_alone() {
    let server = server().await;
    let client = offline_client(&server);
    let experiment = experiment(&client);
    experiment
        .update_span(
            &row("row-id"),
            SpanLog::builder().output(json!("later")).build(),
        )
        .await
        .unwrap();
    experiment.flush().await.unwrap();

    let rows = uploaded_rows(&server).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    for field in ["span_id", "root_span_id", "span_parents", "created"] {
        assert!(rows[0].get(field).is_none(), "{field} sent: {}", rows[0]);
    }
    assert_eq!(rows[0]["id"], "row-id");
    assert_eq!(rows[0]["_is_merge"], true);
}

#[tokio::test]
async fn feedback_with_only_scores_defaults_to_an_external_source() {
    let server = server().await;
    let client = offline_client(&server);
    let experiment = experiment(&client);
    experiment
        .log_feedback(
            &row("row-id"),
            Feedback::builder().score("accuracy", 1.0).build(),
        )
        .await
        .unwrap();
    experiment.flush().await.unwrap();

    assert_eq!(
        uploaded_rows(&server).await,
        [json!({
            "id": "row-id",
            "_is_merge": true,
            "experiment_id": "exp-id",
            "org_id": "org-id",
            "scores": {"accuracy": 1.0},
            "_audit_source": "external",
        })]
    );
}

#[tokio::test]
async fn feedback_with_only_a_comment_sends_no_update() {
    let server = server().await;
    let client = offline_client(&server);
    let experiment = experiment(&client);
    experiment
        .log_feedback(
            &row("row-id"),
            Feedback::builder()
                .comment("Looks wrong")
                .source(FeedbackSource::Api)
                .build(),
        )
        .await
        .unwrap();
    experiment.flush().await.unwrap();

    let rows = uploaded_rows(&server).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(
        without_comment_identity(rows[0].clone(), "row-id"),
        json!({
            "experiment_id": "exp-id",
            "org_id": "org-id",
            "origin": {"id": "row-id"},
            "comment": {"text": "Looks wrong"},
            "_audit_source": "api",
        })
    );
}

#[tokio::test]
async fn feedback_with_nothing_to_record_or_an_invalid_score_is_rejected() {
    let server = server().await;
    let client = offline_client(&server);
    let experiment = experiment(&client);
    let empty = Feedback::builder()
        .metadata(Map::from_iter([("user_id".into(), json!("alice"))]))
        .comment("")
        .build();
    let attempt = experiment.log_feedback(&row("row-id"), empty);
    assert!(attempt.is_err(), "rejected at issuance");
    assert!(matches!(
        attempt.await,
        Err(BraintrustError::InvalidConfig(_))
    ));
    let invalid = Feedback::builder()
        .score("accuracy", f64::NAN)
        .comment("note")
        .build();
    let attempt = experiment.log_feedback(&row("row-id"), invalid);
    assert!(attempt.is_err(), "rejected at issuance");
    assert!(matches!(
        attempt.await,
        Err(BraintrustError::InvalidScore(_))
    ));
    experiment.flush().await.unwrap();
    assert!(uploaded_rows(&server).await.is_empty());
}

#[tokio::test]
async fn client_update_span_without_exported_ids_leaves_trace_identity_alone() {
    let server = server().await;
    let client = offline_client(&server);
    let mut components =
        braintrust_sdk_rust::SpanComponents::new(braintrust_sdk_rust::SpanObjectType::Experiment);
    components.object_id = Some("exp-id".into());
    components.row_id = Some("row-id".parse().unwrap());
    client
        .update_span_with_credentials_tracked(
            "token",
            "org-id",
            &components.to_str(),
            SpanLog::builder().output(json!("later")).build(),
        )
        .unwrap()
        .await
        .unwrap();

    let rows = uploaded_rows(&server).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    for field in ["span_id", "root_span_id", "span_parents", "created"] {
        assert!(rows[0].get(field).is_none(), "{field} sent: {}", rows[0]);
    }
}

#[tokio::test]
async fn project_feedback_with_only_scores_defaults_to_an_external_source() {
    let server = server().await;
    let client = logged_in_client(&server).await;
    client
        .project("demo-project")
        .log_feedback(
            &row("row-id"),
            Feedback::builder().score("accuracy", 1.0).build(),
        )
        .await
        .unwrap();
    client.flush().await.unwrap();

    let rows = uploaded_rows(&server).await;
    assert_eq!(
        rows,
        [json!({
            "id": "row-id",
            "_is_merge": true,
            "project_id": "proj-id",
            "log_id": "g",
            "org_id": "org-id",
            "org_name": "org-name",
            "scores": {"accuracy": 1.0},
            "_audit_source": "external",
        })]
    );
}

#[tokio::test]
async fn span_feedback_with_only_a_comment_leaves_the_child_span_in_its_trace() {
    let server = server().await;
    let client = offline_client(&server);
    let root = client
        .span_builder_with_credentials("token", "org-id")
        .project_name("demo-project")
        .build();
    let exported = root.export().unwrap();
    let child = client
        .span_builder_with_credentials("token", "org-id")
        .parent_info(ParentSpanInfo::FullSpan {
            object_type: SpanObjectType::ProjectLogs,
            object_id: Some("proj-id".into()),
            compute_object_metadata_args: None,
            span_id: exported.span_id.clone().unwrap(),
            root_span_id: exported.root_span_id.clone().unwrap(),
            span_parents: None,
            propagated_event: None,
        })
        .build();
    child.end().await.unwrap();
    // Feedback is accepted after the span has ended.
    child
        .log_feedback(
            Feedback::builder()
                .comment("Looks wrong")
                .source(FeedbackSource::Api)
                .build(),
        )
        .await
        .unwrap();
    client.flush().await.unwrap();

    let rows = uploaded_rows(&server).await;
    let original = span_rows(&rows);
    assert_eq!(original.len(), 1, "{rows:?}");
    assert_eq!(original[0]["span_parents"], json!([exported.span_id]));
    let feedback = feedback_rows(&rows);
    assert_eq!(
        feedback.len(),
        1,
        "a comment alone sends no update: {feedback:?}"
    );
    assert_eq!(
        without_comment_identity(feedback[0].clone(), child.row_id().as_str()),
        json!({
            "project_id": "proj-id",
            "log_id": "g",
            "org_id": "org-id",
            "origin": {"id": child.row_id().as_str()},
            "comment": {"text": "Looks wrong"},
            "_audit_source": "api",
        })
    );
}

#[tokio::test]
async fn exported_span_feedback_ignores_the_exported_trace_ids() {
    let server = server().await;
    let client = logged_in_client(&server).await;
    let mut components = SpanComponents::new(SpanObjectType::Experiment);
    components.object_id = Some("exp-id".into());
    components.row_id = Some("row-id".parse().unwrap());
    components.span_id = Some("span-id".parse().unwrap());
    components.root_span_id = Some("root-id".parse().unwrap());
    client
        .log_span_feedback(
            &components.to_str(),
            Feedback::builder()
                .expected(json!(4))
                .tags(vec!["a".into(), "b".into()])
                .build(),
        )
        .await
        .unwrap();
    client.flush().await.unwrap();

    assert_eq!(
        uploaded_rows(&server).await,
        [json!({
            "id": "row-id",
            "_is_merge": true,
            "experiment_id": "exp-id",
            "org_id": "org-id",
            "org_name": "org-name",
            "expected": 4,
            "tags": ["a", "b"],
            "_audit_source": "external",
        })]
    );
}

#[tokio::test]
async fn every_target_rejects_feedback_with_nothing_to_record_or_an_invalid_score() {
    let server = server().await;
    let client = logged_in_client(&server).await;
    let experiment = experiment(&client);
    let span = client
        .span_builder_with_credentials("token", "org-id")
        .project_name("demo-project")
        .build();
    let project = client.project("demo-project");
    let mut components = SpanComponents::new(SpanObjectType::ProjectLogs);
    components.object_id = Some("proj-id".into());
    components.row_id = Some("row-id".parse().unwrap());
    let exported = components.to_str();

    let empty = || {
        Feedback::builder()
            .metadata(Map::from_iter([("user_id".into(), json!("alice"))]))
            .comment("")
            .build()
    };
    let invalid = || {
        Feedback::builder()
            .score("accuracy", f64::NAN)
            .comment("note")
            .build()
    };
    for (feedback, nothing) in [(empty(), true), (invalid(), false)] {
        let attempts = [
            experiment.log_feedback(&row("row-id"), feedback.clone()),
            span.log_feedback(feedback.clone()),
            project.log_feedback(&row("row-id"), feedback.clone()),
            client.log_span_feedback(&exported, feedback.clone()),
        ];
        for attempt in attempts {
            assert!(attempt.is_err(), "rejected at issuance");
            match attempt.await.unwrap_err() {
                BraintrustError::InvalidConfig(_) if nothing => {}
                BraintrustError::InvalidScore(_) if !nothing => {}
                other => panic!("unexpected rejection: {other:?}"),
            }
        }
    }
    client.flush().await.unwrap();
    assert!(uploaded_rows(&server).await.is_empty());
}

#[tokio::test]
async fn ending_a_span_after_feedback_keeps_the_feedback_values() {
    let server = server().await;
    let client = offline_client(&server);
    let span = client
        .span_builder_with_credentials("token", "org-id")
        .project_name("demo-project")
        .build();
    span.log(SpanLog::builder().score("accuracy", 0.0).build())
        .await
        .unwrap();
    span.log_feedback(
        Feedback::builder()
            .score("accuracy", 1.0)
            .expected(json!("corrected"))
            .tag("reviewed")
            .build(),
    )
    .await
    .unwrap();
    client.flush().await.unwrap();
    span.end().await.unwrap();
    client.flush().await.unwrap();

    let rows = uploaded_rows(&server).await;
    let last = span_rows(&rows).pop().expect("final snapshot").clone();
    assert_eq!(last["scores"], json!({"accuracy": 1.0}), "{rows:?}");
    assert_eq!(last["expected"], json!("corrected"));
    assert_eq!(last["tags"], json!(["reviewed"]));
}

#[tokio::test]
async fn feedback_on_a_child_span_outlasts_values_inherited_from_its_parent() {
    let server = server().await;
    let client = offline_client(&server);
    let child = client
        .span_builder_with_credentials("token", "org-id")
        .parent_info(ParentSpanInfo::FullSpan {
            object_type: SpanObjectType::ProjectLogs,
            object_id: Some("proj-id".into()),
            compute_object_metadata_args: None,
            span_id: "parent-span-id".parse().unwrap(),
            root_span_id: "root-span-id".parse().unwrap(),
            span_parents: None,
            propagated_event: Some(Map::from_iter([
                ("scores".to_owned(), json!({"accuracy": 0.0, "style": 0.5})),
                ("expected".to_owned(), json!("inherited")),
            ])),
        })
        .build();
    child
        .log_feedback(
            Feedback::builder()
                .score("accuracy", 1.0)
                .expected(json!("corrected"))
                .build(),
        )
        .await
        .unwrap();
    child
        .log(SpanLog::builder().output(json!("answer")).build())
        .await
        .unwrap();
    child.end().await.unwrap();
    client.flush().await.unwrap();

    let rows = uploaded_rows(&server).await;
    let last = span_rows(&rows).pop().expect("final snapshot").clone();
    assert_eq!(
        last["scores"],
        json!({"accuracy": 1.0, "style": 0.5}),
        "{rows:?}"
    );
    assert_eq!(last["expected"], json!("corrected"));
    assert_eq!(last["output"], json!("answer"));
}

#[tokio::test]
async fn values_logged_on_a_child_span_after_feedback_outlast_values_inherited_from_its_parent() {
    let server = server().await;
    let client = offline_client(&server);
    let child = client
        .span_builder_with_credentials("token", "org-id")
        .parent_info(ParentSpanInfo::FullSpan {
            object_type: SpanObjectType::ProjectLogs,
            object_id: Some("proj-id".into()),
            compute_object_metadata_args: None,
            span_id: "parent-span-id".parse().unwrap(),
            root_span_id: "root-span-id".parse().unwrap(),
            span_parents: None,
            propagated_event: Some(Map::from_iter([
                ("scores".to_owned(), json!({"accuracy": 0.0, "style": 0.5})),
                ("expected".to_owned(), json!("inherited")),
            ])),
        })
        .build();
    child
        .log_feedback(
            Feedback::builder()
                .score("accuracy", 0.5)
                .expected(json!("corrected"))
                .build(),
        )
        .await
        .unwrap();
    child
        .log(
            SpanLog::builder()
                .score("accuracy", 0.9)
                .expected(json!("logged"))
                .build(),
        )
        .await
        .unwrap();
    child.end().await.unwrap();
    client.flush().await.unwrap();

    let rows = uploaded_rows(&server).await;
    let last = span_rows(&rows).pop().expect("final snapshot").clone();
    assert_eq!(
        last["scores"],
        json!({"accuracy": 0.9, "style": 0.5}),
        "{rows:?}"
    );
    assert_eq!(last["expected"], json!("logged"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn span_feedback_and_span_logs_from_other_threads_do_not_deadlock() {
    let server = server().await;
    let client = logged_in_client(&server).await;
    let span = client
        .span_builder_with_credentials("token", "org-id")
        .project_name("demo-project")
        .build();
    let handle = tokio::runtime::Handle::current();
    let (done, finished) = std::sync::mpsc::channel();
    let logger = {
        let span = span.clone();
        let handle = handle.clone();
        let done = done.clone();
        std::thread::spawn(move || {
            let _runtime = handle.enter();
            for i in 0..500 {
                drop(span.log(SpanLog::builder().metadata_entry("i", i).build()));
            }
            done.send(()).unwrap();
        })
    };
    let feedback = std::thread::spawn(move || {
        let _runtime = handle.enter();
        for _ in 0..500 {
            let _ = span
                .log_feedback(Feedback::builder().score("accuracy", 1.0).build())
                .blocking_wait();
        }
        done.send(()).unwrap();
    });
    for _ in 0..2 {
        finished
            .recv_timeout(std::time::Duration::from_secs(30))
            .expect("span logs and feedback should not deadlock");
    }
    logger.join().unwrap();
    feedback.join().unwrap();
}

#[tokio::test]
async fn span_feedback_is_queued_after_an_earlier_update_waiting_for_login() {
    let server = MockServer::start().await;
    // Login takes a while, so the earlier update is still waiting for it.
    Mock::given(method("POST"))
        .and(path("/api/apikey/login"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"org_info": [
                    {"id": "org-id", "name": "org-name", "api_url": server.uri()}
                ]}))
                .set_delay(std::time::Duration::from_millis(300)),
        )
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/project/register"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "project": { "id": "proj-id" }
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/logs3"))
        .respond_with(ResponseTemplate::new(200).set_body_string("{}"))
        .mount(&server)
        .await;
    let client = BraintrustClient::builder()
        .api_key("key")
        .app_url(server.uri())
        .api_url(server.uri())
        .build()
        .await
        .expect("client");
    let span = client
        .span_builder_with_credentials("token", "org-id")
        .project_name("demo-project")
        .build();
    let exported = span.export().unwrap().to_str();
    let update = client.update_span(&exported, SpanLog::builder().score("accuracy", 0.0).build());
    let feedback = span.log_feedback(Feedback::builder().score("accuracy", 1.0).build());
    update.await.unwrap();
    feedback.await.unwrap();
    client.flush().await.unwrap();

    let accuracy: Vec<_> = uploaded_rows(&server)
        .await
        .iter()
        .filter(|row| row["id"] == span.row_id().as_str())
        .map(|row| row["scores"]["accuracy"].clone())
        .collect();
    assert_eq!(
        accuracy,
        [json!(0.0), json!(1.0)],
        "the newer feedback lands last"
    );
}

fn accuracy_on(rows: &[Value], row_id: &str) -> Vec<Value> {
    rows.iter()
        .filter(|row| row["id"] == row_id)
        .filter_map(|row| row["scores"].get("accuracy").cloned())
        .collect()
}

#[tokio::test]
async fn one_row_span_feedback_fits_a_one_row_queue() {
    let server = server().await;
    let client = BraintrustClient::builder()
        .app_url(server.uri())
        .api_url(server.uri())
        .with_queue_max_size(1)
        .build_without_login()
        .unwrap();
    let span = client
        .span_builder_with_credentials("token", "org-id")
        .project_name("demo-project")
        .build();

    span.log_feedback(Feedback::builder().score("accuracy", 0.5).build())
        .await
        .unwrap();
    client.flush().await.unwrap();
    span.log_feedback(Feedback::builder().comment("Looks right").build())
        .await
        .unwrap();
    client.flush().await.unwrap();

    let rows = feedback_rows(&uploaded_rows(&server).await);
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["scores"]["accuracy"], json!(0.5));
    assert_eq!(rows[1]["comment"]["text"], json!("Looks right"));
}

#[tokio::test]
async fn a_span_log_called_after_feedback_lands_after_it() {
    let server = server().await;
    let client = logged_in_client(&server).await;
    let span = client
        .span_builder_with_credentials("token", "org-id")
        .project_name("demo-project")
        .build();
    let feedback = span.log_feedback(Feedback::builder().score("accuracy", 0.5).build());
    let log = span.log(SpanLog::builder().score("accuracy", 0.9).build());
    feedback.await.unwrap();
    log.await.unwrap();
    span.end().await.unwrap();
    client.flush().await.unwrap();

    let accuracy = accuracy_on(&uploaded_rows(&server).await, span.row_id().as_str());
    assert_eq!(accuracy.last(), Some(&json!(0.9)), "{accuracy:?}");
}

#[tokio::test]
async fn a_span_log_called_while_feedback_waits_for_login_stays_newest() {
    let server = MockServer::start().await;
    // Login takes a while, so the earlier update and the feedback behind it
    // are still waiting when the span logs.
    Mock::given(method("POST"))
        .and(path("/api/apikey/login"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"org_info": [
                    {"id": "org-id", "name": "org-name", "api_url": server.uri()}
                ]}))
                .set_delay(std::time::Duration::from_millis(300)),
        )
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/project/register"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "project": { "id": "proj-id" }
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/logs3"))
        .respond_with(ResponseTemplate::new(200).set_body_string("{}"))
        .mount(&server)
        .await;
    let client = BraintrustClient::builder()
        .api_key("key")
        .app_url(server.uri())
        .api_url(server.uri())
        .build()
        .await
        .expect("client");
    let span = client
        .span_builder_with_credentials("token", "org-id")
        .project_name("demo-project")
        .build();
    let exported = span.export().unwrap().to_str();
    let update = client.update_span(&exported, SpanLog::builder().score("accuracy", 0.0).build());
    let feedback = span.log_feedback(
        Feedback::builder()
            .score("accuracy", 0.5)
            .score("style", 0.7)
            .build(),
    );
    span.log(SpanLog::builder().score("accuracy", 0.9).build())
        .await
        .unwrap();
    // The log above was already delivered. A flush taken while the feedback
    // waits covers the update, the feedback row and the snapshot sent again
    // after it.
    let report = client.flush().await.unwrap();
    assert_eq!(report.delivered(), 3);

    let rows = uploaded_rows(&server).await;
    let accuracy = accuracy_on(&rows, span.row_id().as_str());
    assert_eq!(accuracy.last(), Some(&json!(0.9)), "{rows:?}");
    // The span took the feedback's values only once its rows were admitted,
    // so the snapshot sent while it waited has just the logged score.
    let first = span_rows(&rows)[0];
    assert_eq!(first["scores"], json!({"accuracy": 0.9}), "{rows:?}");
    update.await.unwrap();
    feedback.await.unwrap();

    // The span keeps the newer log and the feedback's other score.
    span.end().await.unwrap();
    client.flush().await.unwrap();
    let rows = uploaded_rows(&server).await;
    let last = span_rows(&rows).pop().expect("final snapshot").clone();
    assert_eq!(
        last["scores"],
        json!({"accuracy": 0.9, "style": 0.7}),
        "{rows:?}"
    );
}

fn row(id: &str) -> braintrust_sdk_rust::RowId {
    id.parse().expect("row id")
}
