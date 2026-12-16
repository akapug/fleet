//! Gen5 Duty 3 Slice 3: Ephemeral job-secret transport, sink guards, streaming
//! redaction, and `0600` atomic lifecycle (`fabd/jobsecrets.py`).
//!
//! Security invariant: raw secret values MUST NEVER appear in `Debug`, `Display`,
//! error strings, or log output. All secret-bearing containers redact explicitly.

use crate::base64_encode;
use fleetd_infra::crypto::hex_encode;
use fleetd_infra::fs::{open_no_follow, read_regular, replace_atomic, HeldDirectory, ReplaceOptions};
use fleetd_infra::json::decode_strict;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{self, Read};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

/// Minimum base64 alignment-core length matched without padding (`jobsecrets.py:111`).
const CORE_MIN: usize = 8;

/// Placeholder emitted in `Debug`/`Display` for secret-bearing values.
pub const DEBUG_REDACTED: &str = "[REDACTED]";

const RESERVED_ENV_PREFIXES: &[&str] = &["LD_", "PYTHON", "FAB_"];
const RESERVED_ENV_NAMES: &[&str] = &["PATH", "HOME", "BASH_ENV", "ENV", "SHELLOPTS"];

// ---------------------------------------------------------------------------
// Redacted secret containers & sink-only refusal error
// ---------------------------------------------------------------------------

/// Sink-only refusal (`jobsecrets.py:25`): carries only a closed reason code,
/// never a secret value, supplier exception, or filesystem path.
#[derive(Clone, PartialEq, Eq)]
pub struct SecretUnsafe {
    pub code: String,
}

impl SecretUnsafe {
    pub fn new(code: impl Into<String>) -> Self {
        Self { code: code.into() }
    }
}

impl fmt::Debug for SecretUnsafe {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SecretUnsafe")
            .field("code", &self.code)
            .finish()
    }
}

impl fmt::Display for SecretUnsafe {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.code)
    }
}

impl std::error::Error for SecretUnsafe {}

/// A single raw secret byte vector that redacts on `Debug`/`Display` and zeroes on `Drop`.
#[derive(Clone, PartialEq, Eq)]
pub struct SecretValue(Vec<u8>);

impl SecretValue {
    pub fn new(bytes: impl Into<Vec<u8>>) -> Self {
        Self(bytes.into())
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl fmt::Debug for SecretValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(DEBUG_REDACTED)
    }
}

impl fmt::Display for SecretValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(DEBUG_REDACTED)
    }
}

impl Drop for SecretValue {
    fn drop(&mut self) {
        self.0.fill(0);
        std::hint::black_box(&self.0);
    }
}

/// Ordered map of secret names to `SecretValue`. `Debug` and `Display` print key names only.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct SecretMap(BTreeMap<String, SecretValue>);

impl SecretMap {
    pub fn new() -> Self {
        Self(BTreeMap::new())
    }

    pub fn insert(&mut self, name: impl Into<String>, value: SecretValue) {
        self.0.insert(name.into(), value);
    }

    pub fn get(&self, name: &str) -> Option<&SecretValue> {
        self.0.get(name)
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn keys(&self) -> impl Iterator<Item = &str> {
        self.0.keys().map(String::as_str)
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, &SecretValue)> {
        self.0.iter().map(|(k, v)| (k.as_str(), v))
    }

    pub fn from_pairs<K: Into<String>, V: Into<Vec<u8>>>(
        pairs: impl IntoIterator<Item = (K, V)>,
    ) -> Self {
        let mut map = BTreeMap::new();
        for (k, v) in pairs {
            map.insert(k.into(), SecretValue::new(v));
        }
        Self(map)
    }
}

impl fmt::Debug for SecretMap {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let keys: Vec<&str> = self.0.keys().map(String::as_str).collect();
        f.debug_struct("SecretMap")
            .field("keys", &keys)
            .field("values", &DEBUG_REDACTED)
            .finish()
    }
}

impl fmt::Display for SecretMap {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "SecretMap({} redacted secrets)", self.0.len())
    }
}

/// Validated UTF-8 environment map for secret injection; `Debug`/`Display` redact all values.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct SecretEnv(BTreeMap<String, String>);

impl SecretEnv {
    pub fn get(&self, name: &str) -> Option<&str> {
        self.0.get(name).map(String::as_str)
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn keys(&self) -> impl Iterator<Item = &str> {
        self.0.keys().map(String::as_str)
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.0.iter().map(|(k, v)| (k.as_str(), v.as_str()))
    }
}

impl fmt::Debug for SecretEnv {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut map = f.debug_map();
        for key in self.0.keys() {
            map.entry(key, &DEBUG_REDACTED);
        }
        map.finish()
    }
}

impl fmt::Display for SecretEnv {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "SecretEnv({} redacted vars)", self.0.len())
    }
}

