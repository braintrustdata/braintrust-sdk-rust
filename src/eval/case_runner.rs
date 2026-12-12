//! One case's computation, independent of recording and reporting.
use super::executor::{CaseRecording, ScorerOutcome};
use super::{
    Case, CaseError, EvalDefinition, EvalResult, InvalidScore, Score, ScorerArgs, TaskHooks,
};
use futures::{stream::FuturesOrdered, StreamExt};
use std::sync::Arc;

pub(crate) struct CaseRunner;
impl CaseRunner {
    /// Compute one case. With a recording, the task and each scorer get their own
    /// span beneath the case span, and tasks see the task span in their hooks.
    pub async fn run<I, O, E>(
        case: Case<I, E>,
        definition: &EvalDefinition<I, O, E>,
        recording: Option<&dyn CaseRecording<I, O, E>>,
    ) -> EvalResult<I, O, E>
    where
        I: Send + Sync + 'static,
        O: Send + Sync + 'static,
        E: Send + Sync + 'static,
    {
        let case = Arc::new(case);
        let task_span = recording.and_then(|recording| recording.start_task());
        let span = task_span
            .as_ref()
            .or_else(|| recording.and_then(|recording| recording.span()));
        let hooks = TaskHooks::for_case(
            span,
            case.expected.as_ref(),
            case.metadata.clone(),
            case.tags.clone(),
        );
        let task = definition.task();
        let computed = if task.is_blocking() {
            let case = case.clone();
            let state = hooks.rebind(None, None);
            let span = span.cloned();
            super::blocking::invoke(move || {
                let hooks = state.rebind(span.as_ref(), case.expected.as_ref());
                task.run_blocking(&case.input, &hooks)
            })
            .await
        } else {
            super::blocking::invoke_async(|| task.run(&case.input, &hooks)).await
        };
        if let (Some(recording), Some(span)) = (recording, &task_span) {
            recording.finish_task(span, computed.as_ref());
        }
        let mut errors = Vec::new();
        let output = match computed {
            Ok(output) => Some(Arc::new(output)),
            Err(source) => {
                errors.push(CaseError::Task { source });
                None
            }
        };
        // Scorers and the result share one view of the case's metadata: the
        // source metadata plus any task hook changes, captured once the task
        // has finished and can no longer modify it.
        let metadata = Arc::new(hooks.get_metadata().filter(|metadata| !metadata.is_empty()));
        let tags = hooks.get_tags();
        drop(hooks);
        let mut scores = Vec::new();
        if let Some(output) = &output {
            let mut pending = FuturesOrdered::new();
            for (name, scorer) in definition.scorers() {
                let case = case.clone();
                let output = output.clone();
                let metadata = metadata.clone();
                let scorer = scorer.clone();
                pending.push_back(async move {
                    // Start the span when this scorer is first polled, so work
                    // in earlier scorers does not count toward its duration.
                    let span = recording.and_then(|recording| recording.start_scorer(name));
                    let name = name.clone();
                    let result = if scorer.is_blocking() {
                        let span = span.clone();
                        super::blocking::invoke(move || {
                            scorer.score_blocking(ScorerArgs {
                                input: &case.input,
                                output: &output,
                                expected: case.expected.as_ref(),
                                metadata: metadata.as_ref().as_ref(),
                                span: span.as_ref(),
                            })
                        })
                        .await
                    } else {
                        super::blocking::invoke_async(|| {
                            scorer.score(ScorerArgs {
                                input: &case.input,
                                output: &output,
                                expected: case.expected.as_ref(),
                                metadata: metadata.as_ref().as_ref(),
                                span: span.as_ref(),
                            })
                        })
                        .await
                    };
                    (name, result, span, crate::span::epoch_secs())
                });
            }
            // Scorers finish in any order but are collected in definition order,
            // so the first scorer to produce a name keeps it deterministically.
            let mut names = std::collections::HashSet::new();
            while let Some((name, result, span, end_time)) = pending.next().await {
                let accepted = scores.len();
                let mut failed = Vec::new();
                match result {
                    Ok(values) => {
                        for score in values {
                            match validate(&score, &names) {
                                Ok(()) => {
                                    names.insert(score.name.clone());
                                    scores.push(score);
                                }
                                Err(invalid) => failed.push(CaseError::Scorer {
                                    name: name.clone(),
                                    source: invalid.into(),
                                }),
                            }
                        }
                    }
                    Err(source) => failed.push(CaseError::Scorer { name, source }),
                }
                if let (Some(recording), Some(span)) = (recording, &span) {
                    recording.finish_scorer(
                        span,
                        ScorerOutcome {
                            scores: &scores[accepted..],
                            errors: &failed,
                            end_time,
                        },
                    );
                }
                errors.extend(failed);
            }
        }
        // All owned invocations have joined. Borrowed callback arguments cannot
        // escape, so no input/output clones are required to return ownership.
        let case =
            Arc::try_unwrap(case).unwrap_or_else(|_| unreachable!("case invocations joined"));
        let output = output.map(|output| {
            Arc::try_unwrap(output).unwrap_or_else(|_| unreachable!("scorers joined"))
        });
        let metadata = Arc::try_unwrap(metadata).unwrap_or_else(|_| unreachable!("scorers joined"));
        EvalResult {
            input: case.input,
            output,
            expected: case.expected,
            scores,
            metadata,
            tags,
            errors,
            case_id: case.id,
            xact_id: case.xact_id,
            created: case.created,
            span_id: None,
        }
    }
}

