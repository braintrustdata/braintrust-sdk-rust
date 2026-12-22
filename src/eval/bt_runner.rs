//! Runner designed for use with the `bt eval` CLI.
//!
//! This module provides [`BtEvalRunner`], which reads configuration from environment
//! variables set by the `bt eval` CLI and handles SSE output, list mode, filtering,
//! and other CLI-driven behaviors.
//!
//! See the [bt CLI](https://github.com/braintrustdata/bt) for more information on
//! how these environment variables are used.

use std::io::Write;
use std::sync::atomic::Ordering::SeqCst;
use std::sync::Arc;

use serde::Serialize;
use serde_json::{json, Value};
use tokio::io::{AsyncWrite, AsyncWriteExt};

use crate::{BraintrustClient, BraintrustError, Completion};

use super::{
    cli_session::{ready, Session},
    options::EvalOpts,
    submission::{self, RunReporter},
    types::EvalSummary,
    BtEvalError, BtFinishError, BtInitError, EvalReporter, JsonlReporter, ReportError,
};

mod config;
use config::{RunnerConfig, SseEndpoint};

/// The connection to the `bt eval` CLI, or an in-memory fake in tests.
type SseOutput = Box<dyn AsyncWrite + Send + Unpin>;

/// SSE event writer that sends events over a socket to the `bt eval` CLI.
///
/// Events are formatted as Server-Sent Events:
/// ```text
/// event: <name>
/// data: <json>
///
/// ```
///
/// Writes happen in order on a task on the SDK runtime. The writes are
/// asynchronous, so a CLI that is slow to read never blocks a runtime thread.
/// After a write fails, later events are not attempted and report that first
/// failure. [`BtEvalRunner::finish`] closes the connection before it publishes.
struct SseWriter {
    requests: tokio::sync::mpsc::UnboundedSender<SseRequest>,
}

/// The request that closes the connection after earlier events are written.
const CLOSE: &str = "close";

/// An event to write, or a request to close the connection.
struct SseRequest {
    event: &'static str,
    frame: String,
    reply: Option<tokio::sync::oneshot::Sender<std::result::Result<(), SseFailure>>>,
}

/// The first failed write, which every later event reports.
#[derive(Debug)]
struct SseFailure {
    /// The event whose write failed.
    event: &'static str,
    source: std::io::Error,
}

impl SseFailure {
    fn stage(&self) -> super::ReportStage {
        if self.event == "start" {
            super::ReportStage::Started
        } else {
            super::ReportStage::Finished
        }
    }
}

impl SseWriter {
    /// Start the task that writes events to `output`.
    fn new(output: SseOutput) -> crate::Result<Arc<Self>> {
        let (requests, received) = tokio::sync::mpsc::unbounded_channel();
        crate::runtime::handle()?.spawn(serve_sse(output, received));
        Ok(Arc::new(Self { requests }))
    }

    fn request(
        &self,
        event: &'static str,
        frame: String,
    ) -> impl std::future::Future<Output = std::result::Result<(), SseFailure>> {
        let (reply, outcome) = tokio::sync::oneshot::channel();
        // If the task is gone, the dropped reply reports that below.
        let _ = self.requests.send(SseRequest {
            event,
            frame,
            reply: Some(reply),
        });
        async move {
            outcome.await.unwrap_or_else(|_| {
                Err(SseFailure {
                    event,
                    source: std::io::Error::other("SSE writer stopped"),
                })
            })
        }
    }

    /// Queue an event without waiting for it; a failure is reported by the next
    /// event that is awaited.
    fn queue(&self, event: &'static str, data: &Value) {
        let frame = format!("event: {}\ndata: {}\n\n", event, data);
        // A stopped task is reported by the next awaited event.
        let _ = self.requests.send(SseRequest {
            event,
            frame,
            reply: None,
        });
    }

