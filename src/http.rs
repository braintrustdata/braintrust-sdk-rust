use std::ffi::OsString;
use std::path::PathBuf;

use reqwest::Client;
use std::sync::{Arc, Mutex};
use tokio::runtime::Id as RuntimeId;

use crate::error::{BraintrustError, Result};

/// A reusable transport profile and its identity, so only rows sharing a
/// profile share a request.
#[derive(Clone, Debug)]
pub(crate) struct SharedHttp {
    pool: Arc<ProfilePool>,
    pub identity: u64,
}
#[derive(Debug)]
struct Settings {
    timeout: std::time::Duration,
    user_agent: String,
    certificates: Vec<reqwest::Certificate>,
}
impl Settings {
    fn build(&self) -> Result<Client> {
        Self::finish(self.builder())
    }

    /// A client that sends each request at most once.
    fn build_send_once(&self) -> Result<Client> {
        Self::finish(self.builder().retry(reqwest::retry::never()))
    }

    fn finish(builder: reqwest::ClientBuilder) -> Result<Client> {
        builder
            .build()
            .map_err(|err| BraintrustError::InvalidConfig(err.to_string()))
    }

    fn builder(&self) -> reqwest::ClientBuilder {
        let mut builder = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(self.timeout)
            .user_agent(&self.user_agent);
        for certificate in &self.certificates {
            builder = builder.add_root_certificate(certificate.clone());
        }
        builder
    }
}
/// The profile owns its pool, including its lifetime after cache eviction.
#[derive(Debug)]
struct ProfilePool {
    settings: Settings,
    clients: Mutex<Clients>,
}

#[derive(Debug)]
struct Clients {
    runtime: Option<RuntimeId>,
    api: Client,
    /// Built when an ingest key is first used.
    ingest: Option<Client>,
}

impl SharedHttp {
    pub fn client(&self) -> Client {
        self.clients().api.clone()
    }

    /// The client for ingest key requests, which are never sent again.
    pub fn ingest_client(&self) -> Client {
        self.clients()
            .ingest
            .get_or_insert_with(|| {
                self.pool
                    .settings
                    .build_send_once()
                    .expect("validated HTTP client settings")
            })
            .clone()
    }

    fn clients(&self) -> std::sync::MutexGuard<'_, Clients> {
        let runtime = tokio::runtime::Handle::try_current().ok().map(|h| h.id());
        let mut clients = self.pool.clients.lock().unwrap();
        if let Some(runtime) = runtime {
            // The first runtime adopts the validated client. After a runtime
            // shuts down, use a fresh pool so old connections cannot stall it.
            if clients.runtime.is_some_and(|previous| previous != runtime) {
                clients.ingest = None;
                clients.api = self
                    .pool
                    .settings
                    .build()
                    .expect("validated HTTP client settings");
            }
            clients.runtime = Some(runtime);
        }
        clients
    }
}

pub(crate) const CUSTOM_CA_BUNDLE_ENV: &str = "BRAINTRUST_CUSTOM_CA_BUNDLE";
const USER_AGENT: &str = concat!(env!("CARGO_PKG_NAME"), "/", env!("CARGO_PKG_VERSION"));

#[derive(Clone, Debug)]
pub(crate) enum CaBundleConfig {
    File(PathBuf),
    Pem { contents: Vec<u8>, source: String },
    Environment(OsString),
}

impl CaBundleConfig {
    pub(crate) fn from_environment() -> Option<Self> {
        // A blank value is unset, like other Braintrust settings.
        std::env::var_os(CUSTOM_CA_BUNDLE_ENV)
            .filter(|pem| pem.to_str().is_none_or(|pem| !pem.trim().is_empty()))
            .map(Self::Environment)
    }

    pub(crate) fn from_pem(contents: impl AsRef<[u8]>, source: impl Into<String>) -> Self {
        Self::Pem {
            contents: contents.as_ref().to_vec(),
            source: source.into(),
        }
    }

    fn load_pem(&self) -> Result<(Vec<u8>, String)> {
        match self {
            Self::File(path) => std::fs::read(path)
                .map(|contents| (contents, path.display().to_string()))
                .map_err(|err| {
                    BraintrustError::InvalidConfig(format!(
                        "failed to read CA bundle {}: {}",
                        path.display(),
                        err
                    ))
                }),
            Self::Pem { contents, source } => Ok((contents.clone(), source.clone())),
            Self::Environment(value) => value
                .clone()
                .into_string()
                .map(|value| (value.into_bytes(), CUSTOM_CA_BUNDLE_ENV.to_string()))
                .map_err(|_| {
                    BraintrustError::InvalidConfig(format!(
                        "{} must contain valid UTF-8 PEM data",
                        CUSTOM_CA_BUNDLE_ENV
                    ))
                }),
        }
    }
}

