//! Finding an equal key fast: the lookup behind `DISTINCT`, `UNION`,
//! `count(DISTINCT ...)` and grouping (issue #879).
//!
//! A key is a row of values. [`KeyIndex`] answers "was an equal key seen
//! before, and which one" through a hash table, so removing duplicates from
//! `n` rows takes time in proportion to `n`, not to its square.
//!
//! The answer is the one a comparison with every earlier key gives. The
//! hash follows the equality of [`Value`] where it is not plain:
//!
//! - `1` equals `1.0`, and `0.0` equals `-0.0`: a number is hashed as a float;
//! - a node and a relationship are equal by id, a path by its relationships;
//! - a date, datetime or duration equals the ISO text it is stored as. Once
//!   a key holds such a value, a text is hashed as the value it reads as;
//! - `NaN` equals nothing, itself included: a key with a `NaN` is never
//!   looked up.

use std::collections::hash_map::{DefaultHasher, Entry};
use std::collections::HashMap;
use std::hash::{Hash, Hasher};

use super::Value;
use crate::cypher::temporal::Temporal;

/// The keys that share one hash, by their numbers. Nearly always one key,
/// so the first is kept without a list.
struct Slot {
    first: usize,
    rest: Vec<usize>,
}

/// An index over the keys seen so far. The keys themselves stay with the
/// caller, numbered from 0 in the order they were added.
pub(super) struct KeyIndex {
    slots: HashMap<u64, Slot>,
    /// How many keys were added.
    len: usize,
    /// A key with a date, datetime or duration was seen: from then on a
    /// text is hashed as the temporal value it reads as.
    temporal_aware: bool,
}

impl KeyIndex {
    pub(super) fn new() -> Self {
        Self {
            slots: HashMap::new(),
            len: 0,
            temporal_aware: false,
        }
    }

    /// The number of an earlier key equal to `key`. When there is none,
    /// `key` is added under the next number and `None` is returned: the
    /// caller must then keep the key, so that `earlier(number)` gives it
    /// back.
    pub(super) fn find_or_add<'a>(
        &mut self,
        key: &[Value],
        earlier: impl Fn(usize) -> &'a [Value],
    ) -> Option<usize> {
        let traits = KeyTraits::of(key);
        if traits.temporal && !self.temporal_aware {
            self.temporal_aware = true;
            self.rebuild(&earlier);
        }
        let number = self.len;
        self.len += 1;
        if traits.nan {
            return None;
        }
        match self.slots.entry(hash_key(key, self.temporal_aware)) {
            Entry::Vacant(slot) => {
                slot.insert(Slot {
                    first: number,
                    rest: Vec::new(),
                });
            }
            Entry::Occupied(mut slot) => {
                let slot = slot.get_mut();
                let found = std::iter::once(slot.first)
                    .chain(slot.rest.iter().copied())
                    .find(|&candidate| earlier(candidate) == key);
                if found.is_some() {
                    self.len -= 1;
                    return found;
                }
                slot.rest.push(number);
            }
        }
        None
    }

    /// Hash every key again, now reading texts as temporal values.
    fn rebuild<'a>(&mut self, earlier: &impl Fn(usize) -> &'a [Value]) {
        self.slots.clear();
        for number in 0..self.len {
            let key = earlier(number);
            if KeyTraits::of(key).nan {
                continue;
            }
            match self.slots.entry(hash_key(key, true)) {
                Entry::Vacant(slot) => {
                    slot.insert(Slot {
                        first: number,
                        rest: Vec::new(),
                    });
                }
                Entry::Occupied(mut slot) => slot.get_mut().rest.push(number),
            }
        }
    }
}

/// What a key holds that changes how it is looked up.
#[derive(Default)]
struct KeyTraits {
    /// A date, datetime or duration, at any depth.
    temporal: bool,
    /// A `NaN`, at any depth: the key equals no key.
    nan: bool,
}

impl KeyTraits {
    fn of(key: &[Value]) -> Self {
        let mut traits = Self::default();
        for value in key {
            traits.look_at(value);
        }
        traits
    }

    fn look_at(&mut self, value: &Value) {
        match value {
            Value::Temporal(_) => self.temporal = true,
            Value::Float(f) if f.is_nan() => self.nan = true,
            Value::List(items) => items.iter().for_each(|item| self.look_at(item)),
            Value::Map(map) => map.values().for_each(|item| self.look_at(item)),
            _ => {}
        }
    }
}

fn hash_key(key: &[Value], temporal_aware: bool) -> u64 {
    let mut state = DefaultHasher::new();
    state.write_usize(key.len());
    for value in key {
        hash_value(value, temporal_aware, &mut state);
    }
    state.finish()
}

