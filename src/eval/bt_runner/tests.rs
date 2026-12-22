use std::pin::Pin;
use std::sync::Mutex;
use std::task::{Context, Poll};

use super::config::{env_flag, parse_filters, EvalFilter};
use super::*;

#[test]
fn test_env_flag() {
    assert!(!env_flag("BT_TEST_NONEXISTENT_FLAG_XYZ"));
}
#[test]
fn test_parse_filters_empty() {
    assert!(parse_filters(None).unwrap().is_empty());
    assert!(parse_filters(Some("")).unwrap().is_empty());
}
#[test]
fn test_parse_filters_valid() {
    let filters = parse_filters(Some(r#"[{"path":["name"],"pattern":"foo.*"}]"#)).unwrap();
    assert_eq!(filters.len(), 1);
    assert!(filters[0].matches("foobar"));
    assert!(!filters[0].matches("bar"));
}
#[test]
fn test_parse_filters_invalid_json() {
    assert!(matches!(
        parse_filters(Some("not-json")),
        Err(BtInitError::Filters(_))
    ));
}

#[test]
fn test_eval_filter_matches_by_name() {
    let filter = EvalFilter {
        path: vec!["name".to_string()],
        pattern: regex::Regex::new("^my-.*").unwrap(),
    };
    assert!(filter.matches("my-eval"));
    assert!(!filter.matches("your-eval"));
}

#[test]
fn test_eval_filter_empty_path_matches_name() {
    let filter = EvalFilter {
        path: vec![],
        pattern: regex::Regex::new("foo").unwrap(),
    };
    assert!(filter.matches("foo-eval"));
    assert!(!filter.matches("bar-eval"));
}
#[derive(Clone, Default)]
struct Buffer(Arc<Mutex<Vec<u8>>>);
impl AsyncWrite for Buffer {
    fn poll_write(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Poll::Ready(Ok(bytes.len()))
    }
    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }
    fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}
fn local_config(terminate_on_failure: bool) -> RunnerConfig {
    RunnerConfig {
        jsonl: true,
        list: false,
        terminate_on_failure,
        filters: vec![],
        no_send_logs: true,
        endpoint: None,
    }
}
fn local_reported_runner(config: RunnerConfig, sse: Arc<SseWriter>) -> BtEvalRunner {
    BtEvalRunner::assemble(config, Some(sse), None)
}
fn local_options(fail: bool) -> EvalOpts<usize, usize> {
    super::super::EvalOpts::builder()
        .name("cli".into())
        .quiet(false)
        .source(
            vec![super::super::Case {
                input: 1,
                ..Default::default()
            }]
            .into(),
        )
        .definition(
            super::super::EvalDefinition::new(
                Box::new(super::super::SimpleFnTask::new(move |input: &usize| {
                    if fail {
                        anyhow::bail!("case failed")
                    } else {
                        Ok(*input)
                    }
                })),
                vec![Box::new(crate::eval::scorer("one", |_| {
                    Box::pin(async { Ok(vec![crate::eval::Score::new("one", 1.0)]) })
                }))],
            )
            .unwrap(),
        )
        .build()
}
#[tokio::test]
async fn sse_protocol_is_the_only_reporter_and_case_failures_update_cli_status() {
    crate::runtime::handle().unwrap();
    let output = Buffer::default();
    let sse = SseWriter::new(Box::new(output.clone())).unwrap();
    let mut runner = local_reported_runner(local_config(false), sse);
    assert!(runner.client.is_none());
    struct Observed(Arc<std::sync::atomic::AtomicBool>);
    impl EvalReporter<usize, usize> for Observed {
        fn started(&mut self, _: &str) -> Result<(), ReportError> {
            self.0.store(true, std::sync::atomic::Ordering::Relaxed);
            Ok(())
        }
    }
    let called = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let opts = local_options(false).with_reporters(vec![Box::new(Observed(called.clone()))]);
    runner.eval("project", opts).await.unwrap();
    runner.eval("project", local_options(true)).await.unwrap();
    assert!(!called.load(std::sync::atomic::Ordering::Relaxed));
    assert!(!runner.all_passed());
    assert!(!runner.finish().await.unwrap());
    let bytes = output.0.lock().unwrap();
    let text = std::str::from_utf8(&bytes).unwrap();
    let events: Vec<_> = text.split("\n\n").filter(|s| !s.is_empty()).collect();
    assert_eq!(events.len(), 4);
    assert!(events[0].starts_with("event: start\ndata: "));
    assert!(events[1].starts_with("event: summary\ndata: "));
    assert!(events[2].starts_with("event: start\ndata: "));
    // bt reads the experiment summary the TypeScript runner sends, keyed in
    // camelCase, without case inputs or outputs.
    let summary = |event: &str| -> Value {
        serde_json::from_str(event.strip_prefix("event: summary\ndata: ").unwrap()).unwrap()
    };
    assert_eq!(
        summary(events[1]),
        json!({
            "projectName": "project",
            "experimentName": "cli",
            "scores": {"one": {"name": "one", "score": 1.0}},
        })
    );
    // The failed case's task error skipped its scorer.
    assert_eq!(summary(events[3])["scores"], json!({}));
}
#[tokio::test]
async fn terminate_on_failure_returns_an_error_and_retains_failed_session_status() {
    crate::runtime::handle().unwrap();
    let sse = SseWriter::new(Box::new(Buffer::default())).unwrap();
    let mut runner = local_reported_runner(local_config(true), sse);
    assert!(runner.eval("project", local_options(true)).await.is_err());
    assert!(!runner.all_passed());
    assert!(!runner.finish().await.unwrap());
}
#[tokio::test]
async fn sse_write_failure_is_a_report_failure_without_losing_computation() {
    use crate::eval::{EvalRunFailure, ReportStage};
    use std::sync::atomic::{AtomicUsize, Ordering};
    struct Broken {
        allow_start: bool,
        started: bool,
        attempts: Arc<AtomicUsize>,
    }
    impl AsyncWrite for Broken {
        fn poll_write(
            self: Pin<&mut Self>,
            _: &mut Context<'_>,
            bytes: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            if self.allow_start && !self.started {
                return Poll::Ready(Ok(bytes.len()));
            }
            self.attempts.fetch_add(1, Ordering::SeqCst);
            Poll::Ready(Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "closed socket",
            )))
        }
        fn poll_flush(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            self.started = true;
            Poll::Ready(Ok(()))
        }
        fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }
    for allow_start in [false, true] {
        let attempts = Arc::new(AtomicUsize::new(0));
        let sse = SseWriter::new(Box::new(Broken {
            allow_start,
            started: false,
            attempts: attempts.clone(),
        }))
        .unwrap();
        let mut runner = local_reported_runner(local_config(true), sse);
        let Err(BtEvalError::Run(error)) = runner.eval("project", local_options(false)).await
        else {
            panic!("expected reporting failure");
        };
        let [EvalRunFailure::Reporting {
            stage,
            source: ReportError::Io(_),
            ..
        }] = error.failures()
        else {
            panic!("expected output I/O failure");
        };
        assert_eq!(
            *stage,
            if allow_start {
                ReportStage::Finished
            } else {
                ReportStage::Started
            }
        );
        assert_eq!(error.partial().unwrap().successful_cases(), 1);
        assert!(!runner.finish().await.unwrap());
        assert_eq!(
            attempts.load(Ordering::SeqCst),
            1,
            "do not retry a broken socket"
        );
    }
}
#[tokio::test]
async fn sse_summary_does_not_serialize_inputs_or_outputs() {
    use crate::eval::{Case, EvalDefinition, SimpleFnTask};
    struct Unserializable;
    impl Serialize for Unserializable {
        fn serialize<S: serde::Serializer>(&self, _: S) -> Result<S::Ok, S::Error> {
            Err(serde::ser::Error::custom("unserializable case"))
        }
    }
    let output = Buffer::default();
    let sse = SseWriter::new(Box::new(output.clone())).unwrap();
    let mut runner = local_reported_runner(local_config(true), sse);
    let options = EvalOpts::builder()
        .name("serialization".into())
        .source(vec![Case::builder().input(Unserializable).build()].into())
        .definition(
            EvalDefinition::new(
                Box::new(SimpleFnTask::new(|_: &Unserializable| Ok(Unserializable))),
                crate::eval::scorer::unscored(),
            )
            .unwrap(),
        )
        .build();
    runner.eval("project", options).await.unwrap();
    assert!(runner.finish().await.unwrap());
    let bytes = output.0.lock().unwrap();
    let events: Vec<_> = std::str::from_utf8(&bytes)
        .unwrap()
        .split("\n\n")
        .filter(|event| !event.is_empty())
        .collect();
    assert_eq!(events.len(), 2);
    assert!(events[0].starts_with("event: start\ndata: "));
    assert!(events[1].starts_with("event: summary\ndata: "));
}

