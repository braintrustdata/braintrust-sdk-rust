use super::*;
use crate::log_queue::{Credential, LogQueue, LogQueueConfig};
use crate::LoginState;
fn queue() -> LogQueue {
    LogQueue::new(
        LogQueueConfig::default(),
        LoginState::new(),
        crate::http::build_http_client(std::time::Duration::from_secs(1), None, None).unwrap(),
        "http://localhost".parse().unwrap(),
        "http://localhost".parse().unwrap(),
    )
}
#[tokio::test]
async fn barriers_cover_only_work_accepted_before_them() {
    let engine = Engine::manual(ServiceConfig::default());
    let a = queue();
    let b = queue();
    engine.submit(a.core.clone(), SubmitCommand::test_row("covered"));
    let barrier = engine.barrier(&a.core.observation);
    engine.submit(a.core.clone(), SubmitCommand::test_row("later"));
    engine.submit(b.core.clone(), SubmitCommand::test_row("unrelated"));
    let jobs = engine.take_jobs();
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].1.len(), 3);
    assert!(engine.take_jobs().is_empty(), "the partition is in flight");
    a.core.observation.finish(jobs[0].1[0].sequence, None, 0, 0);
    assert_eq!(barrier.await.unwrap().delivered(), 1);
    assert_eq!(a.core.observation.len(), 1);
}
#[test]
fn accepting_work_freezes_routing_before_later_login_discovery() {
    let engine = Engine::manual(ServiceConfig::default());
    let queue = queue();
    engine.submit(queue.core.clone(), SubmitCommand::test_row("first"));
    queue.core.login_state.set(
        "token".into(),
        "org".into(),
        "name".into(),
        "http://discovered.example".into(),
        "http://localhost".into(),
    );
    let jobs = engine.take_jobs();
    assert_eq!(jobs[0].0.route.endpoint, "http://localhost/");
    assert_eq!(jobs[0].0.org_name, None);
}
fn http_queue(server: &wiremock::MockServer, max_items: usize) -> LogQueue {
    LogQueue::new(
        LogQueueConfig::builder().batch_max_items(max_items).build(),
        LoginState::new(),
        crate::http::build_http_client(std::time::Duration::from_secs(30), None, None).unwrap(),
        server.uri().parse().unwrap(),
        server.uri().parse().unwrap(),
    )
}

#[tokio::test]
async fn compatible_facades_share_uploads_with_independent_barriers() {
    use wiremock::{
        matchers::{method, path},
        Mock, MockServer, ResponseTemplate,
    };
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/logs3"))
        .respond_with(ResponseTemplate::new(200).set_body_string("{}"))
        .expect(1)
        .mount(&server)
        .await;
    let engine = Engine::manual(ServiceConfig::default());
    let a = http_queue(&server, 100);
    let b = http_queue(&server, 100);
    engine.submit(a.core.clone(), SubmitCommand::test_row("a"));
    engine.submit(b.core.clone(), SubmitCommand::test_row("b"));
    let x = engine.barrier(&a.core.observation);
    let y = engine.barrier(&b.core.observation);
    let jobs = engine.take_jobs();
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].1.len(), 2);
    for (key, entries) in jobs {
        engine.clone().process_job(key, entries, None).await;
    }
    x.await.unwrap();
    y.await.unwrap();
    let state = engine.intake.lock().unwrap();
    assert!(state.records.is_empty());
    assert!(state.partitions.is_empty());
}

#[tokio::test]
async fn shared_split_failures_report_partial_delivery_to_each_owner() {
    use wiremock::{
        matchers::{method, path},
        Mock, MockServer, Request, ResponseTemplate,
    };
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/logs3"))
        .respond_with(|request: &Request| {
            let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
            if body["rows"].as_array().unwrap().len() > 1 {
                ResponseTemplate::new(413)
            } else if body["rows"][0]["id"] == "a" {
                ResponseTemplate::new(200).set_body_string("{}")
            } else {
                ResponseTemplate::new(400)
            }
        })
        .mount(&server)
        .await;
    let engine = Engine::manual(ServiceConfig::default());
    let a = http_queue(&server, 100);
    let b = http_queue(&server, 100);
    engine.submit(a.core.clone(), SubmitCommand::test_row("a"));
    engine.submit(b.core.clone(), SubmitCommand::test_row("b"));
    let x = engine.barrier(&a.core.observation);
    let y = engine.barrier(&b.core.observation);
    for (key, entries) in engine.take_jobs() {
        engine.clone().process_job(key, entries, None).await;
    }
    assert!(x.await.is_err());
    assert!(y.await.is_err());
    assert_eq!(a.dropped_rows().upload_failed, 0);
    assert_eq!(b.dropped_rows().upload_failed, 1);
}

