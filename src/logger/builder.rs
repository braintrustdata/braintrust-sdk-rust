use super::{BraintrustClient, ClientInner, LoginState, DEFAULT_API_URL, DEFAULT_APP_URL};
use crate::api::env_config::{self, Ambient};
use crate::error::{BraintrustError, Result};
use crate::http::{build_http_client, CaBundleConfig};
use crate::log_queue::{LogQueue, LogQueueConfig};
use crate::span::{SpanOrigin, SpanOriginEnvironment};
use std::sync::Arc;
use std::time::Duration;
use url::Url;

// Covers both quick API calls and slower log uploads.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_QUEUE_SIZE: usize = 256;
/// Legacy name for `BRAINTRUST_PROJECT`, read from the environment only.
const LEGACY_PROJECT: &str = "BRAINTRUST_DEFAULT_PROJECT";

use super::ClientSettings;

/// Builder for creating a BraintrustClient with configuration.
///
/// Builder methods set explicit configuration. Each setting left unset is
/// resolved when the client is built, in this order:
///
/// 1. a nonblank process environment variable (empty or whitespace-only
///    values count as unset);
/// 2. the nearest `.env.braintrust` file in the working directory or one of
///    its 64 parents, for the variables listed in [`Self::new`];
/// 3. the SDK default.
///
/// The nearest `.env.braintrust` hides any file above it, even when it does
/// not set the variable. It is read at most once per build, only if a needed
/// setting is not otherwise configured, and the SDK never copies its values
/// into the process environment. Later changes to the environment, the
/// working directory or the file do not affect a built client.
///
/// # Example
///
/// ```no_run
/// use braintrust_sdk_rust::BraintrustClient;
///
/// # async fn example() -> Result<(), Box<dyn std::error::Error>> {
/// // Using environment variables (BRAINTRUST_API_KEY, etc.)
/// let client = BraintrustClient::builder().build().await?;
///
/// // With explicit configuration
/// let client = BraintrustClient::builder()
///     .api_key("sk-...")
///     .org_name("my-org")
///     .default_project("my-project")
///     .blocking_login(true)
///     .build()
///     .await?;
/// # Ok(())
/// # }
/// ```
pub struct BraintrustClientBuilder {
    api_key: Option<String>,
    app_url: Option<String>,
    api_url: Option<String>,
    org_name: Option<String>,
    default_project: Option<String>,
    ca_bundle: Option<CaBundleConfig>,
    queue_size: usize,
    blocking_login: bool,
    skip_login: bool,
    /// Maximum items per HTTP batch.
    batch_max_items: Option<usize>,
    /// Maximum bytes per HTTP batch.
    batch_max_bytes: Option<usize>,
    batch_linger: Option<std::time::Duration>,
    /// Maximum queue capacity (None = unlimited).
    queue_max_size: Option<usize>,
    /// Whether the queue should enforce `queue_max_size`.
    enforce_queue_size_limit: bool,
    checked_delivery: bool,
    environment: Option<SpanOriginEnvironment>,
    span_origin: Option<SpanOrigin>,
    user_agent: Option<String>,
    ambient: Ambient,
}

impl BraintrustClientBuilder {
    /// Create a new builder that falls back to ambient configuration.
    ///
    /// Settings read from the environment, then `.env.braintrust`:
    /// - `BRAINTRUST_API_KEY`: API key for authentication (required unless login is skipped)
    /// - `BRAINTRUST_APP_URL`: Braintrust app URL (default: `https://www.braintrust.dev`; see [`DEFAULT_APP_URL`])
    /// - `BRAINTRUST_API_URL`: API endpoint URL (default: `https://api.braintrust.dev`; see [`DEFAULT_API_URL`])
    /// - `BRAINTRUST_ORG_NAME`: Organization name (default: first org from login)
    /// - `BRAINTRUST_PROJECT`: Default project name. The legacy
    ///   `BRAINTRUST_DEFAULT_PROJECT` environment variable is used when
    ///   `BRAINTRUST_PROJECT` is not set in the environment, and before
    ///   `.env.braintrust`; it is not read from the file.
    /// - `BRAINTRUST_ENVIRONMENT_TYPE`, `BRAINTRUST_ENVIRONMENT_NAME`:
    ///   span-origin environment, used instead of CI and platform detection
    ///   when [`Self::environment`] is not called
    ///
    /// Read from the environment only:
    /// - `BRAINTRUST_CUSTOM_CA_BUNDLE`: Additional PEM certificates to trust
    pub fn new() -> Self {
        Self {
            api_key: None,
            app_url: None,
            api_url: None,
            org_name: None,
            default_project: None,
            ca_bundle: CaBundleConfig::from_environment(),
            queue_size: DEFAULT_QUEUE_SIZE,
            blocking_login: false,
            skip_login: false,
            batch_max_items: None,
            batch_max_bytes: None,
            batch_linger: None,
            queue_max_size: None,
            enforce_queue_size_limit: true,
            checked_delivery: false,
            environment: None,
            span_origin: None,
            user_agent: None,
            ambient: Ambient::new(),
        }
    }

