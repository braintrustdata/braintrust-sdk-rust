//! Bounded run scheduling and aggregation, independent of recording and output.
use async_trait::async_trait;
use futures::{
    future::{select, Either},
    stream::{FuturesUnordered, StreamExt},
};

use super::{
    case_runner::CaseRunner, Case, EvalDefinition, EvalOpts, EvalResult, EvalRunError,
    EvalRunFailure, EvalSummary,
};
use super::{
    reporter::{IsolatedReporters, ReporterSession},
    EvalReporter,
};
use crate::{BraintrustError, Result, SpanHandle};

/// An invocation owns its source and options; only the definition is shared.
pub(crate) struct EvalPlan<I, O, E> {
    name: String,
    source: super::CaseSource<I, E>,
    definition: EvalDefinition<I, O, E>,
    /// No limit when unset: every case starts as soon as the source yields it.
    concurrency: Option<usize>,
    reporters: IsolatedReporters<I, O, E>,
}
impl<I, O, E> EvalPlan<I, O, E> {
    pub fn new(opts: EvalOpts<I, O, E>) -> std::result::Result<Self, super::EvalConfigError> {
        opts.validate()?;
        Ok(Self {
            name: opts.name,
            source: opts.source,
            definition: opts.definition,
            concurrency: opts.max_concurrency,
            reporters: IsolatedReporters::new(opts.reporters.unwrap_or_default()),
        })
    }
}

#[async_trait]
pub(crate) trait EvalRecorder<I, O, E = O>: Send + Sync {
    /// Initialize recording only after source identity is frozen, before reading cases.
    async fn prepare(&mut self, _dataset: Option<&super::DatasetVersionRef>) -> Result<()> {
        Ok(())
    }
    fn target(&self) -> Option<super::EvalRecording> {
        None
    }
    /// Whether a case has already found a recording failure. The run stops
    /// reading and starting cases once it has, without waiting for that case
    /// to finish; the failure itself is reported when the case finishes.
    fn failed(&self) -> bool {
        false
    }
    async fn start(
        &self,
        index: usize,
        case: &Case<I, E>,
    ) -> Result<Box<dyn CaseRecording<I, O, E>>>;
    async fn finish(&self) -> Vec<BraintrustError>;
}

/// One case's recording. Operation spans default to none, so local and test
/// recordings only provide the case span.
#[async_trait]
pub(crate) trait CaseRecording<I, O, E = O>: Send + Sync {
    fn span(&self) -> Option<&SpanHandle>;
    /// Start the span for this case's task, beneath the case span.
    fn start_task(&self) -> Option<SpanHandle> {
        None
    }
    /// Log the task's outcome on its span and end it.
    fn finish_task(&self, _span: &SpanHandle, _outcome: std::result::Result<&O, &anyhow::Error>) {}
    /// Start the span for one scorer, beneath the case span.
    fn start_scorer(&self, _name: &str) -> Option<SpanHandle> {
        None
    }
    /// Log what one scorer contributed to the case and end its span at `end_time`.
    fn finish_scorer(&self, _span: &SpanHandle, _outcome: ScorerOutcome<'_>) {}
    async fn finish(self: Box<Self>, result: &mut EvalResult<I, O, E>) -> Vec<BraintrustError>;
}

/// The scores a scorer contributed after validation, and its failures.
pub(crate) struct ScorerOutcome<'a> {
    pub scores: &'a [super::Score],
    pub errors: &'a [super::CaseError],
    pub end_time: f64,
}

struct CaseOutcome<I, O, E> {
    result: EvalResult<I, O, E>,
    failures: Vec<BraintrustError>,
}

