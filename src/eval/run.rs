//! Immediate submission of local and recorded evaluations.
use super::{
    executor::{EvalExecutor, EvalPlan},
    recorder::BraintrustRecorder,
    EvalOpts, EvalRunError, EvalSummary,
};
use crate::{BraintrustClient, Completion};
use serde::Serialize;

/// Submit a local evaluation immediately, without serialization or a client.
/// Dropping the completion does not cancel accepted computation.
///
/// ```
/// use braintrust_sdk_rust::eval::{self, Case, EvalDefinition, EvalOpts, SimpleFnTask};
/// # fn main() -> anyhow::Result<()> {
/// let definition = EvalDefinition::new(
///     Box::new(SimpleFnTask::new(|input: &usize| Ok(input * 2))), vec![],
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
pub fn run<I: Send + Sync + 'static, O: Send + Sync + 'static>(
    options: EvalOpts<I, O>,
) -> Completion<EvalSummary<I, O>, EvalRunError<I, O>> {
    let mut reporter = super::reporter::TerminalReporter {
        quiet: options.quiet,
    };
    let plan = match EvalPlan::new(options) {
        Ok(plan) => plan,
        Err(error) => return Completion::rejected(error.into()),
    };
    crate::operation::submit(async move { EvalExecutor::run(plan, None, &mut reporter).await })
}

impl BraintrustClient {
    /// Submit a recorded evaluation through this client's shared reporting service.
    pub fn eval<I: Serialize + Send + Sync + 'static, O: Serialize + Send + Sync + 'static>(
        &self,
        options: EvalOpts<I, O>,
    ) -> Completion<EvalSummary<I, O>, EvalRunError<I, O>> {
        let mut reporter = super::reporter::TerminalReporter {
            quiet: options.quiet,
        };
        let name = options.name.clone();
        let metadata = options.metadata.clone();
        let tags = options.tags.clone();
        let plan = match EvalPlan::new(options) {
            Ok(plan) => plan,
            Err(error) => return Completion::rejected(error.into()),
        };
        let client = self.clone();
        crate::operation::submit(async move {
            let recorder = BraintrustRecorder::new(client, name, metadata, tags).await?;
            EvalExecutor::run(plan, Some(&recorder), &mut reporter).await
        })
    }
}
