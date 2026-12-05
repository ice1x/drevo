//! FastRP: structural node embeddings by fast random projection (Chen et al.,
//! "Fast and Accurate Network Embeddings via Very Sparse Random Projection",
//! 2019).
//!
//! Every node starts with a very sparse random vector: each of its `dimension`
//! entries is `+1` or `-1` with probability 1/6 each and `0` otherwise, drawn
//! from a generator seeded by the node id and the run's seed, so the same seed
//! gives the same vectors whatever order the nodes are read in. The vector is
//! scaled by the node's degree to the power `normalization_strength`, and
//! numeric features, when given, are mixed in: each feature has its own sparse
//! random vector, added in proportion to the node's value.
//!
//! Each iteration then replaces every node's vector with the weighted mean of
//! its neighbours' vectors from the previous iteration (the first iteration
//! averages the random vectors) and scales the result to unit length. The
//! embedding is the sum of the iterations' vectors, each times its
//! `iteration_weights` entry, plus `node_self_influence` times the node's own
//! random vector (at unit length).
//!
//! Two nodes whose neighbourhoods overlap two or three hops out average many of
//! the same random vectors, so their embeddings point the same way. The cost is
//! linear in the number of relationships per iteration, and the memory is three
//! `nodes × dimension` tables of `f64` (the random vectors, the previous
//! iteration and the sum).

use std::collections::BTreeMap;

/// The settings of one FastRP run.
#[derive(Debug, Clone, PartialEq)]
pub struct FastRpConfig {
    /// The length of every embedding.
    pub dimension: usize,
    /// The weight of each iteration's vectors in the sum; one iteration per
    /// entry.
    pub iteration_weights: Vec<f64>,
    /// The power of a node's degree its random vector is scaled by: below `0`
    /// gives high-degree nodes less pull on their neighbours.
    pub normalization_strength: f64,
    /// The weight of a node's own random vector in its embedding.
    pub node_self_influence: f64,
    /// The seed of the random vectors.
    pub seed: u64,
}

impl Default for FastRpConfig {
    fn default() -> Self {
        Self {
            dimension: 128,
            iteration_weights: vec![0.0, 1.0, 1.0],
            normalization_strength: 0.0,
            node_self_influence: 0.0,
            seed: 42,
        }
    }
}

/// The embedding of every node in `nodes`, in ascending node order.
///
/// `neighbours` maps a node to the nodes it averages from, with the weight of
/// each; a neighbour outside `nodes` is ignored. `features` maps a node to its
/// numeric features, all of one length (a missing node has all zeros). `tick`
/// runs once per node per iteration and stops the run on an error.
///
/// # Errors
///
/// What `tick` returned.
pub fn fastrp<E>(
    neighbours: &BTreeMap<u64, BTreeMap<u64, f64>>,
    nodes: &[u64],
    features: &BTreeMap<u64, Vec<f64>>,
    config: &FastRpConfig,
    mut tick: impl FnMut() -> Result<(), E>,
) -> Result<Vec<(u64, Vec<f64>)>, E> {
    let mut ids: Vec<u64> = nodes.to_vec();
    ids.sort_unstable();
    ids.dedup();
    let index: BTreeMap<u64, usize> = ids.iter().enumerate().map(|(i, &n)| (n, i)).collect();
    // Each node's neighbours as (index, weight), in ascending node order so
    // the sums always run the same way.
    let adjacency: Vec<Vec<(usize, f64)>> = ids
        .iter()
        .map(|n| {
            neighbours.get(n).map_or_else(Vec::new, |row| {
                row.iter()
                    .filter_map(|(m, &w)| index.get(m).map(|&j| (j, w.max(0.0))))
                    .filter(|&(_, w)| w > 0.0)
                    .collect()
            })
        })
        .collect();
    let dimension = config.dimension;
    let feature_vectors: Vec<Vec<f64>> = (0..features.values().map(Vec::len).max().unwrap_or(0))
        .map(|j| sparse_vector(config.seed, FEATURE_STREAM ^ j as u64, dimension))
        .collect();
    let random: Vec<Vec<f64>> = ids
        .iter()
        .zip(&adjacency)
        .map(|(&n, row)| {
            let mut v = sparse_vector(config.seed, n, dimension);
            if let Some(values) = features.get(&n) {
                for (x, r) in values.iter().zip(&feature_vectors) {
                    add_scaled(&mut v, r, *x);
                }
            }
            let degree: f64 = row.iter().map(|(_, w)| w).sum();
            if degree > 0.0 && config.normalization_strength != 0.0 {
                let scale = degree.powf(config.normalization_strength);
                v.iter_mut().for_each(|x| *x *= scale);
            }
            v
        })
        .collect();
    let mut out: Vec<Vec<f64>> = random
        .iter()
        .map(|v| {
            let mut own = v.clone();
            unit(&mut own);
            own.iter_mut()
                .for_each(|x| *x *= config.node_self_influence);
            own
        })
        .collect();
    let mut previous = random;
    for &weight in &config.iteration_weights {
        let mut current = Vec::with_capacity(ids.len());
        for row in &adjacency {
            tick()?;
            let mut v = vec![0.0; dimension];
            for &(j, w) in row {
                add_scaled(&mut v, &previous[j], w);
            }
            unit(&mut v);
            current.push(v);
        }
        for (sum, v) in out.iter_mut().zip(&current) {
            add_scaled(sum, v, weight);
        }
        previous = current;
    }
    Ok(ids.into_iter().zip(out).collect())
}

