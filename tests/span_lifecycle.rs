mod support;

use support::MockServer;

use braintrust_sdk_rust::{
    extract_anthropic_usage, extract_openai_usage, BraintrustClient, ParentSpanInfo,
    SpanComponents, SpanLog, SpanObjectType, SpanOrigin,
};
use serde_json::{json, Map, Value};
use wiremock::matchers::{method, path};
use wiremock::{Mock, ResponseTemplate};

const INTERNAL_OVERRIDE_PAGINATION_KEY_FIELD: &str = "_bt_internal_override_pagination_key";

#[tokio::test]
async fn span_lifecycle_flushes_to_logs_endpoint() {
    let server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/api/project/register"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "project": { "id": "proj-id" }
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
        .api_key("test-key")
        .api_url(server.uri())
        .app_url(server.uri())
        .build()
        .await
        .expect("client");

    let span = client
        .span_builder_with_credentials("token", "org-id")
        .org_name("org-name")
        .project_name("demo-project")
        .build();
    span.log(
        SpanLog::builder()
            .name("integration-span")
            .input(Value::String("input".into()))
            .output(Value::String("output".into()))
            .build(),
    );
    span.flush().await.expect("flush");
    client.flush().await.expect("client flush");

    let logs_requests: Vec<_> = server
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .filter(|request| request.url.path() == "/logs3")
        .collect();
    assert_eq!(logs_requests.len(), 1);

    let body: Value = serde_json::from_slice(&logs_requests[0].body).expect("json body");
    assert_eq!(body["api_version"], 2);
    let row = body["rows"]
        .as_array()
        .and_then(|rows| rows.first())
        .expect("row");
    assert_eq!(row["span_attributes"]["name"], "integration-span");
    assert_eq!(row["project_id"], "proj-id");
}

#[tokio::test]
async fn client_update_span_uses_exported_ids_for_project_logs() {
    let server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/logs3"))
        .respond_with(ResponseTemplate::new(200).set_body_string("{}"))
        .mount(&server)
        .await;

    let client = BraintrustClient::builder()
        .skip_login(true)
        .api_url(server.uri())
        .app_url(server.uri())
        .build()
        .await
        .expect("client");
    let exported = {
        let mut components = SpanComponents::new(SpanObjectType::ProjectLogs);
        components.object_id = Some("proj-id".to_string());
        components.row_id = Some("row-id".parse().unwrap());
        components.span_id = Some("span-id".parse().unwrap());
        components.root_span_id = Some("root-id".parse().unwrap());
        components
    }
    .to_str();

    client
        .update_span_with_credentials(
            "token",
            "org-id",
            &exported,
            SpanLog::builder()
                .output(json!({"status": "updated"}))
                .build(),
        )
        .expect("update");
    client.flush().await.expect("flush");

    let logs_requests: Vec<_> = server
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .filter(|request| request.url.path() == "/logs3")
        .collect();
    assert_eq!(logs_requests.len(), 1);

    let body: Value = serde_json::from_slice(&logs_requests[0].body).expect("json body");
    let row = body["rows"]
        .as_array()
        .and_then(|rows| rows.first())
        .expect("row");
    assert_eq!(row["id"], "row-id");
    assert_eq!(row["project_id"], "proj-id");
    assert_eq!(row["span_id"], "span-id");
    assert_eq!(row["root_span_id"], "root-id");
    assert_eq!(row["_is_merge"], true);
    assert!(row.get("span_parents").is_none());
    assert_eq!(row["context"]["span_origin"]["name"], "braintrust.sdk.rust");
    assert_eq!(
        row["context"]["span_origin"]["version"],
        env!("CARGO_PKG_VERSION")
    );
    assert_eq!(
        row["context"]["span_origin"]["instrumentation"],
        json!({"name": "braintrust-rust-sdk"})
    );
}