#[tokio::test]
async fn source_failure_has_one_ending_before_the_next_run() {
    use crate::eval::{Case, CaseSource, EvalRunFailure};
    for terminate in [false, true] {
        let output = Buffer::default();
        let sse = SseWriter::new(Box::new(output.clone())).unwrap();
        let mut runner = local_reported_runner(local_config(terminate), sse);
        let mut opts = local_options(false);
        opts.max_concurrency = Some(1);
        opts.source = CaseSource::from_results([
            Ok(Case::builder().input(1).build()),
            Err(anyhow::anyhow!("source failed")),
        ]);
        let first = runner.eval("project", opts);
        let mut next = local_options(false);
        next.name = "next".into();
        let second = runner.eval("project", next);
        let result = first.await;
        assert_eq!(result.is_err(), terminate);
        if let Err(BtEvalError::Run(error)) = result {
            assert!(matches!(error.failures(), [EvalRunFailure::Source { .. }]));
            let partial = error.partial().unwrap();
            assert_eq!(partial.successful_cases(), 1);
            assert_eq!(partial.failed_cases(), 0);
            assert_eq!(partial.results()[0].output(), Some(&1));
        }
        assert_eq!(second.await.is_err(), terminate);
        assert!(!runner.finish().await.unwrap());
        let text = String::from_utf8(output.0.lock().unwrap().clone()).unwrap();
        let events: Vec<_> = text
            .split("\n\n")
            .filter(|event| !event.is_empty())
            .collect();
        let names: Vec<_> = events
            .iter()
            .map(|event| event.lines().next().unwrap())
            .collect();
        assert_eq!(
            names,
            if terminate {
                vec!["event: start", "event: error"]
            } else {
                vec![
                    "event: start",
                    "event: error",
                    "event: start",
                    "event: summary",
                ]
            }
        );
        assert!(events[1].contains("source failed"));
        if !terminate {
            assert!(events[3].contains("next"));
        }
    }
}

