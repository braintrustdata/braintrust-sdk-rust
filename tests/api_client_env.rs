//! Environment builders run in child processes so tests never mutate the
//! environment of a multithreaded test runner.

use std::process::{Command, Output};

use braintrust_sdk_rust::api;
use serde_json::json;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn child_command(test: &str) -> Command {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command.args(["--exact", test, "--ignored", "--nocapture"]);
    command
}

fn assert_success(output: Output) {
    assert!(
        output.status.success(),
        "child test failed:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[tokio::test]
async fn default_builder_uses_environment_key_and_endpoint() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/dataset"))
        .and(header("authorization", "Bearer environment-key"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"objects": []})))
        .expect(1)
        .mount(&server)
        .await;
    let url = server.uri();
    let output = tokio::task::spawn_blocking(move || {
        child_command("environment_key_child")
            .env("BRAINTRUST_API_KEY", "environment-key")
            .env("BRAINTRUST_API_URL", url)
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    assert_success(output);
}

#[tokio::test]
async fn explicit_configuration_overrides_the_environment() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/dataset"))
        .and(header("authorization", "Bearer explicit-key"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"objects": []})))
        .expect(1)
        .mount(&server)
        .await;
    let url = server.uri();
    let output = tokio::task::spawn_blocking(move || {
        child_command("explicit_key_child")
            .env("BRAINTRUST_API_KEY", "unused-environment-key")
            .env("BRAINTRUST_API_URL", "https://unused.example.invalid")
            .env("TEST_API_URL", url)
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    assert_success(output);
}

#[tokio::test]
async fn blank_environment_falls_back_to_the_nearest_env_braintrust() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/dataset"))
        .and(header("authorization", "Bearer file-key"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"objects": []})))
        .expect(1)
        .mount(&server)
        .await;
    let root = std::env::temp_dir().join(format!("braintrust-api-env-{}", uuid::Uuid::new_v4()));
    let cwd = root.join("nested");
    std::fs::create_dir_all(&cwd).unwrap();
    std::fs::write(
        root.join(".env.braintrust"),
        format!(
            "BRAINTRUST_API_KEY=file-key\nBRAINTRUST_API_URL={}\n",
            server.uri()
        ),
    )
    .unwrap();
    let child_cwd = cwd.clone();
    let output = tokio::task::spawn_blocking(move || {
        child_command("file_key_child")
            .current_dir(child_cwd)
            .env("BRAINTRUST_API_KEY", "  ")
            .env("BRAINTRUST_API_URL", "")
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    std::fs::remove_dir_all(root).unwrap();
    assert_success(output);
}

#[test]
fn default_builder_reports_missing_key() {
    // An empty `.env.braintrust` stops the search before any developer file.
    let cwd = std::env::temp_dir().join(format!("braintrust-api-env-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&cwd).unwrap();
    std::fs::write(cwd.join(".env.braintrust"), "").unwrap();
    let output = child_command("missing_key_child")
        .current_dir(&cwd)
        .env_remove("BRAINTRUST_API_KEY")
        .env_remove("BRAINTRUST_API_URL")
        .output()
        .unwrap();
    std::fs::remove_dir_all(cwd).unwrap();
    assert_success(output);
}

#[tokio::test]
async fn default_api_url_ignores_the_environment_and_yields_to_login() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/apikey/login"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "org_info": [{
                "id": "org-id",
                "name": "org",
                "api_url": "https://org.example.com"
            }]
        })))
        .expect(1)
        .mount(&server)
        .await;
    let url = server.uri();
    let output = tokio::task::spawn_blocking(move || {
        child_command("default_api_url_child")
            .env("BRAINTRUST_API_URL", "https://ambient.example.invalid")
            .env("TEST_APP_URL", url)
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    assert_success(output);
}

#[tokio::test]
#[ignore = "run by the parent test with an isolated process environment"]
async fn environment_key_child() {
    let client = api::Client::builder().build().unwrap();
    assert!(!format!("{client:?}").contains("environment-key"));
    client.get_dataset_builder().send().await.unwrap();
}

#[tokio::test]
#[ignore = "run by the parent test with an isolated process environment"]
async fn explicit_key_child() {
    let client = api::Client::builder()
        .api_key("explicit-key")
        .api_url(std::env::var("TEST_API_URL").unwrap())
        .build()
        .unwrap();
    assert!(!format!("{client:?}").contains("explicit-key"));
    client.get_dataset_builder().send().await.unwrap();
}

#[tokio::test]
#[ignore = "run by the parent test with an isolated process environment"]
async fn file_key_child() {
    let client = api::Client::builder().build().unwrap();
    client.get_dataset_builder().send().await.unwrap();
    // The file's values are never copied into the process environment.
    assert_eq!(std::env::var("BRAINTRUST_API_KEY").as_deref(), Ok("  "));
}

#[tokio::test]
#[ignore = "run by the parent test with an isolated process environment"]
async fn default_api_url_child() {
    let builder = || {
        api::Client::builder()
            .api_key("key")
            .app_url(std::env::var("TEST_APP_URL").unwrap())
            .default_api_url("https://default.example.com")
    };
    let client = builder().build().unwrap();
    assert_eq!(client.baseurl(), "https://default.example.com");
    let client = builder().build_with_login().await.unwrap();
    assert_eq!(client.baseurl(), "https://org.example.com");
}

#[test]
#[ignore = "run by the parent test with an isolated process environment"]
fn missing_key_child() {
    assert!(matches!(
        api::Client::builder().build(),
        Err(api::ClientInitError::MissingApiKey)
    ));
}
