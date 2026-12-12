mod support;
use support::MockServer;
#[path = "support/eval_server.rs"]
mod eval_server;
use braintrust_sdk_rust::eval::CaseSource;
use braintrust_sdk_rust::eval::*;
use braintrust_sdk_rust::*;

async fn recording_client() -> (BraintrustClient, MockServer) {
    let server = MockServer::start().await;
    eval_server::mount(&server, true).await;
    let client = BraintrustClient::builder()
        .app_url(server.uri())
        .api_url(server.uri())
        .default_project("project")
        .blocking_login(true)
        .api_key("test-key")
        .build()
        .await
        .expect("Failed to create client");

    (client, server)
}

#[tokio::test]
async fn recorded_cases_inherit_client_span_origin_defaults() {
    let server = MockServer::start().await;
    eval_server::mount(&server, true).await;
    let client = BraintrustClient::builder()
        .app_url(server.uri())
        .api_url(server.uri())
        .api_key("test-key")
        .blocking_login(true)
        .default_project("project")
        .environment("ci", Some("test"))
        .span_origin(
            SpanOrigin::builder()
                .name("client-origin")
                .version("1.2.3")
                .build(),
        )
        .build()
        .await
        .unwrap();
    let summary = client
        .eval(
            EvalOpts::builder()
                .name("origin-defaults".to_string())
                .source(vec![Case::builder().input(1).build()].into())
                .definition(
                    EvalDefinition::new(
                        Box::new(SimpleFnTask::new(|input: &i32| Ok(*input))),
                        support::unscored(),
                    )
                    .unwrap(),
                )
                .quiet(true)
                .build(),
        )
        .await
        .unwrap();
    assert_eq!(summary.successful_cases(), 1);
    let rows = rows(&server.received_requests().await.unwrap());
    assert!(!rows.is_empty());
    for row in rows {
        let origin = &row["context"]["span_origin"];
        assert_eq!(origin["name"], "client-origin");
        assert_eq!(origin["version"], "1.2.3");
        assert_eq!(
            origin["environment"],
            serde_json::json!({"type": "ci", "name": "test"})
        );
    }
}

#[tokio::test]
async fn test_basic_eval_flow() {
    let (client, server) = recording_client().await;
    let execute = |options| client.clone().eval(options);

    let cases = vec![
        Case::builder()
            .input("hello".to_string())
            .expected("HELLO".to_string())
            .build(),
        Case::builder()
            .input("world".to_string())
            .expected("WORLD".to_string())
            .build(),
    ];

    let callback = task(|input: &String, _hooks| Box::pin(async move { Ok(input.to_uppercase()) }));
    let scorers: Vec<Box<dyn Scorer<String, String>>> = vec![Box::new(scorer(
        "match",
        |args: ScorerArgs<'_, String, String>| {
            Box::pin(async move {
                Ok(vec![Score::new(
                    "match",
                    if args.expected() == Some(args.output()) {
                        1.0
                    } else {
                        0.0
                    },
                )])
            })
        },
    ))];

    let result = execute(
        EvalOpts::builder()
            .name("test-basic-eval".to_string())
            .source(cases.into())
            .definition(EvalDefinition::new(Box::new(callback), scorers).unwrap())
            .quiet(true)
            .build(),
    )
    .await
    .expect("Evaluation failed");

    assert_eq!(result.total_cases(), 2);
    assert_eq!(result.successful_cases(), 2);
    assert!(result
        .results()
        .iter()
        .all(|case| case.span_id().is_some() && case.errors().is_empty()));
    let requests = server.received_requests().await.unwrap();
    assert!(requests
        .iter()
        .any(|request| request.url.path() == "/logs3"));
}

#[test]
fn test_case_default() {
    let case: Case<String, String> = Case::builder().input("hello".to_string()).build();

    assert_eq!(case.input(), "hello");
    assert_eq!(case.expected(), None);
    assert_eq!(case.metadata(), None);
    assert_eq!(case.tags(), None);
}

