//! Rerank of hybrid-search candidates by a cross-encoder (issue #900).
//!
//! Reciprocal Rank Fusion ([`crate::cypher::hybrid::rrf_fuse`]) orders the
//! candidates of `drevo.search.hybrid` and of the graph-RAG seeds by their
//! ranks in the BM25 and vector legs alone. A [`Reranker`](crate::rerank::Reranker) reads the question
//! together with each of the top candidates' text and scores how well the
//! text answers it; [`rerank_fused`](crate::rerank::rerank_fused) then reorders those candidates by the
//! scores. It runs only when a search asks for it (`rerank: true` in the
//! hybrid config) and a reranker is installed on the server.
//!
//! ```
//! use drevo::cypher::hybrid::{rrf_fuse, Leg, LegWeights};
//! use drevo::rerank::rerank_fused;
//!
//! // RRF puts 1 first, then 2, then 3.
//! let fused = rrf_fuse(&[(Leg::Fts, &[1_u64, 2, 3][..])], 60.0, LegWeights::default());
//! // The reranker scored the top two: 2 reads as the better answer.
//! let reranked = rerank_fused(fused, &[Some(0.1), Some(0.9)]);
//! assert_eq!(reranked.iter().map(|f| f.id).collect::<Vec<_>>(), [2, 1, 3]);
//! assert_eq!(reranked[0].rerank_score, Some(0.9_f32.into()));
//! assert_eq!(reranked[2].rerank_score, None);
//! ```

use crate::cypher::hybrid::Fused;

#[cfg(feature = "rerank-local")]
pub mod local;

/// How an operator gives a server a reranker, as said in every refusal of a
/// rerank on a server without one.
pub const RERANK_SETUP: &str = "build the server with the `rerank-local` feature and set \
     DREVO_RERANK_MODEL_DIR to a directory holding a cross-encoder (config.json, \
     tokenizer.json, model.safetensors)";

/// Why a reranker could not score the candidates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RerankError(pub String);

impl std::fmt::Display for RerankError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the reranker failed: {}", self.0)
    }
}

impl std::error::Error for RerankError {}

/// A model that scores how well each text answers a question, higher
/// meaning more relevant. Installed once per server
/// ([`crate::native_service::NativeService::set_reranker`]); the scores are
/// only compared with each other, so their scale is the model's own.
pub trait Reranker: Send + Sync {
    /// One score per text, in the order of `texts`.
    ///
    /// # Errors
    ///
    /// A [`RerankError`] when the model cannot score the texts; the search
    /// that asked for the rerank then fails with its message.
    fn rerank(&self, query: &str, texts: &[&str]) -> Result<Vec<f32>, RerankError>;

    /// The name of the model, when known.
    fn model(&self) -> Option<String> {
        None
    }
}

/// Reorder fused candidates by rerank scores.
///
/// `scores[i]` is the score of `fused[i]` for the first `scores.len()`
/// candidates - the top ones that were sent to the reranker - or `None` for
/// a candidate that had no text to send. The scored candidates come first,
/// best score first; ties keep their fused order. The unscored ones among
/// the top follow in their fused order, and every candidate past the top
/// keeps its fused position after them. Each candidate's
/// [`Fused::rerank_score`] is set from its score.
#[must_use]
pub fn rerank_fused<Id>(mut fused: Vec<Fused<Id>>, scores: &[Option<f32>]) -> Vec<Fused<Id>> {
    let top = scores.len().min(fused.len());
    for (candidate, score) in fused.iter_mut().zip(scores) {
        candidate.rerank_score = score.map(f64::from);
    }
    // A stable sort keeps the fused order among equal keys: scored before
    // unscored, then the higher score first, a NaN below every number.
    fused[..top].sort_by(|a, b| match (a.rerank_score, b.rerank_score) {
        (Some(x), Some(y)) => key(y)
            .partial_cmp(&key(x))
            .unwrap_or(std::cmp::Ordering::Equal),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => std::cmp::Ordering::Equal,
    });
    fused
}

/// A score as a sort key: a NaN sorts below every number.
fn key(score: f64) -> f64 {
    if score.is_nan() {
        f64::NEG_INFINITY
    } else {
        score
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cypher::hybrid::{rrf_fuse, Leg, LegWeights};

    /// Five candidates fused in the order 1, 2, 3, 4, 5.
    fn fused() -> Vec<Fused<u64>> {
        rrf_fuse(
            &[(Leg::Fts, &[1_u64, 2, 3, 4, 5][..])],
            60.0,
            LegWeights::default(),
        )
    }

    fn ids(fused: &[Fused<u64>]) -> Vec<u64> {
        fused.iter().map(|f| f.id).collect()
    }

    #[test]
    fn the_order_follows_the_scores() {
        let reranked = rerank_fused(fused(), &[Some(0.2), Some(0.9), Some(0.5)]);
        assert_eq!(ids(&reranked), [2, 3, 1, 4, 5]);
    }

    #[test]
    fn each_scored_candidate_carries_its_score() {
        let reranked = rerank_fused(fused(), &[Some(0.25), Some(0.75)]);
        let scores: Vec<Option<f64>> = reranked.iter().map(|f| f.rerank_score).collect();
        assert_eq!(scores, [Some(0.75), Some(0.25), None, None, None]);
    }

    #[test]
    fn candidates_past_the_top_keep_their_fused_order_and_score() {
        let before = fused();
        let reranked = rerank_fused(before.clone(), &[Some(0.1), Some(0.3)]);
        assert_eq!(&reranked[2..], &before[2..]);
        assert_eq!(
            reranked[0].score, before[1].score,
            "the fused score is kept"
        );
    }

    #[test]
    fn ties_keep_the_fused_order() {
        let reranked = rerank_fused(fused(), &[Some(0.5), Some(0.5), Some(0.9), Some(0.5)]);
        assert_eq!(ids(&reranked), [3, 1, 2, 4, 5]);
    }

    #[test]
    fn a_candidate_without_text_follows_the_scored_ones() {
        let reranked = rerank_fused(fused(), &[None, Some(0.1), Some(0.2)]);
        assert_eq!(ids(&reranked), [3, 2, 1, 4, 5]);
        assert_eq!(reranked[2].rerank_score, None);
    }

    #[test]
    fn no_scores_leave_the_fused_order() {
        let before = fused();
        assert_eq!(rerank_fused(before.clone(), &[]), before);
    }

    #[test]
    fn more_scores_than_candidates_are_ignored() {
        let reranked = rerank_fused(fused()[..2].to_vec(), &[Some(0.1), Some(0.2), Some(0.3)]);
        assert_eq!(ids(&reranked), [2, 1]);
    }

    #[test]
    fn a_nan_score_ranks_below_every_number() {
        let reranked = rerank_fused(fused(), &[Some(f32::NAN), Some(-3.0), Some(0.0)]);
        assert_eq!(ids(&reranked), [3, 2, 1, 4, 5]);
    }

    #[test]
    fn the_error_names_the_reranker() {
        assert_eq!(
            RerankError("model not loaded".into()).to_string(),
            "the reranker failed: model not loaded"
        );
    }
}