    /// Write an event after every earlier one and report the first failure.
    fn send(
        &self,
        event: &'static str,
        data: &Value,
    ) -> impl std::future::Future<Output = std::result::Result<(), SseFailure>> {
        self.request(event, format!("event: {}\ndata: {}\n\n", event, data))
    }

    /// Write every queued event, then close the connection.
    async fn close(&self) {
        let _ = self.request(CLOSE, String::new()).await;
    }
}

/// Write requests to `output` in order until every sender is gone.
async fn serve_sse(
    output: SseOutput,
    mut received: tokio::sync::mpsc::UnboundedReceiver<SseRequest>,
) {
    let mut output = Some(output);
    // `std::io::Error` is not `Clone`, so keep what rebuilds it for each report.
    let mut failed: Option<(&'static str, std::io::ErrorKind, String)> = None;
    while let Some(request) = received.recv().await {
        if request.event == CLOSE {
            // Close the connection before acknowledging.
            output = None;
            failed.get_or_insert((
                CLOSE,
                std::io::ErrorKind::NotConnected,
                "SSE output closed".into(),
            ));
        } else if let (None, Some(writer)) = (&failed, output.as_mut()) {
            let written = async {
                writer.write_all(request.frame.as_bytes()).await?;
                writer.flush().await
            }
            .await;
            if let Err(error) = written {
                failed = Some((request.event, error.kind(), error.to_string()));
            }
        }
        let outcome = match &failed {
            Some((event, kind, message)) if request.event != CLOSE => Err(SseFailure {
                event,
                source: std::io::Error::new(*kind, message.clone()),
            }),
            _ => Ok(()),
        };
        if let Some(reply) = request.reply {
            // A waiter that was dropped no longer needs the outcome.
            let _ = reply.send(outcome);
        }
    }
}

struct SseReporter {
    sse: Arc<SseWriter>,
    started: Arc<std::sync::atomic::AtomicBool>,
}
// The runner emits the closing event after it knows the complete run outcome.
// A failed start write is reported then, with the start stage.
impl<I, O, E> EvalReporter<I, O, E> for SseReporter {
    fn started(&mut self, name: &str) -> std::result::Result<(), ReportError> {
        self.sse.queue("start", &json!({"name": name}));
        self.started.store(true, SeqCst);
        Ok(())
    }
}

async fn connect_sse(endpoint: SseEndpoint) -> std::result::Result<SseOutput, BtInitError> {
    Ok(match endpoint {
        #[cfg(unix)]
        SseEndpoint::Unix(path) => Box::new(tokio::net::UnixStream::connect(path).await.map_err(
            |source| BtInitError::Sse {
                transport: "Unix socket",
                source,
            },
        )?),
        SseEndpoint::Tcp(address) => {
            let stream = tokio::net::TcpStream::connect(address)
                .await
                .map_err(|source| BtInitError::Sse {
                    transport: "TCP",
                    source,
                })?;
            // Disabling Nagle only lowers latency; frames are delivered either way.
            let _ = stream.set_nodelay(true);
            Box::new(stream)
        }
    })
}
async fn prepare_sse(
    endpoint: Option<SseEndpoint>,
) -> std::result::Result<Option<Arc<SseWriter>>, BtInitError> {
    let Some(endpoint) = endpoint else {
        return Ok(None);
    };
    let output = connect_sse(endpoint).await?;
    Ok(Some(SseWriter::new(output)?))
}

/// A runner designed to work with the `bt eval` CLI.
///
/// This runner reads configuration from environment variables set by the `bt eval` CLI
/// and handles SSE output, list mode, filtering, and other CLI-driven behaviors.
///
/// # Environment Variables
///
/// | Variable | Description |
/// |---|---|
/// | `BT_EVAL_LIST` | List evaluator names without running them |
/// | `BT_EVAL_JSONL` | Output summaries as JSONL to stdout |
/// | `BT_EVAL_SSE_SOCK` | Unix socket path for SSE output |
/// | `BT_EVAL_SSE_ADDR` | `host:port` for SSE output |
/// | `BT_EVAL_FILTER_PARSED` | JSON array of `{path, pattern}` filters |
/// | `BT_EVAL_TERMINATE_ON_FAILURE` | Stop after first failure |
/// | `BT_EVAL_NO_SEND_LOGS` | Skip sending logs to Braintrust |
/// | `BT_EVAL_LOCAL` | Alias for `BT_EVAL_NO_SEND_LOGS` |
///
/// # Example
///
/// ```no_run
/// use braintrust_sdk_rust::eval::*;
///
/// # async fn example() -> anyhow::Result<()> {
/// let initialization = BtEvalRunner::from_env(); // initialization is admitted now
/// let mut runner = initialization.await?;
///
/// let definition = EvalDefinition::new(
///     Box::new(SimpleFnTask::new(|input: &String| Ok(input.to_uppercase()))),
///     vec![Box::new(ExactMatch::new())],
/// )?;
///
/// let completion = runner.eval(
///     "my-project",
///     EvalOpts::builder()
///         .name("my-eval".to_string())
///         .source(vec![Case::builder().input("hello".to_string()).expected("HELLO".to_string()).build()].into())
///         .definition(definition.clone())
///         .build(),
/// );
/// assert!(completion.is_ok()); // accepted before awaiting
/// completion.await?;
///
/// let _passed = runner.finish().await?;
/// Ok(())
/// # }
/// ```
pub struct BtEvalRunner {
    config: RunnerConfig,
    sse: Option<Arc<SseWriter>>,
    client: Option<Arc<BraintrustClient>>,
    /// Names registered in list mode, in order of registration.
    registered_names: Vec<String>,
    session: Session,
}

impl BtEvalRunner {
    /// Create a new runner, reading configuration from environment variables.
    ///
    /// Recording mode creates a client from environment variables (e.g.
    /// `BRAINTRUST_API_KEY`). List and local modes create no client. Configuration
    /// is captured and initialization admitted at the call; awaiting only observes
    /// the result. Invalid filters reject immediately; SSE failures are returned
    /// without switching output transports. Socket setup precedes client login.
    pub fn from_env() -> Completion<Self, BtInitError> {
        let config = match RunnerConfig::from_env() {
            Ok(config) => config,
            Err(error) => return Completion::rejected(error),
        };
        Self::initialize(config, None)
    }

    fn assemble(
        config: RunnerConfig,
        sse: Option<Arc<SseWriter>>,
        client: Option<Arc<BraintrustClient>>,
    ) -> Self {
        let session = Session::new(config.terminate_on_failure);
        Self {
            config,
            sse,
            client,
            session,
            registered_names: Vec::new(),
        }
    }

    /// Initialize on the shared SDK runtime. Dropping the completion
    /// does not cancel socket setup. List mode uses neither its runtime nor SSE.
    /// Configuration is captured from the environment at the call.
    pub fn with_client(client: Arc<BraintrustClient>) -> Completion<Self, BtInitError> {
        let config = match RunnerConfig::from_env() {
            Ok(config) => config,
            Err(error) => return Completion::rejected(error),
        };
        Self::initialize(config, Some(client))
    }

    fn initialize(
        config: RunnerConfig,
        supplied: Option<Arc<BraintrustClient>>,
    ) -> Completion<Self, BtInitError> {
        if config.list {
            return ready(Self::assemble(config, None, supplied));
        }
        crate::operation::submit(async move {
            let sse = prepare_sse(config.endpoint.clone()).await?;
            let client = match supplied {
                Some(client) => Some(client),
                None if config.no_send_logs => None,
                None => Some(Arc::new(BraintrustClient::builder().build().await?)),
            };
            Ok(Self::assemble(config, sse, client))
        })
    }

    /// Returns `true` if the runner is in list mode (`BT_EVAL_LIST=1`).
    pub fn is_list_mode(&self) -> bool {
        self.config.list
    }

    /// Returns `true` if logging to Braintrust is disabled.
    pub fn no_send_logs(&self) -> bool {
        self.config.no_send_logs
    }

    /// Returns true if no completed evaluation or admission has failed.
    /// Pending evaluations are included once `finish()` joins the session.
    pub fn all_passed(&self) -> bool {
        self.session.all_passed()
    }

    fn passes_filter(&self, name: &str) -> bool {
        if self.config.filters.is_empty() {
            return true;
        }
        self.config.filters.iter().any(|f| f.matches(name))
    }

    /// Submit a CLI evaluation now, in call order on the shared SDK runtime.
    /// Dropping its completion does not cancel it. Filtered/list entries complete
    /// immediately without evaluation admission. Runs use the process-wide SDK runtime and existing shared request scheduler.
    ///
    /// With terminate-on-failure enabled, failures are returned with their typed
    /// results, and queued/later evaluations are skipped. Otherwise failures mark
    /// `all_passed()` false and the session continues, as with the CLI protocol.
    /// Admission/configuration errors are still reported synchronously on the token.
    ///
    /// SSE and JSONL modes use the runner's output reporter in place of any
    /// configured reporters, leaving stdout available for the runner's protocol.
    pub fn eval<I, O, E>(
        &mut self,
        project: &str,
        mut opts: EvalOpts<I, O, E>,
    ) -> Completion<(), BtEvalError<I, O, E>>
    where
        I: Serialize + Send + Sync + 'static,
        O: Serialize + Send + Sync + 'static,
        E: Serialize + Send + Sync + 'static,
    {
        if !self.passes_filter(&opts.name) {
            return ready(());
        }
        if self.config.list {
            self.registered_names.push(opts.name);
            return ready(());
        }
        if self.session.stopped() {
            return Completion::rejected(BtEvalError::Stopped);
        }
        let project_name = opts
            .project_name
            .get_or_insert_with(|| project.to_string())
            .clone();
        let name = opts.name.clone();
        let entry = name.clone();
        // Set once the start event is queued, so a run that never publishes
        // still closes its SSE entry.
        let started = Arc::new(std::sync::atomic::AtomicBool::new(false));
        if self.sse.is_some() || self.config.jsonl {
            opts.reporters = None;
        }
        let reporter: RunReporter<I, O, E> = if let Some(sse) = &self.sse {
            Box::new(SseReporter {
                sse: sse.clone(),
                started: started.clone(),
            })
        } else if self.config.jsonl {
            Box::new(JsonlReporter::new(std::io::stdout()))
        } else {
            opts.take_reporter()
        };
        let session = self.session.clone();
        let sse = self.sse.clone();
        let terminate = self.config.terminate_on_failure;
        let make = || {
            let (previous, ticket) = session.reserve::<I, O, E>()?;
            let sequence = ticket.sequence();
            let before = async move {
                previous.await;
                if session.should_skip(sequence) {
                    Err(BtEvalError::Stopped)
                } else {
                    Ok(())
                }
            };
            let outcome_session = self.session.clone();
            let closing = sse.clone();
            let after = move |outcome: std::result::Result<
                EvalSummary<I, O, E>,
                BtEvalError<I, O, E>,
            >| async move {
                let outcome = match (outcome, &sse) {
                    (Ok(summary), Some(sse)) => {
                        // bt reads the experiment summary the TypeScript runner sends.
                        let output =
                            match serde_json::to_value(summary.experiment_summary(project_name)) {
                                Ok(value) => sse
                                    .send("summary", &value)
                                    .await
                                    .map_err(|failure| (failure.stage(), failure.source.into())),
                                Err(error) => Err((super::ReportStage::Finished, error.into())),
                            };
                        match output {
                            Ok(()) => Ok(summary),
                            Err((stage, source)) => Err(BtEvalError::Run(super::EvalRunError {
                                failures: vec![super::EvalRunFailure::Reporting {
                                    stage,
                                    case_index: None,
                                    source,
                                }],
                                partial: Some(Box::new(summary)),
                            })),
                        }
                    }
                    (outcome, _) => outcome,
                };
                let failed = !matches!(&outcome, Ok(summary) if summary.failed_cases == 0);
                let result = match outcome {
                    Ok(summary) if summary.failed_cases > 0 && terminate => {
                        Err(BtEvalError::CaseFailures {
                            summary: Box::new(summary),
                        })
                    }
                    Ok(_) => Ok(()),
                    Err(BtEvalError::Stopped) => Err(BtEvalError::Stopped),
                    Err(mut error) => {
                        let socket_failed = matches!(
                            &error,
                            BtEvalError::Run(run) if run.failures.iter().any(|failure| matches!(
                                failure,
                                super::EvalRunFailure::Reporting { source: ReportError::Io(_), .. }
                            ))
                        );
                        if let Some(sse) = sse.as_ref().filter(|_| !socket_failed) {
                            let message = error.to_string();
                            if let Err(output) =
                                sse.send("error", &json!({ "message": message })).await
                            {
                                eprintln!(
                                    "Evaluator '{}' failed: {}; error output also failed: {}",
                                    name, message, output.source
                                );
                                if let BtEvalError::Run(run) = &mut error {
                                    run.failures.push(super::EvalRunFailure::Reporting {
                                        stage: output.stage(),
                                        case_index: None,
                                        source: output.source.into(),
                                    });
                                }
                            }
                        } else {
                            eprintln!("Evaluator '{}' failed: {}", name, error);
                        }
                        if terminate {
                            Err(error)
                        } else {
                            Ok(())
                        }
                    }
                };
                if failed {
                    outcome_session.fail_at(sequence);
                }
                result
            };
            Ok((before, after, move |published: bool| {
                // A run that panicked or lost its worker published nothing;
                // close its CLI entry before the next run may start.
                if let Some(sse) = closing.filter(|_| !published && started.load(SeqCst)) {
                    sse.queue(
                        "error",
                        &json!({ "message": format!("evaluator '{}' did not finish", entry) }),
                    );
                }
                ticket.complete(!published)
            }))
        };
        let token = if self.config.no_send_logs {
            let plan = match super::executor::EvalPlan::new(opts) {
                Ok(plan) => plan,
                Err(error) => {
                    self.session.fail();
                    return Completion::rejected(BtEvalError::Run(error.into()));
                }
            };
            submission::local(plan, reporter, make)
        } else if let Some(client) = &self.client {
            submission::recorded(client.as_ref().clone(), opts, reporter, make)
        } else {
            Completion::rejected(BtEvalError::Run(
                BraintrustError::Background("BtEvalRunner has no client".into()).into(),
            ))
        };
        if token.is_err() {
            self.session.fail();
        }
        token
    }

    /// Close the session and join every accepted evaluation, including discarded
    /// observers. Output and recording finish before this completion is published.
    /// The supplied client remains usable; this does not shut down shared clients.
    /// Returns false if any evaluation/admission failed or lost its worker.
    pub fn finish(self) -> Completion<bool, BtFinishError> {
        if self.config.list {
            let mut output = std::io::stdout().lock();
            for name in &self.registered_names {
                if let Err(error) = writeln!(output, "{}", name) {
                    return Completion::rejected(BtFinishError::Output(error.into()));
                }
            }
            if let Err(error) = output.flush() {
                return Completion::rejected(BtFinishError::Output(error.into()));
            }
            return ready(self.session.all_passed());
        }
        crate::operation::submit(async move {
            self.session.tail().await;
            // Write closing events queued by runs that did not finish, then
            // close the connection before publishing.
            if let Some(sse) = &self.sse {
                sse.close().await;
            }
            let passed = self.session.all_passed();
            drop(self);
            Ok(passed)
        })
    }
}

#[cfg(test)]
mod tests;
