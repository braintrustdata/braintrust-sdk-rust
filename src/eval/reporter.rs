//! Run-owned output adapters. Reporting never owns computation or recording.
use std::io::{self, Write};

use serde::Serialize;

use super::{EvalResult, EvalRunFailure, EvalSummary};

/// A failure to present evaluation progress or results.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ReportError {
    #[error("output failed: {0}")]
    Io(#[from] io::Error),
    #[error("result serialization failed: {0}")]
    Serialization(#[from] serde_json::Error),
    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

/// Where a reporter failed. Case indices in run failures are zero-based.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ReportStage {
    Started,
    CaseFinished,
    Finished,
}

/// Per-run presentation, without serialization bounds on local computation.
///
/// Callbacks run sequentially on the shared SDK runtime and must return
/// promptly. Case notifications follow completion order and carry source indices;
/// the final summary is in source order. `finished` also receives partial summaries
/// after source or recording failures.
///
/// With `EvalOpts::with_reporters`, errors and panics disable the reporter without
/// affecting the result. The legacy `EvalOpts::with_reporter` API behaves as follows.
///
/// The first returned error disables this reporter for the rest of the run.
/// Computation and recording continue; the completion reports a `Reporting`
/// failure with the computed summary in `EvalRunError::partial`. Reporter panics
/// are re-raised when the completion is awaited.
///
/// `E` is the expected value's type, which defaults to the output type.
pub trait EvalReporter<I, O, E = O>: Send {
    /// Name used in diagnostics for reporters registered with `with_reporters`.
    fn name(&self) -> &str {
        std::any::type_name::<Self>()
    }

    fn started(&mut self, _name: &str) -> Result<(), ReportError> {
        Ok(())
    }
    fn case_finished(
        &mut self,
        _index: usize,
        _result: &EvalResult<I, O, E>,
    ) -> Result<(), ReportError> {
        Ok(())
    }
    fn finished(&mut self, _summary: &EvalSummary<I, O, E>) -> Result<(), ReportError> {
        Ok(())
    }
}

/// Suppress all progress and result output.
pub struct SilentReporter;
impl<I, O, E> EvalReporter<I, O, E> for SilentReporter {}

/// Human-readable progress on stdout and case errors on stderr.
pub struct TerminalReporter {
    output: Box<dyn Write + Send>,
    errors: Box<dyn Write + Send>,
}
impl Default for TerminalReporter {
    fn default() -> Self {
        Self::with_writers(io::stdout(), io::stderr())
    }
}
impl TerminalReporter {
    pub fn with_writers(
        output: impl Write + Send + 'static,
        errors: impl Write + Send + 'static,
    ) -> Self {
        Self {
            output: Box::new(output),
            errors: Box::new(errors),
        }
    }
}
impl<I, O, E> EvalReporter<I, O, E> for TerminalReporter {
    fn started(&mut self, name: &str) -> Result<(), ReportError> {
        writeln!(self.output, "Running evaluation: {name}")?;
        Ok(())
    }
    fn case_finished(
        &mut self,
        index: usize,
        result: &EvalResult<I, O, E>,
    ) -> Result<(), ReportError> {
        let scores = result
            .scores
            .iter()
            .map(|score| match score.score {
                Some(value) => format!("{}={value:.3}", score.name),
                None => format!("{}=skipped", score.name),
            })
            .collect::<Vec<_>>()
            .join(", ");
        writeln!(self.output, "Case {}: {}", index + 1, scores)?;
        for error in &result.errors {
            writeln!(self.errors, "Case {}: {}", index + 1, error)?;
        }
        Ok(())
    }
    fn finished(&mut self, summary: &EvalSummary<I, O, E>) -> Result<(), ReportError> {
        writeln!(self.output, "\nEvaluation results:")?;
        writeln!(self.output, "Total cases: {}", summary.total_cases)?;
        writeln!(self.output, "Successful: {}", summary.successful_cases)?;
        writeln!(self.output, "Failed: {}", summary.failed_cases)?;
        writeln!(self.output, "\nScore summary:")?;
        for stat in &summary.score_stats {
            writeln!(
                self.output,
                "  {}: mean={:.3}, min={:.3}, max={:.3}, count={}",
                stat.name, stat.mean, stat.min, stat.max, stat.count
            )?;
        }
        self.output.flush()?;
        self.errors.flush()?;
        Ok(())
    }
}

/// Emit one serialized summary followed by a newline, with no progress text.
/// Serialization is required only when this adapter is selected. Serialization
/// errors are returned before writing a line; I/O failures may leave a partial line.
///
/// ```no_run
/// use braintrust_sdk_rust::eval::{EvalOpts, JsonlReporter};
/// # fn example(options: EvalOpts<usize, usize>) {
/// let completion = braintrust_sdk_rust::eval::run(
///     options.with_reporter(JsonlReporter::new(std::io::stdout())),
/// );
/// # }
/// ```
pub struct JsonlReporter<W> {
    writer: W,
}
impl<W> JsonlReporter<W> {
    pub fn new(writer: W) -> Self {
        Self { writer }
    }
}
impl<I: Serialize, O: Serialize, E: Serialize, W: Write + Send> EvalReporter<I, O, E>
    for JsonlReporter<W>
{
    fn finished(&mut self, summary: &EvalSummary<I, O, E>) -> Result<(), ReportError> {
        // One write per record, so a locked writer such as stdout never
        // interleaves another run's output inside a line.
        let mut line = serde_json::to_vec(summary)?;
        line.push(b'\n');
        self.writer.write_all(&line)?;
        self.writer.flush()?;
        Ok(())
    }
}

/// Keep reporting failures out of the scheduler's stop-reading condition.
/// Disable after the first error so broken output cannot accumulate errors per case.
pub(crate) struct ReporterSession<'a, I, O, E> {
    reporter: Option<&'a mut dyn EvalReporter<I, O, E>>,
    failure: Option<EvalRunFailure>,
}
impl<'a, I, O, E> ReporterSession<'a, I, O, E> {
    pub fn new(reporter: &'a mut dyn EvalReporter<I, O, E>) -> Self {
        Self {
            reporter: Some(reporter),
            failure: None,
        }
    }
    fn observe(
        &mut self,
        outcome: Result<(), ReportError>,
        stage: ReportStage,
        case_index: Option<usize>,
    ) {
        if let Err(source) = outcome {
            self.reporter = None;
            self.failure = Some(EvalRunFailure::Reporting {
                stage,
                case_index,
                source,
            });
        }
    }
    pub fn started(&mut self, name: &str) {
        if let Some(reporter) = self.reporter.as_mut() {
            let outcome = reporter.started(name);
            self.observe(outcome, ReportStage::Started, None);
        }
    }
    pub fn case_finished(&mut self, index: usize, result: &EvalResult<I, O, E>) {
        if let Some(reporter) = self.reporter.as_mut() {
            let outcome = reporter.case_finished(index, result);
            self.observe(outcome, ReportStage::CaseFinished, Some(index));
        }
    }
    pub fn finished(&mut self, summary: &EvalSummary<I, O, E>) -> Option<EvalRunFailure> {
        if let Some(reporter) = self.reporter.as_mut() {
            let outcome = reporter.finished(summary);
            self.observe(outcome, ReportStage::Finished, None);
        }
        self.failure.take()
    }
}