#[tokio::test]
async fn client_update_span_with_credentials_works_without_priming_login_state() {
    let server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/logs3"))
        .respond_with(ResponseTemplate::new(200).set_body_string("{}"))
        .mount(&server)
        .await;

    let client = BraintrustClient::builder()
        .skip_login(true)
        .api_url(server.uri())
        .app_url(server.uri())
        .build()
        .await
        .expect("client");

    let exported = {
        let mut components = SpanComponents::new(SpanObjectType::ProjectLogs);
        components.object_id = Some("proj-id".to_string());
        components.row_id = Some("row-id".parse().unwrap());
        components.span_id = Some("span-id".parse().unwrap());
        components.root_span_id = Some("root-id".parse().unwrap());
        components
    }
    .to_str();

    client
        .update_span_with_credentials(
            "token",
            "org-id",
            &exported,
            SpanLog::builder()
                .output(json!({"status": "updated"}))
                .build(),
        )
        .expect("update");
    client.flush().await.expect("flush");

    let logs_requests: Vec<_> = server
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .filter(|request| request.url.path() == "/logs3")
        .collect();
    assert_eq!(logs_requests.len(), 1);

    let body: Value = serde_json::from_slice(&logs_requests[0].body).expect("json body");
    let row = body["rows"]
        .as_array()
        .and_then(|rows| rows.first())
        .expect("row");
    assert_eq!(row["id"], "row-id");
    assert_eq!(row["project_id"], "proj-id");
    assert_eq!(row["span_id"], "span-id");
    assert_eq!(row["root_span_id"], "root-id");
    assert!(row.get("span_parents").is_none());
}

#[tokio::test]
async fn client_update_span_skip_span_origin_preserves_only_explicit_context() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/logs3"))
        .respond_with(ResponseTemplate::new(200).set_body_string("{}"))
        .mount(&server)
        .await;
    let client = BraintrustClient::builder()
        .skip_login(true)
        .api_url(server.uri())
        .app_url(server.uri())
        .environment("ci", Some("test"))
        .span_origin(SpanOrigin::builder().name("client-origin").build())
        .build()
        .await
        .expect("client");

    let contexts = [
        (None, None),
        (Some(json!({"custom": {"nested": [1, true]}})), None),
        (
            Some(json!({"span_origin": {"name": "historical-plugin"}, "custom": 42})),
            None,
        ),
        (Some(json!(null)), None),
        (
            None,
            Some(json!({"span_origin": {"name": "propagated-plugin"}, "source": "parent"})),
        ),
    ];
    for (index, (context, propagated_context)) in contexts.iter().enumerate() {
        let exported = {
            let mut components = SpanComponents::new(SpanObjectType::ProjectLogs);
            components.object_id = Some("proj-id".to_string());
            components.row_id = Some(format!("row-{index}").parse().unwrap());
            components.span_id = Some(format!("span-{index}").parse().unwrap());
            components.root_span_id = Some(format!("span-{index}").parse().unwrap());
            components.propagated_event = propagated_context
                .as_ref()
                .map(|context| Map::from_iter([("context".to_string(), context.clone())]));
            components
        }
        .to_str();
        let event = SpanLog::builder()
            .skip_span_origin()
            .span_origin(SpanOrigin::builder().name("event-origin").build())
            .output(json!({"status": "updated"}));
        let event = event.maybe_context(context.clone().map(|value| {
            serde_json::from_value::<Option<Map<String, Value>>>(value).expect("object or null")
        }));
        client
            .update_span_with_credentials("token", "org-id", &exported, event.build())
            .expect("update");
        client.flush().await.expect("flush");
    }

    let requests = server.received_requests().await.expect("requests");
    let logs_requests: Vec<_> = requests
        .iter()
        .filter(|request| request.url.path() == "/logs3")
        .collect();
    assert_eq!(logs_requests.len(), contexts.len());
    for (request, (context, propagated_context)) in logs_requests.iter().zip(&contexts) {
        let body: Value = serde_json::from_slice(&request.body).expect("json body");
        let rows = body["rows"].as_array().expect("rows");
        assert_eq!(rows.len(), 1);
        let row = &rows[0];
        assert_eq!(row["_is_merge"], true);
        assert_eq!(row["output"], json!({"status": "updated"}));
        assert_eq!(
            row.get("context"),
            context.as_ref().or(propagated_context.as_ref())
        );
    }
}

