//! The one memory of files read: at most so many files and bytes, the longest unused goes first.

use std::borrow::Borrow;
use std::collections::HashMap;
use std::hash::Hash;

/// One kept file: its value, the bytes it counts, and when it was last used.
struct Entry<V> {
    value: V,
    bytes: usize,
    last_used: u64,
}

/// At most `max_files` files and `max_bytes` bytes kept; the longest unused goes first.
pub struct ByteCache<K, V>
where
    K: Hash + Eq + Clone,
{
    max_files: usize,
    max_bytes: usize,
    tick: u64,
    bytes: usize,
    entries: HashMap<K, Entry<V>>,
}

impl<K, V> ByteCache<K, V>
where
    K: Hash + Eq + Clone,
{
    pub fn new(max_files: usize, max_bytes: usize) -> Self {
        Self { max_files, max_bytes, tick: 0, bytes: 0, entries: HashMap::new() }
    }

    /// The value kept for `key`, marking the entry as used.
    pub fn get<Q>(&mut self, key: &Q) -> Option<&V>
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        let entry = self.entries.get_mut(key)?;
        self.tick = self.tick.wrapping_add(1);
        entry.last_used = self.tick;
        Some(&entry.value)
    }

    /// The value kept for `key` without marking it as used (a stamp check that must not touch use).
    pub fn peek<Q>(&self, key: &Q) -> Option<&V>
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        self.entries.get(key).map(|e| &e.value)
    }

    /// Every kept entry, key and value, for a reader that collects the whole memory.
    pub fn iter(&self) -> impl Iterator<Item = (&K, &V)> {
        self.entries.iter().map(|(k, e)| (k, &e.value))
    }

    /// How many files are kept, the bytes they count, and the budgets it was made with — for the
    /// test-only censuses that report what a memory holds.
    #[cfg(test)]
    pub fn census(&self) -> (usize, usize, usize, usize) {
        (self.entries.len(), self.bytes, self.max_files, self.max_bytes)
    }

    /// Put `value` in for `key`, counting `bytes`. A value larger than the whole budget is not kept
    /// and its old one goes; the entry just put in is the last to go.
    pub fn insert(&mut self, key: K, value: V, bytes: usize) {
        if bytes > self.max_bytes {
            self.remove(&key);
            return;
        }
        self.remove(&key);
        self.tick = self.tick.wrapping_add(1);
        self.bytes = self.bytes.saturating_add(bytes);
        self.entries.insert(key, Entry { value, bytes, last_used: self.tick });
        self.evict_over_budget();
    }

    /// Take `key` out, giving its bytes back to the budget.
    pub fn remove<Q>(&mut self, key: &Q)
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        if let Some(old) = self.entries.remove(key) {
            self.bytes = self.bytes.saturating_sub(old.bytes);
        }
    }

    /// Change the value kept for `key` in place; `change` says the value's new size, which is counted
    /// anew. The entry is marked as used. One larger than the whole budget is not kept and its old one
    /// goes; the entry just changed is the last to go.
    pub fn update_in_place<Q>(&mut self, key: &Q, change: impl FnOnce(&mut V) -> usize)
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        let Some(entry) = self.entries.get_mut(key) else { return };
        self.tick = self.tick.wrapping_add(1);
        entry.last_used = self.tick;
        let old = entry.bytes;
        let new = change(&mut entry.value);
        entry.bytes = new;
        self.bytes = self.bytes.saturating_sub(old).saturating_add(new);
        if new > self.max_bytes {
            self.remove(key);
        } else {
            self.evict_over_budget();
        }
    }

    /// Make room: the longest unused goes first. The entry just put in or changed holds the newest
    /// tick, so it is the last to go.
    fn evict_over_budget(&mut self) {
        while self.entries.len() > self.max_files || self.bytes > self.max_bytes {
            let Some(victim) = self
                .entries
                .iter()
                .min_by_key(|(_, e)| e.last_used)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            if let Some(old) = self.entries.remove(&victim) {
                self.bytes = self.bytes.saturating_sub(old.bytes);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The longest unused goes first, a value that grew counts anew, one too large is not kept.
    #[test]
    fn the_rule_of_the_memory() {
        let mut c = ByteCache::<u8, String>::new(2, 10);
        c.insert(1, "ab".into(), 2);
        c.insert(2, "cd".into(), 2);
        c.get(&2);
        c.insert(3, "x".into(), 1);
        assert_eq!(c.peek(&1), None, "the longest unused goes first");
        c.update_in_place(&2, |v| { v.push_str("ef"); 4 });
        assert_eq!(c.peek(&2), Some(&"cdef".to_string()), "a value that grew counts anew");
        c.insert(2, "z".into(), 99);
        assert_eq!(c.peek(&2), None, "one too large is not kept and its old one goes");
    }
}