/// Ordered observers with their own failure policy. The executor owns this
/// list and calls it serially, even when cases complete concurrently.
pub(crate) struct IsolatedReporters<I, O, E> {
    reporters: Vec<Box<dyn EvalReporter<I, O, E>>>,
}

impl<I, O, E> IsolatedReporters<I, O, E> {
    pub fn new(reporters: Vec<Box<dyn EvalReporter<I, O, E>>>) -> Self {
        Self { reporters }
    }

    fn dispatch(
        &mut self,
        stage: ReportStage,
        call: impl Fn(&mut dyn EvalReporter<I, O, E>) -> Result<(), ReportError>,
    ) {
        self.reporters.retain_mut(|reporter| {
            let mut name = "unnamed reporter".to_owned();
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                name = reporter.name().to_owned();
                call(reporter.as_mut())
            }))
            .unwrap_or_else(|panic| Err(super::blocking::panicked(panic).into()));

            match outcome {
                Ok(()) => true,
                Err(error) => {
                    tracing::warn!(reporter = %name, ?stage, %error, "eval reporter disabled");
                    false
                }
            }
        });
    }

    pub fn started(&mut self, name: &str) {
        self.dispatch(ReportStage::Started, |reporter| reporter.started(name));
    }

    pub fn case_finished(&mut self, index: usize, result: &EvalResult<I, O, E>) {
        self.dispatch(ReportStage::CaseFinished, |reporter| {
            reporter.case_finished(index, result)
        });
    }

    pub fn finished(&mut self, summary: &EvalSummary<I, O, E>) {
        self.dispatch(ReportStage::Finished, |reporter| reporter.finished(summary));
    }
}
