//! The property map of a node or relationship.
//!
//! [`Properties`] maps names to JSON values. It is a vector sorted by name,
//! and the names are shared across every record: a graph whose nodes all
//! have `lat` and `lon` stores those two strings once, not once per node.
//!
//! A list of numbers is stored packed: 4 bytes a number when every number
//! is whole and fits 32 bits, else 8, instead of a JSON value (32 bytes)
//! each. [`Properties::get`] gives it back as a JSON list, and
//! [`Properties::numbers`] lends the packed numbers without copying.
//!
//! ```
//! use drevo_core::model::{Numbers, Properties};
//! use serde_json::json;
//!
//! let mut p = Properties::new();
//! p.insert("status", json!("open"));
//! p.insert("estimate", json!(3));
//! p.insert("dep", json!([28_800, 30_600]));
//! assert_eq!(p.get("status").as_deref(), Some(&json!("open")));
//! assert_eq!(p.get_str("status"), Some("open"));
//! assert_eq!(p.get("dep").as_deref(), Some(&json!([28_800, 30_600])));
//! assert_eq!(p.numbers("dep"), Some(Numbers::I32(&[28_800, 30_600])));
//! assert_eq!(p.keys().collect::<Vec<_>>(), vec!["dep", "estimate", "status"]);
//! assert_eq!(p.remove("estimate"), Some(json!(3)));
//! assert_eq!(p.len(), 2);
//! ```
//!
//! It serializes as a JSON object (keys in order), and as JSON text inside
//! binary formats such as bincode, which cannot hold `serde_json::Value`.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock};

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The shared property names.
struct Names {
    set: HashSet<Arc<str>>,
    /// The size after the last sweep of unused names.
    swept_at: usize,
}

fn names() -> &'static Mutex<Names> {
    static NAMES: OnceLock<Mutex<Names>> = OnceLock::new();
    NAMES.get_or_init(|| {
        Mutex::new(Names {
            set: HashSet::new(),
            swept_at: 1024,
        })
    })
}

/// The shared copy of `name`. Names no record uses any more are dropped
/// when the pool has doubled since the last sweep.
fn intern(name: &str) -> Arc<str> {
    let mut names = names().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(shared) = names.set.get(name) {
        return Arc::clone(shared);
    }
    if names.set.len() >= 2 * names.swept_at {
        names.set.retain(|n| Arc::strong_count(n) > 1);
        names.swept_at = names.set.len().max(1024);
    }
    let shared: Arc<str> = Arc::from(name);
    names.set.insert(Arc::clone(&shared));
    shared
}

