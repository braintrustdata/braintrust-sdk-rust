// This binary uses only the process-wide runtime fixture.
#[allow(dead_code)]
mod support;
use braintrust_sdk_rust::eval::*;
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

struct Input(usize);
struct Output(usize);
fn options(
    task: Box<dyn Task<Input, Output>>,
    scorers: Vec<Box<dyn Scorer<Input, Output>>>,
) -> EvalOpts<Input, Output> {
    support::use_dedicated_runtime();
    EvalOpts::builder()
        .name("blocking".into())
        .source(vec![Case::builder().input(Input(3)).expected(Output(6)).build()].into())
        .definition(EvalDefinition::new(task, scorers).unwrap())
        .quiet(true)
        .build()
}

#[tokio::test(flavor = "current_thread")]
async fn synchronous_task_runs_off_the_async_executor_and_preserves_shared_hooks_without_clones() {
    let worker = std::thread::current().id();
    let entered = Arc::new(tokio::sync::Notify::new());
    let started = entered.clone();
    let (release, waiting) = std::sync::mpsc::channel();
    let waiting = Mutex::new(waiting);
    let blocking = SyncFnTask::new(move |input: &Input, hooks: &TaskHooks<'_, Input, Output>| {
        assert_ne!(std::thread::current().id(), worker);
        hooks.add_metadata("blocking", serde_json::json!(true));
        hooks.add_tag("from-blocking");
        started.notify_one();
        waiting
            .lock()
            .unwrap()
            .recv_timeout(Duration::from_secs(2))?;
        Ok(Output(input.0 + hooks.expected().unwrap().0))
    });
    // An async evaluation on the SDK's single-thread runtime releases the
    // callback. It can only run if the synchronous task is not blocking that
    // runtime's thread, so the run would time out if it were.
    let releaser = task(move |_: &Input, _: &TaskHooks<'_, Input, Output>| {
        let entered = entered.clone();
        let release = release.clone();
        Box::pin(async move {
            entered.notified().await;
            release.send(())?;
            Ok(Output(0))
        })
    });
    let releasing = run(options(Box::new(releaser), support::unscored()));
    let summary = run(options(Box::new(blocking), support::unscored()))
        .await
        .unwrap();
    assert!(releasing.await.unwrap().results()[0].errors().is_empty());
    assert!(summary.results()[0].errors().is_empty());
    assert_eq!(summary.results()[0].output().unwrap().0, 9);
    assert_eq!(summary.results()[0].metadata().unwrap()["blocking"], true);
    assert_eq!(summary.results()[0].tags().unwrap(), &["from-blocking"]);
}

#[tokio::test(flavor = "current_thread")]
async fn synchronous_scorers_run_concurrently_and_keep_definition_order_without_clones() {
    let worker = std::thread::current().id();
    let (entered, mut arrivals) = tokio::sync::mpsc::unbounded_channel();
    let mut releases = Vec::new();
    let mut scorers: Vec<Box<dyn Scorer<Input, Output>>> = Vec::new();
    for name in ["first", "second"] {
        let entered = entered.clone();
        let (release, waiting) = std::sync::mpsc::channel();
        releases.push(release);
        let waiting = Mutex::new(waiting);
        scorers.push(Box::new(SyncFnScorer::new(
            name,
            move |args: ScorerArgs<'_, Input, Output>| {
                assert_ne!(std::thread::current().id(), worker);
                assert_eq!(args.input().0, 3);
                assert_eq!(args.output().0, 6);
                assert_eq!(args.expected().unwrap().0, 6);
                entered.send(name).unwrap();
                waiting
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(2))?;
                Ok(vec![Score::new(name, 1.0)])
            },
        )));
    }
    let task = SimpleFnTask::new(|input: &Input| Ok(Output(input.0 * 2)));
    let token = run(options(Box::new(task), scorers));
    let mut names = vec![
        arrivals.recv().await.unwrap(),
        arrivals.recv().await.unwrap(),
    ];
    names.sort();
    assert_eq!(names, ["first", "second"]);
    for release in releases.into_iter().rev() {
        release.send(()).unwrap();
    }
    let summary = token.await.unwrap();
    assert!(summary.results()[0].errors().is_empty());
    assert_eq!(
        summary.results()[0]
            .scores()
            .iter()
            .map(|score| score.name())
            .collect::<Vec<_>>(),
        ["first", "second"]
    );
}

#[tokio::test]
async fn synchronous_panics_become_case_errors_and_later_cases_continue() {
    support::use_dedicated_runtime();
    let opts = EvalOpts::builder()
        .name("panic".into())
        .source(
            (0..2)
                .map(|input| Case::builder().input(input).build())
                .collect::<Vec<Case<usize, usize>>>()
                .into(),
        )
        .definition(
            EvalDefinition::new(
                Box::new(SimpleFnTask::new(|input: &usize| {
                    if *input == 0 {
                        panic!("synchronous application panic");
                    }
                    Ok(*input)
                })),
                support::unscored(),
            )
            .unwrap(),
        )
        .quiet(true)
        .build();
    let summary = run(opts).await.unwrap();
    assert_eq!(summary.failed_cases(), 1);
    assert_eq!(summary.successful_cases(), 1);
    let [CaseError::Task { source, .. }] = summary.results()[0].errors() else {
        panic!("expected task error")
    };
    assert!(source.to_string().contains("synchronous application panic"));
    assert_eq!(summary.results()[1].output().copied(), Some(1));
}
