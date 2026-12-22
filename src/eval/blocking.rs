//! Isolate user callbacks from delivery encoding, DNS, and other runtime work.
use std::future::Future;

tokio::task_local! {
    /// Set while driving an evaluation started from a synchronous callback.
    static NESTED: bool;
}

/// Drive an evaluation, noting whether it was started from a synchronous
/// evaluation callback. That callback may hold a blocking pool thread while
/// it waits for this evaluation, so this evaluation's own synchronous
/// callbacks each get a dedicated thread instead of waiting for the pool.
/// Preserve this context for evaluations started by its async callbacks.
/// Call this where the evaluation is started, on the caller's thread.
pub(crate) fn scope<F: Future>(evaluation: F) -> impl Future<Output = F::Output> {
    let nested = crate::completion::blocking_waits_allowed()
        || NESTED.try_with(|nested| *nested).unwrap_or(false);
    NESTED.scope(nested, evaluation)
}

pub(crate) async fn invoke<T: Send + 'static>(
    work: impl FnOnce() -> anyhow::Result<T> + Send + 'static,
) -> anyhow::Result<T> {
    let runtime = crate::runtime::handle()?;
    let call = move || {
        let _entered = runtime.enter();
        // This thread never drives the runtime, so the callback may wait for
        // SDK completions even though the runtime's context is entered.
        crate::completion::allow_blocking_waits(|| {
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(work))
        })
    };
    // Dropping the task cancels work still queued for the pool. Running
    // closures retain their owned data until they return; synchronous
    // application code cannot be interrupted.
    let called = if NESTED.try_with(|nested| *nested).unwrap_or(false) {
        dedicated(call).await?
    } else {
        ::blocking::unblock(call).await
    };
    called.map_err(panicked)?
}

/// Run `call` on a new thread, which starts at once rather than waiting for
/// a pool thread.
async fn dedicated<T: Send + 'static>(
    call: impl FnOnce() -> T + Send + 'static,
) -> anyhow::Result<T> {
    let (sender, receiver) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name("braintrust-eval-callback".into())
        .spawn(move || {
            let _ = sender.send(call());
        })?;
    receiver
        .await
        .map_err(|_| anyhow::anyhow!("evaluation callback thread ended without a result"))
}

/// Run an async callback, turning a panic while creating or polling its
/// future into an error, like a panic in a synchronous callback.
pub(crate) async fn invoke_async<'a, T, F>(start: impl FnOnce() -> F) -> anyhow::Result<T>
where
    F: std::future::Future<Output = anyhow::Result<T>> + 'a,
{
    use futures::FutureExt;
    let future = std::panic::catch_unwind(std::panic::AssertUnwindSafe(start)).map_err(panicked)?;
    std::panic::AssertUnwindSafe(future)
        .catch_unwind()
        .await
        .map_err(panicked)?
}

