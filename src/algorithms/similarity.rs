//! Node similarity and link prediction: how alike two nodes are by their
//! neighbours, and how likely a missing relationship between them is.
//!
//! Both work on [`Neighbours`]: for each node, the distinct nodes it is
//! linked to (never itself), each with a weight. The caller builds it from
//! the relationships it counts (types, direction, a weight property).
//!
//! Similarity of two neighbour sets `A` and `B` with weights `w` (`1` for an
//! unweighted set):
//!
//! | Metric | Score |
//! |---|---|
//! | `Jaccard` | `Σ min(wA, wB) / Σ max(wA, wB)`: `\|A ∩ B\| / \|A ∪ B\|` unweighted |
//! | `Overlap` | `Σ min(wA, wB) / min(Σ wA, Σ wB)`: `\|A ∩ B\| / min(\|A\|, \|B\|)` unweighted |
//! | `Cosine` | `Σ wA·wB / (√Σ wA² · √Σ wB²)` |
//!
//! Link prediction of `a` and `b` with neighbour sets `N(a)` and `N(b)`:
//!
//! | Metric | Score |
//! |---|---|
//! | `CommonNeighbours` | `\|N(a) ∩ N(b)\|` |
//! | `AdamicAdar` | `Σ 1 / ln \|N(u)\|` over the common neighbours `u` |
//! | `ResourceAllocation` | `Σ 1 / \|N(u)\|` over the common neighbours `u` |
//! | `PreferentialAttachment` | `\|N(a)\| · \|N(b)\|` |
//! | `TotalNeighbours` | `\|N(a) ∪ N(b)\|` |
//!
//! A common neighbour has at least two neighbours itself (`a` and `b`)
//! when the relationships count both ways; counted one way it may have
//! fewer, and then it adds nothing to `AdamicAdar` (`ln 1 = 0`).

use std::collections::{BTreeMap, BTreeSet, HashMap};

/// For each node, its distinct neighbours and their weights.
pub type Neighbours = BTreeMap<u64, BTreeMap<u64, f64>>;

/// How two neighbour sets are compared.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SimilarityMetric {
    /// Shared over all neighbours.
    Jaccard,
    /// Shared over the smaller set.
    Overlap,
    /// The cosine of the two weight vectors.
    Cosine,
}

impl SimilarityMetric {
    /// The metric named `name` in a config.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "jaccard" => Some(Self::Jaccard),
            "overlap" => Some(Self::Overlap),
            "cosine" => Some(Self::Cosine),
            _ => None,
        }
    }
}

/// How a pair of nodes is scored as a likely relationship.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkMetric {
    /// The number of shared neighbours.
    CommonNeighbours,
    /// Shared neighbours, each weighed by `1 / ln` of its own degree.
    AdamicAdar,
    /// Shared neighbours, each weighed by `1 /` its own degree.
    ResourceAllocation,
    /// The product of the two degrees.
    PreferentialAttachment,
    /// The number of distinct neighbours of either.
    TotalNeighbours,
}

impl LinkMetric {
    /// The metric named `name` in a config.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "commonNeighbours" => Some(Self::CommonNeighbours),
            "adamicAdar" => Some(Self::AdamicAdar),
            "resourceAllocation" => Some(Self::ResourceAllocation),
            "preferentialAttachment" => Some(Self::PreferentialAttachment),
            "totalNeighbours" => Some(Self::TotalNeighbours),
            _ => None,
        }
    }
}

fn empty() -> &'static BTreeMap<u64, f64> {
    static EMPTY: BTreeMap<u64, f64> = BTreeMap::new();
    &EMPTY
}

/// The similarity of two weighted neighbour sets; `0` when either is empty.
#[must_use]
pub fn similarity(metric: SimilarityMetric, a: &BTreeMap<u64, f64>, b: &BTreeMap<u64, f64>) -> f64 {
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    let score = match metric {
        SimilarityMetric::Jaccard => {
            let mut min_sum = 0.0;
            let mut max_sum = 0.0;
            for (n, wa) in a {
                let wb = b.get(n).copied().unwrap_or(0.0);
                min_sum += wa.min(wb);
                max_sum += wa.max(wb);
            }
            max_sum += b
                .iter()
                .filter(|(n, _)| !a.contains_key(n))
                .map(|(_, w)| *w)
                .sum::<f64>();
            if max_sum > 0.0 {
                min_sum / max_sum
            } else {
                0.0
            }
        }
        SimilarityMetric::Overlap => {
            let shared: f64 = a
                .iter()
                .filter_map(|(n, wa)| b.get(n).map(|wb| wa.min(*wb)))
                .sum();
            let smaller = a.values().sum::<f64>().min(b.values().sum::<f64>());
            if smaller > 0.0 {
                shared / smaller
            } else {
                0.0
            }
        }
        SimilarityMetric::Cosine => {
            let dot: f64 = a
                .iter()
                .filter_map(|(n, wa)| b.get(n).map(|wb| wa * wb))
                .sum();
            let norm = |s: &BTreeMap<u64, f64>| s.values().map(|w| w * w).sum::<f64>().sqrt();
            let denominator = norm(a) * norm(b);
            if denominator > 0.0 {
                dot / denominator
            } else {
                0.0
            }
        }
    };
    score.clamp(0.0, 1.0)
}

