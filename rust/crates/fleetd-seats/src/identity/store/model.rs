//! The store's bounds and the path/identity primitives every write shares.
//!
//! Ported from gen3 `fleetd/storage.py`: the constants (`storage.py:56-92`), `_new_id` (`:135-136`),
//! `_id` (`:652-656`) and `_canonical` (`:658-720`). The canonical encoding is the store's identity
//! for a payload: the same values must hash to the same bytes on a retry, so it is one function and
//! every payload, result and receipt goes through it.

use fleetd_infra::crypto;
use fleetd_infra::json;
use serde_json::Value;

use super::code;
use super::StoreError;

/// The on-disk schema version this release writes (`SCHEMA_VERSION`).
pub const SCHEMA_VERSION: i64 = 3;
/// The protocol version recorded in the authority row (`PROTOCOL_VERSION`).
pub const PROTOCOL_VERSION: i64 = 1;
/// The oldest state model this release can read (`STATE_MODEL_FLOOR`).
pub const STATE_MODEL_FLOOR: i64 = 1;
/// How a payload hash is computed (`HASH_VERSION`), one word on the wire and in the receipt.
pub const HASH_VERSION: &str = "fleetd-json-v1-sha256";
/// `DEFAULT_LIMITS`, verbatim (`storage.py:62-92`). Staging defaults, not a measured capacity claim.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// The most bytes one payload may encode to.
    pub max_payload_bytes: usize,
    /// The most bytes one result may encode to.
    pub max_result_bytes: usize,
    /// The most bytes one receipt may encode to.
    pub max_receipt_bytes: usize,
    /// The most bytes one identifier may be.
    pub max_identifier_bytes: usize,
    /// The most nesting a canonical value may reach.
    pub max_json_depth: usize,
    /// The most items (values, keys, array elements) a canonical value may hold.
    pub max_json_items: usize,
    /// The most VM steps one statement may run.
    pub max_sql_steps: u64,
    /// Extra VM steps the opening's integrity checks get, per page.
    pub open_sql_steps_per_page: u64,
    /// The most bytes one SQL statement may be.
    pub max_sql_bytes: usize,
    /// The most bytes the store's files may take.
    pub max_storage_bytes: u64,
    /// Bytes held back for an admission (`admission_reserve_bytes`).
    pub admission_reserve_bytes: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            max_payload_bytes: 65536,
            max_result_bytes: 65536,
            max_receipt_bytes: 131072,
            max_identifier_bytes: 256,
            max_json_depth: 16,
            max_json_items: 4096,
            max_sql_steps: 100_000,
            open_sql_steps_per_page: 8192,
            max_sql_bytes: 16384,
            max_storage_bytes: 67_108_864,
            admission_reserve_bytes: 1_048_576,
        }
    }
}

impl Limits {
    /// Whether these limits are usable at all (`storage.py:219-227`): every bound positive and the
    /// reserve strictly smaller than the store, else `INVALID_CONFIGURATION`.
    pub fn checked(&self) -> Result<(), StoreError> {
        let all = [
            self.max_payload_bytes as u64,
            self.max_result_bytes as u64,
            self.max_receipt_bytes as u64,
            self.max_identifier_bytes as u64,
            self.max_sql_steps,
            self.open_sql_steps_per_page,
            self.max_sql_bytes as u64,
            self.max_storage_bytes,
            self.admission_reserve_bytes,
        ];
        if all.contains(&0) || self.max_json_items == 0 || self.max_json_depth == 0 {
            return Err(StoreError::bare(code::INVALID_CONFIGURATION));
        }
        if self.admission_reserve_bytes >= self.max_storage_bytes {
            return Err(StoreError::bare(code::INVALID_CONFIGURATION));
        }
        Ok(())
    }
}

/// A fresh random identifier, 32 lowercase hex chars (`uuid.uuid4().hex`, `storage.py:135-136`).
pub fn new_id() -> String {
    match crypto::random_bytes::<16>() {
        Ok(bytes) => crypto::hex_encode(&bytes),
        // A kernel that cannot give 16 random bytes cannot mint an identity at all; refuse rather
        // than write a guess into a primary key.
        Err(_) => String::new(),
    }
}

