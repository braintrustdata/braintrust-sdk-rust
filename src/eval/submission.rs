//! Submit local and recorded evaluations through the existing operation dispatcher.
use super::{
    executor::{EvalExecutor, EvalPlan},
    EvalReporter, EvalRunError, EvalSummary,
};
use crate::{Completion, EnqueueError, ExecutionError};
use std::future::Future;

pub(crate) type RunReporter<I, O> = Box<dyn EvalReporter<I, O>>;

// Reserve CLI order at the call boundary and finalize it after result publication.
pub(crate) fn local<I, O, T, E, M, B, A, C>(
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
    A: FnOnce(Result<EvalSummary<I, O>, E>) -> Result<T, E> + Send + 'static,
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
                after(result)
            },
            finalized,
        ))
    })();
    match submitted {
        Ok((operation, finalized)) => crate::operation::submit_finalized(operation, finalized),
        Err(error) => Completion::rejected(error),
    }
}