#[tokio::test]
async fn failure_in_a_different_physical_batch_does_not_fail_a_successful_owner() {
    use wiremock::{
        matchers::{method, path},
        Mock, MockServer, Request, ResponseTemplate,
    };
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/logs3"))
        .respond_with(|request: &Request| {
            let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
            if body["rows"][0]["id"] == "a" {
                ResponseTemplate::new(200).set_body_string("{}")
            } else {
                ResponseTemplate::new(400)
            }
        })
        .mount(&server)
        .await;
    let engine = Engine::manual(ServiceConfig::default());
    let a = http_queue(&server, 1);
    let b = http_queue(&server, 1);
    engine.submit(a.core.clone(), SubmitCommand::test_row("a"));
    engine.submit(b.core.clone(), SubmitCommand::test_row("b"));
    let x = engine.barrier(&a.core.observation);
    let y = engine.barrier(&b.core.observation);
    for (key, entries) in engine.take_jobs() {
        engine.clone().process_job(key, entries, None).await;
    }
    x.await.unwrap();
    assert!(y.await.is_err());
    assert_eq!(a.dropped_rows().upload_failed, 0);
    assert_eq!(b.dropped_rows().upload_failed, 1);
}
#[tokio::test]
async fn a_failed_project_registration_is_attempted_once_per_job() {
    use wiremock::{
        matchers::{method, path},
        Mock, MockServer, ResponseTemplate,
    };
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/project/register"))
        .respond_with(ResponseTemplate::new(403))
        .expect(1)
        .mount(&server)
        .await;
    let engine = Engine::manual(ServiceConfig::default());
    let queue = http_queue(&server, 100);
    for i in 0..20 {
        engine.submit(
            queue.core.clone(),
            SubmitCommand::test_named_span(&format!("row-{i}"), "forbidden"),
        );
    }
    let flush = engine.barrier(&queue.core.observation);
    let jobs = engine.take_jobs();
    assert_eq!(jobs.len(), 1);
    for (key, entries) in jobs {
        engine.clone().process_job(key, entries, None).await;
    }
    assert!(flush.await.is_err());
    assert_eq!(queue.dropped_rows().preparation_failed, 20);
}

#[tokio::test]
async fn rotated_tokens_in_one_org_reuse_the_project_registration() {
    use wiremock::{
        matchers::{method, path},
        Mock, MockServer, ResponseTemplate,
    };
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/project/register"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"project":{"id":"resolved"}})),
        )
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/logs3"))
        .respond_with(ResponseTemplate::new(200).set_body_string("{}"))
        .expect(2)
        .mount(&server)
        .await;
    let engine = Engine::manual(ServiceConfig::default());
    let queue = http_queue(&server, 100);
    for token in ["first-token", "rotated-token"] {
        let mut command = SubmitCommand::test_named_span(token, "rotation-project");
        command.credential = Credential::token_value(token.into());
        engine.submit(queue.core.clone(), command);
        let flush = engine.barrier(&queue.core.observation);
        for (key, entries) in engine.take_jobs() {
            engine.clone().process_job(key, entries, None).await;
        }
        flush.await.unwrap();
    }
}

#[tokio::test]
async fn transient_project_registration_failures_are_retried() {
    use wiremock::{
        matchers::{method, path},
        Mock, MockServer, ResponseTemplate,
    };
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/project/register"))
        .respond_with(ResponseTemplate::new(503))
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/project/register"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"project":{"id":"resolved"}})),
        )
        .with_priority(2)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/logs3"))
        .respond_with(ResponseTemplate::new(200).set_body_string("{}"))
        .expect(1)
        .mount(&server)
        .await;
    let engine = Engine::manual(ServiceConfig::default());
    let queue = http_queue(&server, 100);
    engine.submit(
        queue.core.clone(),
        SubmitCommand::test_named_span("row", "flaky-project"),
    );
    let flush = engine.barrier(&queue.core.observation);
    for (key, entries) in engine.take_jobs() {
        engine.clone().process_job(key, entries, None).await;
    }
    assert_eq!(flush.await.unwrap().delivered(), 1);
}

#[test]
fn project_name_span_reserves_its_row_before_a_raw_update() {
    let queue = queue();
    let engine = Engine::manual(ServiceConfig::default());
    let first = engine.submit(
        queue.core.clone(),
        SubmitCommand::test_named_span("row", "name"),
    );
    engine.submit(
        queue.core.clone(),
        SubmitCommand::test_scoped_row("row", "id", "org"),
    );
    engine.submit(
        queue.core.clone(),
        SubmitCommand::test_scoped_row("independent", "other", "org"),
    );

    let jobs = engine.take_jobs();
    let (name_key, before) = jobs
        .into_iter()
        .find(|(_, rows)| rows[0].sequence == 1)
        .unwrap();
    assert_eq!(before.len(), 1);
    assert!(
        engine.take_jobs().is_empty(),
        "the raw update still waits for the span"
    );
    // A finished write frees the row for its next submission.
    let mut job = Job::new(engine.clone(), name_key, before, None);
    job.report.settle([0]);
    drop(job);
    drop(first);
    let after = engine.take_jobs();
    assert_eq!(after.len(), 1);
    assert_eq!(after[0].1[0].sequence, 2);
}