impl Drop for SecretEnv {
    fn drop(&mut self) {
        for val in self.0.values_mut() {
            // `clear` drops the bytes but leaves them in the heap: overwrite them first, keeping the
            // string valid (ASCII spaces are one byte each, so the capacity stays).
            val.replace_range(.., "");
            std::hint::black_box(&*val);
        }
    }
}

// ---------------------------------------------------------------------------
// Unbound default provider & custody refusal
// ---------------------------------------------------------------------------

/// Default unbound secret provider (`jobsecrets.py:29-34`): always refuses release.
#[derive(Debug, Clone, Copy, Default)]
pub struct UnboundProvider;

impl UnboundProvider {
    pub fn release_for_job(&self, _scope: &Value) -> Result<SecretMap, SecretUnsafe> {
        Err(SecretUnsafe::new("secret_authority_unbound"))
    }
}

/// Native custody refusal (`jobsecrets.py:316-323`).
pub fn require_payload_custody() -> Result<(), SecretUnsafe> {
    Err(SecretUnsafe::new("secret_payload_custody_unproven"))
}

// ---------------------------------------------------------------------------
// Name, key & environment validation
// ---------------------------------------------------------------------------

fn is_valid_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    if bytes.is_empty() {
        return false;
    }
    (bytes[0].is_ascii_alphabetic() || bytes[0] == b'_')
        && bytes[1..]
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'_')
}

/// Validate a secret key identifier (`[A-Za-z0-9][A-Za-z0-9._-]*`, not `.` or `..`).
pub fn validate_key(key: &str) -> Result<(), SecretUnsafe> {
    let bytes = key.as_bytes();
    if bytes.is_empty()
        || key == "."
        || key == ".."
        || !bytes[0].is_ascii_alphanumeric()
        || !bytes[1..]
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(SecretUnsafe::new("secret_job_invalid"));
    }
    Ok(())
}

/// Validate and sort requested secret environment variable names (`jobsecrets.py:36-44`).
pub fn validate_names<S: AsRef<str>>(values: &[S]) -> Result<Vec<String>, SecretUnsafe> {
    let mut seen = BTreeSet::new();
    for raw in values {
        let name = raw.as_ref();
        if !is_valid_name(name) || !seen.insert(name.to_owned()) {
            return Err(SecretUnsafe::new("secret_names_invalid"));
        }
        if RESERVED_ENV_PREFIXES.iter().any(|p| name.starts_with(p))
            || RESERVED_ENV_NAMES.contains(&name)
        {
            return Err(SecretUnsafe::new("secret_env_reserved"));
        }
    }
    Ok(seen.into_iter().collect())
}

/// Convert validated secret bytes into a UTF-8 environment map (rejects NUL or invalid UTF-8).
pub fn environment(values: &SecretMap) -> Result<SecretEnv, SecretUnsafe> {
    let names: Vec<&str> = values.keys().collect();
    validate_names(&names).map_err(|_| SecretUnsafe::new("secret_env_invalid"))?;
    let mut out = BTreeMap::new();
    for (name, secret) in values.iter() {
        let text = std::str::from_utf8(secret.as_bytes())
            .map_err(|_| SecretUnsafe::new("secret_env_invalid"))?;
        if text.contains('\0') {
            return Err(SecretUnsafe::new("secret_env_invalid"));
        }
        out.insert(name.to_owned(), text.to_owned());
    }
    Ok(SecretEnv(out))
}

// ---------------------------------------------------------------------------
// Strict RFC 4648 base64 (standard decode + URL-safe encode)
// ---------------------------------------------------------------------------

fn base64_urlsafe_encode(input: &[u8]) -> Vec<u8> {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = Vec::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0];
        let b1 = if chunk.len() > 1 { chunk[1] } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] } else { 0 };
        out.push(TABLE[(b0 >> 2) as usize]);
        out.push(TABLE[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize]);
        if chunk.len() > 1 {
            out.push(TABLE[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize]);
        } else {
            out.push(b'=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(b2 & 0x3f) as usize]);
        } else {
            out.push(b'=');
        }
    }
    out
}

