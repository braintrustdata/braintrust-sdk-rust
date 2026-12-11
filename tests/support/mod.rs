use braintrust_sdk_rust::{configure_service, ServiceConfig, ServiceRuntime};

/// Each test has its own Tokio runtime, but the SDK service belongs to the
/// whole test binary. Give ordinary integration tests a runtime that lives
/// until the process exits. Runtime selection itself is tested in subprocesses.
pub fn use_dedicated_runtime() {
    configure_service(
        ServiceConfig::builder()
            .runtime(ServiceRuntime::Dedicated)
            .build(),
    )
    .expect("configure the integration test SDK runtime");
}

/// A Wiremock server whose startup configures the integration test SDK runtime.
pub struct MockServer(wiremock::MockServer);

impl MockServer {
    pub async fn start() -> Self {
        use_dedicated_runtime();
        // Each fixture needs its own endpoint for the process-wide SDK caches.
        Self(wiremock::MockServer::builder().start().await)
    }
}

impl std::ops::Deref for MockServer {
    type Target = wiremock::MockServer;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

/// One scorer that adds no scores, for evaluations whose scores are beside the
/// point. Runs reject definitions without scorers.
#[allow(dead_code)]
pub fn unscored<I, O, E>() -> Vec<Box<dyn braintrust_sdk_rust::eval::Scorer<I, O, E>>>
where
    I: Send + Sync + 'static,
    O: Send + Sync + 'static,
    E: Send + Sync + 'static,
{
    vec![Box::new(braintrust_sdk_rust::eval::scorer(
        "unscored",
        |_: braintrust_sdk_rust::eval::ScorerArgs<'_, I, O, E>| Box::pin(async { Ok(Vec::new()) }),
    ))]
}
