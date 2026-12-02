mod support;
use support::MockServer;
#[path = "support/eval_server.rs"]
mod eval_server;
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
                        vec![],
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
        Box::new(SyncFnScorer::new("broken", |_| {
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
    assert!(rows
        .iter()
        .any(|row| row["span_id"].as_str() == case.span_id() && row["metrics"]["end"].is_number()));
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
        .definition(EvalDefinition::new(Box::new(callback), vec![]).unwrap())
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
