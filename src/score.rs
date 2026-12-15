//! The one rule every recorded numeric score follows.

use std::collections::HashMap;

/// A score the SDK rejected before recording it.
///
/// Every numeric score must have a nonblank name and a finite value between
/// 0 and 1 inclusive. Evaluations, span and experiment logging, span updates
/// and feedback all apply this rule before anything is queued:
///
/// - An evaluation reports an invalid score as a
///   [`CaseError::Scorer`](crate::eval::CaseError::Scorer) failure of the scorer
///   that produced it, keeps that case's other valid scores, and leaves the
///   rejected score out of results, statistics, reporting and recording.
/// - A logging, update or feedback call with an invalid score is rejected as a
///   whole when it is made. Its completion fails with this error and nothing
///   from that call is queued or sent.
///
/// Within one evaluation case each score name may appear once. Scores are
/// checked in scorer definition order, so when two scorers produce the same
/// name the earlier scorer's value is kept and the later one is rejected.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
#[non_exhaustive]
pub enum InvalidScore {
    #[error("score name must not be blank")]
    BlankName,
    /// Numeric scores must be finite and between 0 and 1.
    #[error("score {name} is {value}, which is not between 0 and 1")]
    #[non_exhaustive]
    OutOfRange { name: String, value: f64 },
    #[error("score {name} was already produced for this case")]
    #[non_exhaustive]
    Duplicate { name: String },
}

/// Check one score's name and, when present, its value.
pub(crate) fn check(name: &str, value: Option<f64>) -> Result<(), InvalidScore> {
    if name.trim().is_empty() {
        return Err(InvalidScore::BlankName);
    }
    match value {
        // NaN and infinities fall outside the range too.
        Some(value) if !(0.0..=1.0).contains(&value) => Err(InvalidScore::OutOfRange {
            name: name.to_owned(),
            value,
        }),
        _ => Ok(()),
    }
}

/// Check a whole score map. When several scores are invalid, the error names
/// the one that sorts first, so the reported failure does not depend on hash order.
pub(crate) fn check_all(scores: Option<&HashMap<String, f64>>) -> Result<(), InvalidScore> {
    let Some(scores) = scores else {
        return Ok(());
    };
    scores
        .iter()
        .filter_map(|(name, value)| check(name, Some(*value)).err().map(|error| (name, error)))
        .min_by(|(left, _), (right, _)| left.cmp(right))
        .map_or(Ok(()), |(_, error)| Err(error))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_finite_values_within_the_inclusive_range() {
        for value in [0.0, -0.0, 0.5, 1.0] {
            assert_eq!(check("accuracy", Some(value)), Ok(()), "{value}");
        }
        assert_eq!(check("skipped", None), Ok(()));
    }

    #[test]
    fn rejects_non_finite_and_out_of_range_values() {
        for value in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -0.1, 1.1] {
            let error = check("accuracy", Some(value)).unwrap_err();
            assert!(
                matches!(&error, InvalidScore::OutOfRange { name, .. } if name == "accuracy"),
                "{value}: {error:?}"
            );
        }
    }

    #[test]
    fn rejects_blank_names_even_without_a_value() {
        for name in ["", "  ", "\t"] {
            assert_eq!(check(name, None), Err(InvalidScore::BlankName));
            assert_eq!(check(name, Some(0.5)), Err(InvalidScore::BlankName));
        }
    }

    #[test]
    fn a_map_reports_the_first_invalid_name_in_sorted_order() {
        let scores = HashMap::from([
            ("ok".to_owned(), 1.0),
            ("zeta".to_owned(), 2.0),
            ("beta".to_owned(), f64::NAN),
        ]);
        let error = check_all(Some(&scores)).unwrap_err();
        assert!(
            matches!(&error, InvalidScore::OutOfRange { name, .. } if name == "beta"),
            "{error:?}"
        );
        assert_eq!(check_all(None), Ok(()));
        assert_eq!(
            check_all(Some(&HashMap::from([("ok".to_owned(), 0.0)]))),
            Ok(())
        );
    }
}
