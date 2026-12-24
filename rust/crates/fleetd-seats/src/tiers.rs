
use std::path::Path;

/// Read the token-board tier table (`<global>/token-board/tier-table.json`), once per reading pass.
/// Absent or unreadable files return an empty list (fail closed: no seat is presumed tier-3).
pub fn load_tier_table(global: &Path) -> Vec<serde_json::Value> {
    let path = global.join("token-board").join("tier-table.json");
    let Ok((bytes, _)) = fleetd_infra::fs::read_no_follow(&path, 1 << 20, false) else {
        return Vec::new();
    };
    let Ok(doc) = fleetd_infra::json::decode::<serde_json::Value>(&bytes) else {
        return Vec::new();
    };
    doc.get("meters")
        .and_then(serde_json::Value::as_array)
        .cloned()
        .or_else(|| doc.as_array().cloned())
        .unwrap_or_default()
}

/// Match a token-board `match.pool` label against a seat's family/cli/provider word.
/// Covers `"<family> pool"`, `"<family> pool (unmetered)"`, `+`-joined pools (`"grok+cursor pool"`),
/// case/hyphen-normalized board names (`"opencodeGo pool"` <-> `"opencode-go"`), and single-family
/// board pools with a tier/kind qualifier (`"claude max pool"`, `"gemini models pool"`,
/// `"gemini models pool acct1"`). Compound multi-family pools (`"claude and gpt models pool"`)
/// never match one family, so `"claude"` resolves unambiguously to `"claude max pool"`.
fn pool_matches_family(pool: &str, family: &str) -> bool {
    let f = family.trim().to_ascii_lowercase();
    if f.is_empty() {
        return false;
    }
    let p = pool.trim().to_ascii_lowercase();
    let base = p
        .strip_suffix(" pool (unmetered)")
        .or_else(|| p.strip_suffix(" pool"))
        .or_else(|| {
            let (head, tail) = p.split_once(" pool ")?;
            tail.starts_with("acct").then_some(head)
        });
    let Some(base) = base else {
        return false;
    };
    let compact = |s: &str| -> String { s.chars().filter(|c| *c != '-' && *c != '_').collect() };
    let f_compact = compact(&f);
    if base.split('+').map(str::trim).any(|part| part == f || compact(part) == f_compact) {
        return true;
    }
    base == format!("{f} max") || base == format!("{f} models")
}

/// Resolve a seat's declared tier word (`paced`, `scheduled`, `always-on`, ...) from `tier-table.json`.
/// Exact seat matches (`match.seat`, `match.pool = "seat <seat>"`, `match.pool = "<seat> pool"`) take
/// precedence over family/pool matches (`match.family`, `match.pool` matching a family board pool).
/// Unknown match keys never match; conflicting tiers at the same specificity fail closed (`None`).
pub fn seat_tier_from_table<'a>(
    table: &'a [serde_json::Value],
    seat: &str,
    families: &[&str],
) -> Option<&'a str> {
    let seat_pool_prefix = format!("seat {seat}");
    let seat_pool_suffix = format!("{seat} pool");
    let mut seat_tiers: Vec<&'a str> = Vec::new();
    let mut fam_tiers: Vec<&'a str> = Vec::new();
    for entry in table {
        let Some(tier) = entry.get("tier").and_then(serde_json::Value::as_str).map(str::trim).filter(|t| !t.is_empty()) else {
            continue;
        };
        let Some(m) = entry.get("match").and_then(serde_json::Value::as_object).filter(|o| !o.is_empty()) else {
            continue;
        };
        let mut all_ok = true;
        let mut seat_specific = false;
        for (k, v) in m {
            let Some(val) = v.as_str().map(str::trim).filter(|s| !s.is_empty() && *s != "UNKNOWN") else {
                all_ok = false;
                break;
            };
            match k.as_str() {
                "seat" => {
                    if val == seat {
                        seat_specific = true;
                    } else {
                        all_ok = false;
                        break;
                    }
                }
                "pool" => {
                    if val == seat_pool_prefix || val == seat_pool_suffix {
                        seat_specific = true;
                    } else if !families.iter().any(|f| pool_matches_family(val, f)) {
                        all_ok = false;
                        break;
                    }
                }
                "family" => {
                    if !families.contains(&val) {
                        all_ok = false;
                        break;
                    }
                }
                _ => {
                    all_ok = false;
                    break;
                }
            }
        }
        if !all_ok {
            continue;
        }
        let dst = if seat_specific { &mut seat_tiers } else { &mut fam_tiers };
        if !dst.contains(&tier) {
            dst.push(tier);
        }
    }
    if !seat_tiers.is_empty() {
        return match seat_tiers.as_slice() {
            [t] => Some(*t),
            _ => None,
        };
    }
    match fam_tiers.as_slice() {
        [t] => Some(*t),
        _ => None,
    }
}