pub(crate) fn panicked(payload: Box<dyn std::any::Any + Send>) -> anyhow::Error {
    let message = payload
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("non-string panic payload");
    anyhow::anyhow!("evaluation callback panicked: {message}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };

    #[tokio::test]
    async fn callbacks_keep_the_selected_tokio_context_for_spawns_and_timers() {
        let expected = crate::runtime::handle().unwrap().id();
        let observed = invoke(move || {
            assert_eq!(tokio::runtime::Handle::current().id(), expected);
            let timer = tokio::time::sleep(std::time::Duration::from_millis(1));
            let task = tokio::spawn(async move {
                timer.await;
                tokio::runtime::Handle::current().id()
            });
            Ok(futures::executor::block_on(task)?)
        })
        .await
        .unwrap();
        assert_eq!(observed, expected);
    }

    #[tokio::test]
    async fn callbacks_can_wait_for_sdk_completions() {
        let observed = invoke(|| {
            let pending = crate::operation::submit(async {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                Ok::<_, crate::ExecutionError>(7)
            });
            let timed = crate::operation::submit(async { Ok::<_, crate::ExecutionError>(8) });
            Ok((
                pending.blocking_wait()?,
                timed.blocking_wait_timeout(std::time::Duration::from_secs(5))?,
            ))
        })
        .await
        .unwrap();
        assert_eq!(observed, (7, 8));
        // The permission ends with the callback.
        let (_sender, pending) = crate::Completion::<(), crate::ExecutionError>::pair();
        assert!(matches!(
            pending.blocking_wait(),
            Err(crate::BlockingWaitError::InRuntime)
        ));
    }

    #[tokio::test]
    async fn async_callback_panics_become_errors() {
        let created =
            invoke_async(|| -> std::future::Ready<anyhow::Result<()>> { panic!("while creating") })
                .await
                .unwrap_err();
        assert!(created.to_string().contains("while creating"));
        let polled = invoke_async(|| async {
            tokio::task::yield_now().await;
            if true {
                panic!("while polling");
            }
            Ok(())
        })
        .await
        .unwrap_err();
        assert!(polled.to_string().contains("while polling"));
    }

    #[test]
    fn nested_evals_across_async_callbacks_finish_with_one_pool_thread() {
        // Limit the ecosystem pool in an isolated process, as below.
        if std::env::var_os("BT_EVAL_NESTED_CHILD").is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "eval::blocking::tests::nested_evals_across_async_callbacks_finish_with_one_pool_thread", "--nocapture"])
                .env("BT_EVAL_NESTED_CHILD", "1")
                .env("BLOCKING_MAX_THREADS", "1")
                .output().unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        use crate::eval::{Case, EvalDefinition, EvalOpts, SyncFnTask, TaskHooks};
        fn options(task: impl crate::eval::Task<usize, usize> + 'static) -> EvalOpts<usize, usize> {
            EvalOpts::builder()
                .name("nested".into())
                .source(vec![Case::builder().input(1).build()].into())
                .definition(
                    EvalDefinition::new(
                        Box::new(task),
                        vec![Box::new(crate::eval::scorer(
                            "unscored",
                            |_: crate::eval::ScorerArgs<'_, usize, usize>| {
                                Box::pin(async { Ok(Vec::new()) })
                            },
                        ))],
                    )
                    .unwrap(),
                )
                .quiet(true)
                .build()
        }
        // The outer task holds the only pool thread while waiting for an
        // async task that awaits another synchronous evaluation.
        let outer = SyncFnTask::new(|input: &usize, _: &TaskHooks<'_, usize, usize>| {
            let middle = crate::eval::task(|_: &usize, _: &TaskHooks<'_, usize, usize>| {
                Box::pin(async {
                    let inner =
                        SyncFnTask::new(|input: &usize, _: &TaskHooks<'_, usize, usize>| {
                            Ok(input + 1)
                        });
                    let summary = crate::eval::run(options(inner)).await?;
                    let result = &summary.results()[0];
                    anyhow::ensure!(result.errors().is_empty(), "innermost evaluation failed");
                    Ok(result.output().copied().unwrap_or_default())
                })
            });
            let summary = crate::eval::run(options(middle))
                .blocking_wait_timeout(std::time::Duration::from_secs(5))
                .map_err(|error| anyhow::anyhow!("inner evaluation: {error}"))?;
            let result = &summary.results()[0];
            anyhow::ensure!(result.errors().is_empty(), "inner evaluation failed");
            Ok(input + result.output().copied().unwrap_or_default())
        });
        let summary = crate::eval::run(options(outer))
            .blocking_wait_timeout(std::time::Duration::from_secs(10))
            .unwrap_or_else(|error| panic!("outer evaluation: {error}"));
        let result = &summary.results()[0];
        assert!(result.errors().is_empty(), "{:?}", result.errors());
        assert_eq!(result.output(), Some(&3));
    }

    #[test]
    fn dropping_an_invocation_cancels_queued_work_before_it_can_start() {
        // Limit the ecosystem pool in an isolated process, without changing
        // capacity for other unit tests executing callbacks concurrently.
        if std::env::var_os("BT_EVAL_BLOCKING_QUEUE_CHILD").is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "eval::blocking::tests::dropping_an_invocation_cancels_queued_work_before_it_can_start", "--nocapture"])
                .env("BT_EVAL_BLOCKING_QUEUE_CHILD", "1")
                .env("BLOCKING_MAX_THREADS", "1")
                .output().unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        let (release, waiting) = std::sync::mpsc::channel();
        let (entered, started) = std::sync::mpsc::channel();
        let occupied = ::blocking::unblock(move || {
            entered.send(()).unwrap();
            waiting
                .recv_timeout(std::time::Duration::from_secs(3))
                .unwrap();
        });
        started
            .recv_timeout(std::time::Duration::from_secs(3))
            .unwrap();
        let called = Arc::new(AtomicBool::new(false));
        futures::executor::block_on(async {
            {
                let called = called.clone();
                let callback = invoke(move || {
                    called.store(true, Ordering::SeqCst);
                    Ok(())
                });
                futures::pin_mut!(callback);
                assert!(futures::poll!(callback).is_pending());
            }
            release.send(()).unwrap();
            occupied.await;
            ::blocking::unblock(|| ()).await;
        });
        assert!(!called.load(Ordering::SeqCst));
    }
}
