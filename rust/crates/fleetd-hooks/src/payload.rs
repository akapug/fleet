//! One hook call's payload: read once, then shared. A Write's content or a Read's answer rides in it whole, so a
//! copy for the call, one for its facts, one for each fact another duty serves and one for its settlement were each
//! paid again on every big call. A clone here is a handle; a holder that changes it takes its own copy first, if
//! another holds it.

use std::fmt;
use std::io::{self, BufWriter, Write};
use std::ops::{Deref, DerefMut};
use std::sync::{Arc, OnceLock};

use fleetd_infra::crypto::Sha256Running;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Map, Value};

use crate::Object;

#[derive(Clone)]
pub struct Payload(Arc<Held>);

#[derive(Clone)]
struct Held {
    /// Always an object ([`Payload::from`] is the one way in).
    value: Value,
    digest: OnceLock<Option<String>>,
}

/// Hashes what is written to it: a digest needs the encoding's bytes one after the other, never the whole of it at once.
struct Hashing(Sha256Running);

impl Write for Hashing {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.update(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// The members that hold what a tool was given and what it answered.
const BODIES: [&str; 2] = ["tool_input", "tool_response"];

impl Payload {
    /// The payload as a JSON value, for a reader that takes one.
    pub fn value(&self) -> &Value {
        &self.0.value
    }

    /// The first 16 hex of the sha256 of its compact JSON, encoded once however many ask; none when it does not encode.
    pub fn digest(&self) -> Option<&str> {
        self.0
            .digest
            .get_or_init(|| {
                let mut into = BufWriter::new(Hashing(Sha256Running::new()));
                serde_json::to_writer(&mut into, &self.0.value).ok()?;
                Some(into.into_inner().ok()?.0.hexdigest()[..16].to_string())
            })
            .as_deref()
    }

    /// Its own members, less what the tool was given and answered: what names the call, small whatever the tool moved.
    pub fn heading(&self) -> Object {
        self.iter().filter(|(k, _)| !BODIES.contains(&k.as_str())).map(|(k, v)| (k.clone(), v.clone())).collect()
    }
}

impl From<Object> for Payload {
    fn from(map: Object) -> Self {
        Self(Arc::new(Held { value: Value::Object(map), digest: OnceLock::new() }))
    }
}

impl Default for Payload {
    fn default() -> Self {
        Map::new().into()
    }
}

impl Deref for Payload {
    type Target = Object;
    fn deref(&self) -> &Object {
        match &self.0.value {
            Value::Object(map) => map,
            _ => unreachable!("a payload is made from an object"),
        }
    }
}

impl DerefMut for Payload {
    fn deref_mut(&mut self) -> &mut Object {
        let held = Arc::make_mut(&mut self.0);
        held.digest = OnceLock::new();
        match &mut held.value {
            Value::Object(map) => map,
            _ => unreachable!("a payload is made from an object"),
        }
    }
}

impl fmt::Debug for Payload {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.value.fmt(f)
    }
}

impl PartialEq for Payload {
    fn eq(&self, other: &Self) -> bool {
        self.0.value == other.0.value
    }
}

impl Serialize for Payload {
    fn serialize<S: Serializer>(&self, to: S) -> Result<S::Ok, S::Error> {
        self.0.value.serialize(to)
    }
}

impl<'de> Deserialize<'de> for Payload {
    fn deserialize<D: Deserializer<'de>>(from: D) -> Result<Self, D::Error> {
        Object::deserialize(from).map(Self::from)
    }
}
