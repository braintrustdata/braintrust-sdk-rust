use crate::support;

use serde_json::json;
use wiremock::{
    matchers::{method, path},
    Mock, MockServer, ResponseTemplate,
};

#[test]
fn github_run_attribution_uses_the_available_environment_fields() {
    let get = |name: &str| {
        match name {
            "GITHUB_RUN_ID" => Some(" 42 "),
            "GITHUB_SERVER_URL" => Some("https://github.example/"),
            "GITHUB_REPOSITORY" => Some("owner/repo"),
            _ => None,
        }
        .map(str::to_owned)
    };
    let run = support::mirror::GitHubRun::from_env(get).unwrap();
    assert_eq!(run.id, "42");
    assert_eq!(
        run.url.as_deref(),
        Some("https://github.example/owner/repo/actions/runs/42")
    );

    for id in [None, Some(" ")] {
        assert!(support::mirror::GitHubRun::from_env(|name| {
            if name == "GITHUB_RUN_ID" {
                id.map(str::to_owned)
            } else {
                get(name)
            }
        })
        .is_none());
    }

    let id_only = support::mirror::GitHubRun::from_env(|name| {
        (name == "GITHUB_RUN_ID").then(|| "42".to_owned())
    })
    .unwrap();
    assert_eq!(id_only.id, "42");
    assert!(id_only.url.is_none());
}

#[tokio::test]
async fn preserves_comment_links_and_attributes_mirrored_rows_to_the_ci_run() {
    let mock = MockServer::start().await;
    let backend = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/logs3"))
        .respond_with(ResponseTemplate::new(202).set_body_string("mock response"))
        .mount(&mock)
        .await;
    Mock::given(method("POST"))
        .and(path("/logs3"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&backend)
        .await;
    let run_url = "https://github.example/owner/repo/actions/runs/42";
    let proxy = support::mirror::Proxy::start(
        &mock.uri(),
        &backend.uri(),
        "real-key",
        "real-project",
        Some(support::mirror::GitHubRun {
            id: "42".into(),
            url: Some(run_url.into()),
        }),
    )
    .await;
    let original = json!({"api_version": 2, "rows": [
        {"experiment_id": "fake-experiment", "id": "row",
         "span_attributes": {"name": "example"}, "metadata": {"fixture": true},
         "context": {"span_origin": {"name": "fixture"}}},
        {"experiment_id": "fake-experiment", "id": "comment-row",
         "comment": {"text": "looks good"}, "origin": {"id": "row"}},
        {"dataset_id": "fake-dataset", "id": "dataset-row", "metadata": null}
    ]});
    let response = reqwest::Client::new()
        .post(format!("{}/logs3", proxy.uri()))
        .bearer_auth("fake-key")
        .json(&original)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 202);
    assert_eq!(response.text().await.unwrap(), "mock response");
    let mock_requests = mock.received_requests().await.unwrap();
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&mock_requests[0].body).unwrap(),
        original
    );
    proxy.drain().await;
    let backend_requests = backend.received_requests().await.unwrap();
    assert_eq!(backend_requests.len(), 1);
    assert_eq!(
        backend_requests[0]
            .headers
            .get("authorization")
            .unwrap()
            .to_str()
            .unwrap(),
        "Bearer real-key"
    );
    let mirrored: serde_json::Value = serde_json::from_slice(&backend_requests[0].body).unwrap();
    assert_eq!(mirrored["rows"][0]["project_id"], "real-project");
    assert_eq!(mirrored["rows"][0]["log_id"], "g");
    assert_eq!(mirrored["rows"][0]["span_attributes"]["name"], "example");
    assert_ne!(mirrored["rows"][0]["id"], "row");
    assert_eq!(mirrored["rows"][0]["metadata"]["fixture"], true);
    assert_eq!(
        mirrored["rows"][0]["context"],
        original["rows"][0]["context"]
    );
    assert_eq!(
        mirrored["rows"][1]["origin"]["id"],
        mirrored["rows"][0]["id"]
    );
    assert_eq!(mirrored["rows"][1]["comment"]["text"], "looks good");
    for row in mirrored["rows"].as_array().unwrap() {
        assert_eq!(row["metadata"]["github_run_id"], "42");
        assert_eq!(row["metadata"]["github_run_url"], run_url);
    }
}

