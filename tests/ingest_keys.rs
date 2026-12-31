//! Clients that log with an ingest key.
mod support;

use braintrust_sdk_rust::{
    BraintrustClient, BraintrustClientBuilder, BraintrustError, Feedback, Logs3BatchUploader,
    ParentSpanInfo, SpanComponents, SpanLog, SpanObjectType, WriteError,
};
use serde_json::{json, Map, Value};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use support::MockServer;
use wiremock::matchers::{method, path};
use wiremock::{Mock, Request, ResponseTemplate};

const INGEST_PATH: &str = "/custom/events";

/// A key no other test uses, since pauses are shared by the whole process.
fn token() -> String {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    format!("bt-ik-test{}", NEXT.fetch_add(1, Ordering::Relaxed))
}

fn ingest_key(server: &MockServer, token: &str) -> String {
    let uri = server.uri().replace("http://", &format!("http://{token}@"));
    format!("{uri}{INGEST_PATH}")
}

async fn respond(server: &MockServer, response: ResponseTemplate) {
    Mock::given(method("POST"))
        .and(path(INGEST_PATH))
        .respond_with(response)
        .mount(server)
        .await;
}

/// Answer the first upload with `response` and later ones with success.
async fn respond_once(server: &MockServer, response: ResponseTemplate) {
    Mock::given(method("POST"))
        .and(path(INGEST_PATH))
        .respond_with(response)
        .up_to_n_times(1)
        .with_priority(1)
        .mount(server)
        .await;
    respond(server, ResponseTemplate::new(200)).await;
}

async fn ok_server() -> MockServer {
    let server = MockServer::start().await;
    respond(&server, ResponseTemplate::new(200)).await;
    server
}

fn builder() -> BraintrustClientBuilder {
    support::use_dedicated_runtime();
    BraintrustClient::builder().with_batch_linger(Duration::ZERO)
}

async fn client(server: &MockServer) -> BraintrustClient {
    builder()
        .ingest_key(ingest_key(server, &token()))
        .build()
        .await
        .expect("client")
}

fn rows(count: usize) -> Vec<Map<String, Value>> {
    (0..count)
        .map(|index| object(json!({"id": format!("row-{index}"), "input": index})))
        .collect()
}

fn object(value: Value) -> Map<String, Value> {
    value.as_object().unwrap().clone()
}

/// Log one span and return whether it was delivered.
async fn log_span(client: &BraintrustClient) -> bool {
    let span = client.span_builder().await.expect("span builder").build();
    span.end().await.is_ok()
}

async fn requests(server: &MockServer) -> Vec<Request> {
    server.received_requests().await.unwrap()
}

/// The rows of each request, in order.
async fn uploads(server: &MockServer) -> Vec<Vec<Value>> {
    requests(server)
        .await
        .iter()
        .map(|request| {
            let body: Value = serde_json::from_slice(&request.body).unwrap();
            body["rows"].as_array().unwrap().clone()
        })
        .collect()
}

#[tokio::test]
async fn the_only_request_is_a_post_to_the_url_in_the_key() {
    let server = ok_server().await;
    let token = token();
    let client = builder()
        .ingest_key(ingest_key(&server, &token))
        .api_url("not a URL")
        .app_url("not a URL")
        .org_name("ignored-org")
        .default_project("ignored-project")
        .blocking_login(true)
        .build()
        .await
        .unwrap();

    let state = client.wait_for_login().await.unwrap();
    assert!(state.is_logged_in() && state.org_id().is_none());
    assert!(!format!("{state:?} {client:?}").contains(&token));
    let span = client.span_builder().await.unwrap().name("span").build();
    span.log(SpanLog::builder().input("hello").build())
        .await
        .unwrap();
    span.end().await.unwrap();
    client
        .project("ignored-too")
        .span_builder()
        .await
        .unwrap()
        .build()
        .end()
        .await
        .unwrap();

    let requests = requests(&server).await;
    assert_eq!(requests.len(), 3);
    for request in &requests {
        assert_eq!(request.method.as_str(), "POST");
        assert_eq!(request.url.path(), INGEST_PATH);
        assert_eq!(
            request.headers["authorization"],
            format!("Bearer {token}").as_str()
        );
        // The names are not compared with a full list, because a proxy configured
        // in the environment can add its own headers.
        for name in request.headers.keys() {
            assert!(
                !name.as_str().starts_with("x-bt-"),
                "unexpected header {name}"
            );
        }
    }
    for row in uploads(&server).await.concat() {
        let row = object(row);
        assert_eq!(row["log_id"], "g");
        for field in ["project_id", "org_id", "org_name", "_audit_source"] {
            assert!(!row.contains_key(field), "{field}");
        }
    }
}