/// A list of numbers stored packed, borrowed from a [`Properties`] map.
///
/// ```
/// use drevo_core::model::{Numbers, Properties};
/// use serde_json::json;
///
/// let mut p = Properties::new();
/// p.insert("km", json!([1.5, 4.0]));
/// let km = p.numbers("km").unwrap();
/// assert_eq!(km, Numbers::F64(&[1.5, 4.0]));
/// assert_eq!((km.len(), km.whole(0), km.whole(1)), (2, None, Some(4)));
/// ```
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Numbers<'a> {
    /// Whole numbers that each fit 32 bits.
    I32(&'a [i32]),
    /// Whole numbers.
    I64(&'a [i64]),
    /// Numbers written as floating point, such as `1.5` or `2.0`.
    F64(&'a [f64]),
}

impl Numbers<'_> {
    /// How many numbers there are.
    #[must_use]
    pub fn len(&self) -> usize {
        match self {
            Numbers::I32(n) => n.len(),
            Numbers::I64(n) => n.len(),
            Numbers::F64(n) => n.len(),
        }
    }

    /// Whether there are none (a packed list never is empty).
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The numbers as a JSON list.
    #[must_use]
    pub fn to_value(&self) -> Value {
        match self {
            Numbers::I32(n) => n.iter().map(|&v| Value::from(v)).collect(),
            Numbers::I64(n) => n.iter().map(|&v| Value::from(v)).collect(),
            Numbers::F64(n) => n.iter().map(|&v| Value::from(v)).collect(),
        }
    }

    /// The number at `i` if it is whole and fits 64 bits.
    #[must_use]
    pub fn whole(&self, i: usize) -> Option<i64> {
        match self {
            Numbers::I32(n) => n.get(i).map(|&v| i64::from(v)),
            Numbers::I64(n) => n.get(i).copied(),
            Numbers::F64(n) => n.get(i).copied().and_then(|f| {
                // i64::MAX as f64 rounds up to 2^63, which does not fit.
                (f.fract() == 0.0 && f >= i64::MIN as f64 && f < i64::MAX as f64)
                    .then_some(f as i64)
            }),
        }
    }
}

/// A stored value, borrowed: JSON, or a list of numbers stored packed.
///
/// ```
/// use drevo_core::model::{Numbers, Properties, ValueRef};
/// use serde_json::json;
///
/// let p: Properties = [("name", json!("Bern")), ("dep", json!([1, 2]))].into();
/// assert_eq!(p.get_ref("name"), Some(ValueRef::Json(&json!("Bern"))));
/// assert_eq!(p.get_ref("dep"), Some(ValueRef::Numbers(Numbers::I32(&[1, 2]))));
/// assert_eq!(p.get_ref("dep").unwrap().to_value(), json!([1, 2]));
/// ```
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ValueRef<'a> {
    /// Any value but a packed list of numbers.
    Json(&'a Value),
    /// A list of numbers stored packed.
    Numbers(Numbers<'a>),
}

impl<'a> ValueRef<'a> {
    /// The value as JSON: borrowed, or built from the packed numbers.
    #[must_use]
    pub fn to_cow(self) -> Cow<'a, Value> {
        match self {
            ValueRef::Json(v) => Cow::Borrowed(v),
            ValueRef::Numbers(n) => Cow::Owned(n.to_value()),
        }
    }

    /// The value as owned JSON.
    #[must_use]
    pub fn to_value(self) -> Value {
        self.to_cow().into_owned()
    }

    /// The JSON value, unless this is a packed list of numbers.
    #[must_use]
    pub fn as_json(self) -> Option<&'a Value> {
        match self {
            ValueRef::Json(v) => Some(v),
            ValueRef::Numbers(_) => None,
        }
    }
}

/// One stored value: a JSON value, or a list of numbers packed.
#[derive(Clone, PartialEq)]
enum Slot {
    Json(Value),
    I32(Box<[i32]>),
    I64(Box<[i64]>),
    F64(Box<[f64]>),
}

impl Slot {
    /// Pack `value` if it is a list of numbers of one kind, else keep it
    /// with every list in it fitted to its length.
    fn pack(mut value: Value) -> Self {
        if let Value::Array(items) = &value {
            if let Some(slot) = Self::numbers(items) {
                return slot;
            }
        }
        fit(&mut value);
        Slot::Json(value)
    }

    fn numbers(items: &[Value]) -> Option<Self> {
        if items.is_empty() {
            return None;
        }
        let whole: Option<Vec<i64>> = items.iter().map(Value::as_i64).collect();
        if let Some(whole) = whole {
            let small: Option<Box<[i32]>> = whole.iter().map(|&n| i32::try_from(n).ok()).collect();
            return Some(match small {
                Some(small) => Slot::I32(small),
                None => Slot::I64(whole.into_boxed_slice()),
            });
        }
        // Only lists of numbers with a fraction: a whole number in a list
        // of fractions keeps the list as JSON, so it reads back as written.
        items
            .iter()
            .map(|v| match v {
                Value::Number(n) if n.is_f64() => n.as_f64(),
                _ => None,
            })
            .collect::<Option<Box<[f64]>>>()
            .map(Slot::F64)
    }

