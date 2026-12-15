use axum::{
    body::{to_bytes, Body},
    extract::{Request, State},
    http::{header, StatusCode},
    response::Response,
    routing::any,
    Router,
};
use serde_json::Value;
use std::{sync::Arc, time::Duration};

#[derive(Clone)]
struct Config {
    mock_url: String,
    backend_url: String,
    api_key: String,
    project_id: String,
    client: reqwest::Client,
}

pub struct Proxy {
    uri: String,
    task: tokio::task::JoinHandle<()>,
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
        Some(Self::start(mock_url, &backend_url, &api_key, &project_id).await)
    }

    pub async fn start(mock_url: &str, backend_url: &str, api_key: &str, project_id: &str) -> Self {
        let config = Arc::new(Config {
            mock_url: mock_url.trim_end_matches('/').to_owned(),
            backend_url: backend_url.trim_end_matches('/').to_owned(),
            api_key: api_key.to_owned(),
            project_id: project_id.to_owned(),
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
        Self { uri, task }
    }

    pub fn uri(&self) -> String {
        self.uri.clone()
    }
}

impl Drop for Proxy {
    fn drop(&mut self) {
        self.task.abort();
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
    let mock = mock.body(body.clone()).send();
    let mirror = async {
        if parts.method != axum::http::Method::POST || parts.uri.path() != "/logs3" {
            return;
        }
        let result = async {
            let mut payload: Value = serde_json::from_slice(&body)?;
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
                row.insert("project_id".into(), config.project_id.clone().into());
                row.insert("log_id".into(), "g".into());
            }
            config
                .client
                .post(format!("{}/logs3", config.backend_url))
                .bearer_auth(&config.api_key)
                .json(&payload)
                .send()
                .await?
                .error_for_status()?;
            Ok::<_, anyhow::Error>(())
        }
        .await;
        if let Err(error) = result {
            eprintln!("failed to mirror test traces: {error:#}");
        }
    };
    let (response, ()) = tokio::join!(mock, mirror);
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
