use std::env;

use crate::env_config::{self, Ambient};
use crate::ingest_key::IngestKey;
use crate::transport::LoginOrganization;
use reqwest::header::{AUTHORIZATION, HeaderValue};

/// Client with Braintrust authentication, discovery and upload support.
#[derive(Clone)]
pub struct Client {
    pub(crate) baseurl: String,
    pub(crate) client: reqwest::Client,
    pub(crate) inner: ClientContext,
    generated: crate::GeneratedClient,
}

impl std::ops::Deref for Client {
    type Target = crate::GeneratedClient;
    fn deref(&self) -> &Self::Target {
        &self.generated
    }
}

impl std::fmt::Debug for Client {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Client")
            .field("api_url", &self.baseurl)
            .finish_non_exhaustive()
    }
}

/// Default endpoint for the Braintrust REST API.
pub const DEFAULT_API_URL: &str = "https://api.braintrust.dev";
/// Default endpoint for authentication and control-plane operations.
pub const DEFAULT_APP_URL: &str = "https://www.braintrust.dev";

/// Authentication, organization and upload settings held by [`Client`].
#[derive(Clone, Debug)]
pub(crate) struct ClientContext {
    pub(crate) app_url: String,
    authorization: Option<HeaderValue>,
    pub(crate) org_name: Option<HeaderValue>,
    pub(crate) organization: Option<LoginOrganization>,
    pub(crate) upload_client: reqwest::Client,
}

impl ClientContext {
    pub(crate) fn authorization(&self) -> Option<&HeaderValue> {
        self.authorization.as_ref()
    }
}

impl Default for ClientContext {
    fn default() -> Self {
        Self {
            app_url: DEFAULT_APP_URL.to_owned(),
            authorization: None,
            org_name: None,
            organization: None,
            upload_client: reqwest::Client::new(),
        }
    }
}

pub(crate) fn authorize_request(context: &ClientContext, request: &mut reqwest::Request) {
    if let Some(authorization) = &context.authorization {
        request
            .headers_mut()
            .insert(AUTHORIZATION, authorization.clone());
    }
}

/// Configuration for a Braintrust API client.
///
/// Unset key and URLs are read from `BRAINTRUST_API_KEY`, `BRAINTRUST_API_URL`,
/// and `BRAINTRUST_APP_URL` when the client is built. Blank variables count as
/// unset; then the nearest `.env.braintrust` in the working directory or its
/// parents supplies the value, if it sets one.
#[derive(Default)]
pub struct ClientBuilder {
    api_key: Option<String>,
    api_url: Option<String>,
    default_api_url: Option<String>,
    app_url: Option<String>,
    org_name: Option<String>,
    http_client_builder: Option<reqwest::ClientBuilder>,
    upload_http_client_builder: Option<reqwest::ClientBuilder>,
    http_client: Option<reqwest::Client>,
    upload_http_client: Option<reqwest::Client>,
}

