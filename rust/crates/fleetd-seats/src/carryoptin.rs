
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::Path;

/// The opt-in override file under the global dir (relative path).
pub const OPTIN_SEATS: &str = ".state/powercompact/optin-seats.json";
/// The catalog key naming the default carry bound words, `<family>=<bytes>` with `*` for any family.
pub const OPTIN_BYTES_KEY: &str = "powercompact.optin_default_bytes";

/// Whether `harness` is a Claude harness that power compaction writes into by default.
pub fn claude_harness(harness: &str) -> bool {
    matches!(harness.trim().to_ascii_lowercase().as_str(), "claude-native" | "claude-proxy")
}

/// The harness word of a seat record map: `harness`, else `program`, else `claude-native` for a legacy `cli: claude`; lowercased.
pub fn harness_of(record: &serde_json::Map<String, Value>) -> Option<String> {
    let text = |k: &str| record.get(k).and_then(Value::as_str).map(str::trim).filter(|v| !v.is_empty());
    if let Some(h) = text("harness").or_else(|| text("program")) {
        return Some(h.to_ascii_lowercase());
    }
    text("cli").filter(|c| c.eq_ignore_ascii_case("claude")).map(|_| "claude-native".to_owned())
}

/// The seat's record under `state_root` (when named), else `<global>/fleetd-front/seats/<seat>.json`
/// ([`crate::record::record_path`]), else `<global>/seats/<seat>.json`: its harness and its family, each None when the
/// record does not read or names none.
pub fn record_words(state_root: Option<&Path>, global_dir: &Path, seat: &str) -> (Option<String>, Option<String>) {
    let seat = seat.trim();
    if seat.is_empty() || seat.contains('/') {
        return (None, None);
    }
    let front = global_dir.join("fleetd-front");
    let record = state_root
        .and_then(|root| crate::record::record_read(root, seat).ok().flatten())
        .or_else(|| crate::record::record_read(&front, seat).ok().flatten())
        .or_else(|| crate::record::record_read(global_dir, seat).ok().flatten());
    let Some(record) = record else {
        return (None, None);
    };
    let family = record.get("family").and_then(Value::as_str).map(str::trim).filter(|f| !f.is_empty()).map(str::to_owned);
    (harness_of(&record), family)
}

/// The seat's harness as its record names it (under `state_root`, else `<global>/fleetd-front`, else `<global>`), or None.
pub fn record_harness(state_root: Option<&Path>, global_dir: &Path, seat: &str) -> Option<String> {
    record_words(state_root, global_dir, seat).0
}

/// Look up `seat`'s entry in an opt-in map: exact match first, else ASCII case-insensitive (matching
/// [`crate::record::by_current_name`], which preserves key casing while overriding aliases case-insensitively).
pub fn entry_for<'a>(entries: &'a BTreeMap<String, Value>, seat: &str) -> Option<&'a Value> {
    let seat = seat.trim();
    if seat.is_empty() {
        return None;
    }
    entries.get(seat).or_else(|| entries.iter().find(|(k, _)| k.eq_ignore_ascii_case(seat)).map(|(_, v)| v))
}

/// The opt-in file entry's override: None when the seat has no entry; Some(true) for any entry except `false` and null;
/// Some(false) for `false` or null.
pub fn entry_override(entry: Option<&Value>) -> Option<bool> {
    match entry {
        None => None,
        Some(Value::Bool(false)) | Some(Value::Null) => Some(false),
        Some(_) => Some(true),
    }
}

/// THE RULE: an entry overrides; with no entry, a Claude-harness seat carries by default and any other harness does not.
pub fn power_compact(entry: Option<&Value>, harness: Option<&str>) -> bool {
    entry_override(entry).unwrap_or_else(|| harness.is_some_and(claude_harness))
}

