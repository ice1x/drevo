//! A pair score learned from a graph's own reviewed pairs: a logistic
//! regression over a few features of two compared names, fitted on the pairs
//! a reviewer merged (the same thing) and rejected (not the same thing).
//!
//! The fit is deterministic: it starts from zero, runs a fixed number of
//! steps and sorts its examples first, so the same examples in any order give
//! the same coefficients.

use super::normalise::{split_initials, words};
use super::score::{jaro_winkler, name_score, MIN_TOKEN_CHARS};

/// How many features a pair has.
pub(crate) const FEATURE_COUNT: usize = 5;

/// The features of a pair, in the order [`features`] returns them.
pub(crate) const FEATURES: [&str; FEATURE_COUNT] = [
    "name_score",
    "jaro_winkler",
    "shared_tokens",
    "length_ratio",
    "initials_conflict",
];

/// Gradient steps of one fit.
const STEPS: usize = 4000;
/// The size of one step.
const LEARNING_RATE: f64 = 0.5;
/// How strongly large coefficients are discouraged.
const L2: f64 = 0.001;

/// The features of one pair, each in `[0, 1]`.
pub(crate) type Features = [f64; FEATURE_COUNT];

/// One reviewed pair: its features and whether it is the same thing.
pub(crate) type Example = (Features, bool);

/// The features of two compared names:
/// - `name_score`: [`name_score`], the similarity that allows for initials;
/// - `jaro_winkler`: the similarity of the names as written;
/// - `shared_tokens`: the share of the shorter name's words (of at least
///   three characters) the other name has too, so the order of the words
///   does not count;
/// - `length_ratio`: the shorter length over the longer one;
/// - `initials_conflict`: `1` when both names have initials and they differ
///   («а с пушкин», «л н пушкин»), else `0`.
pub(crate) fn features(a: &str, b: &str) -> Features {
    let long = |form| -> std::collections::BTreeSet<&str> {
        words(form)
            .filter(|w| w.chars().count() >= MIN_TOKEN_CHARS)
            .collect()
    };
    let (tokens_a, tokens_b) = (long(a), long(b));
    let fewer = tokens_a.len().min(tokens_b.len());
    let shared = if fewer == 0 {
        0.0
    } else {
        tokens_a.intersection(&tokens_b).count() as f64 / fewer as f64
    };
    let (len_a, len_b) = (a.chars().count(), b.chars().count());
    let length_ratio = if len_a.max(len_b) == 0 {
        1.0
    } else {
        len_a.min(len_b) as f64 / len_a.max(len_b) as f64
    };
    let (initials_a, _) = split_initials(a);
    let (initials_b, _) = split_initials(b);
    let conflict = !initials_a.is_empty() && !initials_b.is_empty() && initials_a != initials_b;
    [
        name_score(a, b),
        jaro_winkler(a, b),
        shared,
        length_ratio,
        if conflict { 1.0 } else { 0.0 },
    ]
}

/// A fitted pair classifier.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Model {
    /// The log-odds of a pair whose features are all zero.
    pub(crate) intercept: f64,
    /// What each feature adds to the log-odds, in [`FEATURES`] order.
    pub(crate) coefficients: Features,
}

impl Model {
    /// The probability that a pair with these features is the same thing.
    pub(crate) fn probability(&self, x: &Features) -> f64 {
        let z = self.intercept
            + self
                .coefficients
                .iter()
                .zip(x)
                .map(|(w, v)| w * v)
                .sum::<f64>();
        1.0 / (1.0 + (-z).exp())
    }

