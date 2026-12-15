//! Integration tests for Datasets API.

mod support;

use support::MockServer;

use braintrust_sdk_rust::{BraintrustClient, DatasetFields, DatasetInsert};
use serde_json::json;
use wiremock::matchers::{method, path};
use wiremock::{Mock, ResponseTemplate};

// Helper to create a mock login response
fn mock_login_response(orgs: &[(&str, &str)]) -> ResponseTemplate {
    let org_info: Vec<_> = orgs
        .iter()
        .map(|(id, name)| json!({ "id": id, "name": name }))
        .collect();
    ResponseTemplate::new(200).set_body_json(json!({ "org_info": org_info }))
}

#[tokio::test]
async fn dataset_builder_requires_project_name() {
    let server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/api/apikey/login"))
        .respond_with(mock_login_response(&[("org-id", "Test Org")]))
        .mount(&server)
        .await;

    let client = BraintrustClient::builder()
        .api_key("test-key")
        .app_url(server.uri())
        .api_url(server.uri())
        .blocking_login(true)
        .build()
        .await
        .expect("client");

    let result = client
        .dataset_builder()
        .await
        .unwrap()
        .dataset_name("test-dataset")
        .build();

    assert!(result.is_err());
    let err = result.unwrap_err();
    assert_eq!(
        err.to_string(),
        "project_name is required but was not provided"
    );
}

#[tokio::test]
async fn dataset_builder_requires_dataset_name() {
    let server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/api/apikey/login"))
        .respond_with(mock_login_response(&[("org-id", "Test Org")]))
        .mount(&server)
        .await;

    let client = BraintrustClient::builder()
        .api_key("test-key")
        .app_url(server.uri())
        .api_url(server.uri())
        .blocking_login(true)
        .build()
        .await
        .expect("client");

    let result = client
        .dataset_builder()
        .await
        .unwrap()
        .project_name("test-project")
        .build();

    assert!(result.is_err());
    let err = result.unwrap_err();
    assert_eq!(
        err.to_string(),
        "dataset_name is required but was not provided"
    );
}

