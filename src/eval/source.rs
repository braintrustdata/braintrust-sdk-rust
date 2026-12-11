//! Owned, fallible streams of evaluation cases.
use super::Case;
use futures::{stream, Stream, StreamExt};

/// Application errors from a source retain their original cause.
pub type SourceError = anyhow::Error;

/// Cases owned by one evaluation run, read sequentially.
///
/// `E` is the cases' expected value type, which need not match the task's output.
pub struct CaseSource<I, E>(Source<I, E>);

pub(crate) type CaseStream<I, E> = stream::BoxStream<'static, Result<Case<I, E>, SourceError>>;

enum Source<I, E> {
    Stream(CaseStream<I, E>),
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

    pub(crate) async fn prepare(self) -> Result<CaseStream<I, E>, SourceError> {
        match self.0 {
            Source::Stream(cases) => Ok(cases),
        }
    }
}

impl<I: Send + 'static, E: Send + 'static> From<Vec<Case<I, E>>> for CaseSource<I, E> {
    fn from(cases: Vec<Case<I, E>>) -> Self {
        Self::from_results(cases.into_iter().map(Ok))
    }
}