pub(crate) fn base64_decode_strict(input: &str) -> Result<Vec<u8>, SecretUnsafe> {
    let bytes = input.as_bytes();
    if !bytes.len().is_multiple_of(4) {
        return Err(SecretUnsafe::new("secret_frame_invalid"));
    }
    let decode_char = |b: u8| -> Option<u8> {
        match b {
            b'A'..=b'Z' => Some(b - b'A'),
            b'a'..=b'z' => Some(b - b'a' + 26),
            b'0'..=b'9' => Some(b - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    };
    let mut out = Vec::with_capacity((bytes.len() / 4) * 3);
    let total_chunks = bytes.len() / 4;
    for (idx, chunk) in bytes.as_chunks::<4>().0.iter().enumerate() {
        let is_last = idx + 1 == total_chunks;
        let pad = chunk.iter().rev().take_while(|&&b| b == b'=').count();
        if pad > 2 || (pad > 0 && !is_last) {
            return Err(SecretUnsafe::new("secret_frame_invalid"));
        }
        let v0 = decode_char(chunk[0]).ok_or_else(|| SecretUnsafe::new("secret_frame_invalid"))?;
        let v1 = decode_char(chunk[1]).ok_or_else(|| SecretUnsafe::new("secret_frame_invalid"))?;
        out.push((v0 << 2) | (v1 >> 4));
        if pad == 2 {
            if chunk[2] != b'=' || (v1 & 0x0f) != 0 {
                return Err(SecretUnsafe::new("secret_frame_invalid"));
            }
        } else {
            let v2 =
                decode_char(chunk[2]).ok_or_else(|| SecretUnsafe::new("secret_frame_invalid"))?;
            out.push((v1 << 4) | (v2 >> 2));
            if pad == 1 {
                if (v2 & 0x03) != 0 {
                    return Err(SecretUnsafe::new("secret_frame_invalid"));
                }
            } else {
                let v3 = decode_char(chunk[3])
                    .ok_or_else(|| SecretUnsafe::new("secret_frame_invalid"))?;
                out.push((v2 << 6) | v3);
            }
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Binary frame encoding & decoding (`jobsecrets.py:56-97`)
// ---------------------------------------------------------------------------

/// Encode a `SecretMap` as a 4-byte BE length-prefixed JSON object of base64 strings.
pub fn encode(
    values: &SecretMap,
    max_frame: usize,
    max_value: usize,
) -> Result<Vec<u8>, SecretUnsafe> {
    let names: Vec<&str> = values.keys().collect();
    validate_names(&names)?;
    let mut encoded: BTreeMap<&str, Vec<u8>> = BTreeMap::new();
    for (name, val) in values.iter() {
        if val.len() > max_value {
            return Err(SecretUnsafe::new("secret_value_invalid"));
        }
        encoded.insert(name, base64_encode(val.as_bytes()).into_bytes());
    }
    // The JSON holds the bodies as STRINGS (gen3's shape), read from the zeroable byte vectors.
    let view: BTreeMap<&str, &str> = encoded
        .iter()
        .map(|(name, body)| (*name, std::str::from_utf8(body).unwrap_or_default()))
        .collect();
    let mut raw = serde_json::to_vec(&view).map_err(|_| SecretUnsafe::new("secret_frame_invalid"))?;
    // The base64 bodies are the secret in another alphabet: zero them and the JSON bytes once copied.
    for body in encoded.values_mut() {
        zero_bytes(body);
    }
    if raw.len() > max_frame {
        zero_bytes(&mut raw);
        return Err(SecretUnsafe::new("secret_frame_limit"));
    }
    let len_u32 =
        u32::try_from(raw.len()).map_err(|_| SecretUnsafe::new("secret_frame_limit"))?;
    let mut frame = Vec::with_capacity(4 + raw.len());
    frame.extend_from_slice(&len_u32.to_be_bytes());
    frame.extend_from_slice(&raw);
    zero_bytes(&mut raw);
    Ok(frame)
}

/// Overwrite a Vec's bytes in place, so a dropped intermediate holds no secret (the crate forbids
/// `unsafe`, so a String is carried as its bytes instead of being zeroed through `as_bytes_mut`).
fn zero_bytes(bytes: &mut Vec<u8>) {
    bytes.fill(0);
    std::hint::black_box(&*bytes);
}

fn read_exact_frame<R: Read>(reader: &mut R, size: usize) -> Result<Vec<u8>, SecretUnsafe> {
    let mut buf = vec![0u8; size];
    let mut read = 0;
    while read < size {
        let n = reader
            .read(&mut buf[read..])
            .map_err(|_| SecretUnsafe::new("secret_frame_truncated"))?;
        if n == 0 {
            return Err(SecretUnsafe::new("secret_frame_truncated"));
        }
        read += n;
    }
    Ok(buf)
}

/// Decode a length-prefixed secret frame, enforcing strict JSON (no duplicate keys),
/// exact expected scope names, strict base64, and frame/value size limits.
pub fn decode<R: Read>(
    mut reader: R,
    expected: &[&str],
    max_frame: usize,
    max_value: usize,
) -> Result<SecretMap, SecretUnsafe> {
    let header = read_exact_frame(&mut reader, 4)?;
    let size = u32::from_be_bytes([header[0], header[1], header[2], header[3]]) as usize;
    if size > max_frame {
        return Err(SecretUnsafe::new("secret_frame_limit"));
    }
    let payload = read_exact_frame(&mut reader, size)?;
    let doc = decode_strict(&payload).map_err(|_| SecretUnsafe::new("secret_frame_invalid"))?;
    let obj = doc
        .as_object()
        .ok_or_else(|| SecretUnsafe::new("secret_scope_mismatch"))?;
    let got_keys: Vec<&str> = obj.keys().map(String::as_str).collect();
    if validate_names(&got_keys)? != validate_names(expected)? {
        return Err(SecretUnsafe::new("secret_scope_mismatch"));
    }
    let mut result = SecretMap::new();
    for (name, raw_val) in obj {
        let b64 = raw_val
            .as_str()
            .ok_or_else(|| SecretUnsafe::new("secret_frame_invalid"))?;
        let decoded = base64_decode_strict(b64)?;
        if decoded.len() > max_value {
            return Err(SecretUnsafe::new("secret_value_limit"));
        }
        result.insert(name.clone(), SecretValue::new(decoded));
    }
    Ok(result)
}

// ---------------------------------------------------------------------------
// Secret forms, base64 alignment cores & streaming Redactor
// ---------------------------------------------------------------------------

fn base64_cores(value: &[u8]) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    for urlsafe in [false, true] {
        for lead in 0..3usize {
            let mut buf = Vec::with_capacity(lead + value.len());
            buf.resize(lead, 0);
            buf.extend_from_slice(value);
            let encoded = if urlsafe {
                base64_urlsafe_encode(&buf)
            } else {
                base64_encode(&buf).into_bytes()
            };
            let start = if lead > 0 { 4 } else { 0 };
            let end = 4 * ((lead + value.len()) / 3);
            if end > start && end - start >= CORE_MIN {
                out.push(encoded[start..end].to_vec());
            }
        }
    }
    out
}

fn percent_encode_all(value: &[u8]) -> Vec<u8> {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = Vec::with_capacity(value.len() * 3);
    for &b in value {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b);
        } else {
            out.push(b'%');
            out.push(HEX[(b >> 4) as usize]);
            out.push(HEX[(b & 0x0f) as usize]);
        }
    }
    out
}

fn sort_dedup_patterns(set: BTreeSet<Vec<u8>>) -> Vec<Vec<u8>> {
    let mut v: Vec<Vec<u8>> = set.into_iter().collect();
    v.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    v
}

fn encoded_forms(values: &SecretMap) -> Vec<Vec<u8>> {
    let mut set = BTreeSet::new();
    for (_, secret) in values.iter() {
        let bytes = secret.as_bytes();
        if !bytes.is_empty() {
            set.insert(base64_encode(bytes).into_bytes());
            set.insert(base64_urlsafe_encode(bytes));
            for core in base64_cores(bytes) {
                set.insert(core);
            }
        }
    }
    sort_dedup_patterns(set)
}

fn all_forms(values: &SecretMap) -> Vec<Vec<u8>> {
    let mut set: BTreeSet<Vec<u8>> = encoded_forms(values).into_iter().collect();
    for (_, secret) in values.iter() {
        let bytes = secret.as_bytes();
        if !bytes.is_empty() {
            set.insert(bytes.to_vec());
            let hex_lower = hex_encode(bytes);
            let hex_upper = hex_lower.to_ascii_uppercase();
            set.insert(hex_lower.into_bytes());
            set.insert(hex_upper.into_bytes());
            set.insert(percent_encode_all(bytes));
        }
    }
    sort_dedup_patterns(set)
}

/// Fast multi-pattern matcher indexed by first byte (linear scan for streaming & bulk logs).
struct PatternSet {
    patterns: Vec<Vec<u8>>,
    by_first: [Vec<usize>; 256],
    longest: usize,
}

impl PatternSet {
    fn new(patterns: Vec<Vec<u8>>) -> Self {
        let mut by_first: [Vec<usize>; 256] = std::array::from_fn(|_| Vec::new());
        let mut longest = 0;
        for (idx, pat) in patterns.iter().enumerate() {
            if let Some(&first) = pat.first() {
                by_first[first as usize].push(idx);
                longest = longest.max(pat.len());
            }
        }
        Self {
            patterns,
            by_first,
            longest,
        }
    }

    fn is_empty(&self) -> bool {
        self.patterns.is_empty()
    }

    /// Find non-overlapping longest-first matches (matching Python's `re.finditer` on length-sorted alternation).
    fn find_spans(&self, haystack: &[u8]) -> Vec<(usize, usize)> {
        if self.patterns.is_empty() || haystack.is_empty() {
            return Vec::new();
        }
        let mut spans = Vec::new();
        let mut pos = 0;
        while pos < haystack.len() {
            let candidates = &self.by_first[haystack[pos] as usize];
            let mut matched_len = 0;
            for &idx in candidates {
                let pat = &self.patterns[idx];
                if haystack[pos..].starts_with(pat) {
                    matched_len = pat.len();
                    break;
                }
            }
            if matched_len > 0 {
                spans.push((pos, pos + matched_len));
                pos += matched_len;
            } else {
                pos += 1;
            }
        }
        spans
    }

    fn contains_any(&self, haystack: &[u8]) -> bool {
        if self.patterns.is_empty() || haystack.is_empty() {
            return false;
        }
        for pos in 0..haystack.len() {
            let candidates = &self.by_first[haystack[pos] as usize];
            for &idx in candidates {
                let pat = &self.patterns[idx];
                if haystack[pos..].starts_with(pat) {
                    return true;
                }
            }
        }
        false
    }

    /// Start offsets in the final `longest - 1` window that are a strict prefix of any pattern.
    fn partial_starts(&self, raw: &[u8]) -> Vec<usize> {
        if self.longest <= 1 || raw.is_empty() {
            return Vec::new();
        }
        let window_start = raw.len().saturating_sub(self.longest - 1);
        let mut out = Vec::new();
        for start in window_start..raw.len() {
            let tail = &raw[start..];
            let candidates = &self.by_first[tail[0] as usize];
            if candidates.iter().any(|&idx| {
                let pat = &self.patterns[idx];
                pat.len() > tail.len() && pat.starts_with(tail)
            }) {
                out.push(start);
            }
        }
        out
    }
}

impl Drop for PatternSet {
    fn drop(&mut self) {
        for pat in &mut self.patterns {
            pat.fill(0);
        }
    }
}

/// Streaming exact-form byte redactor (`jobsecrets.py:160-227`).
/// Redacts raw, base64, base64url, alignment cores, hex, percent-encoded, and
/// line-wrapped base64 forms across arbitrary chunk boundaries.
pub struct Redactor {
    forms: PatternSet,
    encoded: PatternSet,
    pending: Vec<u8>,
    /// The replacement: gen3 picks one that carries NO live form, so the redaction can never
    /// itself spell the secret it hides (`jobsecrets.py:177-187`).
    marker: Vec<u8>,
}

/// `_pick_marker`: the first of gen3's candidates with no live form inside it, else a run of one
/// printable byte, else empty (nothing is safe, so nothing is written).
pub fn pick_marker(forms: &[Vec<u8>]) -> Vec<u8> {
    let candidates: [&[u8]; 5] = [b"[secret]", b"[REDACTED]", b"<redacted>", b"{hidden}", b"***"];
    for cand in candidates {
        if !forms.iter().any(|f| !f.is_empty() && cand.windows(f.len()).any(|w| w == f.as_slice())) {
            return cand.to_vec();
        }
    }
    for byte in 0x21u8..0x7F {
        let cand = vec![byte; 8];
        if !forms.iter().any(|f| !f.is_empty() && cand.windows(f.len()).any(|w| w == f.as_slice())) {
            return cand;
        }
    }
    Vec::new()
}

impl Redactor {
    pub fn new(values: &SecretMap) -> Self {
        let live = all_forms(values);
        Self {
            marker: pick_marker(&live),
            forms: PatternSet::new(live),
            encoded: PatternSet::new(encoded_forms(values)),
            pending: Vec::new(),
        }
    }

    pub fn longest(&self) -> usize {
        self.forms.longest
    }

    pub fn feed(&mut self, chunk: &[u8], final_chunk: bool) -> Result<Vec<u8>, SecretUnsafe> {
        let mut raw = Vec::with_capacity(self.pending.len() + chunk.len());
        raw.extend_from_slice(&self.pending);
        raw.extend_from_slice(chunk);
        // The assembled copy holds the secret whole: wipe the carry before it is dropped or refilled.
        self.pending.fill(0);
        if self.forms.is_empty() {
            self.pending.clear();
            return Ok(raw);
        }
        let mut spans = self.forms.find_spans(&raw);
        let mut partials = self.forms.partial_starts(&raw);

        // Track \r / \n break runs so wrapped base64 spans map back to original byte offsets.
        let mut breaks: Vec<usize> = Vec::new();
        let mut removed: Vec<usize> = vec![0];
        let mut i = 0;
        while i < raw.len() {
            if matches!(raw[i], b'\r' | b'\n') {
                let run_start = i;
                while i < raw.len() && matches!(raw[i], b'\r' | b'\n') {
                    i += 1;
                }
                let prev_removed = *removed.last().unwrap_or(&0);
                breaks.push(run_start - prev_removed);
                removed.push(prev_removed + (i - run_start));
            } else {
                i += 1;
            }
        }
        if !breaks.is_empty() && !self.encoded.is_empty() {
            let flat: Vec<u8> = raw
                .iter()
                .copied()
                .filter(|b| !matches!(b, b'\r' | b'\n'))
                .collect();
            let start_at = |index: usize| -> usize {
                let pos = breaks.partition_point(|&b| b <= index);
                index + removed[pos]
            };
            let end_at = |index: usize| -> usize {
                let pos = breaks.partition_point(|&b| b < index);
                index + removed[pos]
            };
            for (s, e) in self.encoded.find_spans(&flat) {
                spans.push((start_at(s), end_at(e)));
            }
            for tail in self.encoded.partial_starts(&flat) {
                partials.push(start_at(tail));
            }
        }

        spans.sort_unstable();
        let mut merged: Vec<(usize, usize)> = Vec::new();
        for (start, end) in spans {
            if let Some(last) = merged.last_mut() {
                if start < last.1 {
                    last.1 = last.1.max(end);
                    continue;
                }
            }
            merged.push((start, end));
        }

        let partial = partials
            .into_iter()
            .filter(|&p| !merged.iter().any(|&(s, e)| s < p && p < e))
            .min()
            .unwrap_or(raw.len());
        let limit = if final_chunk { raw.len() } else { partial };
        if final_chunk && partial < raw.len() {
            merged.retain(|&(_, e)| e <= partial);
            merged.push((partial, raw.len()));
        }

        let mut out = Vec::with_capacity(limit);
        let mut position = 0;
        for (start, end) in merged {
            if start >= limit {
                break;
            }
            if end <= position {
                continue;
            }
            out.extend_from_slice(&raw[position..position.max(start)]);
            out.extend_from_slice(&self.marker);
            position = end;
        }
        out.extend_from_slice(&raw[position..limit]);

        self.pending.fill(0);
        self.pending.clear();
        if !final_chunk {
            self.pending.extend_from_slice(&raw[limit..]);
        }
        if self.pending.len() > 3 * self.forms.longest {
            self.pending.fill(0);
            self.pending.clear();
            return Err(SecretUnsafe::new("secret_log_wrap_limit"));
        }
        Ok(out)
    }

    pub fn finish(&mut self) -> Result<Vec<u8>, SecretUnsafe> {
        self.feed(&[], true)
    }
}

impl fmt::Debug for Redactor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Redactor")
            .field("forms_count", &self.forms.patterns.len())
            .field("pending_bytes", &self.pending.len())
            .finish()
    }
}

