//! Isolate user callbacks from delivery encoding, DNS, and other runtime work.
pub(crate) async fn invoke<T: Send + 'static>(
    work: impl FnOnce() -> anyhow::Result<T> + Send + 'static,
) -> anyhow::Result<T> {
    let runtime = crate::runtime::handle()?;
    // Dropping the task cancels queued work. Running closures retain their owned
    // data until they return; synchronous application code cannot be interrupted.
    ::blocking::unblock(move || {
        let _entered = runtime.enter();
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(work))
    })
    .await
    .map_err(|payload| {
        let message = payload
            .downcast_ref::<&str>()
            .copied()
            .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
            .unwrap_or("non-string panic payload");
        anyhow::anyhow!("evaluation callback panicked: {message}")
    })?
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