#[tokio::test]
async fn completed_batch_retires_while_another_batch_is_waiting() {
    use wiremock::{
        matchers::{body_string_contains, method, path},
        Mock, MockServer, ResponseTemplate,
    };

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/logs3"))
        .and(body_string_contains("held"))
        .respond_with(ResponseTemplate::new(200).set_delay(std::time::Duration::from_secs(10)))
        .with_priority(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/logs3"))
        .respond_with(ResponseTemplate::new(200).set_body_string("{}"))
        .with_priority(2)
        .mount(&server)
        .await;

    let a = http_queue(&server, 1);
    let b = http_queue(&server, 1);
    let engine = Engine::manual(ServiceConfig::default());
    engine.submit(a.core.clone(), SubmitCommand::test_row("quick"));
    engine.submit(b.core.clone(), SubmitCommand::test_row("held"));
    let barrier = engine.barrier(&a.core.observation);
    let (key, entries) = engine.take_jobs().pop().unwrap();
    let job = tokio::spawn(engine.clone().process_job(key, entries, None));
    assert_eq!(
        tokio::time::timeout(std::time::Duration::from_secs(2), barrier)
            .await
            .unwrap()
            .unwrap()
            .delivered(),
        1
    );
    job.abort();
    assert!(job.await.unwrap_err().is_cancelled());
}

#[tokio::test]
async fn a_timed_out_owner_is_removed_before_a_shared_batch_uploads() {
    use crate::TokenProvider;
    use wiremock::{
        matchers::{method, path},
        Mock, MockServer, ResponseTemplate,
    };

    struct Gated {
        started: tokio::sync::Notify,
        release: tokio::sync::Notify,
    }
    #[async_trait::async_trait]
    impl TokenProvider for Gated {
        async fn token(&self) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
            self.started.notify_one();
            self.release.notified().await;
            Ok("token".into())
        }
    }

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/logs3"))
        .respond_with(ResponseTemplate::new(200).set_body_string("{}"))
        .expect(1)
        .mount(&server)
        .await;
    let a = http_queue(&server, 10);
    let b = http_queue(&server, 10);
    let engine = Engine::manual(ServiceConfig::default());
    let provider = Arc::new(Gated {
        started: Default::default(),
        release: Default::default(),
    });
    for (queue, id) in [(&a, "expired"), (&b, "active")] {
        let mut row = SubmitCommand::test_row(id);
        row.credential = Credential::Provider(provider.clone());
        engine.submit(queue.core.clone(), row);
    }
    let (key, entries) = engine.take_jobs().pop().unwrap();
    assert_eq!(entries.len(), 2);
    let job = tokio::spawn(engine.clone().process_job(key, entries, None));
    provider.started.notified().await;
    engine.expire(&a.core.observation);
    provider.release.notify_one();
    job.await.unwrap();

    let uploads = server.received_requests().await.unwrap();
    let upload = uploads
        .iter()
        .find(|request| request.url.path() == "/logs3")
        .unwrap();
    let body: serde_json::Value = serde_json::from_slice(&upload.body).unwrap();
    assert_eq!(body["rows"].as_array().unwrap().len(), 1);
    assert_eq!(body["rows"][0]["id"], "active");
}
#[test]
fn global_limits_include_buffered_scopes_and_reject_only_incoming_rows() {
    let engine = Engine::manual(ServiceConfig::builder().max_rows(2).build());
    let a = queue();
    let b = queue();
    engine.submit_many(
        a.core.clone(),
        vec![SubmitCommand::test_row("a1"), SubmitCommand::test_row("a2")],
    );
    engine.submit(b.core.clone(), SubmitCommand::test_row("b"));
    assert_eq!(engine.intake.lock().unwrap().records.len(), 2);
    assert_eq!(a.dropped_rows().queue_full, 0);
    assert_eq!(b.dropped_rows().queue_full, 1);
    assert_eq!(a.core.observation.len(), 2);
    assert_eq!(b.core.observation.len(), 0);
}

#[test]
fn org_budgets_are_shared_across_facades() {
    let engine = Engine::manual(ServiceConfig::builder().max_org_rows(3).build());
    let a = queue();
    let b = queue();
    engine.submit(
        a.core.clone(),
        SubmitCommand::test_scoped_row("a", "p", "org"),
    );
    engine.submit(
        b.core.clone(),
        SubmitCommand::test_scoped_row("same-project", "p", "org"),
    );
    engine.submit(
        b.core.clone(),
        SubmitCommand::test_scoped_row("other-project", "q", "org"),
    );
    engine.submit(
        b.core.clone(),
        SubmitCommand::test_scoped_row("over-org-budget", "r", "org"),
    );
    engine.submit(
        b.core.clone(),
        SubmitCommand::test_scoped_row("other-org", "p", "other"),
    );
    assert_eq!(b.dropped_rows().queue_full, 1);
    assert_eq!(engine.intake.lock().unwrap().records.len(), 4);
}

#[test]
fn racing_producers_share_one_bounded_admission_budget() {
    let engine = Engine::manual(ServiceConfig::builder().max_rows(17).build());
    let queue = queue();
    std::thread::scope(|threads| {
        for _ in 0..8 {
            let engine = engine.clone();
            let core = queue.core.clone();
            threads.spawn(move || {
                for _ in 0..100 {
                    engine.submit(core.clone(), SubmitCommand::test_row("row"));
                }
            });
        }
    });
    assert_eq!(engine.intake.lock().unwrap().records.len(), 17);
    assert_eq!(queue.core.observation.len(), 17);
    assert_eq!(queue.dropped_rows().queue_full, 783);
}

