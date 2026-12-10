//! Reusable computation shared by independent evaluation runs.
use std::sync::Arc;

#[cfg(test)]
use async_trait::async_trait;

use super::{EvalConfigError, Scorer, Task};

/// A validated task and ordered set of scorers, independent of any client or run.
///
/// Cloning shares the callbacks without cloning inputs or outputs. Callback
/// state is shared across runs; sources, hooks and results belong to each run.
/// Callbacks must therefore support concurrent invocation.
///
/// `E` is the type of each case's expected value. [`new`](Self::new) uses the
/// output type; [`with_expected`](Self::with_expected) accepts any other type,
/// which then carries through cases, task hooks, scorers and results.
pub struct EvalDefinition<I, O, E = O> {
    inner: Arc<DefinitionInner<I, O, E>>,
}

type FrozenScorer<I, O, E> = (String, Arc<dyn Scorer<I, O, E>>);

struct DefinitionInner<I, O, E> {
    task: Arc<dyn Task<I, O, E>>,
    scorers: Vec<FrozenScorer<I, O, E>>,
}

impl<I, O, E> Clone for EvalDefinition<I, O, E> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

impl<I: Send + Sync + 'static, O: Send + Sync + 'static> EvalDefinition<I, O> {
    /// Validate scorer names and retain the callbacks for reuse, with expected
    /// values of the output type.
    ///
    /// Names are captured once, including for custom scorers whose `name()`
    /// could change through interior state. Empty or duplicate names are rejected.
    pub fn new(
        task: Box<dyn Task<I, O>>,
        scorers: Vec<Box<dyn Scorer<I, O>>>,
    ) -> Result<Self, EvalConfigError> {
        Self::with_expected(task, scorers)
    }
}

impl<I, O, E> EvalDefinition<I, O, E>
where
    I: Send + Sync + 'static,
    O: Send + Sync + 'static,
    E: Send + Sync + 'static,
{
    /// Like [`new`](EvalDefinition::new), for expected values of type `E`,
    /// which may differ from the output type.
    ///
    /// The type is usually inferred from the scorers. This example compares a
    /// string label with a structured answer:
    ///
    /// ```
    /// use braintrust_sdk_rust::eval::{self, *};
    /// struct Answer { label: String, confidence: f64 }
    ///
    /// # fn main() -> anyhow::Result<()> {
    /// let definition = EvalDefinition::with_expected(
    ///     Box::new(SimpleFnTask::new(|input: &String| {
    ///         Ok(Answer { label: input.to_uppercase(), confidence: 0.9 })
    ///     })),
    ///     vec![Box::new(SyncFnScorer::new(
    ///         "label",
    ///         |args: ScorerArgs<'_, String, Answer, String>| {
    ///             Ok(vec![match args.expected() {
    ///                 Some(label) if *label == args.output().label => Score::new("label", 1.0),
    ///                 Some(_) => Score::new("label", 0.0),
    ///                 None => Score::skipped("label"),
    ///             }])
    ///         },
    ///     ))],
    /// )?;
    /// let cases = vec![Case::builder().input("yes".to_string()).expected("YES".to_string()).build()];
    /// let summary = futures::executor::block_on(eval::run(
    ///     EvalOpts::builder().name("labels".into()).definition(definition)
    ///         .source(cases.into()).quiet(true).build(),
    /// ))?;
    /// let result = &summary.results()[0];
    /// assert_eq!(result.expected().map(String::as_str), Some("YES"));
    /// assert_eq!(result.output().map(|answer| answer.confidence), Some(0.9));
    /// assert_eq!(result.scores()[0].score(), Some(1.0));
    /// # Ok(())
    /// # }
    /// ```
    pub fn with_expected(
        task: Box<dyn Task<I, O, E>>,
        scorers: Vec<Box<dyn Scorer<I, O, E>>>,
    ) -> Result<Self, EvalConfigError> {
        let mut names = std::collections::HashSet::new();
        let mut validated: Vec<FrozenScorer<I, O, E>> = Vec::with_capacity(scorers.len());
        for (index, scorer) in scorers.into_iter().enumerate() {
            let name = scorer.name().to_owned();
            if name.trim().is_empty() {
                return Err(EvalConfigError::EmptyScorerName { index });
            }
            if !names.insert(name.clone()) {
                return Err(EvalConfigError::DuplicateScorerName { name });
            }
            validated.push((name, Arc::from(scorer)));
        }
        Ok(Self {
            inner: Arc::new(DefinitionInner {
                task: Arc::from(task),
                scorers: validated,
            }),
        })
    }
}