#[tokio::test]
async fn span_handle_skip_span_origin_persists_through_logs_and_end() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/logs3"))
        .respond_with(ResponseTemplate::new(200).set_body_string("{}"))
        .mount(&server)
        .await;
    let client = BraintrustClient::builder()
        .skip_login(true)
        .api_url(server.uri())
        .app_url(server.uri())
        .environment("ci", Some("test"))
        .span_origin(SpanOrigin::builder().name("client-origin").build())
        .build()
        .await
        .expect("client");
    let contexts = [
        None,
        Some(json!({"span_origin": {"name": "historical-plugin"}, "custom": 42})),
    ];
    for context in &contexts {
        let span = client
            .span_builder_with_credentials("token", "org-id")
            .parent_info(ParentSpanInfo::ProjectLogs {
                object_id: "proj-id".to_string(),
            })
            .span_origin(SpanOrigin::builder().name("builder-origin").build())
            .build();
        let event = SpanLog::builder()
            .span_origin(SpanOrigin::builder().name("event-origin").build())
            .skip_span_origin()
            .input(json!("input"));
        let event = event.maybe_context(context.clone().map(|value| {
            serde_json::from_value::<Option<Map<String, Value>>>(value).expect("object or null")
        }));
        span.log(event.build());
        client.flush().await.expect("initial flush");
        span.log(SpanLog::builder().output(json!("output")).build());
        client.flush().await.expect("update flush");
        span.end();
        client.flush().await.expect("end flush");
    }

    let requests = server.received_requests().await.expect("requests");
    let logs_requests: Vec<_> = requests
        .iter()
        .filter(|request| request.url.path() == "/logs3")
        .collect();
    assert_eq!(logs_requests.len(), contexts.len() * 3);
    for (requests, context) in logs_requests.as_chunks::<3>().0.iter().zip(&contexts) {
        for (index, request) in requests.iter().enumerate() {
            let body: Value = serde_json::from_slice(&request.body).expect("json body");
            let rows = body["rows"].as_array().expect("rows");
            assert_eq!(rows.len(), 1);
            let row = &rows[0];
            assert_eq!(row.get("context"), context.as_ref());
            assert_eq!(row["input"], "input");
            assert_eq!(
                row.get("_is_merge").and_then(Value::as_bool),
                (index != 0).then_some(true)
            );
            if index > 0 {
                assert_eq!(row["output"], "output");
            }
            assert_eq!(row["metrics"].get("end").is_some(), index == 2);
        }
    }
}

#[tokio::test]
async fn client_update_span_includes_exported_span_parents() {
    let server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/logs3"))
        .respond_with(ResponseTemplate::new(200).set_body_string("{}"))
        .mount(&server)
        .await;

    let client = BraintrustClient::builder()
        .skip_login(true)
        .api_url(server.uri())
        .app_url(server.uri())
        .build()
        .await
        .expect("client");
    let exported = {
        let mut components = SpanComponents::new(SpanObjectType::ProjectLogs);
        components.object_id = Some("proj-id".to_string());
        components.row_id = Some("row-id".parse().unwrap());
        components.span_id = Some("span-id".parse().unwrap());
        components.root_span_id = Some("root-id".parse().unwrap());
        components.span_parents = Some(vec!["parent-id".parse().unwrap()]);
        components
    }
    .to_str();

    client
        .update_span_with_credentials(
            "token",
            "org-id",
            &exported,
            SpanLog::builder()
                .output(json!({"status": "updated"}))
                .build(),
        )
        .expect("update");
    client.flush().await.expect("flush");

    let logs_requests: Vec<_> = server
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .filter(|request| request.url.path() == "/logs3")
        .collect();
    assert_eq!(logs_requests.len(), 1);

    let body: Value = serde_json::from_slice(&logs_requests[0].body).expect("json body");
    let row = body["rows"]
        .as_array()
        .and_then(|rows| rows.first())
        .expect("row");
    assert_eq!(row["span_parents"], json!(["parent-id"]));
}

