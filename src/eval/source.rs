//! Owned, fallible streams of evaluation cases.
use super::Case;
use futures::{future::BoxFuture, stream, Stream, StreamExt};
use serde::Serialize;

/// Application errors from a source retain their original cause.
pub type SourceError = anyhow::Error;

/// Cases owned by one evaluation run, read sequentially.
///
/// `E` is the cases' expected value type, which need not match the task's output.
pub struct CaseSource<I, E>(Source<I, E>);

pub(crate) type CaseStream<I, E> = stream::BoxStream<'static, Result<Case<I, E>, SourceError>>;
type Prepared<I, E> = (CaseStream<I, E>, Option<DatasetVersionRef>);

enum Source<I, E> {
    Stream(CaseStream<I, E>),
    Dataset(BoxFuture<'static, Result<Prepared<I, E>, SourceError>>),
}

impl<I, E> CaseSource<I, E> {
    pub fn from_stream(
        cases: impl Stream<Item = Result<Case<I, E>, SourceError>> + Send + 'static,
    ) -> Self {
        Self(Source::Stream(cases.boxed()))
    }

    pub fn from_results(
        cases: impl IntoIterator<Item = Result<Case<I, E>, SourceError>, IntoIter: Send + 'static>,
    ) -> Self {
        Self::from_stream(stream::iter(cases))
    }

    pub(crate) async fn prepare(self) -> Result<Prepared<I, E>, SourceError> {
        match self.0 {
            Source::Stream(cases) => Ok((cases, None)),
            Source::Dataset(prepare) => prepare.await,
        }
    }
}

impl<I: Send + 'static, E: Send + 'static> From<Vec<Case<I, E>>> for CaseSource<I, E> {
    fn from(cases: Vec<Case<I, E>>) -> Self {
        Self::from_results(cases.into_iter().map(Ok))
    }
}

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

/// Demand-driven typed cases from an SDK dataset on its bound runtime.
///
/// Preparation resolves dataset identity; pages are fetched only as cases are
/// requested, through the existing shared request scheduler.
///
/// `version` pins every page to that snapshot. With `None`, the source first
/// flushes the dataset's earlier writes, then reads live data and reports no
/// snapshot version. A pinned version selects existing data, so it does not
/// include writes made after that version. Each record's `input` deserializes
/// as `I` and its `expected` as `E`, independently of the task's output type.
/// Deserialization is required only at this source boundary; values need not
/// implement Clone or Serialize.
///
/// ```no_run
/// use braintrust_sdk_rust::{Dataset, eval::DatasetCaseSource};
/// # async fn read(dataset: Dataset) -> anyhow::Result<()> {
/// let mut cases = DatasetCaseSource::<String, String>::new(
///     dataset, Some("snapshot-version".into()), Some(100),
/// )?;
/// cases.prepare().await?;
/// while let Some(case) = cases.next().await? { println!("{}", case.input()); }
/// # Ok(())
/// # }
/// ```
pub struct DatasetCaseSource<I, E> {
    dataset: crate::Dataset,
    records: Option<crate::DatasetIterator>,
    batch_size: Option<usize>,
    provenance: Option<DatasetVersionRef>,
    version: Option<String>,
    marker: std::marker::PhantomData<fn() -> (I, E)>,
}
impl<I, E> DatasetCaseSource<I, E> {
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
impl<I: serde::de::DeserializeOwned, E: serde::de::DeserializeOwned> DatasetCaseSource<I, E> {
    pub async fn prepare(&mut self) -> Result<(), SourceError> {
        if self.records.is_none() {
            if self.version.is_none() {
                // A live read reflects this dataset's earlier writes.
                self.dataset.flush().await?;
            }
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
    pub fn provenance(&self) -> Option<DatasetVersionRef> {
        self.provenance.clone()
    }
    pub async fn next(&mut self) -> Result<Option<Case<I, E>>, SourceError> {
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

impl<I, E> From<DatasetCaseSource<I, E>> for CaseSource<I, E>
where
    I: serde::de::DeserializeOwned + Send + 'static,
    E: serde::de::DeserializeOwned + Send + 'static,
{
    fn from(mut source: DatasetCaseSource<I, E>) -> Self {
        Self(Source::Dataset(Box::pin(async move {
            source.prepare().await?;
            let provenance = source.provenance();
            let cases = stream::try_unfold(source, |mut source| async move {
                Ok(source.next().await?.map(|case| (case, source)))
            });
            Ok((cases.boxed(), provenance))
        })))
    }
}
