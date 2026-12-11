//! Immediate submission of local and recorded evaluations.
use super::{executor::EvalPlan, submission, EvalOpts, EvalRunError, EvalSummary};
use crate::{BraintrustClient, Completion};
use serde::Serialize;

/// Submit a local evaluation immediately, without serialization or a client.
/// Dropping the completion does not cancel accepted computation.
///
/// ```
/// use braintrust_sdk_rust::eval::{self, Case, EvalDefinition, EvalOpts, ExactMatch, SimpleFnTask};
/// # fn main() -> anyhow::Result<()> {
/// let definition = EvalDefinition::new(
///     Box::new(SimpleFnTask::new(|input: &usize| Ok(input * 2))),
///     vec![Box::new(ExactMatch::new())],
/// )?;
/// let options = EvalOpts::builder().name("local".into())
///     .definition(definition).source(vec![Case::builder().input(3).build()].into())
///     .quiet(true).build();
/// let completion = eval::run(options);
/// assert!(completion.is_ok());
/// let summary = futures::executor::block_on(async { completion.await })?;
/// assert_eq!(summary.results()[0].output(), Some(&6));
/// # Ok(())
/// # }
/// ```
pub fn run<I, O, E>(
    mut options: EvalOpts<I, O, E>,
) -> Completion<EvalSummary<I, O, E>, EvalRunError<I, O, E>>
where
    I: Send + Sync + 'static,
    O: Send + Sync + 'static,
    E: Send + Sync + 'static,
{
    let reporter = options.take_reporter();
    let plan = match EvalPlan::new(options) {
        Ok(plan) => plan,
        Err(error) => return Completion::rejected(error.into()),
    };
    submission::local(plan, reporter, || {
        Ok((std::future::ready(Ok(())), std::convert::identity, |_| {}))
    })
}

impl BraintrustClient {
    /// Submit a recorded evaluation through this client's shared reporting service.
    /// Inputs, outputs and expected values are serialized as their own types.
    pub fn eval<I, O, E>(
        &self,
        mut options: EvalOpts<I, O, E>,
    ) -> Completion<EvalSummary<I, O, E>, EvalRunError<I, O, E>>
    where
        I: Serialize + Send + Sync + 'static,
        O: Serialize + Send + Sync + 'static,
        E: Serialize + Send + Sync + 'static,
    {
        let reporter = options.take_reporter();
        submission::recorded(self.clone(), options, reporter, || {
            Ok((std::future::ready(Ok(())), std::convert::identity, |_| {}))
        })
    }
}