#[tokio::test]
async fn every_way_to_pass_a_credential_accepts_ingest_keys() {
    let server = ok_server().await;
    let key = ingest_key(&server, &token());
    let through_api_key = builder().api_key(&key).build().await.unwrap();
    assert!(log_span(&through_api_key).await);
    let without_login = builder().ingest_key(&key).build_without_login().unwrap();
    assert!(log_span(&without_login).await);

    let unrelated = builder().build_without_login().unwrap();
    unrelated
        .span_builder_with_credentials(&key, "ignored-org")
        .build()
        .end()
        .await
        .unwrap();
    for write in unrelated.log_rows_with_credentials(&key, "org", Some("name"), rows(1)) {
        write.await.unwrap();
    }
    let result = Logs3BatchUploader::new("not a URL", &key, None)
        .unwrap()
        .upload_rows(&rows(3), 2)
        .await
        .unwrap();
    assert_eq!((result.rows_uploaded, result.requests_sent), (3, 2));
    assert_eq!(requests(&server).await.len(), 6);
}

#[tokio::test]
async fn invalid_ingest_keys_are_rejected_locally() {
    for (build, expected) in [
        (builder().ingest_key("bt-ik-bare"), "full URL"),
        (builder().api_key("bt-ik-bare"), "full URL"),
        (builder().ingest_key("sk-api-key"), "not a valid ingest key"),
        (builder().ingest_key(""), "not a valid ingest key"),
        // An invalid key does not fall back to a lower-priority source.
        (
            builder()
                .api_key("bt-ik-bare")
                .ingest_key("https://bt-ik-ok@localhost/ingest"),
            "full URL",
        ),
    ] {
        let error = build.build().await.expect_err("invalid key").to_string();
        assert!(error.contains(expected), "{error}");
        assert!(!error.contains("bare") && !error.contains("sk-api-key"));
    }
    assert!(Logs3BatchUploader::new("http://localhost", "bt-ik-bare", None).is_err());

    let server = MockServer::start().await;
    let client = builder()
        .api_url(server.uri())
        .app_url(server.uri())
        .build_without_login()
        .unwrap();
    let failed = client
        .span_builder_with_credentials("bt-ik-bare", "org")
        .project_name("project")
        .build()
        .end()
        .await;
    assert!(matches!(failed, Err(WriteError::Delivery(_))));
    assert!(requests(&server).await.is_empty());
}

#[tokio::test]
async fn operations_other_than_logging_fail_locally() {
    let server = ok_server().await;
    let key = ingest_key(&server, &token());
    let client = builder().ingest_key(&key).build().await.unwrap();
    let experiment = client
        .experiment_builder_with_credentials(&key, "org")
        .project_name("project")
        .build()
        .unwrap();
    for error in [
        client.dataset_builder().await.err(),
        client.experiment_builder().await.err(),
        client.with_organization("org").await.err(),
        experiment.export().await.err(),
    ] {
        let error = error.expect("unsupported operation").to_string();
        assert!(error.contains("only support logging"), "{error}");
    }
    assert!(requests(&server).await.is_empty());
}

#[tokio::test]
async fn blocked_fields_are_removed_from_caller_built_rows() {
    let server = ok_server().await;
    let client = client(&server).await;
    let row = json!({
        "id": "row", "span_id": "span", "root_span_id": "root", "span_parents": ["parent"],
        "project_id": "p", "experiment_id": "e", "log_id": "x", "user_id": null,
        "_audit_source": "api", "comment": {"text": "hi"}, "metadata": {"user_id": "user"},
    });
    client.log_rows([object(row)]).await.unwrap();
    client.flush().await.unwrap();
    assert_eq!(
        uploads(&server).await,
        [[json!({
            "id": "row", "span_id": "span", "root_span_id": "root", "span_parents": ["parent"],
            "log_id": "g", "metadata": {"user_id": "user"},
        })]]
    );
}