#[tokio::test]
async fn recording_failure_has_one_error_ending_and_preserves_computed_results() {
    use crate::eval::EvalRunFailure;
    use wiremock::{
        matchers::{method, path},
        Mock, MockServer, ResponseTemplate,
    };
    let server = MockServer::builder().start().await;
    Mock::given(method("POST"))
        .and(path("/api/experiment/register"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "project": {"id": "project", "name": "project"},
            "experiment": {"id": "experiment", "name": "experiment"}
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/logs3"))
        .respond_with(ResponseTemplate::new(400).set_body_string("recording rejected"))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/apikey/login"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "org_info": [{"id": "org", "name": "org"}]
        })))
        .mount(&server)
        .await;
    let client = BraintrustClient::builder()
        .api_url(server.uri())
        .app_url(server.uri())
        .api_key("token")
        .blocking_login(true)
        .build()
        .await
        .unwrap();
    let output = Buffer::default();
    let sse = SseWriter::new(Box::new(output.clone())).unwrap();
    let mut config = local_config(true);
    config.no_send_logs = false;
    let mut runner = BtEvalRunner::assemble(config, Some(sse), Some(Arc::new(client)));
    let Err(BtEvalError::Run(error)) = runner.eval("project", local_options(false)).await else {
        panic!("expected recording failure");
    };
    assert!(error
        .failures()
        .iter()
        .any(|failure| matches!(failure, EvalRunFailure::Recording { .. })));
    let partial = error.partial().unwrap();
    assert_eq!(partial.successful_cases(), 1);
    assert_eq!(partial.failed_cases(), 0);
    assert_eq!(partial.results()[0].output(), Some(&1));
    assert!(!runner.finish().await.unwrap());
    let text = String::from_utf8(output.0.lock().unwrap().clone()).unwrap();
    let names: Vec<_> = text
        .split("\n\n")
        .filter(|event| !event.is_empty())
        .map(|event| event.lines().next().unwrap())
        .collect();
    assert_eq!(names, ["event: start", "event: error"]);
}