impl Drop for Redactor {
    fn drop(&mut self) {
        self.pending.fill(0);
    }
}

// ---------------------------------------------------------------------------
// Staging-tree Scanner (`jobsecrets.py:230-297`)
// ---------------------------------------------------------------------------

struct ScanContext {
    patterns: PatternSet,
    encoded: PatternSet,
    generation: Option<u64>,
}

/// Ephemeral job/effect sink scanner for `artifact_export` and `state_apply`.
/// Missing context or symlink/special-file encounters fail closed.
#[derive(Default)]
pub struct Scanner {
    contexts: HashMap<(String, String), ScanContext>,
}

impl Scanner {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn bind(
        &mut self,
        job: &str,
        effect: &str,
        values: &SecretMap,
        generation: Option<u64>,
    ) {
        self.contexts.insert(
            (job.to_owned(), effect.to_owned()),
            ScanContext {
                patterns: PatternSet::new(all_forms(values)),
                encoded: PatternSet::new(encoded_forms(values)),
                generation,
            },
        );
    }

    pub fn drop_context(&mut self, job: &str, effect: &str) {
        self.contexts.remove(&(job.to_owned(), effect.to_owned()));
    }

    pub fn active_count(&self) -> usize {
        self.contexts.len()
    }

    fn require_context(
        &self,
        job: &str,
        effect: &str,
        sink: &str,
        generation: Option<u64>,
    ) -> Result<(), SecretUnsafe> {
        if !matches!(sink, "artifact_export" | "state_apply") {
            return Err(SecretUnsafe::new("secret_sink_invalid"));
        }
        let Some(ctx) = self.contexts.get(&(job.to_owned(), effect.to_owned())) else {
            return Err(SecretUnsafe::new(format!("{sink}_secret_context_missing")));
        };
        if let Some(expected_gen) = generation {
            if ctx.generation != Some(expected_gen) {
                return Err(SecretUnsafe::new(format!("{sink}_secret_context_missing")));
            }
        }
        Ok(())
    }