pub(crate) struct EvalExecutor;
impl EvalExecutor {
    pub async fn run<I, O, E>(
        mut plan: EvalPlan<I, O, E>,
        mut recorder: Option<&mut dyn EvalRecorder<I, O, E>>,
        reporter: &mut dyn EvalReporter<I, O, E>,
    ) -> std::result::Result<EvalSummary<I, O, E>, EvalRunError<I, O, E>>
    where
        I: Send + Sync + 'static,
        O: Send + Sync + 'static,
        E: Send + Sync + 'static,
    {
        let mut reporter = ReporterSession::new(reporter);
        reporter.started(&plan.name);
        plan.reporters.started(&plan.name);

        let mut results = Vec::new();
        let mut failures = Vec::new();
        let (mut cases, dataset) = match plan.source.prepare().await {
            Ok((cases, dataset)) => (cases, dataset),
            Err(source) => {
                failures.push(EvalRunFailure::Source {
                    case_index: 0,
                    source,
                });
                (futures::stream::empty().boxed(), None)
            }
        };
        if failures.is_empty() {
            if let Some(recorder) = recorder.as_deref_mut() {
                if let Err(source) = recorder.prepare(dataset.as_ref()).await {
                    failures.push(EvalRunFailure::Recording {
                        case_index: None,
                        source,
                    });
                }
            }
        }
        let recorder = recorder.as_deref();
        let mut case_count = 0;
        let mut pending = FuturesUnordered::new();
        let recording_failed = || recorder.is_some_and(|recorder| recorder.failed());
        while failures.is_empty() && !recording_failed() {
            // Keep one source read alive while cases run. Sources may await
            // case progress and need not support cancellation/restarting next().
            // Pending cases are polled first so an always-ready source cannot
            // starve them when concurrency is unlimited.
            let next_case = {
                let mut next = std::pin::pin!(async { cases.next().await.transpose() });
                loop {
                    if pending.is_empty() {
                        break next.await;
                    }
                    match select(pending.next(), next.as_mut()).await {
                        Either::Right((case, _)) => break case,
                        Either::Left((Some((index, outcome)), _)) => {
                            Self::collect(
                                index,
                                outcome,
                                &mut results,
                                &mut failures,
                                &mut reporter,
                                &mut plan.reporters,
                            );
                            if !failures.is_empty() {
                                break Ok(None);
                            }
                        }
                        Either::Left((None, _)) => unreachable!("nonempty pending cases"),
                    }
                }
            };
            let case = match next_case {
                // A recording failure found while the source was read stops
                // the run before this case starts.
                Ok(Some(_)) if recording_failed() => break,
                Ok(Some(case)) => case,
                Ok(None) => break,
                Err(source) => {
                    failures.push(EvalRunFailure::Source {
                        case_index: case_count,
                        source,
                    });
                    break;
                }
            };
            let index = case_count;
            case_count += 1;
            let definition = &plan.definition;
            pending.push(async move {
                (
                    index,
                    Self::run_case(case, definition, recorder, index).await,
                )
            });
            if plan.concurrency.is_some_and(|limit| pending.len() >= limit) {
                if let Some((index, outcome)) = pending.next().await {
                    Self::collect(
                        index,
                        outcome,
                        &mut results,
                        &mut failures,
                        &mut reporter,
                        &mut plan.reporters,
                    );
                }
                if !failures.is_empty() {
                    break;
                }
            }
        }
        // Stop reading after failure, but finish all cases already accepted.
        while let Some((index, outcome)) = pending.next().await {
            Self::collect(
                index,
                outcome,
                &mut results,
                &mut failures,
                &mut reporter,
                &mut plan.reporters,
            );
        }
        if let Some(recorder) = recorder {
            failures.extend(recorder.finish().await.into_iter().map(|source| {
                EvalRunFailure::Recording {
                    case_index: None,
                    source,
                }
            }));
        }
        results.sort_unstable_by_key(|(index, _)| *index);
        let results: Vec<_> = results.into_iter().map(|(_, result)| result).collect();
        let score_stats = EvalSummary::<I, O, E>::compute_stats(&results);
        let successful_cases = results
            .iter()
            .filter(|result| result.errors.is_empty())
            .count();
        let summary = EvalSummary {
            name: plan.name,
            results,
            score_stats,
            total_cases: case_count,
            successful_cases,
            failed_cases: case_count - successful_cases,
            dataset,
            recording: recorder.and_then(|recorder| recorder.target()),
        };
        if let Some(failure) = reporter.finished(&summary) {
            failures.push(failure);
        }
        plan.reporters.finished(&summary);
        if failures.is_empty() {
            Ok(summary)
        } else {
            Err(EvalRunError {
                failures,
                partial: Some(Box::new(summary)),
            })
        }
    }