    /// Search for `.env.braintrust` from `dir` instead of the working directory.
    #[cfg(test)]
    pub(crate) fn env_file_root(mut self, dir: impl Into<std::path::PathBuf>) -> Self {
        self.ambient = Ambient::from_dir(dir);
        self
    }

    /// Set the API key (overrides `BRAINTRUST_API_KEY` env var).
    pub fn api_key(mut self, api_key: impl Into<String>) -> Self {
        self.api_key = Some(api_key.into());
        self
    }

    /// Set the HTTP User-Agent sent by this client's requests.
    ///
    /// Defaults to the Rust SDK crate name and version. Applications embedding
    /// the SDK can set their own identity, for example `bt/0.20.0`.
    pub fn user_agent(mut self, user_agent: impl Into<String>) -> Self {
        self.user_agent = Some(user_agent.into());
        self
    }

    /// Set the maximum number of items per HTTP batch.
    /// Default: 100 (or `BRAINTRUST_DEFAULT_BATCH_SIZE` env var).
    pub fn with_batch_max_items(mut self, max_items: usize) -> Self {
        self.batch_max_items = Some(max_items);
        self
    }

    /// Set how long rows wait for more to batch with before an upload starts.
    /// An upload starts sooner once a full batch is waiting, and flushes never
    /// wait for it. Zero uploads rows as soon as they arrive.
    /// Default: 50ms (or `BRAINTRUST_LOG_BATCH_LINGER_MS` env var).
    pub fn with_batch_linger(mut self, linger: std::time::Duration) -> Self {
        self.batch_linger = Some(linger);
        self
    }

    /// Set the maximum bytes per HTTP batch.
    /// Default: 6 MB (or `BRAINTRUST_MAX_REQUEST_SIZE` env var).
    pub fn with_batch_max_bytes(mut self, max_bytes: usize) -> Self {
        self.batch_max_bytes = Some(max_bytes);
        self
    }

    /// Set the maximum queue capacity.
    /// When full, the newest arriving events are dropped.
    /// Default: 15,000 (or `BRAINTRUST_QUEUE_DROP_EXCEEDING_MAXSIZE` env var).
    pub fn with_queue_max_size(mut self, max_size: usize) -> Self {
        self.queue_max_size = Some(max_size);
        self
    }

    /// Legacy compatibility setting. Delivery admission is always bounded by
    /// `with_queue_max_size`, including in-flight writes. This value is ignored.
    pub fn enforce_queue_size_limit(mut self, enforce: bool) -> Self {
        self.enforce_queue_size_limit = enforce;
        self
    }

    /// Legacy compatibility setting. Delivery is always automatic and flush
    /// reports failures in covered active work. This value is ignored. Await a
    /// write completion to observe that write's result independently of flush.
    pub fn checked_delivery(mut self, checked: bool) -> Self {
        self.checked_delivery = checked;
        self
    }

    /// Set the app URL (overrides `BRAINTRUST_APP_URL` env var).
    pub fn app_url(mut self, url: impl Into<String>) -> Self {
        self.app_url = Some(url.into());
        self
    }

    /// Set the API URL (overrides `BRAINTRUST_API_URL` env var).
    pub fn api_url(mut self, url: impl Into<String>) -> Self {
        self.api_url = Some(url.into());
        self
    }

    /// Set the organization name (overrides `BRAINTRUST_ORG_NAME` env var).
    pub fn org_name(mut self, name: impl Into<String>) -> Self {
        self.org_name = Some(name.into());
        self
    }