#[tokio::test]
async fn dataset_insert_flushes_to_logs_endpoint() {
    let server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/api/apikey/login"))
        .respond_with(mock_login_response(&[("org-id", "Test Org")]))
        .mount(&server)
        .await;

    Mock::given(method("POST"))
        .and(path("/api/dataset/register"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "project": { "id": "proj-123", "name": "test-project" },
            "dataset": { "id": "ds-456", "name": "test-dataset" }
        })))
        .expect(1)
        .mount(&server)
        .await;

    Mock::given(method("POST"))
        .and(path("/api/project/register"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "project": { "id": "proj-123" }
        })))
        .mount(&server)
        .await;

    Mock::given(method("POST"))
        .and(path("/logs3"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
        .expect(2)
        .mount(&server)
        .await;

    let client = BraintrustClient::builder()
        .api_key("test-key")
        .app_url(server.uri())
        .api_url(server.uri())
        .blocking_login(true)
        .build()
        .await
        .expect("client");

    let dataset = client
        .dataset_builder()
        .await
        .unwrap()
        .project_name("test-project")
        .dataset_name("test-dataset")
        .build()
        .expect("dataset builder");

    // Insert a record
    let record_id = dataset
        .insert(
            DatasetInsert::builder()
                .input(json!({"question": "What is 2+2?"}))
                .expected(json!({"answer": "4"}))
                .build(),
        )
        .await
        .unwrap();

    assert!(!record_id.is_empty());

    // Flush to send to API
    dataset.flush().await.expect("flush");
    client.flush().await.expect("client flush");

    dataset
        .update(
            &record_id,
            DatasetFields::builder()
                .expected(json!(null))
                .tags(vec![])
                .build(),
        )
        .await
        .unwrap();
    dataset.flush().await.unwrap();
    let requests = server.received_requests().await.unwrap();
    let update: serde_json::Value = serde_json::from_slice(
        &requests
            .iter()
            .rev()
            .find(|request| request.url.path() == "/logs3")
            .unwrap()
            .body,
    )
    .unwrap();
    assert!(update["rows"][0].get("input").is_none());
    assert_eq!(update["rows"][0].get("expected"), Some(&json!(null)));
    assert_eq!(update["rows"][0]["tags"], json!([]));
    // Dataset records are rows, not spans, so no write carries span identity.
    for request in requests
        .iter()
        .filter(|request| request.url.path() == "/logs3")
    {
        let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
        for row in body["rows"].as_array().unwrap() {
            assert_eq!(row["id"], record_id.as_str());
            assert!(row.get("span_id").is_none(), "{row}");
            assert!(row.get("root_span_id").is_none(), "{row}");
        }
    }
}

#[tokio::test]
async fn dataset_fetch_returns_records() {
    let server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/api/apikey/login"))
        .respond_with(mock_login_response(&[("org-id", "Test Org")]))
        .mount(&server)
        .await;

    Mock::given(method("POST"))
        .and(path("/api/dataset/register"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "project": { "id": "proj-123", "name": "test-project" },
            "dataset": { "id": "ds-456", "name": "test-dataset" }
        })))
        .mount(&server)
        .await;

    Mock::given(method("POST"))
        .and(path("/btql"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [
                {
                    "id": "rec-1",
                    "input": {"question": "What is 2+2?"},
                    "expected": {"answer": "4"}
                },
                {
                    "id": "rec-2",
                    "input": {"question": "What is 3+3?"},
                    "expected": {"answer": "6"}
                }
            ],
            "cursor": null
        })))
        .expect(1)
        .mount(&server)
        .await;

    let client = BraintrustClient::builder()
        .api_key("test-key")
        .app_url(server.uri())
        .api_url(server.uri())
        .blocking_login(true)
        .build()
        .await
        .expect("client");

    let dataset = client
        .dataset_builder()
        .await
        .unwrap()
        .project_name("test-project")
        .dataset_name("test-dataset")
        .build()
        .expect("dataset builder");

    // Fetch records
    let mut iter = dataset.fetch(Some(10)).await.expect("fetch");
    let first = iter.next();
    let rest = iter.collect();
    let records = rest.await.unwrap();

    assert_eq!(first.await.unwrap().unwrap().id(), "rec-1");
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].id(), "rec-2");
}

#[tokio::test]
async fn overlapping_dataset_flushes_share_the_covered_failure() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/apikey/login"))
        .respond_with(mock_login_response(&[("org-id", "Test Org")]))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/dataset/register"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "project": { "id": "p", "name": "project" },
            "dataset": { "id": "d", "name": "dataset" }
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/project/register"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"project":{"id":"p"}})))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/logs3"))
        .respond_with(ResponseTemplate::new(400))
        .expect(1)
        .mount(&server)
        .await;

    let client = BraintrustClient::builder()
        .api_key("key")
        .app_url(server.uri())
        .api_url(server.uri())
        .blocking_login(true)
        .build()
        .await
        .unwrap();
    let dataset = client
        .dataset_builder()
        .await
        .unwrap()
        .project_name("project")
        .dataset_name("dataset")
        .build()
        .unwrap();
    dataset
        .insert(DatasetInsert::builder().input(json!(1)).build())
        .await
        .unwrap();
    let first = dataset.flush();
    let second = dataset.flush();
    assert!(second.await.is_err());
    assert!(first.await.is_err());
    dataset.flush().await.unwrap();
}