#[tokio::test]
async fn completion_wakes_after_capacity_is_released_and_control_is_unlocked() {
    use futures::task::{waker_ref, ArcWake};
    use std::future::{Future, IntoFuture};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::task::{Context, Poll};
    use wiremock::{
        matchers::{method, path},
        Mock, MockServer, ResponseTemplate,
    };
    struct Reenter {
        engine: Arc<Engine>,
        core: Arc<LogQueueCore>,
        woke: AtomicBool,
    }
    impl ArcWake for Reenter {
        fn wake_by_ref(this: &Arc<Self>) {
            assert!(this.engine.intake.try_lock().is_ok());
            assert!(this
                .engine
                .submit(this.core.clone(), SubmitCommand::test_row("next"))
                .submission()
                .is_ok());
            this.woke.store(true, Ordering::SeqCst);
        }
    }
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/logs3"))
        .respond_with(ResponseTemplate::new(200).set_body_string("{}"))
        .mount(&server)
        .await;
    let queue = http_queue(&server, 1);
    let engine = Engine::manual(ServiceConfig::builder().max_rows(1).build());
    let write = engine.submit(queue.core.clone(), SubmitCommand::test_row("first"));
    let rejected = engine.submit(queue.core.clone(), SubmitCommand::test_row("rejected"));
    assert!(matches!(
        rejected.submission(),
        Err(WriteError::Admission(EnqueueError::Full))
    ));
    assert!(matches!(
        rejected.await,
        Err(WriteError::Admission(EnqueueError::Full))
    ));
    let signal = Arc::new(Reenter {
        engine: engine.clone(),
        core: queue.core.clone(),
        woke: AtomicBool::new(false),
    });
    let waker = waker_ref(&signal);
    let mut completion = Box::pin(write.into_future());
    assert!(matches!(
        completion.as_mut().poll(&mut Context::from_waker(&waker)),
        Poll::Pending
    ));
    let flush = engine.barrier(&queue.core.observation);
    let (key, entries) = engine.take_jobs().pop().unwrap();
    engine.clone().process_job(key, entries, None).await;
    completion.await.unwrap();
    assert!(signal.woke.load(Ordering::SeqCst));
    assert_eq!(flush.await.unwrap().delivered(), 1);
    assert_eq!(engine.intake.lock().unwrap().records.len(), 1);
}

#[test]
fn expired_running_rows_hold_budgets_until_the_job_releases_them() {
    for config in [
        ServiceConfig::builder().max_rows(2).build(),
        ServiceConfig::builder().max_org_rows(2).build(),
    ] {
        let engine = Engine::manual(config);
        let expired = queue();
        let survivor = queue();
        let incoming = queue();
        engine.submit(expired.core.clone(), SubmitCommand::test_row("expired"));
        engine.submit(survivor.core.clone(), SubmitCommand::test_row("survivor"));
        let (key, entries) = engine.take_jobs().pop().unwrap();
        assert_eq!(entries.len(), 2);
        let mut job = Job::new(engine.clone(), key, entries, None);

        engine.expire(&expired.core.observation);
        assert_eq!(engine.intake.lock().unwrap().retained, 2);
        let rejected = engine.submit(incoming.core.clone(), SubmitCommand::test_row("late"));
        assert!(matches!(
            rejected.submission(),
            Err(WriteError::Admission(EnqueueError::Full))
        ));

        job.discard_expired();
        assert_eq!(engine.intake.lock().unwrap().retained, 1);
        assert!(engine
            .submit(incoming.core.clone(), SubmitCommand::test_row("late"))
            .is_ok());
    }
}

#[test]
fn a_dropped_job_requeues_unsettled_rows_ahead_of_later_ones() {
    let engine = Engine::manual(ServiceConfig::default());
    let a = queue();
    engine.submit_many(
        a.core.clone(),
        vec![
            SubmitCommand::test_row("delivered"),
            SubmitCommand::test_row("in-flight"),
            SubmitCommand::test_row("unsent"),
        ],
    );
    let (key, entries) = engine.take_jobs().pop().unwrap();
    engine.submit(a.core.clone(), SubmitCommand::test_row("later"));
    let mut job = Job::new(engine.clone(), key, entries, None);
    // Rows 0 and 1 went in one upload; the request holding row 0 succeeded
    // before the job was dropped, while row 1's was still in flight.
    job.report.uploads.push(crate::log_queue::report::Upload {
        submissions: vec![vec![0], vec![1]].into(),
        delivered: Arc::new(1.into()),
        sent: Arc::default(),
    });
    // As when the job's runtime shuts down mid-upload.
    drop(job);
    assert_eq!(a.core.observation.len(), 3, "only the settled row retired");
    let jobs = engine.take_jobs();
    assert_eq!(jobs.len(), 1, "the partition is free again");
    let sequences: Vec<_> = jobs[0].1.iter().map(|entry| entry.sequence).collect();
    assert_eq!(sequences, [2, 3, 4]);
}

