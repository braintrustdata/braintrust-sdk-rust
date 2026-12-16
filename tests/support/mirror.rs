use axum::{
    body::{to_bytes, Body},
    extract::{Request, State},
    http::{header, StatusCode},
    response::Response,
    routing::any,
    Router,
};
use serde_json::Value;
use std::{
    collections::HashMap,
    sync::{mpsc, Arc},
    time::Duration,
};

pub struct GitHubRun {
    pub id: String,
    pub url: Option<String>,
}

impl GitHubRun {
    pub fn from_env(get: impl Fn(&str) -> Option<String>) -> Option<Self> {
        let nonblank = |name| {
            get(name)
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty())
        };

        let id = nonblank("GITHUB_RUN_ID")?;
        let url = nonblank("GITHUB_SERVER_URL")
            .zip(nonblank("GITHUB_REPOSITORY"))
            .map(|(server, repository)| {
                format!(
                    "{}/{repository}/actions/runs/{id}",
                    server.trim_end_matches('/')
                )
            });
        Some(Self { id, url })
    }
}

#[derive(Clone)]
struct Config {
    mock_url: String,
    uploads: mpsc::Sender<Upload>,
    client: reqwest::Client,
}

pub struct Proxy {
    uri: String,
    task: tokio::task::JoinHandle<()>,
    uploads: Option<mpsc::Sender<Upload>>,
    worker: Option<std::thread::JoinHandle<()>>,
}

enum Upload {
    Payload(bytes::Bytes),
    Drain(tokio::sync::oneshot::Sender<()>),
    Stop,
}

impl Proxy {
    pub async fn from_env(mock_url: &str) -> Option<Self> {
        let project_id = match std::env::var("BRAINTRUST_TEST_MIRROR_PROJECT_ID") {
            Ok(id) if !id.is_empty() => id,
            _ => return None,
        };
        let api_key = std::env::var("BRAINTRUST_API_KEY")
            .expect("BRAINTRUST_API_KEY is required when test trace mirroring is enabled");
        let backend_url = std::env::var("BRAINTRUST_TEST_MIRROR_API_URL")
            .unwrap_or_else(|_| "https://api.braintrust.dev".to_owned());
        Some(
            Self::start(
                mock_url,
                &backend_url,
                &api_key,
                &project_id,
                GitHubRun::from_env(|name| std::env::var(name).ok()),
            )
            .await,
        )
    }

    pub async fn start(
        mock_url: &str,
        backend_url: &str,
        api_key: &str,
        project_id: &str,
        github_run: Option<GitHubRun>,
    ) -> Self {
        let (uploads, receiver) = mpsc::channel();
        let backend_url = backend_url.trim_end_matches('/').to_owned();
        let api_key = api_key.to_owned();
        let project_id = project_id.to_owned();
        let worker = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("create mirror runtime");
            let client = reqwest::Client::builder()
                .timeout(Duration::from_secs(15))
                .build()
                .expect("create mirror client");
            let mut ids = HashMap::new();
            for upload in receiver {
                match upload {
                    Upload::Payload(body) => {
                        if let Err(error) = runtime.block_on(mirror(
                            &client,
                            &backend_url,
                            &api_key,
                            &project_id,
                            github_run.as_ref(),
                            &mut ids,
                            &body,
                        )) {
                            eprintln!("failed to mirror test traces: {error:#}");
                        }
                    }
                    Upload::Drain(done) => {
                        let _ = done.send(());
                    }
                    Upload::Stop => break,
                }
            }
        });
        let config = Arc::new(Config {
            mock_url: mock_url.trim_end_matches('/').to_owned(),
            uploads: uploads.clone(),
            client: reqwest::Client::builder()
                .timeout(Duration::from_secs(15))
                .build()
                .expect("create test proxy client"),
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind test proxy");
        let uri = format!(
            "http://{}",
            listener.local_addr().expect("test proxy address")
        );
        let app = Router::new().fallback(any(forward)).with_state(config);
        let task = tokio::spawn(async move {
            if let Err(error) = axum::serve(listener, app).await {
                eprintln!("test trace proxy failed: {error}");
            }
        });
        Self {
            uri,
            task,
            uploads: Some(uploads),
            worker: Some(worker),
        }
    }

    #[allow(dead_code)]
    pub async fn drain(&self) {
        let (done, received) = tokio::sync::oneshot::channel();
        self.uploads
            .as_ref()
            .unwrap()
            .send(Upload::Drain(done))
            .expect("mirror worker stopped");
        received.await.expect("mirror worker stopped");
    }

    pub fn uri(&self) -> String {
        self.uri.clone()
    }
}

