//! Representative downstream implementations of the evaluation extension points.
//!
//! These compile against the public API the way applications use it, so a
//! change that would force existing tasks, scorers or reporters to be rewritten
//! fails here.
// This binary uses only the process-wide runtime fixture.
#[allow(dead_code)]
mod support;

use braintrust_sdk_rust::eval::*;
use serde_json::{json, Map, Value};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc, Mutex,
};

/// A task that implements only the required method and uses its hooks.
struct Classify;
#[async_trait::async_trait]
impl Task<String, String> for Classify {
    async fn run(
        &self,
        input: &String,
        hooks: &TaskHooks<'_, String, String>,
    ) -> anyhow::Result<String> {
        // Local runs have no span; recorded runs pass the task's span.
        assert!(hooks.span().is_none());
        hooks.add_metadata("length", json!(input.len()));
        hooks.add_tag("classified");
        Ok(if input.contains('!') { "loud" } else { "calm" }.to_owned())
    }
}

/// A scorer that reads the case context and explains or skips its scores.
struct Judge;
#[async_trait::async_trait]
impl Scorer<String, String> for Judge {
    fn name(&self) -> &str {
        "judge"
    }
    async fn score(&self, args: ScorerArgs<'_, String, String>) -> anyhow::Result<Scores> {
        assert!(args.span().is_none());
        let length = args
            .metadata()
            .and_then(|metadata| metadata.get("length"))
            .cloned();
        let Some(expected) = args.expected() else {
            return Ok(vec![Score::skipped("agreement")]);
        };
        let mut reason = Map::new();
        reason.insert("length".into(), length.unwrap_or(Value::Null));
        Ok(vec![Score::new(
            "agreement",
            if expected == args.output() { 1.0 } else { 0.0 },
        )
        .with_metadata(reason)])
    }
}

/// A reporter that overrides only the hooks it needs.
#[derive(Clone, Default)]
struct Collect(Arc<Mutex<Vec<String>>>);
impl EvalReporter<String, String> for Collect {
    fn case_finished(
        &mut self,
        index: usize,
        result: &EvalResult<String, String>,
    ) -> Result<(), ReportError> {
        let scores: Vec<_> = result
            .scores()
            .iter()
            .map(|score| match score.score() {
                Some(value) => format!("{}={value}", score.name()),
                None => format!("{}=skipped", score.name()),
            })
            .collect();
        self.0
            .lock()
            .unwrap()
            .push(format!("{index}: {}", scores.join(",")));
        Ok(())
    }
}

fn describe(error: &CaseError) -> String {
    // Errors are non-exhaustive: match known cases and keep a fallback.
    match error {
        CaseError::Task { source, .. } => format!("task: {source}"),
        CaseError::Scorer { name, source, .. } => match source.downcast_ref::<InvalidScore>() {
            Some(InvalidScore::OutOfRange { name, .. }) => format!("{name} out of range"),
            Some(_) => format!("{name} rejected"),
            None => format!("{name}: {source}"),
        },
        other => other.to_string(),
    }
}

#[tokio::test]
async fn downstream_tasks_scorers_and_reporters_run_through_the_public_api() {
    support::use_dedicated_runtime();
    let reporter = Collect::default();
    let cases = vec![
        Case::builder()
            .input("hello!".to_owned())
            .expected("loud".to_owned())
            .build(),
        Case::builder().input("hello".to_owned()).build(),
    ];
    let out_of_range = scorer("strict", |_args: ScorerArgs<'_, String, String>| {
        Box::pin(async { Ok(vec![Score::new("overflow", 2.0)]) })
    });
    let definition = EvalDefinition::new(
        Box::new(Classify),
        vec![Box::new(Judge), Box::new(out_of_range)],
    )
    .unwrap();
    let summary = run(EvalOpts::builder()
        .name("extension-points".into())
        .source(cases.into())
        .definition(definition)
        .build()
        .with_reporter(reporter.clone()))
    .await
    .unwrap();

    assert_eq!(
        *reporter.0.lock().unwrap(),
        ["0: agreement=1", "1: agreement=skipped"]
    );
    let first = &summary.results()[0];
    assert_eq!(first.metadata().unwrap()["length"], 6);
    assert_eq!(first.scores()[0].metadata().unwrap()["length"], 6);
    assert_eq!(
        first.errors().iter().map(describe).collect::<Vec<_>>(),
        ["overflow out of range"]
    );
    // Skipped scores do not count toward statistics.
    let stats = &summary.score_stats()[0];
    assert_eq!(
        (stats.name(), stats.count(), stats.mean()),
        ("agreement", 1, 1.0)
    );
}

#[tokio::test]
async fn dropping_a_run_completion_does_not_cancel_the_run() {
    support::use_dedicated_runtime();
    let calls = Arc::new(AtomicUsize::new(0));
    let (finished, done) = tokio::sync::oneshot::channel();
    let finished = Arc::new(Mutex::new(Some(finished)));
    let counted = calls.clone();
    let definition = EvalDefinition::new(
        Box::new(task(move |input: &usize, _hooks| {
            let counted = counted.clone();
            let finished = finished.clone();
            let input = *input;
            Box::pin(async move {
                if counted.fetch_add(1, Ordering::SeqCst) == 2 {
                    if let Some(finished) = finished.lock().unwrap().take() {
                        let _ = finished.send(());
                    }
                }
                Ok(input)
            })
        })),
        support::unscored(),
    )
    .unwrap();
    drop(run(EvalOpts::builder()
        .name("unobserved".into())
        .source(
            (0..3)
                .map(|input| Case::builder().input(input).build())
                .collect::<Vec<_>>()
                .into(),
        )
        .definition(definition)
        .quiet(true)
        .build()));
    tokio::time::timeout(std::time::Duration::from_secs(5), done)
        .await
        .expect("the dropped run still computed every case")
        .unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 3);
}