#[tokio::test]
async fn test_scorers() {
    // Test built-in scorers work correctly

    // ExactMatch
    let scorer = ExactMatch::new();
    let expected = String::from("TEST");
    let input = "test".to_string();
    let output = "TEST".to_string();
    let args = ScorerArgs::builder()
        .input(&input)
        .output(&output)
        .expected(&expected)
        .build();
    let scores = scorer.score(args).await.unwrap();
    assert_eq!(scores[0].score(), Some(1.0));

    // Levenshtein
    let scorer = LevenshteinScorer::new();
    let expected = String::from("hallo");
    let input = "test".to_string();
    let output = "hello".to_string();
    let args = ScorerArgs::builder()
        .input(&input)
        .output(&output)
        .expected(&expected)
        .build();
    let scores = scorer.score(args).await.unwrap();
    assert!(scores[0].score().unwrap() > 0.7); // ~0.8 similarity

    // NumericDiff
    let scorer = NumericDiffScorer::new();
    let input = "test".to_string();
    let output = 10.0;
    let args = ScorerArgs::builder()
        .input(&input)
        .output(&output)
        .expected(&8.0)
        .build();
    let scores = scorer.score(args).await.unwrap();
    // |10 - 8| / (10 + 8) away from a perfect match.
    assert!((scores[0].score().unwrap() - 8.0 / 9.0).abs() < 1e-9);
}

#[tokio::test]
async fn recorded_scorer_failure_keeps_valid_scores_and_finishes_the_case() {
    let (client, server) = recording_client().await;
    let execute = |options| client.clone().eval(options);
    let scorers: Vec<Box<dyn Scorer<String, String>>> = vec![
        Box::new(ExactMatch::new()),
        Box::new(SyncFnScorer::new("broken", |_| -> anyhow::Result<f64> {
            anyhow::bail!("scoring failed")
        })),
    ];
    let result = execute(
        EvalOpts::builder()
            .name("failed-scorer".into())
            .source(
                vec![Case::builder()
                    .input("a".to_owned())
                    .expected("A".to_owned())
                    .id("source-case".into())
                    .build()]
                .into(),
            )
            .definition(
                EvalDefinition::new(
                    Box::new(SimpleFnTask::new(|input: &String| Ok(input.to_uppercase()))),
                    scorers,
                )
                .unwrap(),
            )
            .quiet(true)
            .build(),
    )
    .await
    .unwrap();
    assert_eq!(result.successful_cases(), 0);
    assert_eq!(result.failed_cases(), 1);
    assert_eq!(result.score_stats()[0].name(), "exact_match");
    assert_eq!(result.score_stats()[0].mean(), 1.0);
    let case = &result.results()[0];
    assert_eq!(case.case_id(), Some("source-case"));
    assert!(matches!(&case.errors()[0], CaseError::Scorer {name,..} if name == "broken"));
    let rows = rows(&server.received_requests().await.unwrap());
    assert!(rows
        .iter()
        .any(|row| row["error"][0]["stage"] == "scorer" && row["error"][0]["name"] == "broken"));
    assert!(rows.iter().any(
        |row| row["span_id"].as_str() == case.span_id().map(|id| id.as_str())
            && row["metrics"]["end"].is_number()
    ));
}