/// Check one emitted score before any reporter, statistic or recording sees it.
fn validate(
    score: &Score,
    produced: &std::collections::HashSet<String>,
) -> Result<(), InvalidScore> {
    if score.name.trim().is_empty() {
        return Err(InvalidScore::BlankName);
    }
    if let Some(value) = score.score {
        if !(0.0..=1.0).contains(&value) {
            return Err(InvalidScore::OutOfRange {
                name: score.name.clone(),
                value,
            });
        }
    }
    if produced.contains(&score.name) {
        return Err(InvalidScore::Duplicate {
            name: score.name.clone(),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::eval::{Score, Scorer, Scores, Task};
    use async_trait::async_trait;
    use serde_json::json;
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };

    #[derive(Debug, thiserror::Error)]
    #[error("application failure")]
    struct ApplicationFailure;

    // These intentionally implement neither Clone, serialization nor equality.
    struct Input(usize);
    struct Output(usize);
    struct LocalTask;
    #[async_trait]
    impl Task<Input, Output> for LocalTask {
        async fn run(
            &self,
            input: &Input,
            hooks: &TaskHooks<'_, Input, Output>,
        ) -> anyhow::Result<Output> {
            assert!(hooks.span.is_none());
            assert_eq!(hooks.expected.unwrap().0, 6);
            hooks.add_metadata("task", json!(true));
            hooks.add_tag("task");
            hooks.add_tag("source");
            Ok(Output(input.0 * 2))
        }
    }

    #[test]
    fn local_computation_owns_nonserializable_values_and_preserves_case_context() {
        let case = Case {
            input: Input(3),
            expected: Some(Output(6)),
            metadata: Some(serde_json::from_value(json!({"source":true})).unwrap()),
            tags: Some(vec!["source".into()]),
            id: Some("case".into()),
            xact_id: Some("version".into()),
            created: Some("timestamp".into()),
        };
        let result = futures::executor::block_on(CaseRunner::run(
            case,
            &EvalDefinition::new(Box::new(LocalTask), vec![]).unwrap(),
            None,
        ));
        assert_eq!(result.output.unwrap().0, 6);
        assert_eq!(result.case_id.as_deref(), Some("case"));
        assert_eq!(result.xact_id.as_deref(), Some("version"));
        assert_eq!(result.created.as_deref(), Some("timestamp"));
        assert_eq!(
            result.metadata.unwrap(),
            serde_json::from_value::<serde_json::Map<String, serde_json::Value>>(
                json!({"source":true,"task":true})
            )
            .unwrap()
        );
        assert_eq!(result.tags.unwrap(), vec!["source", "task"]);
        assert!(result.errors.is_empty());
        assert!(result.span_id.is_none());
    }

    struct FailTask;
    #[async_trait]
    impl Task<usize, usize> for FailTask {
        async fn run(
            &self,
            _: &usize,
            hooks: &TaskHooks<'_, usize, usize>,
        ) -> anyhow::Result<usize> {
            hooks.add_metadata("failed", json!(true));
            hooks.add_tag("failed");
            Err(ApplicationFailure.into())
        }
    }
    struct ProbeScorer(Arc<AtomicBool>);
    #[async_trait]
    impl Scorer<usize, usize> for ProbeScorer {
        fn name(&self) -> &str {
            "probe"
        }
        async fn score(&self, _: ScorerArgs<'_, usize, usize>) -> anyhow::Result<Scores> {
            self.0.store(true, Ordering::SeqCst);
            Ok(vec![])
        }
    }
    #[tokio::test]
    async fn task_failure_skips_scorers_and_keeps_cause_and_hook_changes() {
        let called = Arc::new(AtomicBool::new(false));
        let scorers: Vec<Box<dyn Scorer<usize, usize>>> =
            vec![Box::new(ProbeScorer(called.clone()))];
        let result = CaseRunner::run(
            Case {
                input: 1,
                ..Default::default()
            },
            &EvalDefinition::new(Box::new(FailTask), scorers).unwrap(),
            None,
        )
        .await;
        assert!(result.output.is_none());
        assert!(!called.load(Ordering::SeqCst));
        assert_eq!(result.metadata.unwrap()["failed"], true);
        assert_eq!(result.tags.unwrap(), ["failed"]);
        let [CaseError::Task { source }] = result.errors.as_slice() else {
            panic!("task failure must retain its stage")
        };
        assert!(source.downcast_ref::<ApplicationFailure>().is_some());
        assert_eq!(
            serde_json::to_value(&result.errors).unwrap(),
            json!([{"stage":"task","message":"application failure"}])
        );
    }

    struct ParallelScorer {
        name: &'static str,
        gate: Arc<tokio::sync::Barrier>,
        fail: bool,
    }
    #[async_trait]
    impl Scorer<usize, usize> for ParallelScorer {
        fn name(&self) -> &str {
            self.name
        }
        async fn score(&self, _: ScorerArgs<'_, usize, usize>) -> anyhow::Result<Scores> {
            self.gate.wait().await;
            if self.fail {
                return Err(ApplicationFailure.into());
            }
            Ok(vec![Score::new(self.name, 0.75)])
        }
    }
    #[tokio::test]
    async fn scorer_failures_are_named_without_discarding_other_scores_or_stopping_parallel_work() {
        let gate = Arc::new(tokio::sync::Barrier::new(2));
        let scorers: Vec<Box<dyn Scorer<usize, usize>>> = vec![
            Box::new(ParallelScorer {
                name: "bad",
                gate: gate.clone(),
                fail: true,
            }),
            Box::new(ParallelScorer {
                name: "good",
                gate,
                fail: false,
            }),
        ];
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            CaseRunner::run(
                Case {
                    input: 1,
                    ..Default::default()
                },
                &EvalDefinition::new(
                    Box::new(crate::eval::task(|input: &usize, _hooks| {
                        Box::pin(async move { Ok(*input) })
                    })),
                    scorers,
                )
                .unwrap(),
                None,
            ),
        )
        .await
        .unwrap();
        assert_eq!(result.output, Some(1));
        assert_eq!(result.scores[0].name, "good");
        let [CaseError::Scorer { name, source }] = result.errors.as_slice() else {
            panic!("expected named scorer failure")
        };
        assert_eq!(name, "bad");
        assert!(source.downcast_ref::<ApplicationFailure>().is_some());
        assert_eq!(
            serde_json::to_value(&result.errors).unwrap(),
            json!([{"stage":"scorer","name":"bad","message":"application failure"}])
        );
        let stats = crate::eval::EvalSummary::compute_stats(&[result]);
        assert_eq!(stats[0].name, "good");
        assert_eq!(stats[0].mean, 0.75);
    }

    fn task_metadata_scorer(args: ScorerArgs<'_, usize, usize>) -> anyhow::Result<Scores> {
        let metadata = args.metadata.expect("scorers see task metadata");
        assert_eq!(metadata["source"], true);
        assert_eq!(metadata["task"], true);
        Ok(vec![])
    }
    #[tokio::test]
    async fn async_and_blocking_scorers_see_metadata_added_by_the_task() {
        let scorers: Vec<Box<dyn Scorer<usize, usize>>> = vec![
            Box::new(crate::eval::scorer(
                "async",
                |args: ScorerArgs<'_, usize, usize>| {
                    let checked = task_metadata_scorer(args);
                    Box::pin(async move { checked })
                },
            )),
            Box::new(crate::eval::SyncFnScorer::new(
                "blocking",
                task_metadata_scorer,
            )),
        ];
        let result = CaseRunner::run(
            Case {
                input: 1,
                metadata: Some(serde_json::from_value(json!({"source":true})).unwrap()),
                ..Default::default()
            },
            &EvalDefinition::new(
                Box::new(crate::eval::task(|input: &usize, hooks| {
                    hooks.add_metadata("task", json!(true));
                    let output = *input;
                    Box::pin(async move { Ok(output) })
                })),
                scorers,
            )
            .unwrap(),
            None,
        )
        .await;
        assert!(result.errors.is_empty(), "{:?}", result.errors);
        assert_eq!(
            result.metadata.unwrap(),
            serde_json::from_value::<serde_json::Map<String, serde_json::Value>>(
                json!({"source":true,"task":true})
            )
            .unwrap()
        );
    }

    struct Emits {
        name: &'static str,
        delay_ms: u64,
        scores: Vec<Score>,
    }
    #[async_trait]
    impl Scorer<usize, usize> for Emits {
        fn name(&self) -> &str {
            self.name
        }
        async fn score(&self, _: ScorerArgs<'_, usize, usize>) -> anyhow::Result<Scores> {
            tokio::time::sleep(std::time::Duration::from_millis(self.delay_ms)).await;
            Ok(self.scores.clone())
        }
    }
    async fn run_scorers(scorers: Vec<Emits>) -> EvalResult<usize, usize> {
        let scorers = scorers
            .into_iter()
            .map(|scorer| Box::new(scorer) as Box<dyn Scorer<usize, usize>>)
            .collect();
        CaseRunner::run(
            Case {
                input: 1,
                ..Default::default()
            },
            &EvalDefinition::new(
                Box::new(crate::eval::task(|input: &usize, _hooks| {
                    let output = *input;
                    Box::pin(async move { Ok(output) })
                })),
                scorers,
            )
            .unwrap(),
            None,
        )
        .await
    }
    fn rejected(result: &EvalResult<usize, usize>) -> Vec<(String, InvalidScore)> {
        result
            .errors
            .iter()
            .map(|error| match error {
                CaseError::Scorer { name, source } => (
                    name.clone(),
                    source.downcast_ref::<InvalidScore>().unwrap().clone(),
                ),
                other => panic!("unexpected error {other:?}"),
            })
            .collect()
    }

    #[tokio::test]
    async fn duplicate_score_names_keep_the_first_value_in_scorer_order() {
        let result = run_scorers(vec![
            Emits {
                name: "first",
                delay_ms: 50,
                scores: vec![Score::new("shared", 0.25), Score::new("shared", 0.5)],
            },
            // Finishes first, but was defined later.
            Emits {
                name: "second",
                delay_ms: 0,
                scores: vec![Score::new("shared", 0.75), Score::new("own", 1.0)],
            },
        ])
        .await;
        let kept: Vec<_> = result
            .scores
            .iter()
            .map(|score| (score.name(), score.score()))
            .collect();
        assert_eq!(kept, [("shared", Some(0.25)), ("own", Some(1.0))]);
        let duplicate = InvalidScore::Duplicate {
            name: "shared".into(),
        };
        assert_eq!(
            rejected(&result),
            [
                ("first".to_owned(), duplicate.clone()),
                ("second".to_owned(), duplicate),
            ]
        );
        // Statistics see exactly the values the result reports.
        let stats = crate::eval::EvalSummary::compute_stats(&[result]);
        assert_eq!(stats[0].name, "shared");
        assert_eq!((stats[0].mean, stats[0].count), (0.25, 1));
    }

    #[tokio::test]
    async fn invalid_score_values_fail_their_scorer_and_keep_valid_scores() {
        let result = run_scorers(vec![Emits {
            name: "mixed",
            delay_ms: 0,
            scores: vec![
                Score::new("too_high", 2.0),
                Score::new("negative", -0.1),
                Score::new("not_a_number", f64::NAN),
                Score::new("infinite", f64::INFINITY),
                Score::new(" ", 0.5),
                Score::new("valid", 1.0),
                Score::skipped("skipped"),
            ],
        }])
        .await;
        let kept: Vec<_> = result.scores.iter().map(Score::name).collect();
        assert_eq!(kept, ["valid", "skipped"]);
        let reasons: Vec<_> = rejected(&result)
            .into_iter()
            .map(|(scorer, reason)| {
                assert_eq!(scorer, "mixed");
                match reason {
                    InvalidScore::OutOfRange { name, .. } => name,
                    InvalidScore::BlankName => "<blank>".to_owned(),
                    other => panic!("unexpected {other:?}"),
                }
            })
            .collect();
        assert_eq!(
            reasons,
            [
                "too_high",
                "negative",
                "not_a_number",
                "infinite",
                "<blank>"
            ]
        );
    }

    struct PanicTask;
    #[async_trait]
    impl Task<usize, usize> for PanicTask {
        async fn run(&self, _: &usize, _: &TaskHooks<'_, usize, usize>) -> anyhow::Result<usize> {
            tokio::task::yield_now().await;
            panic!("async task panic")
        }
    }
    struct PanicScorer;
    #[async_trait]
    impl Scorer<usize, usize> for PanicScorer {
        fn name(&self) -> &str {
            "panics"
        }
        async fn score(&self, _: ScorerArgs<'_, usize, usize>) -> anyhow::Result<Scores> {
            tokio::task::yield_now().await;
            panic!("async scorer panic")
        }
    }
    struct Doubled;
    #[async_trait]
    impl Task<usize, usize> for Doubled {
        async fn run(
            &self,
            input: &usize,
            _: &TaskHooks<'_, usize, usize>,
        ) -> anyhow::Result<usize> {
            Ok(input * 2)
        }
    }
    struct Fixed;
    #[async_trait]
    impl Scorer<usize, usize> for Fixed {
        fn name(&self) -> &str {
            "fixed"
        }
        async fn score(&self, _: ScorerArgs<'_, usize, usize>) -> anyhow::Result<Scores> {
            tokio::task::yield_now().await;
            Ok(vec![Score::new("fixed", 0.5)])
        }
    }

    #[tokio::test]
    async fn async_task_panics_become_task_errors() {
        let result = CaseRunner::run(
            Case {
                input: 1,
                ..Default::default()
            },
            &EvalDefinition::new(Box::new(PanicTask), vec![]).unwrap(),
            None,
        )
        .await;
        assert!(result.output.is_none());
        let [CaseError::Task { source }] = result.errors.as_slice() else {
            panic!("the panic must be reported as a task error")
        };
        assert!(source.to_string().contains("async task panic"));
    }

    #[tokio::test]
    async fn async_scorer_panics_keep_the_other_scores() {
        let scorers: Vec<Box<dyn Scorer<usize, usize>>> =
            vec![Box::new(PanicScorer), Box::new(Fixed)];
        let result = CaseRunner::run(
            Case {
                input: 1,
                ..Default::default()
            },
            &EvalDefinition::new(Box::new(Doubled), scorers).unwrap(),
            None,
        )
        .await;
        assert_eq!(result.output, Some(2));
        assert_eq!(result.scores, [Score::new("fixed", 0.5)]);
        let [CaseError::Scorer { name, source }] = result.errors.as_slice() else {
            panic!("the panic must be reported as a scorer error")
        };
        assert_eq!(name, "panics");
        assert!(source.to_string().contains("async scorer panic"));
    }
}
