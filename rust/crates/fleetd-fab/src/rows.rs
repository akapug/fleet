//! A keyed set of store records that remembers which of them a writer touched since the last commit, and how each
//! read before. The set gives a record out for writing only through a method that notes it, so a writer has nothing
//! to mark and nothing to forget.

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::borrow::Borrow;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};

/// Each touched key and its record as the last commit left it (None: there was none).
pub(crate) type Before<V> = BTreeMap<String, Option<V>>;

/// Reads go through the map it derefs to; there is no way to the map for writing.
#[derive(Debug)]
pub struct Rows<V> {
    held: BTreeMap<String, V>,
    before: Before<V>,
    /// This very set. A clone, a collected set and a read one are other sets, whose notes say nothing about this one's rows,
    /// so a store sees when its own was replaced as a whole.
    id: u64,
}

fn next_id() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

impl<V: Clone> Rows<V> {
    pub fn get_mut<Q: Ord + ?Sized>(&mut self, key: &Q) -> Option<&mut V> where String: Borrow<Q> {
        if !self.before.contains_key(key) {
            let (key, was) = self.held.get_key_value(key)?;
            self.before.insert(key.clone(), Some(was.clone()));
        }
        self.held.get_mut(key)
    }

    pub fn insert(&mut self, key: String, record: V) -> Option<V> {
        let was = self.held.insert(key.clone(), record);
        self.before.entry(key).or_insert_with(|| was.clone());
        was
    }

    pub fn remove<Q: Ord + ?Sized>(&mut self, key: &Q) -> Option<V> where String: Borrow<Q> {
        let (key, was) = self.held.remove_entry(key)?;
        self.before.entry(key).or_insert_with(|| Some(was.clone()));
        Some(was)
    }

    /// The records `wanted` accepts, for writing; the others stay untouched.
    pub fn matching_mut<'a>(&'a mut self, wanted: impl Fn(&V) -> bool + 'a) -> impl Iterator<Item = &'a mut V> + 'a {
        let before = &mut self.before;
        self.held.iter_mut().filter(move |(_, v)| wanted(v)).map(move |(k, v)| {
            if !before.contains_key(k) { before.insert(k.clone(), Some(v.clone())); }
            v
        })
    }

    pub(crate) fn id(&self) -> u64 { self.id }

    /// The records touched since the last call, each as it was before: what a commit has to look at.
    pub(crate) fn take_before(&mut self) -> Before<V> { std::mem::take(&mut self.before) }

    /// The keys touched since the last `take_before`.
    pub(crate) fn touched(&self) -> &Before<V> { &self.before }

    /// Note that `key` read `was` at the last commit, whatever was noted: the store found a change no writer noted.
    pub(crate) fn note(&mut self, key: String, was: Option<V>) { self.before.insert(key, was); }

    /// Drop the records `gone` accepts and note nothing: their rows stay in the database.
    pub(crate) fn forget(&mut self, mut gone: impl FnMut(&String, &V) -> bool) { self.held.retain(|k, v| !gone(k, v)); }

    /// Put each of these records back as it was.
    pub(crate) fn put_back(&mut self, before: Before<V>) {
        for (key, was) in before {
            match was { Some(v) => self.held.insert(key, v), None => self.held.remove(&key) };
        }
    }

    /// A change that goes past the notes, which no production code can make.
    #[cfg(test)]
    pub(crate) fn behind_its_back(&mut self) -> &mut BTreeMap<String, V> { &mut self.held }
}

impl<V> std::ops::Deref for Rows<V> {
    type Target = BTreeMap<String, V>;
    fn deref(&self) -> &Self::Target { &self.held }
}

impl<V> From<BTreeMap<String, V>> for Rows<V> {
    fn from(held: BTreeMap<String, V>) -> Self { Self { held, before: BTreeMap::new(), id: next_id() } }
}

impl<V> Default for Rows<V> {
    fn default() -> Self { BTreeMap::new().into() }
}

impl<V: Clone> Clone for Rows<V> {
    fn clone(&self) -> Self { self.held.clone().into() }
}

impl<V> FromIterator<(String, V)> for Rows<V> {
    fn from_iter<I: IntoIterator<Item = (String, V)>>(rows: I) -> Self { BTreeMap::from_iter(rows).into() }
}

impl<'a, V> IntoIterator for &'a Rows<V> {
    type Item = (&'a String, &'a V);
    type IntoIter = std::collections::btree_map::Iter<'a, String, V>;
    fn into_iter(self) -> Self::IntoIter { self.held.iter() }
}

impl<V> IntoIterator for Rows<V> {
    type Item = (String, V);
    type IntoIter = std::collections::btree_map::IntoIter<String, V>;
    fn into_iter(self) -> Self::IntoIter { self.held.into_iter() }
}

impl<V: Serialize> Serialize for Rows<V> {
    fn serialize<S: Serializer>(&self, to: S) -> Result<S::Ok, S::Error> { self.held.serialize(to) }
}

impl<'de, V: Deserialize<'de>> Deserialize<'de> for Rows<V> {
    fn deserialize<D: Deserializer<'de>>(from: D) -> Result<Self, D::Error> { BTreeMap::deserialize(from).map(Into::into) }
}