#[tokio::test]
async fn source_failure_drains_active_cases_and_finishes_recording() {
    use std::{
        cell::Cell,
        sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        },
    };
    use tokio::sync::{Notify, Semaphore};
    #[derive(serde::Serialize)]
    struct Input(usize);
    #[derive(serde::Serialize)]
    struct Output(usize);
    #[derive(Debug, thiserror::Error)]
    #[error("source read failed")]
    struct ReadFailure;
    struct Source {
        reads: Cell<usize>,
        started: Arc<Notify>,
        failed: Arc<Notify>,
    }
    impl Source {
        async fn next(&mut self) -> anyhow::Result<Option<Case<Input, Output>>> {
            let index = self.reads.get();
            self.reads.set(index + 1);
            if index == 1 {
                self.started.notified().await;
            }
            if index == 2 {
                self.failed.notify_one();
                return Err(ReadFailure.into());
            }
            Ok(Some(
                Case::builder()
                    .input(Input(index))
                    .id(format!("case-{index}"))
                    .xact_id(format!("row-version-{index}"))
                    .build(),
            ))
        }
    }
    let (client, server) = recording_client().await;
    let started = Arc::new(Notify::new());
    let failed = Arc::new(Notify::new());
    let second_done = Arc::new(Notify::new());
    let gates = Arc::new([Semaphore::new(0), Semaphore::new(0)]);
    let calls = Arc::new(AtomicUsize::new(0));
    let callback = {
        let started = started.clone();
        let second_done = second_done.clone();
        let gates = gates.clone();
        let calls = calls.clone();
        task(move |input: &Input, _hooks| {
            let started = started.clone();
            let second_done = second_done.clone();
            let gates = gates.clone();
            let calls = calls.clone();
            Box::pin(async move {
                calls.fetch_add(1, Ordering::SeqCst);
                if input.0 == 0 {
                    started.notify_one();
                }
                gates[input.0].acquire().await.unwrap().forget();
                if input.0 == 1 {
                    second_done.notify_one();
                }
                Ok(Output(input.0 * 2))
            })
        })
    };
    let opts = EvalOpts::builder()
        .name("source-failure".into())
        .source(CaseSource::from_stream(futures::stream::try_unfold(
            Source {
                reads: Cell::new(0),
                started,
                failed: failed.clone(),
            },
            |mut source| async move { Ok(source.next().await?.map(|case| (case, source))) },
        )))
        .definition(EvalDefinition::new(Box::new(callback), support::unscored()).unwrap())
        .max_concurrency(3)
        .quiet(true)
        .build();
    let run = tokio::spawn(async move { client.eval(opts).await });
    tokio::time::timeout(std::time::Duration::from_secs(3), failed.notified())
        .await
        .expect("pending source reads must allow active task progress");
    gates[1].add_permits(1);
    second_done.notified().await;
    assert!(
        !run.is_finished(),
        "source failure must still wait for the other scheduled case"
    );
    gates[0].add_permits(1);
    let error = match tokio::time::timeout(std::time::Duration::from_secs(3), run)
        .await
        .unwrap()
        .unwrap()
    {
        Err(error) => error,
        Ok(_) => panic!("source failure must not become a successful summary"),
    };
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    let [EvalRunFailure::Source {
        case_index, source, ..
    }] = error.failures()
    else {
        panic!("expected a typed source failure")
    };
    assert_eq!(*case_index, 2);
    assert!(source.downcast_ref::<ReadFailure>().is_some());
    let partial = error.partial().unwrap();
    assert_eq!(partial.total_cases(), 2);
    assert_eq!(partial.successful_cases(), 2);
    assert_eq!(partial.failed_cases(), 0);
    assert_eq!(
        partial
            .results()
            .iter()
            .map(|case| case.input().0)
            .collect::<Vec<_>>(),
        [0, 1]
    );
    assert_eq!(partial.results()[1].case_id(), Some("case-1"));
    assert_eq!(partial.results()[1].xact_id(), Some("row-version-1"));
    assert_eq!(partial.results()[1].output().unwrap().0, 2);
    let rows = rows(&server.received_requests().await.unwrap());
    let ended: std::collections::HashSet<_> = rows
        .iter()
        .filter(|row| row["metrics"]["end"].is_number() && row.get("span_parents").is_none())
        .map(|row| row["span_id"].as_str().unwrap())
        .collect();
    assert_eq!(
        ended.len(),
        2,
        "both case roots must finish before returning partial results"
    );
}

#[tokio::test]
async fn failure_before_the_first_case_returns_the_resolved_target_without_trace_rows() {
    let (client, server) = recording_client().await;
    let items: Vec<anyhow::Result<Case<String, String>>> =
        vec![Err(anyhow::anyhow!("source unavailable"))];
    let opts = EvalOpts::builder()
        .name("empty-failure".into())
        .source(CaseSource::from_results(items))
        .definition(
            EvalDefinition::new(
                Box::new(SimpleFnTask::new(|_: &String| -> anyhow::Result<String> {
                    panic!("no case was read")
                })),
                support::unscored(),
            )
            .unwrap(),
        )
        .quiet(true)
        .build();
    let error = client.eval(opts).await.unwrap_err();
    assert!(
        matches!(&error.failures()[0],EvalRunFailure::Source {case_index:0,source, ..} if source.to_string()=="source unavailable")
    );
    let partial = error.partial().unwrap();
    assert_eq!(partial.total_cases(), 0);
    assert_eq!(partial.successful_cases(), 0);
    assert_eq!(partial.failed_cases(), 0);
    assert!(partial.results().is_empty());
    assert!(partial.dataset().is_none());
    assert_eq!(partial.recording().unwrap().experiment_id(), "experiment");
    assert!(!server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .any(|request| request.url.path() == "/logs3"));
}

