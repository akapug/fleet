//! A call from the bytes of its payload, as a test writes one. The duty is handed a payload already read ([`Call::new`]).
//! The library's own tests and the suite both mount this file; it stands in src/ because the export ships src/ alone.

use super::{Call, Event, InputError};

pub(crate) trait Decode: Sized {
    fn decode(event: Event, payload: &[u8]) -> Result<Self, InputError>;
}

impl Decode for Call {
    fn decode(event: Event, payload: &[u8]) -> Result<Self, InputError> {
        Call::new(event, serde_json::from_slice::<serde_json::Map<_, _>>(payload).expect("a payload is one JSON object"))
    }
}