/// Errors encountered while configuring or logging in an API client.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ClientInitError {
    #[error(
        "API key required: call .api_key(), set BRAINTRUST_API_KEY, or add it to .env.braintrust"
    )]
    MissingApiKey,
    #[error("API key must be non-empty and valid in an HTTP authorization header")]
    InvalidApiKey,
    /// The key is an ingest key, which cannot call the API.
    #[error("{}", crate::ingest_key::LOGGING_ONLY)]
    IngestKey,
    #[error("organization name must be valid in an HTTP header")]
    InvalidOrgName,
    #[error("{0} must contain valid UTF-8")]
    InvalidEnvironment(&'static str),
    #[error("{0} must be an absolute HTTP or HTTPS URL")]
    InvalidUrl(&'static str),
    #[error("no organizations are available for this API key")]
    NoOrganizations,
    #[error("organization '{0}' was not returned by login")]
    OrganizationNotFound(String),
    #[error("login failed: {0}")]
    Login(#[from] Box<crate::Error<serde_json::Value>>),
    #[error("failed to create HTTP client: {0}")]
    Http(#[from] reqwest::Error),
    #[error("invalid BRAINTRUST_CUSTOM_CA_BUNDLE: {0}")]
    InvalidCaBundle(String),
}

impl Client {
    /// Organization name configured for logging requests.
    pub fn organization_name(&self) -> Option<&str> {
        self.inner
            .org_name
            .as_ref()
            .and_then(|value| std::str::from_utf8(value.as_bytes()).ok())
    }

    /// The API endpoint used by generated methods, queries and logging.
    pub fn baseurl(&self) -> &str {
        &self.baseurl
    }
    /// Configure authentication, endpoints, and transport settings.
    pub fn builder() -> ClientBuilder {
        ClientBuilder::default()
    }

    /// The organization selected by [`ClientBuilder::build_with_login`].
    pub fn organization(&self) -> Option<&LoginOrganization> {
        self.inner.organization.as_ref()
    }

    /// The endpoint used for login and control-plane operations.
    pub fn app_url(&self) -> &str {
        &self.inner.app_url
    }
}

impl ClientBuilder {
    /// Override `BRAINTRUST_API_KEY`.
    pub fn api_key(mut self, api_key: impl Into<String>) -> Self {
        self.api_key = Some(api_key.into());
        self
    }

    /// Override `BRAINTRUST_API_URL` and the default API endpoint.
    ///
    /// Login may replace this fallback with the selected organization's API URL.
    pub fn api_url(mut self, api_url: impl Into<String>) -> Self {
        self.api_url = Some(api_url.into());
        self
    }

    /// Use `api_url` when no API URL is set with [`Self::api_url`], without
    /// reading `BRAINTRUST_API_URL` or `.env.braintrust`.
    ///
    /// Unlike [`Self::api_url`], this is not an explicit endpoint, so login
    /// still selects the organization's API URL. Use this to log in again with
    /// settings that were already resolved.
    pub fn default_api_url(mut self, api_url: impl Into<String>) -> Self {
        self.default_api_url = Some(api_url.into());
        self
    }

    /// Override `BRAINTRUST_APP_URL` and the default app endpoint.
    pub fn app_url(mut self, app_url: impl Into<String>) -> Self {
        self.app_url = Some(app_url.into());
        self
    }

    /// Select an organization for login, version checks, and log submissions.
    pub fn org_name(mut self, org_name: impl Into<String>) -> Self {
        self.org_name = Some(org_name.into());
        self
    }

    /// Use custom API transport settings, preserving timeouts, headers, and user agent.
    ///
    /// The API key overrides any default authorization header on this builder.
    pub fn http_client_builder(mut self, builder: reqwest::ClientBuilder) -> Self {
        self.http_client = None;
        self.http_client_builder = Some(builder);
        self
    }

    /// Configure the separate transport for signed storage uploads.
    ///
    /// Use this for custom storage certificates, proxies, or timeouts. Do not add
    /// Braintrust authorization headers to this transport.
    pub fn upload_http_client_builder(mut self, builder: reqwest::ClientBuilder) -> Self {
        self.upload_http_client = None;
        self.upload_http_client_builder = Some(builder);
        self
    }

    /// Reuse an existing API transport and its connection pool.
    pub fn http_client(mut self, client: reqwest::Client) -> Self {
        self.http_client = Some(client);
        self.http_client_builder = None;
        self
    }

    /// Reuse an existing storage transport without adding Braintrust credentials.
    pub fn upload_http_client(mut self, client: reqwest::Client) -> Self {
        self.upload_http_client = Some(client);
        self.upload_http_client_builder = None;
        self
    }

    /// Construct a client without making network requests.
    pub fn build(self) -> Result<Client, ClientInitError> {
        self.build_resolved().map(|(client, _)| client)
    }

    /// Build the client, reporting whether an API URL was configured rather
    /// than defaulted.
    fn build_resolved(self) -> Result<(Client, bool), ClientInitError> {
        let ambient = Ambient::new();
        let api_key = match self.api_key {
            Some(key) => key,
            None => ambient_value(&ambient, env_config::API_KEY)?
                .ok_or(ClientInitError::MissingApiKey)?,
        };
        if api_key.trim().is_empty() {
            return Err(ClientInitError::InvalidApiKey);
        }
        if !matches!(IngestKey::parse(&api_key), Ok(None)) {
            return Err(ClientInitError::IngestKey);
        }
        let mut authorization = HeaderValue::from_str(&format!("Bearer {api_key}"))
            .map_err(|_| ClientInitError::InvalidApiKey)?;
        authorization.set_sensitive(true);
        let configured_api_url = match (self.api_url, &self.default_api_url) {
            (Some(url), _) => Some(url),
            (None, Some(_)) => None,
            (None, None) => ambient_value(&ambient, env_config::API_URL)?,
        };
        let api_url = validate_url(
            configured_api_url
                .as_deref()
                .or(self.default_api_url.as_deref())
                .unwrap_or(DEFAULT_API_URL),
            env_config::API_URL,
        )?;
        let app_url = match self.app_url {
            Some(url) => Some(url),
            None => ambient_value(&ambient, env_config::APP_URL)?,
        };
        let app_url = validate_url(
            app_url.as_deref().unwrap_or(DEFAULT_APP_URL),
            env_config::APP_URL,
        )?;
        let org_name = self
            .org_name
            .map(|name| HeaderValue::from_str(&name).map_err(|_| ClientInitError::InvalidOrgName))
            .transpose()?;
        let http = match self.http_client {
            Some(client) => client,
            None => match self.http_client_builder {
                Some(builder) => builder,
                None => default_http_builder()?,
            }
            .build()?,
        };
        let upload_client = match self.upload_http_client {
            Some(client) => client,
            None => match self.upload_http_client_builder {
                Some(builder) => builder,
                None => default_http_builder()?,
            }
            .build()?,
        };
        let generated = crate::GeneratedClient::with_client(http.clone())
            .with_base_url(&api_url)
            .with_api_key(api_key)
            // Logging and query responses may exceed the generator's 8 MiB default.
            .with_max_response_body_bytes(usize::MAX);
        let client = Client {
            baseurl: api_url,
            client: http,
            generated,
            inner: ClientContext {
                app_url,
                authorization: Some(authorization),
                org_name,
                organization: None,
                upload_client,
            },
        };
        Ok((client, configured_api_url.is_some()))
    }

    /// Log in and use the explicit API endpoint, or the selected organization's endpoint.
    ///
    /// Selects the first organization when no name was provided. If the server
    /// omits its API URL, retains the configured API endpoint. Discovery happens
    /// before returning the client; existing clones are never retargeted.
    pub async fn build_with_login(self) -> Result<Client, ClientInitError> {
        let org_name = self.org_name.clone();
        let (mut client, explicit_api_url) = self.build_resolved()?;
        let response = client.login().await.map_err(Box::new)?.into_inner();
        let organization = if let Some(name) = org_name {
            response
                .org_info
                .into_iter()
                .find(|org| org.name == name)
                .ok_or(ClientInitError::OrganizationNotFound(name))?
        } else {
            response
                .org_info
                .into_iter()
                .next()
                .ok_or(ClientInitError::NoOrganizations)?
        };
        // The organization's URL replaces a fallback endpoint, but not an
        // explicit one. Without it, the endpoint already resolved stays.
        let selected = match organization.api_url.as_deref() {
            Some(url) if !explicit_api_url => url,
            _ => client.baseurl.as_str(),
        };
        client.baseurl = validate_url(selected, "login API URL")?;
        client.generated = client.generated.with_base_url(&client.baseurl);
        client.inner.org_name = Some(
            HeaderValue::from_str(&organization.name)
                .map_err(|_| ClientInitError::InvalidOrgName)?,
        );
        client.inner.organization = Some(organization);
        Ok(client)
    }
}

/// Select an explicit API URL, then the organization's URL, then the hosted default.
pub fn resolve_login_api_url<'a>(
    explicit: Option<&'a str>,
    organization: Option<&'a str>,
) -> &'a str {
    explicit.or(organization).unwrap_or(DEFAULT_API_URL)
}

/// Resolve a setting from the environment or `.env.braintrust`.
fn ambient_value(ambient: &Ambient, name: &'static str) -> Result<Option<String>, ClientInitError> {
    ambient
        .try_get(name)
        .map_err(|_| ClientInitError::InvalidEnvironment(name))
}

fn validate_url(value: &str, field: &'static str) -> Result<String, ClientInitError> {
    let mut url = reqwest::Url::parse(value).map_err(|_| ClientInitError::InvalidUrl(field))?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
        return Err(ClientInitError::InvalidUrl(field));
    }
    url.set_query(None);
    url.set_fragment(None);
    Ok(url.as_str().trim_end_matches('/').to_owned())
}

