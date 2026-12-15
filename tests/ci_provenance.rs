use std::process::Command;

use braintrust_sdk_rust::{BraintrustClient, SpanComponents, SpanLog, SpanObjectType};
use serde_json::{json, Value};
use wiremock::{
    matchers::{method, path},
    Mock, MockServer, ResponseTemplate,
};

#[test]
fn github_actions_provenance_is_recorded() {
    for overridden in [false, true] {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args(["--exact", "github_actions_child", "--ignored"])
            .env("GITHUB_ACTIONS", "true")
            .env("GITHUB_RUN_ID", "12345")
            .env("GITHUB_RUN_ATTEMPT", "2")
            .env("GITHUB_REPOSITORY", "example/repo")
            .env("GITHUB_SERVER_URL", "https://github.example")
            .env("GITHUB_JOB", "test")
            .env_remove("BRAINTRUST_ENVIRONMENT_TYPE")
            .env_remove("BRAINTRUST_ENVIRONMENT_NAME");
        if overridden {
            command.env("BRAINTRUST_ENVIRONMENT_NAME", "custom");
        }
        let output = command.output().unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

#[tokio::test]
#[ignore = "run in an isolated process environment"]
async fn github_actions_child() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/logs3"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/project/register"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"project": {"id": "project"}})),
        )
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
        .project_name("project")
        .build();
    span.log(SpanLog::builder().name("normal").build());
    span.flush().await.unwrap();
    let exported = SpanComponents {
        object_type: SpanObjectType::ProjectLogs,
        object_id: Some("project".into()),
        compute_object_metadata_args: None,
        row_id: Some("row".into()),
        span_id: Some("span".into()),
        root_span_id: Some("root".into()),
        span_parents: None,
        propagated_event: None,
    }
    .to_str();
    client
        .update_span_with_credentials(
            "token",
            "org",
            &exported,
            SpanLog::builder().name("update").build(),
        )
        .unwrap();
    client.flush().await.unwrap();
    let requests = server.received_requests().await.unwrap();
    let rows: Vec<Value> = requests
        .iter()
        .filter(|r| r.url.path() == "/logs3")
        .flat_map(|r| {
            serde_json::from_slice::<Value>(&r.body).unwrap()["rows"]
                .as_array()
                .unwrap()
                .clone()
        })
        .collect();
    assert_eq!(rows.len(), 2);
    let expected = if std::env::var("BRAINTRUST_ENVIRONMENT_NAME").is_ok() {
        json!({"name":"custom"})
    } else {
        json!({"type":"ci", "name":"github_actions", "ci": {"run_id":"12345", "run_url":"https://github.example/example/repo/actions/runs/12345", "run_attempt":"2", "job_key":"test"}})
    };
    for row in rows {
        assert_eq!(row["context"]["span_origin"]["environment"], expected);
    }

    let explicit = client
        .span_builder_with_credentials("token", "org")
        .project_name("project")
        .environment("server", Some("explicit"))
        .build();
    explicit.log(SpanLog::builder().name("explicit").build());
    explicit.flush().await.unwrap();
    let context = serde_json::Map::from_iter([(
        "span_origin".into(),
        json!({"environment": {"name": "caller"}}),
    )]);
    client
        .update_span_with_credentials(
            "token",
            "org",
            &exported,
            SpanLog::builder().context(context).build(),
        )
        .unwrap();
    client.flush().await.unwrap();
    client
        .update_span_with_credentials(
            "token",
            "org",
            &exported,
            SpanLog::builder().skip_span_origin().build(),
        )
        .unwrap();
    client.flush().await.unwrap();
    let requests = server.received_requests().await.unwrap();
    let rows: Vec<Value> = requests
        .iter()
        .filter(|r| r.url.path() == "/logs3")
        .flat_map(|r| {
            serde_json::from_slice::<Value>(&r.body).unwrap()["rows"]
                .as_array()
                .unwrap()
                .clone()
        })
        .collect();
    assert_eq!(rows.len(), 5);
    assert_eq!(
        rows[2]["context"]["span_origin"]["environment"],
        json!({"type":"server", "name":"explicit"})
    );
    assert_eq!(
        rows[3]["context"]["span_origin"]["environment"],
        json!({"name":"caller"})
    );
    assert!(rows[4]["context"].is_null());
}