#[tokio::test]
async fn recording_failure_stops_new_cases_but_drains_already_scheduled_cases() {
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };
    use tokio::sync::{Notify, Semaphore};
    use wiremock::{
        matchers::{method, path},
        Mock, ResponseTemplate,
    };
    let (client, server) = recording_client().await;
    Mock::given(method("POST"))
        .and(path("/logs3"))
        .respond_with(ResponseTemplate::new(400))
        .with_priority(1)
        .mount(&server)
        .await;
    let calls = Arc::new(AtomicUsize::new(0));
    let entered = Arc::new(Notify::new());
    let gate = Arc::new(Semaphore::new(0));
    let callback = {
        let calls = calls.clone();
        let entered = entered.clone();
        let gate = gate.clone();
        task(move |input: &usize, _hooks| {
            let calls = calls.clone();
            let entered = entered.clone();
            let gate = gate.clone();
            Box::pin(async move {
                if calls.fetch_add(1, Ordering::SeqCst) == 1 {
                    entered.notify_one();
                }
                gate.acquire().await.unwrap().forget();
                Ok(*input)
            })
        })
    };
    let opts = EvalOpts::builder()
        .name("record-failure".into())
        .source(
            (0..3)
                .map(|input| Case::builder().input(input).build())
                .collect::<Vec<Case<usize, usize>>>()
                .into(),
        )
        .definition(EvalDefinition::new(Box::new(callback), support::unscored()).unwrap())
        .max_concurrency(2)
        .quiet(true)
        .build();
    let run = tokio::spawn(async move { client.eval(opts).await });
    tokio::time::timeout(std::time::Duration::from_secs(3), entered.notified())
        .await
        .unwrap();
    gate.add_permits(2);
    let error = tokio::time::timeout(std::time::Duration::from_secs(3), run)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert_eq!(
        calls.load(Ordering::SeqCst),
        2,
        "the third case must remain unread after recording failure"
    );
    assert!(error.failures().iter().any(|failure| matches!(
        failure,
        EvalRunFailure::Recording {
            case_index: Some(0),
            ..
        }
    )));
    assert!(error.failures().iter().any(|failure| matches!(
        failure,
        EvalRunFailure::Recording {
            case_index: Some(1),
            ..
        }
    )));
    let partial = error.partial().unwrap();
    assert_eq!(partial.total_cases(), 2);
    assert_eq!(partial.failed_cases(), 0);
    assert_eq!(partial.successful_cases(), 2);
    assert_eq!(partial.results().len(), 2);
    assert_eq!(
        partial
            .results()
            .iter()
            .map(|result| result.output().copied())
            .collect::<Vec<_>>(),
        [Some(0), Some(1)]
    );
    assert!(partial
        .results()
        .iter()
        .all(|result| result.errors().is_empty() && result.span_id().is_some()));
}