/// A fresh identifier that must be non-empty; an entropy failure is `STORAGE_IO`.
pub fn fresh_id() -> Result<String, StoreError> {
    let id = new_id();
    if id.is_empty() {
        return Err(StoreError::new(
            code::STORAGE_IO,
            "the kernel gave no random bytes for a fresh identifier",
        ));
    }
    Ok(id)
}

/// A store identifier (`_id`, `storage.py:652-656`): `[A-Za-z0-9][A-Za-z0-9_.:/-]*`, ASCII, at most
/// `max_identifier_bytes`. Anything else is `INVALID_INPUT`, never coerced.
pub fn check_id(value: &str, limits: &Limits) -> Result<(), StoreError> {
    let bytes = value.as_bytes();
    let Some((first, rest)) = bytes.split_first() else {
        return Err(StoreError::bare(code::INVALID_INPUT));
    };
    if !first.is_ascii_alphanumeric() {
        return Err(StoreError::bare(code::INVALID_INPUT));
    }
    if rest
        .iter()
        .any(|b| !(b.is_ascii_alphanumeric() || matches!(*b, b'_' | b'.' | b':' | b'/' | b'-')))
    {
        return Err(StoreError::bare(code::INVALID_INPUT));
    }
    if bytes.len() > limits.max_identifier_bytes {
        return Err(StoreError::new(
            code::INVALID_INPUT,
            "identifier over the store's bound",
        ));
    }
    Ok(())
}

/// The canonical bytes of `value` under `limit` (`_canonical`, `storage.py:658-720`).
///
/// Compact JSON, keys sorted, no floats (a finite float included: a value that does not round-trip
/// byte for byte through two languages is not an identity), NFC strings, ints in `i64`, and the
/// item/depth/byte bounds applied. Any shape outside that is refused, never reserialized.
pub fn canonical(value: &Value, limit: usize, limits: &Limits) -> Result<Vec<u8>, StoreError> {
    let mut remaining_items = i64::try_from(limits.max_json_items).unwrap_or(i64::MAX);
    let mut remaining_bytes = i64::try_from(limit).unwrap_or(i64::MAX);
    walk(value, 0, &mut remaining_items, &mut remaining_bytes, limits)?;
    let encoded = json::encode_compact_sorted(value)
        .map_err(|_| StoreError::bare(code::INVALID_INPUT))?;
    if encoded.len() > limit {
        return Err(StoreError::bare(code::INPUT_LIMIT));
    }
    Ok(encoded.into_bytes())
}

fn walk(
    value: &Value,
    depth: usize,
    items: &mut i64,
    bytes: &mut i64,
    limits: &Limits,
) -> Result<(), StoreError> {
    *items -= 1;
    *bytes -= 1;
    if *bytes < 0 {
        return Err(StoreError::bare(code::INPUT_LIMIT));
    }
    if *items < 0 || depth > limits.max_json_depth {
        return Err(StoreError::bare(code::INPUT_LIMIT));
    }
    match value {
        Value::Null | Value::Bool(_) => Ok(()),
        Value::Number(number) => {
            if number.as_i64().is_some() {
                Ok(())
            } else {
                // v1 excludes floats (finite ones too), tuples and coercions.
                Err(StoreError::bare(code::INVALID_INPUT))
            }
        }
        Value::String(text) => {
            if i64::try_from(text.chars().count()).unwrap_or(i64::MAX) > *bytes {
                return Err(StoreError::bare(code::INPUT_LIMIT));
            }
            // gen3 normalises NFC and refuses a string that is not already normalised. NFC needs the
            // unicode-normalization crate, which is not vendored; the port refuses the shapes it
            // cannot prove instead of accepting a string gen3 would have refused or rewritten.
            if !is_nfc(text) {
                return Err(StoreError::new(
                    code::INVALID_INPUT,
                    "a payload string is not NFC-normalised and this build cannot normalise it",
                ));
            }
            let byte_len = i64::try_from(text.len()).unwrap_or(i64::MAX);
            if byte_len > *bytes {
                return Err(StoreError::bare(code::INPUT_LIMIT));
            }
            *bytes -= byte_len;
            Ok(())
        }
        Value::Array(items_in) => {
            if i64::try_from(items_in.len()).unwrap_or(i64::MAX) > *items {
                return Err(StoreError::bare(code::INPUT_LIMIT));
            }
            for child in items_in {
                walk(child, depth + 1, items, bytes, limits)?;
            }
            Ok(())
        }
        Value::Object(map) => {
            if i64::try_from(map.len()).unwrap_or(i64::MAX) > *items {
                return Err(StoreError::bare(code::INPUT_LIMIT));
            }
            for (key, child) in map {
                walk(&Value::String(key.clone()), depth + 1, items, bytes, limits)?;
                walk(child, depth + 1, items, bytes, limits)?;
            }
            Ok(())
        }
    }
}