    /// Set the default project name (overrides `BRAINTRUST_PROJECT` and the
    /// legacy `BRAINTRUST_DEFAULT_PROJECT`).
    pub fn default_project(mut self, name: impl Into<String>) -> Self {
        self.default_project = Some(name.into());
        self
    }

    /// Set a path to a custom PEM CA bundle used for HTTPS requests made by the SDK client.
    /// This overrides `BRAINTRUST_CUSTOM_CA_BUNDLE`.
    pub fn ca_bundle(mut self, path: impl Into<std::path::PathBuf>) -> Self {
        self.ca_bundle = Some(CaBundleConfig::File(path.into()));
        self
    }

    /// Set additional PEM certificates to trust for HTTPS requests made by the SDK client.
    /// This overrides `BRAINTRUST_CUSTOM_CA_BUNDLE`.
    pub fn custom_ca_bundle_pem(mut self, pem: impl AsRef<[u8]>) -> Self {
        self.ca_bundle = Some(CaBundleConfig::from_pem(pem, "custom CA bundle"));
        self
    }

    /// Legacy worker command capacity, retained for source compatibility.
    /// The shared service coalesces wakeups. Use `with_queue_max_size` or
    /// [`crate::ServiceConfig`] to limit retained rows.
    pub fn queue_size(mut self, size: usize) -> Self {
        self.queue_size = size;
        self
    }

    /// Block until login completes (default: false, login happens in background).
    ///
    /// When `false` (default), login happens asynchronously in a background task.
    /// When `true`, the `build()` method waits for login to complete before returning.
    pub fn blocking_login(mut self, blocking: bool) -> Self {
        self.blocking_login = blocking;
        self
    }

    /// Skip login entirely (default: false).
    ///
    /// When `true`, the API key is not required and no login request is made.
    /// Use this when the client is only needed for submitting spans with
    /// explicit credentials via [`BraintrustClient::span_builder_with_credentials`].
    pub fn skip_login(mut self, skip: bool) -> Self {
        self.skip_login = skip;
        self
    }

    /// Set span-origin environment provenance for spans created by this client.
    ///
    /// This replaces `BRAINTRUST_ENVIRONMENT_TYPE`, `BRAINTRUST_ENVIRONMENT_NAME`
    /// and CI or platform detection.
    pub fn environment(
        mut self,
        environment_type: impl Into<String>,
        name: Option<impl Into<String>>,
    ) -> Self {
        self.environment = Some(SpanOriginEnvironment::new(environment_type, name));
        self
    }

    /// Set a default `context.span_origin` override for all spans created by this client.
    ///
    /// Per-builder ([`SpanBuilder::span_origin`](crate::SpanBuilder)) and per-span
    /// ([`SpanLog::span_origin`](crate::SpanLog)) overrides take precedence.
    pub fn span_origin(mut self, origin: SpanOrigin) -> Self {
        self.span_origin = Some(origin);
        self
    }

    /// Build the client, performing login.
    ///
    /// If `blocking_login` is true, waits for login to complete and returns
    /// its error. Otherwise, login happens in the background, and operations
    /// that need it wait for its outcome; see [`BraintrustClient::wait_for_login`].
    #[must_use = "await or call blocking_wait to obtain the result"]
    pub fn build(mut self) -> crate::Completion<BraintrustClient, BraintrustError> {
        crate::operation::submit(async move {
            let ambient = std::mem::take(&mut self.ambient);
            let login = (!self.skip_login).then(|| {
                (
                    self.api_key
                        .take()
                        .or_else(|| ambient.get(env_config::API_KEY)),
                    self.org_name
                        .take()
                        .or_else(|| ambient.get(env_config::ORG_NAME)),
                    self.blocking_login,
                )
            });
            let client = self.construct(&ambient)?;
            if let Some((api_key, org_name, blocking_login)) = login {
                let api_key = api_key.ok_or_else(|| {
                    BraintrustError::InvalidConfig(
                        "API key required: call .api_key(), set BRAINTRUST_API_KEY, \
                         or add it to .env.braintrust"
                            .into(),
                    )
                })?;
                if blocking_login {
                    client.perform_login(&api_key, org_name.as_deref()).await?;
                } else {
                    client.start_background_login(api_key, org_name);
                }
            }
            Ok(client)
        })
    }