#[tokio::test]
async fn client_update_span_with_credentials_includes_exported_span_parents() {
    let server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/logs3"))
        .respond_with(ResponseTemplate::new(200).set_body_string("{}"))
        .mount(&server)
        .await;

    let client = BraintrustClient::builder()
        .skip_login(true)
        .api_url(server.uri())
        .app_url(server.uri())
        .build()
        .await
        .expect("client");

    let exported = {
        let mut components = SpanComponents::new(SpanObjectType::ProjectLogs);
        components.object_id = Some("proj-id".to_string());
        components.row_id = Some("row-id".parse().unwrap());
        components.span_id = Some("span-id".parse().unwrap());
        components.root_span_id = Some("root-id".parse().unwrap());
        components.span_parents = Some(vec!["parent-id".parse().unwrap()]);
        components
    }
    .to_str();

    client
        .update_span_with_credentials(
            "token",
            "org-id",
            &exported,
            SpanLog::builder()
                .output(json!({"status": "updated"}))
                .build(),
        )
        .expect("update");
    client.flush().await.expect("flush");

    let logs_requests: Vec<_> = server
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .filter(|request| request.url.path() == "/logs3")
        .collect();
    assert_eq!(logs_requests.len(), 1);

    let body: Value = serde_json::from_slice(&logs_requests[0].body).expect("json body");
    let row = body["rows"]
        .as_array()
        .and_then(|rows| rows.first())
        .expect("row");
    assert_eq!(row["span_parents"], json!(["parent-id"]));
}

#[tokio::test]
async fn client_update_span_with_credentials_inherits_exported_propagated_event() {
    let server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/logs3"))
        .respond_with(ResponseTemplate::new(200).set_body_string("{}"))
        .mount(&server)
        .await;

    let client = BraintrustClient::builder()
        .skip_login(true)
        .api_url(server.uri())
        .app_url(server.uri())
        .build()
        .await
        .expect("client");

    let exported = {
        let mut components = SpanComponents::new(SpanObjectType::ProjectLogs);
        components.object_id = Some("proj-id".to_string());
        components.row_id = Some("row-id".parse().unwrap());
        components.span_id = Some("span-id".parse().unwrap());
        components.root_span_id = Some("root-id".parse().unwrap());
        components.span_parents = Some(vec!["parent-id".parse().unwrap()]);
        components.propagated_event = Some(Map::from_iter([
            (
                INTERNAL_OVERRIDE_PAGINATION_KEY_FIELD.to_string(),
                json!("p07589456150966042624"),
            ),
            (
                "_async_scoring_control".to_string(),
                json!({
                    "kind": "state_override",
                    "state": { "status": "disabled" },
                }),
            ),
            (
                "metadata".to_string(),
                json!({
                    "source": "parent",
                    "nested": { "from_parent": true },
                }),
            ),
            ("metrics".to_string(), json!({ "parent_tokens": 12 })),
            ("tags".to_string(), json!(["propagated"])),
            (
                "span_attributes".to_string(),
                json!({ "purpose": "scorer", "skip_realtime": true }),
            ),
        ]));
        components
    }
    .to_str();

    for output in ["first", "second"] {
        client
            .update_span_with_credentials(
                "token",
                "org-id",
                &exported,
                SpanLog::builder()
                    .name("exported-child")
                    .metadata(Map::from_iter([(
                        "nested".to_string(),
                        json!({ "from_child": true }),
                    )]))
                    .metric("child_latency_ms", 42.0)
                    .tag("request")
                    .output(json!({ "status": output }))
                    .build(),
            )
            .expect("update");
        client.flush().await.expect("flush");
    }

    let logs_requests: Vec<_> = server
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .filter(|request| request.url.path() == "/logs3")
        .collect();
    assert_eq!(logs_requests.len(), 2);

    for request in logs_requests {
        let body: Value = serde_json::from_slice(&request.body).expect("json body");
        let row = body["rows"]
            .as_array()
            .and_then(|rows| rows.first())
            .expect("row");
        assert_eq!(
            row[INTERNAL_OVERRIDE_PAGINATION_KEY_FIELD],
            "p07589456150966042624"
        );
        assert_eq!(
            row["_async_scoring_control"],
            json!({
                "kind": "state_override",
                "state": { "status": "disabled" },
            })
        );
        assert_eq!(
            row["metadata"],
            json!({
                "source": "parent",
                "nested": {
                    "from_parent": true,
                    "from_child": true,
                },
            })
        );
        assert_eq!(
            row["metrics"],
            json!({
                "parent_tokens": 12.0,
                "child_latency_ms": 42.0,
            })
        );
        assert_eq!(row["tags"], json!(["request", "propagated"]));
        assert_eq!(
            row["span_attributes"],
            json!({
                "name": "exported-child",
                "purpose": "scorer",
                "skip_realtime": true,
            })
        );
        assert_eq!(row["span_parents"], json!(["parent-id"]));
    }
}