/// Mixed into a feature's seed so its random vector differs from a node's.
const FEATURE_STREAM: u64 = 0x6665_6174_7572_6500;

/// A very sparse random vector: each entry `+1` or `-1` with probability 1/6
/// each, `0` otherwise, from a generator seeded by `seed` and `stream`.
fn sparse_vector(seed: u64, stream: u64, dimension: usize) -> Vec<f64> {
    let mut state = seed ^ stream.wrapping_mul(0x9e37_79b9_7f4a_7c15);
    (0..dimension)
        .map(|_| {
            // SplitMix64.
            state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = state;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^= z >> 31;
            match z % 6 {
                0 => 1.0,
                1 => -1.0,
                _ => 0.0,
            }
        })
        .collect()
}

fn add_scaled(sum: &mut [f64], v: &[f64], scale: f64) {
    if scale == 0.0 {
        return;
    }
    for (s, x) in sum.iter_mut().zip(v) {
        *s += x * scale;
    }
}

/// Scales `v` to unit length; a zero vector stays zero.
fn unit(v: &mut [f64]) {
    let norm = v.iter().map(|x| x * x).sum::<f64>().sqrt();
    if norm > 0.0 {
        v.iter_mut().for_each(|x| *x /= norm);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type Graph = BTreeMap<u64, BTreeMap<u64, f64>>;

    fn undirected(edges: &[(u64, u64)]) -> Graph {
        let mut g = Graph::new();
        for &(a, b) in edges {
            g.entry(a).or_default().insert(b, 1.0);
            g.entry(b).or_default().insert(a, 1.0);
        }
        g
    }

    fn run(g: &Graph, nodes: &[u64], config: &FastRpConfig) -> BTreeMap<u64, Vec<f64>> {
        fastrp::<()>(g, nodes, &BTreeMap::new(), config, || Ok(()))
            .unwrap()
            .into_iter()
            .collect()
    }

    fn cosine(a: &[f64], b: &[f64]) -> f64 {
        let dot: f64 = a.iter().zip(b).map(|(x, y)| x * y).sum();
        let na: f64 = a.iter().map(|x| x * x).sum::<f64>().sqrt();
        let nb: f64 = b.iter().map(|x| x * x).sum::<f64>().sqrt();
        dot / (na * nb)
    }

    fn close(a: &[f64], b: &[f64]) -> bool {
        a.len() == b.len() && a.iter().zip(b).all(|(x, y)| (x - y).abs() < 1e-12)
    }

    fn config(dimension: usize, weights: &[f64]) -> FastRpConfig {
        FastRpConfig {
            dimension,
            iteration_weights: weights.to_vec(),
            ..FastRpConfig::default()
        }
    }

    #[test]
    fn every_node_gets_a_vector_of_the_dimension_in_node_order() {
        let g = undirected(&[(1, 2), (2, 3)]);
        let out = fastrp::<()>(
            &g,
            &[3, 1, 2],
            &BTreeMap::new(),
            &config(16, &[1.0]),
            || Ok(()),
        )
        .unwrap();
        assert_eq!(out.iter().map(|(n, _)| *n).collect::<Vec<_>>(), [1, 2, 3]);
        assert!(out.iter().all(|(_, v)| v.len() == 16));
    }

    #[test]
    fn the_same_seed_gives_the_same_vectors_and_another_seed_others() {
        let g = undirected(&[(1, 2), (2, 3), (3, 1), (3, 4)]);
        let nodes = [1, 2, 3, 4];
        let a = run(&g, &nodes, &config(32, &[0.0, 1.0, 1.0]));
        let b = run(&g, &nodes, &config(32, &[0.0, 1.0, 1.0]));
        assert_eq!(a, b);
        let other = FastRpConfig {
            seed: 7,
            ..config(32, &[0.0, 1.0, 1.0])
        };
        assert_ne!(a, run(&g, &nodes, &other));
    }

    #[test]
    fn a_node_vector_does_not_depend_on_the_order_of_the_nodes() {
        let g = undirected(&[(1, 2), (2, 3), (3, 4)]);
        let a = run(&g, &[1, 2, 3, 4], &config(24, &[1.0, 1.0]));
        let b = run(&g, &[4, 3, 2, 1], &config(24, &[1.0, 1.0]));
        assert_eq!(a, b);
    }

    #[test]
    fn one_iteration_is_the_unit_mean_of_the_neighbours_random_vectors() {
        // In a pair, a node's first iteration is its partner's random vector
        // at unit length, and the second is its own. So the second iteration
        // of one node equals the first iteration of the other.
        let g = undirected(&[(1, 2)]);
        let first = run(&g, &[1, 2], &config(64, &[1.0]));
        let second = run(&g, &[1, 2], &config(64, &[0.0, 1.0]));
        assert!(close(&second[&1], &first[&2]));
        assert!(close(&second[&2], &first[&1]));
        let norm: f64 = first[&1].iter().map(|x| x * x).sum::<f64>().sqrt();
        assert!((norm - 1.0).abs() < 1e-12, "unit length, got {norm}");
    }

    #[test]
    fn self_influence_adds_the_node_own_random_vector() {
        // With only self influence, a node's embedding is its own random vector
        // at unit length: in a pair, the second iteration of the same node.
        let g = undirected(&[(1, 2)]);
        let own = FastRpConfig {
            node_self_influence: 1.0,
            ..config(64, &[0.0])
        };
        let own = run(&g, &[1, 2], &own);
        let second = run(&g, &[1, 2], &config(64, &[0.0, 1.0]));
        assert!(close(&own[&1], &second[&1]));
    }

    #[test]
    fn a_node_without_neighbours_has_a_zero_vector_unless_it_counts_itself() {
        let g = undirected(&[(1, 2)]);
        let out = run(&g, &[1, 2, 3], &config(16, &[1.0, 1.0]));
        assert!(out[&3].iter().all(|x| *x == 0.0));
        let own = FastRpConfig {
            node_self_influence: 1.0,
            ..config(16, &[1.0, 1.0])
        };
        assert!(run(&g, &[1, 2, 3], &own)[&3].iter().any(|x| *x != 0.0));
    }

    #[test]
    fn a_neighbour_outside_the_nodes_is_ignored() {
        let g = undirected(&[(1, 2), (2, 3)]);
        let only = run(&g, &[1, 2], &config(16, &[1.0]));
        let pair = run(&undirected(&[(1, 2)]), &[1, 2], &config(16, &[1.0]));
        assert_eq!(only, pair);
    }

    #[test]
    fn heavier_neighbours_pull_harder() {
        // Node 1 averages 2 and 3; weighting 2 heavily turns it towards 2's
        // random vector, which is node 4's first iteration (4's only
        // neighbour is 2).
        let mut g = undirected(&[(1, 2), (1, 3), (4, 2)]);
        let even = run(&g, &[1, 2, 3, 4], &config(64, &[1.0]));
        g.get_mut(&1).unwrap().insert(2, 10.0);
        let heavy = run(&g, &[1, 2, 3, 4], &config(64, &[1.0]));
        assert!(cosine(&heavy[&1], &heavy[&4]) > cosine(&even[&1], &even[&4]));
    }

    #[test]
    fn features_change_the_vectors_of_the_neighbours() {
        let g = undirected(&[(1, 2)]);
        let nodes = [1, 2];
        let plain = run(&g, &nodes, &config(32, &[1.0]));
        let zero = BTreeMap::from([(2, vec![0.0])]);
        let with_zero = fastrp::<()>(&g, &nodes, &zero, &config(32, &[1.0]), || Ok(()))
            .unwrap()
            .into_iter()
            .collect::<BTreeMap<_, _>>();
        assert_eq!(plain, with_zero);
        let big = BTreeMap::from([(2, vec![5.0])]);
        let with_big = fastrp::<()>(&g, &nodes, &big, &config(32, &[1.0]), || Ok(()))
            .unwrap()
            .into_iter()
            .collect::<BTreeMap<_, _>>();
        assert!(!close(&plain[&1], &with_big[&1]));
        assert!(
            close(&plain[&2], &with_big[&2]),
            "node 2 averages node 1 only"
        );
    }

    #[test]
    fn negative_normalization_strength_damps_a_hub() {
        // Node 1 neighbours a hub (2, degree 5) and node 3 (degree 1). With
        // strength -1 the hub's random vector is scaled down, so node 1's
        // first iteration turns towards the one it has when 3 is its only
        // neighbour.
        let g = undirected(&[(1, 2), (1, 3), (2, 10), (2, 11), (2, 12), (2, 13)]);
        let nodes = [1, 2, 3, 10, 11, 12, 13];
        let alone = run(&undirected(&[(1, 3)]), &[1, 3], &config(128, &[1.0]));
        let towards_three = |strength: f64| {
            let c = FastRpConfig {
                normalization_strength: strength,
                ..config(128, &[1.0])
            };
            cosine(&run(&g, &nodes, &c)[&1], &alone[&1])
        };
        assert!(towards_three(-1.0) > towards_three(0.0));
    }

    #[test]
    fn nodes_of_one_block_end_up_nearer_each_other_than_other_blocks() {
        // A planted partition: three blocks of 30 nodes, an edge inside a
        // block with probability 0.3 and across blocks with 0.01.
        let mut state = 0x0907_u64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 11) as f64 / (1u64 << 53) as f64
        };
        let block = |n: u64| n / 30;
        let mut edges = Vec::new();
        for a in 0..90u64 {
            for b in a + 1..90 {
                let p = if block(a) == block(b) { 0.3 } else { 0.01 };
                if next() < p {
                    edges.push((a, b));
                }
            }
        }
        let g = undirected(&edges);
        let nodes: Vec<u64> = (0..90).collect();
        let out = run(&g, &nodes, &FastRpConfig::default());
        let (mut inside, mut across) = (Vec::new(), Vec::new());
        for a in 0..90u64 {
            for b in a + 1..90 {
                let c = cosine(&out[&a], &out[&b]);
                if block(a) == block(b) {
                    inside.push(c);
                } else {
                    across.push(c);
                }
            }
        }
        let mean = |v: &[f64]| v.iter().sum::<f64>() / v.len() as f64;
        let (inside, across) = (mean(&inside), mean(&across));
        assert!(
            inside > 0.7 && across.abs() < 0.2,
            "inside {inside:.3}, across {across:.3}"
        );
    }

    #[test]
    fn the_tick_stops_the_run() {
        let g = undirected(&[(1, 2), (2, 3)]);
        let mut ticks = 0;
        let out = fastrp(
            &g,
            &[1, 2, 3],
            &BTreeMap::new(),
            &config(8, &[1.0, 1.0]),
            || {
                ticks += 1;
                if ticks == 4 {
                    Err("stopped")
                } else {
                    Ok(())
                }
            },
        );
        assert_eq!(out, Err("stopped"));
    }
}