    async fn run_case<I, O, E>(
        case: Case<I, E>,
        definition: &EvalDefinition<I, O, E>,
        recorder: Option<&dyn EvalRecorder<I, O, E>>,
        index: usize,
    ) -> CaseOutcome<I, O, E>
    where
        I: Send + Sync + 'static,
        O: Send + Sync + 'static,
        E: Send + Sync + 'static,
    {
        let mut failures = Vec::new();
        let recording = if let Some(recorder) = recorder {
            match recorder.start(index, &case).await {
                Ok(recording) => Some(recording),
                Err(error) => {
                    failures.push(error);
                    None
                }
            }
        } else {
            None
        };
        let mut result = CaseRunner::run(case, definition, recording.as_deref()).await;
        if let Some(recording) = recording {
            failures.extend(recording.finish(&mut result).await);
        }
        CaseOutcome { result, failures }
    }

    fn collect<I, O, E>(
        index: usize,
        outcome: CaseOutcome<I, O, E>,
        results: &mut Vec<(usize, EvalResult<I, O, E>)>,
        failures: &mut Vec<EvalRunFailure>,
        reporter: &mut ReporterSession<'_, I, O, E>,
        reporters: &mut IsolatedReporters<I, O, E>,
    ) {
        failures.extend(
            outcome
                .failures
                .into_iter()
                .map(|source| EvalRunFailure::Recording {
                    case_index: Some(index),
                    source,
                }),
        );
        reporter.case_finished(index, &outcome.result);
        reporters.case_finished(index, &outcome.result);
        results.push((index, outcome.result));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::eval::{task, CaseSource};
    use std::{
        cell::Cell,
        sync::{
            atomic::{AtomicBool, AtomicUsize, Ordering},
            Arc, Mutex,
        },
    };

    struct Input(usize);
    struct Output(usize);
    fn case(input: usize) -> Case<Input, Output> {
        Case {
            input: Input(input),
            expected: None,
            metadata: None,
            tags: None,
            id: Some(input.to_string()),
            xact_id: None,
            created: None,
        }
    }
    #[derive(Default)]
    struct Observed {
        cases: Vec<usize>,
        finished: bool,
    }
    impl<I, O> EvalReporter<I, O> for Observed {
        fn case_finished(
            &mut self,
            index: usize,
            _: &EvalResult<I, O>,
        ) -> std::result::Result<(), super::super::ReportError> {
            self.cases.push(index);
            Ok(())
        }
        fn finished(
            &mut self,
            _: &EvalSummary<I, O>,
        ) -> std::result::Result<(), super::super::ReportError> {
            self.finished = true;
            Ok(())
        }
    }
    struct WaitingSource {
        cursor: Cell<usize>,
        task_progress: Option<futures::channel::oneshot::Receiver<()>>,
        reads: Arc<AtomicUsize>,
    }
    impl WaitingSource {
        async fn next(&mut self) -> anyhow::Result<Option<Case<Input, Output>>> {
            self.reads.fetch_add(1, Ordering::SeqCst);
            let index = self.cursor.get();
            self.cursor.set(index + 1);
            match index {
                0 => Ok(Some(case(1))),
                1 => {
                    self.task_progress.take().unwrap().await.unwrap();
                    Ok(Some(case(2)))
                }
                _ => anyhow::bail!("source stopped"),
            }
        }
    }

    #[test]
    fn local_run_drives_pending_source_and_drains_cases_without_runtime_or_serialization() {
        let (progress, receiver) = futures::channel::oneshot::channel();
        let progress = Mutex::new(Some(progress));
        let reads = Arc::new(AtomicUsize::new(0));
        let definition = EvalDefinition::new(
            Box::new(task(move |input: &Input, _hooks| {
                if let Some(progress) = progress.lock().unwrap().take() {
                    progress.send(()).unwrap();
                }
                Box::pin(async move { Ok(Output(input.0 * 2)) })
            })),
            crate::eval::scorer::unscored(),
        )
        .unwrap();
        let plan = EvalPlan::new(
            EvalOpts::builder()
                .name("local".into())
                .source(CaseSource::from_stream(futures::stream::try_unfold(
                    WaitingSource {
                        cursor: Cell::new(0),
                        task_progress: Some(receiver),
                        reads: reads.clone(),
                    },
                    |mut source| async move { Ok(source.next().await?.map(|case| (case, source))) },
                )))
                .definition(definition)
                .max_concurrency(2)
                .build(),
        )
        .unwrap();
        let mut reporter = Observed::default();
        let error = futures::executor::block_on(EvalExecutor::run(plan, None, &mut reporter))
            .err()
            .expect("source should fail");
        assert!(
            matches!(&error.failures[..], [EvalRunFailure::Source {case_index: 2, source}] if source.to_string() == "source stopped")
        );
        let summary = error.partial.unwrap();
        assert_eq!(
            reads.load(Ordering::SeqCst),
            3,
            "pending next() must not restart"
        );
        assert_eq!(summary.total_cases, 2);
        assert_eq!(summary.successful_cases, 2);
        assert_eq!(
            summary
                .results
                .iter()
                .map(|result| result.output.as_ref().unwrap().0)
                .collect::<Vec<_>>(),
            [2, 4]
        );
        assert!(summary
            .results
            .iter()
            .all(|result| result.span_id.is_none()));
        assert_eq!(reporter.cases, [0, 1]);
        assert!(reporter.finished);
    }

    #[test]
    fn local_success_has_bounded_concurrency_and_source_order_without_data_trait_bounds() {
        let active = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let barrier = Arc::new(tokio::sync::Barrier::new(2));
        let definition = EvalDefinition::new(
            Box::new(task({
                let active = active.clone();
                let peak = peak.clone();
                move |input: &Input, _hooks| {
                    let active = active.clone();
                    let peak = peak.clone();
                    let barrier = barrier.clone();
                    Box::pin(async move {
                        let count = active.fetch_add(1, Ordering::SeqCst) + 1;
                        peak.fetch_max(count, Ordering::SeqCst);
                        barrier.wait().await;
                        active.fetch_sub(1, Ordering::SeqCst);
                        Ok(Output(input.0 * 2))
                    })
                }
            })),
            crate::eval::scorer::unscored(),
        )
        .unwrap();
        for count in [4, 0] {
            let plan = EvalPlan::new(
                EvalOpts::builder()
                    .name("local-success".into())
                    .source((0..count).map(case).collect::<Vec<_>>().into())
                    .definition(definition.clone())
                    .max_concurrency(2)
                    .build(),
            )
            .unwrap();
            let mut reporter = Observed::default();
            let summary = futures::executor::block_on(EvalExecutor::run(plan, None, &mut reporter))
                .expect("local computation should succeed");
            assert_eq!(summary.total_cases, count);
            assert_eq!(summary.successful_cases, count);
            assert_eq!(
                summary
                    .results
                    .iter()
                    .map(|result| result.output.as_ref().unwrap().0)
                    .collect::<Vec<_>>(),
                (0..count).map(|index| index * 2).collect::<Vec<_>>()
            );
            assert!(reporter.finished);
        }
        assert_eq!(active.load(Ordering::SeqCst), 0);
        assert_eq!(peak.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn concurrency_is_unlimited_unless_set() {
        // Every case waits for all the others, so any limit below the case
        // count would stop the run; the timeout reports that instead of hanging.
        const CASES: usize = 8;
        let barrier = Arc::new(tokio::sync::Barrier::new(CASES));
        let definition = EvalDefinition::new(
            Box::new(task(move |input: &Input, _hooks| {
                let barrier = barrier.clone();
                let input = input.0;
                Box::pin(async move {
                    barrier.wait().await;
                    Ok(Output(input))
                })
            })),
            crate::eval::scorer::unscored(),
        )
        .unwrap();
        let plan = EvalPlan::new(
            EvalOpts::builder()
                .name("unlimited".into())
                .source((0..CASES).map(case).collect::<Vec<_>>().into())
                .definition(definition)
                .build(),
        )
        .unwrap();
        let mut reporter = Observed::default();
        let run = EvalExecutor::run(plan, None, &mut reporter);
        let summary = tokio::time::timeout(std::time::Duration::from_secs(5), run)
            .await
            .expect("all cases must run at once")
            .expect("local computation should succeed");
        assert_eq!(summary.successful_cases, CASES);
    }

    #[test]
    fn unlimited_concurrency_runs_cases_while_a_ready_source_still_has_more() {
        const CASES: usize = 4;
        let started = Arc::new(AtomicUsize::new(0));
        let started_before_read = Arc::new(Mutex::new(Vec::new()));
        let definition = EvalDefinition::new(
            Box::new(task({
                let started = started.clone();
                move |input: &Input, _hooks| {
                    started.fetch_add(1, Ordering::SeqCst);
                    Box::pin(std::future::ready(Ok(Output(input.0))))
                }
            })),
            crate::eval::scorer::unscored(),
        )
        .unwrap();
        let source = CaseSource::from_results((0..CASES).map({
            let started = started.clone();
            let started_before_read = started_before_read.clone();
            move |index| {
                started_before_read
                    .lock()
                    .unwrap()
                    .push(started.load(Ordering::SeqCst));
                Ok(case(index))
            }
        }));
        let plan = EvalPlan::new(
            EvalOpts::builder()
                .name("ready-source".into())
                .source(source)
                .definition(definition)
                .build(),
        )
        .unwrap();
        let mut reporter = Observed::default();
        let summary = futures::executor::block_on(EvalExecutor::run(plan, None, &mut reporter))
            .expect("local computation should succeed");
        assert_eq!(summary.successful_cases, CASES);
        assert_eq!(
            *started_before_read.lock().unwrap(),
            (0..CASES).collect::<Vec<_>>(),
            "each case must start before the source is read again"
        );
    }

    struct FailingRecorder {
        finished: Arc<AtomicUsize>,
    }
    struct FailingCase;
    #[async_trait]
    impl EvalRecorder<usize, usize> for FailingRecorder {
        async fn start(
            &self,
            index: usize,
            _: &Case<usize, usize>,
        ) -> Result<Box<dyn CaseRecording<usize, usize>>> {
            if index == 0 {
                // Fail on a later poll, so case 1 is accepted before this
                // failure stops the source.
                let mut yielded = false;
                futures::future::poll_fn(|cx| {
                    if yielded {
                        std::task::Poll::Ready(())
                    } else {
                        yielded = true;
                        cx.waker().wake_by_ref();
                        std::task::Poll::Pending
                    }
                })
                .await;
                return Err(BraintrustError::Background("start failed".into()));
            }
            Ok(Box::new(FailingCase))
        }
        async fn finish(&self) -> Vec<BraintrustError> {
            self.finished.fetch_add(1, Ordering::SeqCst);
            vec![BraintrustError::Background("run finish failed".into())]
        }
    }
    #[async_trait]
    impl CaseRecording<usize, usize> for FailingCase {
        fn span(&self) -> Option<&SpanHandle> {
            None
        }
        async fn finish(self: Box<Self>, _: &mut EvalResult<usize, usize>) -> Vec<BraintrustError> {
            vec![BraintrustError::Background("case finish failed".into())]
        }
    }
    #[test]
    fn recorder_start_and_finish_errors_preserve_computation_and_finalize_run() {
        let finished = Arc::new(AtomicUsize::new(0));
        let mut recorder = FailingRecorder {
            finished: finished.clone(),
        };
        let cases = (0..3)
            .map(|input| Case {
                input,
                ..Default::default()
            })
            .collect::<Vec<Case<usize, usize>>>();
        let plan = EvalPlan::new(
            EvalOpts::builder()
                .name("recorded".into())
                .source(cases.into())
                .definition(
                    EvalDefinition::new(
                        Box::new(task(|input: &usize, _hooks| {
                            Box::pin(async move { Ok(input + 10) })
                        })),
                        crate::eval::scorer::unscored(),
                    )
                    .unwrap(),
                )
                .max_concurrency(2)
                .build(),
        )
        .unwrap();
        let mut reporter = Observed::default();
        let error = futures::executor::block_on(EvalExecutor::run(
            plan,
            Some(&mut recorder),
            &mut reporter,
        ))
        .unwrap_err();
        assert_eq!(error.failures.len(), 3);
        assert!(matches!(
            &error.failures[0],
            EvalRunFailure::Recording {
                case_index: Some(0),
                ..
            }
        ));
        assert!(matches!(
            &error.failures[1],
            EvalRunFailure::Recording {
                case_index: Some(1),
                ..
            }
        ));
        assert!(matches!(
            &error.failures[2],
            EvalRunFailure::Recording {
                case_index: None,
                ..
            }
        ));
        let summary = error.partial.unwrap();
        assert_eq!(
            summary
                .results
                .iter()
                .map(|result| result.output)
                .collect::<Vec<_>>(),
            [Some(10), Some(11)]
        );
        assert_eq!(summary.total_cases, 2, "third case must remain unread");
        assert_eq!(summary.successful_cases, 2);
        assert_eq!(summary.failed_cases, 0);
        assert_eq!(finished.load(Ordering::SeqCst), 1);
        assert!(reporter.finished);
    }
    /// Fails case 0's recording when it starts, as an input that can't be
    /// serialized does, and reports the failure when that case finishes.
    struct EarlyFailureRecorder {
        failed: AtomicBool,
    }
    struct EarlyFailureCase {
        failed: bool,
    }
    #[async_trait]
    impl EvalRecorder<usize, usize> for EarlyFailureRecorder {
        fn failed(&self) -> bool {
            self.failed.load(Ordering::SeqCst)
        }
        async fn start(
            &self,
            index: usize,
            _: &Case<usize, usize>,
        ) -> Result<Box<dyn CaseRecording<usize, usize>>> {
            if index == 0 {
                self.failed.store(true, Ordering::SeqCst);
            }
            Ok(Box::new(EarlyFailureCase { failed: index == 0 }))
        }
        async fn finish(&self) -> Vec<BraintrustError> {
            Vec::new()
        }
    }
    #[async_trait]
    impl CaseRecording<usize, usize> for EarlyFailureCase {
        fn span(&self) -> Option<&SpanHandle> {
            None
        }
        async fn finish(self: Box<Self>, _: &mut EvalResult<usize, usize>) -> Vec<BraintrustError> {
            if self.failed {
                vec![BraintrustError::Background("input not serializable".into())]
            } else {
                Vec::new()
            }
        }
    }
    #[test]
    fn a_recording_failure_stops_reading_before_its_case_finishes() {
        let mut recorder = EarlyFailureRecorder {
            failed: AtomicBool::new(false),
        };
        let cases = (0..6)
            .map(|input| Case {
                input,
                ..Default::default()
            })
            .collect::<Vec<Case<usize, usize>>>();
        let definition = EvalDefinition::new(
            Box::new(task(|input: &usize, _hooks| {
                let input = *input;
                Box::pin(async move {
                    // Case 0 is slow, so other cases would keep freeing its
                    // neighbouring slot if the failure waited for it.
                    if input == 0 {
                        for _ in 0..50 {
                            let mut yielded = false;
                            futures::future::poll_fn(|cx| {
                                if yielded {
                                    std::task::Poll::Ready(())
                                } else {
                                    yielded = true;
                                    cx.waker().wake_by_ref();
                                    std::task::Poll::Pending
                                }
                            })
                            .await;
                        }
                    }
                    Ok(input + 10)
                })
            })),
            crate::eval::scorer::unscored(),
        )
        .unwrap();
        let plan = EvalPlan::new(
            EvalOpts::builder()
                .name("early-failure".into())
                .source(cases.into())
                .definition(definition)
                .max_concurrency(2)
                .build(),
        )
        .unwrap();
        let mut reporter = Observed::default();
        let error = futures::executor::block_on(EvalExecutor::run(
            plan,
            Some(&mut recorder),
            &mut reporter,
        ))
        .unwrap_err();
        assert!(matches!(
            error.failures.as_slice(),
            [EvalRunFailure::Recording {
                case_index: Some(0),
                ..
            }]
        ));
        let summary = error.partial.unwrap();
        assert_eq!(
            summary.total_cases, 1,
            "no case may start after the failure"
        );
        assert_eq!(
            summary
                .results
                .iter()
                .map(|result| result.output)
                .collect::<Vec<_>>(),
            [Some(10)]
        );
        assert!(reporter.finished);
    }
}