#[tokio::test]
async fn child_span_inherits_parent_propagated_event() {
    let server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/logs3"))
        .respond_with(ResponseTemplate::new(200).set_body_string("{}"))
        .mount(&server)
        .await;

    let client = BraintrustClient::builder()
        .skip_login(true)
        .api_url(server.uri())
        .app_url(server.uri())
        .build()
        .await
        .expect("client");

    let span = client
        .span_builder_with_credentials("token", "org-id")
        .parent_info(ParentSpanInfo::FullSpan {
            object_type: SpanObjectType::ProjectLogs,
            object_id: Some("proj-id".to_string()),
            compute_object_metadata_args: None,
            span_id: "parent-span-id".parse().unwrap(),
            root_span_id: "root-id".parse().unwrap(),
            span_parents: None,
            propagated_event: Some(Map::from_iter([
                (
                    INTERNAL_OVERRIDE_PAGINATION_KEY_FIELD.to_string(),
                    json!("p07589456150966042624"),
                ),
                (
                    "_async_scoring_control".to_string(),
                    json!({
                        "kind": "state_override",
                        "state": { "status": "disabled" },
                    }),
                ),
                ("metadata".to_string(), json!({"source": "parent"})),
                ("tags".to_string(), json!(["propagated"])),
                (
                    "span_attributes".to_string(),
                    json!({ "purpose": "scorer", "skip_realtime": true }),
                ),
            ])),
        })
        .build();
    span.log(
        SpanLog::builder()
            .metadata(Map::from_iter([("child".to_string(), json!(true))]))
            .tag("request")
            .output(json!({"status": "child"}))
            .build(),
    );
    client.flush().await.expect("flush");

    let logs_requests: Vec<_> = server
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .filter(|request| request.url.path() == "/logs3")
        .collect();
    assert_eq!(logs_requests.len(), 1);

    let body: Value = serde_json::from_slice(&logs_requests[0].body).expect("json body");
    let row = body["rows"]
        .as_array()
        .and_then(|rows| rows.first())
        .expect("row");
    assert_eq!(
        row[INTERNAL_OVERRIDE_PAGINATION_KEY_FIELD],
        "p07589456150966042624"
    );
    assert_eq!(
        row["_async_scoring_control"],
        json!({
            "kind": "state_override",
            "state": { "status": "disabled" },
        })
    );
    assert_eq!(
        row["metadata"],
        json!({
            "source": "parent",
            "child": true,
        })
    );
    assert_eq!(row["tags"], json!(["request", "propagated"]));
    assert_eq!(row["span_attributes"]["purpose"], "scorer");
    assert_eq!(row["span_attributes"]["skip_realtime"], true);
    assert_eq!(row["span_parents"], json!(["parent-span-id"]));
    assert!(row
        .get("metadata")
        .and_then(Value::as_object)
        .and_then(|metadata| metadata.get(INTERNAL_OVERRIDE_PAGINATION_KEY_FIELD))
        .is_none());
}