#[test]
fn a_dropped_job_never_resends_an_ingest_key_batch() {
    let engine = Engine::manual(ServiceConfig::default());
    let queue = queue();
    engine.submit_many(
        queue.core.clone(),
        vec![
            SubmitCommand::test_row("in-flight"),
            SubmitCommand::test_row("unsent"),
        ],
    );
    let (key, entries) = engine.take_jobs().pop().unwrap();
    let mut job = Job::new(engine.clone(), key, entries, None);
    for (index, sent) in [(0, true), (1, false)] {
        job.report.uploads.push(crate::log_queue::report::Upload {
            submissions: vec![vec![index]].into(),
            delivered: Arc::default(),
            sent: Arc::new(sent.into()),
        });
    }
    drop(job);
    assert_eq!(queue.dropped_rows().upload_failed, 1);
    let jobs = engine.take_jobs();
    let sequences: Vec<_> = jobs[0].1.iter().map(|entry| entry.sequence).collect();
    assert_eq!(sequences, [2]);
}

#[tokio::test]
async fn merged_rows_complete_all_owners_and_count_ancestor_loss_once() {
    use wiremock::{
        matchers::{method, path},
        Mock, MockServer, ResponseTemplate,
    };
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/logs3"))
        .respond_with(ResponseTemplate::new(400))
        .expect(1)
        .mount(&server)
        .await;
    let engine = Engine::manual(ServiceConfig::default());
    let root = http_queue(&server, 100);
    let a = root.child();
    let b = root.child();
    engine.submit(a.core.clone(), SubmitCommand::test_span(false));
    engine.submit(b.core.clone(), SubmitCommand::test_span(true));
    let x = engine.barrier(&a.core.observation);
    let y = engine.barrier(&b.core.observation);
    let z = engine.barrier(&root.core.observation);
    let jobs = engine.take_jobs();
    assert_eq!(jobs.len(), 1);
    for (key, entries) in jobs {
        engine.clone().process_job(key, entries, None).await;
    }
    assert!(x.await.is_err());
    assert!(y.await.is_err());
    assert!(z.await.is_err());
    assert_eq!(a.dropped_rows().upload_failed, 1);
    assert_eq!(b.dropped_rows().upload_failed, 1);
    assert_eq!(root.dropped_rows().upload_failed, 1);
}

#[test]
fn distinct_known_projects_can_reuse_the_same_row_id() {
    let queue = queue();
    let engine = Engine::manual(ServiceConfig::default());
    for project in ["a", "b"] {
        engine.submit(
            queue.core.clone(),
            SubmitCommand::test_scoped_row("same", project, "org"),
        );
    }
    assert_eq!(engine.take_jobs().len(), 2);
}

#[test]
fn row_retirement_reports_each_waiting_partition_once() {
    let queue = queue();
    let engine = Engine::manual(ServiceConfig::default());
    for _ in 0..128 {
        engine.submit(queue.core.clone(), SubmitCommand::test_row("same"));
    }
    let (_, mut entries) = engine.take_jobs().pop().unwrap();
    assert_eq!(entries.len(), 1);
    let mut intake = engine.intake.lock().unwrap();
    assert_eq!(
        intake.release_row(entries.pop().unwrap().release()).len(),
        1
    );
}

#[tokio::test]
async fn dropping_shutdown_completion_does_not_admit_a_second_drain() {
    let queue = queue();
    let engine = Engine::manual(ServiceConfig::default());
    let scope = &queue.core.observation;
    let write = engine.submit(queue.core.clone(), SubmitCommand::test_row("pending"));
    drop(engine.shutdown(scope, std::time::Duration::from_secs(10)));

    let repeated = engine.shutdown(scope, std::time::Duration::ZERO);
    assert!(matches!(
        repeated.submission(),
        Err(ShutdownError::Admission(EnqueueError::Full))
    ));
    let (_, mut entries) = engine.take_jobs().pop().unwrap();
    engine.retire_entries(vec![(entries.pop().unwrap().release(), None)]);
    write.await.unwrap();
    assert_eq!(
        engine
            .shutdown(scope, std::time::Duration::ZERO)
            .await
            .unwrap()
            .delivered(),
        0
    );
}

#[tokio::test]
async fn upload_timeout_preserves_the_original_error_for_flush_and_write() {
    use wiremock::{
        matchers::{method, path},
        Mock, MockServer, ResponseTemplate,
    };

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/logs3"))
        .respond_with(ResponseTemplate::new(200).set_delay(std::time::Duration::from_secs(1)))
        .mount(&server)
        .await;
    let queue = LogQueue::new(
        LogQueueConfig::builder().num_retries(0).build(),
        LoginState::new(),
        crate::http::build_http_client(std::time::Duration::from_millis(100), None, None).unwrap(),
        server.uri().parse().unwrap(),
        server.uri().parse().unwrap(),
    );
    let engine = Engine::manual(ServiceConfig::default());
    let write = engine.submit(queue.core.clone(), SubmitCommand::test_row("timed-out"));
    let flush = engine.barrier(&queue.core.observation);
    let (key, entries) = engine.take_jobs().pop().unwrap();
    engine.clone().process_job(key, entries, None).await;

    let WriteError::Delivery(write) = write.await.unwrap_err() else {
        panic!("expected delivery failure");
    };
    let FlushError::Delivery(flush) = flush.await.unwrap_err() else {
        panic!("expected flush failure");
    };
    assert!(Arc::ptr_eq(&write, flush.cause()));
    assert!(matches!(
        write.cause().downcast_ref::<crate::BraintrustError>(),
        Some(crate::BraintrustError::Http(error)) if error.is_timeout()
    ));
}

