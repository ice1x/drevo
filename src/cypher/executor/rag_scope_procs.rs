//! `drevo.rag.fitScope` and the learned scope decider of `drevo.rag.context`
//! and `drevo.rag.retrieve` under `scope: 'auto', scopeDecider: 'learned'`.
//!
//! The decider is a logistic regression over the question's embedding
//! ([`crate::cypher::logistic`]): the probability that the question is
//! answered better from community summaries (global) than from the
//! neighbourhood of its best matches (local). It is fitted on questions a
//! reviewer labelled, given as a list or read from the `:ContextTrace` nodes
//! marked with `wrongScope`, and stored on one `:ScopeModel` node per
//! embedding model and dimension.

use std::sync::Arc;

use super::{
    deadline, memory_refusal, node_labels_from_storage, Bindings, CallClause, ExecResultT,
    Executor, NodeValue, Rows, Value,
};
use crate::cypher::lexer::Span;
use crate::cypher::logistic::{self, Linear};
use crate::cypher::provenance::describe;

/// `drevo.rag.fitScope(examples[, config])`.
pub(super) const FIT_SCOPE: &str = "drevo.rag.fitScope";

/// The label of the node holding a fitted scope decider.
const MODEL_LABEL: &str = "ScopeModel";

/// The keys of one example map.
const EXAMPLE_KEYS: &str = "query, scope";

/// The keys a `drevo.rag.fitScope` config accepts.
const FIT_SCOPE_KEYS: &str = "minExamples";

/// The questions of each scope a fit needs when the config names no number.
const DEFAULT_MIN_EXAMPLES: usize = 5;

fn int(n: usize) -> Value {
    Value::Integer(i64::try_from(n).unwrap_or(i64::MAX))
}

/// The smallest number of questions of each scope, from the config.
fn min_examples(config: &Value) -> Result<usize, String> {
    let mut min = DEFAULT_MIN_EXAMPLES;
    match config {
        Value::Null => {}
        Value::Map(map) => {
            for (key, v) in map {
                match key.as_str() {
                    "minExamples" => {
                        min = match v {
                            Value::Integer(n) if *n >= 1 => {
                                usize::try_from(*n).unwrap_or(usize::MAX)
                            }
                            other => {
                                return Err(format!(
                                    "minExamples must be an integer ≥ 1, got {}",
                                    describe(other)
                                ))
                            }
                        }
                    }
                    other => {
                        return Err(format!(
                            "unknown config key `{other}`; expected {FIT_SCOPE_KEYS}"
                        ))
                    }
                }
            }
        }
        other => return Err(format!("the config must be a map, got {}", describe(other))),
    }
    Ok(min)
}

/// The labelled questions of an `examples` list: each question and whether
/// it is answered from the global scope.
fn listed_examples(items: &[Value]) -> Result<Vec<(String, bool)>, String> {
    let mut out = Vec::with_capacity(items.len());
    for (i, item) in items.iter().enumerate() {
        let n = i + 1;
        let Value::Map(map) = item else {
            return Err(format!(
                "examples must be a list of maps or null, got {} as example {n}",
                describe(item)
            ));
        };
        if let Some(key) = map
            .keys()
            .find(|k| !matches!(k.as_str(), "query" | "scope"))
        {
            return Err(format!(
                "example {n} has an unknown key `{key}`; expected {EXAMPLE_KEYS}"
            ));
        }
        let query = match map.get("query") {
            Some(Value::String(q)) => q.clone(),
            Some(other) => {
                return Err(format!(
                    "example {n}: query must be a string, got {}",
                    describe(other)
                ))
            }
            None => {
                return Err(format!(
                    "example {n}: query must be a string, and it is missing"
                ))
            }
        };
        let global = match map.get("scope") {
            Some(Value::String(s)) if s == "global" => true,
            Some(Value::String(s)) if s == "local" => false,
            Some(other) => {
                return Err(format!(
                    "example {n}: scope must be 'local' or 'global', got {}",
                    describe(other)
                ))
            }
            None => {
                return Err(format!(
                    "example {n}: scope must be 'local' or 'global', and it is missing"
                ))
            }
        };
        out.push((query, global));
    }
    Ok(out)
}

/// The decider stored on `node`; `None` when its coefficients are not
/// `dimension` numbers or it has no intercept.
fn stored_model(node: &NodeValue, dimension: usize) -> Option<Linear> {
    let Some(Value::List(values)) = node.properties.get("coefficients") else {
        return None;
    };
    let coefficients: Vec<f64> = values.iter().map(Value::as_number).collect::<Option<_>>()?;
    if coefficients.len() != dimension {
        return None;
    }
    let intercept = node
        .properties
        .get("intercept")
        .and_then(Value::as_number)?;
    Some(Linear {
        intercept,
        coefficients,
    })
}

fn widen(vector: &[f32]) -> Vec<f64> {
    vector.iter().map(|v| f64::from(*v)).collect()
}