#[tokio::test]
async fn client_update_span_resolves_project_name_from_exported_compute_metadata_args() {
    let server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/api/project/register"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "project": { "id": "proj-id" }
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
        .skip_login(true)
        .api_url(server.uri())
        .app_url(server.uri())
        .build()
        .await
        .expect("client");
    let _ = client.span_builder_with_credentials("token", "org-id");

    let mut compute_object_metadata_args = Map::new();
    compute_object_metadata_args.insert("project_name".to_string(), json!("demo-project"));

    let exported = {
        let mut components = SpanComponents::new(SpanObjectType::ProjectLogs);
        components.compute_object_metadata_args = Some(compute_object_metadata_args);
        components.row_id = Some("row-id".parse().unwrap());
        components.span_id = Some("span-id".parse().unwrap());
        components.root_span_id = Some("root-id".parse().unwrap());
        components
    }
    .to_str();

    client
        .update_span_with_credentials(
            "token",
            "org-id",
            &exported,
            SpanLog::builder()
                .output(json!({"status": "updated"}))
                .build(),
        )
        .expect("update");
    client.flush().await.expect("flush");

    let logs_requests: Vec<_> = server
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .filter(|request| request.url.path() == "/logs3")
        .collect();
    assert_eq!(logs_requests.len(), 1);

    let body: Value = serde_json::from_slice(&logs_requests[0].body).expect("json body");
    let row = body["rows"]
        .as_array()
        .and_then(|rows| rows.first())
        .expect("row");
    assert_eq!(row["project_id"], "proj-id");
    assert_eq!(row["span_id"], "span-id");
    assert_eq!(row["root_span_id"], "root-id");
}

#[test]
fn usage_extractors_return_expected_metrics() {
    let openai_usage = extract_openai_usage(&json!({
        "usage": {
            "prompt_tokens": 10,
            "completion_tokens": 5,
            "total_tokens": 15,
            "completion_tokens_details": {"reasoning_tokens": 2}
        }
    }));
    assert_eq!(openai_usage.prompt_tokens(), Some(10));
    assert_eq!(openai_usage.completion_tokens(), Some(5));
    assert_eq!(openai_usage.tokens(), Some(15));
    assert_eq!(openai_usage.completion_reasoning_tokens(), Some(2));

    let anthropic_usage = extract_anthropic_usage(&json!({
        "usage": {
            "input_tokens": 3,
            "output_tokens": 7,
            "cache_read_input_tokens": 20,
            "cache_creation_input_tokens": 10,
            "cache_creation": {"ephemeral_5m_input_tokens": 10}
        }
    }));
    assert_eq!(anthropic_usage.prompt_tokens(), Some(33));
    assert_eq!(anthropic_usage.completion_tokens(), Some(7));
    assert_eq!(anthropic_usage.tokens(), Some(40));
    assert_eq!(anthropic_usage.prompt_cached_tokens(), Some(20));
    assert_eq!(anthropic_usage.prompt_cache_creation_5m_tokens(), Some(10));
    assert_eq!(anthropic_usage.prompt_cache_creation_1h_tokens(), None);
    assert_eq!(anthropic_usage.prompt_cache_creation_tokens(), None);
}

#[tokio::test]
async fn clients_share_project_resolution_within_an_organization() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/project/register"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"project":{"id":"resolved"}})),
        )
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/logs3"))
        .respond_with(ResponseTemplate::new(200).set_body_string("{}"))
        .mount(&server)
        .await;
    let make_client = || {
        BraintrustClient::builder()
            .app_url(server.uri())
            .api_url(server.uri())
            .checked_delivery(true)
            .build_without_login()
            .unwrap()
    };
    let (a, b) = (make_client(), make_client());
    for (client, token) in [(&a, "key-a"), (&b, "key-b")] {
        client
            .span_builder_with_credentials(token, "org")
            .project_name("same")
            .build()
            .end();
    }
    let (first, second) = tokio::join!(a.flush(), b.flush());
    first.unwrap();
    second.unwrap();
}

