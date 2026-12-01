//! Owned, fallible streams of evaluation cases.
use super::Case;
use futures::{stream, Stream, StreamExt};

/// Application errors from a source retain their original cause.
pub type SourceError = anyhow::Error;

/// Dataset identity captured by a source and retained with its run result.
/// Recorded runs also associate their experiment with this selection. Case row
/// IDs and transactions identify individual origins; `version` selects the run's
/// dataset snapshot and is omitted for live reads.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[non_exhaustive]
#[derive(bon::Builder)]
pub struct DatasetVersionRef {
    pub(crate) dataset_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) version: Option<String>,
}
impl DatasetVersionRef {
    pub fn dataset_id(&self) -> &str {
        &self.dataset_id
    }
    pub fn version(&self) -> Option<&str> {
        self.version.as_deref()
    }
}

/// One run owns its source and reads it sequentially. Sources need Send,
/// without requiring Sync, cloning user values, or serializing local cases.
#[async_trait]
pub trait CaseSource<I, O>: Send {
    /// Resolve source identity before provenance is captured or cases are read.
    /// The executor calls this once, before initializing recorded experiments.
    async fn prepare(&mut self) -> Result<(), SourceError> {
        Ok(())
    }

    async fn next(&mut self) -> Result<Option<Case<I, O>>, SourceError>;
    /// The executor captures this once after preparation. A recorded run uses
    /// it for experiment association and for case origins with nonempty `id`
    /// and `xact_id`; ordinary case IDs alone never imply a dataset association.
    fn provenance(&self) -> Option<DatasetVersionRef> {
        None
    }
}

impl<I: Send + 'static, O: Send + 'static> From<Vec<Case<I, O>>> for CaseSource<I, O> {
    fn from(cases: Vec<Case<I, O>>) -> Self {
        Self::from_results(cases.into_iter().map(Ok))
    }
}

/// Demand-driven typed cases from an SDK dataset on its bound runtime.
///
/// Preparation resolves dataset identity; pages are fetched only as cases are
/// requested, through the existing shared request scheduler.
///
/// `version` pins every page to that snapshot. With `None`, the source reads live
/// data and reports no snapshot version. Input/output deserialization is required
/// only at this source boundary; values need not implement Clone or Serialize.
///
/// ```no_run
/// use braintrust_sdk_rust::{Dataset, eval::{CaseSource, DatasetCaseSource}};
/// # async fn read(dataset: Dataset) -> anyhow::Result<()> {
/// let mut cases = DatasetCaseSource::<String, String>::new(
///     dataset, Some("snapshot-version".into()), Some(100),
/// )?;
/// cases.prepare().await?;
/// while let Some(case) = cases.next().await? { println!("{}", case.input()); }
/// # Ok(())
/// # }
/// ```
pub struct DatasetCaseSource<I, O> {
    dataset: crate::Dataset,
    records: Option<crate::DatasetIterator>,
    batch_size: Option<usize>,
    provenance: Option<DatasetVersionRef>,
    version: Option<String>,
    marker: std::marker::PhantomData<fn() -> (I, O)>,
}
impl<I, O> DatasetCaseSource<I, O> {
    pub fn new(
        dataset: crate::Dataset,
        version: Option<String>,
        batch_size: Option<usize>,
    ) -> Result<Self, SourceError> {
        if batch_size == Some(0) {
            anyhow::bail!("dataset page size must be greater than zero");
        }
        Ok(Self {
            dataset,
            records: None,
            batch_size,
            provenance: None,
            version,
            marker: std::marker::PhantomData,
        })
    }
}
#[async_trait]
impl<I: serde::de::DeserializeOwned + Send, O: serde::de::DeserializeOwned + Send> CaseSource<I, O>
    for DatasetCaseSource<I, O>
{
    async fn prepare(&mut self) -> Result<(), SourceError> {
        if self.records.is_none() {
            let id = self.dataset.dataset_id().await?;
            self.records = Some(
                self.dataset
                    .fetch_version(self.batch_size, self.version.clone())
                    .await?,
            );
            self.provenance = Some(DatasetVersionRef {
                dataset_id: id,
                version: self.version.clone(),
            });
        }
        Ok(())
    }
    fn provenance(&self) -> Option<DatasetVersionRef> {
        self.provenance.clone()
    }
    async fn next(&mut self) -> Result<Option<Case<I, O>>, SourceError> {
        self.prepare().await?;
        let Some(record) = self
            .records
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("dataset source not prepared"))?
            .next()
            .await?
        else {
            return Ok(None);
        };
        let input = record.input.unwrap_or(serde_json::Value::Null);
        let input = serde_json::from_value(input).map_err(|error| {
            anyhow::Error::new(error).context(format!("dataset record {} input", record.id))
        })?;
        let expected = record
            .expected
            .map(serde_json::from_value)
            .transpose()
            .map_err(|error| {
                anyhow::Error::new(error).context(format!("dataset record {} expected", record.id))
            })?;
        Ok(Some(Case {
            input,
            expected,
            metadata: record.metadata,
            tags: record.tags,
            id: Some(record.id),
            xact_id: record.xact_id,
            created: record.created,
        }))
    }
}