#[tokio::test]
async fn reusable_definition_keeps_recorded_runs_and_sources_independent() {
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };
    let (client, _server) = recording_client().await;
    let execute = |options| client.clone().eval(options);
    let calls = Arc::new(AtomicUsize::new(0));
    let definition = EvalDefinition::new(
        Box::new(task({
            let calls = calls.clone();
            move |input: &usize, hooks| {
                calls.fetch_add(1, Ordering::SeqCst);
                hooks.add_tag(format!("input-{input}"));
                Box::pin(async move { Ok(*input * 2) })
            }
        })),
        vec![Box::new(ExactMatch::new())],
    )
    .unwrap();
    let options = |name: &str, input, expected| {
        EvalOpts::builder()
            .name(name.into())
            .source(vec![Case::builder().input(input).expected(expected).build()].into())
            .definition(definition.clone())
            .quiet(true)
            .build()
    };
    let (first, second) = tokio::join!(
        execute(options("first", 2, 4)),
        execute(options("second", 3, 100)),
    );
    let first = first.unwrap();
    let second = second.unwrap();
    assert_eq!(first.name(), "first");
    assert_eq!(second.name(), "second");
    assert_eq!(first.results()[0].output().copied(), Some(4));
    assert_eq!(second.results()[0].output().copied(), Some(6));
    assert_eq!(first.results()[0].scores()[0].score(), Some(1.0));
    assert_eq!(second.results()[0].scores()[0].score(), Some(0.0));
    assert_eq!(
        first.results()[0].tags().cloned(),
        Some(vec!["input-2".into()])
    );
    assert_eq!(
        second.results()[0].tags().cloned(),
        Some(vec!["input-3".into()])
    );
    assert_ne!(first.results()[0].span_id(), second.results()[0].span_id());
    let later = execute(options("later", 5, 10)).await.unwrap();
    assert_eq!(later.total_cases(), 1);
    assert_eq!(later.results()[0].output().copied(), Some(10));
    assert_eq!(calls.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn serialization_failures_keep_outputs_and_finalize_recording() {
    #[derive(Debug)]
    struct Value(usize);
    impl serde::Serialize for Value {
        fn serialize<S: serde::Serializer>(&self, _: S) -> std::result::Result<S::Ok, S::Error> {
            Err(serde::ser::Error::custom(
                "application serialization failed",
            ))
        }
    }
    let (client, server) = recording_client().await;
    let options = EvalOpts::builder()
        .name("serialization-failure".into())
        .source(vec![Case::builder().input(Value(7)).expected(Value(14)).build()].into())
        .definition(
            EvalDefinition::new(
                Box::new(SimpleFnTask::new(|input: &Value| Ok(Value(input.0 * 2)))),
                support::unscored(),
            )
            .unwrap(),
        )
        .quiet(true)
        .build();
    let error = client.eval(options).await.unwrap_err();
    let fields = error
        .failures()
        .iter()
        .map(|failure| match failure {
            EvalRunFailure::Recording {
                case_index: Some(0),
                source,
                ..
            } => source.to_string(),
            other => panic!("unexpected failure: {other}"),
        })
        .collect::<Vec<_>>();
    assert_eq!(fields.len(), 3);
    for (field, message) in ["input", "expected", "output"].into_iter().zip(fields) {
        assert!(message.contains(field));
        assert!(message.contains("application serialization failed"));
    }
    let summary = error.partial().unwrap();
    assert_eq!(summary.successful_cases(), 1);
    assert_eq!(summary.failed_cases(), 0);
    assert_eq!(summary.results()[0].output().unwrap().0, 14);
    assert!(summary.results()[0].span_id().is_some());
    let requests = server.received_requests().await.unwrap();
    let ended: std::collections::HashSet<_> = rows(&requests)
        .into_iter()
        .filter(|row| row["metrics"]["end"].is_number())
        .map(|row| row["id"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(
        ended.len(),
        3,
        "the case, task and scorer spans must finalize"
    );
}

#[tokio::test]
async fn an_input_that_cannot_be_recorded_stops_the_run_before_its_case_finishes() {
    #[derive(Debug)]
    struct Input(usize);
    impl serde::Serialize for Input {
        fn serialize<S: serde::Serializer>(
            &self,
            serializer: S,
        ) -> std::result::Result<S::Ok, S::Error> {
            if self.0 == 0 {
                return Err(serde::ser::Error::custom(
                    "application serialization failed",
                ));
            }
            serializer.serialize_u64(self.0 as u64)
        }
    }
    let (client, _server) = recording_client().await;
    let options = EvalOpts::builder()
        .name("early-serialization-failure".into())
        .source(
            (0..5)
                .map(|index| Case::builder().input(Input(index)).build())
                .collect::<Vec<_>>()
                .into(),
        )
        .definition(
            EvalDefinition::new(
                Box::new(task(|input: &Input, _hooks| {
                    let index = input.0;
                    Box::pin(async move {
                        // The unrecordable case is slow, so the others would
                        // keep freeing the second slot if its failure waited.
                        if index == 0 {
                            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                        }
                        Ok(index)
                    })
                })),
                support::unscored(),
            )
            .unwrap(),
        )
        .max_concurrency(2)
        .quiet(true)
        .build();
    let error = client.eval(options).await.unwrap_err();
    assert!(error.failures().iter().all(|failure| matches!(
        failure,
        EvalRunFailure::Recording {
            case_index: Some(0),
            ..
        }
    )));
    let summary = error.partial().unwrap();
    assert_eq!(
        summary.total_cases(),
        1,
        "no case may start after the failure"
    );
    assert_eq!(summary.results()[0].output().copied(), Some(0));
}

#[tokio::test]
async fn experiment_is_resolved_before_source_reads_and_case_roots_keep_independent_traces() {
    use serde_json::json;
    use std::{
        cell::Cell,
        sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        },
    };
    use wiremock::{
        matchers::{header, method, path},
        Mock, ResponseTemplate,
    };
    let (client, server) = recording_client().await;
    let registered = Arc::new(AtomicBool::new(false));
    Mock::given(method("POST")).and(path("/api/experiment/register"))
        .and(header("authorization", "Bearer test-key"))
        .and(|request: &wiremock::Request| !request.headers.contains_key("x-bt-org-name"))
        .respond_with({
            let registered = registered.clone();
            move |_: &wiremock::Request| {
                registered.store(true, Ordering::SeqCst);
                ResponseTemplate::new(200).set_body_json(json!({"project":{"id":"chosen-project","name":"chosen"},"experiment":{"id":"chosen-id","name":"resolved-name"}}))
            }
        }).with_priority(1).expect(1).mount(&server).await;
    struct Source {
        cursor: Cell<usize>,
        registered: Arc<AtomicBool>,
    }
    impl Source {
        async fn next(&mut self) -> anyhow::Result<Option<Case<usize, usize>>> {
            assert!(self.registered.load(Ordering::SeqCst));
            let index = self.cursor.get();
            self.cursor.set(index + 1);
            Ok((index < 2).then(|| {
                Case::builder()
                    .input(index)
                    .id(format!("application-case-{index}"))
                    .xact_id("application-version".into())
                    .metadata(json!({"collision":"case"}).as_object().unwrap().clone())
                    .tags(vec!["shared".into(), "case".into()])
                    .build()
            }))
        }
    }
    let child_client = client.clone();
    let definition = EvalDefinition::new(
        Box::new(task(move |input: &usize, hooks| {
            let child_client = child_client.clone();
            Box::pin(async move {
                // Run metadata belongs to the experiment, not to cases.
                assert!(hooks.get_metadata().unwrap().get("shared").is_none());
                assert_eq!(hooks.get_metadata().unwrap()["collision"], "case");
                let child = child_client
                    .span_builder()
                    .await?
                    .parent_info(hooks.span().unwrap().export()?.to_parent_span_info()?)
                    .name("nested")
                    .build();
                child
                    .log(SpanLog::builder().input(json!(input)).build())
                    .await?;
                child.end().await?;
                hooks.add_tag("task");
                Ok(*input * 2)
            })
        })),
        support::unscored(),
    )
    .unwrap();
    let opts = EvalOpts::builder()
        .name("named-eval".into())
        .source(CaseSource::from_stream(futures::stream::try_unfold(
            Source {
                cursor: Cell::new(0),
                registered,
            },
            |mut source| async move { Ok(source.next().await?.map(|case| (case, source))) },
        )))
        .definition(definition)
        .project_name("chosen".into())
        .experiment_name("requested-name".into())
        .metadata(
            json!({"shared":"run", "collision":"run"})
                .as_object()
                .unwrap()
                .clone(),
        )
        .tags(vec!["run".into(), "shared".into()])
        .quiet(true)
        .build();
    let summary = client.eval(opts).await.unwrap();
    let recording = summary.recording().unwrap();
    assert_eq!(recording.project_id(), "chosen-project");
    assert_eq!(recording.experiment_id(), "chosen-id");
    assert_eq!(recording.experiment_name(), "resolved-name");
    assert_eq!(
        summary.results()[0].tags().unwrap(),
        &["shared", "case", "task"]
    );
    let requests = server.received_requests().await.unwrap();
    assert!(!requests
        .iter()
        .any(|request| request.url.path() == "/api/project/register"));
    let registration: serde_json::Value = serde_json::from_slice(
        &requests
            .iter()
            .find(|request| request.url.path() == "/api/experiment/register")
            .unwrap()
            .body,
    )
    .unwrap();
    assert_eq!(registration["project_name"], "chosen");
    assert_eq!(registration["experiment_name"], "requested-name");
    assert_eq!(registration["metadata"]["collision"], "run");
    assert_eq!(registration["tags"], json!(["run", "shared"]));
    assert!(registration.get("dataset_id").is_none());
    assert!(registration.get("dataset_version").is_none());
    let rows = rows(&requests);
    assert!(rows
        .iter()
        .all(|row| row["experiment_id"] == "chosen-id" && row.get("project_id").is_none()));
    assert!(rows
        .iter()
        .all(|row| row["span_attributes"]["name"] != "eval-named-eval"));
    assert!(rows.iter().all(|row| row.get("origin").is_none()));
    let mut roots = std::collections::HashSet::new();
    for case in summary.results() {
        let id = case.span_id().unwrap().as_str();
        let root = rows
            .iter()
            .find(|row| row["span_id"] == id && row["metrics"]["end"].is_number())
            .unwrap();
        // The case's root span starts its own trace, whose ID differs from the span's.
        let trace = root["root_span_id"].as_str().unwrap();
        assert_ne!(trace, id);
        roots.insert(trace);
        // Task hooks expose the task span, so nested traces attach beneath it.
        let task = rows
            .iter()
            .find(|row| row["span_attributes"]["name"] == "task" && row["root_span_id"] == trace)
            .unwrap();
        assert_eq!(task["span_attributes"]["type"], "task");
        assert_eq!(task["span_parents"][0], id);
        let child = rows
            .iter()
            .find(|row| row["span_attributes"]["name"] == "nested" && row["root_span_id"] == trace)
            .unwrap();
        // A span created beneath another has no type unless one is chosen.
        assert!(child["span_attributes"].get("type").is_none(), "{child:?}");
        assert_eq!(child["span_parents"][0], task["span_id"]);
    }
    assert_eq!(roots.len(), 2);
    // Run metadata and tags stay on the experiment.
    for case in summary.results() {
        let id = case.span_id().unwrap().as_str();
        for row in rows.iter().filter(|row| row["span_id"] == id) {
            assert!(row["metadata"].get("shared").is_none());
            assert!(!row["tags"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|tag| tag == "run"));
        }
    }
    assert_eq!(
        serde_json::to_value(summary.experiment_summary("chosen")).unwrap(),
        json!({
            "projectName": "chosen",
            "experimentName": "resolved-name",
            "projectId": "chosen-project",
            "experimentId": "chosen-id",
            "scores": {},
        })
    );
}

#[tokio::test]
async fn registration_failure_reads_no_cases_and_a_later_run_can_record_normally() {
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };
    use wiremock::{
        matchers::{method, path},
        Mock, ResponseTemplate,
    };
    let (client, server) = recording_client().await;
    Mock::given(method("POST"))
        .and(path("/api/experiment/register"))
        .respond_with(ResponseTemplate::new(403).set_body_string("registration denied"))
        .with_priority(1)
        .up_to_n_times(1)
        .expect(1)
        .mount(&server)
        .await;
    let reads = Arc::new(AtomicUsize::new(0));
    let calls = Arc::new(AtomicUsize::new(0));
    let definition = EvalDefinition::new(
        Box::new(SimpleFnTask::new({
            let calls = calls.clone();
            move |input: &usize| {
                calls.fetch_add(1, Ordering::SeqCst);
                Ok(*input)
            }
        })),
        support::unscored(),
    )
    .unwrap();
    let opts = EvalOpts::builder()
        .name("blocked".into())
        .source(CaseSource::from_results({
            let reads = reads.clone();
            (0..1).map(move |input| {
                reads.fetch_add(1, Ordering::SeqCst);
                Ok(Case::builder().input(input).build())
            })
        }))
        .definition(definition.clone())
        .quiet(true)
        .build();
    let error = client.clone().eval(opts).await.unwrap_err();
    assert!(matches!(
        error.failures(),
        [EvalRunFailure::Recording {
            case_index: None,
            source: BraintrustError::Resource(cause),
            ..
        }] if matches!(cause.as_ref(), BraintrustError::Api { status: 403, .. })
    ));
    assert_eq!(error.partial().as_ref().unwrap().total_cases(), 0);
    assert_eq!(reads.load(Ordering::SeqCst), 0);
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert!(!server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .any(|request| request.url.path() == "/logs3"));
    let opts = EvalOpts::builder()
        .name("later".into())
        .source(vec![Case::builder().input(5).build()].into())
        .definition(definition)
        .quiet(true)
        .build();
    let summary = client.clone().eval(opts).await.unwrap();
    assert_eq!(summary.results()[0].output().copied(), Some(5));
    assert_eq!(summary.recording().unwrap().experiment_id(), "experiment");
    client
        .shutdown(std::time::Duration::from_secs(5))
        .await
        .unwrap();
}

fn rows(requests: &[wiremock::Request]) -> Vec<serde_json::Value> {
    requests
        .iter()
        .filter(|request| request.url.path() == "/logs3")
        .flat_map(|request| {
            serde_json::from_slice::<serde_json::Value>(&request.body).unwrap()["rows"]
                .as_array()
                .unwrap()
                .clone()
        })
        .collect()
}

/// Each span's rows merged in upload order, keyed by span ID.
fn spans(requests: &[wiremock::Request]) -> std::collections::HashMap<String, serde_json::Value> {
    let mut spans = std::collections::HashMap::<String, serde_json::Value>::new();
    for row in rows(requests) {
        let id = row["span_id"].as_str().unwrap().to_owned();
        let merged = spans.entry(id).or_insert_with(|| serde_json::json!({}));
        for (key, value) in row.as_object().unwrap() {
            merged[key] = value.clone();
        }
    }
    spans
}

#[tokio::test]
async fn recorded_scorers_get_their_own_spans_beneath_the_case() {
    use serde_json::json;
    let (client, server) = recording_client().await;
    let judge_client = client.clone();
    let judge = scorer("judge", move |args: ScorerArgs<'_, usize, usize>| {
        let judge_client = judge_client.clone();
        let parent = args.span().map(|span| span.export());
        Box::pin(async move {
            let call = judge_client
                .span_builder()
                .await?
                .parent_info(parent.unwrap()?.to_parent_span_info()?)
                .name("judge-call")
                .build();
            call.end().await?;
            let reason = json!({"reason": "close enough"});
            Ok(vec![
                Score::new("quality", 0.5).with_metadata(reason.as_object().unwrap().clone()),
                Score::skipped("relevance"),
            ])
        })
    });
    let failing = scorer("failing", |_: ScorerArgs<'_, usize, usize>| {
        Box::pin(async { Err::<f64, _>(anyhow::anyhow!("judge unavailable")) })
    });
    let summary = client
        .eval(
            EvalOpts::builder()
                .name("scorer-spans".into())
                .source(vec![Case::builder().input(1).expected(2).build()].into())
                .definition(
                    EvalDefinition::new(
                        Box::new(task(|input: &usize, _hooks| {
                            let output = *input * 2;
                            Box::pin(async move { Ok(output) })
                        })),
                        vec![Box::new(judge), Box::new(failing)],
                    )
                    .unwrap(),
                )
                .quiet(true)
                .build(),
        )
        .await
        .unwrap();
    let case_id = summary.results()[0].span_id().unwrap().to_string();
    let spans = spans(&server.received_requests().await.unwrap());
    let named = |name: &str| {
        spans
            .values()
            .find(|span| span["span_attributes"]["name"] == name)
            .unwrap_or_else(|| panic!("no {name} span in {spans:?}"))
    };
    let root = &spans[&case_id];
    assert_eq!(root["scores"], json!({"quality": 0.5}));
    assert_eq!(
        root["span_attributes"],
        json!({"name": "eval", "type": "eval"})
    );
    assert_eq!(root["expected"], json!(2));
    let task = named("task");
    assert_eq!(task["span_parents"][0], case_id.as_str());
    assert_eq!(
        task["span_attributes"],
        json!({"name": "task", "type": "task"})
    );
    // As in the TypeScript SDK, the expected value is recorded on the case span only.
    assert!(task.get("expected").is_none(), "{task:?}");
    assert_eq!(
        (task["input"].clone(), task["output"].clone()),
        (json!(1), json!(2))
    );
    let judge = named("judge");
    assert_eq!(judge["span_parents"][0], case_id.as_str());
    assert_eq!(judge["span_attributes"]["type"], "score");
    assert_eq!(judge["span_attributes"]["purpose"], "scorer");
    assert_eq!(
        judge["input"],
        json!({"input": 1, "output": 2, "expected": 2})
    );
    assert_eq!(judge["output"], json!({"quality": 0.5, "relevance": null}));
    assert_eq!(judge["metadata"]["quality"]["reason"], "close enough");
    // Only the case span carries scores, so Braintrust aggregates each once.
    assert!(judge.get("scores").is_none(), "{judge:?}");
    assert!(judge["metrics"]["end"].is_number());
    let failing = named("failing");
    assert_eq!(failing["output"], json!({}));
    assert!(failing["error"].to_string().contains("judge unavailable"));
    assert_eq!(named("judge-call")["span_parents"][0], judge["span_id"]);
}