/// Feed `state` so that two equal values feed it alike. Each kind starts
/// with its own tag; a number has one tag for integers and floats, and a
/// temporal value shares its tag with the text that reads as it.
fn hash_value<H: Hasher>(value: &Value, temporal_aware: bool, state: &mut H) {
    const TEMPORAL: u8 = 9;
    match value {
        Value::Null => state.write_u8(0),
        Value::Bool(b) => {
            state.write_u8(1);
            state.write_u8(u8::from(*b));
        }
        Value::Integer(i) => hash_number(*i as f64, state),
        Value::Float(f) => hash_number(*f, state),
        Value::String(text) => {
            if temporal_aware {
                if let Some(temporal) = Temporal::parse_any(text) {
                    state.write_u8(TEMPORAL);
                    temporal.hash_for_equality(state);
                    return;
                }
            }
            state.write_u8(3);
            text.hash(state);
        }
        Value::List(items) => {
            state.write_u8(4);
            state.write_usize(items.len());
            for item in items {
                hash_value(item, temporal_aware, state);
            }
        }
        Value::Map(map) => {
            state.write_u8(5);
            state.write_usize(map.len());
            for (name, item) in map {
                name.hash(state);
                hash_value(item, temporal_aware, state);
            }
        }
        Value::Node(node) => {
            state.write_u8(6);
            state.write_u64(node.id);
        }
        Value::Relationship(relationship) => {
            state.write_u8(7);
            state.write_u64(relationship.id);
        }
        Value::Path(path) => {
            state.write_u8(8);
            state.write_usize(path.relationships.len());
            state.write_u64(path.nodes.first().map_or(0, |node| node.id));
            for relationship in &path.relationships {
                state.write_u64(relationship.id);
            }
        }
        Value::Temporal(temporal) => {
            state.write_u8(TEMPORAL);
            temporal.hash_for_equality(state);
        }
    }
}