/// The tier word `table` names for `seat`, whose pools its record's `cli`, `family` and `provider` name (a record that names
/// none and runs Claude Code is a claude seat's).
pub fn seat_tier<'a>(table: &'a [serde_json::Value], seat: &str, record: &serde_json::Map<String, serde_json::Value>) -> Option<&'a str> {
    let text = |k: &str| record.get(k).and_then(serde_json::Value::as_str);
    let mut families: Vec<&str> = ["cli", "family", "provider"].iter().filter_map(|k| text(k)).filter(|w| !w.is_empty()).collect();
    if families.is_empty() && matches!(text("harness"), None | Some("claude" | crate::recipe::CLAUDE_NATIVE)) {
        families.push("claude");
    }
    seat_tier_from_table(table, seat, &families)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A seat entry beats a family entry; two seat entries that disagree name no tier; an unknown key never matches.
    #[test]
    fn a_seat_entry_names_its_tier_over_its_family() {
        let table = vec![
            json!({"match": {"pool": "ocgo-a pool"}, "tier": "scheduled"}),
            json!({"match": {"family": "grok"}, "tier": "paced"}),
            json!({"match": {"seat": "two"}, "tier": "paced"}),
            json!({"match": {"pool": "seat two"}, "tier": "always-on"}),
            json!({"match": {"vendor": "x"}, "tier": "paced"}),
        ];
        assert_eq!(seat_tier_from_table(&table, "ocgo-a", &["grok"]), Some("scheduled"));
        assert_eq!(seat_tier_from_table(&table, "g", &["grok"]), Some("paced"));
        assert_eq!(seat_tier_from_table(&table, "two", &[]), None);
        assert_eq!(seat_tier_from_table(&table, "x", &["x"]), None);
    }

    /// Real board pool names resolve cleanly to their declared tier without compound pools colliding with single families.
    #[test]
    fn board_pool_names_resolve_by_family_without_compound_collision() {
        let table = vec![
            json!({"match": {"pool": "claude max pool"}, "tier": "paced"}),
            json!({"match": {"pool": "claude and gpt models pool"}, "tier": "marginal"}),
            json!({"match": {"pool": "codex pool"}, "tier": "paced"}),
            json!({"match": {"pool": "gemini models pool"}, "tier": "paced"}),
            json!({"match": {"pool": "gemini models pool acct1"}, "tier": "paced"}),
            json!({"match": {"pool": "copilot pool"}, "tier": "marginal"}),
            json!({"match": {"pool": "zai pool"}, "tier": "scheduled"}),
            json!({"match": {"pool": "grok+cursor pool"}, "tier": "scheduled"}),
            json!({"match": {"pool": "opencodeGo pool"}, "tier": "scheduled"}),
            json!({"match": {"pool": "qwen4 pool (unmetered)"}, "tier": "always-on"}),
        ];
        assert_eq!(seat_tier_from_table(&table, "demo-claude", &["claude"]), Some("paced"));
        assert_eq!(seat_tier_from_table(&table, "demo-codex", &["codex"]), Some("paced"));
        assert_eq!(seat_tier_from_table(&table, "gem-1", &["gemini"]), Some("paced"));
        assert_eq!(seat_tier_from_table(&table, "cop-1", &["copilot"]), Some("marginal"));
        assert_eq!(seat_tier_from_table(&table, "zai-1", &["zai"]), Some("scheduled"));
        assert_eq!(seat_tier_from_table(&table, "grok-1", &["grok"]), Some("scheduled"));
        assert_eq!(seat_tier_from_table(&table, "cur-1", &["cursor"]), Some("scheduled"));
        assert_eq!(seat_tier_from_table(&table, "ocgo-1", &["opencode-go"]), Some("scheduled"));
        assert_eq!(seat_tier_from_table(&table, "qwen-2", &["qwen4"]), Some("always-on"));
        assert_eq!(seat_tier_from_table(&table, "unknown-1", &["unlisted"]), None);
    }
}
