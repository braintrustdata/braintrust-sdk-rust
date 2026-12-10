//! Manual logging, span updates and feedback share the evaluation score rule:
//! a call with an invalid score is rejected whole and nothing from it is sent.
mod support;

use support::MockServer;

use braintrust_sdk_rust::{
    BraintrustClient, BraintrustError, Feedback, InvalidScore, SpanComponents, SpanLog,
    SpanObjectType, WriteError,
};
use serde_json::{json, Value};
use wiremock::matchers::{method, path};
use wiremock::{Mock, ResponseTemplate};

/// Each case pairs a valid score with one invalid one, so a rejection must
/// cover the whole call rather than just the bad score.
fn invalid_cases() -> Vec<(&'static str, f64)> {
    vec![
        ("accuracy", f64::NAN),
        ("accuracy", f64::INFINITY),
        ("accuracy", f64::NEG_INFINITY),
        ("accuracy", -0.1),
        ("accuracy", 1.1),
        (" ", 0.5),
    ]
}

fn invalid_log(name: &str, value: f64) -> SpanLog {
    SpanLog::builder()
        .input(json!("rejected"))
        .score("valid", 0.5)
        .score(name, value)
        .build()
}

fn invalid_feedback(name: &str, value: f64) -> Feedback {
    Feedback::builder()
        .comment("rejected")
        .score("valid", 0.5)
        .score(name, value)
        .build()
}

fn boundary_log() -> SpanLog {
    SpanLog::builder()
        .score("low", 0.0)
        .score("high", 1.0)
        .build()
}

fn assert_names(invalid: &InvalidScore, name: &str, value: f64) {
    match invalid {
        InvalidScore::BlankName => assert!(name.trim().is_empty(), "{invalid:?}"),
        InvalidScore::OutOfRange {
            name: rejected,
            value: rejected_value,
            ..
        } => {
            assert_eq!(rejected, name);
            assert!(
                rejected_value == &value || (value.is_nan() && rejected_value.is_nan()),
                "{invalid:?}"
            );
        }
        other => panic!("unexpected rejection: {other:?}"),
    }
}

fn assert_rejected(error: BraintrustError, name: &str, value: f64) {
    match error {
        BraintrustError::InvalidScore(invalid) => assert_names(&invalid, name, value),
        other => panic!("expected an invalid score, got {other:?}"),
    }
}

async fn server() -> MockServer {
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
    server
}

fn client(server: &MockServer) -> BraintrustClient {
    BraintrustClient::builder()
        .app_url(server.uri())
        .api_url(server.uri())
        .build_without_login()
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

fn exported_project_span() -> String {
    let mut components = SpanComponents::new(SpanObjectType::ProjectLogs);
    components.object_id = Some("proj-id".into());
    components.row_id = Some("row-id".parse().unwrap());
    components.span_id = Some("span-id".parse().unwrap());
    components.root_span_id = Some("root-id".parse().unwrap());
    components.to_str()
}

#[tokio::test]
async fn span_log_rejects_invalid_scores_without_merging_them_into_the_span() {
    let server = server().await;
    let client = client(&server);
    let span = client
        .span_builder_with_credentials("token", "org-id")
        .project_name("demo-project")
        .build();
    for (name, value) in invalid_cases() {
        let log = span.log(invalid_log(name, value));
        match log.await {
            Err(WriteError::InvalidScore(invalid)) => assert_names(&invalid, name, value),
            other => panic!("expected an invalid score, got {other:?}"),
        }
    }
    span.log(boundary_log()).await.expect("boundary scores");
    span.end().await.expect("end");
    client.flush().await.expect("flush");

    let rows = uploaded_rows(&server).await;
    assert!(!rows.is_empty());
    for row in &rows {
        assert_eq!(row["scores"], json!({"low": 0.0, "high": 1.0}), "{row}");
        assert!(row.get("input").is_none(), "rejected input leaked: {row}");
    }
}

#[tokio::test]
async fn experiment_log_rejects_invalid_scores_before_creating_a_span() {
    let server = server().await;
    let client = client(&server);
    let experiment = client
        .experiment_builder_with_credentials("token", "org-id")
        .project_name("test-project")
        .build()
        .unwrap();
    for (name, value) in invalid_cases() {
        let log = experiment.log(invalid_log(name, value));
        assert!(log.is_err(), "rejected at issuance");
        assert_rejected(log.await.unwrap_err(), name, value);
    }
    experiment.flush().await.expect("flush");
    assert!(uploaded_rows(&server).await.is_empty());

    let id = experiment.log(boundary_log()).await.expect("boundary");
    experiment.flush().await.expect("flush");
    let rows = uploaded_rows(&server).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0]["id"], id.as_str());
    assert_eq!(rows[0]["scores"], json!({"low": 0.0, "high": 1.0}));
}

