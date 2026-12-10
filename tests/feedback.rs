//! Feedback matches the other Braintrust SDKs on the wire:
//! scores, expected and tags are an identity-preserving merge attributed to
//! the feedback source, and a comment is its own row pointing at the original.
mod support;

use support::MockServer;

use braintrust_sdk_rust::{BraintrustClient, BraintrustError, Feedback, FeedbackSource, SpanLog};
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
        without_comment_identity(feedback[1].clone(), &id),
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
        .update_span("row-id", SpanLog::builder().output(json!("later")).build())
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
        .log_feedback("row-id", Feedback::builder().score("accuracy", 1.0).build())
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
            "row-id",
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
    let attempt = experiment.log_feedback("row-id", empty);
    assert!(attempt.is_err(), "rejected at issuance");
    assert!(matches!(
        attempt.await,
        Err(BraintrustError::InvalidConfig(_))
    ));
    let invalid = Feedback::builder()
        .score("accuracy", f64::NAN)
        .comment("note")
        .build();
    let attempt = experiment.log_feedback("row-id", invalid);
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
    components.row_id = Some("row-id".into());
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