    fn get(&self) -> Cow<'_, Value> {
        self.get_ref().to_cow()
    }

    fn get_ref(&self) -> ValueRef<'_> {
        match self {
            Slot::Json(v) => ValueRef::Json(v),
            Slot::I32(n) => ValueRef::Numbers(Numbers::I32(n)),
            Slot::I64(n) => ValueRef::Numbers(Numbers::I64(n)),
            Slot::F64(n) => ValueRef::Numbers(Numbers::F64(n)),
        }
    }

    fn to_value(&self) -> Value {
        self.get_ref().to_value()
    }

    fn into_value(self) -> Value {
        match self {
            Slot::Json(v) => v,
            packed => packed.to_value(),
        }
    }

    fn heap_bytes(&self) -> usize {
        match self {
            Slot::Json(v) => value_heap_bytes(v),
            Slot::I32(n) => std::mem::size_of_val::<[i32]>(n),
            Slot::I64(n) => std::mem::size_of_val::<[i64]>(n),
            Slot::F64(n) => std::mem::size_of_val::<[f64]>(n),
        }
    }
}

impl Serialize for Slot {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Slot::Json(v) => v.serialize(serializer),
            Slot::I32(n) => serializer.collect_seq(n.iter()),
            Slot::I64(n) => serializer.collect_seq(n.iter()),
            Slot::F64(n) => serializer.collect_seq(n.iter()),
        }
    }
}

/// The bytes `v` holds on the heap, an estimate: what it allocates, without
/// the allocator's own overhead.
fn value_heap_bytes(v: &Value) -> usize {
    match v {
        Value::String(s) => s.capacity(),
        Value::Array(a) => {
            a.capacity() * std::mem::size_of::<Value>()
                + a.iter().map(value_heap_bytes).sum::<usize>()
        }
        Value::Object(m) => m
            .iter()
            .map(|(k, v)| {
                // A B-tree map entry: the key, the value and its share of a node.
                k.capacity() + std::mem::size_of::<(String, Value)>() + 8 + value_heap_bytes(v)
            })
            .sum(),
        _ => 0,
    }
}

/// Names to JSON values, sorted by name, with names shared across records
/// and lists of numbers packed.
#[derive(Clone, Default, PartialEq)]
pub struct Properties {
    entries: Vec<(Arc<str>, Slot)>,
}

