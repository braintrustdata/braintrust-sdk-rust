use async_trait::async_trait;
use futures::future::BoxFuture;
use std::marker::PhantomData;

use anyhow::Result;

use super::into_scores::IntoScores;
use super::types::{Score, ScorerArgs, Scores};

/// Scorer trait for evaluating task outputs
///
/// Scorers compare the task output against expected values and produce numeric scores.
/// Callback errors use `anyhow::Result` to preserve application error causes.
///
/// Implementations return normalized [`Scores`]. Closures passed to
/// [`scorer`] or [`SyncFnScorer`] may instead return any [`IntoScores`] value,
/// such as a bare `f64` named after the scorer.
///
/// Evaluation runs check every returned score before using it. Values must be
/// finite and between 0 and 1, names must not be blank, and a name may appear
/// only once per case. Rejected scores are reported as this scorer's
/// [`InvalidScore`](super::InvalidScore) failures; the case keeps its other scores.
///
/// `E` is the expected value's type. It defaults to the output type, and may
/// differ from it, for example a string label compared with a structured answer.
#[async_trait]
pub trait Scorer<I, O, E = O>: Send + Sync {
    /// Name of this scorer (used in results)
    fn name(&self) -> &str;

    /// Whether evaluation runs should invoke this callback on their blocking pool.
    /// Override together with `score_blocking` for synchronous work; async scorers use the defaults.
    fn is_blocking(&self) -> bool {
        false
    }

    /// Synchronous callback body used when `is_blocking()` returns true.
    /// The evaluation runner calls this on an isolated blocking pool.
    fn score_blocking(&self, _args: ScorerArgs<'_, I, O, E>) -> Result<Scores> {
        anyhow::bail!("scorer has no synchronous callback")
    }

    /// Score the output
    async fn score(&self, args: ScorerArgs<'_, I, O, E>) -> Result<Scores>;
}

/// Supply type context for a named async scoring closure. The returned tuple
/// directly implements [`Scorer`]; names may be borrowed or owned strings.
///
/// The closure's future resolves to `anyhow::Result<T>` for any
/// [`IntoScores`] value `T`, so it can return a bare number named after the
/// scorer, an optional number where `None` records no score, or named
/// [`Score`]s.
///
/// ```
/// use braintrust_sdk_rust::eval::{scorer, Scorer, ScorerArgs};
/// let length: Box<dyn Scorer<String, String>> = Box::new(scorer(
///     "length",
///     |args: ScorerArgs<'_, String, String>| {
///         Box::pin(async move { Ok(if args.output().len() < 10 { 1.0 } else { 0.0 }) })
///     },
/// ));
/// ```
pub fn scorer<I, O, E, N, F, T>(name: N, callback: F) -> (N, F)
where
    N: AsRef<str> + Send + Sync,
    F: for<'a> Fn(ScorerArgs<'a, I, O, E>) -> BoxFuture<'a, Result<T>> + Send + Sync,
    T: IntoScores,
{
    (name, callback)
}

#[async_trait]
impl<I, O, E, N, F, T> Scorer<I, O, E> for (N, F)
where
    N: AsRef<str> + Send + Sync,
    F: for<'a> Fn(ScorerArgs<'a, I, O, E>) -> BoxFuture<'a, Result<T>> + Send + Sync,
    T: IntoScores,
    I: Send + Sync,
    O: Send + Sync,
    E: Send + Sync,
{
    fn name(&self) -> &str {
        self.0.as_ref()
    }

    async fn score(&self, args: ScorerArgs<'_, I, O, E>) -> Result<Scores> {
        let value = (self.1)(args).await?;
        Ok(value.into_scores(self.name()))
    }
}

/// Wrapper for sync scoring functions
///
/// The function returns `anyhow::Result<T>` for any [`IntoScores`] value `T`,
/// such as a bare number named after the scorer or a list of named scores.
///
/// Evaluation runs isolate this callback from the delivery runtime's blocking pool.
/// Direct calls to `Scorer::score` execute the callback on the calling thread.
pub struct SyncFnScorer<I, O, F, E = O> {
    name: String,
    func: F,
    _phantom: PhantomData<(I, O, E)>,
}

