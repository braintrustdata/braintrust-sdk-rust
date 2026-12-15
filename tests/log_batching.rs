//! Rows wait briefly for more to batch with before an upload starts.
mod support;

use braintrust_sdk_rust::{BraintrustClient, SpanLog};
use serde_json::json;
use std::time::Duration;
use support::MockServer;
use wiremock::matchers::{method, path};
use wiremock::{Mock, ResponseTemplate};

/// Long enough that a test finishing in time shows nothing waited for it.
const LONG: Duration = Duration::from_secs(60);

async fn server() -> MockServer {
    let server = MockServer::start().await;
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

async fn client(server: &MockServer, linger: Duration, batch: Option<usize>) -> BraintrustClient {
    let mut builder = BraintrustClient::builder()
        .skip_login(true)
        .api_url(server.uri())
        .app_url(server.uri())
        .with_batch_linger(linger);
    if let Some(batch) = batch {
        builder = builder.with_batch_max_items(batch);
    }
    builder.build().await.expect("client")
}

/// Write one row to each of two spans without waiting between them, and wait
/// for both to be delivered.
async fn log_two_spans(client: &BraintrustClient) {
    let spans: Vec<_> = (0..2)
        .map(|_| {
            client
                .span_builder_with_credentials("token", "org-id")
                .project_name("demo-project")
                .build()
        })
        .collect();
    let writes: Vec<_> = spans
        .iter()
        .map(|span| span.log(SpanLog::builder().output(json!("done")).build()))
        .collect();
    for write in writes {
        write.await.expect("delivered");
    }
}

/// The number of rows in each upload, in order.
async fn rows_per_upload(server: &MockServer) -> Vec<usize> {
    server
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .filter(|request| request.url.path() == "/logs3")
        .map(|request| {
            let body: serde_json::Value = serde_json::from_slice(&request.body).expect("json");
            body["rows"].as_array().expect("rows").len()
        })
        .collect()
}

#[tokio::test]
async fn writes_made_together_share_one_upload() {
    let server = server().await;
    let client = client(&server, Duration::from_millis(200), None).await;
    log_two_spans(&client).await;
    assert_eq!(rows_per_upload(&server).await, [2]);
}

#[tokio::test]
async fn without_a_linger_a_write_to_an_idle_partition_is_uploaded_at_once() {
    let server = server().await;
    let client = client(&server, Duration::ZERO, None).await;
    log_two_spans(&client).await;
    // The first upload starts with only the first row. The second row waits
    // for it to finish rather than for a timer.
    assert_eq!(rows_per_upload(&server).await, [1, 1]);
}

#[tokio::test]
async fn a_full_batch_is_uploaded_without_waiting() {
    let server = server().await;
    let client = client(&server, LONG, Some(2)).await;
    tokio::time::timeout(Duration::from_secs(10), log_two_spans(&client))
        .await
        .expect("a full batch should not wait for the linger");
    assert_eq!(rows_per_upload(&server).await, [2]);
}

#[tokio::test]
async fn a_flush_uploads_waiting_rows_without_waiting() {
    let server = server().await;
    let client = client(&server, LONG, None).await;
    let span = client
        .span_builder_with_credentials("token", "org-id")
        .project_name("demo-project")
        .build();
    let write = span.log(SpanLog::builder().output(json!("done")).build());
    tokio::time::timeout(Duration::from_secs(10), client.flush())
        .await
        .expect("a flush should not wait for the linger")
        .expect("flush");
    write.await.expect("delivered");
    assert_eq!(rows_per_upload(&server).await, [1]);
}

#[tokio::test]
async fn a_flush_leaves_other_clients_rows_waiting() {
    let waiting_server = server().await;
    let waiting = client(&waiting_server, LONG, None).await;
    let flushing_server = server().await;
    let flushing = client(&flushing_server, LONG, None).await;
    let span = waiting
        .span_builder_with_credentials("token", "org-id")
        .project_name("demo-project")
        .build();
    let write = span.log(SpanLog::builder().output(json!("waiting")).build());
    tokio::time::timeout(Duration::from_secs(10), flushing.flush())
        .await
        .expect("an empty flush finishes")
        .expect("flush");
    // Give a wrongly started upload time to arrive.
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(rows_per_upload(&waiting_server).await.is_empty());

    tokio::time::timeout(Duration::from_secs(10), waiting.flush())
        .await
        .expect("a flush should not wait for the linger")
        .expect("flush");
    write.await.expect("delivered");
    assert_eq!(rows_per_upload(&waiting_server).await, [1]);
}

#[tokio::test]
async fn a_flush_releases_lingering_predecessors_in_call_order() {
    let server = server().await;
    let first = client(&server, LONG, Some(10)).await;
    let second = client(&server, LONG, Some(20)).await;
    let flushing = client(&server, Duration::ZERO, None).await;
    let unrelated = client(&server, LONG, Some(30)).await;

    first.log_rows_with_credentials("token", "org-1", Some("org"), [versioned_row("a", 1)]);
    second.log_rows_with_credentials(
        "token",
        "org-1",
        Some("org"),
        [versioned_row("a", 2), versioned_row("b", 3)],
    );
    flushing.log_rows_with_credentials("token", "org-1", Some("org"), [versioned_row("b", 4)]);
    unrelated.log_rows_with_credentials("token", "org-1", Some("org"), [versioned_row("c", 5)]);

    tokio::time::timeout(Duration::from_secs(5), flushing.flush())
        .await
        .expect("flush releases both predecessor partitions")
        .expect("flush delivers the update");
    assert_eq!(uploaded_versions(&server).await, [1, 2, 3, 4]);
    unrelated.flush().await.expect("unrelated flush");
    assert_eq!(uploaded_versions(&server).await, [1, 2, 3, 4, 5]);
}

fn versioned_row(id: &str, version: u64) -> serde_json::Map<String, serde_json::Value> {
    json!({"id": id, "project_id": "project", "log_id": "g", "output": version})
        .as_object()
        .unwrap()
        .clone()
}

async fn uploaded_versions(server: &MockServer) -> Vec<u64> {
    server
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .filter(|request| request.url.path() == "/logs3")
        .flat_map(|request| {
            let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
            body["rows"]
                .as_array()
                .unwrap()
                .iter()
                .map(|row| row["output"].as_u64().unwrap())
                .collect::<Vec<_>>()
        })
        .collect()
}

#[tokio::test]
async fn shutdown_releases_the_predecessor_of_a_write_waiting_for_login() {
    let server = server().await;
    let first = logging_in_client(&server).await;
    first.wait_for_login().await.expect("first login");
    first
        .log_rows([versioned_row("a", 1)])
        .await
        .expect("queued");

    let shutting_down = BraintrustClient::builder()
        .api_key("other-key")
        .api_url(server.uri())
        .app_url(server.uri())
        .with_batch_linger(Duration::ZERO)
        .build()
        .await
        .expect("client");
    let write = shutting_down.log_rows([versioned_row("a", 2)]);

    shutting_down
        .shutdown(Duration::from_secs(5))
        .await
        .expect("shutdown delivers the update after its predecessor");
    write.await.expect("queued");
    assert_eq!(uploaded_versions(&server).await, [1, 2]);
}

/// A client whose login takes a moment, so writes made at once wait for it.
async fn logging_in_client(server: &MockServer) -> BraintrustClient {
    Mock::given(method("POST"))
        .and(path("/api/apikey/login"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(Duration::from_millis(300))
                .set_body_json(json!({"org_info": [{"id": "org-1", "name": "org"}]})),
        )
        .mount(server)
        .await;
    BraintrustClient::builder()
        .api_key("test-key")
        .api_url(server.uri())
        .app_url(server.uri())
        .with_batch_linger(LONG)
        .build()
        .await
        .expect("client")
}

fn row() -> serde_json::Map<String, serde_json::Value> {
    json!({"id": "row", "project_id": "project", "log_id": "g"})
        .as_object()
        .unwrap()
        .clone()
}

#[tokio::test]
async fn a_flush_uploads_rows_waiting_on_login_without_waiting() {
    let server = server().await;
    let client = logging_in_client(&server).await;
    let write = client.log_rows([row()]);
    // The flush starts before login finishes, so the row joins the queue
    // after the flush began.
    tokio::time::timeout(Duration::from_secs(10), client.flush())
        .await
        .expect("a flush should not wait for the linger")
        .expect("flush");
    write.await.expect("queued");
    assert_eq!(rows_per_upload(&server).await, [1]);
}

#[tokio::test]
async fn a_shutdown_uploads_rows_waiting_on_login_without_waiting() {
    let server = server().await;
    let client = logging_in_client(&server).await;
    let write = client.log_rows([row()]);
    tokio::time::timeout(
        Duration::from_secs(10),
        client.shutdown(Duration::from_secs(5)),
    )
    .await
    .expect("shutdown should not wait for the linger")
    .expect("shutdown delivers the row");
    write.await.expect("queued");
    assert_eq!(rows_per_upload(&server).await, [1]);
}