impl Properties {
    /// An empty map.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// An empty map with room for `capacity` entries.
    #[must_use]
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            entries: Vec::with_capacity(capacity),
        }
    }

    fn find(&self, key: &str) -> Result<usize, usize> {
        self.entries.binary_search_by(|(k, _)| (**k).cmp(key))
    }

    /// The number of entries.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether there are no entries.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The value of `key`: borrowed, or built from the packed numbers of a
    /// list of numbers.
    #[must_use]
    pub fn get(&self, key: &str) -> Option<Cow<'_, Value>> {
        self.find(key).ok().map(|i| self.entries[i].1.get())
    }

    /// The value of `key` as stored, borrowed for as long as the map.
    #[must_use]
    pub fn get_ref(&self, key: &str) -> Option<ValueRef<'_>> {
        self.find(key).ok().map(|i| self.entries[i].1.get_ref())
    }

    /// The value of `key` if it is a string, borrowed for as long as the map.
    #[must_use]
    pub fn get_str(&self, key: &str) -> Option<&str> {
        self.get_ref(key)?.as_json()?.as_str()
    }

    /// The value of `key` if it is a list of numbers stored packed.
    #[must_use]
    pub fn numbers(&self, key: &str) -> Option<Numbers<'_>> {
        match self.get_ref(key)? {
            ValueRef::Numbers(n) => Some(n),
            ValueRef::Json(_) => None,
        }
    }

    /// Whether `key` has a value.
    #[must_use]
    pub fn contains_key(&self, key: &str) -> bool {
        self.find(key).is_ok()
    }

    /// Set `key` to `value`, returning the previous value.
    pub fn insert(&mut self, key: impl AsRef<str>, value: Value) -> Option<Value> {
        let key = key.as_ref();
        let slot = Slot::pack(value);
        match self.find(key) {
            Ok(i) => Some(std::mem::replace(&mut self.entries[i].1, slot).into_value()),
            Err(i) => {
                self.entries.insert(i, (intern(key), slot));
                None
            }
        }
    }

    /// Remove `key`, returning its value.
    pub fn remove(&mut self, key: &str) -> Option<Value> {
        self.find(key)
            .ok()
            .map(|i| self.entries.remove(i).1.into_value())
    }

    /// Keep only the entries whose name `keep` accepts.
    pub fn retain(&mut self, mut keep: impl FnMut(&str) -> bool) {
        self.entries.retain(|(k, _)| keep(k));
    }

    /// Remove every entry.
    pub fn clear(&mut self) {
        self.entries.clear();
    }

    /// The entries, by name.
    pub fn iter(&self) -> impl Iterator<Item = (&str, Cow<'_, Value>)> {
        self.entries.iter().map(|(k, v)| (&**k, v.get()))
    }

    /// The entries as stored, by name, borrowed for as long as the map.
    pub fn iter_ref(&self) -> impl Iterator<Item = (&str, ValueRef<'_>)> {
        self.entries.iter().map(|(k, v)| (&**k, v.get_ref()))
    }

    /// The names, in order.
    pub fn keys(&self) -> impl Iterator<Item = &str> {
        self.entries.iter().map(|(k, _)| &**k)
    }

    /// The values, by name.
    pub fn values(&self) -> impl Iterator<Item = Cow<'_, Value>> {
        self.entries.iter().map(|(_, v)| v.get())
    }

    /// The entries as an ordered map of owned names.
    #[must_use]
    pub fn to_btree_map(&self) -> BTreeMap<String, Value> {
        self.entries
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_value()))
            .collect()
    }

    /// The bytes this map holds on the heap, an estimate: its entries and
    /// their values, not the names, which every map shares.
    #[must_use]
    pub fn heap_bytes(&self) -> usize {
        self.entries.capacity() * std::mem::size_of::<(Arc<str>, Slot)>()
            + self
                .entries
                .iter()
                .map(|(_, v)| v.heap_bytes())
                .sum::<usize>()
    }
}

impl std::fmt::Debug for Properties {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_map().entries(self.iter()).finish()
    }
}

impl<K: AsRef<str>> Extend<(K, Value)> for Properties {
    fn extend<I: IntoIterator<Item = (K, Value)>>(&mut self, iter: I) {
        for (k, v) in iter {
            self.insert(k, v);
        }
    }
}

impl<K: AsRef<str>> FromIterator<(K, Value)> for Properties {
    fn from_iter<I: IntoIterator<Item = (K, Value)>>(iter: I) -> Self {
        let mut p = Properties::new();
        p.extend(iter);
        p
    }
}

impl From<HashMap<String, Value>> for Properties {
    fn from(map: HashMap<String, Value>) -> Self {
        map.into_iter().collect()
    }
}

impl From<BTreeMap<String, Value>> for Properties {
    fn from(map: BTreeMap<String, Value>) -> Self {
        Self::read_back(map)
    }
}

impl<const N: usize> From<[(&str, Value); N]> for Properties {
    fn from(entries: [(&str, Value); N]) -> Self {
        entries.into_iter().collect()
    }
}

/// Owned entries of a [`Properties`] map, by name.
pub struct IntoIter(std::vec::IntoIter<(Arc<str>, Slot)>);

impl Iterator for IntoIter {
    type Item = (String, Value);

    fn next(&mut self) -> Option<Self::Item> {
        self.0.next().map(|(k, v)| (k.to_string(), v.into_value()))
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.0.size_hint()
    }
}

impl IntoIterator for Properties {
    type Item = (String, Value);
    type IntoIter = IntoIter;

