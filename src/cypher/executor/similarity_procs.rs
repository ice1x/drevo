//! `drevo.similarity.neighbours`, `drevo.linkprediction.score` and
//! `drevo.linkprediction.top`: node similarity and link prediction over the
//! relationships a config names ([`crate::algorithms::similarity`]).
//!
//! The neighbours are read from the graph as the signed-in user sees it: a
//! node or a relationship type the user may not traverse is not there, and a
//! weight property the user may not read weighs `1`.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use super::{
    deadline, memory_refusal, node_labels_from_storage, CallClause, ExecResultT, Executor,
    NodeValue, Rows, Value,
};
use crate::algorithms::{
    link_candidates, link_score, node_similarity, LinkMetric, Neighbours, SimilarityMetric,
};
use crate::cypher::entity_resolution::config::node_id;
use crate::cypher::provenance::describe;

/// `drevo.similarity.neighbours([config])`.
pub(super) const NEIGHBOURS: &str = "drevo.similarity.neighbours";
/// `drevo.linkprediction.score(a, b[, config])`.
pub(super) const SCORE: &str = "drevo.linkprediction.score";
/// `drevo.linkprediction.top([config])`.
pub(super) const TOP: &str = "drevo.linkprediction.top";

const NEIGHBOURS_KEYS: &str =
    "metric, topK, similarityCutoff, labels, relationshipTypes, direction, weightProperty";
const SCORE_KEYS: &str = "metric, relationshipTypes, direction";
const TOP_KEYS: &str =
    "metric, labels, relationshipTypes, direction, limit, scoreCutoff, exclude, includeLinked";

const SIMILARITY_METRICS: &str = "'jaccard', 'overlap' or 'cosine'";
const LINK_METRICS: &str = "'commonNeighbours', 'adamicAdar', 'resourceAllocation', \
     'preferentialAttachment' or 'totalNeighbours'";

/// Which way a relationship makes its end a neighbour.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Way {
    /// The node it points to is a neighbour of the node it starts at.
    Outgoing,
    /// The node it starts at is a neighbour of the node it points to.
    Incoming,
    /// Both.
    Both,
}

/// The relationships counted and how.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Projection {
    /// The relationship types counted; `None` counts every type.
    pub(super) types: Option<Vec<String>>,
    pub(super) way: Way,
    /// The relationship property holding a weight; `None` weighs each `1`.
    pub(super) weight: Option<String>,
}

/// The parsed config of `drevo.similarity.neighbours`.
#[derive(Debug, Clone, PartialEq)]
struct NeighboursConfig {
    metric: SimilarityMetric,
    top_k: usize,
    cutoff: f64,
    labels: Option<Vec<String>>,
    projection: Projection,
}

/// The parsed config of `drevo.linkprediction.score` and `.top`.
#[derive(Debug, Clone, PartialEq)]
struct LinkConfig {
    metric: LinkMetric,
    labels: Option<Vec<String>>,
    projection: Projection,
    limit: usize,
    cutoff: f64,
    exclude: Vec<String>,
    include_linked: bool,
}

/// The entries of a config map; none for `null`.
pub(super) fn entries(config: &Value) -> Result<Vec<(&str, &Value)>, String> {
    match config {
        Value::Null => Ok(Vec::new()),
        Value::Map(map) => Ok(map
            .iter()
            .filter(|(_, v)| !matches!(v, Value::Null))
            .map(|(k, v)| (k.as_str(), v))
            .collect()),
        other => Err(format!("the config must be a map, got {}", describe(other))),
    }
}

pub(super) fn strings(key: &str, v: &Value) -> Result<Vec<String>, String> {
    let bad = || format!("{key} must be a list of strings, got {}", describe(v));
    match v {
        Value::List(items) => items
            .iter()
            .map(|i| match i {
                Value::String(s) => Ok(s.clone()),
                _ => Err(bad()),
            })
            .collect(),
        _ => Err(bad()),
    }
}

pub(super) fn positive(key: &str, v: &Value) -> Result<usize, String> {
    match v {
        Value::Integer(n) if *n >= 1 => Ok(usize::try_from(*n).unwrap_or(usize::MAX)),
        other => Err(format!(
            "{key} must be an integer ≥ 1, got {}",
            describe(other)
        )),
    }
}