impl<I, O, F, E> SyncFnScorer<I, O, F, E> {
    pub fn new<T>(name: impl Into<String>, func: F) -> Self
    where
        F: Fn(ScorerArgs<'_, I, O, E>) -> Result<T> + Send + Sync,
        T: IntoScores,
    {
        Self {
            name: name.into(),
            func,
            _phantom: PhantomData,
        }
    }
}

#[async_trait]
impl<I, O, E, F, T> Scorer<I, O, E> for SyncFnScorer<I, O, F, E>
where
    F: Fn(ScorerArgs<'_, I, O, E>) -> Result<T> + Send + Sync,
    T: IntoScores,
    I: Send + Sync,
    O: Send + Sync,
    E: Send + Sync,
{
    fn is_blocking(&self) -> bool {
        true
    }

    fn name(&self) -> &str {
        &self.name
    }

    async fn score(&self, args: ScorerArgs<'_, I, O, E>) -> Result<Scores> {
        self.score_blocking(args)
    }

    fn score_blocking(&self, args: ScorerArgs<'_, I, O, E>) -> Result<Scores> {
        Ok((self.func)(args)?.into_scores(&self.name))
    }
}

/// Built-in scorer: Exact match between output and expected.
///
/// Scores 1 when `expected == output` and 0 otherwise. The expected type may
/// differ from the output type when it implements `PartialEq<O>`, such as a
/// [`serde_json::Value`] compared with a `String`. Cases without an expected
/// value are skipped.
pub struct ExactMatch {
    name: String,
}

impl ExactMatch {
    pub fn new() -> Self {
        Self {
            name: "exact_match".to_string(),
        }
    }

    pub fn with_name(name: impl Into<String>) -> Self {
        Self { name: name.into() }
    }
}

impl Default for ExactMatch {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl<I, O, E> Scorer<I, O, E> for ExactMatch
where
    E: PartialEq<O> + Send + Sync,
    O: Send + Sync,
    I: Send + Sync,
{
    fn is_blocking(&self) -> bool {
        true
    }

    fn name(&self) -> &str {
        &self.name
    }

    async fn score(&self, args: ScorerArgs<'_, I, O, E>) -> Result<Scores> {
        self.score_blocking(args)
    }

    fn score_blocking(&self, args: ScorerArgs<'_, I, O, E>) -> Result<Scores> {
        // Without an expected value there is nothing to compare against.
        let score = match args.expected {
            Some(expected) if expected == args.output => Score::new(self.name.clone(), 1.0),
            Some(_) => Score::new(self.name.clone(), 0.0),
            None => Score::skipped(self.name.clone()),
        };
        Ok(vec![score])
    }
}

/// Built-in scorer: Levenshtein similarity for string comparison.
///
/// Scores `1 - distance / max(len(output), len(expected))`, so identical
/// strings score 1. Output and expected values are both `String`. Cases
/// without an expected value are skipped.
pub struct LevenshteinScorer {
    name: String,
}

impl LevenshteinScorer {
    pub fn new() -> Self {
        Self {
            name: "levenshtein".to_string(),
        }
    }

    pub fn with_name(name: impl Into<String>) -> Self {
        Self { name: name.into() }
    }

    /// Calculate Levenshtein distance between two strings.
    ///
    /// Uses a single-row vector for O(n) space complexity.
    fn levenshtein_distance(s1: &str, s2: &str) -> usize {
        let s1_chars: Vec<char> = s1.chars().collect();
        let s2_chars: Vec<char> = s2.chars().collect();
        let len1 = s1_chars.len();
        let len2 = s2_chars.len();

        if len1 == 0 {
            return len2;
        }
        if len2 == 0 {
            return len1;
        }

        let mut row: Vec<usize> = (0..=len2).collect();

        for (i, c1) in s1_chars.iter().enumerate() {
            let mut prev = i;
            row[0] = i + 1;
            for (j, c2) in s2_chars.iter().enumerate() {
                let tmp = row[j + 1];
                row[j + 1] = if c1 == c2 {
                    prev
                } else {
                    1 + prev.min(tmp).min(row[j])
                };
                prev = tmp;
            }
        }

        row[len2]
    }
}

impl Default for LevenshteinScorer {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl<I> Scorer<I, String> for LevenshteinScorer
where
    I: Send + Sync,
{
    fn is_blocking(&self) -> bool {
        true
    }

    fn name(&self) -> &str {
        &self.name
    }

    async fn score(&self, args: ScorerArgs<'_, I, String>) -> Result<Scores> {
        self.score_blocking(args)
    }

    fn score_blocking(&self, args: ScorerArgs<'_, I, String>) -> Result<Scores> {
        let Some(expected) = args.expected else {
            return Ok(vec![Score::skipped(self.name.clone())]);
        };
        let distance = Self::levenshtein_distance(args.output, expected);
        let max_len = std::cmp::max(args.output.chars().count(), expected.chars().count());
        let score = if max_len == 0 {
            1.0
        } else {
            1.0 - (distance as f64 / max_len as f64)
        };
        Ok(vec![Score::new(self.name.clone(), score)])
    }
}

// Note: For &str output types, users should convert to String or use a custom scorer
// due to lifetime complexity with async_trait

/// Built-in scorer: Numeric difference for numeric outputs
///
/// Scores `1 - |output - expected| / (|output| + |expected|)`, so equal values
/// score 1 and values of opposite sign score 0. Output and expected values are
/// both `f64`. Cases without an expected value are skipped, and a NaN or
/// infinite value is a scorer error rather than a score.
pub struct NumericDiffScorer {
    name: String,
}

impl NumericDiffScorer {
    pub fn new() -> Self {
        Self {
            name: "numeric_diff".to_string(),
        }
    }

    pub fn with_name(name: impl Into<String>) -> Self {
        Self { name: name.into() }
    }
}

impl Default for NumericDiffScorer {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl<I> Scorer<I, f64> for NumericDiffScorer
where
    I: Send + Sync,
{
    fn is_blocking(&self) -> bool {
        true
    }

    fn name(&self) -> &str {
        &self.name
    }

    async fn score(&self, args: ScorerArgs<'_, I, f64>) -> Result<Scores> {
        self.score_blocking(args)
    }

    fn score_blocking(&self, args: ScorerArgs<'_, I, f64>) -> Result<Scores> {
        let Some(expected) = args.expected else {
            return Ok(vec![Score::skipped(self.name.clone())]);
        };
        // NaN would otherwise reach the zero check below as the other value's
        // magnitude, since `f64::max` ignores it, and score as a match.
        if !args.output.is_finite() || !expected.is_finite() {
            anyhow::bail!(
                "{} needs finite values, got output {} and expected {expected}",
                self.name,
                args.output
            );
        }
        // Divide by the larger magnitude first, so values near f64::MAX
        // cannot overflow the sum or the difference.
        let largest = args.output.abs().max(expected.abs());
        let score = if largest == 0.0 {
            1.0
        } else {
            let (output, expected) = (args.output / largest, expected / largest);
            1.0 - (output - expected).abs() / (output.abs() + expected.abs())
        };
        Ok(vec![Score::new(self.name.clone(), score)])
    }
}

/// One scorer that adds no scores, for tests whose scores are beside the point.
#[cfg(test)]
pub(crate) fn unscored<I, O, E>() -> Vec<Box<dyn Scorer<I, O, E>>>
where
    I: Send + Sync + 'static,
    O: Send + Sync + 'static,
    E: Send + Sync + 'static,
{
    vec![Box::new(scorer(
        "unscored",
        |_: ScorerArgs<'_, I, O, E>| -> BoxFuture<'_, Result<Scores>> {
            Box::pin(async { Ok(Vec::new()) })
        },
    ))]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_exact_match() {
        let scorer = ExactMatch::new();

        let expected = "HELLO".to_string();
        let args = ScorerArgs {
            input: &"hello".to_string(),
            output: &"HELLO".to_string(),
            expected: Some(&expected),
            metadata: None,
            span: None,
        };

        let scores = scorer.score(args).await.unwrap();
        assert_eq!(scores.len(), 1);
        assert_eq!(scores[0].score(), Some(1.0));

        let expected = "hello".to_string();
        let args = ScorerArgs {
            input: &"hello".to_string(),
            output: &"HELLO".to_string(),
            expected: Some(&expected),
            metadata: None,
            span: None,
        };

        let scores = scorer.score(args).await.unwrap();
        assert_eq!(scores[0].score(), Some(0.0));
    }

    #[tokio::test]
    async fn test_levenshtein() {
        let scorer = LevenshteinScorer::new();

        let expected = "hallo".to_string();
        let args = ScorerArgs {
            input: &"test".to_string(),
            output: &"hello".to_string(),
            expected: Some(&expected),
            metadata: None,
            span: None,
        };

        let scores = scorer.score(args).await.unwrap();
        assert_eq!(scores.len(), 1);
        // Distance of 1 in a 5-char string = 0.8 similarity
        assert!((scores[0].score().unwrap() - 0.8).abs() < 0.01);
    }

    #[tokio::test]
    async fn test_numeric_diff() {
        let scorer = NumericDiffScorer::new();

        let args = ScorerArgs {
            input: &"test".to_string(),
            output: &10.0,
            expected: Some(&8.0),
            metadata: None,
            span: None,
        };

        let scores = scorer.score(args).await.unwrap();
        assert_eq!(scores.len(), 1);
        // |10 - 8| / (10 + 8) = 1/9 away from a perfect match.
        assert!((scores[0].score().unwrap() - 8.0 / 9.0).abs() < 1e-9);
    }

    #[tokio::test]
    async fn numeric_diff_does_not_overflow_for_large_values() {
        let scorer = NumericDiffScorer::new();
        let input = "test".to_string();
        let score = |output: f64, expected: f64| {
            let args = ScorerArgs::builder()
                .input(&input)
                .output(&output)
                .expected(&expected)
                .build();
            scorer.score_blocking(args).unwrap()[0].score().unwrap()
        };
        // |1.6 - 0.8| / (1.6 + 0.8) = 1/3 away from a perfect match.
        assert!((score(1.6e308, 8e307) - 2.0 / 3.0).abs() < 1e-9);
        assert!((score(-f64::MAX, f64::MAX)).abs() < 1e-9);
        assert_eq!(score(f64::MAX, f64::MAX), 1.0);
    }

    #[test]
    fn numeric_diff_rejects_values_that_are_not_finite() {
        let scorer = NumericDiffScorer::new();
        let input = "test".to_string();
        for (output, expected) in [
            (f64::NAN, 0.0),
            (0.0, f64::NAN),
            (f64::NAN, 1.0),
            (f64::INFINITY, f64::INFINITY),
            (1.0, f64::NEG_INFINITY),
        ] {
            let args = ScorerArgs::builder()
                .input(&input)
                .output(&output)
                .expected(&expected)
                .build();
            let error = scorer.score_blocking(args).unwrap_err();
            assert!(
                error.to_string().contains("needs finite values"),
                "{output} vs {expected}: {error}"
            );
        }
    }

    #[tokio::test]
    async fn built_in_scorers_skip_cases_without_an_expected_value() {
        let input = "input".to_string();
        let text = "text".to_string();
        // ExactMatch accepts any comparable expected type, so name it when absent.
        let exact = ExactMatch::new()
            .score(
                ScorerArgs::<String, String>::builder()
                    .input(&input)
                    .output(&text)
                    .build(),
            )
            .await
            .unwrap();
        let levenshtein = LevenshteinScorer::new()
            .score(ScorerArgs::builder().input(&input).output(&text).build())
            .await
            .unwrap();
        let numeric = NumericDiffScorer::new()
            .score(ScorerArgs::builder().input(&input).output(&1.0).build())
            .await
            .unwrap();
        for scores in [exact, levenshtein, numeric] {
            assert!(scores[0].is_skipped(), "{scores:?}");
        }
    }
}
