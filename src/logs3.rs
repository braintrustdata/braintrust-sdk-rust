use crate::error::{BraintrustError, Result};
use crate::http::{api_client, build_http_client, CaBundleConfig};
use crate::internal::ingest::{EncodedBatch, EncodedRow};
use crate::internal::ingest_key;
use crate::internal::upload::{UploadCoordinator, UploadPolicy};
use crate::log_queue::Credential;
use reqwest::Url;
use serde_json::{Map, Value};
use std::time::Duration;

const DEFAULT_MAX_REQUEST_SIZE: usize = 6 * 1024 * 1024;

#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct Logs3UploadResult {
    pub rows_uploaded: usize,
    pub bytes_processed: usize,
    pub requests_sent: usize,
}

#[derive(Clone)]
pub struct Logs3BatchUploader {
    http: crate::http::SharedHttp,
    api_url: Url,
    api_key: String,
    org_name: Option<String>,
    org_id: Option<String>,
    max_request_size_override: Option<usize>,
    credential: Credential,
}

impl std::fmt::Debug for Logs3BatchUploader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Logs3BatchUploader")
            .field("api_url", &self.api_url)
            .field("org_name", &self.org_name)
            .field("max_request_size_override", &self.max_request_size_override)
            .finish_non_exhaustive()
    }
}

impl Logs3BatchUploader {
    /// Create an uploader. If `api_key` is an ingest key, rows go to its URL and
    /// project, and `api_url` and `org_name` are ignored; see
    /// [`BraintrustClientBuilder::ingest_key`](crate::BraintrustClientBuilder::ingest_key).
    pub fn new(
        api_url: impl AsRef<str>,
        api_key: impl Into<String>,
        org_name: Option<String>,
    ) -> Result<Self> {
        Self::new_with_ca_bundle_config(
            api_url,
            api_key,
            org_name,
            CaBundleConfig::from_environment(),
        )
    }

    /// Create an uploader with additional PEM certificates to trust.
    ///
    /// This overrides `BRAINTRUST_CUSTOM_CA_BUNDLE` for this uploader.
    pub fn new_with_custom_ca_bundle_pem(
        api_url: impl AsRef<str>,
        api_key: impl Into<String>,
        org_name: Option<String>,
        pem: impl AsRef<[u8]>,
    ) -> Result<Self> {
        Self::new_with_ca_bundle_config(
            api_url,
            api_key,
            org_name,
            Some(CaBundleConfig::from_pem(pem, "custom CA bundle")),
        )
    }

    fn new_with_ca_bundle_config(
        api_url: impl AsRef<str>,
        api_key: impl Into<String>,
        org_name: Option<String>,
        ca_bundle: Option<CaBundleConfig>,
    ) -> Result<Self> {
        let runtime = crate::runtime::handle()?;
        let api_key = api_key.into();
        let credential = Credential::token_value(api_key.clone());
        let api_url = match &credential {
            Credential::Ingest(key) => key.endpoint().clone(),
            Credential::Invalid(error) => {
                return Err(BraintrustError::InvalidConfig(error.to_string()))
            }
            _ => Url::parse(api_url.as_ref())
                .map_err(|e| BraintrustError::InvalidConfig(format!("invalid api_url: {e}")))?,
        };
        let http = build_http_client(Duration::from_secs(30), ca_bundle.as_ref(), None)?;
        let uploader = Self {
            http,
            api_url,
            api_key,
            org_name,
            org_id: None,
            max_request_size_override: None,
            credential,
        };
        if uploader.credential.ingest_key().is_some() {
            return Ok(uploader);
        }
        // Report invalid credentials or URLs here rather than at upload time.
        let _entered = runtime.enter();
        uploader.coordinator()?;
        Ok(uploader)
    }

    /// A coordinator using the connection pool of the runtime uploading.
    fn coordinator(&self) -> Result<UploadCoordinator> {
        let api = api_client(
            &self.http.client(),
            self.api_url.as_str(),
            self.api_url.as_str(),
            &self.api_key,
            self.org_name.as_deref(),
        )?;
        Ok(UploadCoordinator::new(api, UploadPolicy::Standalone))
    }

    /// Use the organization ID for shared request limits and cooldowns.
    ///
    /// Supply the ID when sending for a known organization without logging in
    /// through the SDK. The configured organization name still routes HTTP requests.
    pub fn with_organization_id(mut self, id: impl Into<String>) -> Self {
        self.org_id = Some(id.into());
        self
    }

    pub fn with_max_request_size_override(mut self, max_bytes: usize) -> Self {
        self.max_request_size_override = Some(max_bytes.max(1));
        self
    }

