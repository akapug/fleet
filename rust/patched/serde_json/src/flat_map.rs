//! The ordered map under [`crate::Map`]: fleet's own part of this patched copy.
//!
//! A `BTreeMap<String, Value>` takes a node of 632 bytes for its first entry, and most JSON objects have two to ten of
//! 56 bytes each. Up to [`FLAT_MAX`] entries are kept in one sorted `Vec`; a larger map is the `BTreeMap` it always
//! was, so an insert never moves more than `FLAT_MAX` entries. Order, equality, hash and every answer are those of a
//! `BTreeMap`.

use alloc::boxed::Box;
use alloc::collections::{btree_map, BTreeMap};
use alloc::vec::{self, Vec};
use core::borrow::Borrow;
use core::fmt::{self, Debug};
use core::hash::{Hash, Hasher};
use core::iter::FusedIterator;
use core::{mem, slice};

/// The most entries kept flat.
const FLAT_MAX: usize = 64;

pub enum FlatMap<K, V> {
    Flat(Vec<(K, V)>),
    // Boxed, so that the map is no larger than the `BTreeMap` it replaces.
    Tree(Box<BTreeMap<K, V>>),
}
use FlatMap::{Flat, Tree};

fn find<K, V, Q>(items: &[(K, V)], key: &Q) -> Result<usize, usize>
where
    K: Borrow<Q>,
    Q: ?Sized + Ord,
{
    // Objects are mostly written in order: the next key goes last.
    match items.last() {
        Some((last, _)) if last.borrow() < key => Err(items.len()),
        _ => items.binary_search_by(|(have, _)| have.borrow().cmp(key)),
    }
}

impl<K, V> Default for FlatMap<K, V> {
    #[inline]
    fn default() -> Self {
        Flat(Vec::new())
    }
}

impl<K: Ord, V> FlatMap<K, V> {
    pub fn with_capacity(capacity: usize) -> Self {
        Flat(Vec::with_capacity(capacity.min(FLAT_MAX)))
    }

    /// Gives back what a map just read has no use for.
    pub fn shrink_to_fit(&mut self) {
        if let Flat(items) = self {
            items.shrink_to_fit();
        }
    }

    pub fn clear(&mut self) {
        match self {
            Flat(items) => items.clear(),
            Tree(_) => *self = Self::default(),
        }
    }

    pub fn get_key_value<Q>(&self, key: &Q) -> Option<(&K, &V)>
    where
        K: Borrow<Q>,
        Q: ?Sized + Ord,
    {
        match self {
            Flat(items) => find(items, key).ok().map(|at| (&items[at].0, &items[at].1)),
            Tree(tree) => tree.get_key_value(key),
        }
    }

    pub fn get<Q>(&self, key: &Q) -> Option<&V>
    where
        K: Borrow<Q>,
        Q: ?Sized + Ord,
    {
        self.get_key_value(key).map(|(_, value)| value)
    }

    pub fn contains_key<Q>(&self, key: &Q) -> bool
    where
        K: Borrow<Q>,
        Q: ?Sized + Ord,
    {
        self.get_key_value(key).is_some()
    }

    pub fn get_mut<Q>(&mut self, key: &Q) -> Option<&mut V>
    where
        K: Borrow<Q>,
        Q: ?Sized + Ord,
    {
        match self {
            Flat(items) => find(items, key).ok().map(|at| &mut items[at].1),
            Tree(tree) => tree.get_mut(key),
        }
    }

    pub fn insert(&mut self, key: K, value: V) -> Option<V> {
        match self.entry(key) {
            Entry::Occupied(mut entry) => Some(entry.insert(value)),
            Entry::Vacant(entry) => {
                entry.insert(value);
                None
            }
        }
    }

    pub fn remove_entry<Q>(&mut self, key: &Q) -> Option<(K, V)>
    where
        K: Borrow<Q>,
        Q: ?Sized + Ord,
    {
        match self {
            Flat(items) => find(items, key).ok().map(|at| items.remove(at)),
            Tree(tree) => tree.remove_entry(key),
        }
    }

    pub fn remove<Q>(&mut self, key: &Q) -> Option<V>
    where
        K: Borrow<Q>,
        Q: ?Sized + Ord,
    {
        self.remove_entry(key).map(|(_, value)| value)
    }

    pub fn append(&mut self, other: &mut Self) {
        self.extend(mem::take(other));
    }

    pub fn entry(&mut self, key: K) -> Entry<K, V> {
        let found = match self {
            Flat(items) => Some(find(items, &key)),
            Tree(_) => None,
        };
        match (self, found) {
            (Flat(items), Some(Ok(at))) => Entry::Occupied(OccupiedEntry::Flat { items, at }),
            (map, Some(Err(at))) => Entry::Vacant(VacantEntry::Flat { map, at, key }),
            (Tree(tree), _) => match tree.entry(key) {
                btree_map::Entry::Occupied(entry) => Entry::Occupied(OccupiedEntry::Tree(entry)),
                btree_map::Entry::Vacant(entry) => Entry::Vacant(VacantEntry::Tree(entry)),
            },
            (Flat(_), None) => unreachable!(),
        }
    }

