//! `secrets_notify`:
//! - 5-encoding secret redactor (raw, base64, base64url, hex, percent-encoded).
//! - URL/topic scrub and the shared `fleet_settings` fold helper.
//!
//! The served verbs are `secrets_cli` (`fleet secrets`, which owns the gen3 vault contract) and
//! `notify_cli` (`fleet notify`); the early prototype `Vault` and JSON prototype
//! dispatcher that once lived here are retired.

use base64ct::{Base64, Base64Unpadded, Base64Url, Base64UrlUnpadded, Encoding};
use fleetd_infra::crypto::hex_encode;
use serde_json::Value;
use std::collections::BTreeSet;
use std::path::Path;

/// Where a scrubbed ntfy topic ends in a log line: whitespace or one of these (shell quoting and punctuation).
const TOKEN_END: &[char] = &['"', '\'', ')', ',', ';'];
/// Where a scrubbed Bearer token ends: whitespace or one of these.
const BEARER_END: &[char] = &['"', '\'', ')', ','];

// ---------------------------------------------------------------------------
// 5-Encoding Secret Redactor (raw, base64, base64url, hex, percent)
// ---------------------------------------------------------------------------

/// Built from each registered secret's raw value and its 5 encodings, so a derived `Debug`
/// would print every secret. `Debug` is written by hand: only the redaction markers are shown.
#[derive(Clone, Default)]
pub struct SecretRedactor { patterns: Vec<(String, String)> }

impl std::fmt::Debug for SecretRedactor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The needles ARE the secrets (raw + encodings); print only the replacement names.
        let names: BTreeSet<&str> = self.patterns.iter().map(|(_, r)| r.as_str()).collect();
        f.debug_struct("SecretRedactor").field("registered", &names).field("patterns", &format!("[{} hidden]", self.patterns.len())).finish()
    }
}

impl SecretRedactor {
    pub fn new() -> Self { Self::default() }

    /// Register a named secret and precompute all 5 encodings (plus case/padding variants).
    pub fn register(&mut self, name: &str, secret: &str) {
        if secret.is_empty() { return; }
        let (replacement, bytes) = (format!("[REDACTED:{name}]"), secret.as_bytes());
        let hex_lower = hex_encode(bytes);
        let variants: BTreeSet<String> = [
            secret.to_string(),
            Base64::encode_string(bytes), Base64Unpadded::encode_string(bytes),
            Base64Url::encode_string(bytes), Base64UrlUnpadded::encode_string(bytes),
            hex_lower.to_ascii_uppercase(), hex_lower,
            percent_encode(bytes, false, true), percent_encode(bytes, false, false),
            percent_encode(bytes, true, true), percent_encode(bytes, true, false),
        ].into_iter().collect();
        self.patterns.extend(variants.into_iter().filter(|v| !v.is_empty()).map(|v| (v, replacement.clone())));
        self.patterns.sort_by_key(|a| std::cmp::Reverse(a.0.len()));
    }

    /// Redact all registered secrets across all 5 encodings.
    pub fn redact(&self, input: &str) -> String {
        let mut out = input.to_string();
        for (needle, repl) in &self.patterns {
            if !needle.is_empty() && out.contains(needle.as_str()) { out = out.replace(needle.as_str(), repl); }
        }
        out
    }
}

fn percent_encode(bytes: &[u8], all: bool, upper: bool) -> String {
    let mut out = String::with_capacity(bytes.len() * 3);
    for &b in bytes {
        if !all && (b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~')) { out.push(b as char); }
        else if upper { out.push_str(&format!("%{b:02X}")); }
        else { out.push_str(&format!("%{b:02x}")); }
    }
    out
}

fn scrub_marked(out: &mut String, markers: &[&str], end_chars: &[char], tag: &str, scan_past: bool) {
    for marker in markers {
        let mut from = 0;
        while let Some(rel) = out[from..].find(marker) {
            let after = from + rel + marker.len();
            if out[after..].starts_with("[REDACTED") { if !scan_past { break; } from = after + "[REDACTED".len(); continue; }
            let end = out[after..].find(|c: char| c.is_whitespace() || end_chars.contains(&c)).map_or(out.len(), |r| after + r);
            if end == after { if !scan_past { break; } from = after; continue; }
            out.replace_range(after..end, tag);
            if scan_past { from = after + tag.len(); }
        }
    }
}

/// Scrub `ntfy` topic URLs, bearer tokens, and explicit topic strings from logs/errors.
pub fn scrub_urls_and_topics(input: &str, topic: Option<&str>) -> String {
    let mut out = input.to_string();
    if let Some(t) = topic.filter(|t| !t.is_empty()) {
        let mut redactor = SecretRedactor::new();
        redactor.register("ntfy-topic", t);
        out = redactor.redact(&out);
    }
    scrub_marked(&mut out, &["https://ntfy.sh/", "http://ntfy.sh/"], TOKEN_END, "[REDACTED:ntfy-topic]", false);
    scrub_marked(&mut out, &["Bearer ", "bearer "], BEARER_END, "[REDACTED:token]", true);
    out
}

/// Each of `keys`' values in the fleet's settings under `global` (the shipped default under the override), as JSON, from
/// one fold; None for a key the catalog lacks. `fleet secrets` (`secrets_cli`) and `superfan` read settings here.
pub(crate) fn fleet_settings(global: &Path, keys: &[&str]) -> Vec<Option<Value>> {
    let duty = fleetd_store::SettingsDuty::new(global);
    let fleet = duty.fold().get("fleet");
    keys.iter().map(|key| fleet.and_then(|p| p.lookup(key, None)).map(|(v, _)| fleetd_store::settings::val::to_serde(&v))).collect()
}