impl Executor<'_> {
    /// The model id of the server's embedder, when it names one.
    #[cfg(feature = "http")]
    fn rag_embedder_model(&self) -> Option<String> {
        self.native_embedder.and_then(|e| e.model())
    }

    /// Without the `http` feature there is no embedder.
    #[cfg(not(feature = "http"))]
    fn rag_embedder_model(&self) -> Option<String> {
        None
    }

    /// The `:ScopeModel` fitted for `embedder` (the embedding model id, if
    /// the embedder names one) and `dimension`; the lowest id when several
    /// are.
    fn rag_scope_model_node(
        &self,
        embedder: Option<&str>,
        dimension: usize,
    ) -> ExecResultT<Option<Arc<NodeValue>>> {
        let mut found: Option<Arc<NodeValue>> = None;
        for node in self.engine().all_nodes()? {
            deadline::tick()?;
            if !node_labels_from_storage(&node)
                .iter()
                .any(|l| l == MODEL_LABEL)
            {
                continue;
            }
            let Some(nv) = self.seen_node(&node) else {
                continue;
            };
            let same_embedder = match nv.properties.get("embedder") {
                Some(Value::String(e)) => Some(e.as_str()) == embedder,
                None | Some(Value::Null) => embedder.is_none(),
                Some(_) => false,
            };
            let same_dimension = matches!(
                nv.properties.get("dimension"),
                Some(Value::Integer(d)) if usize::try_from(*d).ok() == Some(dimension)
            );
            if same_embedder && same_dimension && found.as_ref().is_none_or(|f| nv.id < f.id) {
                found = Some(nv);
            }
        }
        Ok(found)
    }

    /// What the learned decider says of `query`: `Some(true)` for the global
    /// scope, `Some(false)` for the local one, `None` when it cannot say -
    /// there is no embedder, the question could not be embedded, or no model
    /// was fitted for this embedder and dimension - and the rules decide.
    pub(super) fn rag_learned_scope(
        &self,
        name: &str,
        query: &str,
        span: Span,
    ) -> ExecResultT<Option<bool>> {
        if self.native_embedder.is_none() {
            return Ok(None);
        }
        let Ok(vector) = self.hybrid_query_vector(name, query, span) else {
            return Ok(None);
        };
        let embedder = self.rag_embedder_model();
        let Some(node) = self.rag_scope_model_node(embedder.as_deref(), vector.len())? else {
            return Ok(None);
        };
        Ok(
            stored_model(&node, vector.len())
                .map(|model| model.probability(&widen(&vector)) >= 0.5),
        )
    }

    /// The questions a reviewer labelled through the context traces: each
    /// visible `:ContextTrace` whose `wrongScope` is a boolean, labelled with
    /// the scope it ran in, or the other one when `wrongScope` is `true`.
    fn rag_scope_examples_from_traces(&self) -> ExecResultT<Vec<(String, bool)>> {
        let mut out = Vec::new();
        for trace in self.rag_trace_nodes()? {
            deadline::tick()?;
            let props = &trace.properties;
            let (Some(Value::String(query)), Some(Value::String(scope)), Some(Value::Bool(wrong))) = (
                props.get("query"),
                props.get("scope"),
                props.get("wrongScope"),
            ) else {
                continue;
            };
            let ran_global = match scope.as_str() {
                "global" => true,
                "local" => false,
                _ => continue,
            };
            out.push((query.clone(), ran_global != *wrong));
        }
        Ok(out)
    }

    /// `CALL drevo.rag.fitScope(examples[, config]) YIELD local, global,
    /// dimension, embedder, accuracy` - once per input row.
    pub(super) fn run_rag_fit_scope(
        &mut self,
        c: &CallClause,
        columns: &[&str],
    ) -> ExecResultT<()> {
        self.run_per_row_mut(c, columns, &mut |exec, row| {
            let examples = match c.args.first() {
                Some(arg) => exec.eval(arg, row)?,
                None => Value::Null,
            };
            let config = match c.args.get(1) {
                Some(arg) => exec.eval(arg, row)?,
                None => Value::Null,
            };
            exec.rag_fit_scope(&examples, &config, c)
        })
    }

    /// Fit the scope decider to the labelled questions and store it on the
    /// `:ScopeModel` of the server's embedder and the questions' dimension.
    fn rag_fit_scope(
        &mut self,
        examples: &Value,
        config: &Value,
        c: &CallClause,
    ) -> ExecResultT<Rows> {
        let refuse = |m: String| memory_refusal(FIT_SCOPE, m, c.span);
        let min = min_examples(config).map_err(refuse)?;
        let (labelled, source) = match examples {
            Value::Null => (
                self.rag_scope_examples_from_traces()?,
                "the context traces marked with wrongScope hold",
            ),
            Value::List(items) => (listed_examples(items).map_err(refuse)?, "the examples hold"),
            other => {
                return Err(refuse(format!(
                    "examples must be a list of maps or null, got {}",
                    describe(other)
                )))
            }
        };
        if self.native_embedder.is_none() {
            return Err(Self::engine_capability("semantic embedding"));
        }
        let global = labelled.iter().filter(|(_, g)| *g).count();
        let local = labelled.len() - global;
        if local < min || global < min {
            return Err(refuse(format!(
                "{source} {local} local and {global} global questions; a fit needs at least \
                 {min} of each (minExamples)"
            )));
        }
        let mut fit_examples: Vec<logistic::Example> = Vec::with_capacity(labelled.len());
        let mut dimension: Option<usize> = None;
        for (query, is_global) in &labelled {
            deadline::tick()?;
            let vector = self.hybrid_query_vector(FIT_SCOPE, query, c.span)?;
            match dimension {
                None => dimension = Some(vector.len()),
                Some(d) if d != vector.len() => {
                    return Err(refuse(format!(
                        "the embedder gave {} dimensions for '{query}' and {d} for the questions \
                         before it",
                        vector.len()
                    )))
                }
                Some(_) => {}
            }
            fit_examples.push((widen(&vector), *is_global));
        }
        let dimension = dimension.unwrap_or(0);
        if dimension == 0 {
            return Err(refuse("the embedder gave an empty vector".to_string()));
        }
        let model = logistic::fit(&fit_examples, dimension, deadline::tick)?;
        let accuracy = model.accuracy(&fit_examples);
        let embedder = self.rag_embedder_model();
        let embedder_value = embedder.clone().map_or(Value::Null, Value::String);
        let properties: Vec<(&str, Value)> = vec![
            ("embedder", embedder_value.clone()),
            ("dimension", int(dimension)),
            (
                "coefficients",
                Value::List(
                    model
                        .coefficients
                        .iter()
                        .copied()
                        .map(Value::Float)
                        .collect(),
                ),
            ),
            ("intercept", Value::Float(model.intercept)),
            ("local", int(local)),
            ("global", int(global)),
            ("accuracy", Value::Float(accuracy)),
            ("fitted_at", Self::memory_now(c.span)?),
        ];
        match self.rag_scope_model_node(embedder.as_deref(), dimension)? {
            None => {
                self.memory_create_node(&[MODEL_LABEL], properties, c.span)?;
            }
            Some(node) => {
                let var = "__drevo_scope_model";
                let mut row = Bindings::new();
                let mut node = node;
                for (key, value) in properties {
                    self.write_node_property(&node, key, value, &mut row, var)?;
                    self.stats.properties_set += 1;
                    if let Some(Value::Node(updated)) = row.remove(var) {
                        node = updated;
                    }
                }
            }
        }
        Ok(vec![vec![
            int(local),
            int(global),
            int(dimension),
            embedder_value,
            Value::Float(accuracy),
        ]])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn map(pairs: &[(&str, Value)]) -> Value {
        Value::Map(
            pairs
                .iter()
                .map(|(k, v)| ((*k).to_string(), v.clone()))
                .collect::<BTreeMap<_, _>>(),
        )
    }

    fn s(text: &str) -> Value {
        Value::String(text.to_string())
    }

    #[test]
    fn the_config_defaults_to_five_examples_of_each_scope() {
        assert_eq!(min_examples(&Value::Null), Ok(5));
        assert_eq!(
            min_examples(&map(&[("minExamples", Value::Integer(2))])),
            Ok(2)
        );
        assert_eq!(
            min_examples(&map(&[("minExamples", s("2"))])),
            Err("minExamples must be an integer ≥ 1, got '2'".to_string())
        );
        assert_eq!(
            min_examples(&s("x")),
            Err("the config must be a map, got 'x'".to_string())
        );
    }

    #[test]
    fn listed_examples_are_read_in_order() {
        let items = vec![
            map(&[("query", s("an overview")), ("scope", s("global"))]),
            map(&[("query", s("who is Dana")), ("scope", s("local"))]),
        ];
        assert_eq!(
            listed_examples(&items),
            Ok(vec![
                ("an overview".to_string(), true),
                ("who is Dana".to_string(), false)
            ])
        );
    }

    #[test]
    fn a_bad_example_is_named_by_its_place() {
        let cases = [
            (
                map(&[("query", s("x"))]),
                "example 2: scope must be 'local' or 'global', and it is missing",
            ),
            (
                map(&[("query", Value::Integer(1)), ("scope", s("local"))]),
                "example 2: query must be a string, got 1",
            ),
            (
                s("x"),
                "examples must be a list of maps or null, got 'x' as example 2",
            ),
        ];
        for (bad, expected) in cases {
            let items = vec![map(&[("query", s("ok")), ("scope", s("local"))]), bad];
            assert_eq!(listed_examples(&items), Err(expected.to_string()));
        }
    }

    #[test]
    fn a_stored_model_for_another_dimension_is_not_read() {
        let node = NodeValue {
            id: 1,
            uuid: [0; 16],
            labels: vec![MODEL_LABEL.to_string()],
            properties: [
                (
                    "coefficients".to_string(),
                    Value::List(vec![Value::Float(1.0), Value::Integer(-2)]),
                ),
                ("intercept".to_string(), Value::Float(0.5)),
            ]
            .into_iter()
            .collect(),
        };
        assert_eq!(
            stored_model(&node, 2),
            Some(Linear {
                intercept: 0.5,
                coefficients: vec![1.0, -2.0]
            })
        );
        assert_eq!(stored_model(&node, 3), None);
    }
}