#[tokio::test]
async fn overlapping_dataset_flushes_both_report_a_write_that_already_failed() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/apikey/login"))
        .respond_with(mock_login_response(&[("org-id", "Test Org")]))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/dataset/register"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "project": { "id": "p", "name": "project" },
            "dataset": { "id": "d", "name": "dataset" }
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/logs3"))
        .respond_with(ResponseTemplate::new(400))
        .expect(1)
        .mount(&server)
        .await;

    let client = BraintrustClient::builder()
        .api_key("key")
        .app_url(server.uri())
        .api_url(server.uri())
        .blocking_login(true)
        .build()
        .await
        .unwrap();
    let dataset = client
        .dataset_builder()
        .await
        .unwrap()
        .project_name("project")
        .dataset_name("dataset")
        .build()
        .unwrap();
    dataset
        .insert(DatasetInsert::builder().input(json!(1)).build())
        .await
        .unwrap();
    // Rows are sent without a flush; let the rejection land first.
    while !server
        .received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .any(|request| request.url.path() == "/logs3")
    {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;

    let first = dataset.flush();
    let second = dataset.flush();
    assert!(first.await.is_err());
    assert!(second.await.is_err());
    dataset.flush().await.unwrap();
}

#[tokio::test]
async fn dataset_summarize_returns_summary() {
    let server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/api/apikey/login"))
        .respond_with(mock_login_response(&[("org-id", "Test Org")]))
        .mount(&server)
        .await;

    Mock::given(method("POST"))
        .and(path("/api/dataset/register"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "project": { "id": "proj-123", "name": "test-project" },
            "dataset": { "id": "ds-456", "name": "test-dataset" }
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/dataset-summary"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "project_name": "test-project",
            "dataset_name": "test-dataset",
            "project_id": "proj-123",
            "dataset_id": "ds-456",
            "project_url": "https://braintrust.dev/proj-123",
            "dataset_url": "https://braintrust.dev/ds-456",
            "data_summary": {
                "total_records": 42
            }
        })))
        .expect(1)
        .mount(&server)
        .await;

    let client = BraintrustClient::builder()
        .api_key("test-key")
        .app_url(server.uri())
        .api_url(server.uri())
        .blocking_login(true)
        .build()
        .await
        .expect("client");

    let dataset = client
        .dataset_builder()
        .await
        .unwrap()
        .project_name("test-project")
        .dataset_name("test-dataset")
        .build()
        .expect("dataset builder");

    let summary = dataset.summarize().await.expect("summarize");

    assert_eq!(summary.project_name(), "test-project");
    assert_eq!(summary.dataset_name(), "test-dataset");
    assert_eq!(summary.project_id(), Some("proj-123"));
    assert_eq!(summary.dataset_id(), Some("ds-456"));
    assert_eq!(summary.total_records(), Some(42));
}

#[tokio::test]
async fn dataset_flush_covers_its_unawaited_writes_and_only_its_own() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/apikey/login"))
        .respond_with(mock_login_response(&[("org-id", "Test Org")]))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/dataset/register"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "project": { "id": "proj-123", "name": "test-project" },
            "dataset": { "id": "ds-456", "name": "test-dataset" }
        })))
        .mount(&server)
        .await;
    // The client's unrelated rows fail permanently.
    Mock::given(method("POST"))
        .and(path("/logs3"))
        .and(wiremock::matchers::body_string_contains("unrelated"))
        .respond_with(ResponseTemplate::new(400))
        .with_priority(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/logs3"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
        .with_priority(2)
        .mount(&server)
        .await;
    let client = BraintrustClient::builder()
        .api_key("test-key")
        .app_url(server.uri())
        .api_url(server.uri())
        .blocking_login(true)
        .build()
        .await
        .unwrap();
    let dataset = client
        .dataset_builder()
        .await
        .unwrap()
        .project_name("test-project")
        .dataset_name("test-dataset")
        .build()
        .unwrap();
    client.log_rows_with_credentials(
        "test-key",
        "org-id",
        None,
        [json!({"id": "unrelated", "project_id": "p"})
            .as_object()
            .unwrap()
            .clone()],
    );
    // Queued when called, though never awaited.
    drop(dataset.insert(DatasetInsert::builder().input(json!("row")).build()));
    dataset
        .flush()
        .await
        .expect("the client's failed rows are not the dataset's");
    let uploaded = server
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .filter(|request| request.url.path() == "/logs3")
        .any(|request| String::from_utf8_lossy(&request.body).contains("ds-456"));
    assert!(uploaded);
}