#[tokio::test]
async fn recorded_scorer_spans_start_when_their_scorer_runs() {
    let (client, server) = recording_client().await;
    // The first scorer blocks before yielding, so the second cannot start yet.
    let slow = scorer("slow", |_: ScorerArgs<'_, usize, usize>| {
        std::thread::sleep(std::time::Duration::from_millis(100));
        Box::pin(async { Ok(vec![Score::new("slow", 1.0)]) })
    });
    let quick = scorer("quick", |_: ScorerArgs<'_, usize, usize>| {
        Box::pin(async { Ok(vec![Score::new("quick", 1.0)]) })
    });
    client
        .eval(
            EvalOpts::builder()
                .name("scorer-timing".into())
                .source(vec![Case::builder().input(1).build()].into())
                .definition(
                    EvalDefinition::new(
                        Box::new(task(|input: &usize, _hooks| {
                            let output = *input;
                            Box::pin(async move { Ok(output) })
                        })),
                        vec![Box::new(slow), Box::new(quick)],
                    )
                    .unwrap(),
                )
                .quiet(true)
                .build(),
        )
        .await
        .unwrap();
    let spans = spans(&server.received_requests().await.unwrap());
    let start = |name: &str| {
        spans
            .values()
            .find(|span| span["span_attributes"]["name"] == name)
            .and_then(|span| span["metrics"]["start"].as_f64())
            .unwrap_or_else(|| panic!("no {name} start in {spans:?}"))
    };
    assert!(
        start("quick") - start("slow") >= 0.09,
        "quick started {} after slow",
        start("quick") - start("slow")
    );
}