#[tokio::test]
async fn forwarded_unknown_span_type_keeps_every_span_attribute() {
    let server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/logs3"))
        .respond_with(ResponseTemplate::new(200).set_body_string("{}"))
        .mount(&server)
        .await;

    let client = BraintrustClient::builder()
        .skip_login(true)
        .api_url(server.uri())
        .app_url(server.uri())
        .build()
        .await
        .expect("client");

    // An export from another SDK whose span category this SDK does not know.
    let exported = {
        let mut components = SpanComponents::new(SpanObjectType::ProjectLogs);
        components.object_id = Some("proj-id".to_string());
        components.row_id = Some("row-id".parse().unwrap());
        components.span_id = Some("span-id".parse().unwrap());
        components.root_span_id = Some("root-id".parse().unwrap());
        components.propagated_event = Some(Map::from_iter([(
            "span_attributes".to_string(),
            json!({ "type": "future_category", "skip_realtime": true }),
        )]));
        components
    }
    .to_str();

    client
        .update_span_with_credentials(
            "token",
            "org-id",
            &exported,
            SpanLog::builder()
                .name("forwarded")
                .span_attribute("session_id", "sess-1")
                .span_attribute("name", "ignored")
                .build(),
        )
        .expect("update");
    client.flush().await.expect("flush");

    let requests = server.received_requests().await.unwrap();
    let request = requests
        .iter()
        .find(|request| request.url.path() == "/logs3")
        .expect("logs3 request");
    let body: Value = serde_json::from_slice(&request.body).expect("json body");
    assert_eq!(
        body["rows"][0]["span_attributes"],
        json!({
            "name": "forwarded",
            "type": "future_category",
            "skip_realtime": true,
            "session_id": "sess-1",
        })
    );
}

#[tokio::test]
async fn written_rows_keep_row_span_and_trace_ids_distinct() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/logs3"))
        .respond_with(ResponseTemplate::new(200).set_body_string("{}"))
        .mount(&server)
        .await;
    let client = BraintrustClient::builder()
        .skip_login(true)
        .api_url(server.uri())
        .app_url(server.uri())
        .build()
        .await
        .expect("client");

    let root = client
        .span_builder_with_credentials("token", "org-id")
        .parent_info(ParentSpanInfo::ProjectLogs {
            object_id: "proj-id".to_string(),
        })
        .build();
    let parent = root
        .export()
        .expect("export")
        .to_parent_span_info()
        .unwrap();
    let child = client
        .span_builder_with_credentials("token", "org-id")
        .parent_info(parent)
        .build();
    root.end().await.expect("root");
    child.end().await.expect("child");

    let requests = server.received_requests().await.unwrap();
    let rows: Vec<Value> = requests
        .iter()
        .filter(|request| request.url.path() == "/logs3")
        .flat_map(|request| {
            let body: Value = serde_json::from_slice(&request.body).unwrap();
            body["rows"].as_array().unwrap().clone()
        })
        .collect();
    let row_for = |id: &str| rows.iter().find(|row| row["id"] == id).unwrap();

    let root_row = row_for(root.row_id().as_str());
    assert_eq!(root_row["span_id"], root.span_id().as_str());
    assert_eq!(root_row["root_span_id"], root.root_span_id().as_str());
    assert!(root_row.get("span_parents").is_none());
    assert!(root.span_id().is_w3c() && root.root_span_id().is_w3c());
    assert_ne!(root.span_id().as_str(), root.root_span_id().as_str());
    assert_ne!(root.row_id().as_str(), root.span_id().as_str());

    let child_row = row_for(child.row_id().as_str());
    assert_eq!(child_row["span_id"], child.span_id().as_str());
    assert_eq!(child_row["root_span_id"], root.root_span_id().as_str());
    assert_eq!(child_row["span_parents"], json!([root.span_id().as_str()]));
}

#[path = "support/mirror_case.rs"]
mod mirror_case;