pub(crate) fn build_http_client(
    timeout: std::time::Duration,
    ca_bundle: Option<&CaBundleConfig>,
    user_agent: Option<&str>,
) -> Result<SharedHttp> {
    #[derive(PartialEq, Eq)]
    struct Profile {
        timeout: std::time::Duration,
        pem: Option<Vec<u8>>,
        user_agent: String,
        proxy: Vec<Option<OsString>>,
    }
    type Pools = std::sync::Mutex<std::collections::VecDeque<(Profile, SharedHttp)>>;
    static POOLS: std::sync::OnceLock<Pools> = std::sync::OnceLock::new();
    let loaded = ca_bundle.map(CaBundleConfig::load_pem).transpose()?;
    let profile = Profile {
        timeout,
        pem: loaded.as_ref().map(|(pem, _)| pem.clone()),
        user_agent: user_agent.unwrap_or(USER_AGENT).to_owned(),
        proxy: [
            "HTTP_PROXY",
            "HTTPS_PROXY",
            "ALL_PROXY",
            "NO_PROXY",
            "http_proxy",
            "https_proxy",
            "all_proxy",
            "no_proxy",
        ]
        .map(std::env::var_os)
        .to_vec(),
    };
    let mut pools = POOLS.get_or_init(Default::default).lock().unwrap();
    if let Some(index) = pools.iter().position(|(key, _)| key == &profile) {
        let entry = pools.remove(index).unwrap();
        let client = entry.1.clone();
        pools.push_back(entry);
        return Ok(client);
    }
    let mut certificates = Vec::new();
    if let Some((pem, source)) = loaded {
        let certs = reqwest::Certificate::from_pem_bundle(&pem).map_err(|err| {
            BraintrustError::InvalidConfig(format!(
                "failed to parse PEM certificates from CA bundle {}: {}",
                source, err
            ))
        })?;
        if certs.is_empty() {
            return Err(BraintrustError::InvalidConfig(format!(
                "CA bundle {} did not contain any PEM certificates",
                source
            )));
        }
        certificates = certs;
    }
    let settings = Settings {
        timeout,
        user_agent: user_agent.unwrap_or(USER_AGENT).to_owned(),
        certificates,
    };
    let http = settings.build()?;
    static NEXT_PROFILE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let client = SharedHttp {
        pool: Arc::new(ProfilePool {
            settings,
            clients: Mutex::new(Clients {
                runtime: None,
                api: http,
                ingest: None,
            }),
        }),
        identity: NEXT_PROFILE.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
    };
    if pools.len() >= 32 {
        pools.pop_front();
    }
    pools.push_back((profile, client.clone()));
    Ok(client)
}

/// Scope shared connection pools to one request's credentials and endpoints.
pub(crate) fn api_client_builder(
    http: &reqwest::Client,
    api_url: &str,
    app_url: &str,
    token: &str,
    org_name: Option<&str>,
) -> crate::api::ClientBuilder {
    let builder = crate::api::Client::builder()
        .api_key(token)
        .api_url(api_url)
        .app_url(app_url)
        .http_client(http.clone())
        .upload_http_client(http.clone());
    match org_name {
        Some(org) => builder.org_name(org),
        None => builder,
    }
}

pub(crate) fn api_client(
    http: &reqwest::Client,
    api_url: &str,
    app_url: &str,
    token: &str,
    org_name: Option<&str>,
) -> Result<crate::api::Client> {
    api_client_builder(http, api_url, app_url, token, org_name)
        .build()
        .map_err(|error| BraintrustError::InvalidConfig(error.to_string()))
}