#[tokio::test]
async fn sse_writes_wait_off_the_runtime_for_a_slow_reader() {
    use tokio::io::AsyncReadExt;
    use tokio::time::{timeout, Duration};
    // Smaller than one frame, so a write waits until the reader catches up,
    // like a full socket buffer.
    let (output, mut reader) = tokio::io::duplex(8);
    let sse = SseWriter::new(Box::new(output)).unwrap();
    sse.queue("start", &json!({"name": "slow"}));
    let summary = sse.send("summary", &json!({}));
    tokio::pin!(summary);
    assert!(
        timeout(Duration::from_millis(50), summary.as_mut())
            .await
            .is_err(),
        "the write waits for the reader without blocking this task"
    );
    // The test SDK runtime has a single thread; a blocked write would keep
    // this probe from running.
    let probe = crate::runtime::handle().unwrap().spawn(async { 42 });
    assert_eq!(
        timeout(Duration::from_secs(10), probe)
            .await
            .expect("other SDK runtime work progresses while the write waits")
            .unwrap(),
        42
    );
    assert!(
        futures::poll!(summary.as_mut()).is_pending(),
        "the write is still waiting for the reader"
    );
    let read = tokio::spawn(async move {
        let mut text = String::new();
        reader.read_to_string(&mut text).await.map(|_| text)
    });
    summary.await.unwrap();
    // Closing drops the connection, which ends the reader's stream.
    sse.close().await;
    assert_eq!(
        read.await.unwrap().unwrap(),
        "event: start\ndata: {\"name\":\"slow\"}\n\nevent: summary\ndata: {}\n\n"
    );
}

#[tokio::test]
async fn closed_sse_reports_later_events_without_writing() {
    let output = Buffer::default();
    let sse = SseWriter::new(Box::new(output.clone())).unwrap();
    sse.close().await;
    let failure = sse.send("summary", &json!({})).await.unwrap_err();
    assert_eq!(failure.event, CLOSE);
    assert_eq!(failure.source.kind(), std::io::ErrorKind::NotConnected);
    assert_eq!(failure.stage(), crate::eval::ReportStage::Finished);
    assert!(output.0.lock().unwrap().is_empty());
}

#[tokio::test]
async fn stopped_sse_task_fails_waiting_events() {
    struct Panics;
    impl AsyncWrite for Panics {
        fn poll_write(
            self: Pin<&mut Self>,
            _: &mut Context<'_>,
            _: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            panic!("writer panic")
        }
        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
        fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }
    let sse = SseWriter::new(Box::new(Panics)).unwrap();
    let failure = sse.send("start", &json!({})).await.unwrap_err();
    assert_eq!(failure.event, "start");
    assert_eq!(failure.source.to_string(), "SSE writer stopped");
    let failure = sse.send("summary", &json!({})).await.unwrap_err();
    assert_eq!(failure.event, "summary");
    assert_eq!(failure.source.to_string(), "SSE writer stopped");
}