#[test]
fn pending_reservations_share_capacity_with_queued_rows_and_release_on_drop() {
    let engine = Engine::manual(ServiceConfig::builder().max_rows(2).max_org_rows(2).build());
    let a = queue();
    let b = queue();
    let mut pending = engine.pending_capacity(&a.core, Some("org"));
    pending.grow().unwrap();
    engine.submit(b.core.clone(), SubmitCommand::test_row("queued"));
    assert!(matches!(pending.grow(), Err(EnqueueError::Full)));
    let submitted = engine.submit_reserved(
        a.core.clone(),
        SubmitCommand::test_row("pending"),
        &mut pending,
        None,
    );
    assert!(submitted.submission().is_ok());
    assert_eq!(engine.intake.lock().unwrap().retained, 2);
    drop(pending);
    assert_eq!(engine.intake.lock().unwrap().reserved, 0);
}

#[test]
fn unknown_login_reservations_do_not_block_known_organizations() {
    let engine = Engine::manual(ServiceConfig::builder().max_org_rows(1).build());
    let pending = queue();
    let healthy = queue();
    let mut capacity = engine.pending_capacity(&pending.core, None);
    capacity.grow().unwrap();
    let write = engine.submit(
        healthy.core.clone(),
        SubmitCommand::test_scoped_row("healthy", "p", "other"),
    );
    assert!(write.submission().is_ok());
    assert!(matches!(capacity.grow(), Err(EnqueueError::Full)));
}

#[test]
fn abandoned_pending_capacity_is_released() {
    let engine = Engine::manual(ServiceConfig::builder().max_rows(1).build());
    let a = queue();
    let b = queue();
    let mut pending = engine.pending_capacity(&a.core, Some("org"));
    pending.grow().unwrap();
    assert!(engine
        .submit(b.core.clone(), SubmitCommand::test_row("blocked"))
        .submission()
        .is_err());
    drop(pending);
    assert!(engine
        .submit(b.core.clone(), SubmitCommand::test_row("accepted"))
        .submission()
        .is_ok());
}

#[test]
fn pending_reservation_counts_against_its_organization_across_clients() {
    let engine = Engine::manual(ServiceConfig::builder().max_org_rows(1).build());
    let a = queue();
    let b = queue();
    let mut pending = engine.pending_capacity(&a.core, Some("org"));
    pending.grow().unwrap();
    assert!(engine
        .submit(
            b.core.clone(),
            SubmitCommand::test_scoped_row("blocked", "p", "org")
        )
        .submission()
        .is_err());
    assert!(engine
        .submit(
            b.core.clone(),
            SubmitCommand::test_scoped_row("healthy", "p", "other")
        )
        .submission()
        .is_ok());
}

#[tokio::test]
async fn feedback_rows_are_never_merged_into_queued_rows_for_the_same_id() {
    use wiremock::{
        matchers::{method, path},
        Mock, MockServer, ResponseTemplate,
    };
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/logs3"))
        .respond_with(ResponseTemplate::new(200).set_body_string("{}"))
        .expect(1)
        .mount(&server)
        .await;
    let engine = Engine::manual(ServiceConfig::default());
    let queue = http_queue(&server, 100);
    engine.submit(queue.core.clone(), SubmitCommand::test_span(false));
    let feedback = crate::Feedback::builder()
        .score("accuracy", 1.0)
        .build()
        .into_payloads(crate::feedback::FeedbackTarget {
            row_id: "same-row".parse().unwrap(),
            org_id: "org".into(),
            org_name: None,
            project_name: None,
            span_components: None,
        });
    for payload in feedback {
        engine.submit(
            queue.core.clone(),
            SubmitCommand {
                credential: Credential::token_value("token".into()),
                item: crate::log_queue::submission::QueuedItem::Span {
                    payload,
                    parent_info: Some(crate::ParentSpanInfo::project_logs("project")),
                },
            },
        );
    }
    let barrier = engine.barrier(&queue.core.observation);
    let jobs = engine.take_jobs();
    assert_eq!(jobs.len(), 1);
    for (key, entries) in jobs {
        engine.clone().process_job(key, entries, None).await;
    }
    assert_eq!(barrier.await.unwrap().delivered(), 2);
    let requests = server.received_requests().await.unwrap();
    let request = requests
        .iter()
        .find(|request| request.url.path() == "/logs3")
        .unwrap();
    let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
    let rows = body["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert_eq!(rows[0]["_audit_source"], "api");
    assert!(rows[0].get("scores").is_none());
    assert_eq!(rows[1]["_audit_source"], "external");
    assert_eq!(rows[1]["scores"], serde_json::json!({"accuracy": 1.0}));
}

/// Queue commands for one feedback call on `same-row`.
fn feedback_commands(feedback: crate::Feedback) -> Vec<SubmitCommand> {
    feedback
        .into_payloads(crate::feedback::FeedbackTarget {
            row_id: "same-row".parse().unwrap(),
            org_id: "org".into(),
            org_name: None,
            project_name: None,
            span_components: None,
        })
        .into_iter()
        .map(|payload| SubmitCommand {
            credential: Credential::token_value("token".into()),
            item: crate::log_queue::submission::QueuedItem::Span {
                payload,
                parent_info: Some(crate::ParentSpanInfo::project_logs("project")),
            },
        })
        .collect()
}

/// A merge update of `same-row` that sets one score.
fn scored_update(score: f64) -> SubmitCommand {
    let mut command = SubmitCommand::test_span(true);
    if let crate::log_queue::submission::QueuedItem::Span { payload, .. } = &mut command.item {
        payload.scores = Some([("accuracy".to_string(), score)].into());
    }
    command
}

/// Rows from every logs3 request, in the order requests arrived.
async fn uploaded_rows(server: &wiremock::MockServer) -> Vec<serde_json::Value> {
    server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|request| request.url.path() == "/logs3")
        .flat_map(|request| {
            let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
            body["rows"].as_array().unwrap().clone()
        })
        .collect()
}