#[tokio::test]
async fn feedback_is_dropped_and_leaves_the_span_unchanged() {
    let server = ok_server().await;
    let client = client(&server).await;
    let span = client.span_builder().await.unwrap().build();
    let feedback = || Feedback::builder().score("quality", 1.0).build();
    span.log_feedback(feedback()).await.unwrap();
    client
        .log_span_feedback(&span.export().unwrap().to_str(), feedback())
        .await
        .unwrap();
    client
        .project("project")
        .log_feedback(span.row_id(), feedback())
        .await
        .unwrap();
    span.end().await.unwrap();
    let rows = uploads(&server).await.concat();
    assert_eq!(rows.len(), 1);
    assert!(rows[0].get("scores").is_none());
}

#[tokio::test]
async fn configured_batch_limits_can_only_lower_the_maximums() {
    for (limit, largest) in [(2000, 1000), (50, 50)] {
        let server = ok_server().await;
        let client = BraintrustClient::builder()
            .ingest_key(ingest_key(&server, &token()))
            .with_batch_max_items(limit)
            // Only a full batch or the flush starts an upload.
            .with_batch_linger(Duration::from_secs(60))
            .build()
            .await
            .unwrap();
        client.log_rows(rows(1001)).await.unwrap();
        client.flush().await.unwrap();
        let sizes: Vec<_> = uploads(&server).await.iter().map(Vec::len).collect();
        assert_eq!(sizes.iter().sum::<usize>(), 1001);
        assert_eq!(sizes.iter().max(), Some(&largest));
    }
}

#[tokio::test]
async fn requests_are_limited_by_utf8_bytes_and_oversized_rows_are_omitted() {
    let server = ok_server().await;
    let client = builder()
        .ingest_key(ingest_key(&server, &token()))
        .with_batch_max_bytes(usize::MAX)
        .with_batch_linger(Duration::from_secs(60))
        .build()
        .await
        .unwrap();
    let row = |id: &str, count| object(json!({"id": id, "input": "中".repeat(count)}));
    client
        .log_rows([
            row("first", 1_000_000),
            row("oversized", 2_000_000),
            row("second", 1_000_000),
        ])
        .await
        .unwrap();
    let failure = client.flush().await.expect_err("one row is too large");
    assert!(failure.to_string().contains('1'), "{failure}");
    assert_eq!(client.dropped_rows().preparation_failed, 1);
    let uploads = uploads(&server).await;
    assert_eq!(uploads.len(), 2);
    let mut ids: Vec<_> = uploads
        .concat()
        .iter()
        .map(|row| row["id"].clone())
        .collect();
    ids.sort_by_key(Value::to_string);
    assert_eq!(ids, ["first", "second"]);
}

#[tokio::test]
async fn failed_batches_are_neither_retried_nor_split_and_do_not_pause() {
    for response in [
        ResponseTemplate::new(413),
        ResponseTemplate::new(429),
        ResponseTemplate::new(503),
        ResponseTemplate::new(307).insert_header("location", "/elsewhere"),
        ResponseTemplate::new(403).set_body_json(json!({"reason": "other"})),
        ResponseTemplate::new(403).set_body_string("not JSON"),
        ResponseTemplate::new(503).insert_header("retry-after", "soon"),
        ResponseTemplate::new(401).insert_header("retry-after", "0"),
    ] {
        let server = MockServer::start().await;
        respond_once(&server, response).await;
        let client = client(&server).await;
        assert!(!log_span(&client).await);
        assert_eq!(client.dropped_rows().upload_failed, 1);
        assert!(log_span(&client).await, "the next batch is sent at once");
        assert_eq!(requests(&server).await.len(), 2);
    }
}

