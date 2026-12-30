//! Preserve submission ownership through preparation, merging, batching, and split uploads.
use super::job::Job;
use crate::internal::ingest_key;
use crate::internal::request::{RequestGuard, REQUEST_GUARD};
use crate::log_queue::batching::build_overflow_row_from_logs3row;
use crate::log_queue::credential::Credential;
use crate::log_queue::http::{send_batch_counting, send_ingest_batch};
use crate::log_queue::merge::merge_row_into;
use crate::log_queue::observation::DeliveryError;
use crate::log_queue::report::{Loss, Upload};
use crate::log_queue::row_key::RowKey;
use crate::log_queue::submission::QueuedItem;
use crate::{
    internal::{
        ingest::{EncodedBatch, EncodedRow},
        upload::Capabilities,
    },
    types::Logs3Row,
};
use futures::{stream, FutureExt, StreamExt};
use indexmap::IndexMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use url::Url;

impl Job {
    pub(super) async fn dispatch(&mut self) {
        self.discard_expired();
        let Some(entry) = self.entries.iter().flatten().next() else {
            return;
        };
        let settings = entry.core.settings.clone();
        let credential = entry.command.credential.clone();
        let endpoint = self.key.route.endpoint.clone();
        let org_name = self.key.org_name.clone();
        let count = self.entries.len();
        let api_url = match Url::parse(&endpoint) {
            Ok(url) => url,
            Err(error) => {
                let error = DeliveryError::new(error.into());
                for i in 0..count {
                    self.report.failed(vec![i], &error, false);
                }
                return;
            }
        };
        // One token serves the whole job: preparation, registration, and uploads.
        // A provider can fail transiently, so it is retried like an upload.
        let mut delays = crate::internal::request::queue_delays(settings.config.num_retries());
        let token = loop {
            match (credential.token().await, delays.next()) {
                (Ok(token), _) => break token,
                (Err(error), Some(delay)) if !matches!(credential, Credential::Invalid(_)) => {
                    tracing::warn!(%error, ?delay, "failed to get upload token, retrying");
                    tokio::time::sleep(delay).await;
                }
                (Err(error), _) => {
                    tracing::warn!(%error, "failed to get upload token, dropping rows");
                    let error = DeliveryError::new(error);
                    for i in 0..count {
                        self.report.failed(vec![i], &error, false);
                    }
                    return;
                }
            }
        };
        self.discard_expired();
        let project = crate::log_queue::prepare::ProjectResolution::new();
        let mut spans: IndexMap<RowKey, (Logs3Row, Vec<usize>)> = IndexMap::new();
        // Feedback rows seen so far for each row, which start a new generation.
        let mut generations: std::collections::HashMap<RowKey, usize> = Default::default();
        // The row each entry writes, so requests touching one row stay ordered.
        let mut row_ids: std::collections::HashMap<usize, String> = Default::default();
        let mut raw = Vec::new();
        for (index, entry) in self.entries.iter().enumerate() {
            let Some(entry) = entry else {
                continue;
            };
            if index % 64 == 0 {
                tokio::task::yield_now().await;
            }
            match &entry.command.item {
                QueuedItem::Span {
                    payload,
                    parent_info,
                } => {
                    let result = settings
                        .prepare_span(
                            &credential,
                            &token,
                            payload.clone(),
                            parent_info.clone(),
                            &project,
                        )
                        .await;
                    match result {
                        Ok(row) => {
                            row_ids.insert(index, row.id.clone());
                            let base = RowKey::from_row(&row);
                            let mut key = base.clone();
                            key.generation = generations.get(&base).copied().unwrap_or(0);
                            if payload.feedback.is_some() {
                                key.feedback_entry = Some(index);
                                *generations.entry(base).or_default() += 1;
                            }
                            if let Some((existing, submissions)) = spans.get_mut(&key) {
                                if row.is_merge.unwrap_or(false) {
                                    merge_row_into(existing, row);
                                } else {
                                    *existing = row;
                                }
                                submissions.push(index);
                            } else {
                                spans.insert(key, (row, vec![index]));
                            }
                        }
                        Err(error) => {
                            tracing::warn!(?error, "failed to prepare span, dropping");
                            self.report.failed(vec![index], &error, true);
                        }
                    }
                }
                QueuedItem::Row { row, .. } => {
                    if let Some(id) = row.get("id").and_then(|id| id.as_str()) {
                        row_ids.insert(index, id.to_owned());
                    }
                    raw.push((index, row.clone()));
                }
            }
        }
        if spans.is_empty() && raw.is_empty() {
            return;
        }
        let ingest = credential.ingest_key();
        let mut max_items = settings.config.batch_max_items();
        let mut max_bytes = settings.config.batch_max_bytes();
        let capabilities = if ingest.is_some() {
            max_items = max_items.min(ingest_key::MAX_BATCH_ITEMS);
            max_bytes = max_bytes.min(ingest_key::MAX_BATCH_BYTES);
            Capabilities {
                max_request_size: max_bytes,
                overflow: false,
            }
        } else {
            let client = crate::http::api_client(
                &settings.client.client(),
                &endpoint,
                settings.app_url.as_str(),
                &token,
                org_name.as_deref(),
            );
            let capabilities = Capabilities::resolve(
                client,
                crate::log_queue::config::DEFAULT_BATCH_MAX_BYTES * 2,
                None,
            )
            .await;
            max_bytes = max_bytes.min(capabilities.max_request_size / 2);
            capabilities
        };
        let Capabilities {
            max_request_size,
            overflow,
        } = capabilities;
        let filter_rows = ingest.is_some();
        let encoded = tokio::task::spawn_blocking(move || {
            let mut encoded = Vec::new();
            let mut failures = Vec::new();
            for (row, submissions) in spans.into_values() {
                let encoded_row = if filter_rows {
                    encode_ingest_span(&row)
                } else {
                    EncodedRow::encode(&row, build_overflow_row_from_logs3row(&row))
                };
                match encoded_row {
                    Ok(row) => encoded.push(row.with_submissions(submissions)),
                    Err(error) => failures.push((submissions, anyhow::Error::from(error))),
                }
            }
            for (index, mut row) in raw {
                if filter_rows {
                    ingest_key::sanitize_row(&mut row);
                }
                match EncodedRow::from_map(&row) {
                    Ok(row) => encoded.push(row.with_submissions(vec![index])),
                    Err(error) => failures.push((vec![index], anyhow::Error::from(error))),
                }
            }
            let mut batches = EncodedBatch::partition_by_destination(encoded, max_items, max_bytes);
            if filter_rows {
                // Only a row that exceeds the limit on its own makes such a batch.
                batches.retain_mut(|batch| {
                    let fits = batch.data.len() <= max_bytes;
                    if !fits {
                        let error = anyhow::anyhow!(
                            "row exceeds the {max_bytes} byte limit of an ingest key request"
                        );
                        tracing::warn!(%error, "dropping row");
                        failures.push((batch.take_submissions().concat(), error));
                    }
                    fits
                });
            }
            (batches, failures)
        })
        .await;
        let (batches, failures) = match encoded {
            Ok(encoded) => encoded,
            Err(error) => {
                let error = DeliveryError::new(error.into());
                for i in 0..self.report.outcomes.len() {
                    if self.entries[i].is_some() {
                        self.report.failed(vec![i], &error, true);
                    }
                }
                return;
            }
        };
        for (submissions, error) in failures {
            self.report
                .failed(submissions, &DeliveryError::new(error), true);
        }
        self.retire_ready();
        // A request that writes a row waits for earlier requests that wrote it,
        // so a delayed or retried write cannot land after a later one. Requests
        // for unrelated rows still upload together.
        let mut last_request: std::collections::HashMap<&str, usize> = Default::default();
        let mut finished = Vec::new();
        let batches: Vec<_> = batches
            .into_iter()
            .enumerate()
            .map(|(position, mut batch)| {
                let delivered = Arc::new(AtomicUsize::new(0));
                let sent = Arc::new(AtomicBool::new(false));
                let submissions: Arc<[_]> = batch.take_submissions().into();
                let mut earlier = std::collections::BTreeSet::new();
                for id in submissions
                    .iter()
                    .flatten()
                    .filter_map(|index| row_ids.get(index))
                {
                    if let Some(previous) = last_request.insert(id.as_str(), position) {
                        if previous != position {
                            earlier.insert(previous);
                        }
                    }
                }
                // Resolves true once the request finished, or false if it was
                // stopped and its rows will be retried.
                let (done, signal) = futures::channel::oneshot::channel::<bool>();
                finished.push(signal.shared());
                let earlier: Vec<_> = earlier.into_iter().map(|i| finished[i].clone()).collect();
                self.report.uploads.push(Upload {
                    submissions: submissions.clone(),
                    delivered: delivered.clone(),
                    sent: sent.clone(),
                });
                let sequences: Vec<_> = submissions
                    .iter()
                    .flatten()
                    .filter_map(|&index| self.entries[index].as_ref().map(|entry| entry.sequence))
                    .collect();
                let engine = self.engine.clone();
                let guard = Arc::new(RequestGuard::new(move || {
                    let intake = engine.intake.lock().unwrap();
                    sequences.iter().any(|id| !intake.records.contains_key(id))
                }));
                (batch, submissions, delivered, sent, guard, earlier, done)
            })
            .collect();
        let sends = batches.into_iter().map(
            |(batch, submissions, delivered, sent, guard, earlier, done)| {
                let api_url = &api_url;
                let token = token.as_ref();
                let settings = &settings;
                let org_name = org_name.as_deref();
                async move {
                    // Earlier requests always start first, so waiting here
                    // cannot hold up the requests it waits for.
                    let earlier_finished = futures::future::join_all(earlier)
                        .await
                        .into_iter()
                        .all(|finished| finished.unwrap_or(false));
                    if !earlier_finished {
                        // An earlier write of these rows will be retried,
                        // so retry this request after it rather than
                        // sending ahead of it.
                        let _ = done.send(false);
                        return (submissions, 0, Ok(()), true);
                    }
                    let scope = crate::scheduler::SCOPE
                        .with(|scope| scope.for_destination(batch.destination()));
                    let send = async {
                        if let Some(key) = ingest {
                            let client = settings.client.ingest_client();
                            return send_ingest_batch(
                                &client,
                                key,
                                batch,
                                &settings.config,
                                &delivered,
                                &sent,
                            )
                            .await;
                        }
                        let client = settings.client.client();
                        send_batch_counting(
                            &client,
                            api_url,
                            token,
                            org_name,
                            batch,
                            &settings.config,
                            max_request_size,
                            overflow,
                            &delivered,
                        )
                        .await
                    };
                    let result = REQUEST_GUARD
                        .scope(guard.clone(), crate::scheduler::SCOPE.scope(scope, send))
                        .await;
                    let _ = done.send(!guard.stopped());
                    (
                        submissions,
                        delivered.load(Ordering::Acquire),
                        result,
                        guard.stopped(),
                    )
                }
            },
        );
        // Keep only a bounded number of requests from this partition waiting
        // for permits, even when its backlog splits into many batches.
        let concurrency = crate::service::config().max_concurrent_requests;
        let mut sends = stream::iter(sends).buffer_unordered(concurrency);
        while let Some((rows, delivered, result, cancelled)) = sends.next().await {
            if cancelled {
                self.retry_cancelled = true;
                self.report
                    .settle(rows.iter().take(delivered).flatten().copied());
            } else if let Err(error) = result {
                if ingest.is_some_and(|key| ingest_key::is_paused(key)) {
                    // The pause was logged when it started.
                    tracing::debug!(%error, "dropped rows of a paused ingest key");
                } else {
                    tracing::warn!(%error,"destination upload failed");
                }
                let failure = DeliveryError::new(error);
                // A split may have delivered a prefix. The whole logical batch fails
                // its checked observers, but only undelivered rows count as lost.
                for (position, submissions) in rows.iter().enumerate() {
                    self.report.fail_submissions(submissions, &failure);
                    if position >= delivered {
                        self.report.losses.push(Loss {
                            submissions: submissions.clone(),
                            preparation: false,
                        });
                    }
                }
            } else {
                self.report.settle(rows.iter().flatten().copied());
            }
            self.retire_ready();
        }
    }
}

/// Encode a span's row for an ingest key, which determines its organization.
fn encode_ingest_span(row: &Logs3Row) -> Result<EncodedRow, serde_json::Error> {
    let mut row = match serde_json::to_value(row)? {
        serde_json::Value::Object(row) => row,
        _ => unreachable!("rows serialize to objects"),
    };
    row.remove("org_id");
    row.remove("org_name");
    ingest_key::sanitize_row(&mut row);
    EncodedRow::from_map(&row)
}
