mod support;
use braintrust_sdk_rust::{eval::*, BraintrustClient, SpanLog};
use std::{
    future::IntoFuture,
    sync::{Arc, Mutex},
    time::Duration,
};
use support::MockServer;
use wiremock::{
    matchers::{method, path},
    Mock, ResponseTemplate,
};

fn options<I: Send + Sync + 'static, O: Send + Sync + 'static>(
    definition: EvalDefinition<I, O>,
    cases: Vec<Case<I, O>>,
) -> EvalOpts<I, O> {
    support::use_dedicated_runtime();
    EvalOpts::builder()
        .name("eager".into())
        .definition(definition)
        .source(cases.into())
        .quiet(true)
        .build()
}

async fn client(server: &MockServer) -> BraintrustClient {
    for (endpoint, body) in [
        (
            "/api/apikey/login",
            serde_json::json!({"org_info":[{"id":"org","name":"org"}]}),
        ),
        (
            "/api/project/register",
            serde_json::json!({"project":{"id":"project"}}),
        ),
        ("/logs3", serde_json::json!({})),
    ] {
        Mock::given(method("POST"))
            .and(path(endpoint))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(server)
            .await;
    }
    Mock::given(method("GET"))
        .and(path("/version"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
        .mount(server)
        .await;
    BraintrustClient::builder()
        .app_url(server.uri())
        .api_url(server.uri())
        .api_key("token")
        .default_project("project")
        .blocking_login(true)
        .build()
        .await
        .unwrap()
}

#[test]
fn local_runs_from_a_plain_thread_without_serialization_clone_or_debug() {
    struct Input(usize);
    struct Output(usize);
    let definition = EvalDefinition::new(
        Box::new(SimpleFnTask::new(|input: &Input| Ok(Output(input.0 * 2)))),
        vec![],
    )
    .unwrap();
    let token = run(options(
        definition,
        vec![Case::builder().input(Input(3)).build()],
    ));
    assert!(token.is_ok());
    let result = futures::executor::block_on(token.into_future()).unwrap();
    assert!(result.results()[0].span_id().is_none());
    let output = result
        .into_results()
        .into_iter()
        .next()
        .unwrap()
        .into_output()
        .unwrap();
    assert_eq!(output.0, 6);
}

#[test]
fn dropping_the_observer_keeps_the_source_and_callbacks_running() {
    let (done, observed) = std::sync::mpsc::channel();
    let definition = EvalDefinition::new(
        Box::new(SimpleFnTask::new(move |input: &usize| {
            done.send(*input).unwrap();
            Ok(*input)
        })),
        vec![],
    )
    .unwrap();
    let token = run(options(definition, vec![Case::builder().input(7).build()]));
    assert!(token.is_ok());
    drop(token);
    assert_eq!(observed.recv_timeout(Duration::from_secs(3)).unwrap(), 7);
}

#[test]
fn invalid_options_return_an_immediate_config_error() {
    let opts = EvalOpts::builder()
        .name("eager".into())
        .definition(
            EvalDefinition::new(
                Box::new(SimpleFnTask::new(|input: &usize| Ok(input * 2))),
                vec![],
            )
            .unwrap(),
        )
        .source(vec![Case::builder().input(3).build()].into())
        .quiet(true)
        .max_concurrency(0)
        .build();
    let token = run(opts);
    assert!(token.is_err());
    let error = futures::executor::block_on(token.into_future()).unwrap_err();
    assert!(matches!(
        error.failures(),
        [EvalRunFailure::Config(EvalConfigError::ZeroConcurrency)]
    ));
    assert!(error.partial().is_none());
}

#[tokio::test(flavor = "current_thread")]
async fn synchronous_callbacks_can_wait_for_recording_without_blocking_delivery() {
    let server = MockServer::start().await;
    let client = client(&server).await;
    let worker = std::thread::current().id();
    let all_started = Arc::new(std::sync::Barrier::new(4));
    let timer = tokio::runtime::Handle::current();
    let callback = SyncFnTask::new(move |input: &usize, hooks: &TaskHooks<'_, usize, usize>| {
        assert_ne!(std::thread::current().id(), worker);
        all_started.wait();
        let completion = hooks
            .span()
            .unwrap()
            .log(
                SpanLog::builder()
                    .metadata(
                        serde_json::json!({"sync_write": true})
                            .as_object()
                            .unwrap()
                            .clone(),
                    )
                    .build(),
            )
            .into_future();
        // A test-runtime timer releases blocked callbacks on the broken path,
        // so the regression reports a failure instead of hanging the process.
        let wait = {
            let _entered = timer.enter();
            tokio::time::timeout(Duration::from_secs(2), completion)
        };
        futures::executor::block_on(wait)??;
        Ok(*input)
    });
    let token = client.eval(options(
        EvalDefinition::new(Box::new(callback), vec![]).unwrap(),
        (0..4).map(|_| Case::builder().input(9).build()).collect(),
    ));
    let summary = token.await.unwrap();
    assert_eq!(summary.total_cases(), 4);
    assert_eq!(summary.failed_cases(), 0, "{:?}", summary.results());
    assert!(summary
        .results()
        .iter()
        .all(|result| result.output() == Some(&9)));
    client.shutdown(Duration::from_secs(5)).await.unwrap();
}

#[test]
fn options_reporter_overrides_quiet_and_observes_local_results() {
    struct Reporter(Arc<Mutex<Vec<String>>>);
    // Deliberately no Serialize or Clone on local output.
    struct Output(usize);
    impl EvalReporter<usize, Output> for Reporter {
        fn started(&mut self, name: &str) {
            self.0.lock().unwrap().push(name.into());
        }
        fn case_finished(&mut self, index: usize, result: &EvalResult<usize, Output>) {
            self.0
                .lock()
                .unwrap()
                .push(format!("{index}:{}", result.output().unwrap().0));
        }
        fn finished(&mut self, summary: &EvalSummary<usize, Output>) {
            self.0
                .lock()
                .unwrap()
                .push(format!("done:{}", summary.total_cases()));
        }
    }
    let events = Arc::new(Mutex::new(vec![]));
    let opts = options(
        EvalDefinition::new(
            Box::new(SimpleFnTask::new(|input: &usize| Ok(Output(input * 2)))),
            vec![],
        )
        .unwrap(),
        vec![Case::builder().input(3).build()],
    )
    .with_reporter(Reporter(events.clone()));
    futures::executor::block_on(run(opts).into_future()).unwrap();
    assert_eq!(*events.lock().unwrap(), ["eager", "0:6", "done:1"]);
}