    fn into_iter(self) -> Self::IntoIter {
        IntoIter(self.entries.into_iter())
    }
}

/// Borrowed entries of a [`Properties`] map, by name.
pub struct Iter<'a>(std::slice::Iter<'a, (Arc<str>, Slot)>);

impl<'a> Iterator for Iter<'a> {
    type Item = (&'a str, Cow<'a, Value>);

    fn next(&mut self) -> Option<Self::Item> {
        self.0.next().map(|(k, v)| (&**k, v.get()))
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.0.size_hint()
    }
}

impl<'a> IntoIterator for &'a Properties {
    type Item = (&'a str, Cow<'a, Value>);
    type IntoIter = Iter<'a>;

    fn into_iter(self) -> Self::IntoIter {
        Iter(self.entries.iter())
    }
}

impl Serialize for Properties {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        if serializer.is_human_readable() {
            let mut map = serializer.serialize_map(Some(self.len()))?;
            for (k, v) in &self.entries {
                map.serialize_entry(&**k, v)?;
            }
            map.end()
        } else {
            // Bincode cannot hold `serde_json::Value`: JSON text inside.
            struct AsJson<'a>(&'a Properties);
            impl Serialize for AsJson<'_> {
                fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                    // The entries are sorted by name already.
                    s.collect_map(self.0.entries.iter().map(|(k, v)| (&**k, v)))
                }
            }
            let json = serde_json::to_vec(&AsJson(self)).map_err(serde::ser::Error::custom)?;
            json.serialize(serializer)
        }
    }
}

impl<'de> Deserialize<'de> for Properties {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let map = if deserializer.is_human_readable() {
            BTreeMap::<String, Value>::deserialize(deserializer)?
        } else {
            let json = Vec::<u8>::deserialize(deserializer)?;
            serde_json::from_slice(&json).map_err(serde::de::Error::custom)?
        };
        Ok(Self::read_back(map))
    }
}

impl Properties {
    /// The properties of a stored record read back: the keys are sorted and
    /// unique already, lists of numbers are packed and every other list is
    /// fitted to what it holds. A JSON decoder grows a list as it reads it
    /// and keeps the room, so a list of 9 values would keep room for 16.
    fn read_back(map: BTreeMap<String, Value>) -> Self {
        let entries = map
            .into_iter()
            .map(|(k, v)| (intern(&k), Slot::pack(v)))
            .collect();
        Self { entries }
    }
}

