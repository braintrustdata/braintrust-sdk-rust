//! Scoring closures return numbers, optional numbers or named scores.
#[allow(dead_code)]
mod support;

use braintrust_sdk_rust::eval::*;

type Args<'a> = ScorerArgs<'a, usize, usize>;

async fn scores_for(scorers: Vec<Box<dyn Scorer<usize, usize>>>) -> EvalResult<usize, usize> {
    support::use_dedicated_runtime();
    let definition = EvalDefinition::new(
        Box::new(task(|_: &usize, _| Box::pin(async { Ok(1) }))),
        scorers,
    )
    .unwrap();
    let summary = run(EvalOpts::builder()
        .name("score-returns".into())
        .definition(definition)
        .source(vec![Case::builder().input(0).build()].into())
        .quiet(true)
        .build())
    .await
    .unwrap();
    summary.into_results().remove(0)
}

fn named(result: &EvalResult<usize, usize>) -> Vec<(&str, Option<f64>)> {
    result
        .scores()
        .iter()
        .map(|score| (score.name(), score.score()))
        .collect()
}

#[tokio::test]
async fn async_closures_infer_their_return_types() {
    let result = scores_for(vec![
        Box::new(scorer("number", |_args| Box::pin(async { Ok(0.5) }))),
        Box::new(scorer("some", |_args| Box::pin(async { Ok(Some(1.0)) }))),
        Box::new(scorer("none", |_args| Box::pin(async { Ok(None::<f64>) }))),
        Box::new(scorer("score", |_args| {
            Box::pin(async { Ok(Score::new("renamed", 0.25)) })
        })),
        Box::new(scorer("missing", |_args| {
            Box::pin(async { Ok(None::<Score>) })
        })),
        Box::new(scorer("array", |_args| {
            Box::pin(async { Ok([Score::new("a", 0.0), Score::skipped("b")]) })
        })),
        Box::new(scorer("list", |args: Args<'_>| {
            let output = *args.output() as f64;
            Box::pin(async move { Ok(vec![Score::new("output", output)]) })
        })),
        Box::new(scorer("empty", |_args| {
            Box::pin(async { Ok(Scores::new()) })
        })),
    ])
    .await;
    assert!(result.errors().is_empty(), "{:?}", result.errors());
    assert_eq!(
        named(&result),
        [
            ("number", Some(0.5)),
            ("some", Some(1.0)),
            ("renamed", Some(0.25)),
            ("a", Some(0.0)),
            ("b", None),
            ("output", Some(1.0)),
        ]
    );
}

#[tokio::test]
async fn sync_closures_infer_their_return_types() {
    let result = scores_for(vec![
        Box::new(SyncFnScorer::new("number", |_| Ok(0.5))),
        Box::new(SyncFnScorer::new("optional", |args: Args<'_>| {
            Ok(args.expected().map(|_| 1.0))
        })),
        Box::new(SyncFnScorer::new("score", |_| {
            Ok(Score::new("renamed", 1.0))
        })),
        Box::new(SyncFnScorer::new("list", |_| {
            Ok(vec![Score::skipped("later")])
        })),
    ])
    .await;
    assert!(result.errors().is_empty(), "{:?}", result.errors());
    assert_eq!(
        named(&result),
        [
            ("number", Some(0.5)),
            ("renamed", Some(1.0)),
            ("later", None),
        ]
    );
}

#[tokio::test]
async fn converted_values_are_still_validated_and_errors_still_propagate() {
    let result = scores_for(vec![
        Box::new(scorer("ok", |_args| Box::pin(async { Ok(1.0) }))),
        Box::new(scorer("overflow", |_args| Box::pin(async { Ok(2.0) }))),
        Box::new(SyncFnScorer::new("nan", |_| Ok(Some(f64::NAN)))),
        // The bare number above was named "ok", so this score collides with it.
        Box::new(SyncFnScorer::new("again", |_| Ok(Score::new("ok", 0.0)))),
        Box::new(SyncFnScorer::new("failed", |_| -> anyhow::Result<f64> {
            anyhow::bail!("judge unavailable")
        })),
    ])
    .await;
    assert_eq!(named(&result), [("ok", Some(1.0))]);
    let failures: Vec<_> = result
        .errors()
        .iter()
        .map(|error| match error {
            CaseError::Scorer { name, source, .. } => match source.downcast_ref::<InvalidScore>() {
                Some(InvalidScore::OutOfRange { name: score, .. }) => {
                    format!("{name}: {score} out of range")
                }
                Some(InvalidScore::Duplicate { name: score, .. }) => {
                    format!("{name}: {score} duplicated")
                }
                _ => format!("{name}: {source}"),
            },
            other => other.to_string(),
        })
        .collect();
    assert_eq!(
        failures,
        [
            "overflow: overflow out of range",
            "nan: nan out of range",
            "again: ok duplicated",
            "failed: judge unavailable",
        ]
    );
}
