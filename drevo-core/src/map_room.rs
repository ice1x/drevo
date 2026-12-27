//! Giving a map's room back after most of its entries are removed. A
//! `HashMap` keeps its capacity when entries go, so an index whose records
//! are deleted would stay as large as the most it ever held.

use std::collections::HashMap;
use std::hash::{BuildHasher, Hash};

/// Below this capacity a map is left alone: the room is too small to matter.
const SMALL: usize = 64;

/// Shrink `map` to fit when it holds fewer than a quarter of the entries it
/// has room for. A shrunk map must lose three quarters of its entries again
/// before the next shrink, so the cost stays amortized over the removals.
pub(crate) fn shrink_if_sparse<K: Eq + Hash, V, S: BuildHasher>(map: &mut HashMap<K, V, S>) {
    let capacity = map.capacity();
    if capacity > SMALL && map.len() < capacity / 4 {
        map.shrink_to_fit();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_map_that_lost_most_of_its_entries_gives_the_room_back() {
        let mut map: HashMap<u64, u64> = (0..10_000).map(|i| (i, i)).collect();
        for i in 0..9_000 {
            map.remove(&i);
            shrink_if_sparse(&mut map);
        }
        assert_eq!(map.len(), 1_000);
        assert!(map.capacity() < 4_000, "room for {}", map.capacity());
        assert_eq!(map.get(&9_999), Some(&9_999));
        for i in 9_000..10_000 {
            map.remove(&i);
            shrink_if_sparse(&mut map);
        }
        assert!(map.capacity() <= SMALL, "room for {}", map.capacity());
    }

    #[test]
    fn a_map_that_is_mostly_full_keeps_its_room() {
        let mut map: HashMap<u64, u64> = (0..1_000).map(|i| (i, i)).collect();
        for i in 0..100 {
            map.remove(&i);
            shrink_if_sparse(&mut map);
        }
        // Shrunk to fit, 900 entries would leave room for about 1,000.
        assert!(map.capacity() > 1_500, "room for {}", map.capacity());
    }
}
