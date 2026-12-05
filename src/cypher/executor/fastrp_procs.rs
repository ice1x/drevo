//! `drevo.embed.fastrp` and `drevo.embed.fastrp.write`: structural node
//! embeddings by fast random projection ([`crate::algorithms::fastrp`]),
//! streamed as `(node, embedding)` rows or written to a node property that
//! `drevo.vector.query` and a named vector index search.
//!
//! The graph is read as the signed-in user sees it, through the same
//! projection as `drevo.similarity.neighbours`: a node or a relationship type
//! the user may not traverse is not there, and a property the user may not
//! read is missing.

use std::collections::{BTreeMap, HashMap};

use super::similarity_procs::{entries, number, positive, strings, way, Projection, Way};
use super::{deadline, memory_refusal, Bindings, CallClause, ExecResultT, Executor, Rows, Value};
use crate::algorithms::{fastrp, FastRpConfig};
use crate::cypher::provenance::describe;

/// `drevo.embed.fastrp([config])`.
pub(super) const STREAM: &str = "drevo.embed.fastrp";
/// `drevo.embed.fastrp.write(config)`.
pub(super) const WRITE: &str = "drevo.embed.fastrp.write";

const STREAM_KEYS: &str = "dimension, iterationWeights, normalizationStrength, \
     nodeSelfInfluence, randomSeed, labels, relationshipTypes, direction, weightProperty, \
     featureProperties";
const WRITE_KEYS: &str = "dimension, iterationWeights, normalizationStrength, \
     nodeSelfInfluence, randomSeed, labels, relationshipTypes, direction, weightProperty, \
     featureProperties, writeProperty";

/// The largest `dimension`: a run holds three `nodes × dimension` tables.
const MAX_DIMENSION: usize = 4096;

/// The parsed config of a FastRP call.
#[derive(Debug, Clone, PartialEq)]
struct FastRpCall {
    fastrp: FastRpConfig,
    labels: Option<Vec<String>>,
    projection: Projection,
    features: Vec<String>,
    write_property: Option<String>,
}