#[tokio::test]
async fn rejections_pause_only_the_rejected_key() {
    let origin =
        || ResponseTemplate::new(403).set_body_json(json!({"reason": "origin_not_allowed"}));
    let date = (chrono::Utc::now() + Duration::from_secs(60))
        .format("%a, %d %b %Y %H:%M:%S GMT")
        .to_string();
    for response in [
        ResponseTemplate::new(401),
        origin(),
        origin().insert_header("retry-after", "15"),
        ResponseTemplate::new(429).insert_header("retry-after", "60"),
        ResponseTemplate::new(503).insert_header("retry-after", date.as_str()),
    ] {
        let server = MockServer::start().await;
        respond_once(&server, response).await;
        let key = ingest_key(&server, &token());
        let rejected = builder().ingest_key(&key).build().await.unwrap();
        assert!(!log_span(&rejected).await);
        assert!(!log_span(&rejected).await);
        let same_key = builder().ingest_key(&key).build().await.unwrap();
        assert!(!log_span(&same_key).await, "clients share a key's pause");
        assert_eq!(requests(&server).await.len(), 1);
        assert!(log_span(&client(&server).await).await);
    }
}

#[tokio::test]
async fn a_pause_ends_without_replaying_dropped_rows() {
    let server = MockServer::start().await;
    respond_once(
        &server,
        ResponseTemplate::new(401).insert_header("retry-after", "1"),
    )
    .await;
    let client = client(&server).await;
    assert!(!log_span(&client).await);
    assert!(!log_span(&client).await);
    tokio::time::sleep(Duration::from_millis(1100)).await;
    client
        .log_rows([object(json!({"id": "new"}))])
        .await
        .unwrap();
    client.flush().await.unwrap();
    let uploads = uploads(&server).await;
    assert_eq!(uploads.len(), 2);
    assert_eq!(uploads[1], [json!({"id": "new", "log_id": "g"})]);
}

#[tokio::test]
async fn spans_continue_a_trace_without_its_destination() {
    let server = ok_server().await;
    let client = client(&server).await;
    let parent = ParentSpanInfo::span(
        SpanObjectType::Experiment,
        "parent".parse().unwrap(),
        "trace".parse().unwrap(),
    )
    .object_id("other-experiment")
    .build();
    let span = client
        .span_builder()
        .await
        .unwrap()
        .project_name("ignored")
        .parent_info(parent)
        .build();

    // Exporting works before anything is sent. The project is null rather than
    // missing, because the Python SDK rejects exports without it.
    let export = span.export().unwrap();
    assert_eq!(export.object_type, SpanObjectType::ProjectLogs);
    assert!(export.object_id.is_none());
    assert_eq!(
        export.compute_object_metadata_args,
        Some(object(json!({"project_name": null, "project_id": null})))
    );
    let exported = export.to_str();
    span.end().await.unwrap();
    client
        .update_span(&exported, SpanLog::builder().output("done").build())
        .await
        .unwrap();
    client.flush().await.unwrap();

    let rows = uploads(&server).await.concat();
    assert_eq!(rows.len(), 2);
    for row in &rows {
        assert_eq!(row["id"], span.row_id().as_str());
        assert_eq!(row["root_span_id"], "trace");
        assert_eq!(row["span_parents"], json!(["parent"]));
        assert!(row.get("experiment_id").is_none());
    }
    assert_eq!(rows[1]["output"], "done");
}

/// Ingest key exports have a null project. Other SDKs may send an empty one or
/// leave it out.
#[tokio::test]
async fn parents_without_a_project_place_children_in_their_own() {
    let null_project = object(json!({"project_name": null, "project_id": null}));
    let server = ok_server().await;
    let app = api_server().await;
    let ingest_client = client(&server).await;
    let api_client = api_client(&app, None).await;

    for exported in exports_without_a_project() {
        let components = SpanComponents::parse(&exported.to_str()).unwrap();
        assert_eq!(
            components.compute_object_metadata_args,
            exported.compute_object_metadata_args
        );
        let parent = components.to_parent_span_info().unwrap();
        assert_eq!(
            components.to_parent_span_info_resolving_metadata().unwrap(),
            parent
        );

        let child = ingest_client
            .span_builder()
            .await
            .unwrap()
            .parent_info(parent.clone())
            .build();
        child.end().await.unwrap();
        let export = child.export().unwrap();
        assert!(export.object_id.is_none());
        assert_eq!(
            export.compute_object_metadata_args.as_ref(),
            Some(&null_project)
        );

        let child = api_client
            .span_builder_with_credentials("api-key", "org")
            .project_name("own")
            .parent_info(parent)
            .build();
        child.end().await.unwrap();
        // The next service must learn the project that this child is in.
        assert_eq!(
            child.export().unwrap().compute_object_metadata_args,
            Some(object(json!({"project_name": "own"})))
        );
    }

    let ingest_rows = uploads(&server).await.concat();
    let api_rows = api_rows(&app).await;
    assert_eq!(ingest_rows.len(), 3);
    assert_eq!(api_rows.len(), 3);
    for row in ingest_rows.iter().chain(&api_rows) {
        assert_eq!(row["root_span_id"], "trace");
        assert_eq!(row["span_parents"], json!(["span"]));
    }
    assert!(ingest_rows
        .iter()
        .all(|row| row.get("project_id").is_none()));
    assert!(api_rows.iter().all(|row| row["project_id"] == "own"));
}