/// Fit every list in `v`, nested ones included, to its length.
fn fit(v: &mut Value) {
    match v {
        Value::Array(items) => {
            items.iter_mut().for_each(fit);
            items.shrink_to_fit();
        }
        Value::Object(map) => map.values_mut().for_each(fit),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// The unused room of every array in `v`, in elements.
    fn array_slack(v: &Value) -> usize {
        match v {
            Value::Array(items) => {
                items.capacity() - items.len() + items.iter().map(array_slack).sum::<usize>()
            }
            Value::Object(map) => map.values().map(array_slack).sum(),
            _ => 0,
        }
    }

    fn slack(p: &Properties) -> (usize, usize) {
        let arrays = p
            .entries
            .iter()
            .map(|(_, v)| match v {
                Slot::Json(v) => array_slack(v),
                // A boxed slice holds exactly its numbers.
                Slot::I32(_) | Slot::I64(_) | Slot::F64(_) => 0,
            })
            .sum();
        (p.entries.capacity() - p.entries.len(), arrays)
    }

    const STORED: &str = r#"{"arr":[1,2,3,4,5,6,7,8,9],"dep":[1,2,3,4,5],
        "nested":{"x":[[1,2,3,4,5],[6,7,8,9,10,11,12,13,14]]},"svc":[1],"trip":[1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16,17]}"#;

    #[test]
    fn properties_read_back_take_no_more_room_than_they_hold() {
        // A stored record read back (the log on reopen, a snapshot, a dump)
        // must not keep the room the decoder grew while it read: a list of
        // 9 numbers kept room for 16, at 32 bytes each.
        let p: Properties = serde_json::from_str(STORED).unwrap();
        assert_eq!(slack(&p), (0, 0), "(unused entries, unused array elements)");
    }

    #[test]
    fn properties_read_back_through_bincode_take_no_more_room_than_they_hold() {
        let p: Properties = serde_json::from_str(STORED).unwrap();
        let bytes = bincode::serde::encode_to_vec(&p, bincode::config::standard()).unwrap();
        let (back, _): (Properties, usize) =
            bincode::serde::decode_from_slice(&bytes, bincode::config::standard()).unwrap();
        assert_eq!(back, p);
        assert_eq!(
            slack(&back),
            (0, 0),
            "(unused entries, unused array elements)"
        );
    }

    #[test]
    fn behaves_like_a_map() {
        let mut state: u64 = 0x1234_5678_9abc_def1;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let mut ours = Properties::new();
        let mut reference: BTreeMap<String, Value> = BTreeMap::new();
        for step in 0..5_000 {
            let key = format!("k{}", next() % 12);
            match next() % 3 {
                0 => assert_eq!(ours.remove(&key), reference.remove(&key)),
                _ => assert_eq!(
                    ours.insert(&key, json!(step)),
                    reference.insert(key.clone(), json!(step))
                ),
            }
            assert_eq!(ours.to_btree_map(), reference, "step {step}");
            assert_eq!(ours.get(&key).as_deref(), reference.get(&key));
            assert_eq!(ours.len(), reference.len());
        }
    }

    #[test]
    fn names_are_shared_between_maps() {
        let a: Properties = [("shared_name_for_test", json!(1))].into();
        let b: Properties = [("shared_name_for_test", json!(2))].into();
        assert!(Arc::ptr_eq(&a.entries[0].0, &b.entries[0].0));
    }

    #[test]
    fn serializes_like_a_json_object_and_through_bincode() {
        let p: Properties = [("b", json!([1, 2])), ("a", json!({"x": true}))].into();
        assert_eq!(
            serde_json::to_string(&p).unwrap(),
            r#"{"a":{"x":true},"b":[1,2]}"#
        );
        let back: Properties = serde_json::from_str(r#"{"b":[1,2],"a":{"x":true}}"#).unwrap();
        assert_eq!(back, p);
        let bytes = bincode::serde::encode_to_vec(&p, bincode::config::standard()).unwrap();
        let (decoded, _): (Properties, usize) =
            bincode::serde::decode_from_slice(&bytes, bincode::config::standard()).unwrap();
        assert_eq!(decoded, p);
    }

    #[test]
    fn a_missing_key_is_none_and_iteration_is_ordered() {
        let p: Properties = [("z", json!(1)), ("m", json!(2)), ("a", json!(3))].into();
        assert_eq!(p.get("m").as_deref(), Some(&json!(2)));
        assert_eq!(p.get("missing"), None);
        let owned: Vec<(String, Value)> = p.clone().into_iter().collect();
        assert_eq!(owned[0].0, "a");
        let keys: Vec<&str> = (&p).into_iter().map(|(k, _)| k).collect();
        assert_eq!(keys, vec!["a", "m", "z"]);
        assert_eq!(
            format!("{p:?}"),
            r#"{"a": Number(3), "m": Number(2), "z": Number(1)}"#
        );
    }

    /// Values that must read back exactly as written, packed or not.
    fn written() -> Vec<Value> {
        vec![
            json!([]),
            json!([0]),
            json!([1, -1, 2_147_483_647, -2_147_483_648]),
            json!([2_147_483_648_i64, i64::MIN, i64::MAX]),
            json!([u64::MAX]),
            json!([1, u64::MAX]),
            json!([1.5, -0.0, 2.0, 1e300]),
            json!([1, 2.5]),
            json!([1.5, 2]),
            json!([1, "two"]),
            json!([[1, 2], [3]]),
            json!([null]),
            json!([true, false]),
            json!({"dep": [1, 2]}),
            json!("text"),
            json!(7),
            json!(-7.25),
            json!(null),
        ]
    }

    #[test]
    fn packing_keeps_every_value_as_written() {
        let values = written();
        let p: Properties = values
            .iter()
            .enumerate()
            .map(|(i, v)| (format!("k{i:02}"), v.clone()))
            .collect();
        let reference: BTreeMap<String, Value> = p.to_btree_map();
        for (i, v) in values.iter().enumerate() {
            let key = format!("k{i:02}");
            assert_eq!(p.get(&key).as_deref(), Some(v), "{key}");
            assert_eq!(p.get_ref(&key).unwrap().to_value(), *v, "{key}");
            assert_eq!(reference[&key], *v, "{key}");
            // Serialized the same text as the JSON value, not just equal.
            let text = serde_json::to_string(&p.get(&key).unwrap()).unwrap();
            assert_eq!(text, serde_json::to_string(v).unwrap(), "{key}");
        }
        // The map serializes as before: a JSON object, and JSON text inside
        // bincode, byte for byte.
        assert_eq!(
            serde_json::to_string(&p).unwrap(),
            serde_json::to_string(&reference).unwrap()
        );
        let bytes = bincode::serde::encode_to_vec(&p, bincode::config::standard()).unwrap();
        let old = bincode::serde::encode_to_vec(
            serde_json::to_vec(&reference).unwrap(),
            bincode::config::standard(),
        )
        .unwrap();
        assert_eq!(bytes, old);
        let (back, _): (Properties, usize) =
            bincode::serde::decode_from_slice(&bytes, bincode::config::standard()).unwrap();
        assert_eq!(back, p);
        let owned: BTreeMap<String, Value> = p.clone().into_iter().collect();
        assert_eq!(owned, reference);
    }

    #[test]
    fn only_lists_of_numbers_of_one_kind_are_packed() {
        let p: Properties = written()
            .into_iter()
            .enumerate()
            .map(|(i, v)| (format!("k{i:02}"), v))
            .collect();
        let packed: Vec<&str> = p
            .iter_ref()
            .filter(|(_, v)| matches!(v, ValueRef::Numbers(_)))
            .map(|(k, _)| k)
            .collect();
        assert_eq!(packed, vec!["k01", "k02", "k03", "k06"]);
        assert_eq!(
            p.numbers("k02"),
            Some(Numbers::I32(&[1, -1, i32::MAX, i32::MIN]))
        );
        assert_eq!(
            p.numbers("k03"),
            Some(Numbers::I64(&[2_147_483_648, i64::MIN, i64::MAX]))
        );
    }

    #[test]
    fn whole_reads_a_number_only_when_it_is_whole_and_fits() {
        let f = Numbers::F64(&[
            2.0,
            2.5,
            -0.0,
            9.3e18,
            -9.3e18,
            -9_223_372_036_854_775_808.0,
        ]);
        let got: Vec<Option<i64>> = (0..f.len()).map(|i| f.whole(i)).collect();
        assert_eq!(
            got,
            vec![Some(2), None, Some(0), None, None, Some(i64::MIN)]
        );
        assert_eq!(Numbers::I32(&[5]).whole(0), Some(5));
        assert_eq!(Numbers::I32(&[5]).whole(1), None);
    }

    #[test]
    fn a_replaced_or_removed_packed_list_comes_back_as_written() {
        let mut p = Properties::new();
        assert_eq!(p.insert("dep", json!([1, 2])), None);
        assert_eq!(p.insert("dep", json!("now text")), Some(json!([1, 2])));
        assert_eq!(p.insert("dep", json!([3.5])), Some(json!("now text")));
        assert_eq!(p.remove("dep"), Some(json!([3.5])));
        assert!(p.is_empty());
    }
}
