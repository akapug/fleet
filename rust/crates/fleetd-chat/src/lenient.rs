//! Lenient reads for the room, ledger and journal folds: a value of the wrong JSON type is a default, never a line that
//! does not parse. One visitor serves every such field; a type says only what it reads from a string, a truth value, a
//! list or an object.

use serde::de::{self, Deserialize, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use std::fmt;
use std::marker::PhantomData;

/// What a value reads as, by the JSON type it turns out to have. `other` is every type a reading does not name.
pub(crate) trait Soft<'de>: Sized {
    fn other() -> Self;
    fn text(_: &str) -> Self {
        Self::other()
    }
    /// A bool or a number, by whether it is true or nonzero.
    fn scalar(_truthy: bool) -> Self {
        Self::other()
    }
    fn list<A: SeqAccess<'de>>(mut s: A) -> Result<Self, A::Error> {
        while s.next_element::<IgnoredAny>()?.is_some() {}
        Ok(Self::other())
    }
    fn object<A: MapAccess<'de>>(mut m: A) -> Result<Self, A::Error> {
        while m.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
        Ok(Self::other())
    }
}

impl<'de> Soft<'de> for Option<String> {
    fn other() -> Self {
        None
    }
    fn text(v: &str) -> Self {
        Some(v.to_owned())
    }
}

pub(crate) struct Lenient<T>(pub T);

impl<'de, T: Soft<'de>> Deserialize<'de> for Lenient<T> {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V<T>(PhantomData<T>);
        impl<'de, T: Soft<'de>> Visitor<'de> for V<T> {
            type Value = T;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { f.write_str("any json value") }
            fn visit_str<E: de::Error>(self, v: &str) -> Result<T, E> { Ok(T::text(v)) }
            fn visit_bool<E: de::Error>(self, v: bool) -> Result<T, E> { Ok(T::scalar(v)) }
            fn visit_i64<E: de::Error>(self, v: i64) -> Result<T, E> { Ok(T::scalar(v != 0)) }
            fn visit_u64<E: de::Error>(self, v: u64) -> Result<T, E> { Ok(T::scalar(v != 0)) }
            fn visit_f64<E: de::Error>(self, v: f64) -> Result<T, E> { Ok(T::scalar(v != 0.0)) }
            fn visit_unit<E: de::Error>(self) -> Result<T, E> { Ok(T::other()) }
            fn visit_none<E: de::Error>(self) -> Result<T, E> { Ok(T::other()) }
            fn visit_seq<A: SeqAccess<'de>>(self, s: A) -> Result<T, A::Error> { T::list(s) }
            fn visit_map<A: MapAccess<'de>>(self, m: A) -> Result<T, A::Error> { T::object(m) }
        }
        d.deserialize_any(V(PhantomData)).map(Lenient)
    }
}