#[tokio::test]
async fn datasets_built_from_clones_flush_independently() {
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::sync::Notify;
    use wiremock::matchers::body_string_contains;

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/apikey/login"))
        .respond_with(mock_login_response(&[("org-id", "Org")]))
        .mount(&server)
        .await;
    for name in ["first", "second"] {
        Mock::given(method("POST"))
            .and(path("/api/dataset/register"))
            .and(body_string_contains(name))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "project": {"id":"project","name":"project"},
                "dataset": {"id":format!("{name}-id"),"name":name}
            })))
            .mount(&server)
            .await;
    }
    let blocked = Arc::new(Notify::new());
    let entered = blocked.clone();
    Mock::given(method("POST"))
        .and(path("/logs3"))
        .and(body_string_contains("first-id"))
        .respond_with(move |_: &wiremock::Request| {
            entered.notify_one();
            ResponseTemplate::new(400).set_delay(Duration::from_millis(500))
        })
        .with_priority(1)
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/logs3"))
        .and(body_string_contains("second-id"))
        .respond_with(ResponseTemplate::new(200).set_body_string("{}"))
        .expect(1)
        .mount(&server)
        .await;

    let client = BraintrustClient::builder()
        .api_key("key")
        .app_url(server.uri())
        .api_url(server.uri())
        .blocking_login(true)
        .build()
        .await
        .unwrap();
    let builder = client
        .dataset_builder()
        .await
        .unwrap()
        .project_name("project");
    let first = builder.clone().dataset_name("first").build().unwrap();
    let second = builder.dataset_name("second").build().unwrap();

    first
        .insert(DatasetInsert::builder().input(json!(1)).build())
        .await
        .unwrap();
    let failed = first.flush();
    tokio::time::timeout(Duration::from_secs(5), blocked.notified())
        .await
        .unwrap();
    second
        .insert(DatasetInsert::builder().input(json!(2)).build())
        .await
        .unwrap();
    let successful = second.flush();
    successful.await.unwrap();
    assert!(failed.await.is_err());
}

#[tokio::test]
async fn later_dataset_writes_retry_registration_and_deliver_in_call_order() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/apikey/login"))
        .respond_with(mock_login_response(&[("org-id", "Test Org")]))
        .mount(&server)
        .await;
    let failed_registration = Mock::given(method("POST"))
        .and(path("/api/dataset/register"))
        .respond_with(ResponseTemplate::new(503))
        .with_priority(1)
        .up_to_n_times(1)
        .expect(1)
        .mount_as_scoped(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/dataset/register"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "project": { "id": "p", "name": "project" },
            "dataset": { "id": "d", "name": "dataset" }
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/logs3"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
        .mount(&server)
        .await;
    let client = BraintrustClient::builder()
        .api_key("key")
        .app_url(server.uri())
        .api_url(server.uri())
        .blocking_login(true)
        .build()
        .await
        .unwrap();
    let dataset = client
        .dataset_builder()
        .await
        .unwrap()
        .project_name("project")
        .dataset_name("dataset")
        .build()
        .unwrap();
    drop(dataset.insert(DatasetInsert::builder().input(json!(0)).build()));
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        failed_registration.wait_until_satisfied(),
    )
    .await
    .expect("the first write attempted registration");

    for value in 1..5 {
        drop(dataset.insert(DatasetInsert::builder().input(json!(value)).build()));
    }
    // A later write retries registration and all rows publish in call order.
    let delivered = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let inputs: Vec<_> = server
                .received_requests()
                .await
                .unwrap()
                .into_iter()
                .filter(|request| request.url.path() == "/logs3")
                .flat_map(|request| {
                    serde_json::from_slice::<serde_json::Value>(&request.body).unwrap()["rows"]
                        .as_array()
                        .unwrap()
                        .clone()
                })
                .map(|row| row["input"].clone())
                .collect();
            if inputs.len() == 5 {
                return inputs;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("rows were delivered without a flush");
    assert_eq!(
        delivered,
        (0..5).map(|value| json!(value)).collect::<Vec<_>>()
    );
}