impl FastRpCall {
    fn from_value(config: &Value, keys: &str) -> Result<Self, String> {
        let mut out = Self {
            fastrp: FastRpConfig::default(),
            labels: None,
            projection: Projection {
                types: None,
                way: Way::Both,
                weight: None,
            },
            features: Vec::new(),
            write_property: None,
        };
        for (key, v) in entries(config)? {
            if !keys.split(", ").any(|k| k == key) {
                return Err(format!("unknown config key `{key}`; expected {keys}"));
            }
            match key {
                "dimension" => {
                    out.fastrp.dimension = positive(key, v)
                        .ok()
                        .filter(|d| *d <= MAX_DIMENSION)
                        .ok_or_else(|| {
                            format!(
                                "dimension must be an integer from 1 to {MAX_DIMENSION}, got {}",
                                describe(v)
                            )
                        })?;
                }
                "iterationWeights" => out.fastrp.iteration_weights = weights(v)?,
                "normalizationStrength" => out.fastrp.normalization_strength = number(key, v)?,
                "nodeSelfInfluence" => out.fastrp.node_self_influence = number(key, v)?,
                "randomSeed" => match v {
                    // The seed's bits, so a negative seed is a seed too.
                    Value::Integer(n) => out.fastrp.seed = *n as u64,
                    other => {
                        return Err(format!(
                            "randomSeed must be an integer, got {}",
                            describe(other)
                        ))
                    }
                },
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
                "featureProperties" => out.features = strings(key, v)?,
                "writeProperty" => match v {
                    Value::String(s) if !s.is_empty() => out.write_property = Some(s.clone()),
                    other => {
                        return Err(format!(
                            "writeProperty must be a non-empty string, got {}",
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

fn weights(v: &Value) -> Result<Vec<f64>, String> {
    let bad = || {
        format!(
            "iterationWeights must be a non-empty list of numbers, got {}",
            describe(v)
        )
    };
    match v {
        Value::List(items) if !items.is_empty() => items
            .iter()
            .map(|i| i.as_number().filter(|f| f.is_finite()).ok_or_else(bad))
            .collect(),
        _ => Err(bad()),
    }
}

impl Executor<'_> {
    /// The FastRP embedding of every visible node the call's labels keep, in
    /// ascending node order.
    fn fastrp_embeddings(&self, call: &FastRpCall) -> Result<Vec<(u64, Vec<f64>)>, FastRpError> {
        let mut seen = HashMap::new();
        let neighbours = self.similarity_neighbours(&call.projection, &mut seen)?;
        let nodes: Vec<u64> = self
            .similarity_nodes(call.labels.as_deref(), &mut seen)?
            .into_iter()
            .collect();
        let mut features = BTreeMap::new();
        if !call.features.is_empty() {
            for &id in &nodes {
                let Some(node) = self.similarity_visible(id, &mut seen)? else {
                    continue;
                };
                let mut values = Vec::with_capacity(call.features.len());
                for property in &call.features {
                    values.push(match node.properties.get(property) {
                        None | Some(Value::Null) => 0.0,
                        Some(v) => v.as_number().filter(|f| f.is_finite()).ok_or_else(|| {
                            FastRpError::Config(format!(
                                "featureProperties: node {id} has {property} = {}, not a number",
                                describe(v)
                            ))
                        })?,
                    });
                }
                features.insert(id, values);
            }
        }
        Ok(fastrp(
            &neighbours,
            &nodes,
            &features,
            &call.fastrp,
            deadline::tick,
        )?)
    }

    /// `CALL drevo.embed.fastrp([config]) YIELD node, embedding` - once per
    /// input row.
    pub(super) fn run_fastrp_stream(
        &mut self,
        c: &CallClause,
        columns: &[&str],
    ) -> ExecResultT<()> {
        self.run_per_row(c, columns, &mut |exec, row| {
            let config = match c.args.first() {
                Some(arg) => exec.eval(arg, row)?,
                None => Value::Null,
            };
            let refuse = |m: String| memory_refusal(STREAM, m, c.span);
            let call = FastRpCall::from_value(&config, STREAM_KEYS).map_err(refuse)?;
            let embeddings = exec
                .fastrp_embeddings(&call)
                .map_err(|e| e.into_exec(STREAM, c))?;
            let mut seen = HashMap::new();
            let mut rows: Rows = Vec::with_capacity(embeddings.len());
            for (id, vector) in embeddings {
                if let Some(node) = exec.similarity_visible(id, &mut seen)? {
                    rows.push(vec![Value::Node(node), floats(vector)]);
                }
            }
            Ok(rows)
        })
    }

    /// `CALL drevo.embed.fastrp.write(config) YIELD nodesWritten, dimension,
    /// writeProperty` - once per input row.
    pub(super) fn run_fastrp_write(&mut self, c: &CallClause, columns: &[&str]) -> ExecResultT<()> {
        self.run_per_row_mut(c, columns, &mut |exec, row| {
            let config = match c.args.first() {
                Some(arg) => exec.eval(arg, row)?,
                None => Value::Null,
            };
            let refuse = |m: String| memory_refusal(WRITE, m, c.span);
            let call = FastRpCall::from_value(&config, WRITE_KEYS).map_err(refuse)?;
            let property = call.write_property.clone().ok_or_else(|| {
                refuse(
                    "writeProperty is required: the node property the vectors are written to"
                        .to_string(),
                )
            })?;
            let embeddings = exec
                .fastrp_embeddings(&call)
                .map_err(|e| e.into_exec(WRITE, c))?;
            let mut seen = HashMap::new();
            let mut written = 0i64;
            let var = "__drevo_fastrp_node";
            for (id, vector) in embeddings {
                deadline::tick()?;
                let Some(node) = exec.similarity_visible(id, &mut seen)? else {
                    continue;
                };
                let mut bindings = Bindings::new();
                exec.write_node_property(&node, &property, floats(vector), &mut bindings, var)?;
                exec.stats.properties_set += 1;
                written += 1;
            }
            Ok(vec![vec![
                Value::Integer(written),
                Value::Integer(i64::try_from(call.fastrp.dimension).unwrap_or(i64::MAX)),
                Value::String(property),
            ]])
        })
    }
}

fn floats(vector: Vec<f64>) -> Value {
    Value::List(vector.into_iter().map(Value::Float).collect())
}

/// Why a FastRP run stopped: a bad feature property or an executor error.
enum FastRpError {
    Config(String),
    Exec(super::ExecError),
}

impl From<super::ExecError> for FastRpError {
    fn from(e: super::ExecError) -> Self {
        Self::Exec(e)
    }
}

impl FastRpError {
    fn into_exec(self, name: &str, c: &CallClause) -> super::ExecError {
        match self {
            Self::Config(m) => memory_refusal(name, m, c.span),
            Self::Exec(e) => e,
        }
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

    fn list(items: &[Value]) -> Value {
        Value::List(items.to_vec())
    }

    #[test]
    fn the_defaults_follow_fastrp_and_project_both_ways() {
        let call = FastRpCall::from_value(&Value::Null, STREAM_KEYS).unwrap();
        assert_eq!(call.fastrp, FastRpConfig::default());
        assert_eq!(call.projection.way, Way::Both);
        assert_eq!(call.labels, None);
        assert!(call.features.is_empty());
        assert_eq!(call.write_property, None);
    }

    #[test]
    fn every_key_is_read() {
        let call = FastRpCall::from_value(
            &map(&[
                ("dimension", Value::Integer(8)),
                (
                    "iterationWeights",
                    list(&[Value::Integer(1), Value::Float(0.5)]),
                ),
                ("normalizationStrength", Value::Float(-0.5)),
                ("nodeSelfInfluence", Value::Integer(1)),
                ("randomSeed", Value::Integer(-1)),
                ("labels", list(&[Value::String("Ticket".into())])),
                (
                    "relationshipTypes",
                    list(&[Value::String("DEPENDS_ON".into())]),
                ),
                ("direction", Value::String("incoming".into())),
                ("weightProperty", Value::String("w".into())),
                ("featureProperties", list(&[Value::String("points".into())])),
                ("writeProperty", Value::String("v".into())),
            ]),
            WRITE_KEYS,
        )
        .unwrap();
        assert_eq!(
            call.fastrp,
            FastRpConfig {
                dimension: 8,
                iteration_weights: vec![1.0, 0.5],
                normalization_strength: -0.5,
                node_self_influence: 1.0,
                seed: u64::MAX,
            }
        );
        assert_eq!(call.labels, Some(vec!["Ticket".to_string()]));
        assert_eq!(call.projection.types, Some(vec!["DEPENDS_ON".to_string()]));
        assert_eq!(call.projection.way, Way::Incoming);
        assert_eq!(call.projection.weight, Some("w".to_string()));
        assert_eq!(call.features, vec!["points".to_string()]);
        assert_eq!(call.write_property, Some("v".to_string()));
    }

    #[test]
    fn a_dimension_over_the_cap_is_refused() {
        let err = FastRpCall::from_value(&map(&[("dimension", Value::Integer(4097))]), STREAM_KEYS)
            .unwrap_err();
        assert!(err.contains("from 1 to 4096"), "{err}");
        assert!(
            FastRpCall::from_value(&map(&[("dimension", Value::Integer(4096))]), STREAM_KEYS)
                .is_ok()
        );
    }

    #[test]
    fn write_property_is_a_key_of_the_write_only() {
        let config = map(&[("writeProperty", Value::String("v".into()))]);
        let err = FastRpCall::from_value(&config, STREAM_KEYS).unwrap_err();
        assert!(
            err.starts_with("unknown config key `writeProperty`"),
            "{err}"
        );
        assert!(FastRpCall::from_value(&config, WRITE_KEYS).is_ok());
    }

    #[test]
    fn iteration_weights_must_be_finite_numbers() {
        for bad in [
            list(&[]),
            list(&[Value::String("a".into())]),
            list(&[Value::Float(f64::NAN)]),
            Value::Float(1.0),
        ] {
            let err = FastRpCall::from_value(&map(&[("iterationWeights", bad)]), STREAM_KEYS)
                .unwrap_err();
            assert!(err.starts_with("iterationWeights must be"), "{err}");
        }
    }
}