    /// Puts `key` at `at`, its place in the sorted entries. A full `Vec` grows by what a small object needs next.
    fn place(&mut self, at: usize, key: K, value: V) -> &mut V {
        if let Flat(items) = self {
            if items.len() >= FLAT_MAX {
                *self = Tree(Box::new(mem::take(items).into_iter().collect()));
            }
        }
        match self {
            Flat(items) => {
                items.insert(at, (key, value));
                &mut items[at].1
            }
            Tree(tree) => tree.entry(key).or_insert(value),
        }
    }

    pub fn retain<F>(&mut self, mut keep: F)
    where
        F: FnMut(&K, &mut V) -> bool,
    {
        match self {
            Flat(items) => items.retain_mut(|(key, value)| keep(key, value)),
            Tree(tree) => tree.retain(keep),
        }
    }
}

impl<K, V> FlatMap<K, V> {
    pub fn len(&self) -> usize {
        match self {
            Flat(items) => items.len(),
            Tree(tree) => tree.len(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn iter(&self) -> Iter<K, V> {
        match self {
            Flat(items) => Iter::Flat(items.iter()),
            Tree(tree) => Iter::Tree(tree.iter()),
        }
    }

    pub fn iter_mut(&mut self) -> IterMut<K, V> {
        match self {
            Flat(items) => IterMut::Flat(items.iter_mut()),
            Tree(tree) => IterMut::Tree(tree.iter_mut()),
        }
    }

    pub fn keys(&self) -> Keys<K, V> {
        Keys(self.iter())
    }

    pub fn values(&self) -> Values<K, V> {
        Values(self.iter())
    }

    pub fn values_mut(&mut self) -> ValuesMut<K, V> {
        ValuesMut(self.iter_mut())
    }

    pub fn into_values(self) -> IntoValues<K, V> {
        IntoValues(self.into_iter())
    }
}

impl<K: Clone, V: Clone> Clone for FlatMap<K, V> {
    fn clone(&self) -> Self {
        match self {
            Flat(items) => Flat(items.clone()),
            Tree(tree) => Tree(tree.clone()),
        }
    }
}

impl<K: PartialEq, V: PartialEq> PartialEq for FlatMap<K, V> {
    fn eq(&self, other: &Self) -> bool {
        self.len() == other.len() && self.iter().eq(other.iter())
    }
}

impl<K: Hash, V: Hash> Hash for FlatMap<K, V> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        state.write_usize(self.len());
        for entry in self.iter() {
            entry.hash(state);
        }
    }
}

impl<K: Debug, V: Debug> Debug for FlatMap<K, V> {
    fn fmt(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.debug_map().entries(self.iter()).finish()
    }
}

impl<K: Ord, V> Extend<(K, V)> for FlatMap<K, V> {
    fn extend<T: IntoIterator<Item = (K, V)>>(&mut self, iter: T) {
        for (key, value) in iter {
            self.insert(key, value);
        }
    }
}

impl<K: Ord, V> FromIterator<(K, V)> for FlatMap<K, V> {
    fn from_iter<T: IntoIterator<Item = (K, V)>>(iter: T) -> Self {
        let mut map = Self::default();
        map.extend(iter);
        map.shrink_to_fit();
        map
    }
}

impl<K, V> IntoIterator for FlatMap<K, V> {
    type Item = (K, V);
    type IntoIter = IntoIter<K, V>;
    fn into_iter(self) -> IntoIter<K, V> {
        match self {
            Flat(items) => IntoIter::Flat(items.into_iter()),
            Tree(tree) => IntoIter::Tree((*tree).into_iter()),
        }
    }
}

pub enum Entry<'a, K, V> {
    Vacant(VacantEntry<'a, K, V>),
    Occupied(OccupiedEntry<'a, K, V>),
}

pub enum VacantEntry<'a, K, V> {
    Flat { map: &'a mut FlatMap<K, V>, at: usize, key: K },
    Tree(btree_map::VacantEntry<'a, K, V>),
}

impl<'a, K: Ord, V> VacantEntry<'a, K, V> {
    pub fn key(&self) -> &K {
        match self {
            VacantEntry::Flat { key, .. } => key,
            VacantEntry::Tree(entry) => entry.key(),
        }
    }

    pub fn insert(self, value: V) -> &'a mut V {
        match self {
            VacantEntry::Flat { map, at, key } => map.place(at, key, value),
            VacantEntry::Tree(entry) => entry.insert(value),
        }
    }
}

pub enum OccupiedEntry<'a, K, V> {
    Flat { items: &'a mut Vec<(K, V)>, at: usize },
    Tree(btree_map::OccupiedEntry<'a, K, V>),
}

impl<'a, K: Ord, V> OccupiedEntry<'a, K, V> {
    pub fn key(&self) -> &K {
        match self {
            OccupiedEntry::Flat { items, at } => &items[*at].0,
            OccupiedEntry::Tree(entry) => entry.key(),
        }
    }

    pub fn get(&self) -> &V {
        match self {
            OccupiedEntry::Flat { items, at } => &items[*at].1,
            OccupiedEntry::Tree(entry) => entry.get(),
        }
    }

    pub fn get_mut(&mut self) -> &mut V {
        match self {
            OccupiedEntry::Flat { items, at } => &mut items[*at].1,
            OccupiedEntry::Tree(entry) => entry.get_mut(),
        }
    }

    pub fn into_mut(self) -> &'a mut V {
        match self {
            OccupiedEntry::Flat { items, at } => &mut items[at].1,
            OccupiedEntry::Tree(entry) => entry.into_mut(),
        }
    }

    pub fn insert(&mut self, value: V) -> V {
        mem::replace(self.get_mut(), value)
    }

    pub fn remove_entry(self) -> (K, V) {
        match self {
            OccupiedEntry::Flat { items, at } => items.remove(at),
            OccupiedEntry::Tree(entry) => entry.remove_entry(),
        }
    }

    pub fn remove(self) -> V {
        self.remove_entry().1
    }
}

#[derive(Debug)]
pub enum Iter<'a, K, V> {
    Flat(slice::Iter<'a, (K, V)>),
    Tree(btree_map::Iter<'a, K, V>),
}

impl<'a, K, V> Clone for Iter<'a, K, V> {
    fn clone(&self) -> Self {
        match self {
            Iter::Flat(iter) => Iter::Flat(iter.clone()),
            Iter::Tree(iter) => Iter::Tree(iter.clone()),
        }
    }
}

#[derive(Debug)]
pub enum IterMut<'a, K, V> {
    Flat(slice::IterMut<'a, (K, V)>),
    Tree(btree_map::IterMut<'a, K, V>),
}

#[derive(Debug)]
pub enum IntoIter<K, V> {
    Flat(vec::IntoIter<(K, V)>),
    Tree(btree_map::IntoIter<K, V>),
}

macro_rules! either_iterator {
    (($name:ident $($generics:tt)*) => $item:ty, $entry:pat => $out:expr) => {
        impl $($generics)* Iterator for $name $($generics)* {
            type Item = $item;
            #[inline]
            fn next(&mut self) -> Option<Self::Item> {
                match self {
                    $name::Flat(iter) => iter.next().map(|$entry| $out),
                    $name::Tree(iter) => iter.next(),
                }
            }
            #[inline]
            fn size_hint(&self) -> (usize, Option<usize>) {
                match self {
                    $name::Flat(iter) => iter.size_hint(),
                    $name::Tree(iter) => iter.size_hint(),
                }
            }
        }

        impl $($generics)* DoubleEndedIterator for $name $($generics)* {
            #[inline]
            fn next_back(&mut self) -> Option<Self::Item> {
                match self {
                    $name::Flat(iter) => iter.next_back().map(|$entry| $out),
                    $name::Tree(iter) => iter.next_back(),
                }
            }
        }

        impl $($generics)* ExactSizeIterator for $name $($generics)* {}
        impl $($generics)* FusedIterator for $name $($generics)* {}
    };
}

either_iterator!((Iter<'a, K, V>) => (&'a K, &'a V), (key, value) => (key, value));
either_iterator!((IterMut<'a, K, V>) => (&'a K, &'a mut V), (key, value) => (&*key, value));
either_iterator!((IntoIter<K, V>) => (K, V), entry => entry);

#[derive(Debug)]
pub struct Keys<'a, K, V>(Iter<'a, K, V>);

impl<'a, K, V> Clone for Keys<'a, K, V> {
    fn clone(&self) -> Self {
        Keys(self.0.clone())
    }
}

#[derive(Debug)]
pub struct Values<'a, K, V>(Iter<'a, K, V>);

impl<'a, K, V> Clone for Values<'a, K, V> {
    fn clone(&self) -> Self {
        Values(self.0.clone())
    }
}

#[derive(Debug)]
pub struct ValuesMut<'a, K, V>(IterMut<'a, K, V>);

#[derive(Debug)]
pub struct IntoValues<K, V>(IntoIter<K, V>);

macro_rules! half_iterator {
    (($name:ident $($generics:tt)*) => $item:ty, $half:tt) => {
        impl $($generics)* Iterator for $name $($generics)* {
            type Item = $item;
            #[inline]
            fn next(&mut self) -> Option<Self::Item> {
                self.0.next().map(|entry| entry.$half)
            }
            #[inline]
            fn size_hint(&self) -> (usize, Option<usize>) {
                self.0.size_hint()
            }
        }

        impl $($generics)* DoubleEndedIterator for $name $($generics)* {
            #[inline]
            fn next_back(&mut self) -> Option<Self::Item> {
                self.0.next_back().map(|entry| entry.$half)
            }
        }

        impl $($generics)* ExactSizeIterator for $name $($generics)* {}
        impl $($generics)* FusedIterator for $name $($generics)* {}
    };
}

half_iterator!((Keys<'a, K, V>) => &'a K, 0);
half_iterator!((Values<'a, K, V>) => &'a V, 1);
half_iterator!((ValuesMut<'a, K, V>) => &'a mut V, 1);
half_iterator!((IntoValues<K, V>) => V, 1);