impl<I, O, E> EvalDefinition<I, O, E> {
    /// Scorer names in definition order, fixed at construction.
    pub fn scorer_names(&self) -> impl ExactSizeIterator<Item = &str> {
        self.inner.scorers.iter().map(|(name, _)| name.as_str())
    }

    pub(crate) fn task(&self) -> Arc<dyn Task<I, O, E>> {
        self.inner.task.clone()
    }

    pub(crate) fn scorers(&self) -> &[FrozenScorer<I, O, E>] {
        &self.inner.scorers
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::eval::{case_runner::CaseRunner, task, Case, CaseError};
    use crate::eval::{ScorerArgs, Scores};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    // No Clone, Serialize, equality or runtime is needed for computation.
    struct Input(usize);
    struct Output(usize);

    #[test]
    fn cloned_definitions_share_callbacks_with_independent_case_state() {
        let calls = Arc::new(AtomicUsize::new(0));
        let barrier = Arc::new(tokio::sync::Barrier::new(2));
        let definition = EvalDefinition::new(
            Box::new(task({
                let calls = calls.clone();
                move |input: &Input, hooks: &crate::eval::TaskHooks<'_, Input, Output>| {
                    let barrier = barrier.clone();
                    let calls = calls.clone();
                    Box::pin(async move {
                        calls.fetch_add(1, Ordering::SeqCst);
                        hooks.add_tag(format!("case-{}", input.0));
                        barrier.wait().await;
                        Ok(Output(input.0 + hooks.expected.unwrap().0))
                    })
                }
            })),
            vec![],
        )
        .unwrap();
        let other = definition.clone();
        drop(definition);
        let first = other.clone();
        let case = |input, expected| Case {
            input: Input(input),
            expected: Some(Output(expected)),
            metadata: None,
            tags: None,
            id: None,
            xact_id: None,
            created: None,
        };
        let (one, two) = futures::executor::block_on(async {
            futures::join!(
                CaseRunner::run(case(1, 10), &first, None),
                CaseRunner::run(case(2, 20), &other, None),
            )
        });
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(one.output.unwrap().0, 11);
        assert_eq!(two.output.unwrap().0, 22);
        assert_eq!(one.tags, Some(vec!["case-1".into()]));
        assert_eq!(two.tags, Some(vec!["case-2".into()]));
        // Reuse the same callbacks after both prior invocations have completed.
        let (one, two) = futures::executor::block_on(async {
            futures::join!(
                CaseRunner::run(case(3, 30), &first, None),
                CaseRunner::run(case(4, 40), &other, None),
            )
        });
        assert_eq!(one.output.unwrap().0, 33);
        assert_eq!(two.output.unwrap().0, 44);
        assert_eq!(calls.load(Ordering::SeqCst), 4);
    }

    struct ChangingName(Arc<AtomicBool>);
    #[async_trait]
    impl Scorer<usize, usize> for ChangingName {
        fn name(&self) -> &str {
            if self.0.load(Ordering::SeqCst) {
                "changed"
            } else {
                "original"
            }
        }
        async fn score(&self, _: ScorerArgs<'_, usize, usize>) -> anyhow::Result<Scores> {
            anyhow::bail!("scoring failed")
        }
    }

    #[test]
    fn scorer_identity_is_captured_once_for_every_run() {
        let changed = Arc::new(AtomicBool::new(false));
        let definition = EvalDefinition::new(
            Box::new(task(|input: &usize, _hooks| {
                Box::pin(async move { Ok(*input) })
            })),
            vec![Box::new(ChangingName(changed.clone()))],
        )
        .unwrap();
        changed.store(true, Ordering::SeqCst);
        assert_eq!(definition.scorer_names().collect::<Vec<_>>(), ["original"]);
        for definition in [definition.clone(), definition] {
            let result = futures::executor::block_on(CaseRunner::run(
                Case {
                    input: 1,
                    ..Default::default()
                },
                &definition,
                None,
            ));
            assert!(
                matches!(&result.errors[..], [CaseError::Scorer {name, source}] if name == "original" && source.to_string() == "scoring failed")
            );
        }
    }
}