#[tokio::test]
async fn experiment_update_span_and_feedback_reject_invalid_scores() {
    let server = server().await;
    let client = client(&server);
    let experiment = client
        .experiment_builder_with_credentials("token", "org-id")
        .project_name("test-project")
        .build()
        .unwrap();
    for (name, value) in invalid_cases() {
        let update = experiment.update_span(&row("row-id"), invalid_log(name, value));
        assert!(update.is_err(), "update rejected at issuance");
        assert_rejected(update.await.unwrap_err(), name, value);
        let feedback = experiment.log_feedback(&row("row-id"), invalid_feedback(name, value));
        assert!(feedback.is_err(), "feedback rejected at issuance");
        assert_rejected(feedback.await.unwrap_err(), name, value);
    }
    experiment.flush().await.expect("flush");
    assert!(uploaded_rows(&server).await.is_empty());

    experiment
        .update_span(&row("updated"), boundary_log())
        .await
        .expect("boundary update");
    experiment
        .log_feedback(
            &row("reviewed"),
            Feedback::builder()
                .score("low", 0.0)
                .score("high", 1.0)
                .build(),
        )
        .await
        .expect("boundary feedback");
    experiment.flush().await.expect("flush");
    let rows = uploaded_rows(&server).await;
    assert_eq!(rows.len(), 2, "{rows:?}");
    for row in rows {
        assert_eq!(row["scores"], json!({"low": 0.0, "high": 1.0}), "{row}");
    }
}

#[tokio::test]
async fn client_span_updates_reject_invalid_scores() {
    let server = server().await;
    let client = client(&server);
    let exported = exported_project_span();
    for (name, value) in invalid_cases() {
        // Validation runs before login is consulted, so a client without
        // login still reports the score rather than missing credentials.
        let update = client.update_span(&exported, invalid_log(name, value));
        assert!(update.is_err(), "rejected at issuance");
        assert_rejected(update.await.unwrap_err(), name, value);
        let tracked = client.update_span_with_credentials_tracked(
            "token",
            "org-id",
            &exported,
            invalid_log(name, value),
        );
        assert_rejected(tracked.unwrap_err(), name, value);
        let untracked = client.update_span_with_credentials(
            "token",
            "org-id",
            &exported,
            invalid_log(name, value),
        );
        assert_rejected(untracked.unwrap_err(), name, value);
    }
    client.flush().await.expect("flush");
    assert!(uploaded_rows(&server).await.is_empty());

    client
        .update_span_with_credentials_tracked("token", "org-id", &exported, boundary_log())
        .expect("admitted")
        .await
        .expect("delivered");
    let rows = uploaded_rows(&server).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0]["scores"], json!({"low": 0.0, "high": 1.0}));
}

#[tokio::test]
async fn client_span_updates_check_scores_the_exported_span_propagates() {
    let server = server().await;
    let client = client(&server);
    let exported = {
        let mut components = SpanComponents::new(SpanObjectType::ProjectLogs);
        components.object_id = Some("proj-id".into());
        components.row_id = Some("row-id".parse().unwrap());
        components.span_id = Some("span-id".parse().unwrap());
        components.root_span_id = Some("root-id".parse().unwrap());
        components.propagated_event = Some(serde_json::Map::from_iter([(
            "scores".to_string(),
            json!({"accuracy": 2.0}),
        )]));
        components.to_str()
    };
    // The propagated score would overwrite the caller's valid one.
    let update = || SpanLog::builder().score("accuracy", 0.5).build();
    let rejected = client.update_span(&exported, update());
    assert!(rejected.is_err(), "rejected at issuance");
    assert_rejected(rejected.await.unwrap_err(), "accuracy", 2.0);
    assert_rejected(
        client
            .update_span_with_credentials_tracked("token", "org-id", &exported, update())
            .unwrap_err(),
        "accuracy",
        2.0,
    );
    assert_rejected(
        client
            .update_span_with_credentials("token", "org-id", &exported, update())
            .unwrap_err(),
        "accuracy",
        2.0,
    );
    client.flush().await.expect("flush");
    assert!(uploaded_rows(&server).await.is_empty());
}

#[tokio::test]
async fn traced_reports_a_dropped_span_log_with_an_invalid_score() {
    let server = server().await;
    let client = client(&server);
    let experiment = client
        .experiment_builder_with_credentials("token", "org-id")
        .project_name("test-project")
        .build()
        .unwrap();
    let result = experiment
        .traced(|span| async move {
            // The callback discards the rejected write's completion.
            drop(span.log(invalid_log("accuracy", 2.0)));
        })
        .await;
    match result {
        Err(error) => assert_rejected(error, "accuracy", 2.0),
        Ok(()) => panic!("traced must report the rejected write"),
    }
}

#[tokio::test]
async fn spans_reject_invalid_scores_inherited_from_their_parent() {
    let server = server().await;
    let client = client(&server);
    let span = client
        .span_builder_with_credentials("token", "org-id")
        .parent_info(braintrust_sdk_rust::ParentSpanInfo::FullSpan {
            object_type: SpanObjectType::ProjectLogs,
            object_id: Some("proj-id".into()),
            compute_object_metadata_args: None,
            span_id: "parent-span".parse().unwrap(),
            root_span_id: "root-span".parse().unwrap(),
            span_parents: None,
            propagated_event: Some(serde_json::Map::from_iter([(
                "scores".to_string(),
                json!({"accuracy": 2.0}),
            )])),
        })
        .build();
    // The inherited score would overwrite this valid one in every snapshot.
    match span
        .log(SpanLog::builder().score("accuracy", 0.5).build())
        .await
    {
        Err(WriteError::InvalidScore(invalid)) => assert_names(&invalid, "accuracy", 2.0),
        other => panic!("expected an invalid score, got {other:?}"),
    }
    match span.end().await {
        Err(WriteError::InvalidScore(invalid)) => assert_names(&invalid, "accuracy", 2.0),
        other => panic!("expected an invalid score, got {other:?}"),
    }
    client.flush().await.expect("flush");
    assert!(uploaded_rows(&server).await.is_empty());
}

fn row(id: &str) -> braintrust_sdk_rust::RowId {
    id.parse().expect("row id")
}