/// An integer is hashed as the float it is compared as, so `1` and `1.0`
/// meet; `-0.0` is hashed as `0.0`, which it equals.
fn hash_number<H: Hasher>(number: f64, state: &mut H) {
    state.write_u8(2);
    let number = if number == 0.0 { 0.0 } else { number };
    state.write_u64(number.to_bits());
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use super::*;
    use crate::cypher::executor::{NodeValue, PathValue, RelationshipValue};
    use crate::cypher::temporal::{Date, DateTime, Duration};

    fn text(s: &str) -> Value {
        Value::String(s.into())
    }

    fn date(s: &str) -> Value {
        Value::Temporal(Temporal::Date(Date::parse(s).expect("date")))
    }

    fn datetime(s: &str) -> Value {
        Value::Temporal(Temporal::DateTime(DateTime::parse(s).expect("datetime")))
    }

    fn duration(s: &str) -> Value {
        Value::Temporal(Temporal::Duration(Duration::parse(s).expect("duration")))
    }

    fn node(id: u64, name: &str) -> Arc<NodeValue> {
        Arc::new(NodeValue {
            id,
            uuid: [id as u8; 16],
            labels: vec!["Order".into()],
            properties: BTreeMap::from([("name".to_string(), text(name))]),
        })
    }

    fn relationship(id: u64, from_id: u64, to_id: u64) -> Arc<RelationshipValue> {
        Arc::new(RelationshipValue {
            id,
            uuid: [id as u8; 16],
            from_id,
            to_id,
            kind: "NEXT".into(),
            properties: BTreeMap::new(),
        })
    }

    fn path(node_ids: &[u64], relationship_ids: &[u64]) -> Value {
        Value::Path(Arc::new(PathValue {
            nodes: node_ids.iter().map(|&id| node(id, "n")).collect(),
            relationships: relationship_ids
                .iter()
                .enumerate()
                .map(|(i, &id)| relationship(id, node_ids[i], node_ids[i + 1]))
                .collect(),
        }))
    }

    /// Values of every kind, with the pairs whose equality is not plain.
    fn pool() -> Vec<Value> {
        vec![
            Value::Null,
            Value::Bool(true),
            Value::Bool(false),
            Value::Integer(0),
            Value::Float(0.0),
            Value::Float(-0.0),
            Value::Integer(1),
            Value::Float(1.0),
            Value::Float(1.5),
            Value::Integer(9_007_199_254_740_992),
            Value::Integer(9_007_199_254_740_993),
            Value::Float(9_007_199_254_740_992.0),
            Value::Float(f64::NAN),
            Value::Float(f64::INFINITY),
            text("a"),
            text("1"),
            text(""),
            text("2026-11-27"),
            text("2026-11-27T00:00:00Z"),
            text("2026-11-27T02:00:00+02:00"),
            text("2026-11-28"),
            text("P1D"),
            text("PT24H"),
            date("2026-11-27"),
            date("2026-11-28"),
            datetime("2026-11-27T00:00:00Z"),
            datetime("2026-11-27T02:00:00+02:00"),
            datetime("2026-11-27T10:00:00Z"),
            duration("P1D"),
            duration("PT24H"),
            Value::List(vec![]),
            Value::List(vec![Value::Integer(1), Value::Integer(2)]),
            Value::List(vec![Value::Float(1.0), Value::Float(2.0)]),
            Value::List(vec![Value::Integer(2), Value::Integer(1)]),
            Value::List(vec![date("2026-11-27")]),
            Value::List(vec![text("2026-11-27")]),
            Value::List(vec![Value::Float(f64::NAN)]),
            Value::Map(BTreeMap::new()),
            Value::Map(BTreeMap::from([("a".to_string(), Value::Integer(1))])),
            Value::Map(BTreeMap::from([("a".to_string(), Value::Float(1.0))])),
            Value::Map(BTreeMap::from([("b".to_string(), Value::Integer(1))])),
            Value::Node(node(1, "first")),
            Value::Node(node(1, "the same node read later")),
            Value::Node(node(2, "first")),
            Value::Relationship(relationship(1, 1, 2)),
            Value::Relationship(relationship(1, 5, 6)),
            Value::Relationship(relationship(2, 1, 2)),
            path(&[1, 2], &[7]),
            path(&[1, 2], &[7]),
            path(&[1, 2], &[8]),
            path(&[1], &[]),
            path(&[2], &[]),
        ]
    }

    /// Remove duplicates the old way: compare with every key kept so far.
    fn by_comparison(keys: &[Vec<Value>]) -> Vec<Option<usize>> {
        let mut kept: Vec<&Vec<Value>> = Vec::new();
        keys.iter()
            .map(|key| {
                let found = kept.iter().position(|earlier| *earlier == key);
                if found.is_none() {
                    kept.push(key);
                }
                found
            })
            .collect()
    }

    fn by_index(keys: &[Vec<Value>]) -> Vec<Option<usize>> {
        let mut index = KeyIndex::new();
        let mut kept: Vec<Vec<Value>> = Vec::new();
        keys.iter()
            .map(|key| {
                let found = index.find_or_add(key, |number| kept[number].as_slice());
                if found.is_none() {
                    kept.push(key.clone());
                }
                found
            })
            .collect()
    }

    #[test]
    fn equal_values_have_one_hash_in_both_modes() {
        let pool = pool();
        for a in &pool {
            for b in &pool {
                if a != b {
                    continue;
                }
                let holds_temporal = |v: &Value| KeyTraits::of(std::slice::from_ref(v)).temporal;
                let temporal = holds_temporal(a) || holds_temporal(b);
                for temporal_aware in [false, true] {
                    // Before a temporal value is seen, a text is hashed as
                    // a text: the pair of a temporal value and its text is
                    // only looked up in the aware mode.
                    if temporal && !temporal_aware {
                        continue;
                    }
                    assert_eq!(
                        hash_key(std::slice::from_ref(a), temporal_aware),
                        hash_key(std::slice::from_ref(b), temporal_aware),
                        "{a:?} equals {b:?} (temporal_aware={temporal_aware})"
                    );
                }
            }
        }
    }

    #[test]
    fn a_text_met_first_is_found_by_the_date_it_reads_as() {
        // The index switches to the aware mode at the date and must still
        // find the text added before the switch.
        let keys = vec![
            vec![text("x")],
            vec![text("2026-11-27")],
            vec![date("2026-11-27")],
            vec![datetime("2026-11-27T00:00:00Z")],
            vec![text("P1D")],
            vec![duration("P1D")],
            vec![duration("PT24H")],
        ];
        assert_eq!(
            by_index(&keys),
            vec![None, None, Some(1), Some(1), None, Some(2), None]
        );
    }

    #[test]
    fn a_nan_is_never_found() {
        let nan = || vec![Value::Float(f64::NAN)];
        let keys = vec![
            nan(),
            nan(),
            vec![Value::Integer(1)],
            nan(),
            vec![Value::Float(1.0)],
        ];
        assert_eq!(by_index(&keys), vec![None, None, None, None, Some(2)]);
    }

    #[test]
    fn the_number_of_a_found_key_is_the_number_it_was_added_under() {
        let keys: Vec<Vec<Value>> = ["b", "a", "b", "c", "a", "c"]
            .iter()
            .map(|s| vec![text(s), Value::Null])
            .collect();
        assert_eq!(
            by_index(&keys),
            vec![None, None, Some(0), None, Some(1), Some(2)]
        );
    }

    #[test]
    fn the_index_answers_as_a_comparison_with_every_earlier_key() {
        // Sequences drawn from the pool by a fixed generator: keys of one
        // and of two values, in many orders, so every pair meets both ways.
        let pool = pool();
        let mut seed: u64 = 0x9E37_79B9_7F4A_7C15;
        let mut next = |bound: usize| {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            ((seed >> 33) as usize) % bound
        };
        for round in 0..400 {
            let width = 1 + round % 2;
            let keys: Vec<Vec<Value>> = (0..60)
                .map(|_| (0..width).map(|_| pool[next(pool.len())].clone()).collect())
                .collect();
            assert_eq!(
                by_index(&keys),
                by_comparison(&keys),
                "round {round}: {keys:?}"
            );
        }
    }

    #[test]
    fn many_distinct_keys_take_one_lookup_each() {
        let keys: Vec<Vec<Value>> = (0..200_000).map(|i| vec![Value::Integer(i)]).collect();
        let started = std::time::Instant::now();
        let found = by_index(&keys);
        assert!(found.iter().all(Option::is_none));
        assert!(
            started.elapsed() < std::time::Duration::from_secs(10),
            "200 000 distinct keys took {:?}",
            started.elapsed()
        );
    }
}