#[tokio::test]
async fn updates_after_feedback_are_not_merged_into_rows_sent_before_it() {
    use wiremock::{
        matchers::{method, path},
        Mock, MockServer, ResponseTemplate,
    };
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/logs3"))
        .respond_with(ResponseTemplate::new(200).set_body_string("{}"))
        .mount(&server)
        .await;
    let engine = Engine::manual(ServiceConfig::default());
    let queue = http_queue(&server, 100);
    engine.submit(queue.core.clone(), scored_update(0.1));
    for command in feedback_commands(crate::Feedback::builder().score("accuracy", 0.5).build()) {
        engine.submit(queue.core.clone(), command);
    }
    engine.submit(queue.core.clone(), scored_update(0.9));
    let barrier = engine.barrier(&queue.core.observation);
    for (key, entries) in engine.take_jobs() {
        engine.clone().process_job(key, entries, None).await;
    }
    assert_eq!(barrier.await.unwrap().delivered(), 3);
    let scores: Vec<_> = uploaded_rows(&server)
        .await
        .iter()
        .map(|row| row["scores"]["accuracy"].clone())
        .collect();
    // The latest update is sent last, so it is the value the row keeps.
    assert_eq!(scores, [0.1, 0.5, 0.9]);
}

#[tokio::test]
async fn requests_that_write_one_row_are_sent_in_order() {
    use std::sync::Mutex;
    use std::time::{Duration, Instant};
    use wiremock::{
        matchers::{method, path},
        Mock, MockServer, Request, Respond, ResponseTemplate,
    };
    /// Records when each request arrives and delays the first response.
    #[derive(Clone, Default)]
    struct Slow(Arc<Mutex<Vec<(Instant, serde_json::Value)>>>);
    impl Respond for Slow {
        fn respond(&self, request: &Request) -> ResponseTemplate {
            let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
            let mut arrivals = self.0.lock().unwrap();
            arrivals.push((Instant::now(), body["rows"][0].clone()));
            let response = ResponseTemplate::new(200).set_body_string("{}");
            if arrivals.len() == 1 {
                response.set_delay(Duration::from_millis(300))
            } else {
                response
            }
        }
    }
    let server = MockServer::start().await;
    let slow = Slow::default();
    Mock::given(method("POST"))
        .and(path("/logs3"))
        .respond_with(slow.clone())
        .mount(&server)
        .await;
    let engine = Engine::manual(ServiceConfig::default());
    // One row per request, so the original row and its feedback are split.
    let queue = http_queue(&server, 1);
    engine.submit(queue.core.clone(), SubmitCommand::test_span(false));
    for command in feedback_commands(crate::Feedback::builder().score("accuracy", 1.0).build()) {
        engine.submit(queue.core.clone(), command);
    }
    let barrier = engine.barrier(&queue.core.observation);
    for (key, entries) in engine.take_jobs() {
        engine.clone().process_job(key, entries, None).await;
    }
    assert_eq!(barrier.await.unwrap().delivered(), 2);
    let arrivals = slow.0.lock().unwrap();
    assert_eq!(arrivals.len(), 2);
    assert!(arrivals[0].1.get("scores").is_none(), "{arrivals:?}");
    assert_eq!(arrivals[1].1["scores"]["accuracy"], 1.0);
    assert!(
        arrivals[1].0 - arrivals[0].0 >= Duration::from_millis(250),
        "the feedback request waits for the original write"
    );
}

