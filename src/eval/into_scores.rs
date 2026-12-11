use super::types::{Score, Scores};

/// Values a scoring closure may return.
///
/// [`scorer`](super::scorer) and [`SyncFnScorer`](super::SyncFnScorer) accept
/// closures returning `anyhow::Result<T>` for any `T: IntoScores`, then convert
/// the value with the scorer's name:
///
/// | Returned value              | Scores                                     |
/// |-----------------------------|--------------------------------------------|
/// | `f64`                       | one score named after the scorer           |
/// | `Option<f64>`               | as `f64`, or no score when `None`          |
/// | [`Score`]                   | that score, with its own name              |
/// | `Option<Score>`             | that score, or no score when `None`        |
/// | `Vec<Score>` / [`Scores`]   | those scores, possibly none                |
/// | `[Score; N]`                | those scores                               |
///
/// `None` records no score for the case, as a `null` scorer result does in the
/// TypeScript SDK. To record a named score without a value, return
/// [`Score::skipped`] instead. Every converted score is still checked by the evaluation run: values must be
/// finite and between 0 and 1, and invalid ones are reported as this scorer's
/// [`InvalidScore`](super::InvalidScore) failures.
///
/// Implement this trait for your own result types to return them directly.
///
/// A closure that only ever returns an error gives the compiler no value to
/// infer `T` from, so name it: `|_| -> anyhow::Result<f64> { bail!(...) }`.
///
/// ```
/// use braintrust_sdk_rust::eval::{IntoScores, Score};
/// assert_eq!(0.5.into_scores("accuracy"), vec![Score::new("accuracy", 0.5)]);
/// assert_eq!(None::<f64>.into_scores("accuracy"), vec![]);
/// ```
pub trait IntoScores {
    /// Convert this value into scores, naming bare values after `scorer_name`.
    fn into_scores(self, scorer_name: &str) -> Scores;
}

impl IntoScores for f64 {
    fn into_scores(self, scorer_name: &str) -> Scores {
        vec![Score::new(scorer_name, self)]
    }
}

impl IntoScores for Option<f64> {
    fn into_scores(self, scorer_name: &str) -> Scores {
        self.map(|value| Score::new(scorer_name, value))
            .into_iter()
            .collect()
    }
}

impl IntoScores for Score {
    fn into_scores(self, _scorer_name: &str) -> Scores {
        vec![self]
    }
}

impl IntoScores for Option<Score> {
    fn into_scores(self, _scorer_name: &str) -> Scores {
        self.into_iter().collect()
    }
}

impl IntoScores for Vec<Score> {
    fn into_scores(self, _scorer_name: &str) -> Scores {
        self
    }
}

impl<const N: usize> IntoScores for [Score; N] {
    fn into_scores(self, _scorer_name: &str) -> Scores {
        self.into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bare_values_take_the_scorer_name() {
        assert_eq!(0.25.into_scores("judge"), vec![Score::new("judge", 0.25)]);
        assert_eq!(
            Some(1.0).into_scores("judge"),
            vec![Score::new("judge", 1.0)]
        );
    }

    #[test]
    fn none_records_no_score() {
        assert_eq!(None::<f64>.into_scores("judge"), vec![]);
        assert_eq!(None::<Score>.into_scores("judge"), vec![]);
    }

    #[test]
    fn named_scores_keep_their_own_names() {
        let named = Score::new("accuracy", 0.5);
        assert_eq!(named.clone().into_scores("judge"), vec![named.clone()]);
        assert_eq!(
            Some(named.clone()).into_scores("judge"),
            vec![named.clone()]
        );
        let pair = [named.clone(), Score::skipped("relevance")];
        assert_eq!(pair.clone().into_scores("judge"), pair.to_vec());
        assert_eq!(pair.to_vec().into_scores("judge"), pair.to_vec());
        assert_eq!(Vec::<Score>::new().into_scores("judge"), vec![]);
    }

    #[test]
    fn conversion_leaves_validation_to_the_run() {
        // Out-of-range values convert unchanged; the run rejects them.
        assert_eq!(2.0.into_scores("judge")[0].score(), Some(2.0));
        assert!(f64::NAN.into_scores("judge")[0].score().unwrap().is_nan());
    }
}