    pub fn scan_tree(
        &self,
        job: &str,
        effect: &str,
        root: &Path,
        sink: &str,
        generation: Option<u64>,
    ) -> Result<(), SecretUnsafe> {
        self.require_context(job, effect, sink, generation)?;
        let ctx = self
            .contexts
            .get(&(job.to_owned(), effect.to_owned()))
            .ok_or_else(|| SecretUnsafe::new(format!("{sink}_secret_context_missing")))?;
        scan_path(root, root, ctx, sink)
    }
}

impl fmt::Debug for Scanner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Scanner")
            .field("active_contexts", &self.contexts.len())
            .finish()
    }
}

fn scan_path(root: &Path, path: &Path, ctx: &ScanContext, sink: &str) -> Result<(), SecretUnsafe> {
    let rel = path
        .strip_prefix(root)
        .map_err(|_| SecretUnsafe::new(format!("{sink}_secret_scan_refused")))?;
    let rel_bytes = rel.to_string_lossy().into_owned().into_bytes();
    let rel_flat: Vec<u8> = rel_bytes
        .iter()
        .copied()
        .filter(|b| !matches!(b, b'\r' | b'\n'))
        .collect();
    if ctx.patterns.contains_any(&rel_bytes) || ctx.encoded.contains_any(&rel_flat) {
        return Err(SecretUnsafe::new(format!("{sink}_secret_detected")));
    }

    let meta = fs::symlink_metadata(path)
        .map_err(|_| SecretUnsafe::new(format!("{sink}_secret_scan_refused")))?;
    let ft = meta.file_type();
    if ft.is_symlink() {
        return Err(SecretUnsafe::new(format!("{sink}_secret_scan_refused")));
    }
    if ft.is_dir() {
        let entries = fs::read_dir(path)
            .map_err(|_| SecretUnsafe::new(format!("{sink}_secret_scan_refused")))?;
        for entry in entries {
            let entry = entry.map_err(|_| SecretUnsafe::new(format!("{sink}_secret_scan_refused")))?;
            scan_path(root, &entry.path(), ctx, sink)?;
        }
        return Ok(());
    }
    if !ft.is_file() {
        return Err(SecretUnsafe::new(format!("{sink}_secret_scan_refused")));
    }

    let mut file = open_no_follow(path, OpenOptions::new().read(true), true)
        .map_err(|_| SecretUnsafe::new(format!("{sink}_secret_scan_refused")))?;
    let open_meta = file
        .metadata()
        .map_err(|_| SecretUnsafe::new(format!("{sink}_secret_scan_refused")))?;
    if !open_meta.is_file() {
        return Err(SecretUnsafe::new(format!("{sink}_secret_scan_refused")));
    }

    let keep = ctx.patterns.longest.saturating_sub(1);
    let encoded_keep = ctx.encoded.longest.saturating_sub(1);
    let mut held: Vec<u8> = Vec::new();
    let mut folded: Vec<u8> = Vec::new();
    let mut buf = [0u8; 65536];
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|_| SecretUnsafe::new(format!("{sink}_secret_scan_refused")))?;
        if n == 0 {
            break;
        }
        let chunk = &buf[..n];
        let mut raw = Vec::with_capacity(held.len() + chunk.len());
        raw.extend_from_slice(&held);
        raw.extend_from_slice(chunk);

        let mut flat = Vec::with_capacity(folded.len() + chunk.len());
        flat.extend_from_slice(&folded);
        for &b in chunk {
            if !matches!(b, b'\r' | b'\n') {
                flat.push(b);
            }
        }

        if ctx.patterns.contains_any(&raw) || ctx.encoded.contains_any(&flat) {
            return Err(SecretUnsafe::new(format!("{sink}_secret_detected")));
        }
        held.clear();
        if keep > 0 {
            let tail_start = raw.len().saturating_sub(keep);
            held.extend_from_slice(&raw[tail_start..]);
        }
        folded.clear();
        if encoded_keep > 0 {
            let tail_start = flat.len().saturating_sub(encoded_keep);
            folded.extend_from_slice(&flat[tail_start..]);
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Cgroup no-swap witness (`jobsecrets.py`)
// ---------------------------------------------------------------------------

/// Verify that the payload's inherited cgroup enforces `memory.swap.max == "0"`.
pub fn job_no_swap(cgroup: &Path) -> Result<(), SecretUnsafe> {
    let bytes = read_regular(&cgroup.join("memory.swap.max"))
        .map_err(|_| SecretUnsafe::new("secret_job_no_swap_unproven"))?;
    let text = std::str::from_utf8(&bytes)
        .map_err(|_| SecretUnsafe::new("secret_job_no_swap_unproven"))?;
    if text.trim() != "0" {
        return Err(SecretUnsafe::new("secret_job_no_swap_unproven"));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Ephemeral `0600` atomic materialization, symlink-safe load & terminal cleanup
// ---------------------------------------------------------------------------

/// The job's secret directory, reached hop by hop with no component followed, and HELD open: every
/// later check and read runs on the held descriptors (gen3 holds one per hop, `jobsecrets.py:373-412`),
/// so a hop swapped for a symlink after the check cannot redirect them. Ownership is checked at each hop.
pub struct HeldSecretDir {
    base: HeldDirectory,
    job: HeldDirectory,
}

impl HeldSecretDir {
    /// The directory's path for naming only; every read goes through the held descriptors.
    pub fn base(&self) -> &HeldDirectory {
        &self.base
    }
    pub fn job(&self) -> &HeldDirectory {
        &self.job
    }
}

fn held_hop(meta: &fs::Metadata) -> bool {
    meta.is_dir() && (meta.permissions().mode() & 0o777) == 0o700 && meta.uid() == unsafe_getuid()
}

fn ensure_safe_secret_dir(base_dir: &Path, key: &str, create: bool) -> Result<HeldSecretDir, SecretUnsafe> {
    validate_key(key)?;
    let base = HeldDirectory::open(base_dir).map_err(|_| SecretUnsafe::new("secret_tmpfs_unsafe"))?;
    if !held_hop(&base.metadata().map_err(|_| SecretUnsafe::new("secret_tmpfs_unsafe"))?) {
        return Err(SecretUnsafe::new("secret_tmpfs_unsafe"));
    }
    let job_path = base_dir.join(key);
    if create {
        match DirBuilder::new().mode(0o700).create(&job_path) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            Err(_) => return Err(SecretUnsafe::new("secret_tmpfs_unsafe")),
        }
    }
    // The one component beneath the HELD base, re-opened without following: a link there is refused.
    let job = HeldDirectory::open(&job_path).map_err(|_| SecretUnsafe::new("secret_tmpfs_unsafe"))?;
    if !held_hop(&job.metadata().map_err(|_| SecretUnsafe::new("secret_tmpfs_unsafe"))?) {
        return Err(SecretUnsafe::new("secret_tmpfs_unsafe"));
    }
    Ok(HeldSecretDir { base, job })
}

/// This process's effective uid, the one a socket serves and a peer is judged against.
fn unsafe_getuid() -> u32 {
    fleetd_infra::peer::effective_uid()
}

/// Atomically materialize an encoded secret frame at `<base_dir>/<key>/values` with mode `0600`.
/// Refuses symlinks on `base_dir`, `<key>`, or `values`, and never overwrites an existing symlink.
pub fn materialize_at(base_dir: &Path, key: &str, frame: &[u8]) -> Result<PathBuf, SecretUnsafe> {
    // The held hops prove the base and job dirs before the write reaches below them.
    let _job_dir = ensure_safe_secret_dir(base_dir, key, true)?;
    let values_path = base_dir.join(key).join("values");
    // Refuse if `values` already exists (matching O_CREAT | O_EXCL | O_NOFOLLOW) or is a symlink.
    if fs::symlink_metadata(&values_path).is_ok() {
        return Err(SecretUnsafe::new("secret_tmpfs_write_refused"));
    }
    replace_atomic(&values_path, frame, ReplaceOptions { mode: 0o600 })
        .map_err(|_| SecretUnsafe::new("secret_tmpfs_write_refused"))?;
    Ok(values_path)
}

/// Load and decode `<base_dir>/<key>/values` without following symlinks, verifying `0600` regular file.
pub fn load_at(
    base_dir: &Path,
    key: &str,
    expected: &[&str],
    max_frame: usize,
    max_value: usize,
) -> Result<SecretMap, SecretUnsafe> {
    let job_dir = ensure_safe_secret_dir(base_dir, key, false)?;
    // Relative to the HELD job descriptor: a hop swapped for a link after the check cannot redirect it.
    let file = job_dir
        .job()
        .open_read(std::ffi::OsStr::new("values"))
        .map_err(|_| SecretUnsafe::new("secret_tmpfs_unsafe"))?;
    let meta = file
        .metadata()
        .map_err(|_| SecretUnsafe::new("secret_tmpfs_unsafe"))?;
    if !meta.is_file() || (meta.mode() & 0o777) != 0o600 {
        return Err(SecretUnsafe::new("secret_tmpfs_unsafe"));
    }
    decode(file, expected, max_frame, max_value)
}

/// Remove `<base_dir>/<key>/values` and `<base_dir>/<key>` ONLY when `terminal == true`.
pub fn cleanup_at(base_dir: &Path, key: &str, terminal: bool) -> Result<(), SecretUnsafe> {
    if !terminal {
        return Ok(());
    }
    let job_dir = match ensure_safe_secret_dir(base_dir, key, false) {
        Ok(dir) => dir,
        // The estate is gone or unsafe: nothing to remove, and the terminal
        // witness must never raise from the finally path (gen3 013e24e283).
        Err(_) => return Ok(()),
    };
    let values_path = base_dir.join(key).join("values");
    match fs::symlink_metadata(&values_path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(SecretUnsafe::new("secret_tmpfs_unsafe"));
        }
        Ok(_) => {
            if let Err(err) = fs::remove_file(&values_path) {
                if err.kind() != io::ErrorKind::NotFound {
                    return Err(SecretUnsafe::new("secret_tmpfs_unsafe"));
                }
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(_) => return Err(SecretUnsafe::new("secret_tmpfs_unsafe")),
    }
    drop(job_dir);
    if let Err(err) = fs::remove_dir(base_dir.join(key)) {
        if err.kind() != io::ErrorKind::NotFound {
            return Err(SecretUnsafe::new("secret_tmpfs_unsafe"));
        }
    }
    Ok(())
}
