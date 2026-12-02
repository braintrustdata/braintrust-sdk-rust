//! Owned, fallible streams of evaluation cases.
use super::Case;
use futures::{stream, Stream, StreamExt};

/// Application errors from a source retain their original cause.
pub type SourceError = anyhow::Error;

/// Cases owned by one evaluation run, read sequentially.
pub struct CaseSource<I, O>(stream::BoxStream<'static, Result<Case<I, O>, SourceError>>);

impl<I, O> CaseSource<I, O> {
    pub fn from_stream(
        cases: impl Stream<Item = Result<Case<I, O>, SourceError>> + Send + 'static,
    ) -> Self {
        Self(cases.boxed())
    }

    pub fn from_results(
        cases: impl IntoIterator<Item = Result<Case<I, O>, SourceError>, IntoIter: Send + 'static>,
    ) -> Self {
        Self::from_stream(stream::iter(cases))
    }

    pub(crate) async fn next(&mut self) -> Result<Option<Case<I, O>>, SourceError> {
        self.0.next().await.transpose()
    }
}

impl<I: Send + 'static, O: Send + 'static> From<Vec<Case<I, O>>> for CaseSource<I, O> {
    fn from(cases: Vec<Case<I, O>>) -> Self {
        Self::from_results(cases.into_iter().map(Ok))
    }
}
