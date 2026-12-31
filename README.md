[![Braintrust](./braintrust-logo.svg)](https://www.braintrust.dev/)

# braintrust-sdk-rust

Rust SDK for [Braintrust](https://braintrust.dev) logging, tracing, and evaluations.
This alpha SDK may introduce breaking changes before 1.0.

## Installation

Requires Rust 1.88 or newer.

The examples in this README track the `main` branch. The latest published
release, `0.1.0-alpha.2`, predates this API, so depend on the repository until
the next release is published:

```toml
[dependencies]
braintrust-sdk-rust = { git = "https://github.com/braintrustdata/braintrust-sdk-rust" }
# For the async example below:
anyhow = "1"
serde_json = "1"
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
```

## Logging and tracing

Set `BRAINTRUST_API_KEY` (see [Configuration](#configuration)), then create a client:

```rust,no_run
use braintrust_sdk_rust::{BraintrustClient, SpanLog};
use serde_json::json;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let client = BraintrustClient::builder().default_project("my-project").build().await?;
    let span = client.span_builder().await?.name("greeting").build();
    span.log(SpanLog::builder()
        .input(json!({"prompt": "Hello"}))
        .output(json!({"response": "Hi!"}))
        .build());
    span.end().await?;
    client.flush().await?;
    Ok(())
}
```

A root span is typed `task` by default, or `eval` when it comes from an
experiment. A child span, built with a parent span's `ParentSpanInfo`, has no
type unless you set one, as in `.span_type(SpanType::Llm)`; `.span_type(None)`
leaves any span untyped.

Writes are submitted when called. A flush covers every accepted write still
pending when `flush()` is called, and fails if any of them fails. A batch that
fails before the flush starts has already retired: its own write completions
report the failure, and the flush does not. To confirm a particular write, await
its completion, as with `span.end()` above; await the flush before exiting so
pending writes are delivered.

Operations return `Completion<T, E>`. Await one to obtain the result; dropping the
completion leaves accepted work running. `completion.submission()` reports immediate
rejection, such as a full or closed queue. High-level operations can still fail later
during registration or delivery. Repeated `span.end()` calls observe the same final
write. Ended spans ignore further mutations.

## Configuration

Each client setting comes from the first of these that provides a value:

1. the builder method, such as `.api_key()` or `.default_project()`;
2. the environment variable, unless it is empty or whitespace-only;
3. the nearest `.env.braintrust` file, found by searching the working directory
   and up to 64 parent directories;
4. the default.

| Setting | Builder method | Variable | Default |
| --- | --- | --- | --- |
| API key | `api_key` | `BRAINTRUST_API_KEY` | required unless login is skipped or an ingest key is set |
| [Ingest key](#ingest-keys) | `ingest_key` | `BRAINTRUST_INGEST_KEY` (environment only) | none |
| App URL | `app_url` | `BRAINTRUST_APP_URL` | `https://www.braintrust.dev` |
| API URL | `api_url` | `BRAINTRUST_API_URL` | `https://api.braintrust.dev`, or the organization's |
| Organization | `org_name` | `BRAINTRUST_ORG_NAME` | first organization returned by login |
| Default project | `default_project` | `BRAINTRUST_PROJECT` | none |
| Span-origin environment | `environment` | `BRAINTRUST_ENVIRONMENT_TYPE`, `BRAINTRUST_ENVIRONMENT_NAME` | detected from CI and hosting variables |

`BRAINTRUST_DEFAULT_PROJECT` is a legacy name for `BRAINTRUST_PROJECT`. It is
read from the environment only, after `BRAINTRUST_PROJECT` and before
`.env.braintrust`.

`.env.braintrust` uses dotenv syntax (`KEY=value`, optional `export`, quotes and
`#` comments). The SDK reads only the variables in the table from it, and never
copies them into the process environment. The nearest file is the only one
consulted: if it lacks a variable, the SDK does not look in parent
directories. The SDK does not load other dotenv files such as `.env`.

Settings are resolved once, when the client is built. The file is only read if a
setting the client needs has no builder or environment value. Later changes to
the environment, the working directory or the file do not affect an existing
client. `CI` counts as a CI signal only when it is set to a value other than
`false`, `0`, `no` or `off`.

## Ingest keys

An ingest key is a public credential that can only write logs to one project, so
you can ship it in applications that must not contain an API key. Pass the full
URL to `ingest_key`, or set `BRAINTRUST_INGEST_KEY`:

```rust,no_run
use braintrust_sdk_rust::BraintrustClient;

# async fn example() -> anyhow::Result<()> {
let client = BraintrustClient::builder()
    .ingest_key("https://bt-ik-<token>@<host>/ingest")
    .build()
    .await?;
# Ok(())
# }
```

`api_key` and `BRAINTRUST_API_KEY` accept ingest keys too. The first configured
credential is used: `api_key`, `ingest_key`, `BRAINTRUST_API_KEY` (including
`.env.braintrust`), then `BRAINTRUST_INGEST_KEY`.

The key selects the endpoint and project, so configured URLs, organizations and
projects are ignored. With an ingest key:

- experiments, datasets and other operations besides logging return an error, and
  feedback is dropped with a warning;
- each request holds at most 1,000 rows and 5 MiB, and larger rows are dropped.
  If your key has lower limits, match them with `with_batch_max_items` and
  `with_batch_max_bytes`;
- a failed request is not retried, so its rows are lost. If the server rejects
  the key or sends `Retry-After`, the SDK drops the key's logs until the pause
  ends.

## Synchronous applications

The same calls work on ordinary threads. Use `blocking_wait()` to observe a result:

```rust,no_run
use braintrust_sdk_rust::{BraintrustClient, SpanLog};

fn main() -> anyhow::Result<()> {
    let client = BraintrustClient::builder().default_project("my-project").build().blocking_wait()?;
    let span = client.span_builder().blocking_wait()?.build();
    span.log(SpanLog::builder().input("hello").build());
    span.end().blocking_wait()?;
    client.flush().blocking_wait()?;
    Ok(())
}
```

Pending blocking waits return `BlockingWaitError::InRuntime` in an entered Tokio
context; use `.await` there. `blocking_wait_timeout(duration)` limits the wait
without cancelling the operation.

The SDK selects one process-wide runtime on first use: the current Tokio runtime,
or an SDK-owned runtime when called outside Tokio. To choose explicitly, call
`configure_service(ServiceConfig::builder().runtime(ServiceRuntime::Dedicated).build())`
before using the SDK, or select `ServiceRuntime::Handle(handle)`. A supplied runtime
must have I/O and timers enabled and keep progressing while you wait. If it stops,
pending queued rows move to the SDK runtime; in-flight operations may fail with
`ExecutionError::WorkerLost`. Synchronous evaluation callbacks run on a separate
blocking pool so their delivery waits do not occupy that runtime’s blocking threads.

`client.shutdown(timeout)` stops writes through that facade and its derived handles,
and waits for accepted writes. It does not stop other clients. Await evaluation runs
or call `BtEvalRunner::finish()` before shutting down their recording client.

## Evaluations

Use `eval::run(options)` for local computation or `client.eval(options)` to record
each case in a Braintrust experiment as an `eval` root span, with a `task` span
and one `score` span per scorer beneath it. Recorded inputs, outputs and
expected values require `Serialize`; local values do not.

```rust,no_run
use braintrust_sdk_rust::eval::{self, Case, EvalDefinition, EvalOpts, ExactMatch, SimpleFnTask};

# async fn example() -> anyhow::Result<()> {
let definition = EvalDefinition::new(
    Box::new(SimpleFnTask::new(|input: &usize| Ok(input * 2))),
    vec![Box::new(ExactMatch::new())],
)?;
let summary = eval::run(EvalOpts::builder()
    .name("double".into())
    .definition(definition)
    .source(vec![Case::builder().input(3).expected(6).build()].into())
    .quiet(true)
    .build()).await?;
assert_eq!(summary.results()[0].output(), Some(&6));
# Ok(())
# }
```

Scoring closures passed to `scorer` or `SyncFnScorer` may return a bare `f64`
(named after the scorer), an `Option<f64>` where `None` records no score, a
`Score`, or a list of named scores. Any type implementing `eval::IntoScores`
works, and every value must be finite and between 0 and 1.

```rust,no_run
use braintrust_sdk_rust::eval::{Score, ScorerArgs, SyncFnScorer};

let exact = SyncFnScorer::new("exact", |args: ScorerArgs<'_, String, String>| {
    Ok(args.expected().map(|expected| f64::from(expected == args.output())))
});
let detailed = SyncFnScorer::new("detailed", |args: ScorerArgs<'_, String, String>| {
    let length = args.output().len();
    Ok(vec![
        Score::new("short", f64::from(length < 20)),
        Score::new("nonempty", f64::from(length > 0)),
    ])
});
```

Expected values have the output's type by default. `EvalDefinition::with_expected`
accepts a different expected type, such as a string label scored against a
structured answer; it carries through cases, task hooks, scorers, results and
dataset sources.

A run needs at least one scorer; it fails before reading cases otherwise.
`EvalOpts` `metadata` and `tags` describe the experiment and are recorded when it
is registered; they are not copied onto cases. `max_concurrency` has no limit
unless set, as in the TypeScript SDK, so every case starts as soon as the source
yields it. Set a limit for large sources or rate-limited tasks.

Definitions can be reused with fresh sources. `DatasetCaseSource` reads a dataset
on demand and can pin a snapshot version. Run failures retain completed cases in
`EvalRunError::partial()`. Reporters attach through `options.with_reporter(...)`;
reporting or recording errors preserve computed results.

For `bt eval`, use `BtEvalRunner::from_env()` and finish with `runner.finish()`.
Its `summary` event carries `EvalSummary::experiment_summary`, the experiment
summary that `bt` reads, without case inputs or outputs.
See the [async](examples/eval_async.rs) and [sync](examples/eval_sync.rs) examples.

## REST API and usage metrics

Typed endpoint requests are available through `braintrust_sdk_rust::api` and the
standalone [API client crate](crates/braintrust-api-client/README.md).

`extract_openai_usage` and `extract_anthropic_usage` read a provider response's
`usage` object into `UsageMetrics`. Its accessors use the Braintrust metric
names, such as `prompt_tokens`, `completion_tokens`, `tokens`,
`prompt_cached_tokens` and `completion_reasoning_tokens`. A count the provider
did not report is `None`, never 0. Anthropic's `prompt_tokens` and `tokens`
include cache reads and writes. Anthropic cache writes are split into
`prompt_cache_creation_5m_tokens` and `prompt_cache_creation_1h_tokens` when the
response includes the per-TTL breakdown. Otherwise the total is in
`prompt_cache_creation_tokens`.

## Recording streamed LLM responses

`wrap_stream_with_span` yields a provider stream's items unchanged and records
them on an LLM span: the assembled output (one choice per `index`, with tool
calls passed through as streamed), usage metrics, `time_to_first_token` measured
from the span's start, `metadata.model` and `metadata.provider`. Items can be raw
JSON values or typed SDK chunks that implement `Serialize`; a provider error's
`Display` message becomes the span's error. Start the span before sending the
request. Provider EOF is returned as soon as the final span is queued. Call
`stream.finish().await` to confirm delivery separately, or drain the client
before process exit.

```rust,no_run
use braintrust_sdk_rust::{wrap_stream_with_span, SpanHandle, StreamRecording};
use futures::{Stream, StreamExt};

async fn forward<E: std::fmt::Display>(
    span: SpanHandle,
    chunks: impl Stream<Item = Result<serde_json::Value, E>>,
) -> Result<(), E> {
    let recording = StreamRecording::openai_chat_completions();
    let mut stream = wrap_stream_with_span(chunks, span, recording);
    while let Some(chunk) = stream.next().await {
        let _chunk = chunk?; // Forward each chunk to the caller.
    }
    Ok(())
}
```

For an OpenAI-compatible gateway, record its pricing provider with
`StreamRecording::openai_chat_completions().with_provider("groq")`. Use
`ChatCompletionAccumulator` to assemble chunks without a span.

## Preserving existing span provenance

For updates that must not replace an existing span's origin, build the update
with `SpanLog::builder().skip_span_origin()`. This omits automatically generated
`context.span_origin` fields, including configured SDK origin and environment
overrides. Explicit or propagated context remains unchanged; callers preserving
an existing origin should not supply a replacement in that context.

When logged to a `SpanHandle`, the option remains enabled through subsequent
logs and `end()`. It does not delete provenance already stored on the backend.

## Private CA bundles

When outbound HTTPS traffic passes through a TLS-inspecting proxy, set
`BRAINTRUST_CUSTOM_CA_BUNDLE` to the PEM contents of the additional CA
certificate bundle. The SDK appends these certificates to its normal public
trust store and continues to use the standard `HTTP_PROXY`, `HTTPS_PROXY`, and
`NO_PROXY` behavior.

For programmatic configuration, use
`BraintrustClient::builder().custom_ca_bundle_pem(pem)`. The existing
`.ca_bundle(path)` method remains available when the PEM bundle is stored in a
file.

## Organizations and projects

Use `project(name)` to log to a specific project. To work in another organization
that your API key can access, call `with_organization(name)` and select a project
from that client.

```rust,no_run
# use braintrust_sdk_rust::BraintrustClient;
# async fn example() -> Result<(), Box<dyn std::error::Error>> {
let client = BraintrustClient::builder().api_key("your-key").build().await?;
let other_org = client.with_organization("another-org").await?;
let evaluations = other_org.project("evaluations");

let span = evaluations.span_builder().await?.build();
span.end();
evaluations.flush().await?;
# Ok(())
# }
```

Spans, experiments and datasets built from a project handle default to that
project. A project handle's `flush()` waits for writes through that handle.
Flushing its client also covers writes through the client's project handles.
Client operations that have no project-scoped form, such as `log_rows` or
`update_span`, stay on the client, and the client's `flush()` covers them.

## Service configuration

Call `configure_service` before creating your first SDK client or bulk uploader.
Use `ServiceConfig` to set process-wide request concurrency, limit how many
pending rows the SDK holds across all clients or per organization, or select
the Tokio runtime for SDK work.

```rust,no_run
use braintrust_sdk_rust::{configure_service, ServiceConfig};

configure_service(ServiceConfig::builder()
    .max_concurrent_requests(8)
    .max_rows(100_000)
    .max_org_rows(10_000)
    .build())?;
# Ok::<(), braintrust_sdk_rust::BraintrustError>(())
```

## License

[Apache License, Version 2.0](LICENSE).
