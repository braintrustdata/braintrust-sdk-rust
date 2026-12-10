//! Expected values typed independently of the task's output.
#[path = "support/eval_server.rs"]
mod eval_server;
mod support;

use braintrust_sdk_rust::{eval::*, BraintrustClient};
use serde::Serialize;
use serde_json::{json, Value};
use std::io::{self, Write};
use std::sync::{Arc, Mutex};

/// A structured answer compared with a plain string label. It has no
/// equality, cloning or conversion to or from the label type.
#[derive(Debug, Serialize)]
struct Answer {
    label: String,
    confidence: f64,
}

fn classify(text: &str) -> Answer {
    let label = if text.ends_with('?') {
        "question"
    } else {
        "statement"
    };
    Answer {
        label: label.into(),
        confidence: 0.75,
    }
}

fn label(args: ScorerArgs<'_, String, Answer, String>) -> anyhow::Result<Scores> {
    Ok(vec![match args.expected() {
        Some(expected) if *expected == args.output().label => Score::new("label", 1.0),
        Some(_) => Score::new("label", 0.0),
        None => Score::skipped("label"),
    }])
}

/// A task that reads the typed label from its hooks, and blocking and async
/// scorers that compare it with the structured answer.
fn definition() -> EvalDefinition<String, Answer, String> {
    EvalDefinition::with_expected(
        Box::new(task(
            |text: &String, hooks: &TaskHooks<'_, String, Answer, String>| {
                hooks.add_metadata("expected_label", json!(hooks.expected()));
                let answer = classify(text);
                Box::pin(async move { Ok(answer) })
            },
        )),
        vec![
            Box::new(SyncFnScorer::new("label", label)),
            Box::new(scorer(
                "confidence",
                |args: ScorerArgs<'_, String, Answer, String>| {
                    let confidence = args.output().confidence;
                    Box::pin(async move { Ok(vec![Score::new("confidence", confidence)]) })
                },
            )),
        ],
    )
    .unwrap()
}

fn cases() -> CaseSource<String, String> {
    vec![
        Case::builder()
            .input("Is it raining?".to_string())
            .expected("question".to_string())
            .build(),
        Case::builder()
            .input("It is raining.".to_string())
            .expected("question".to_string())
            .build(),
        Case::builder().input("Hello.".to_string()).build(),
    ]
    .into()
}

