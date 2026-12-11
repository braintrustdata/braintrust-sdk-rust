//! Submit local and recorded evaluations through the existing operation dispatcher.
use super::{
    executor::{EvalExecutor, EvalPlan},
    recorder::BraintrustRecorder,
    EvalOpts, EvalReporter, EvalRunError, EvalSummary,
};
use crate::{BraintrustClient, Completion, EnqueueError, ExecutionError};
use serde::Serialize;
use std::future::Future;

pub(crate) type RunReporter<I, O, E> = Box<dyn EvalReporter<I, O, E>>;

// Reserve CLI order at the call boundary and finalize it after result publication.
// `after` may wait, such as for CLI output, without blocking the runtime.
pub(crate) fn local<I, O, E, T, X, M, B, A, F, C>(
    plan: EvalPlan<I, O, E>,
    mut reporter: RunReporter<I, O, E>,
    make: M,
) -> Completion<T, X>
where
    I: Send + Sync + 'static,
    O: Send + Sync + 'static,
    E: Send + Sync + 'static,
    T: Send + 'static,
    X: From<EvalRunError<I, O, E>> + From<ExecutionError> + From<EnqueueError> + Send + 'static,
    M: FnOnce() -> Result<(B, A, C), X>,
    B: Future<Output = Result<(), X>> + Send + 'static,
    A: FnOnce(Result<EvalSummary<I, O, E>, X>) -> F + Send + 'static,
    F: Future<Output = Result<T, X>> + Send,
    C: FnOnce(bool) + Send + 'static,
{
    let submitted = (|| {
        let (before, after, finalized) = make()?;
        Ok((
            super::blocking::scope(async move {
                let result = match before.await {
                    Ok(()) => EvalExecutor::run(plan, None, reporter.as_mut())
                        .await
                        .map_err(X::from),
                    Err(error) => Err(error),
                };
                drop(reporter);
                after(result).await
            }),
            finalized,
        ))
    })();
    match submitted {
        Ok((operation, finalized)) => crate::operation::submit_finalized(operation, finalized),
        Err(error) => Completion::rejected(error),
    }
}

pub(crate) fn recorded<I, O, E, T, X, M, B, A, F, C>(
    client: BraintrustClient,
    mut options: EvalOpts<I, O, E>,
    mut reporter: RunReporter<I, O, E>,
    make: M,
) -> Completion<T, X>
where
    I: Serialize + Send + Sync + 'static,
    O: Serialize + Send + Sync + 'static,
    E: Serialize + Send + Sync + 'static,
    T: Send + 'static,
    X: From<EvalRunError<I, O, E>> + From<ExecutionError> + From<EnqueueError> + Send + 'static,
    M: FnOnce() -> Result<(B, A, C), X>,
    B: Future<Output = Result<(), X>> + Send + 'static,
    A: FnOnce(Result<EvalSummary<I, O, E>, X>) -> F + Send + 'static,
    F: Future<Output = Result<T, X>> + Send,
    C: FnOnce(bool) + Send + 'static,
{
    let project = options.project_name.clone();
    let experiment = options
        .experiment_name
        .clone()
        .unwrap_or_else(|| options.name.clone());
    let metadata = options.metadata.take();
    let tags = options.tags.take();
    let plan = match EvalPlan::new(options) {
        Ok(plan) => plan,
        Err(error) => return Completion::rejected(X::from(EvalRunError::from(error))),
    };
    let submitted = (|| {
        let (before, after, finalized) = make()?;
        Ok((
            super::blocking::scope(async move {
                let result = match before.await {
                    Ok(()) => {
                        let mut recorder =
                            BraintrustRecorder::new(client, project, experiment, metadata, tags);
                        EvalExecutor::run(plan, Some(&mut recorder), reporter.as_mut())
                            .await
                            .map_err(X::from)
                    }
                    Err(error) => Err(error),
                };
                drop(reporter);
                after(result).await
            }),
            finalized,
        ))
    })();
    match submitted {
        Ok((operation, finalized)) => crate::operation::submit_finalized(operation, finalized),
        Err(error) => Completion::rejected(error),
    }
}