/// An API key client's server, whose project IDs are the registered names.
async fn api_server() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/apikey/login"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"org_info": [{"id": "org", "name": "org"}]})),
        )
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/project/register"))
        .respond_with(|request: &Request| {
            let body: Value = serde_json::from_slice(&request.body).unwrap();
            ResponseTemplate::new(200)
                .set_body_json(json!({"project": {"id": body["project_name"]}}))
        })
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/logs3"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;
    server
}

async fn api_client(server: &MockServer, project: Option<&str>) -> BraintrustClient {
    let mut builder = builder()
        .api_key("api-key")
        .api_url(server.uri())
        .app_url(server.uri());
    if let Some(project) = project {
        builder = builder.default_project(project);
    }
    builder.build().await.unwrap()
}

async fn api_rows(server: &MockServer) -> Vec<Value> {
    requests(server)
        .await
        .iter()
        .filter(|request| request.url.path() == "/logs3")
        .flat_map(|request| {
            let body: Value = serde_json::from_slice(&request.body).unwrap();
            body["rows"].as_array().unwrap().clone()
        })
        .collect()
}

/// Exports of a span that name no project: null, empty and missing.
fn exports_without_a_project() -> [SpanComponents; 3] {
    [
        Some(object(json!({"project_name": null, "project_id": null}))),
        Some(Map::new()),
        None,
    ]
    .map(|args| {
        let mut components = SpanComponents::new(SpanObjectType::ProjectLogs);
        components.compute_object_metadata_args = args;
        components.row_id = Some("row".parse().unwrap());
        components.span_id = Some("span".parse().unwrap());
        components.root_span_id = Some("trace".parse().unwrap());
        components.span_parents = Some(vec!["parent".parse().unwrap()]);
        components
    })
}

fn output(value: &str) -> SpanLog {
    SpanLog::builder().output(value).build()
}

#[tokio::test]
async fn api_keys_update_exports_without_a_project_in_the_configured_one() {
    for components in exports_without_a_project() {
        let server = api_server().await;
        let client = api_client(&server, Some("configured")).await;
        let exported = components.to_str();
        client
            .update_span(&exported, output("login"))
            .await
            .unwrap();
        client.flush().await.unwrap();
        client
            .update_span_with_credentials("api-key", "org", &exported, output("explicit"))
            .unwrap()
            .await
            .unwrap();
        client
            .log_span_feedback(&exported, Feedback::builder().score("good", 1.0).build())
            .await
            .unwrap();
        client.flush().await.unwrap();

        let rows = api_rows(&server).await;
        assert_eq!(rows.len(), 3, "{components:?}");
        for row in &rows {
            assert_eq!(row["id"], "row");
            assert_eq!(row["project_id"], "configured");
        }
        for (row, output) in rows.iter().zip(["login", "explicit"]) {
            assert_eq!(row["output"], output);
            assert_eq!(row["span_id"], "span");
            assert_eq!(row["root_span_id"], "trace");
            assert_eq!(row["span_parents"], json!(["parent"]));
        }
        assert_eq!(rows[2]["scores"], json!({"good": 1.0}));
    }
}

