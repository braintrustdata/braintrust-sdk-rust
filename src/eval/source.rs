//! Owned, fallible streams of evaluation cases.
use super::Case;
use futures::{stream, Stream, StreamExt};

/// Application errors from a source retain their original cause.
pub type SourceError = anyhow::Error;

/// Cases owned by one evaluation run, read sequentially.
pub struct CaseSource<I, O>(Source<I, O>);

pub(crate) type CaseStream<I, O> = stream::BoxStream<'static, Result<Case<I, O>, SourceError>>;

enum Source<I, O> {
    Stream(CaseStream<I, O>),
}

impl<I, O> CaseSource<I, O> {
    pub fn from_stream(
        cases: impl Stream<Item = Result<Case<I, O>, SourceError>> + Send + 'static,
    ) -> Self {
        Self(Source::Stream(cases.boxed()))
    }

    pub fn from_results(
        cases: impl IntoIterator<Item = Result<Case<I, O>, SourceError>, IntoIter: Send + 'static>,
    ) -> Self {
        Self::from_stream(stream::iter(cases))
    }

    pub(crate) async fn prepare(self) -> Result<CaseStream<I, O>, SourceError> {
        match self.0 {
            Source::Stream(cases) => Ok(cases),
        }
    }
}

impl<I: Send + 'static, O: Send + 'static> From<Vec<Case<I, O>>> for CaseSource<I, O> {
    fn from(cases: Vec<Case<I, O>>) -> Self {
        Self::from_results(cases.into_iter().map(Ok))
    }
}