fn default_http_builder() -> Result<reqwest::ClientBuilder, ClientInitError> {
    let builder = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .user_agent(concat!(
            env!("CARGO_PKG_NAME"),
            "/",
            env!("CARGO_PKG_VERSION")
        ));
    #[cfg(not(target_arch = "wasm32"))]
    let builder = {
        configure_tls(builder)?
            .connect_timeout(std::time::Duration::from_secs(15))
            .timeout(std::time::Duration::from_secs(15))
    };
    Ok(builder)
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn configure_tls(
    builder: reqwest::ClientBuilder,
) -> Result<reqwest::ClientBuilder, ClientInitError> {
    // Load native roots explicitly so SSL_CERT_FILE also applies to uploads.
    let roots = rustls_native_certs::load_native_certs()
        .certs
        .into_iter()
        .filter_map(|cert| reqwest::Certificate::from_der(cert.as_ref()).ok());
    let mut builder = builder.tls_certs_only(roots);
    let pem = env::var_os("BRAINTRUST_CUSTOM_CA_BUNDLE")
        .filter(|pem| pem.to_str().is_none_or(|pem| !pem.trim().is_empty()));
    if let Some(pem) = pem {
        let pem = pem
            .into_string()
            .map_err(|_| ClientInitError::InvalidEnvironment("BRAINTRUST_CUSTOM_CA_BUNDLE"))?;
        let certificates = reqwest::Certificate::from_pem_bundle(pem.as_bytes())
            .map_err(|error| ClientInitError::InvalidCaBundle(error.to_string()))?;
        if certificates.is_empty() {
            return Err(ClientInitError::InvalidCaBundle(
                "no PEM certificates found".into(),
            ));
        }
        for certificate in certificates {
            builder = builder.add_root_certificate(certificate);
        }
    }
    Ok(builder)
}

#[cfg(target_arch = "wasm32")]
pub(crate) fn configure_tls(
    builder: reqwest::ClientBuilder,
) -> Result<reqwest::ClientBuilder, ClientInitError> {
    Ok(builder)
}