impl Drop for Proxy {
    fn drop(&mut self) {
        self.task.abort();
        // Process all accepted uploads before the fixture disappears.
        if let Some(uploads) = self.uploads.take() {
            if uploads.send(Upload::Stop).is_err() {
                eprintln!("test trace mirror worker stopped");
            }
        }
        if let Some(worker) = self.worker.take() {
            if worker.join().is_err() {
                eprintln!("test trace mirror worker panicked");
            }
        }
    }
}

async fn forward(State(config): State<Arc<Config>>, request: Request) -> Response {
    let (parts, body) = request.into_parts();
    let body = match to_bytes(body, usize::MAX).await {
        Ok(body) => body,
        Err(_) => {
            return Response::builder()
                .status(StatusCode::BAD_REQUEST)
                .body(Body::empty())
                .unwrap()
        }
    };
    let path = parts.uri.path_and_query().map_or("/", |path| path.as_str());
    let mut mock = config
        .client
        .request(parts.method.clone(), format!("{}{path}", config.mock_url));
    for (name, value) in &parts.headers {
        if name != header::HOST && name != header::CONTENT_LENGTH {
            mock = mock.header(name, value);
        }
    }
    if parts.method == axum::http::Method::POST
        && parts.uri.path() == "/logs3"
        && config.uploads.send(Upload::Payload(body.clone())).is_err()
    {
        eprintln!("test trace mirror worker stopped");
    }
    let response = mock.body(body).send().await;
    match response {
        Ok(response) => {
            let status = response.status();
            let headers = response.headers().clone();
            match response.bytes().await {
                Ok(body) => {
                    let mut result = Response::new(Body::from(body));
                    *result.status_mut() = status;
                    *result.headers_mut() = headers;
                    result
                }
                Err(_) => Response::builder()
                    .status(StatusCode::BAD_GATEWAY)
                    .body(Body::empty())
                    .unwrap(),
            }
        }
        Err(_) => Response::builder()
            .status(StatusCode::BAD_GATEWAY)
            .body(Body::empty())
            .unwrap(),
    }
}

async fn mirror(
    client: &reqwest::Client,
    backend_url: &str,
    api_key: &str,
    project_id: &str,
    github_run: Option<&GitHubRun>,
    ids: &mut HashMap<String, String>,
    body: &[u8],
) -> anyhow::Result<()> {
    let mut payload: Value = serde_json::from_slice(body)?;
    let rows = payload
        .get_mut("rows")
        .and_then(Value::as_array_mut)
        .ok_or_else(|| anyhow::anyhow!("missing rows"))?;
    for row in rows {
        let row = row
            .as_object_mut()
            .ok_or_else(|| anyhow::anyhow!("row is not an object"))?;
        for key in ["experiment_id", "dataset_id", "prompt_session_id"] {
            row.remove(key);
        }
        row.insert("project_id".into(), project_id.into());
        row.insert("log_id".into(), "g".into());
        for key in ["id", "span_id", "root_span_id"] {
            if let Some(value) = row.get_mut(key) {
                remap_id(value, ids);
            }
        }
        if let Some(parents) = row.get_mut("span_parents").and_then(Value::as_array_mut) {
            for parent in parents {
                remap_id(parent, ids);
            }
        }
        if row.contains_key("comment") {
            if let Some(target) = row
                .get_mut("origin")
                .and_then(|origin| origin.get_mut("id"))
            {
                remap_id(target, ids);
            }
        }
        if let Some(run) = github_run {
            let metadata = row.entry("metadata").or_insert(Value::Null);
            if metadata.is_null() {
                *metadata = Value::Object(Default::default());
            }
            if let Some(metadata) = metadata.as_object_mut() {
                metadata.insert("github_run_id".into(), run.id.as_str().into());
                if let Some(url) = &run.url {
                    metadata.insert("github_run_url".into(), url.as_str().into());
                }
            }
        }
    }
    client
        .post(format!("{backend_url}/logs3"))
        .bearer_auth(api_key)
        .json(&payload)
        .send()
        .await?
        .error_for_status()?;
    Ok(())
}

fn remap_id(value: &mut Value, ids: &mut HashMap<String, String>) {
    if let Some(original) = value.as_str() {
        *value = ids
            .entry(original.to_owned())
            .or_insert_with(|| uuid::Uuid::new_v4().to_string())
            .clone()
            .into();
    }
}
