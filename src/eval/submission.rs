//! Submit local and recorded evaluations through the existing operation dispatcher.
use super::{
    executor::{EvalExecutor, EvalPlan},
    recorder::BraintrustRecorder,
    EvalOpts, EvalReporter, EvalRunError, EvalSummary,
};
use crate::{BraintrustClient, Completion, EnqueueError, ExecutionError};
use serde::Serialize;
use std::future::Future;

pub(crate) type RunReporter<I, O> = Box<dyn EvalReporter<I, O>>;

// Reserve CLI order at the call boundary and finalize it after result publication.
// `after` may wait, such as for CLI output, without blocking the runtime.
pub(crate) fn local<I, O, T, E, M, B, A, F, C>(
    plan: EvalPlan<I, O>,
    mut reporter: RunReporter<I, O>,
    make: M,
) -> Completion<T, E>
where
    I: Send + Sync + 'static,
    O: Send + Sync + 'static,
    T: Send + 'static,
    E: From<EvalRunError<I, O>> + From<ExecutionError> + From<EnqueueError> + Send + 'static,
    M: FnOnce() -> Result<(B, A, C), E>,
    B: Future<Output = Result<(), E>> + Send + 'static,
    A: FnOnce(Result<EvalSummary<I, O>, E>) -> F + Send + 'static,
    F: Future<Output = Result<T, E>> + Send,
    C: FnOnce(bool) + Send + 'static,
{
    let submitted = (|| {
        let (before, after, finalized) = make()?;
        Ok((
            async move {
                let result = match before.await {
                    Ok(()) => EvalExecutor::run(plan, None, reporter.as_mut())
                        .await
                        .map_err(E::from),
                    Err(error) => Err(error),
                };
                drop(reporter);
                after(result).await
            },
            finalized,
        ))
    })();
    match submitted {
        Ok((operation, finalized)) => crate::operation::submit_finalized(operation, finalized),
        Err(error) => Completion::rejected(error),
    }
}

pub(crate) fn recorded<I, O, T, E, M, B, A, F, C>(
    client: BraintrustClient,
    options: EvalOpts<I, O>,
    mut reporter: RunReporter<I, O>,
    make: M,
) -> Completion<T, E>
where
    I: Serialize + Send + Sync + 'static,
    O: Serialize + Send + Sync + 'static,
    T: Send + 'static,
    E: From<EvalRunError<I, O>> + From<ExecutionError> + From<EnqueueError> + Send + 'static,
    M: FnOnce() -> Result<(B, A, C), E>,
    B: Future<Output = Result<(), E>> + Send + 'static,
    A: FnOnce(Result<EvalSummary<I, O>, E>) -> F + Send + 'static,
    F: Future<Output = Result<T, E>> + Send,
    C: FnOnce(bool) + Send + 'static,
{
    let project = options.project_name.clone();
    let experiment = options
        .experiment_name
        .clone()
        .unwrap_or_else(|| options.name.clone());
    let metadata = options.metadata.clone();
    let plan = match EvalPlan::new(options) {
        Ok(plan) => plan,
        Err(error) => return Completion::rejected(E::from(EvalRunError::from(error))),
    };
    let submitted = (|| {
        let (before, after, finalized) = make()?;
        Ok((
            async move {
                let result = match before.await {
                    Ok(()) => {
                        let mut recorder =
                            BraintrustRecorder::new(client, project, experiment, metadata);
                        EvalExecutor::run(plan, Some(&mut recorder), reporter.as_mut())
                            .await
                            .map_err(E::from)
                    }
                    Err(error) => Err(error),
                };
                drop(reporter);
                after(result).await
            },
            finalized,
        ))
    })();
    match submitted {
        Ok((operation, finalized)) => crate::operation::submit_finalized(operation, finalized),
        Err(error) => Completion::rejected(error),
    }
}
