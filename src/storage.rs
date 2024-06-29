//! Key-value store with optional per-key expiry.
//!
//! The previous version indexed values by their insertion timestamp in a
//! BTreeMap, so two SETs landing in the same clock tick overwrote each
//! other's values, and overwriting a key leaked the old entry.

use std::collections::HashMap;
use std::hash::Hash;
use std::time::{Duration, Instant};

#[derive(Debug)]
struct Entry<V> {
    value: V,
    /// `None` means the key never expires. Uses `Instant` (monotonic) so a
    /// wall-clock jump can't expire or revive keys.
    expires_at: Option<Instant>,
}

#[derive(Debug)]
pub struct Storage<K, V> {
    map: HashMap<K, Entry<V>>,
}

impl<K: Eq + Hash, V> Storage<K, V> {
    pub fn new() -> Self {
        Self { map: HashMap::new() }
    }

    pub fn set(&mut self, key: K, value: V, ttl: Option<Duration>) {
        // A TTL too large to represent is treated as "never expires".
        let expires_at = ttl.and_then(|ttl| Instant::now().checked_add(ttl));
        self.map.insert(key, Entry { value, expires_at });
    }

    /// Expired keys are removed lazily, when they are next read.
    pub fn get(&mut self, key: &K) -> Option<&V> {
        let expired = match self.map.get(key) {
            None => return None,
            Some(entry) => entry.expires_at.map_or(false, |t| Instant::now() >= t),
        };
        if expired {
            self.map.remove(key);
            return None;
        }
        self.map.get(key).map(|entry| &entry.value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn set_get_overwrite_and_expire() {
        let mut s = Storage::new();
        s.set("a", 1, None);
        s.set("b", 2, None);
        s.set("a", 3, None);
        assert_eq!(s.get(&"a"), Some(&3));
        assert_eq!(s.get(&"b"), Some(&2));

        s.set("t", 4, Some(Duration::from_millis(20)));
        assert_eq!(s.get(&"t"), Some(&4));
        std::thread::sleep(Duration::from_millis(30));
        assert_eq!(s.get(&"t"), None);
        assert_eq!(s.map.len(), 2);
    }
}