#[tokio::test]
async fn sdk_trace_reaches_mock_and_backend() {
    support::use_dedicated_runtime();
    let mock = MockServer::builder().start().await;
    let backend = MockServer::builder().start().await;
    Mock::given(method("POST"))
        .and(path("/api/project/register"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"project": {"id": "mock-project"}})),
        )
        .mount(&mock)
        .await;
    for server in [&mock, &backend] {
        Mock::given(method("POST"))
            .and(path("/logs3"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .mount(server)
            .await;
    }
    let proxy = support::mirror::Proxy::start(
        &mock.uri(),
        &backend.uri(),
        "real-key",
        "real-project",
        None,
    )
    .await;
    let client = braintrust_sdk_rust::BraintrustClient::builder()
        .api_key("fake-key")
        .api_url(proxy.uri())
        .app_url(proxy.uri())
        .build()
        .await
        .unwrap();
    let span = client
        .span_builder_with_credentials("token", "org")
        .project_name("mock-project")
        .build();
    span.log(
        braintrust_sdk_rust::SpanLog::builder()
            .name("mirrored-span")
            .build(),
    );
    span.flush().await.unwrap();
    let original = mock.received_requests().await.unwrap();
    proxy.drain().await;
    let mirrored = backend.received_requests().await.unwrap();
    let original = original
        .iter()
        .find(|request| request.url.path() == "/logs3")
        .unwrap();
    let original: serde_json::Value = serde_json::from_slice(&original.body).unwrap();
    let mirrored: serde_json::Value = serde_json::from_slice(&mirrored[0].body).unwrap();
    assert_eq!(original["rows"][0]["project_id"], "mock-project");
    assert_eq!(mirrored["rows"][0]["project_id"], "real-project");
    assert_eq!(
        mirrored["rows"][0]["context"],
        original["rows"][0]["context"]
    );
    assert_eq!(
        mirrored["rows"][0]["span_attributes"]["name"],
        "mirrored-span"
    );
    assert_ne!(
        mirrored["rows"][0]["span_id"],
        original["rows"][0]["span_id"]
    );
}

#[tokio::test]
async fn slow_backend_does_not_delay_mock_response_and_drain_waits_for_upload() {
    use std::time::Duration;
    let mock = MockServer::start().await;
    let backend = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/logs3"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&mock)
        .await;
    Mock::given(method("POST"))
        .and(path("/logs3"))
        .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_millis(500)))
        .mount(&backend)
        .await;
    let proxy =
        support::mirror::Proxy::start(&mock.uri(), &backend.uri(), "key", "project", None).await;
    let response = tokio::time::timeout(
        Duration::from_millis(300),
        reqwest::Client::new()
            .post(format!("{}/logs3", proxy.uri()))
            .json(&json!({"rows": [{"id": "row"}]}))
            .send(),
    )
    .await
    .expect("mock response should not wait for backend")
    .unwrap();
    assert_eq!(response.status(), 200);
    assert!(
        tokio::time::timeout(Duration::from_millis(50), proxy.drain())
            .await
            .is_err()
    );
    proxy.drain().await;
    assert_eq!(backend.received_requests().await.unwrap().len(), 1);
    reqwest::Client::new()
        .post(format!("{}/logs3", proxy.uri()))
        .json(&json!({"rows": [{"id": "another-row"}]}))
        .send()
        .await
        .unwrap();
    drop(proxy);
    assert_eq!(backend.received_requests().await.unwrap().len(), 2);
}

#[tokio::test]
async fn fixture_ids_are_isolated_and_consistent_across_updates() {
    let mock = MockServer::start().await;
    let backend = MockServer::start().await;
    for server in [&mock, &backend] {
        Mock::given(method("POST"))
            .and(path("/logs3"))
            .respond_with(ResponseTemplate::new(200))
            .mount(server)
            .await;
    }
    let first =
        support::mirror::Proxy::start(&mock.uri(), &backend.uri(), "key", "project", None).await;
    let second =
        support::mirror::Proxy::start(&mock.uri(), &backend.uri(), "key", "project", None).await;
    let client = reqwest::Client::new();
    let payload = json!({"rows": [{"id": "row", "span_id": "child", "root_span_id": "root", "span_parents": ["root", "parent"]}]});
    for proxy in [&first, &first, &second] {
        client
            .post(format!("{}/logs3", proxy.uri()))
            .json(&payload)
            .send()
            .await
            .unwrap();
        proxy.drain().await;
    }
    let requests = backend.received_requests().await.unwrap();
    let rows: Vec<serde_json::Value> = requests
        .iter()
        .map(|request| {
            serde_json::from_slice::<serde_json::Value>(&request.body).unwrap()["rows"][0].clone()
        })
        .collect();
    assert_eq!(rows[0], rows[1]);
    assert_ne!(rows[0]["id"], rows[2]["id"]);
    assert_ne!(rows[0]["span_id"], rows[2]["span_id"]);
    assert_ne!(rows[0]["root_span_id"], rows[2]["root_span_id"]);
    assert_eq!(rows[0]["root_span_id"], rows[0]["span_parents"][0]);
    assert_eq!(rows[2]["root_span_id"], rows[2]["span_parents"][0]);
    assert_ne!(rows[0]["span_parents"][1], rows[2]["span_parents"][1]);
}