pub(super) fn number(key: &str, v: &Value) -> Result<f64, String> {
    v.as_number()
        .filter(|f| f.is_finite())
        .ok_or_else(|| format!("{key} must be a number, got {}", describe(v)))
}

pub(super) fn way(v: &Value) -> Result<Way, String> {
    match v {
        Value::String(s) if s == "outgoing" => Ok(Way::Outgoing),
        Value::String(s) if s == "incoming" => Ok(Way::Incoming),
        Value::String(s) if s == "both" => Ok(Way::Both),
        other => Err(format!(
            "direction must be 'outgoing', 'incoming' or 'both', got {}",
            describe(other)
        )),
    }
}

impl NeighboursConfig {
    fn from_value(config: &Value) -> Result<Self, String> {
        let mut out = Self {
            metric: SimilarityMetric::Jaccard,
            top_k: 10,
            cutoff: 0.0,
            labels: None,
            projection: Projection {
                types: None,
                way: Way::Outgoing,
                weight: None,
            },
        };
        for (key, v) in entries(config)? {
            match key {
                "metric" => {
                    out.metric = match v {
                        Value::String(s) => SimilarityMetric::parse(s),
                        _ => None,
                    }
                    .ok_or_else(|| {
                        format!("metric must be {SIMILARITY_METRICS}, got {}", describe(v))
                    })?;
                }
                "topK" => out.top_k = positive(key, v)?,
                "similarityCutoff" => out.cutoff = number(key, v)?,
                "labels" => out.labels = Some(strings(key, v)?),
                "relationshipTypes" => out.projection.types = Some(strings(key, v)?),
                "direction" => out.projection.way = way(v)?,
                "weightProperty" => match v {
                    Value::String(s) => out.projection.weight = Some(s.clone()),
                    other => {
                        return Err(format!(
                            "weightProperty must be a string, got {}",
                            describe(other)
                        ))
                    }
                },
                other => {
                    return Err(format!(
                        "unknown config key `{other}`; expected {NEIGHBOURS_KEYS}"
                    ))
                }
            }
        }
        Ok(out)
    }
}

impl LinkConfig {
    fn from_value(config: &Value, keys: &str) -> Result<Self, String> {
        let mut out = Self {
            metric: LinkMetric::AdamicAdar,
            labels: None,
            projection: Projection {
                types: None,
                way: Way::Both,
                weight: None,
            },
            limit: 100,
            cutoff: 0.0,
            exclude: Vec::new(),
            include_linked: false,
        };
        for (key, v) in entries(config)? {
            if !keys.split(", ").any(|k| k == key) {
                return Err(format!("unknown config key `{key}`; expected {keys}"));
            }
            match key {
                "metric" => {
                    out.metric = match v {
                        Value::String(s) => LinkMetric::parse(s),
                        _ => None,
                    }
                    .ok_or_else(|| format!("metric must be {LINK_METRICS}, got {}", describe(v)))?;
                }
                "labels" => out.labels = Some(strings(key, v)?),
                "relationshipTypes" => out.projection.types = Some(strings(key, v)?),
                "direction" => out.projection.way = way(v)?,
                "limit" => out.limit = positive(key, v)?,
                "scoreCutoff" => out.cutoff = number(key, v)?,
                "exclude" => out.exclude = strings(key, v)?,
                "includeLinked" => match v {
                    Value::Bool(b) => out.include_linked = *b,
                    other => {
                        return Err(format!(
                            "includeLinked must be a boolean, got {}",
                            describe(other)
                        ))
                    }
                },
                _ => unreachable!("every key of {keys} is matched"),
            }
        }
        Ok(out)
    }
}

/// Whether a node with `labels` is one of the nodes a `labels` filter keeps.
fn admitted(filter: Option<&[String]>, labels: &[String]) -> bool {
    filter.is_none_or(|wanted| labels.iter().any(|l| wanted.contains(l)))
}