/// For each node of `compared` (ascending id), the `top_k` other nodes of
/// `compared` most similar to it with a score above `cutoff`, best first
/// (ties by ascending id), as `(node, other, score)`. Only nodes that share a
/// neighbour are compared: any other pair scores `0`. `tick` runs once per
/// node and stops the run when it fails.
///
/// # Errors
///
/// What `tick` returned.
pub fn node_similarity<E>(
    neighbours: &Neighbours,
    compared: &BTreeSet<u64>,
    metric: SimilarityMetric,
    top_k: usize,
    cutoff: f64,
    mut tick: impl FnMut() -> Result<(), E>,
) -> Result<Vec<(u64, u64, f64)>, E> {
    // Who links to each neighbour, among the compared nodes.
    let mut holders: HashMap<u64, Vec<u64>> = HashMap::new();
    for node in compared {
        for n in neighbours.get(node).unwrap_or_else(|| empty()).keys() {
            holders.entry(*n).or_default().push(*node);
        }
    }
    let mut out = Vec::new();
    for node in compared {
        tick()?;
        let own = neighbours.get(node).unwrap_or_else(|| empty());
        let mut candidates: BTreeSet<u64> = BTreeSet::new();
        for n in own.keys() {
            for other in holders.get(n).map_or(&[][..], Vec::as_slice) {
                if other != node {
                    candidates.insert(*other);
                }
            }
        }
        let mut scored: Vec<(u64, f64)> = candidates
            .into_iter()
            .map(|other| {
                let theirs = neighbours.get(&other).unwrap_or_else(|| empty());
                (other, similarity(metric, own, theirs))
            })
            .filter(|(_, score)| *score > cutoff)
            .collect();
        scored.sort_by(|x, y| y.1.total_cmp(&x.1).then(x.0.cmp(&y.0)));
        scored.truncate(top_k);
        out.extend(
            scored
                .into_iter()
                .map(|(other, score)| (*node, other, score)),
        );
    }
    Ok(out)
}

/// The link-prediction score of `a` and `b`.
#[must_use]
pub fn link_score(neighbours: &Neighbours, metric: LinkMetric, a: u64, b: u64) -> f64 {
    let na = neighbours.get(&a).unwrap_or_else(|| empty());
    let nb = neighbours.get(&b).unwrap_or_else(|| empty());
    let degree = |u: &u64| neighbours.get(u).map_or(0, BTreeMap::len);
    let common = || na.keys().filter(|u| nb.contains_key(u));
    match metric {
        LinkMetric::CommonNeighbours => common().count() as f64,
        LinkMetric::AdamicAdar => common()
            .map(degree)
            .filter(|d| *d > 1)
            .map(|d| 1.0 / (d as f64).ln())
            .sum(),
        LinkMetric::ResourceAllocation => common()
            .map(degree)
            .filter(|d| *d > 0)
            .map(|d| 1.0 / d as f64)
            .sum(),
        LinkMetric::PreferentialAttachment => (na.len() * nb.len()) as f64,
        LinkMetric::TotalNeighbours => {
            (na.len() + nb.keys().filter(|u| !na.contains_key(u)).count()) as f64
        }
    }
}