/// Preserve HTTP status and response body while adapting API client errors.
pub(crate) async fn api_result<T>(
    result: std::result::Result<T, crate::api::Error<serde_json::Value>>,
) -> Result<T> {
    match result {
        Ok(value) => Ok(value),
        Err(crate::api::Error::Api(response)) => {
            let message = match response.parse_error {
                Some(error) => format!("{error}; response body: {}", response.body),
                None => response.body,
            };
            Err(BraintrustError::Api {
                status: response.status,
                message,
            })
        }
        Err(crate::api::Error::Transport(crate::api::HttpError::Network(error)))
        | Err(crate::api::Error::Transport(crate::api::HttpError::Middleware(
            reqwest_middleware::Error::Reqwest(error),
        ))) => Err(crate::HttpError::new(error).into()),
        Err(crate::api::Error::Transport(
            crate::api::HttpError::Config(message) | crate::api::HttpError::Serialization(message),
        )) => Err(BraintrustError::InvalidConfig(message)),
        // Other middleware failures and client timeouts can succeed on retry.
        Err(crate::api::Error::Transport(error)) if error.is_retryable() => {
            Err(BraintrustError::Network(error.to_string()))
        }
        Err(error) => Err(BraintrustError::Background(error.to_string())),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use rcgen::generate_simple_self_signed;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio::task::JoinHandle;
    use tokio_rustls::rustls::crypto::aws_lc_rs;
    use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
    use tokio_rustls::rustls::ServerConfig;
    use tokio_rustls::TlsAcceptor;

    use super::*;

    // Returns true in the parent once the isolated test has completed.
    pub(crate) fn run_isolated(name: &str) -> bool {
        const CHILD: &str = "BRAINTRUST_SDK_ISOLATED_TEST";
        if std::env::var(CHILD).ok().as_deref() == Some(name) {
            return false;
        }
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name, "--nocapture"])
            .env(CHILD, name)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "isolated test {name} failed:\n{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        true
    }

    pub(crate) const VALID_TEST_CERT_PEM: &str = r#"-----BEGIN CERTIFICATE-----
