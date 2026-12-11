mod support;
use braintrust_sdk_rust::{eval::*, BraintrustClient, BraintrustError, Dataset};
use serde::Deserialize;
use serde_json::json;
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};
use support::MockServer;
use wiremock::{
    matchers::{header, method, path},
    Mock, ResponseTemplate,
};

// Keep both server guards alive until the client is drained. Dropping a guard
// lets Wiremock reset and reuse its address for another test.
async fn setup(recording: bool) -> (BraintrustClient, Dataset, MockServer, MockServer) {
    let control = MockServer::start().await;
    let data = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/apikey/login"))
        .respond_with(ResponseTemplate::new(200).set_body_json(
            json!({"org_info":[{"id":"record-org","name":"record-org","api_url":data.uri()}]}),
        ))
        .mount(&control)
        .await;
    Mock::given(method("POST")).and(path("/api/dataset/register"))
        .and(header("authorization", "Bearer dataset-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"project":{"id":"project","name":"project"},"dataset":{"id":"dataset-id","name":"cases"}})))
        .mount(&control).await;
    Mock::given(method("POST")).and(path("/api/experiment/register"))
        .and(header("authorization", "Bearer record-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"project":{"id":"record-project","name":"record-project"},"experiment":{"id":"experiment","name":"experiment"}})))
        .mount(&control).await;
    Mock::given(method("GET"))
        .and(path("/version"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
        .mount(&data)
        .await;
    Mock::given(method("POST"))
        .and(path("/logs3"))
        .respond_with(ResponseTemplate::new(204))
        .mount(&data)
        .await;
    let client = BraintrustClient::builder()
        .app_url(control.uri())
        .api_url(data.uri())
        .api_key("record-token")
        .skip_login(!recording)
        .blocking_login(recording)
        .default_project("record-project")
        .build()
        .await
        .unwrap();
    let dataset_client = BraintrustClient::builder()
        .app_url(control.uri())
        .api_url(data.uri())
        .api_key("dataset-token")
        .blocking_login(true)
        .build()
        .await
        .unwrap();
    let dataset = dataset_client
        .dataset_builder()
        .await
        .unwrap()
        .project_name("project")
        .dataset_name("cases")
        .build()
        .unwrap();
    (client, dataset, control, data)
}
fn page(response: ResponseTemplate) -> Mock {
    Mock::given(method("POST"))
        .and(path("/btql"))
        .and(header("authorization", "Bearer dataset-token"))
        .respond_with(response)
}
#[derive(Deserialize)]
struct Input {
    value: usize,
}
#[derive(Deserialize)]
struct Output {
    value: usize,
}
fn options(source: DatasetCaseSource<Input, Output>) -> EvalOpts<Input, Output> {
    EvalOpts::builder()
        .name("dataset".into())
        .source(source.into())
        .definition(
            EvalDefinition::new(
                Box::new(SimpleFnTask::new(|input: &Input| {
                    Ok(Output {
                        value: input.value * 2,
                    })
                })),
                support::unscored(),
            )
            .unwrap(),
        )
        .quiet(true)
        .build()
}

#[tokio::test]
async fn typed_pages_pin_version_and_preserve_case_fields_without_clone_or_serialize() {
    let (client, dataset, control, data) = setup(false).await;
    page(ResponseTemplate::new(200).set_body_json(json!({"data":[{"id":"one","input":{"value":1},"expected":{"value":2},"metadata":{"source":true},"tags":["source"],"_xact_id":"row-version","created":"created"}],"cursor":"a"})))
        .with_priority(1).up_to_n_times(1).expect(1).mount(&data).await;
    page(ResponseTemplate::new(200).set_body_json(json!({"data":[],"cursor":"b"})))
        .with_priority(2)
        .up_to_n_times(1)
        .expect(1)
        .mount(&data)
        .await;
    page(
        ResponseTemplate::new(200)
            .set_body_json(json!({"data":[{"id":"two","input":{"value":2}}],"cursor":null})),
    )
    .with_priority(3)
    .expect(1)
    .mount(&data)
    .await;
    let source = DatasetCaseSource::new(dataset, Some("snapshot".into()), Some(1)).unwrap();
    let summary = run(options(source)).await.unwrap();
    assert_eq!(
        summary.dataset().unwrap(),
        &DatasetVersionRef::builder()
            .dataset_id("dataset-id".into())
            .version("snapshot".into())
            .build()
    );
    assert!(summary.recording().is_none());
    assert_eq!(
        summary
            .results()
            .iter()
            .map(|case| case.output().unwrap().value)
            .collect::<Vec<_>>(),
        [2, 4]
    );
    let case = &summary.results()[0];
    assert_eq!(case.expected().as_ref().unwrap().value, 2);
    assert_eq!(case.case_id(), Some("one"));
    assert_eq!(case.xact_id(), Some("row-version"));
    assert_eq!(case.created(), Some("created"));
    assert_eq!(case.metadata().unwrap()["source"], true);
    assert_eq!(case.tags().unwrap(), &["source"]);
    let queries: Vec<serde_json::Value> = data
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|request| request.url.path() == "/btql")
        .map(|request| serde_json::from_slice(&request.body).unwrap())
        .collect();
    assert_eq!(queries.len(), 3);
    for query in &queries {
        assert_eq!(query["version"], "snapshot");
        assert_eq!(query["query"]["from"], "dataset('dataset-id')");
        assert_eq!(query["query"]["limit"], 1);
    }
    assert!(queries[0]["query"].get("cursor").is_none());
    assert_eq!(queries[1]["query"]["cursor"], "a");
    assert_eq!(queries[2]["query"]["cursor"], "b");
    assert!(!control
        .received_requests()
        .await
        .unwrap()
        .iter()
        .any(|request| request.url.path() == "/btql"));
    client.flush().await.unwrap();
}

#[tokio::test]
async fn recorded_source_fetches_all_pages_and_finishes_recording() {
    let (client, dataset, control, data) = setup(true).await;
    page(
        ResponseTemplate::new(200)
            .set_body_json(json!({"data":[{"id":"one","input":1}],"cursor":"next"})),
    )
    .with_priority(1)
    .up_to_n_times(1)
    .mount(&data)
    .await;
    page(
        ResponseTemplate::new(200)
            .set_body_json(json!({"data":[{"id":"two","input":2}],"cursor":null})),
    )
    .with_priority(2)
    .mount(&data)
    .await;
    let source = DatasetCaseSource::<usize, usize>::new(dataset, None, Some(1)).unwrap();
    let opts = EvalOpts::builder()
        .name("recorded-dataset".into())
        .source(source.into())
        .definition(
            EvalDefinition::new(
                Box::new(SimpleFnTask::new(|input: &usize| Ok(*input))),
                support::unscored(),
            )
            .unwrap(),
        )
        .quiet(true)
        .build();
    let token = client.clone().eval(opts);
    assert!(token.is_ok());
    let result = token.await;
    let summary = match result {
        Ok(summary) => summary,
        Err(error) => panic!(
            "{error:?}; control requests: {:#?}; data requests: {:#?}",
            control.received_requests().await.unwrap(),
            data.received_requests().await.unwrap(),
        ),
    };
    assert_eq!(summary.total_cases(), 2);
    assert_eq!(summary.dataset().unwrap().version(), None);
    assert_eq!(summary.recording().unwrap().experiment_id(), "experiment");
    assert!(summary
        .results()
        .iter()
        .all(|case| case.span_id().is_some()));
}

#[tokio::test]
async fn registration_failure_is_a_typed_source_error_before_cases_are_consumed() {
    let (client, dataset, control, data) = setup(false).await;
    Mock::given(method("POST"))
        .and(path("/api/dataset/register"))
        .respond_with(ResponseTemplate::new(403).set_body_string("denied"))
        .with_priority(1)
        .mount(&control)
        .await;
    let calls = Arc::new(AtomicUsize::new(0));
    let source = DatasetCaseSource::<usize, usize>::new(dataset, None, None).unwrap();
    let opts = EvalOpts::builder()
        .name("failure".into())
        .source(source.into())
        .definition(
            EvalDefinition::new(
                Box::new(SimpleFnTask::new({
                    let calls = calls.clone();
                    move |input: &usize| {
                        calls.fetch_add(1, Ordering::SeqCst);
                        Ok(*input)
                    }
                })),
                support::unscored(),
            )
            .unwrap(),
        )
        .quiet(true)
        .build();
    let error = run(opts).await.unwrap_err();
    let [EvalRunFailure::Source {
        case_index: 0,
        source,
        ..
    }] = error.failures()
    else {
        panic!("expected source failure")
    };
    assert!(source.chain().any(|error| matches!(
        error.downcast_ref::<BraintrustError>(),
        Some(BraintrustError::Api { status: 403, .. })
    )));
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    let partial = error.partial().unwrap();
    assert_eq!(partial.total_cases(), 0);
    assert!(partial.dataset().is_none());
    assert!(data.received_requests().await.unwrap().is_empty());
    client.flush().await.unwrap();
}

#[tokio::test]
async fn later_page_failure_retains_completed_cases_and_snapshot_identity() {
    let (client, dataset, _control, data) = setup(false).await;
    page(
        ResponseTemplate::new(200)
            .set_body_json(json!({"data":[{"id":"one","input":{"value":4}}],"cursor":"next"})),
    )
    .with_priority(1)
    .up_to_n_times(1)
    .mount(&data)
    .await;
    page(ResponseTemplate::new(502).set_body_string("page failed"))
        .with_priority(2)
        .mount(&data)
        .await;
    let error = run(options(
        DatasetCaseSource::new(dataset, Some("pinned".into()), Some(1)).unwrap(),
    ))
    .await
    .err()
    .expect("page should fail");
    assert!(matches!(
        error.failures(),
        [EvalRunFailure::Source { case_index: 1, .. }]
    ));
    let summary = error.partial().unwrap();
    assert_eq!(summary.dataset().unwrap().version(), Some("pinned"));
    assert_eq!(summary.results()[0].output().unwrap().value, 8);
    client.flush().await.unwrap();
}

#[tokio::test]
async fn malformed_row_keeps_decode_cause_and_preceding_results() {
    let (client, dataset, _control, data) = setup(false).await;
    page(ResponseTemplate::new(200).set_body_json(json!({"data":[{"id":"good","input":{"value":2}},{"id":"bad","input":"invalid input"}],"cursor":null}))).mount(&data).await;
    let error = run(options(
        DatasetCaseSource::new(dataset, None, None).unwrap(),
    ))
    .await
    .err()
    .expect("decode should fail");
    let [EvalRunFailure::Source {
        case_index: 1,
        source,
        ..
    }] = error.failures()
    else {
        panic!("expected row failure")
    };
    assert!(source
        .chain()
        .any(|error| error.downcast_ref::<serde_json::Error>().is_some()));
    assert!(source.to_string().contains("bad input"));
    assert_eq!(
        error.partial().unwrap().results()[0]
            .output()
            .as_ref()
            .unwrap()
            .value,
        4
    );
    client.flush().await.unwrap();
}

#[tokio::test]
async fn empty_live_source_reports_identity_without_claiming_a_snapshot() {
    let (client, dataset, _control, data) = setup(false).await;
    page(ResponseTemplate::new(200).set_body_json(json!({"data":[],"cursor":null})))
        .expect(1)
        .mount(&data)
        .await;
    let summary = run(options(
        DatasetCaseSource::new(dataset, None, None).unwrap(),
    ))
    .await
    .unwrap();
    assert_eq!(summary.total_cases(), 0);
    assert_eq!(
        summary.dataset().unwrap(),
        &DatasetVersionRef::builder()
            .dataset_id("dataset-id".into())
            .build()
    );
    let requests = data.received_requests().await.unwrap();
    let query: serde_json::Value = serde_json::from_slice(&requests[0].body).unwrap();
    assert!(query.get("version").is_none());
    client.flush().await.unwrap();
}

#[tokio::test]
async fn recorded_dataset_selection_and_row_origins_preserve_distinct_versions() {
    for version in [Some("snapshot".to_owned()), None] {
        let (client, dataset, control, data) = setup(true).await;
        page(ResponseTemplate::new(200).set_body_json(json!({"data":[
            {"id":"one","input":1,"_xact_id":"row-one","created":"timestamp"},
            {"id":"two","input":2,"_xact_id":"row-two"},
            {"id":"three","input":3},
            {"id":"four","input":4,"_xact_id":""},
            {"id":"","input":5,"_xact_id":"row-five"}
        ],"cursor":null})))
        .expect(1)
        .mount(&data)
        .await;
        let source =
            DatasetCaseSource::<usize, usize>::new(dataset, version.clone(), None).unwrap();
        let child_client = client.clone();
        let definition = EvalDefinition::new(
            Box::new(task(move |input: &usize, hooks| {
                let child_client = child_client.clone();
                Box::pin(async move {
                    let child = child_client
                        .span_builder()
                        .await?
                        .parent_info(hooks.span().unwrap().export()?.to_parent_span_info()?)
                        .name("child")
                        .build();
                    child.end().await?;
                    Ok(*input)
                })
            })),
            support::unscored(),
        )
        .unwrap();
        let opts = EvalOpts::builder()
            .name("dataset-origins".into())
            .source(source.into())
            .definition(definition)
            .quiet(true)
            .build();
        let summary = client.clone().eval(opts).await.unwrap();
        client.flush().await.unwrap();
        assert_eq!(summary.dataset().unwrap().version(), version.as_deref());
        let requests = control.received_requests().await.unwrap();
        let dataset_index = requests
            .iter()
            .position(|r| r.url.path() == "/api/dataset/register")
            .unwrap();
        let experiment_index = requests
            .iter()
            .position(|r| r.url.path() == "/api/experiment/register")
            .unwrap();
        assert!(dataset_index < experiment_index);
        let registration: serde_json::Value =
            serde_json::from_slice(&requests[experiment_index].body).unwrap();
        assert_eq!(registration["dataset_id"], "dataset-id");
        assert_eq!(
            registration.get("dataset_version"),
            version.as_ref().map(|v| json!(v)).as_ref()
        );
        let requests = data.received_requests().await.unwrap();
        let rows: Vec<serde_json::Value> = requests
            .iter()
            .filter(|r| r.url.path() == "/logs3")
            .flat_map(|r| {
                serde_json::from_slice::<serde_json::Value>(&r.body).unwrap()["rows"]
                    .as_array()
                    .unwrap()
                    .clone()
            })
            .collect();
        assert!(!rows.is_empty());
        for (index, result) in summary.results().iter().enumerate() {
            let case_rows: Vec<_> = rows
                .iter()
                .filter(|r| r["span_id"] == result.span_id().unwrap().as_str())
                .collect();
            assert!(!case_rows.is_empty());
            for row in case_rows {
                assert_eq!(row["experiment_id"], "experiment");
                // Instrumentation context and dataset provenance are separate fields.
                assert_eq!(row["context"]["span_origin"]["name"], "braintrust.sdk.rust");
                let expected = match index {
                    0 => Some(
                        json!({"object_type":"dataset","object_id":"dataset-id","id":"one","_xact_id":"row-one","created":"timestamp"}),
                    ),
                    1 => Some(
                        json!({"object_type":"dataset","object_id":"dataset-id","id":"two","_xact_id":"row-two"}),
                    ),
                    _ => None,
                };
                assert_eq!(row.get("origin"), expected.as_ref());
            }
        }
        let children: Vec<_> = rows
            .iter()
            .filter(|r| r["span_attributes"]["name"] == "child")
            .collect();
        assert_eq!(children.len(), 5);
        assert!(children.iter().all(|r| r.get("origin").is_none()));
    }
}

#[tokio::test]
async fn failed_dataset_preparation_creates_no_experiment_and_returns_empty_partial() {
    let (client, dataset, control, data) = setup(true).await;
    Mock::given(method("POST"))
        .and(path("/api/dataset/register"))
        .respond_with(ResponseTemplate::new(403).set_body_string("no dataset access"))
        .with_priority(1)
        .mount(&control)
        .await;
    let source = DatasetCaseSource::<usize, usize>::new(dataset, None, None).unwrap();
    let opts = EvalOpts::builder()
        .name("failed-source".into())
        .source(source.into())
        .definition(
            EvalDefinition::new(
                Box::new(SimpleFnTask::new(|_: &usize| -> anyhow::Result<usize> {
                    panic!("must not execute")
                })),
                support::unscored(),
            )
            .unwrap(),
        )
        .quiet(true)
        .build();
    let error = client.clone().eval(opts).await.unwrap_err();
    assert!(matches!(
        error.failures(),
        [EvalRunFailure::Source { case_index: 0, .. }]
    ));
    let partial = error.partial().unwrap();
    assert_eq!(partial.total_cases(), 0);
    assert!(partial.recording().is_none());
    assert!(partial.dataset().is_none());
    client.flush().await.unwrap();
    assert!(!control
        .received_requests()
        .await
        .unwrap()
        .iter()
        .any(|r| r.url.path() == "/api/experiment/register"));
    assert!(!data
        .received_requests()
        .await
        .unwrap()
        .iter()
        .any(|r| matches!(r.url.path(), "/btql" | "/logs3")));
}

#[tokio::test]
async fn failed_experiment_registration_retains_prepared_dataset_without_reading_pages() {
    let (client, dataset, control, data) = setup(true).await;
    Mock::given(method("POST"))
        .and(path("/api/experiment/register"))
        .respond_with(ResponseTemplate::new(403).set_body_string("no experiment access"))
        .with_priority(1)
        .mount(&control)
        .await;
    let source =
        DatasetCaseSource::<usize, usize>::new(dataset, Some("snapshot".into()), None).unwrap();
    let opts = EvalOpts::builder()
        .name("failed-target".into())
        .source(source.into())
        .definition(
            EvalDefinition::new(
                Box::new(SimpleFnTask::new(|_: &usize| -> anyhow::Result<usize> {
                    panic!("must not execute")
                })),
                support::unscored(),
            )
            .unwrap(),
        )
        .quiet(true)
        .build();
    let error = client.clone().eval(opts).await.unwrap_err();
    assert!(matches!(
        error.failures(),
        [EvalRunFailure::Recording {
            case_index: None,
            ..
        }]
    ));
    let partial = error.partial().unwrap();
    assert_eq!(partial.total_cases(), 0);
    assert!(partial.recording().is_none());
    assert_eq!(
        partial.dataset().cloned(),
        Some(
            DatasetVersionRef::builder()
                .dataset_id("dataset-id".into())
                .version("snapshot".into())
                .build()
        )
    );
    client.flush().await.unwrap();
    assert!(!data
        .received_requests()
        .await
        .unwrap()
        .iter()
        .any(|r| matches!(r.url.path(), "/btql" | "/logs3")));
}

#[tokio::test]
async fn iterator_errors_preserve_the_cursor_for_retry_and_do_not_masquerade_as_eof() {
    let (_client, dataset, _control, data) = setup(false).await;
    assert!(DatasetCaseSource::<usize, usize>::new(dataset.clone(), None, Some(0)).is_err());
    for (index, response) in [
        ResponseTemplate::new(200)
            .set_body_json(json!({"data":[{"id":"first","input":1}],"cursor":"next"})),
        ResponseTemplate::new(400).set_body_string("page failed"),
        ResponseTemplate::new(200).set_body_json(json!({"data":[],"cursor":"next"})),
        ResponseTemplate::new(200)
            .set_body_json(json!({"data":[{"id":"second","input":2}],"cursor":null})),
    ]
    .into_iter()
    .enumerate()
    {
        page(response)
            .with_priority(index as u8 + 1)
            .up_to_n_times(1)
            .expect(1)
            .mount(&data)
            .await;
    }
    let mut records = dataset.fetch(Some(1)).await.unwrap();
    assert_eq!(records.next().await.unwrap().unwrap().id(), "first");
    assert!(records.next().await.is_err());
    assert!(records
        .next()
        .await
        .unwrap_err()
        .to_string()
        .contains("did not advance"));
    assert_eq!(records.next().await.unwrap().unwrap().id(), "second");
    assert!(records.next().await.unwrap().is_none());
    assert!(records.next().await.unwrap().is_none());
    let requests = data.received_requests().await.unwrap();
    let queries: Vec<serde_json::Value> = requests
        .iter()
        .filter(|r| r.url.path() == "/btql")
        .map(|r| serde_json::from_slice(&r.body).unwrap())
        .collect();
    assert_eq!(queries.len(), 4);
    assert!(queries[1..]
        .iter()
        .all(|query| query["query"]["cursor"] == "next"));
}

#[tokio::test]
async fn live_dataset_reads_include_the_datasets_earlier_writes() {
    let (_client, dataset, _control, data) = setup(false).await;
    page(
        ResponseTemplate::new(200)
            .set_body_json(json!({"data":[{"id":"written","input":{"value":3}}],"cursor":null})),
    )
    .expect(1)
    .mount(&data)
    .await;
    // Not awaited: the source's live read must still see it.
    drop(
        dataset.insert(
            braintrust_sdk_rust::DatasetInsert::builder()
                .input(json!({"value": 3}))
                .build(),
        ),
    );
    let source = DatasetCaseSource::new(dataset, None, None).unwrap();
    let summary = run(options(source)).await.unwrap();
    assert!(summary.dataset().unwrap().version().is_none());
    let requests = data.received_requests().await.unwrap();
    let write = requests
        .iter()
        .position(|request| {
            request.url.path() == "/logs3"
                && String::from_utf8_lossy(&request.body).contains("dataset-id")
        })
        .expect("the insert was delivered");
    let read = requests
        .iter()
        .position(|request| request.url.path() == "/btql")
        .unwrap();
    assert!(
        write < read,
        "the read started before the write was delivered"
    );
}

/// A structured parity answer scored against a string label from the dataset.
#[derive(serde::Serialize)]
struct Parity {
    even: bool,
    half: Option<usize>,
}

#[tokio::test]
async fn dataset_labels_deserialize_and_record_as_their_own_type() {
    let (client, dataset, _control, data) = setup(true).await;
    page(ResponseTemplate::new(200).set_body_json(json!({"data":[
        {"id":"one","input":4,"expected":"even"},
        {"id":"two","input":3,"expected":"even"}
    ],"cursor":null})))
    .mount(&data)
    .await;
    let source = DatasetCaseSource::<usize, String>::new(dataset, None, None).unwrap();
    let definition = EvalDefinition::with_expected(
        Box::new(SimpleFnTask::new(|input: &usize| {
            let even = input.is_multiple_of(2);
            Ok(Parity {
                even,
                half: even.then_some(input / 2),
            })
        })),
        vec![Box::new(SyncFnScorer::new(
            "parity",
            |args: ScorerArgs<'_, usize, Parity, String>| {
                let label = if args.output().even { "even" } else { "odd" };
                let matched = args.expected().is_some_and(|expected| expected == label);
                Ok(vec![Score::new("parity", if matched { 1.0 } else { 0.0 })])
            },
        ))],
    )
    .unwrap();
    let opts = EvalOpts::builder()
        .name("dataset-labels".into())
        .source(source.into())
        .definition(definition)
        .quiet(true)
        .build();
    let summary = client.clone().eval(opts).await.unwrap();
    client.flush().await.unwrap();
    let results = summary.results();
    assert_eq!(results[0].expected().map(String::as_str), Some("even"));
    assert_eq!(results[0].output().unwrap().half, Some(2));
    assert_eq!(
        results
            .iter()
            .map(|result| result.scores()[0].score())
            .collect::<Vec<_>>(),
        [Some(1.0), Some(0.0)]
    );
    let rows: Vec<serde_json::Value> = data
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|r| r.url.path() == "/logs3")
        .flat_map(|r| {
            serde_json::from_slice::<serde_json::Value>(&r.body).unwrap()["rows"]
                .as_array()
                .unwrap()
                .clone()
        })
        .collect();
    let case = |span_id: &str, field: &str| {
        rows.iter()
            .filter(|row| row["span_id"] == span_id)
            .find_map(|row| row.get(field).cloned())
    };
    let first = results[0].span_id().unwrap().as_str();
    assert_eq!(case(first, "expected"), Some(json!("even")));
    assert_eq!(
        case(first, "output"),
        Some(json!({"even": true, "half": 2}))
    );
    let second = results[1].span_id().unwrap().as_str();
    assert_eq!(
        case(second, "output"),
        Some(json!({"even": false, "half": null}))
    );
}

#[tokio::test]
async fn expected_values_that_do_not_match_the_expected_type_fail_the_source() {
    let (client, dataset, _control, data) = setup(false).await;
    // Expected values decode as the label type, not as the task's output type.
    page(ResponseTemplate::new(200).set_body_json(
        json!({"data":[{"id":"structured","input":1,"expected":{"even":false}}],"cursor":null}),
    ))
    .mount(&data)
    .await;
    let source = DatasetCaseSource::<usize, String>::new(dataset, None, None).unwrap();
    let definition = EvalDefinition::with_expected(
        Box::new(SimpleFnTask::new(|input: &usize| Ok(*input))),
        support::unscored(),
    )
    .unwrap();
    let error = run(EvalOpts::builder()
        .name("dataset-labels".into())
        .source(source.into())
        .definition(definition)
        .quiet(true)
        .build())
    .await
    .expect_err("label decode should fail");
    let [EvalRunFailure::Source {
        case_index: 0,
        source,
        ..
    }] = error.failures()
    else {
        panic!("expected row failure")
    };
    assert!(
        source.to_string().contains("structured expected"),
        "{source}"
    );
    client.flush().await.unwrap();
}

#[tokio::test]
async fn an_empty_cursor_ends_the_read() {
    let (_client, dataset, _control, data) = setup(false).await;
    page(
        ResponseTemplate::new(200)
            .set_body_json(json!({"data":[{"id":"only","input":1}],"cursor":""})),
    )
    .expect(1)
    .mount(&data)
    .await;
    let mut records = dataset.fetch(Some(1)).await.unwrap();
    assert_eq!(records.next().await.unwrap().unwrap().id(), "only");
    assert!(records.next().await.unwrap().is_none());
}

#[tokio::test]
async fn a_cursor_that_returns_after_another_fails_the_read() {
    let (_client, dataset, _control, data) = setup(false).await;
    for (index, cursor) in ["a", "b", "a"].into_iter().enumerate() {
        page(ResponseTemplate::new(200).set_body_json(json!({"data":[],"cursor":cursor})))
            .with_priority(index as u8 + 1)
            .up_to_n_times(1)
            .mount(&data)
            .await;
    }
    let mut records = dataset.fetch(Some(1)).await.unwrap();
    let error = tokio::time::timeout(std::time::Duration::from_secs(5), records.next())
        .await
        .expect("a cursor cycle must not loop forever")
        .unwrap_err();
    assert!(error.to_string().contains("did not advance"), "{error}");
}