#[derive(Clone, Default)]
struct Buffer(Arc<Mutex<Vec<u8>>>);
impl Write for Buffer {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Case index, expected label and produced label, in completion order.
type Observed = Arc<Mutex<Vec<(usize, Option<String>, String)>>>;

/// A reporter written for the three distinct types.
struct Labels(Observed);
impl EvalReporter<String, Answer, String> for Labels {
    fn case_finished(
        &mut self,
        index: usize,
        result: &EvalResult<String, Answer, String>,
    ) -> Result<(), ReportError> {
        let output = result.output().map(|answer| answer.label.clone());
        self.0
            .lock()
            .unwrap()
            .push((index, result.expected().cloned(), output.unwrap()));
        Ok(())
    }
}

#[test]
fn local_run_carries_a_label_type_through_hooks_scorers_results_and_reporters() {
    support::use_dedicated_runtime();
    let definition = definition();
    let observed = Arc::new(Mutex::new(Vec::new()));
    let summary = futures::executor::block_on(run(EvalOpts::builder()
        .name("labels".into())
        .source(cases())
        .definition(definition.clone())
        .max_concurrency(1)
        .build()
        .with_reporter(Labels(observed.clone()))))
    .unwrap();

    let results = summary.results();
    let expected: Vec<Option<&String>> = results.iter().map(EvalResult::expected).collect();
    assert_eq!(
        expected,
        [
            Some(&"question".to_string()),
            Some(&"question".to_string()),
            None
        ]
    );
    let labels: Vec<&str> = results
        .iter()
        .map(|result| result.output().unwrap().label.as_str())
        .collect();
    assert_eq!(labels, ["question", "statement", "statement"]);
    let scores: Vec<Vec<(&str, Option<f64>)>> = results
        .iter()
        .map(|result| {
            result
                .scores()
                .iter()
                .map(|score| (score.name(), score.score()))
                .collect()
        })
        .collect();
    assert_eq!(
        scores,
        [
            vec![("label", Some(1.0)), ("confidence", Some(0.75))],
            vec![("label", Some(0.0)), ("confidence", Some(0.75))],
            vec![("label", None), ("confidence", Some(0.75))],
        ]
    );
    // The task saw the same typed label through its hooks.
    assert_eq!(results[0].metadata().unwrap()["expected_label"], "question");
    assert_eq!(
        results[2].metadata().unwrap()["expected_label"],
        Value::Null
    );
    assert_eq!(
        *observed.lock().unwrap(),
        [
            (0, Some("question".into()), "question".into()),
            (1, Some("question".into()), "statement".into()),
            (2, None, "statement".into()),
        ]
    );

    // The JSONL summary serializes the label and the answer as their own types.
    let output = Buffer::default();
    futures::executor::block_on(run(EvalOpts::builder()
        .name("labels".into())
        .source(cases())
        .definition(definition)
        .build()
        .with_reporter(JsonlReporter::new(output.clone()))))
    .unwrap();
    let summary: Value = serde_json::from_slice(&output.0.lock().unwrap()).unwrap();
    let first = &summary["results"][0];
    assert_eq!(first["expected"], "question");
    assert_eq!(
        first["output"],
        json!({"label": "question", "confidence": 0.75})
    );
    assert!(summary["results"][2].get("expected").is_none());
}

#[tokio::test]
async fn recorded_run_logs_the_label_and_the_structured_output_separately() {
    let server = support::MockServer::start().await;
    eval_server::mount(&server, true).await;
    let client = BraintrustClient::builder()
        .app_url(server.uri())
        .api_url(server.uri())
        .default_project("project")
        .blocking_login(true)
        .api_key("test-key")
        .build()
        .await
        .unwrap();
    let summary = client
        .eval(
            EvalOpts::builder()
                .name("labels".into())
                .source(cases())
                .definition(definition())
                .quiet(true)
                .build(),
        )
        .await
        .unwrap();
    let spans = spans(&server.received_requests().await.unwrap());
    let case = &spans[summary.results()[0].span_id().unwrap().as_str()];
    assert_eq!(case["expected"], "question");
    assert_eq!(
        case["output"],
        json!({"label": "question", "confidence": 0.75})
    );
    assert_eq!(case["scores"], json!({"label": 1.0, "confidence": 0.75}));
    assert_eq!(case["metadata"]["expected_label"], "question");
    let unlabeled = &spans[summary.results()[2].span_id().unwrap().as_str()];
    assert!(unlabeled.get("expected").is_none(), "{unlabeled:?}");
    // A skipped label is not recorded as a score.
    assert_eq!(unlabeled["scores"], json!({"confidence": 0.75}));
}

/// Each span's rows merged in upload order, keyed by span ID.
fn spans(requests: &[wiremock::Request]) -> std::collections::HashMap<String, Value> {
    let mut spans = std::collections::HashMap::<String, Value>::new();
    for request in requests.iter().filter(|r| r.url.path() == "/logs3") {
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        for row in body["rows"].as_array().unwrap() {
            let id = row["span_id"].as_str().unwrap().to_owned();
            let merged = spans.entry(id).or_insert_with(|| json!({}));
            for (key, value) in row.as_object().unwrap() {
                merged[key] = value.clone();
            }
        }
    }
    spans
}

#[test]
fn exact_match_compares_an_expected_type_that_implements_partial_eq_with_the_output() {
    support::use_dedicated_runtime();
    // Loosely typed references, such as JSON values from a dataset, can be
    // compared with typed output without converting either side.
    let definition = EvalDefinition::with_expected(
        Box::new(SimpleFnTask::new(|input: &String| Ok(input.to_uppercase()))),
        vec![Box::new(ExactMatch::new())],
    )
    .unwrap();
    let cases: Vec<Case<String, Value>> = vec![
        Case::builder()
            .input("yes".into())
            .expected(json!("YES"))
            .build(),
        Case::builder()
            .input("no".into())
            .expected(json!(0))
            .build(),
    ];
    let summary = futures::executor::block_on(run(EvalOpts::builder()
        .name("json-reference".into())
        .source(cases.into())
        .definition(definition)
        .quiet(true)
        .build()))
    .unwrap();
    let scores: Vec<Option<f64>> = summary
        .results()
        .iter()
        .map(|result| result.scores()[0].score())
        .collect();
    assert_eq!(scores, [Some(1.0), Some(0.0)]);
}

#[tokio::test]
async fn direct_task_calls_infer_the_expected_type() {
    // Without an expected value, the expected type defaults to the output.
    let upper = SimpleFnTask::new(|text: &String| Ok(text.to_uppercase()));
    let hooks = TaskHooks::local(None);
    assert_eq!(upper.run(&"hi".to_owned(), &hooks).await.unwrap(), "HI");

    // An expected value of another type is named by its constructor.
    let check = task(
        |text: &String, hooks: &TaskHooks<'_, String, Answer, String>| {
            let matched = hooks.expected().map(|label| *label == classify(text).label);
            Box::pin(async move {
                Ok(Answer {
                    label: format!("{matched:?}"),
                    confidence: 1.0,
                })
            })
        },
    );
    let label = "question".to_owned();
    let hooks = TaskHooks::local_with_expected(Some(&label));
    let answer = check.run(&"why?".to_owned(), &hooks).await.unwrap();
    assert_eq!(answer.label, "Some(true)");
}