    /// What each feature added to the log-odds of this pair, the largest
    /// move first (ties in [`FEATURES`] order).
    pub(crate) fn contributions(&self, x: &Features) -> Vec<(&'static str, f64)> {
        let mut moved: Vec<(&'static str, f64)> = FEATURES
            .iter()
            .zip(self.coefficients.iter().zip(x))
            .map(|(name, (w, v))| (*name, w * v))
            .collect();
        moved.sort_by(|a, b| b.1.abs().total_cmp(&a.1.abs()));
        moved
    }

    /// The share of `examples` the model puts on the right side of `0.5`;
    /// `0` for no examples.
    pub(crate) fn accuracy(&self, examples: &[Example]) -> f64 {
        if examples.is_empty() {
            return 0.0;
        }
        let right = examples
            .iter()
            .filter(|(x, same)| (self.probability(x) >= 0.5) == *same)
            .count();
        right as f64 / examples.len() as f64
    }
}

/// Fit a model to `examples` by gradient descent on the log-loss, with the
/// two kinds of example weighing the same in total however many there are of
/// each. `tick` runs before every step and stops the fit when it fails (a
/// statement's time limit).
///
/// # Errors
///
/// What `tick` returned.
pub(crate) fn fit<E>(
    examples: &[Example],
    mut tick: impl FnMut() -> Result<(), E>,
) -> Result<Model, E> {
    let mut sorted: Vec<Example> = examples.to_vec();
    sorted.sort_by(|a, b| {
        a.1.cmp(&b.1).then_with(|| {
            a.0.iter()
                .zip(&b.0)
                .map(|(x, y)| x.total_cmp(y))
                .find(|o| o.is_ne())
                .unwrap_or(std::cmp::Ordering::Equal)
        })
    });
    let positives = sorted.iter().filter(|(_, same)| *same).count();
    let negatives = sorted.len() - positives;
    // Each kind of example weighs one half in total.
    let weight = |same: bool| {
        let of_kind = if same { positives } else { negatives };
        if of_kind == 0 {
            0.0
        } else {
            0.5 / of_kind as f64
        }
    };
    let mut model = Model {
        intercept: 0.0,
        coefficients: [0.0; FEATURE_COUNT],
    };
    for _ in 0..STEPS {
        tick()?;
        let mut slope_intercept = 0.0;
        let mut slope = [0.0; FEATURE_COUNT];
        for (x, same) in &sorted {
            let error = (model.probability(x) - if *same { 1.0 } else { 0.0 }) * weight(*same);
            slope_intercept += error;
            for (s, v) in slope.iter_mut().zip(x) {
                *s += error * v;
            }
        }
        model.intercept -= LEARNING_RATE * slope_intercept;
        for (w, s) in model.coefficients.iter_mut().zip(slope) {
            *w -= LEARNING_RATE * (s + L2 * *w);
        }
    }
    Ok(model)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fitted(examples: &[Example]) -> Model {
        fit(examples, || Ok::<(), ()>(())).expect("fit")
    }

    fn index(feature: &str) -> usize {
        FEATURES.iter().position(|f| *f == feature).expect(feature)
    }

    // ----- features ------------------------------------------------------------

    #[test]
    fn equal_names_have_every_similarity_at_one() {
        assert_eq!(
            features("лев толстой", "лев толстой"),
            [1.0, 1.0, 1.0, 1.0, 0.0]
        );
    }

    #[test]
    fn swapped_words_share_every_token() {
        let x = features("лев толстой", "толстой лев");
        assert_eq!(x[index("shared_tokens")], 1.0);
        assert_eq!(x[index("length_ratio")], 1.0);
        assert!(x[index("jaro_winkler")] < 0.9, "{x:?}");
    }

    #[test]
    fn differing_initials_are_a_conflict() {
        let x = features("а с пушкин", "л н пушкин");
        assert_eq!(x[index("initials_conflict")], 1.0);
        assert_eq!(x[index("shared_tokens")], 1.0);
        // One name without initials, or the same initials: no conflict.
        assert_eq!(
            features("пушкин", "а с пушкин")[index("initials_conflict")],
            0.0
        );
        assert_eq!(
            features("а с пушкин", "а с пушкин")[index("initials_conflict")],
            0.0
        );
    }

    #[test]
    fn names_without_long_words_share_nothing() {
        let x = features("а б", "а б в");
        assert_eq!(x[index("shared_tokens")], 0.0);
        assert_eq!(x[index("length_ratio")], 0.6);
    }

    #[test]
    fn every_feature_stays_in_the_unit_range() {
        for (a, b) in [
            ("", ""),
            ("", "пушкин"),
            ("а", "б"),
            ("достоевский", "достоевскй"),
            ("acme corp", "acme corporation"),
        ] {
            for v in features(a, b) {
                assert!((0.0..=1.0).contains(&v), "{a} / {b}: {v}");
            }
        }
    }

    // ----- fit -----------------------------------------------------------------

    /// Pairs told apart by one feature only: the same thing when it is high.
    fn separated_by(feature: usize) -> Vec<Example> {
        let mut examples = Vec::new();
        for step in 0..6 {
            let noise = 0.4 + step as f64 * 0.04;
            let mut same = [noise; FEATURE_COUNT];
            same[feature] = 0.9 + step as f64 * 0.01;
            examples.push((same, true));
            let mut other = [noise; FEATURE_COUNT];
            other[feature] = 0.2 + step as f64 * 0.02;
            examples.push((other, false));
        }
        examples
    }

    #[test]
    fn the_separating_feature_gets_the_weight() {
        for feature in 0..FEATURE_COUNT {
            let examples = separated_by(feature);
            let model = fitted(&examples);
            assert_eq!(model.accuracy(&examples), 1.0, "{model:?}");
            let strongest = model
                .coefficients
                .iter()
                .enumerate()
                .max_by(|a, b| a.1.total_cmp(b.1))
                .map(|(i, _)| i);
            assert_eq!(strongest, Some(feature), "{model:?}");
            assert!(model.coefficients[feature] > 1.0, "{model:?}");
        }
    }

    #[test]
    fn a_feature_that_marks_the_other_kind_gets_a_negative_weight() {
        // Equally alike names; only an initials conflict tells the pairs apart.
        let conflict = index("initials_conflict");
        let mut examples = Vec::new();
        for step in 0..5 {
            let alike = 0.9 + step as f64 * 0.02;
            examples.push(([alike, alike, 1.0, 1.0, 0.0], true));
            examples.push(([alike, alike, 1.0, 1.0, 1.0], false));
        }
        let model = fitted(&examples);
        assert_eq!(model.accuracy(&examples), 1.0, "{model:?}");
        assert!(model.coefficients[conflict] < -1.0, "{model:?}");
        assert!(model.probability(&[0.95, 0.95, 1.0, 1.0, 0.0]) > 0.5);
        assert!(model.probability(&[0.95, 0.95, 1.0, 1.0, 1.0]) < 0.5);
    }

    #[test]
    fn the_same_examples_give_the_same_model_in_any_order() {
        let examples = separated_by(0);
        let mut reversed = examples.clone();
        reversed.reverse();
        let first = fitted(&examples);
        assert_eq!(first, fitted(&examples));
        assert_eq!(first, fitted(&reversed));
    }

    #[test]
    fn few_examples_of_one_kind_are_not_outvoted() {
        // Twenty pairs of the same thing, two that are not.
        let mut examples: Vec<Example> = (0..20)
            .map(|step| ([0.9 + step as f64 * 0.005; FEATURE_COUNT], true))
            .collect();
        examples.push(([0.3; FEATURE_COUNT], false));
        examples.push(([0.35; FEATURE_COUNT], false));
        let model = fitted(&examples);
        assert_eq!(model.accuracy(&examples), 1.0, "{model:?}");
        assert!(model.probability(&[0.3; FEATURE_COUNT]) < 0.5);
    }

    #[test]
    fn a_failing_tick_stops_the_fit() {
        let mut steps = 0;
        let stopped = fit(&separated_by(0), || {
            steps += 1;
            if steps > 3 {
                Err("time limit")
            } else {
                Ok(())
            }
        });
        assert_eq!(stopped, Err("time limit"));
    }

    // ----- model ---------------------------------------------------------------

    #[test]
    fn contributions_come_largest_move_first() {
        let model = Model {
            intercept: -1.0,
            coefficients: [2.0, 0.5, 1.0, 0.0, -4.0],
        };
        let moved = model.contributions(&[1.0, 1.0, 0.5, 1.0, 1.0]);
        assert_eq!(
            moved,
            [
                ("initials_conflict", -4.0),
                ("name_score", 2.0),
                ("jaro_winkler", 0.5),
                ("shared_tokens", 0.5),
                ("length_ratio", 0.0),
            ]
        );
    }

    #[test]
    fn a_model_of_zeros_is_undecided() {
        let model = Model {
            intercept: 0.0,
            coefficients: [0.0; FEATURE_COUNT],
        };
        assert_eq!(model.probability(&[1.0; FEATURE_COUNT]), 0.5);
        assert_eq!(model.accuracy(&[]), 0.0);
    }
}