#[tokio::test]
async fn sse_connects_to_cli_sockets_and_closes_before_finishing() {
    use tokio::io::AsyncReadExt;
    async fn exchange(sse: Arc<SseWriter>, mut accepted: impl tokio::io::AsyncRead + Unpin) {
        sse.send("start", &json!({"name": "socket"})).await.unwrap();
        sse.close().await;
        let mut text = String::new();
        accepted.read_to_string(&mut text).await.unwrap();
        assert_eq!(text, "event: start\ndata: {\"name\":\"socket\"}\n\n");
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let sse = prepare_sse(Some(SseEndpoint::Tcp(address)))
        .await
        .unwrap()
        .unwrap();
    exchange(sse, listener.accept().await.unwrap().0).await;
    #[cfg(unix)]
    {
        let path = std::env::temp_dir().join(format!("bt-sse-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        let sse = prepare_sse(Some(SseEndpoint::Unix(path.clone())))
            .await
            .unwrap()
            .unwrap();
        exchange(sse, listener.accept().await.unwrap().0).await;
        std::fs::remove_file(&path).unwrap();
    }
}

#[tokio::test]
async fn sse_connection_failures_name_their_transport() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap().to_string();
    drop(listener);
    assert!(matches!(
        prepare_sse(Some(SseEndpoint::Tcp(address))).await,
        Err(BtInitError::Sse {
            transport: "TCP",
            ..
        })
    ));
    #[cfg(unix)]
    assert!(matches!(
        prepare_sse(Some(SseEndpoint::Unix(
            std::env::temp_dir().join("bt-sse-missing.sock")
        )))
        .await,
        Err(BtInitError::Sse {
            transport: "Unix socket",
            ..
        })
    ));
}

#[tokio::test]
async fn panicked_run_closes_its_cli_entry_before_the_next_run() {
    use futures::FutureExt;
    let output = Buffer::default();
    let sse = SseWriter::new(Box::new(output.clone())).unwrap();
    let mut runner = local_reported_runner(local_config(false), sse);
    let mut panicking = local_options(false);
    panicking.source =
        crate::eval::CaseSource::from_stream(futures::stream::poll_fn(|_| panic!("source panic")));
    let first = runner.eval("project", panicking);
    let mut next = local_options(false);
    next.name = "next".into();
    let second = runner.eval("project", next);
    assert!(std::panic::AssertUnwindSafe(first)
        .catch_unwind()
        .await
        .is_err());
    second.await.unwrap();
    assert!(!runner.finish().await.unwrap());
    let text = String::from_utf8(output.0.lock().unwrap().clone()).unwrap();
    let events: Vec<_> = text
        .split("\n\n")
        .filter(|event| !event.is_empty())
        .collect();
    let names: Vec<_> = events
        .iter()
        .map(|event| event.lines().next().unwrap())
        .collect();
    assert_eq!(
        names,
        [
            "event: start",
            "event: error",
            "event: start",
            "event: summary"
        ]
    );
    assert!(events[1].contains("did not finish"));
    assert!(events[3].contains("next"));
}

/// Fail a stalled ordering or shutdown test instead of hanging the test binary.
async fn within<T>(test: impl std::future::Future<Output = T>) -> T {
    tokio::time::timeout(std::time::Duration::from_secs(30), test)
        .await
        .expect("test did not finish within 30 seconds")
}
fn quiet_options(input: usize) -> EvalOpts<usize, usize> {
    let mut opts = local_options(false);
    opts.quiet = true;
    opts.source = vec![super::super::Case {
        input,
        ..Default::default()
    }]
    .into();
    opts
}
fn runner_on(terminate: bool) -> BtEvalRunner {
    let mut config = local_config(terminate);
    config.jsonl = false;
    BtEvalRunner {
        config,
        sse: None,
        client: None,
        session: Session::new(terminate),
        registered_names: Vec::new(),
    }
}
#[tokio::test]
async fn eager_runs_keep_call_order_and_finish_joins_discarded_observers() {
    within(async move {
        crate::runtime::handle().unwrap();
        use crate::eval::{task, EvalDefinition};
        let mut runner = runner_on(false);
        let order = Arc::new(Mutex::new(Vec::new()));
        let entered = Arc::new(tokio::sync::Notify::new());
        let (release, wait) = futures::channel::oneshot::channel();
        let wait = Mutex::new(Some(wait));
        let mut first = quiet_options(1);
        first.definition = EvalDefinition::new(
            Box::new(task({
                let entered = entered.clone();
                let order = order.clone();
                move |input: &usize, _| {
                    let wait = wait.lock().unwrap().take().unwrap();
                    let entered = entered.clone();
                    let order = order.clone();
                    Box::pin(async move {
                        entered.notify_one();
                        wait.await?;
                        order.lock().unwrap().push(*input);
                        Ok(*input)
                    })
                }
            })),
            crate::eval::scorer::unscored(),
        )
        .unwrap();
        let mut second = quiet_options(2);
        second.definition = EvalDefinition::new(
            Box::new(super::super::SimpleFnTask::new({
                let order = order.clone();
                move |input: &usize| {
                    order.lock().unwrap().push(*input);
                    Ok(*input)
                }
            })),
            crate::eval::scorer::unscored(),
        )
        .unwrap();
        let first = runner.eval("project", first);
        let second = runner.eval("project", second);
        assert!(first.is_ok());
        assert!(second.is_ok());
        drop(first);
        drop(second);
        let finished = runner.finish();
        assert!(finished.is_ok());
        entered.notified().await;
        assert!(order.lock().unwrap().is_empty());
        release.send(()).unwrap();
        assert!(finished.await.unwrap());
        assert_eq!(*order.lock().unwrap(), [1, 2]);
    })
    .await;
}
#[tokio::test]
async fn terminate_on_failure_skips_already_admitted_successors_without_reading_sources() {
    within(async move {
        crate::runtime::handle().unwrap();
        use crate::eval::{task, CaseSource, EvalDefinition};
        use std::sync::atomic::{AtomicUsize, Ordering};
        let mut runner = runner_on(true);
        let (release, wait) = futures::channel::oneshot::channel();
        let wait = Mutex::new(Some(wait));
        let mut first = quiet_options(1);
        first.definition = EvalDefinition::new(
            Box::new(task(move |_: &usize, _| {
                let wait = wait.lock().unwrap().take().unwrap();
                Box::pin(async move {
                    wait.await?;
                    anyhow::bail!("case failed")
                })
            })),
            crate::eval::scorer::unscored(),
        )
        .unwrap();
        let reads = Arc::new(AtomicUsize::new(0));
        let mut second = quiet_options(2);
        second.source = CaseSource::from_results({
            let reads = reads.clone();
            (0..1).map(move |input| {
                reads.fetch_add(1, Ordering::SeqCst);
                Ok(super::super::Case {
                    input,
                    ..Default::default()
                })
            })
        });
        let first = runner.eval("project", first);
        let second = runner.eval("project", second);
        assert!(first.is_ok());
        assert!(second.is_ok());
        release.send(()).unwrap();
        let BtEvalError::CaseFailures { summary } = first.await.unwrap_err() else {
            panic!("case failure must retain summary")
        };
        assert_eq!(summary.failed_cases, 1);
        assert!(matches!(second.await, Err(BtEvalError::Stopped)));
        assert_eq!(reads.load(Ordering::SeqCst), 0);
        let later = runner.eval("project", quiet_options(3));
        assert!(later.is_err());
        assert!(matches!(later.await, Err(BtEvalError::Stopped)));
        assert!(!runner.finish().await.unwrap());
    })
    .await;
}
#[tokio::test]
async fn source_failure_keeps_its_typed_partial_summary_at_cli_boundary() {
    within(async move {
        crate::runtime::handle().unwrap();
        use crate::eval::{Case, CaseSource, EvalRunFailure};
        let mut runner = runner_on(true);
        let mut opts = quiet_options(1);
        opts.max_concurrency = Some(1);
        opts.source = CaseSource::from_results(vec![
            Ok(Case {
                input: 1,
                ..Default::default()
            }),
            Err(anyhow::anyhow!("source failed")),
        ]);
        let token = runner.eval("project", opts);
        assert!(token.is_ok());
        let BtEvalError::Run(error) = token.await.unwrap_err() else {
            panic!("expected typed run failure")
        };
        assert!(matches!(
            error.failures.as_slice(),
            [EvalRunFailure::Source { case_index: 1, .. }]
        ));
        assert_eq!(error.partial.unwrap().successful_cases, 1);
        assert!(!runner.finish().await.unwrap());
    })
    .await;
}
#[tokio::test]
async fn finish_closes_sse_before_publication_even_when_its_observer_is_dropped() {
    within(async move {
        crate::runtime::handle().unwrap();
        use std::sync::atomic::{AtomicBool, Ordering};
        struct Close {
            output: Buffer,
            closed: Arc<AtomicBool>,
            notice: Option<tokio::sync::oneshot::Sender<()>>,
        }
        impl AsyncWrite for Close {
            fn poll_write(
                mut self: Pin<&mut Self>,
                cx: &mut Context<'_>,
                bytes: &[u8],
            ) -> Poll<std::io::Result<usize>> {
                Pin::new(&mut self.output).poll_write(cx, bytes)
            }
            fn poll_flush(
                mut self: Pin<&mut Self>,
                cx: &mut Context<'_>,
            ) -> Poll<std::io::Result<()>> {
                Pin::new(&mut self.output).poll_flush(cx)
            }
            fn poll_shutdown(
                mut self: Pin<&mut Self>,
                cx: &mut Context<'_>,
            ) -> Poll<std::io::Result<()>> {
                Pin::new(&mut self.output).poll_shutdown(cx)
            }
        }
        impl Drop for Close {
            fn drop(&mut self) {
                self.closed.store(true, Ordering::SeqCst);
                let _ = self.notice.take().unwrap().send(());
            }
        }
        for discard in [true, false] {
            let closed = Arc::new(AtomicBool::new(false));
            let (notice, closing) = tokio::sync::oneshot::channel();
            let sse = SseWriter::new(Box::new(Close {
                output: Buffer::default(),
                closed: closed.clone(),
                notice: Some(notice),
            }))
            .unwrap();
            let mut runner = local_reported_runner(local_config(false), sse);
            drop(runner.eval("project", quiet_options(1)));
            let finish = runner.finish();
            assert!(finish.is_ok());
            if discard {
                drop(finish);
                closing.await.unwrap();
            } else {
                assert!(finish.await.unwrap());
            }
            assert!(closed.load(Ordering::SeqCst));
        }
    })
    .await;
}

#[tokio::test]
async fn panic_retires_cli_order_and_finish_still_joins() {
    within(async move {
        use futures::FutureExt;
        let mut runner = runner_on(true);
        let mut options = quiet_options(1);
        // Task and scorer panics become case errors, so panic in the source.
        options.source = crate::eval::CaseSource::from_stream(futures::stream::poll_fn(
            |_| -> std::task::Poll<Option<Result<crate::eval::Case<usize, usize>, _>>> {
                panic!("source panic")
            },
        ));
        let first = runner.eval("project", options);
        let second = runner.eval("project", quiet_options(2));
        assert!(std::panic::AssertUnwindSafe(first)
            .catch_unwind()
            .await
            .is_err());
        assert!(matches!(second.await, Err(BtEvalError::Stopped)));
        assert!(!runner.finish().await.unwrap());
    })
    .await;
}