/// The opt-in file's entries by current seat name, false/null entries kept (never filtered): a list names seats (each true),
/// an object maps names to their entries. A former name resolves to the seat it became ([`crate::record::by_current_name`]);
/// the current name's own entry wins. Err names why a document that is neither a list nor an object does not read.
pub fn optin_entries(global_dir: &Path, bytes: &[u8]) -> Result<BTreeMap<String, Value>, String> {
    let entries: Vec<(String, Value)> = match fleetd_infra::json::decode::<Value>(bytes) {
        Ok(Value::Array(items)) => items
            .iter()
            .filter_map(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .map(|s| (s.to_string(), Value::Bool(true)))
            .collect(),
        Ok(Value::Object(map)) => map.into_iter().filter(|(k, _)| !k.trim().is_empty()).collect(),
        _ => return Err("not a JSON seat list or map".to_owned()),
    };
    Ok(crate::record::by_current_name(global_dir, entries, |_| true))
}

/// The opt-in file read from disk by current name (false/null kept): an absent file is empty; an unreadable or malformed one
/// is Err(why).
pub fn read_optin(global_dir: &Path) -> Result<BTreeMap<String, Value>, String> {
    let path = global_dir.join(OPTIN_SEATS);
    match fleetd_infra::fs::read_regular(&path) {
        Ok(bytes) => optin_entries(global_dir, &bytes).map_err(|e| format!("{}: {e}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(e) => Err(format!("{} did not read: {e}", path.display())),
    }
}

/// An explicit per-seat carry bound from the entry: a positive number, or an object's `max_carry_bytes` positive integer.
pub fn entry_bound(entry: Option<&Value>) -> Option<i64> {
    match entry? {
        Value::Number(n) => n.as_i64().filter(|v| *v > 0).or_else(|| {
            n.as_f64()
                .filter(|v| v.is_finite() && v.fract() == 0.0 && *v > 0.0 && *v < (i64::MAX as f64))
                .map(|v| v as i64)
        }),
        Value::Object(map) => map.get("max_carry_bytes").filter(|v| !v.is_boolean()).and_then(Value::as_i64).filter(|v| *v > 0),
        _ => None,
    }
}

/// The default carry bound for `family` from `powercompact.optin_default_bytes` words: the family's own word, else the `*`
/// word. None when neither names a positive whole number.
pub fn bound_from_words(words: Option<&Value>, family: Option<&str>) -> Option<i64> {
    let words = words?.as_array()?;
    let (mut own, mut any) = (None, None);
    for w in words.iter().filter_map(Value::as_str) {
        let Some((name, n)) = w.split_once('=') else { continue };
        let (name, n) = (name.trim(), n.trim());
        let Some(bytes) = n.parse::<i64>().ok().filter(|v| *v > 0) else { continue };
        if family.is_some_and(|f| !f.is_empty() && f == name) {
            own = Some(bytes);
        }
        if name == "*" {
            any = Some(bytes);
        }
    }
    own.or(any)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_rule_entry_overrides_else_claude_harness_by_default() {
        assert!(!power_compact(None, None));
        assert!(!power_compact(None, Some("vendor-cli")));
        assert!(power_compact(None, Some("claude-native")));
        assert!(power_compact(None, Some("claude-proxy")));
        assert!(!power_compact(Some(&json!(false)), Some("claude-native")));
        assert!(!power_compact(Some(&Value::Null), Some("claude-native")));
        assert!(power_compact(Some(&json!(true)), Some("vendor-cli")));
        assert!(power_compact(Some(&json!(16384)), None));
        assert!(power_compact(Some(&json!({"max_carry_bytes": 4096})), Some("vendor-cli")));
    }

    #[test]
    fn bound_uses_the_entry_then_the_family_word_then_the_star_word() {
        let words = json!(["zeta=32768", "*=65536"]);
        assert_eq!(entry_bound(Some(&json!(16384))), Some(16384));
        assert_eq!(entry_bound(Some(&json!({"max_carry_bytes": 4096}))), Some(4096));
        assert_eq!(entry_bound(Some(&json!(true))), None);
        assert_eq!(bound_from_words(Some(&words), Some("zeta")), Some(32768));
        assert_eq!(bound_from_words(Some(&words), Some("eta")), Some(65536));
        assert_eq!(bound_from_words(Some(&words), None), Some(65536));
        assert_eq!(bound_from_words(Some(&json!(["zeta=0"])), Some("zeta")), None);
        assert_eq!(entry_bound(Some(&json!(1e30))), None);
    }
}