impl Executor<'_> {
    /// Whether the node `id` exists and the signed-in user may see it,
    /// remembered in `seen`.
    pub(super) fn similarity_visible(
        &self,
        id: u64,
        seen: &mut HashMap<u64, Option<Arc<NodeValue>>>,
    ) -> ExecResultT<Option<Arc<NodeValue>>> {
        if let Some(found) = seen.get(&id) {
            return Ok(found.clone());
        }
        let found = match self.engine().get_node(id)? {
            Some(node) => self.seen_node(&node),
            None => None,
        };
        seen.insert(id, found.clone());
        Ok(found)
    }

    /// The neighbours of every node under `projection`, as the signed-in
    /// user sees the graph.
    pub(super) fn similarity_neighbours(
        &self,
        projection: &Projection,
        seen: &mut HashMap<u64, Option<Arc<NodeValue>>>,
    ) -> ExecResultT<Neighbours> {
        let mut out: Neighbours = BTreeMap::new();
        for edge in self.engine().all_edges()? {
            deadline::tick()?;
            if edge.from_id == edge.to_id {
                continue;
            }
            if let Some(types) = &projection.types {
                if !types.contains(&edge.kind) {
                    continue;
                }
            }
            if !self.edge_traversable(&edge)
                || self.similarity_visible(edge.from_id, seen)?.is_none()
                || self.similarity_visible(edge.to_id, seen)?.is_none()
            {
                continue;
            }
            let weight = match &projection.weight {
                None => 1.0,
                Some(property) => self
                    .seen_edge(&edge)
                    .properties
                    .get(property)
                    .and_then(Value::as_number)
                    .unwrap_or(1.0),
            };
            let mut link = |from: u64, to: u64| {
                let w = out.entry(from).or_default().entry(to).or_insert(weight);
                *w = w.max(weight);
            };
            match projection.way {
                Way::Outgoing => link(edge.from_id, edge.to_id),
                Way::Incoming => link(edge.to_id, edge.from_id),
                Way::Both => {
                    link(edge.from_id, edge.to_id);
                    link(edge.to_id, edge.from_id);
                }
            }
        }
        Ok(out)
    }

    /// The visible nodes that carry one of `labels` (every visible node for
    /// `None`).
    pub(super) fn similarity_nodes(
        &self,
        labels: Option<&[String]>,
        seen: &mut HashMap<u64, Option<Arc<NodeValue>>>,
    ) -> ExecResultT<BTreeSet<u64>> {
        let mut out = BTreeSet::new();
        for node in self.engine().all_nodes()? {
            deadline::tick()?;
            if !admitted(labels, &node_labels_from_storage(&node)) {
                continue;
            }
            if self.similarity_visible(node.id, seen)?.is_some() {
                out.insert(node.id);
            }
        }
        Ok(out)
    }

    /// `(node1, node2, score)` rows for `pairs`.
    fn similarity_rows(
        &self,
        pairs: Vec<(u64, u64, f64)>,
        seen: &mut HashMap<u64, Option<Arc<NodeValue>>>,
    ) -> ExecResultT<Rows> {
        let mut rows = Vec::with_capacity(pairs.len());
        for (a, b, score) in pairs {
            let (Some(a), Some(b)) = (
                self.similarity_visible(a, seen)?,
                self.similarity_visible(b, seen)?,
            ) else {
                continue;
            };
            rows.push(vec![Value::Node(a), Value::Node(b), Value::Float(score)]);
        }
        Ok(rows)
    }

    /// `CALL drevo.similarity.neighbours([config]) YIELD node1, node2,
    /// similarity` - once per input row.
    pub(super) fn run_similarity_neighbours(
        &mut self,
        c: &CallClause,
        columns: &[&str],
    ) -> ExecResultT<()> {
        self.run_per_row(c, columns, &mut |exec, row| {
            let config = match c.args.first() {
                Some(arg) => exec.eval(arg, row)?,
                None => Value::Null,
            };
            let config = NeighboursConfig::from_value(&config)
                .map_err(|m| memory_refusal(NEIGHBOURS, m, c.span))?;
            let mut seen = HashMap::new();
            let neighbours = exec.similarity_neighbours(&config.projection, &mut seen)?;
            let compared = exec.similarity_nodes(config.labels.as_deref(), &mut seen)?;
            let pairs = node_similarity(
                &neighbours,
                &compared,
                config.metric,
                config.top_k,
                config.cutoff,
                deadline::tick,
            )?;
            exec.similarity_rows(pairs, &mut seen)
        })
    }

    /// `CALL drevo.linkprediction.score(a, b[, config]) YIELD score` - once
    /// per input row.
    pub(super) fn run_link_score(&mut self, c: &CallClause, columns: &[&str]) -> ExecResultT<()> {
        self.run_per_row(c, columns, &mut |exec, row| {
            let refuse = |m: String| memory_refusal(SCORE, m, c.span);
            let mut ids = [0u64; 2];
            for (i, what) in ["a", "b"].into_iter().enumerate() {
                let value = match c.args.get(i) {
                    Some(arg) => exec.eval(arg, row)?,
                    None => Value::Null,
                };
                ids[i] = node_id(what, &value).map_err(refuse)?;
            }
            let config = match c.args.get(2) {
                Some(arg) => exec.eval(arg, row)?,
                None => Value::Null,
            };
            let config = LinkConfig::from_value(&config, SCORE_KEYS).map_err(refuse)?;
            let mut seen = HashMap::new();
            for id in ids {
                if exec.similarity_visible(id, &mut seen)?.is_none() {
                    return Err(refuse(format!("no node with id {id}")));
                }
            }
            let neighbours = exec.similarity_neighbours(&config.projection, &mut seen)?;
            let score = link_score(&neighbours, config.metric, ids[0], ids[1]);
            Ok(vec![vec![Value::Float(score)]])
        })
    }

    /// The unordered pairs joined by a visible relationship of `types`.
    fn similarity_joined(
        &self,
        types: &[String],
        seen: &mut HashMap<u64, Option<Arc<NodeValue>>>,
    ) -> ExecResultT<HashSet<(u64, u64)>> {
        let mut out = HashSet::new();
        if types.is_empty() {
            return Ok(out);
        }
        for edge in self.engine().all_edges()? {
            deadline::tick()?;
            if !types.contains(&edge.kind)
                || !self.edge_traversable(&edge)
                || self.similarity_visible(edge.from_id, seen)?.is_none()
                || self.similarity_visible(edge.to_id, seen)?.is_none()
            {
                continue;
            }
            out.insert((edge.from_id.min(edge.to_id), edge.from_id.max(edge.to_id)));
        }
        Ok(out)
    }

    /// `CALL drevo.linkprediction.top([config]) YIELD node1, node2, score` -
    /// once per input row.
    pub(super) fn run_link_top(&mut self, c: &CallClause, columns: &[&str]) -> ExecResultT<()> {
        self.run_per_row(c, columns, &mut |exec, row| {
            let config = match c.args.first() {
                Some(arg) => exec.eval(arg, row)?,
                None => Value::Null,
            };
            let config = LinkConfig::from_value(&config, TOP_KEYS)
                .map_err(|m| memory_refusal(TOP, m, c.span))?;
            let mut seen = HashMap::new();
            let neighbours = exec.similarity_neighbours(&config.projection, &mut seen)?;
            let candidates = exec.similarity_nodes(config.labels.as_deref(), &mut seen)?;
            let excluded = exec.similarity_joined(&config.exclude, &mut seen)?;
            let linked = |a: u64, b: u64| {
                neighbours.get(&a).is_some_and(|n| n.contains_key(&b))
                    || neighbours.get(&b).is_some_and(|n| n.contains_key(&a))
            };
            let pairs = link_candidates(
                &neighbours,
                &candidates,
                config.metric,
                config.limit,
                config.cutoff,
                |a, b| excluded.contains(&(a, b)) || (!config.include_linked && linked(a, b)),
                deadline::tick,
            )?;
            exec.similarity_rows(pairs, &mut seen)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map(pairs: &[(&str, Value)]) -> Value {
        Value::Map(
            pairs
                .iter()
                .map(|(k, v)| ((*k).to_string(), v.clone()))
                .collect(),
        )
    }

    fn s(text: &str) -> Value {
        Value::String(text.to_string())
    }

    fn list(items: &[&str]) -> Value {
        Value::List(items.iter().map(|i| s(i)).collect())
    }

    #[test]
    fn the_neighbours_defaults_follow_gds() {
        let config = NeighboursConfig::from_value(&Value::Null).unwrap();
        assert_eq!(config.metric, SimilarityMetric::Jaccard);
        assert_eq!(config.top_k, 10);
        assert_eq!(config.cutoff, 0.0);
        assert_eq!(config.projection.way, Way::Outgoing);
        assert_eq!(config.projection.types, None);
        assert_eq!(config.projection.weight, None);
    }

    #[test]
    fn every_neighbours_key_is_read() {
        let config = NeighboursConfig::from_value(&map(&[
            ("metric", s("cosine")),
            ("topK", Value::Integer(3)),
            ("similarityCutoff", Value::Float(0.25)),
            ("labels", list(&["Word"])),
            ("relationshipTypes", list(&["MEANS"])),
            ("direction", s("both")),
            ("weightProperty", s("hours")),
        ]))
        .unwrap();
        assert_eq!(config.metric, SimilarityMetric::Cosine);
        assert_eq!(config.top_k, 3);
        assert_eq!(config.cutoff, 0.25);
        assert_eq!(config.labels, Some(vec!["Word".to_string()]));
        assert_eq!(config.projection.types, Some(vec!["MEANS".to_string()]));
        assert_eq!(config.projection.way, Way::Both);
        assert_eq!(config.projection.weight.as_deref(), Some("hours"));
    }

    #[test]
    fn the_link_defaults_and_keys() {
        let config = LinkConfig::from_value(&Value::Null, TOP_KEYS).unwrap();
        assert_eq!(config.metric, LinkMetric::AdamicAdar);
        assert_eq!(config.projection.way, Way::Both);
        assert_eq!(config.limit, 100);
        assert!(!config.include_linked);
        let config = LinkConfig::from_value(
            &map(&[
                ("metric", s("totalNeighbours")),
                ("limit", Value::Integer(5)),
                ("scoreCutoff", Value::Integer(1)),
                ("exclude", list(&["NOT_LINKED"])),
                ("includeLinked", Value::Bool(true)),
            ]),
            TOP_KEYS,
        )
        .unwrap();
        assert_eq!(config.metric, LinkMetric::TotalNeighbours);
        assert_eq!(config.limit, 5);
        assert_eq!(config.cutoff, 1.0);
        assert_eq!(config.exclude, vec!["NOT_LINKED".to_string()]);
        assert!(config.include_linked);
        // The score takes no keys of the stream.
        assert_eq!(
            LinkConfig::from_value(&map(&[("limit", Value::Integer(5))]), SCORE_KEYS),
            Err(format!("unknown config key `limit`; expected {SCORE_KEYS}"))
        );
    }

    #[test]
    fn errors_name_the_key() {
        for (config, expected) in [
            (
                map(&[("topK", Value::Integer(0))]),
                "topK must be an integer ≥ 1, got 0",
            ),
            (
                map(&[("similarityCutoff", s("high"))]),
                "similarityCutoff must be a number, got 'high'",
            ),
            (
                map(&[("labels", s("Word"))]),
                "labels must be a list of strings, got 'Word'",
            ),
            (
                map(&[("weightProperty", Value::Integer(1))]),
                "weightProperty must be a string, got 1",
            ),
            (s("x"), "the config must be a map, got 'x'"),
        ] {
            assert_eq!(
                NeighboursConfig::from_value(&config),
                Err(expected.to_string())
            );
        }
        assert_eq!(
            LinkConfig::from_value(&map(&[("includeLinked", s("yes"))]), TOP_KEYS),
            Err("includeLinked must be a boolean, got 'yes'".to_string())
        );
    }

    #[test]
    fn a_labels_filter_keeps_nodes_with_any_of_them() {
        let word = vec!["Word".to_string()];
        assert!(admitted(None, &word));
        assert!(admitted(
            Some(&["Concept".to_string(), "Word".to_string()]),
            &word
        ));
        assert!(!admitted(Some(&["Concept".to_string()]), &word));
    }
}