    /// Build the client without logging in.
    ///
    /// Equivalent to `.skip_login(true).build()`, but synchronous, since only login
    /// needs to wait. Upload with per-call credentials, such as
    /// [`BraintrustClient::log_rows_with_credentials`] or
    /// [`BraintrustClient::log_rows_with_token_provider`]. Delivery runs on the
    /// shared SDK service; a caller Tokio runtime is not required.
    pub fn build_without_login(mut self) -> Result<BraintrustClient> {
        self.skip_login = true;
        let ambient = std::mem::take(&mut self.ambient);
        self.construct(&ambient)
    }

    /// Construct the client, resolving unset settings from `ambient`. The API
    /// key and organization belong to login, which resolves its own.
    fn construct(self, ambient: &Ambient) -> Result<BraintrustClient> {
        let app_url_str = self
            .app_url
            .or_else(|| ambient.get(env_config::APP_URL))
            .unwrap_or_else(|| DEFAULT_APP_URL.into());
        // A URL from the environment or file is configured, like an explicit one.
        let api_url = self.api_url.or_else(|| ambient.get(env_config::API_URL));
        let explicit_api_url = api_url.is_some();
        let api_url_str = api_url.unwrap_or_else(|| DEFAULT_API_URL.into());
        let default_project = self.default_project.or_else(|| {
            env_config::var(env_config::PROJECT)
                .or_else(|| env_config::var(LEGACY_PROJECT))
                .or_else(|| ambient.file_value(env_config::PROJECT).map(str::to_owned))
        });
        let detected_environment = match self.environment {
            Some(_) => None,
            None => crate::span::detect_environment(ambient),
        };

        let app_url = Url::parse(&app_url_str)
            .map_err(|e| BraintrustError::InvalidConfig(format!("invalid app_url: {}", e)))?;
        let api_url = Url::parse(&api_url_str)
            .map_err(|e| BraintrustError::InvalidConfig(format!("invalid api_url: {}", e)))?;

        let http_client = build_http_client(
            REQUEST_TIMEOUT,
            self.ca_bundle.as_ref(),
            self.user_agent.as_deref(),
        )?;

        crate::service::global()?;
        // Create login state (initially empty, populated by login)
        let login_state = LoginState::new();

        // Build log queue config
        let log_config = LogQueueConfig::builder()
            .maybe_batch_max_items(self.batch_max_items)
            .maybe_batch_max_bytes(self.batch_max_bytes)
            .maybe_batch_linger(self.batch_linger)
            .maybe_queue_max_size(self.queue_max_size)
            .enforce_queue_size_limit(self.enforce_queue_size_limit)
            .checked_delivery(self.checked_delivery)
            .build();

        // This queue facade carries routing and observation state. Intake and
        // dispatch are owned by the process-wide service.
        let queue = LogQueue::new(
            log_config,
            login_state.clone(),
            http_client,
            self.queue_size,
            api_url,
            app_url,
        );

        let client = BraintrustClient {
            inner: Arc::new(ClientInner {
                settings: Arc::new(ClientSettings {
                    explicit_api_url,
                    login_skipped: self.skip_login,
                    environment: self.environment,
                    detected_environment,
                    span_origin: self.span_origin,
                }),
                queue,
                login_state,
                background_login: Arc::default(),
                pending_auth: Arc::default(),
                default_project,
                resource_org: None,
            }),
        };

        Ok(client)
    }
}

impl Default for BraintrustClientBuilder {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn builder_rejects_missing_api_key() {
        if crate::http::tests::run_isolated(
            "logger::builder::tests::builder_rejects_missing_api_key",
        ) {
            return;
        }
        // A blank variable is unset, and no `.env.braintrust` is in reach.
        std::env::set_var("BRAINTRUST_API_KEY", " ");
        let dir = temp_dir();

        let result = BraintrustClient::builder()
            .app_url("https://example.com")
            .env_file_root(&dir)
            .build()
            .await;

        let err = result.unwrap_err();
        assert!(matches!(&err, BraintrustError::InvalidConfig(message)
            if message.contains("BRAINTRUST_API_KEY") && message.contains(".env.braintrust")));
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A fresh directory with no `.env.braintrust`.
    fn temp_dir() -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("braintrust-builder-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn temp_env_file(contents: &str) -> std::path::PathBuf {
        let dir = temp_dir();
        std::fs::write(dir.join(env_config::FILE_NAME), contents).unwrap();
        dir
    }