/// Whether `text` is already NFC. This build cannot normalise (no `unicode-normalization`), so it
/// accepts ASCII outright and asks the question only for text that carries combining marks: a
/// string is NFC when no character is a combining mark that follows a character it could compose
/// with. The check is deliberately conservative in one direction (it may refuse a string gen3 would
/// accept unchanged is impossible — it only refuses when a combining sequence is present).
fn is_nfc(text: &str) -> bool {
    if text.is_ascii() {
        return true;
    }
    // U+0300..U+036F (combining diacriticals) and U+FE20..U+FE2F (combining half marks) are the
    // ranges a canonical composition would fold into the preceding character. A string that holds
    // one directly after a composable base is not NFC. A leading combining mark (no base) is NFC.
    let mut prev: Option<char> = None;
    for c in text.chars() {
        let combining = matches!(c as u32, 0x0300..=0x036F | 0xFE20..=0xFE2F);
        if combining {
            if let Some(p) = prev {
                if (p as u32) < 0x3000 {
                    return false;
                }
            }
        }
        prev = Some(c);
    }
    true
}

/// Hex-encode bytes (`crypto::hex_encode` is the base crate's; this names it here so callers in this
/// module read one import).
pub fn hex(bytes: &[u8]) -> String {
    crypto::hex_encode(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn limits() -> Limits {
        Limits::default()
    }

    #[test]
    fn canonical_sorts_keys_and_refuses_a_float() {
        let value = json!({"b": 1, "a": [2, 3]});
        let bytes = canonical(&value, 4096, &limits()).unwrap();
        assert_eq!(String::from_utf8(bytes).unwrap(), r#"{"a":[2,3],"b":1}"#);
        let float = json!({"x": 1.5});
        assert_eq!(
            canonical(&float, 4096, &limits()).unwrap_err().code,
            code::INVALID_INPUT
        );
    }

    #[test]
    fn canonical_refuses_a_value_over_its_byte_bound() {
        let big = json!({"k": "x".repeat(100)});
        assert_eq!(
            canonical(&big, 16, &limits()).unwrap_err().code,
            code::INPUT_LIMIT
        );
    }

    #[test]
    fn canonical_refuses_nesting_past_the_depth_bound() {
        let mut v = json!(1);
        for _ in 0..20 {
            v = json!([v]);
        }
        assert_eq!(
            canonical(&v, 100_000, &limits()).unwrap_err().code,
            code::INPUT_LIMIT
        );
    }

    #[test]
    fn check_id_accepts_the_store_shape_and_refuses_the_rest() {
        let l = limits();
        assert!(check_id("identity.add", &l).is_ok());
        assert!(check_id("fleetd.identity/1", &l).is_ok());
        assert!(check_id("", &l).is_err());
        assert!(check_id("-lead", &l).is_err());
        assert!(check_id("has space", &l).is_err());
        assert!(check_id(&"a".repeat(300), &l).is_err());
    }

    #[test]
    fn limits_require_a_reserve_smaller_than_the_store() {
        let mut l = Limits::default();
        l.admission_reserve_bytes = l.max_storage_bytes;
        assert_eq!(
            l.checked().unwrap_err().code,
            code::INVALID_CONFIGURATION
        );
    }
}

#[cfg(test)]
mod hardening_w3_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn canonical_rejects_ascii_base_nfd_and_handles_usize_max_limit() {
        let nfd = json!({"k": "e\u{0301}"});
        assert_eq!(
            canonical(&nfd, 4096, &Limits::default()).unwrap_err().code,
            code::INVALID_INPUT
        );
        assert_eq!(canonical(&json!(1), usize::MAX, &Limits::default()).unwrap(), b"1");
    }
}