#[test]
fn a_feedback_group_is_admitted_whole_or_not_at_all() {
    let engine = Engine::manual(ServiceConfig::builder().max_org_rows(2).build());
    let queue = queue();
    // One retained row for the organization leaves room for one more.
    assert!(engine
        .submit(queue.core.clone(), SubmitCommand::test_span(false))
        .submission()
        .is_ok());
    // Before login the reservation is not attributed to the organization.
    let mut capacity = engine.pending_capacity(&queue.core, None);
    capacity.grow().unwrap();
    capacity.grow().unwrap();
    let commands = feedback_commands(
        crate::Feedback::builder()
            .score("accuracy", 1.0)
            .comment("both rows or neither")
            .build(),
    );
    assert_eq!(commands.len(), 2);
    let writes = engine.submit_group(queue.core.clone(), commands, Some(&mut capacity));
    assert!(writes.iter().all(|write| matches!(
        write.submission(),
        Err(WriteError::Admission(EnqueueError::Full))
    )));
    let intake = engine.intake.lock().unwrap();
    assert_eq!((intake.retained, intake.reserved), (1, 0));
}

#[tokio::test]
async fn a_stopped_request_keeps_later_writes_of_its_rows_behind_it() {
    use std::sync::Mutex;
    use std::time::Duration;
    use wiremock::{
        matchers::{method, path},
        Mock, MockServer, Request, Respond, ResponseTemplate,
    };
    /// Records each request's rows; the first attempt fails slowly, so the
    /// request is retried and sees that one of its owners has expired.
    #[derive(Clone, Default)]
    struct Recorded(Arc<Mutex<Vec<Vec<serde_json::Value>>>>);
    impl Respond for Recorded {
        fn respond(&self, request: &Request) -> ResponseTemplate {
            let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
            let mut requests = self.0.lock().unwrap();
            requests.push(body["rows"].as_array().unwrap().clone());
            if requests.len() == 1 {
                ResponseTemplate::new(500).set_delay(Duration::from_millis(200))
            } else {
                ResponseTemplate::new(200).set_body_string("{}")
            }
        }
    }
    let server = MockServer::start().await;
    let recorded = Recorded::default();
    Mock::given(method("POST"))
        .and(path("/logs3"))
        .respond_with(recorded.clone())
        .mount(&server)
        .await;
    let engine = Engine::manual(ServiceConfig::default());
    let expiring = http_queue(&server, 2);
    let active = http_queue(&server, 2);
    // The first request carries another owner's row and the original write;
    // the second carries the feedback on that row.
    let mut other = SubmitCommand::test_span(false);
    if let crate::log_queue::submission::QueuedItem::Span { payload, .. } = &mut other.item {
        payload.row_id = "other-row".into();
    }
    engine.submit(expiring.core.clone(), other);
    engine.submit(active.core.clone(), SubmitCommand::test_span(false));
    for command in feedback_commands(crate::Feedback::builder().score("accuracy", 1.0).build()) {
        engine.submit(active.core.clone(), command);
    }
    let barrier = engine.barrier(&active.core.observation);
    let (key, entries) = engine.take_jobs().pop().unwrap();
    assert_eq!(entries.len(), 3);
    let job = tokio::spawn(engine.clone().process_job(key, entries, None));
    tokio::time::sleep(Duration::from_millis(50)).await;
    // Stop the first request before it retries.
    engine.expire(&expiring.core.observation);
    job.await.unwrap();
    // The original write and the feedback behind it are retried in order.
    for (key, entries) in engine.take_jobs() {
        engine.clone().process_job(key, entries, None).await;
    }
    barrier.await.unwrap();
    let same_row: Vec<_> = recorded
        .0
        .lock()
        .unwrap()
        .iter()
        .skip(1)
        .flatten()
        .filter(|row| row["id"] == "same-row")
        .map(|row| row.get("scores").cloned())
        .collect();
    assert_eq!(
        same_row,
        [None, Some(serde_json::json!({"accuracy": 1.0}))],
        "the feedback is sent only after the original write"
    );
}

#[tokio::test]
async fn a_linger_ended_early_stops_its_timer() {
    use wiremock::{
        matchers::{method, path},
        Mock, MockServer, ResponseTemplate,
    };
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/logs3"))
        .respond_with(ResponseTemplate::new(200).set_body_string("{}"))
        .mount(&server)
        .await;
    let engine = Arc::new(Engine::new(ServiceConfig::default()));
    let queue = LogQueue::new(
        LogQueueConfig::builder()
            .batch_linger(std::time::Duration::from_secs(60))
            .build(),
        LoginState::new(),
        crate::http::build_http_client(std::time::Duration::from_secs(30), None, None).unwrap(),
        server.uri().parse().unwrap(),
        server.uri().parse().unwrap(),
    );
    engine.submit(queue.core.clone(), SubmitCommand::test_row("row"));
    assert!(
        Arc::strong_count(&engine) > 1,
        "the linger timer holds the engine"
    );
    let report = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        engine.barrier(&queue.core.observation),
    )
    .await
    .expect("the flush ends the linger")
    .expect("delivered");
    assert_eq!(report.delivered(), 1);
    // The upload is done, so only a timer still sleeping would hold it.
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while Arc::strong_count(&engine) > 1 {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the timer stops once its linger ends early");
}