    fn environment(client: &BraintrustClient) -> Option<SpanOriginEnvironment> {
        use crate::span::SpanSubmitter;
        client.span_origin_defaults().0
    }

    #[test]
    fn unset_settings_resolve_from_environment_then_env_file() {
        if crate::http::tests::run_isolated(
            "logger::builder::tests::unset_settings_resolve_from_environment_then_env_file",
        ) {
            return;
        }
        std::env::set_var("BRAINTRUST_API_URL", "  ");
        std::env::set_var("BRAINTRUST_APP_URL", "https://env-app.example.com");
        std::env::remove_var("BRAINTRUST_PROJECT");
        std::env::remove_var("BRAINTRUST_DEFAULT_PROJECT");
        std::env::remove_var("BRAINTRUST_ENVIRONMENT_TYPE");
        std::env::remove_var("BRAINTRUST_ENVIRONMENT_NAME");
        let dir = temp_env_file(
            "BRAINTRUST_API_URL=https://file-api.example.com\n\
             BRAINTRUST_APP_URL=https://file-app.example.com\n\
             BRAINTRUST_PROJECT=file-project\n\
             BRAINTRUST_ENVIRONMENT_TYPE=local\n",
        );

        let client = BraintrustClient::builder()
            .env_file_root(&dir)
            .build_without_login()
            .unwrap();
        let settings = &client.inner.queue.core.settings;
        // Blank environment value: the file wins. Nonblank: the environment wins.
        assert_eq!(settings.api_url.as_str(), "https://file-api.example.com/");
        assert_eq!(settings.app_url.as_str(), "https://env-app.example.com/");
        assert!(client.inner.settings.explicit_api_url);
        assert_eq!(
            client.inner.default_project.as_deref(),
            Some("file-project")
        );
        assert_eq!(
            environment(&client),
            Some(SpanOriginEnvironment::new("local", None::<String>))
        );
        // Resolution never writes the process environment.
        assert_eq!(std::env::var("BRAINTRUST_API_URL").as_deref(), Ok("  "));
        assert!(std::env::var_os("BRAINTRUST_PROJECT").is_none());
        assert!(std::env::var_os("BRAINTRUST_ENVIRONMENT_TYPE").is_none());

        // Explicit options win over both.
        let client = BraintrustClient::builder()
            .api_url("https://explicit-api.example.com")
            .default_project("explicit-project")
            .environment("server", Some("explicit"))
            .env_file_root(&dir)
            .build_without_login()
            .unwrap();
        let settings = &client.inner.queue.core.settings;
        assert_eq!(
            settings.api_url.as_str(),
            "https://explicit-api.example.com/"
        );
        assert_eq!(
            client.inner.default_project.as_deref(),
            Some("explicit-project")
        );
        assert_eq!(
            environment(&client),
            Some(SpanOriginEnvironment::new("server", Some("explicit")))
        );

        // Detection runs once, at build.
        std::env::set_var("BRAINTRUST_ENVIRONMENT_TYPE", "ci");
        let client = BraintrustClient::builder()
            .env_file_root(&dir)
            .build_without_login()
            .unwrap();
        std::env::set_var("BRAINTRUST_ENVIRONMENT_TYPE", "server");
        assert_eq!(
            environment(&client).and_then(|e| e.environment_type().map(str::to_owned)),
            Some("ci".into())
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn project_prefers_braintrust_project_then_legacy_alias_then_file() {
        if crate::http::tests::run_isolated(
            "logger::builder::tests::project_prefers_braintrust_project_then_legacy_alias_then_file",
        ) {
            return;
        }
        let dir = temp_env_file("BRAINTRUST_PROJECT=file-project\nBRAINTRUST_DEFAULT_PROJECT=no\n");
        let project = || {
            BraintrustClient::builder()
                .app_url("https://example.com")
                .api_url("https://example.com")
                .env_file_root(&dir)
                .build_without_login()
                .unwrap()
                .inner
                .default_project
                .clone()
        };
        std::env::remove_var("BRAINTRUST_PROJECT");
        std::env::remove_var("BRAINTRUST_DEFAULT_PROJECT");
        assert_eq!(project().as_deref(), Some("file-project"));
        std::env::set_var("BRAINTRUST_DEFAULT_PROJECT", "legacy-project");
        assert_eq!(project().as_deref(), Some("legacy-project"));
        std::env::set_var("BRAINTRUST_PROJECT", "\t");
        assert_eq!(project().as_deref(), Some("legacy-project"));
        std::env::set_var("BRAINTRUST_PROJECT", "env-project");
        assert_eq!(project().as_deref(), Some("env-project"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn login_uses_env_file_key_and_org_when_environment_is_blank() {
        if crate::http::tests::run_isolated(
            "logger::builder::tests::login_uses_env_file_key_and_org_when_environment_is_blank",
        ) {
            return;
        }
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        std::env::set_var("BRAINTRUST_API_KEY", "");
        std::env::remove_var("BRAINTRUST_ORG_NAME");
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/apikey/login"))
            .and(header("authorization", "Bearer file-key"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "org_info": [
                    { "id": "org-1", "name": "First" },
                    { "id": "org-2", "name": "File Org" },
                ]
            })))
            .expect(1)
            .mount(&server)
            .await;
        let dir = temp_env_file(
            "export BRAINTRUST_API_KEY=\"file-key\"\nBRAINTRUST_ORG_NAME='File Org'\n",
        );

        let client = BraintrustClient::builder()
            .app_url(server.uri())
            .api_url(server.uri())
            .env_file_root(&dir)
            .blocking_login(true)
            .build()
            .await
            .unwrap();
        let state = client.login_state();
        assert_eq!(state.api_key().as_deref(), Some("file-key"));
        assert_eq!(state.org_id().as_deref(), Some("org-2"));
        assert_eq!(std::env::var("BRAINTRUST_API_KEY").as_deref(), Ok(""));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn builder_rejects_invalid_app_url() {
        let result = BraintrustClient::builder()
            .api_key("test-key")
            .app_url("::not a url::")
            .build()
            .await;

        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(matches!(err, BraintrustError::InvalidConfig(_)));
    }

    #[tokio::test]
    async fn builder_rejects_invalid_api_url() {
        let result = BraintrustClient::builder()
            .api_key("test-key")
            .api_url("::not a url::")
            .build()
            .await;

        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(matches!(err, BraintrustError::InvalidConfig(_)));
    }

    #[tokio::test]
    async fn builder_accepts_custom_ca_bundle_when_login_is_skipped() {
        let path = crate::http::tests::write_temp_bundle(crate::http::tests::VALID_TEST_CERT_PEM);

        let client = BraintrustClient::builder()
            .app_url("https://example.com")
            .api_url("https://example.com")
            .ca_bundle(&path)
            .skip_login(true)
            .build()
            .await;

        std::fs::remove_file(&path).expect("remove temp bundle");

        assert!(client.is_ok());
    }

    #[tokio::test]
    async fn builder_accepts_raw_custom_ca_bundle_when_login_is_skipped() {
        let client = BraintrustClient::builder()
            .app_url("https://example.com")
            .api_url("https://example.com")
            .custom_ca_bundle_pem(crate::http::tests::VALID_TEST_CERT_PEM)
            .skip_login(true)
            .build()
            .await;

        assert!(client.is_ok());
    }

    #[tokio::test]
    async fn builder_rejects_malformed_environment_ca_bundle() {
        if crate::http::tests::run_isolated(
            "logger::builder::tests::builder_rejects_malformed_environment_ca_bundle",
        ) {
            return;
        }
        let original = std::env::var_os(crate::http::CUSTOM_CA_BUNDLE_ENV);
        std::env::set_var(
            crate::http::CUSTOM_CA_BUNDLE_ENV,
            "-----BEGIN CERTIFICATE-----\nnot-base64\n-----END CERTIFICATE-----\n",
        );

        let result = BraintrustClient::builder()
            .app_url("https://example.com")
            .api_url("https://example.com")
            .skip_login(true)
            .build()
            .await;

        match original {
            Some(value) => std::env::set_var(crate::http::CUSTOM_CA_BUNDLE_ENV, value),
            None => std::env::remove_var(crate::http::CUSTOM_CA_BUNDLE_ENV),
        }

        let error = result.expect_err("malformed environment CA bundle should fail");
        assert!(error
            .to_string()
            .contains(crate::http::CUSTOM_CA_BUNDLE_ENV));
    }
}
