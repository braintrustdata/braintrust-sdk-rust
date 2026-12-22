#[path = "support/eval_server.rs"]
mod eval_server;
mod support;
use braintrust_sdk_rust::{eval::*, BraintrustClient};
use serde::{Serialize, Serializer};
use std::{
    cell::Cell,
    io::{self, Write},
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

#[derive(Clone, Default)]
struct Buffer(Arc<Mutex<Vec<u8>>>);
impl Write for Buffer {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
fn options(calls: Arc<AtomicUsize>) -> EvalOpts<usize, usize> {
    support::use_dedicated_runtime();
    EvalOpts::builder()
        .name("reporting".into())
        .quiet(true)
        .max_concurrency(1)
        .source(
            (0..4)
                .map(|input| Case::builder().input(input).build())
                .collect::<Vec<_>>()
                .into(),
        )
        .definition(
            EvalDefinition::new(
                Box::new(SimpleFnTask::new(move |input: &usize| {
                    calls.fetch_add(1, Ordering::SeqCst);
                    Ok(input * 2)
                })),
                support::unscored(),
            )
            .unwrap(),
        )
        .build()
}
struct FailedReporter {
    stage: ReportStage,
    attempts: Arc<AtomicUsize>,
}
impl FailedReporter {
    fn report(&self, stage: ReportStage) -> Result<(), ReportError> {
        self.attempts.fetch_add(1, Ordering::SeqCst);
        if self.stage == stage {
            Err(io::Error::new(io::ErrorKind::BrokenPipe, "closed output").into())
        } else {
            Ok(())
        }
    }
}
impl EvalReporter<usize, usize> for FailedReporter {
    fn started(&mut self, _: &str) -> Result<(), ReportError> {
        self.report(ReportStage::Started)
    }
    fn case_finished(&mut self, _: usize, _: &EvalResult<usize, usize>) -> Result<(), ReportError> {
        self.report(ReportStage::CaseFinished)
    }
    fn finished(&mut self, _: &EvalSummary<usize, usize>) -> Result<(), ReportError> {
        self.report(ReportStage::Finished)
    }
}
#[test]
fn reporting_errors_disable_output_without_stopping_cases_or_losing_results() {
    support::use_dedicated_runtime();
    for stage in [
        ReportStage::Started,
        ReportStage::CaseFinished,
        ReportStage::Finished,
    ] {
        let calls = Arc::new(AtomicUsize::new(0));
        let attempts = Arc::new(AtomicUsize::new(0));
        let completion = run(options(calls.clone()).with_reporter(FailedReporter {
            stage,
            attempts: attempts.clone(),
        }));
        assert!(completion.is_ok());
        let Err(error) = futures::executor::block_on(completion) else {
            panic!("reporting must fail");
        };
        let [EvalRunFailure::Reporting {
            stage: actual,
            case_index,
            source: ReportError::Io(source),
            ..
        }] = error.failures()
        else {
            panic!("unexpected failures")
        };
        assert_eq!(*actual, stage);
        assert_eq!(
            *case_index,
            (stage == ReportStage::CaseFinished).then_some(0)
        );
        assert_eq!(source.kind(), io::ErrorKind::BrokenPipe);
        assert_eq!(
            attempts.load(Ordering::SeqCst),
            match stage {
                ReportStage::Started => 1,
                ReportStage::CaseFinished => 2,
                ReportStage::Finished => 6,
                _ => unreachable!("test only uses known stages"),
            }
        );
        assert_eq!(calls.load(Ordering::SeqCst), 4);
        let summary = error.partial().unwrap();
        assert_eq!(summary.successful_cases(), 4);
        assert_eq!(
            summary
                .results()
                .iter()
                .map(|r| *r.output().unwrap())
                .collect::<Vec<_>>(),
            [0, 2, 4, 6]
        );
    }
}
#[test]
fn reporter_list_keeps_registration_order_and_isolates_failures() {
    struct Observer {
        name: &'static str,
        events: Arc<Mutex<Vec<(&'static str, ReportStage)>>>,
    }

    impl EvalReporter<usize, usize> for Observer {
        fn name(&self) -> &str {
            self.name
        }

        fn started(&mut self, _: &str) -> Result<(), ReportError> {
            self.events
                .lock()
                .unwrap()
                .push((self.name, ReportStage::Started));
            Ok(())
        }

        fn case_finished(
            &mut self,
            _: usize,
            _: &EvalResult<usize, usize>,
        ) -> Result<(), ReportError> {
            self.events
                .lock()
                .unwrap()
                .push((self.name, ReportStage::CaseFinished));
            if self.name == "first" {
                return Err(io::Error::new(io::ErrorKind::BrokenPipe, "closed output").into());
            }
            Ok(())
        }

        fn finished(&mut self, _: &EvalSummary<usize, usize>) -> Result<(), ReportError> {
            self.events
                .lock()
                .unwrap()
                .push((self.name, ReportStage::Finished));
            Ok(())
        }
    }

    let events = Arc::new(Mutex::new(Vec::new()));
    let calls = Arc::new(AtomicUsize::new(0));
    let reporters: Vec<Box<dyn EvalReporter<usize, usize>>> = ["first", "second"]
        .into_iter()
        .map(|name| {
            Box::new(Observer {
                name,
                events: events.clone(),
            }) as _
        })
        .collect();
    let summary =
        futures::executor::block_on(run(options(calls.clone()).with_reporters(reporters)))
            .expect("reporter failure should not fail the eval");

    assert_eq!(summary.successful_cases(), 4);
    assert_eq!(calls.load(Ordering::SeqCst), 4);
    use ReportStage::{CaseFinished, Finished, Started};
    assert_eq!(
        *events.lock().unwrap(),
        [
            ("first", Started),
            ("second", Started),
            ("first", CaseFinished),
            ("second", CaseFinished),
            ("second", CaseFinished),
            ("second", CaseFinished),
            ("second", CaseFinished),
            ("second", Finished),
        ],
    );
}

#[test]
fn reporter_panics_leave_other_reporters_and_results_available() {
    struct PanickingReporter {
        when: Option<ReportStage>,
        attempts: Arc<AtomicUsize>,
    }

    impl PanickingReporter {
        fn observe(&self, stage: Option<ReportStage>) {
            self.attempts.fetch_add(1, Ordering::SeqCst);
            assert_ne!(self.when, stage, "reporter panic");
        }
    }

    impl EvalReporter<usize, usize> for PanickingReporter {
        fn name(&self) -> &str {
            self.observe(None);
            "panicking reporter"
        }

        fn started(&mut self, _: &str) -> Result<(), ReportError> {
            self.observe(Some(ReportStage::Started));
            Ok(())
        }

        fn case_finished(
            &mut self,
            _: usize,
            _: &EvalResult<usize, usize>,
        ) -> Result<(), ReportError> {
            self.observe(Some(ReportStage::CaseFinished));
            Ok(())
        }

        fn finished(&mut self, _: &EvalSummary<usize, usize>) -> Result<(), ReportError> {
            self.observe(Some(ReportStage::Finished));
            Ok(())
        }
    }

    for (when, expected_attempts) in [
        (None, 1),
        (Some(ReportStage::Started), 2),
        (Some(ReportStage::CaseFinished), 4),
        (Some(ReportStage::Finished), 12),
    ] {
        let attempts = Arc::new(AtomicUsize::new(0));
        let output = Buffer::default();
        let options = options(Arc::new(AtomicUsize::new(0))).with_reporters(vec![
            Box::new(PanickingReporter {
                when,
                attempts: attempts.clone(),
            }),
            Box::new(JsonlReporter::new(output.clone())),
        ]);

        let summary = futures::executor::block_on(run(options))
            .expect("reporter panic should not fail the eval");
        assert_eq!(summary.successful_cases(), 4);
        assert_eq!(attempts.load(Ordering::SeqCst), expected_attempts);
        let reported: serde_json::Value =
            serde_json::from_slice(&output.0.lock().unwrap()).expect("later reporter's summary");
        assert_eq!(reported["successful_cases"], 4);
    }
}

#[test]
fn custom_local_reporter_needs_no_serialization_clone_debug_or_sync() {
    support::use_dedicated_runtime();
    struct Input(usize);
    struct Output(usize);
    struct Reporter {
        count: Cell<usize>,
        observed: Arc<AtomicUsize>,
    }
    impl EvalReporter<Input, Output> for Reporter {
        fn case_finished(
            &mut self,
            index: usize,
            result: &EvalResult<Input, Output>,
        ) -> Result<(), ReportError> {
            assert_eq!(index, 0);
            assert_eq!(result.output().unwrap().0, 9);
            self.count.set(self.count.get() + 1);
            Ok(())
        }
        fn finished(&mut self, _: &EvalSummary<Input, Output>) -> Result<(), ReportError> {
            self.observed.store(self.count.get(), Ordering::SeqCst);
            Ok(())
        }
    }
    let observed = Arc::new(AtomicUsize::new(0));
    let opts = EvalOpts::builder()
        .name("opaque".into())
        .source(vec![Case::builder().input(Input(3)).build()].into())
        .definition(
            EvalDefinition::new(
                Box::new(SimpleFnTask::new(|input: &Input| Ok(Output(input.0 * 3)))),
                support::unscored(),
            )
            .unwrap(),
        )
        .build();
    let completion = run(opts.with_reporter(Reporter {
        count: Cell::new(0),
        observed: observed.clone(),
    }));
    futures::executor::block_on(completion).unwrap();
    assert_eq!(observed.load(Ordering::SeqCst), 1);
}
#[test]
fn jsonl_writes_each_record_with_its_newline_in_one_call() {
    // Locked writers such as stdout hold their lock for one call, so a record
    // split across calls could interleave with another run's output.
    #[derive(Clone, Default)]
    struct Calls(Arc<Mutex<Vec<Vec<u8>>>>);
    impl Write for Calls {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().push(bytes.to_vec());
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    support::use_dedicated_runtime();
    let calls = Calls::default();
    let completion = run(
        options(Arc::new(AtomicUsize::new(0))).with_reporter(JsonlReporter::new(calls.clone()))
    );
    futures::executor::block_on(completion).unwrap();
    let calls = calls.0.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].last(), Some(&b'\n'));
}

#[test]
fn jsonl_outputs_one_complete_summary_and_terminal_uses_separate_writers() {
    support::use_dedicated_runtime();
    let output = Buffer::default();
    let completion =
        run(options(Arc::new(AtomicUsize::new(0)))
            .with_reporter(JsonlReporter::new(output.clone())));
    futures::executor::block_on(completion).unwrap();
    let bytes = output.0.lock().unwrap();
    assert_eq!(bytes.iter().filter(|&&b| b == b'\n').count(), 1);
    let summary: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(summary["total_cases"], 4);
    drop(bytes);
    let terminal = Buffer::default();
    let errors = Buffer::default();
    let opts = EvalOpts::builder()
        .name("reporting".into())
        .quiet(true)
        .max_concurrency(1)
        .source(
            (0..4)
                .map(|input| Case::builder().input(input).build())
                .collect::<Vec<_>>()
                .into(),
        )
        .definition(
            EvalDefinition::new(
                Box::new(SimpleFnTask::new(|_: &usize| -> anyhow::Result<usize> {
                    anyhow::bail!("task-error")
                })),
                support::unscored(),
            )
            .unwrap(),
        )
        .build();
    let completion = run(opts.with_reporter(TerminalReporter::with_writers(
        terminal.clone(),
        errors.clone(),
    )));
    assert_eq!(
        futures::executor::block_on(completion)
            .unwrap()
            .failed_cases(),
        4
    );
    assert!(String::from_utf8(terminal.0.lock().unwrap().clone())
        .unwrap()
        .contains("Failed: 4"));
    assert!(String::from_utf8(errors.0.lock().unwrap().clone())
        .unwrap()
        .contains("task-error"));
}
struct Unserializable;
impl Serialize for Unserializable {
    fn serialize<S: Serializer>(&self, _: S) -> Result<S::Ok, S::Error> {
        Err(serde::ser::Error::custom("cannot serialize"))
    }
}
#[test]
fn serialization_errors_preserve_computed_results_without_writing_fake_json() {
    support::use_dedicated_runtime();
    let output = Buffer::default();
    let opts = EvalOpts::builder()
        .name("serialize".into())
        .source(vec![Case::builder().input(Unserializable).build()].into())
        .definition(
            EvalDefinition::new(
                Box::new(SimpleFnTask::new(|_: &Unserializable| Ok(7usize))),
                support::unscored(),
            )
            .unwrap(),
        )
        .build();
    let completion = run(opts.with_reporter(JsonlReporter::new(output.clone())));
    let Err(error) = futures::executor::block_on(completion) else {
        panic!("reporting must fail");
    };
    assert!(matches!(
        error.failures(),
        [EvalRunFailure::Reporting {
            stage: ReportStage::Finished,
            source: ReportError::Serialization(_),
            ..
        }]
    ));
    let partial = error.partial().unwrap();
    assert!(serde_json::to_value(partial).is_err());
    assert_eq!(partial.results()[0].output().copied(), Some(7));
    assert!(output.0.lock().unwrap().is_empty());
}
#[tokio::test]
async fn reporter_failure_preserves_recorded_results_and_does_not_poison_shutdown() {
    support::use_dedicated_runtime();
    let server = support::MockServer::start().await;
    eval_server::mount(&server, false).await;
    let client = BraintrustClient::builder()
        .api_key("key")
        .app_url(server.uri())
        .api_url(server.uri())
        .default_project("project")
        .blocking_login(true)
        .build()
        .await
        .unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let completion = client
        .clone()
        .eval(options(calls.clone()).with_reporter(FailedReporter {
            stage: ReportStage::Started,
            attempts: Arc::new(AtomicUsize::new(0)),
        }));
    let result = completion.await;
    client.flush().await.unwrap();
    let error = result.unwrap_err();
    assert!(matches!(
        error.failures(),
        [EvalRunFailure::Reporting { .. }]
    ));
    let partial = error.partial().unwrap();
    assert_eq!(partial.recording().unwrap().experiment_id(), "experiment");
    assert_eq!(partial.successful_cases(), 4);
    let requests = server.received_requests().await.unwrap();
    let rows: Vec<serde_json::Value> = requests
        .iter()
        .filter(|r| r.url.path() == "/logs3")
        .flat_map(|r| {
            serde_json::from_slice::<serde_json::Value>(&r.body).unwrap()["rows"]
                .as_array()
                .unwrap()
                .clone()
        })
        .collect();
    for case in partial.results() {
        assert!(rows
            .iter()
            .any(|r| r["span_id"] == case.span_id().unwrap().as_str()
                && r["metrics"]["end"].is_number()));
    }
    assert_eq!(calls.load(Ordering::SeqCst), 4);
}

// A subprocess exercises actual environment parsing and stdout without mutating
// the test runner's process-wide environment or racing other tests.
#[test]
fn cli_output_child() {
    support::use_dedicated_runtime();
    let Ok(mode) = std::env::var("BT_REPORTING_CHILD") else {
        return;
    };
    // Mark where runner output starts and ends, apart from libtest's own lines.
    print!("\n{RUNNER_OUTPUT_START}\n");
    futures::executor::block_on(async {
        let mut runner = BtEvalRunner::from_env().await.unwrap();
        assert!(runner.no_send_logs());
        let calls = Arc::new(AtomicUsize::new(0));
        for name in ["excluded", "selected"] {
            let opts = EvalOpts::builder()
                .max_concurrency(1)
                .source(
                    (0..4)
                        .map(|input| Case::builder().input(input).build())
                        .collect::<Vec<_>>()
                        .into(),
                )
                .definition(
                    EvalDefinition::new(
                        Box::new(task({
                            let calls = calls.clone();
                            move |input: &usize, hooks| {
                                assert!(hooks.span().is_none());
                                calls.fetch_add(1, Ordering::SeqCst);
                                Box::pin(async move { Ok(*input) })
                            }
                        })),
                        support::unscored(),
                    )
                    .unwrap(),
                )
                .name(name.into())
                .quiet(false)
                .build()
                .with_reporters(vec![Box::new(TerminalReporter::default())]);
            runner.eval("project", opts).await.unwrap();
        }
        assert!(runner.finish().await.unwrap());
        println!("{RUNNER_OUTPUT_END}");
        assert_eq!(
            calls.load(Ordering::SeqCst),
            if mode == "list" { 0 } else { 4 }
        );
    });
}
const RUNNER_OUTPUT_START: &str = "--- runner output start ---";
const RUNNER_OUTPUT_END: &str = "--- runner output end ---";
#[test]
fn cli_local_jsonl_and_list_modes_need_no_credentials_and_keep_stdout_clean() {
    support::use_dedicated_runtime();
    for mode in ["jsonl", "no-send", "list"] {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "cli_output_child", "--nocapture"])
            .env("BT_REPORTING_CHILD", mode)
            .env("BT_EVAL_LOCAL", if mode == "no-send" { "0" } else { "1" })
            .env(
                "BT_EVAL_NO_SEND_LOGS",
                if mode == "no-send" { "1" } else { "0" },
            )
            .env("BT_EVAL_LIST", if mode == "list" { "1" } else { "0" })
            .env("BT_EVAL_JSONL", "1")
            .env("BT_EVAL_TERMINATE_ON_FAILURE", "0")
            .env(
                "BT_EVAL_FILTER_PARSED",
                r#"[{"path":["name"],"pattern":"^selected$"}]"#,
            )
            .env_remove("BT_EVAL_SSE_SOCK")
            .env_remove("BT_EVAL_SSE_ADDR")
            .env_remove("BRAINTRUST_API_KEY")
            .env("BRAINTRUST_APP_URL", "http://127.0.0.1:9")
            .output()
            .unwrap();
        let stdout = String::from_utf8(output.stdout).unwrap();
        assert!(
            output.status.success(),
            "{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        // Every line the runner prints must be the expected output.
        let runner_output = stdout
            .split_once(&format!("\n{RUNNER_OUTPUT_START}\n"))
            .and_then(|(_, rest)| rest.split_once(&format!("{RUNNER_OUTPUT_END}\n")))
            .map(|(output, _)| output)
            .unwrap_or_else(|| panic!("runner output markers missing: {stdout}"));
        let lines: Vec<_> = runner_output.lines().collect();
        if mode != "list" {
            assert_eq!(lines.len(), 1, "{stdout}");
            let summary: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
            assert_eq!(summary["name"], "selected");
            assert_eq!(summary["total_cases"], 4);
            assert!(summary.get("recording").is_none());
        } else {
            assert_eq!(lines, ["selected"], "{stdout}");
        }
    }
}

#[test]
fn source_and_reporting_failures_both_survive_in_partial_result() {
    support::use_dedicated_runtime();
    let opts = EvalOpts::builder()
        .name("reporting".into())
        .quiet(true)
        .max_concurrency(1)
        .definition(
            EvalDefinition::new(
                Box::new(SimpleFnTask::new(move |input: &usize| {
                    Arc::new(AtomicUsize::new(0)).fetch_add(1, Ordering::SeqCst);
                    Ok(input * 2)
                })),
                support::unscored(),
            )
            .unwrap(),
        )
        .source(CaseSource::from_results(vec![
            Ok(Case::builder().input(3).build()),
            Err(anyhow::anyhow!("source failed")),
        ]))
        .build();
    let completion = run(opts.with_reporter(FailedReporter {
        stage: ReportStage::Finished,
        attempts: Arc::new(AtomicUsize::new(0)),
    }));
    let error = futures::executor::block_on(completion).unwrap_err();
    assert!(matches!(
        error.failures(),
        [
            EvalRunFailure::Source { case_index: 1, .. },
            EvalRunFailure::Reporting {
                stage: ReportStage::Finished,
                ..
            }
        ]
    ));
    assert_eq!(
        error.partial().unwrap().results()[0].output().copied(),
        Some(6)
    );
}
#[test]
fn dropping_the_observer_does_not_cancel_run_owned_reporting() {
    support::use_dedicated_runtime();
    struct Notice(Option<std::sync::mpsc::Sender<usize>>);
    impl EvalReporter<usize, usize> for Notice {
        fn finished(&mut self, summary: &EvalSummary<usize, usize>) -> Result<(), ReportError> {
            self.0.take().unwrap().send(summary.total_cases()).unwrap();
            Ok(())
        }
    }
    let (sender, receiver) = std::sync::mpsc::channel();
    let token = run(options(Arc::new(AtomicUsize::new(0))).with_reporter(Notice(Some(sender))));
    assert!(token.is_ok());
    drop(token);
    assert_eq!(receiver.recv_timeout(Duration::from_secs(5)).unwrap(), 4);
}
#[test]
fn jsonl_write_and_flush_failures_remain_io_errors_with_computed_results() {
    support::use_dedicated_runtime();
    struct Broken {
        fail_flush: bool,
    }
    impl Write for Broken {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if self.fail_flush {
                Ok(bytes.len())
            } else {
                Err(io::ErrorKind::BrokenPipe.into())
            }
        }
        fn flush(&mut self) -> io::Result<()> {
            Err(io::ErrorKind::BrokenPipe.into())
        }
    }
    for fail_flush in [false, true] {
        let token = run(options(Arc::new(AtomicUsize::new(0)))
            .with_reporter(JsonlReporter::new(Broken { fail_flush })));
        let error = futures::executor::block_on(token).unwrap_err();
        assert!(matches!(
            error.failures(),
            [EvalRunFailure::Reporting {
                stage: ReportStage::Finished,
                source: ReportError::Io(_),
                ..
            }]
        ));
        assert_eq!(error.partial().unwrap().successful_cases(), 4);
    }
}
