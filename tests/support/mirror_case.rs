use crate::support;

use serde_json::json;
use wiremock::{
    matchers::{method, path},
    Mock, MockServer, ResponseTemplate,
};

#[tokio::test]
async fn forwards_trace_rows_without_changing_the_mock_request_or_response() {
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
    let proxy =
        support::mirror::Proxy::start(&mock.uri(), &backend.uri(), "real-key", "real-project")
            .await;
    let original = json!({"api_version": 2, "rows": [{"experiment_id": "fake-experiment", "id": "row", "span_attributes": {"name": "example"}}]});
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
    assert_eq!(
        mirrored["rows"][0],
        json!({"project_id": "real-project", "log_id": "g", "id": "row", "span_attributes": {"name": "example"}})
    );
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
    let proxy =
        support::mirror::Proxy::start(&mock.uri(), &backend.uri(), "real-key", "real-project")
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
        mirrored["rows"][0]["span_attributes"]["name"],
        "mirrored-span"
    );
    assert_eq!(
        mirrored["rows"][0]["span_id"],
        original["rows"][0]["span_id"]
    );
}
