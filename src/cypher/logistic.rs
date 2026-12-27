//! A small logistic regression: a yes-or-no classifier over a fixed number
//! of numeric features, fitted by gradient descent on the log-loss.
//!
//! The fit is deterministic: it starts from zero, runs a fixed number of
//! steps and sorts its examples first, so the same examples in any order give
//! the same coefficients. Both kinds of example weigh one half in total,
//! however many there are of each.
//!
//! The pair score of `drevo.entity.fit` and the scope decider of
//! `drevo.rag.fitScope` are built on it.

/// Gradient steps of one fit.
const STEPS: usize = 4000;
/// The size of one step.
const LEARNING_RATE: f64 = 0.5;
/// How strongly large coefficients are discouraged.
const L2: f64 = 0.001;

/// One labelled example: its features and whether it is a "yes".
pub(crate) type Example = (Vec<f64>, bool);

/// A fitted classifier.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Linear {
    /// The log-odds of an example whose features are all zero.
    pub(crate) intercept: f64,
    /// What each feature adds to the log-odds.
    pub(crate) coefficients: Vec<f64>,
}

impl Linear {
    /// The log-odds of `x`. Features past the coefficients count as zero.
    pub(crate) fn log_odds(&self, x: &[f64]) -> f64 {
        self.intercept
            + self
                .coefficients
                .iter()
                .zip(x)
                .map(|(w, v)| w * v)
                .sum::<f64>()
    }

    /// The probability that `x` is a "yes".
    pub(crate) fn probability(&self, x: &[f64]) -> f64 {
        1.0 / (1.0 + (-self.log_odds(x)).exp())
    }

    /// The share of `examples` the model puts on the right side of `0.5`;
    /// `0` for no examples.
    pub(crate) fn accuracy(&self, examples: &[Example]) -> f64 {
        if examples.is_empty() {
            return 0.0;
        }
        let right = examples
            .iter()
            .filter(|(x, yes)| (self.probability(x) >= 0.5) == *yes)
            .count();
        right as f64 / examples.len() as f64
    }
}

/// Fit a model with `dimension` coefficients to `examples`. Features past
/// `dimension` are ignored and missing ones count as zero. `tick` runs before
/// every step and stops the fit when it fails (a statement's time limit).
///
/// # Errors
///
/// What `tick` returned.
pub(crate) fn fit<E>(
    examples: &[Example],
    dimension: usize,
    mut tick: impl FnMut() -> Result<(), E>,
) -> Result<Linear, E> {
    let mut sorted: Vec<Example> = examples
        .iter()
        .map(|(x, yes)| {
            let mut x = x.clone();
            x.resize(dimension, 0.0);
            (x, *yes)
        })
        .collect();
    sorted.sort_by(|a, b| {
        a.1.cmp(&b.1).then_with(|| {
            a.0.iter()
                .zip(&b.0)
                .map(|(x, y)| x.total_cmp(y))
                .find(|o| o.is_ne())
                .unwrap_or(std::cmp::Ordering::Equal)
        })
    });
    let yes = sorted.iter().filter(|(_, y)| *y).count();
    let no = sorted.len() - yes;
    let weight = |y: bool| {
        let of_kind = if y { yes } else { no };
        if of_kind == 0 {
            0.0
        } else {
            0.5 / of_kind as f64
        }
    };
    let mut model = Linear {
        intercept: 0.0,
        coefficients: vec![0.0; dimension],
    };
    let mut slope = vec![0.0; dimension];
    for _ in 0..STEPS {
        tick()?;
        let mut slope_intercept = 0.0;
        slope.iter_mut().for_each(|s| *s = 0.0);
        for (x, y) in &sorted {
            let error = (model.probability(x) - if *y { 1.0 } else { 0.0 }) * weight(*y);
            slope_intercept += error;
            for (s, v) in slope.iter_mut().zip(x) {
                *s += error * v;
            }
        }
        model.intercept -= LEARNING_RATE * slope_intercept;
        for (w, s) in model.coefficients.iter_mut().zip(&slope) {
            *w -= LEARNING_RATE * (s + L2 * *w);
        }
    }
    Ok(model)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fitted(examples: &[Example], dimension: usize) -> Linear {
        fit(examples, dimension, || Ok::<(), ()>(())).expect("fit")
    }

    /// "Yes" when the first feature is set, whatever the second says.
    fn first_decides() -> Vec<Example> {
        vec![
            (vec![1.0, 0.0], true),
            (vec![1.0, 1.0], true),
            (vec![0.0, 0.0], false),
            (vec![0.0, 1.0], false),
        ]
    }

    #[test]
    fn a_separable_set_is_learned() {
        let model = fitted(&first_decides(), 2);
        assert_eq!(model.coefficients.len(), 2);
        assert!(model.coefficients[0] > 2.0, "{model:?}");
        assert!(model.coefficients[1].abs() < 0.5, "{model:?}");
        assert_eq!(model.accuracy(&first_decides()), 1.0);
        assert!(model.probability(&[1.0, 0.0]) > 0.9);
        assert!(model.probability(&[0.0, 1.0]) < 0.1);
    }

    #[test]
    fn the_order_of_the_examples_does_not_matter() {
        let mut reversed = first_decides();
        reversed.reverse();
        assert_eq!(fitted(&first_decides(), 2), fitted(&reversed, 2));
    }

    #[test]
    fn the_two_kinds_weigh_the_same_however_many_there_are() {
        // One "yes" against many "no"s at the same point: even odds.
        let mut examples = vec![(vec![1.0], true)];
        examples.extend(std::iter::repeat_n((vec![1.0], false), 9));
        let model = fitted(&examples, 1);
        assert!((model.probability(&[1.0]) - 0.5).abs() < 1e-6, "{model:?}");
    }

    #[test]
    fn missing_features_count_as_zero_and_extra_ones_are_ignored() {
        let short = vec![(vec![1.0], true), (vec![0.0], false)];
        let long = vec![(vec![1.0, 0.0, 7.0], true), (vec![0.0, 0.0, 7.0], false)];
        assert_eq!(fitted(&short, 2), fitted(&long, 2));
        let model = fitted(&short, 2);
        assert_eq!(model.probability(&[1.0]), model.probability(&[1.0, 0.0]));
    }

    #[test]
    fn no_examples_fit_an_even_model() {
        let model = fitted(&[], 3);
        assert_eq!(
            model,
            Linear {
                intercept: 0.0,
                coefficients: vec![0.0; 3]
            }
        );
        assert_eq!(model.probability(&[1.0, 1.0, 1.0]), 0.5);
        assert_eq!(model.accuracy(&[]), 0.0);
    }

    #[test]
    fn the_tick_stops_the_fit() {
        let mut ticks = 0;
        let stopped = fit(&first_decides(), 2, || {
            ticks += 1;
            if ticks == 3 {
                Err("time is up")
            } else {
                Ok(())
            }
        });
        assert_eq!(stopped, Err("time is up"));
    }
}