/// The `limit` pairs of `candidates` (each pair once, the smaller id first)
/// that share a neighbour, are not `skip`ped and score above `cutoff`, best
/// first (ties by ascending ids). `tick` runs once per node and stops the
/// run when it fails.
///
/// # Errors
///
/// What `tick` returned.
pub fn link_candidates<E>(
    neighbours: &Neighbours,
    candidates: &BTreeSet<u64>,
    metric: LinkMetric,
    limit: usize,
    cutoff: f64,
    mut skip: impl FnMut(u64, u64) -> bool,
    mut tick: impl FnMut() -> Result<(), E>,
) -> Result<Vec<(u64, u64, f64)>, E> {
    let mut holders: HashMap<u64, Vec<u64>> = HashMap::new();
    for node in candidates {
        for n in neighbours.get(node).unwrap_or_else(|| empty()).keys() {
            holders.entry(*n).or_default().push(*node);
        }
    }
    let mut scored: Vec<(u64, u64, f64)> = Vec::new();
    for a in candidates {
        tick()?;
        let mut others: BTreeSet<u64> = BTreeSet::new();
        for n in neighbours.get(a).unwrap_or_else(|| empty()).keys() {
            for b in holders.get(n).map_or(&[][..], Vec::as_slice) {
                if b > a {
                    others.insert(*b);
                }
            }
        }
        for b in others {
            if skip(*a, b) {
                continue;
            }
            let score = link_score(neighbours, metric, *a, b);
            if score > cutoff {
                scored.push((*a, b, score));
            }
        }
    }
    scored.sort_by(|x, y| y.2.total_cmp(&x.2).then(x.0.cmp(&y.0)).then(x.1.cmp(&y.1)));
    scored.truncate(limit);
    Ok(scored)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Undirected: 1-3, 1-4, 2-3, 2-4, 2-5, 6-5.
    /// N(1) = {3, 4}, N(2) = {3, 4, 5}, N(3) = N(4) = {1, 2},
    /// N(5) = {2, 6}, N(6) = {5}.
    fn graph() -> Neighbours {
        let mut n: Neighbours = BTreeMap::new();
        for (a, b) in [(1, 3), (1, 4), (2, 3), (2, 4), (2, 5), (6, 5)] {
            n.entry(a).or_default().insert(b, 1.0);
            n.entry(b).or_default().insert(a, 1.0);
        }
        n
    }

    fn set(pairs: &[(u64, f64)]) -> BTreeMap<u64, f64> {
        pairs.iter().copied().collect()
    }

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-9
    }

    fn all() -> BTreeSet<u64> {
        (1..=6).collect()
    }

    fn ok() -> Result<(), ()> {
        Ok(())
    }

    // ----- similarity --------------------------------------------------

    #[test]
    fn similarity_by_hand() {
        let g = graph();
        let (n1, n2, n6) = (&g[&1], &g[&2], &g[&6]);
        assert!(close(
            similarity(SimilarityMetric::Jaccard, n1, n2),
            2.0 / 3.0
        ));
        assert!(close(similarity(SimilarityMetric::Overlap, n1, n2), 1.0));
        assert!(close(
            similarity(SimilarityMetric::Cosine, n1, n2),
            2.0 / 6.0_f64.sqrt()
        ));
        assert!(close(
            similarity(SimilarityMetric::Jaccard, n2, n6),
            1.0 / 3.0
        ));
        assert!(close(similarity(SimilarityMetric::Overlap, n2, n6), 1.0));
        assert_eq!(similarity(SimilarityMetric::Jaccard, n1, n6), 0.0);
        assert_eq!(similarity(SimilarityMetric::Jaccard, &g[&3], &g[&4]), 1.0);
    }

    #[test]
    fn weighted_similarity() {
        let a = set(&[(10, 2.0), (11, 1.0)]);
        let b = set(&[(10, 1.0), (12, 3.0)]);
        // min: 1 (10); max: 2 + 1 + 3.
        assert!(close(
            similarity(SimilarityMetric::Jaccard, &a, &b),
            1.0 / 6.0
        ));
        // shared 1 over min(3, 4).
        assert!(close(
            similarity(SimilarityMetric::Overlap, &a, &b),
            1.0 / 3.0
        ));
        // dot 2 over √5·√10.
        assert!(close(
            similarity(SimilarityMetric::Cosine, &a, &b),
            2.0 / (5.0_f64.sqrt() * 10.0_f64.sqrt())
        ));
    }

    #[test]
    fn an_empty_set_is_like_nothing() {
        let a = set(&[(10, 1.0)]);
        for metric in [
            SimilarityMetric::Jaccard,
            SimilarityMetric::Overlap,
            SimilarityMetric::Cosine,
        ] {
            assert_eq!(similarity(metric, &a, &BTreeMap::new()), 0.0);
            assert_eq!(similarity(metric, &BTreeMap::new(), &BTreeMap::new()), 0.0);
        }
    }

    #[test]
    fn node_similarity_keeps_the_best_per_node() {
        let rows =
            node_similarity(&graph(), &all(), SimilarityMetric::Jaccard, 1, 0.0, ok).unwrap();
        assert_eq!(rows.len(), 6);
        assert_eq!(rows[0], (1, 2, 2.0 / 3.0));
        assert_eq!(rows[1], (2, 1, 2.0 / 3.0));
        assert_eq!(rows[2], (3, 4, 1.0));
        assert_eq!(rows[3], (4, 3, 1.0));
        // 5 shares 2 with 3 and 4 (1/3 each) and 6 with nobody: ties by id.
        assert_eq!(rows[4].0, 5);
        assert_eq!(rows[4].1, 3);
        assert!(close(rows[4].2, 1.0 / 3.0));
        assert_eq!(rows[5].0, 6);
        assert_eq!(rows[5].1, 2);
    }

    #[test]
    fn node_similarity_cutoff_and_compared_set() {
        let rows =
            node_similarity(&graph(), &all(), SimilarityMetric::Jaccard, 10, 0.5, ok).unwrap();
        assert_eq!(
            rows,
            vec![
                (1, 2, 2.0 / 3.0),
                (2, 1, 2.0 / 3.0),
                (3, 4, 1.0),
                (4, 3, 1.0)
            ]
        );
        let only: BTreeSet<u64> = [1, 2, 6].into_iter().collect();
        let rows =
            node_similarity(&graph(), &only, SimilarityMetric::Overlap, 10, 0.0, ok).unwrap();
        assert_eq!(
            rows,
            vec![(1, 2, 1.0), (2, 1, 1.0), (2, 6, 1.0), (6, 2, 1.0)]
        );
    }

    #[test]
    fn node_similarity_stops_on_the_tick() {
        let mut ticks = 0;
        let stopped = node_similarity(&graph(), &all(), SimilarityMetric::Jaccard, 10, 0.0, || {
            ticks += 1;
            if ticks == 2 {
                Err("time is up")
            } else {
                Ok(())
            }
        });
        assert_eq!(stopped, Err("time is up"));
    }

    // ----- link prediction ---------------------------------------------

    #[test]
    fn link_scores_by_hand() {
        let g = graph();
        let score = |m, a, b| link_score(&g, m, a, b);
        assert_eq!(score(LinkMetric::CommonNeighbours, 1, 2), 2.0);
        assert!(close(
            score(LinkMetric::AdamicAdar, 1, 2),
            2.0 / 2.0_f64.ln()
        ));
        assert!(close(score(LinkMetric::ResourceAllocation, 1, 2), 1.0));
        assert_eq!(score(LinkMetric::PreferentialAttachment, 1, 2), 6.0);
        assert_eq!(score(LinkMetric::TotalNeighbours, 1, 2), 3.0);
        // 3 and 5 share 2, whose degree is 3.
        assert_eq!(score(LinkMetric::CommonNeighbours, 3, 5), 1.0);
        assert!(close(
            score(LinkMetric::AdamicAdar, 3, 5),
            1.0 / 3.0_f64.ln()
        ));
        assert!(close(
            score(LinkMetric::ResourceAllocation, 3, 5),
            1.0 / 3.0
        ));
        assert_eq!(score(LinkMetric::PreferentialAttachment, 3, 5), 4.0);
        assert_eq!(score(LinkMetric::TotalNeighbours, 3, 5), 3.0);
        // Linked, nothing shared; unknown nodes score 0.
        assert_eq!(score(LinkMetric::CommonNeighbours, 1, 3), 0.0);
        assert_eq!(score(LinkMetric::TotalNeighbours, 1, 3), 4.0);
        assert_eq!(score(LinkMetric::PreferentialAttachment, 1, 99), 0.0);
    }

    #[test]
    fn a_common_neighbour_of_degree_one_adds_nothing_to_adamic_adar() {
        // Directed: 1 -> 3, 2 -> 3; 3 has no out-neighbour.
        let mut g: Neighbours = BTreeMap::new();
        g.entry(1).or_default().insert(3, 1.0);
        g.entry(2).or_default().insert(3, 1.0);
        assert_eq!(link_score(&g, LinkMetric::CommonNeighbours, 1, 2), 1.0);
        assert_eq!(link_score(&g, LinkMetric::AdamicAdar, 1, 2), 0.0);
        assert_eq!(link_score(&g, LinkMetric::ResourceAllocation, 1, 2), 0.0);
    }

    #[test]
    fn link_candidates_rank_unlinked_pairs() {
        let g = graph();
        let linked = |a: u64, b: u64| g.get(&a).is_some_and(|n| n.contains_key(&b));
        let rows = link_candidates(
            &g,
            &all(),
            LinkMetric::CommonNeighbours,
            10,
            0.0,
            linked,
            ok,
        )
        .unwrap();
        // 1-2 share {3, 4}; 3-4 share {1, 2}; 3-5, 4-5, 2-6 share one.
        assert_eq!(
            rows,
            vec![
                (1, 2, 2.0),
                (3, 4, 2.0),
                (2, 6, 1.0),
                (3, 5, 1.0),
                (4, 5, 1.0)
            ]
        );
        let top = link_candidates(&g, &all(), LinkMetric::AdamicAdar, 2, 0.0, linked, ok).unwrap();
        assert_eq!(top.len(), 2);
        assert_eq!((top[0].0, top[0].1), (1, 2));
        assert_eq!((top[1].0, top[1].1), (3, 4));
    }
}