    /// Upload rows in batches, stopping at the first failure. Earlier batches
    /// may have been delivered.
    ///
    /// With an ingest key, rows over its request limit are omitted, so
    /// `rows_uploaded` can be less than the number of rows.
    #[must_use = "await or call blocking_wait to check whether the upload succeeded"]
    pub fn upload_rows(
        &self,
        rows: &[Map<String, Value>],
        batch_max_num_items: usize,
    ) -> crate::Completion<Logs3UploadResult, BraintrustError> {
        let uploader = self.clone();
        let rows = rows.to_vec();
        // Requests count against this uploader's org, or its credential when
        // it has none, like the queue's.
        let scope = crate::scheduler::Scope::new(
            self.api_url.as_str(),
            crate::resolution::OrgIdentity::new(
                self.org_id.as_deref().unwrap_or_default(),
                self.org_name.as_deref(),
                &self.api_key,
            )
            .request_scope_key(self.api_url.as_str()),
        );
        crate::operation::submit(crate::scheduler::SCOPE.scope(scope, async move {
            if rows.is_empty() {
                return Ok(Logs3UploadResult::default());
            }

            if let Credential::Ingest(key) = &uploader.credential {
                return uploader.ingest(key, rows, batch_max_num_items).await;
            }

            let coordinator = uploader.coordinator()?;
            let limits = coordinator
                .capabilities(DEFAULT_MAX_REQUEST_SIZE, uploader.max_request_size_override)
                .await;
            let row_payloads = rows
                .iter()
                .map(EncodedRow::from_map)
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(|error| {
                    BraintrustError::InvalidConfig(format!(
                        "failed to serialize logs3 row: {error}"
                    ))
                })?;
            let batches = EncodedBatch::partition_contiguous_by_destination(
                row_payloads,
                batch_max_num_items.max(1),
                (limits.max_request_size / 2).max(1),
            );
            let mut result = Logs3UploadResult::default();
            for batch in batches {
                let scope = crate::scheduler::SCOPE
                    .with(|scope| scope.for_destination(batch.destination()));
                let uploaded = crate::scheduler::SCOPE
                    .scope(scope, coordinator.upload(batch, limits))
                    .await?;
                result.bytes_processed += uploaded.bytes_processed;
                result.requests_sent += uploaded.requests_sent;
                result.rows_uploaded += uploaded.rows_uploaded;
            }
            Ok(result)
        }))
    }

    /// Upload with an ingest key, omitting rows too large to send.
    async fn ingest(
        &self,
        key: &crate::api::ingest_key::IngestKey,
        rows: Vec<Map<String, Value>>,
        batch_max_num_items: usize,
    ) -> Result<Logs3UploadResult> {
        let max_bytes = self
            .max_request_size_override
            .unwrap_or(ingest_key::MAX_BATCH_BYTES)
            .min(ingest_key::MAX_BATCH_BYTES);
        let rows = rows
            .into_iter()
            .map(|mut row| {
                ingest_key::sanitize_row(&mut row);
                EncodedRow::from_map(&row)
            })
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|error| {
                BraintrustError::InvalidConfig(format!("failed to serialize logs3 row: {error}"))
            })?;
        let mut result = Logs3UploadResult::default();
        let max_items = batch_max_num_items.min(ingest_key::MAX_BATCH_ITEMS);
        for batch in EncodedBatch::partition(rows, max_items, max_bytes) {
            if batch.data.len() > max_bytes {
                tracing::warn!(max_bytes, "dropping row over the ingest key request limit");
                continue;
            }
            ingest_key::send(
                &self.http.ingest_client(),
                key,
                &batch,
                &std::sync::atomic::AtomicBool::new(false),
            )
            .await?;
            result.rows_uploaded += batch.len();
            result.bytes_processed += batch.data.len();
            result.requests_sent += 1;
        }
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uploader_debug_omits_the_api_key() {
        let key = "test-key-that-must-not-appear";
        let uploader = Logs3BatchUploader::new("https://example.com", key, None).unwrap();
        assert!(!format!("{uploader:?}").contains(key));
    }

    #[tokio::test]
    async fn uploader_rejects_malformed_environment_ca_bundle() {
        if crate::http::tests::run_isolated(
            "logs3::tests::uploader_rejects_malformed_environment_ca_bundle",
        ) {
            return;
        }
        let original = std::env::var_os(crate::http::CUSTOM_CA_BUNDLE_ENV);
        std::env::set_var(
            crate::http::CUSTOM_CA_BUNDLE_ENV,
            "-----BEGIN CERTIFICATE-----\nnot-base64\n-----END CERTIFICATE-----\n",
        );

        let result = Logs3BatchUploader::new("https://example.com", "test-key", None);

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
