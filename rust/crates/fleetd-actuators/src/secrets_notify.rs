//! `secrets_notify`:
//! - 5-encoding secret redactor (raw, base64, base64url, hex, percent-encoded).
//! - URL/topic scrub and the shared `fleet_settings` fold helper.

use base64ct::{Base64, Base64Unpadded, Base64Url, Base64UrlUnpadded, Encoding};
use fleetd_infra::crypto::hex_encode;
use serde_json::Value;
use std::collections::BTreeSet;
use std::path::Path;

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

/// Each of `keys`' values in the fleet's settings under `global` (the shipped default under the override), as JSON, from
/// one fold; None for a key the catalog lacks. `fleet secrets` (`secrets_cli`) and `superfan` read settings here.
pub(crate) fn fleet_settings(global: &Path, keys: &[&str]) -> Vec<Option<Value>> {
    let duty = fleetd_store::SettingsDuty::new(global);
    let fleet = duty.fold().get("fleet");
    keys.iter().map(|key| fleet.and_then(|p| p.lookup(key, None)).map(|(v, _)| fleetd_store::settings::val::to_serde(&v))).collect()
}