MIICpDCCAYwCCQDtlc4RX+IuODANBgkqhkiG9w0BAQsFADAUMRIwEAYDVQQDDAls
b2NhbGhvc3QwHhcNMjYwMzE3MTY1MzAyWhcNMjYwMzE4MTY1MzAyWjAUMRIwEAYD
VQQDDAlsb2NhbGhvc3QwggEiMA0GCSqGSIb3DQEBAQUAA4IBDwAwggEKAoIBAQDX
K/y/7AlhzPBkIbiEiCt/l1Qfa99h8FdblOe8BCeJkpoW4Fw10mZnWBgX6peZMF7j
p4rjtIJTWkfl8eNoTPdOkYfmi6B3AwAZzl7VQCMgE0gCFkIrgXrkeLqP+q231UxE
wKgilRG3DWFfELZCQeFtq0jSBcnyWybw+o9SgajaQ+SJg7lbgT6o+8AwHQ54HBo+
VVZJ2CybZvmijQXGiVCMpZ34nxJVW/i6AbsFwp+CLMHOFjrpLuZpv61EnZaGsqsF
RG/VPiNca769Dr8YG4RtPRBKvyDMnUqEDkGwYXrhAVxvI3kKlQq3MHppGCSsjnVl
oqhWm//sE7znMJtuzIf7AgMBAAEwDQYJKoZIhvcNAQELBQADggEBAD1zS7eOkfU2
IzxjW7MAJce5JrAcRWWe3L2ORx+y+PS4uI0ms1FM4AopZ2FxXdbSSXLf5bqC2f2i
qy+8YbVdZacFtFLmnZicCXP86Na5JUYxZERDyqKN4GFwSrfELwLsuv9TWpir+p/H
3XxQ/8/eJdTHOunNtl4BVUefjGp9PVNb6NFvLDkSkNN37KcjNpB9jPVK970uZ5lb
kOx6ulbMXpNH73h5rwzgs6FbVbcAavPJKYGr170rDRxidpfRz3ex+RBQvcfFQeRx
NP64Q8OosOHraKRn7bvST7bXvGFZUp06aIFrlwdmSQPXU/6o4zYNmkR4RVv4VvQ7
cb0bfZ7fHHs=
-----END CERTIFICATE-----
"#;

    #[test]
    fn pools_are_reused_only_for_matching_transport_profiles() {
        let timeout = Duration::from_secs(3);
        let first = build_http_client(timeout, None, Some("pool-test")).unwrap();
        let same = build_http_client(timeout, None, Some("pool-test")).unwrap();
        let different = build_http_client(timeout, None, Some("other-pool-test")).unwrap();
        assert!(Arc::ptr_eq(&first.pool, &same.pool));
        assert!(!Arc::ptr_eq(&first.pool, &different.pool));
    }

    pub(crate) fn write_temp_bundle(contents: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "braintrust-sdk-rust-ca-bundle-{}.pem",
            uuid::Uuid::new_v4()
        ));
        std::fs::write(&path, contents).expect("write temp bundle");
        path
    }

    async fn start_tls_server(expected_connections: usize) -> (String, String, JoinHandle<()>) {
        let certificate = generate_simple_self_signed(vec!["127.0.0.1".to_string()])
            .expect("generate test certificate");
        let certificate_pem = certificate.cert.pem();
        let certificate_der: CertificateDer<'static> = certificate.cert.der().clone();
        let private_key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(
            certificate.key_pair.serialize_der(),
        ));
        let provider = Arc::new(aws_lc_rs::default_provider());
        let server_config = ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .expect("configure TLS protocol versions")
            .with_no_client_auth()
            .with_single_cert(vec![certificate_der], private_key)
            .expect("configure TLS server");
        let acceptor = TlsAcceptor::from(Arc::new(server_config));
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind TLS test server");
        let address = listener.local_addr().expect("test server address");

        let server = tokio::spawn(async move {
            for _ in 0..expected_connections {
                let (stream, _) = listener.accept().await.expect("accept test connection");
                let Ok(mut stream) = acceptor.accept(stream).await else {
                    continue;
                };
                let mut request = Vec::new();
                loop {
                    let mut chunk = [0_u8; 1024];
                    let read = stream.read(&mut chunk).await.expect("read test request");
                    if read == 0 {
                        break;
                    }
                    request.extend_from_slice(&chunk[..read]);
                    let Some(header_end) = request.windows(4).position(|w| w == b"\r\n\r\n") else {
                        continue;
                    };
                    let headers = std::str::from_utf8(&request[..header_end]).unwrap();
                    let body_len = headers
                        .lines()
                        .find_map(|line| {
                            let (name, value) = line.split_once(':')?;
                            name.eq_ignore_ascii_case("content-length")
                                .then(|| value.trim().parse::<usize>().unwrap())
                        })
                        .unwrap_or(0);
                    if request.len() >= header_end + 4 + body_len {
                        break;
                    }
                }
                stream
                    .write_all(
                        b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok",
                    )
                    .await
                    .expect("write test response");
                stream.shutdown().await.expect("close test connection");
            }
        });

        (format!("https://{address}"), certificate_pem, server)
    }

    #[test]
    fn rejects_missing_bundle_path() {
        let path = std::env::temp_dir().join(format!(
            "braintrust-sdk-rust-missing-{}.pem",
            uuid::Uuid::new_v4()
        ));

        let config = CaBundleConfig::File(path);
        let err = build_http_client(Duration::from_secs(1), Some(&config), None).unwrap_err();

        assert!(matches!(err, BraintrustError::InvalidConfig(_)));
        assert!(err.to_string().contains("failed to read CA bundle"));
    }

    #[test]
    fn rejects_empty_bundle() {
        let path = write_temp_bundle("");

        let config = CaBundleConfig::File(path.clone());
        let err = build_http_client(Duration::from_secs(1), Some(&config), None).unwrap_err();
        std::fs::remove_file(&path).expect("remove temp bundle");

        assert!(matches!(err, BraintrustError::InvalidConfig(_)));
        assert!(err
            .to_string()
            .contains("did not contain any PEM certificates"));
    }

    #[test]
    fn rejects_malformed_bundle() {
        let path = write_temp_bundle(
            "-----BEGIN CERTIFICATE-----\nnot-base64\n-----END CERTIFICATE-----\n",
        );

        let config = CaBundleConfig::File(path.clone());
        let err = build_http_client(Duration::from_secs(1), Some(&config), None).unwrap_err();
        std::fs::remove_file(&path).expect("remove temp bundle");

        assert!(matches!(err, BraintrustError::InvalidConfig(_)));
        assert!(err.to_string().contains("failed to parse PEM certificates"));
    }

    #[test]
    fn rejects_malformed_raw_pem_bundle() {
        let config = CaBundleConfig::from_pem(
            "-----BEGIN CERTIFICATE-----\nnot-base64\n-----END CERTIFICATE-----\n",
            CUSTOM_CA_BUNDLE_ENV,
        );

        let err = build_http_client(Duration::from_secs(1), Some(&config), None).unwrap_err();

        assert!(matches!(err, BraintrustError::InvalidConfig(_)));
        assert!(err.to_string().contains(CUSTOM_CA_BUNDLE_ENV));
        assert!(err.to_string().contains("failed to parse PEM certificates"));
    }

    #[test]
    fn accepts_valid_bundle() {
        let path = write_temp_bundle(VALID_TEST_CERT_PEM);

        let config = CaBundleConfig::File(path.clone());
        let client = build_http_client(Duration::from_secs(1), Some(&config), None);
        std::fs::remove_file(&path).expect("remove temp bundle");

        assert!(client.is_ok());
    }

    #[test]
    fn accepts_multiple_pem_certificates() {
        let bundle = format!("{VALID_TEST_CERT_PEM}{VALID_TEST_CERT_PEM}");
        let config = CaBundleConfig::from_pem(bundle, "test bundle");

        let client = build_http_client(Duration::from_secs(1), Some(&config), None);

        assert!(client.is_ok());
    }

    #[tokio::test]
    async fn multi_certificate_ca_bundle_enables_private_tls_server() {
        let (url, certificate_pem, server) = start_tls_server(2).await;

        let default_client =
            build_http_client(Duration::from_secs(1), None, None).expect("default client");
        let api = api_client(
            &default_client.client(),
            &url,
            crate::api::DEFAULT_APP_URL,
            "test-key",
            None,
        )
        .unwrap();
        assert!(api
            .btql(&serde_json::json!({"query":"select 1"}))
            .await
            .is_err());

        let unrelated_certificate = generate_simple_self_signed(vec!["unrelated.test".to_string()])
            .expect("generate unrelated test certificate");
        let bundle = format!("{}{certificate_pem}", unrelated_certificate.cert.pem());
        let config = CaBundleConfig::from_pem(bundle, "test bundle");
        // Long enough for a TLS handshake while the rest of the suite runs.
        let custom_ca_client = build_http_client(Duration::from_secs(10), Some(&config), None)
            .expect("custom CA client");
        let api = api_client(
            &custom_ca_client.client(),
            &url,
            crate::api::DEFAULT_APP_URL,
            "test-key",
            None,
        )
        .unwrap();
        let response = api
            .btql(&serde_json::json!({"query":"select 1"}))
            .await
            .expect("custom CA request");
        assert!(response.status().is_success());

        server.await.expect("TLS test server task");
    }

    #[tokio::test]
    async fn environment_ca_bundle_enables_private_tls_server() {
        if run_isolated("http::tests::environment_ca_bundle_enables_private_tls_server") {
            return;
        }
        let original = std::env::var_os(CUSTOM_CA_BUNDLE_ENV);
        let (url, certificate_pem, server) = start_tls_server(1).await;
        std::env::set_var(CUSTOM_CA_BUNDLE_ENV, certificate_pem);

        let config = CaBundleConfig::from_environment().expect("environment CA bundle");
        // Long enough for a TLS handshake while the rest of the suite runs.
        let client = build_http_client(Duration::from_secs(10), Some(&config), None)
            .expect("custom CA client");
        let api = api_client(
            &client.client(),
            &url,
            crate::api::DEFAULT_APP_URL,
            "test-key",
            None,
        )
        .unwrap();
        let response = api
            .btql(&serde_json::json!({"query":"select 1"}))
            .await
            .expect("custom CA request");

        match original {
            Some(value) => std::env::set_var(CUSTOM_CA_BUNDLE_ENV, value),
            None => std::env::remove_var(CUSTOM_CA_BUNDLE_ENV),
        }

        assert!(response.status().is_success());
        server.await.expect("TLS test server task");
    }
}

#[cfg(test)]
mod parity_tests {
    use super::*;

    #[tokio::test]
    async fn decode_errors_keep_http_status_for_retry_classification() {
        for status in [200, 400, 503] {
            let error = crate::api::Error::Api(crate::api::ApiError {
                status,
                headers: Default::default(),
                body: "payload".into(),
                raw_body: b"payload".to_vec(),
                typed: None,
                parse_error: Some("failed to decode response".into()),
            });
            let error = api_result::<()>(Err(error)).await.unwrap_err();
            assert!(
                matches!(error, BraintrustError::Api { status: actual, .. } if actual == status)
            );
        }
    }
}