/// Without a configured project, updates end like a span that has none.
#[tokio::test]
async fn api_keys_without_a_project_treat_exports_like_their_own_spans() {
    let server = api_server().await;
    let client = api_client(&server, None).await;
    let span = client.span_builder().await.unwrap().build();
    let expected = span.end().await.unwrap_err().to_string();
    assert!(expected.contains("no destination"), "{expected}");

    for components in exports_without_a_project() {
        let exported = components.to_str();
        let error = client
            .update_span_with_credentials("api-key", "org", &exported, output("explicit"))
            .unwrap()
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), expected);

        let child = client
            .span_builder()
            .await
            .unwrap()
            .parent_info(components.to_parent_span_info().unwrap())
            .build();
        assert_eq!(child.end().await.unwrap_err().to_string(), expected);

        client
            .update_span(&exported, output("login"))
            .await
            .unwrap();
        client
            .log_span_feedback(&exported, Feedback::builder().score("good", 1.0).build())
            .await
            .unwrap();
        let _ = client.flush().await;
    }
    assert!(api_rows(&server).await.is_empty());
}

#[tokio::test]
async fn exports_without_a_project_or_span_start_a_trace_in_the_configured_project() {
    let server = api_server().await;
    let ingest_server = ok_server().await;
    let configured = api_client(&server, Some("configured")).await;
    let unconfigured = api_client(&server, None).await;
    let ingest = client(&ingest_server).await;
    for mut components in exports_without_a_project() {
        components.span_id = None;
        components.root_span_id = None;
        components.span_parents = None;
        let parent = components.to_parent_span_info_resolving_metadata().unwrap();
        // Parents can be stored and read back.
        let parent: ParentSpanInfo =
            serde_json::from_value(serde_json::to_value(parent).unwrap()).unwrap();
        assert!(parent.object_id().is_none() && parent.project_name().is_none());

        let build = async |client: &BraintrustClient| {
            client
                .span_builder()
                .await
                .unwrap()
                .parent_info(parent.clone())
                .build()
        };
        let span = build(&configured).await;
        span.end().await.unwrap();
        assert_eq!(
            span.export().unwrap().compute_object_metadata_args,
            Some(object(json!({"project_name": "configured"})))
        );
        build(&ingest).await.end().await.unwrap();
        let error = build(&unconfigured).await.end().await.unwrap_err();
        assert!(error.to_string().contains("no destination"), "{error}");
    }
    let rows = api_rows(&server).await;
    assert_eq!(rows.len(), 3);
    for row in &rows {
        assert_eq!(row["project_id"], "configured");
        assert!(row.get("span_parents").is_none_or(Value::is_null));
    }
    assert_eq!(uploads(&ingest_server).await.concat().len(), 3);
}

#[tokio::test]
async fn api_keys_keep_exported_projects_and_reject_exports_without_an_object() {
    let server = api_server().await;
    let client = api_client(&server, Some("configured")).await;
    let [mut components, ..] = exports_without_a_project();
    for args in [
        json!({"project_name": "named"}),
        json!({"project_id": "named"}),
    ] {
        components.compute_object_metadata_args = Some(object(args));
        client
            .update_span_with_credentials("api-key", "org", &components.to_str(), output("done"))
            .unwrap()
            .await
            .unwrap();
    }
    let rows = api_rows(&server).await;
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(|row| row["project_id"] == "named"));

    for object_type in [SpanObjectType::Experiment, SpanObjectType::PlaygroundLogs] {
        components.object_type = object_type;
        components.compute_object_metadata_args = None;
        let exported = components.to_str();
        assert!(client
            .update_span_with_credentials("api-key", "org", &exported, output("done"))
            .is_err());
        assert!(client.update_span(&exported, output("done")).await.is_err());
        assert!(components.to_parent_span_info_resolving_metadata().is_err());
    }
}

#[tokio::test]
async fn api_clients_reject_ingest_keys() {
    for key in ["bt-ik-bare", "https://bt-ik-key@localhost/ingest"] {
        let error = braintrust_sdk_rust::api::Client::builder()
            .api_key(key)
            .build()
            .unwrap_err();
        assert!(error.to_string().contains("only support logging"));
    }
    let error = builder()
        .skip_login(true)
        .build()
        .await
        .unwrap()
        .span_builder()
        .await
        .unwrap_err();
    assert!(matches!(error, BraintrustError::InvalidConfig(_)));
}
