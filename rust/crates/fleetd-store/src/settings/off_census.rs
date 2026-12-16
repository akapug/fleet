//! Default-off switch census over the shipped `fleet` and `fab` settings catalogs against live values
//! (gen3 `fleetd/defaultoff.py` `is_falsy`, `record_error`, `overdue`, `still_off` and `stack.py` `default_off_items`).
//!
//! Reads the process-cached shipped catalogs (`Catalog::cached_fleet` / `Catalog::cached_fab`, zero re-parse per look)
//! and checks every falsy default against its record and live setting override (via `SettingsDuty::fold`).

use fleetd_infra::time::{civil_from_days, days_from_civil, parse_date, UtcTimestamp};

use super::catalog::Catalog;
use super::val::{self, Value};
use super::SettingsDuty;

const OFF_CHOICES: [&str; 5] = ["off", "none", "disabled", "never", "no"];
const CLASSES: [&str; 5] = ["deliberate", "site", "owner", "superseded", "forgotten"];
const FIELDS: [&str; 5] = ["off_because", "off_class", "flip_row", "until", "on_test"];
const VALUE_FIELD: &str = "not_a_switch";
const OWED: &str = "OWED";
const OWED_BY: &str = "2026-11-18";
const SWEEP_BY: &str = "2026-12-03";

/// Records whose `until` stood more than a week past 2026-11-26 when the leash landed; the census names each from
/// `SWEEP_BY` if still off while carrying its grandfathered `until`.
const UNTIL_GRANDFATHERED: [(&str, &str); 50] = [
    ("alive.statusline", "2026-12-15"),
    ("away.ending_enforced", "2026-12-15"),
    ("away.ending_mode", "2026-12-15"),
    ("calibrate.apply", "2026-12-15"),
    ("calibrate.door_rules_kinds", "2026-12-15"),
    ("disk.auto_apply", "2026-12-15"),
    ("door.rules", "2026-12-15"),
    ("experts.claude_bg_host", "2026-12-15"),
    ("fabd_node.witness_core", "2026-12-15"),
    ("fleetd.rust_core", "2026-12-31"),
    ("fleetd.rust_land", "2026-12-31"),
    ("fleetd.rust_landmeter", "2026-12-31"),
    ("fleetd.rust_searchindex", "2026-12-31"),
    ("fleetd.rust_wordindex", "2026-12-31"),
    ("fleetd.shadow_tap", "2026-12-31"),
    ("gcloop.worktree_auto_apply", "2026-12-15"),
    ("gcloop.worktree_backup_remotes", "2026-12-15"),
    ("goals.refresh_roles", "2026-12-15"),
    ("incidents.effects_enabled", "2026-12-15"),
    ("incidents.enabled", "2026-12-15"),
    ("inject.context_preserving_sources", "2026-12-15"),
    ("inject.enabled", "2026-12-15"),
    ("inject.identity_fence_blocks", "2026-12-15"),
    ("judge.native_claims", "2026-12-31"),
    ("land.run.cure_claim_enforce", "2026-12-07"),
    ("launch.workspace_enabled", "2026-12-15"),
    ("notary.seats", "2026-12-15"),
    ("plan.dispatch_self", "2026-12-15"),
    ("project:land.create_target", "2026-12-15"),
    ("proxy.config_debug", "2026-12-15"),
    ("proxy.config_remote_allow", "2026-12-15"),
    ("proxy.disable_cooling", "2026-12-15"),
    ("push.tests_reuse_keeper_audits", "2026-12-15"),
    ("release.follow_enabled", "2026-12-15"),
    ("relevance.observe_fires", "2026-12-15"),
    ("seatconfig.code_mode_consent", "2026-12-31"),
    ("seats.front_pilots", "2026-12-31"),
    ("seats.parked_relay_enabled", "2026-12-15"),
    ("seats.sandbox_mode", "2026-12-15"),
    ("seats.wall_park_enabled", "2026-12-15"),
    ("seats.wall_regex", "2026-12-15"),
    ("sensors.stop_block", "2026-12-15"),
    ("service:admit.allow_overcommit", "2026-12-15"),
    ("service:fab.learn_clamp_lists", "2026-12-15"),
    ("service:node.autosleep_enabled", "2026-12-15"),
    ("service:queue.supersede_running", "2026-12-15"),
    ("service:steps.reuse_enabled", "2026-12-15"),
    ("subagent_cap.waiting_holds_lane", "2026-12-15"),
    ("tools.foreground_auto_background", "2026-12-15"),
    ("trash.reap_apply", "2026-12-15"),
];

/// One overdue or unrecorded default-off switch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CensusRow {
    pub product: String,
    pub key: String,
    pub why: String,
}

/// One default-off census reading across the inspected catalogs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CensusReading {
    pub switches: u64,
    pub overdue: Vec<CensusRow>,
    pub source: String,
}

fn grandfathered_until(key: &str) -> Option<&'static str> {
    UNTIL_GRANDFATHERED
        .iter()
        .find_map(|&(k, u)| (k == key).then_some(u))
}

/// True when a catalog entry's shipped default reads off: null, false, 0 (int/number), empty text or words, or an off choice.
pub fn is_falsy(entry: &Value) -> bool {
    let kind = entry.get("type").and_then(Value::as_str);
    let Some(value) = entry.get("default") else {
        return true;
    };
    match value {
        Value::Null | Value::Bool(false) => true,
        Value::Str(s) if s.is_empty() => true,
        Value::Array(items) if items.is_empty() => true,
        Value::Int(s) if matches!(kind, Some("int" | "number")) => s.parse::<i128>().ok() == Some(0),
        Value::Float(f) if matches!(kind, Some("int" | "number")) => *f == 0.0,
        Value::Str(s) if kind == Some("choice") => {
            OFF_CHOICES.contains(&s.trim().to_ascii_lowercase().as_str())
        }
        _ => false,
    }
}

fn is_val_falsy(v: &Value) -> bool {
    match v {
        Value::Null => true,
        Value::Bool(b) => !*b,
        Value::Int(s) => s.parse::<i128>().ok() == Some(0),
        Value::Float(f) => *f == 0.0,
        Value::Str(s) => s.is_empty(),
        Value::Array(a) => a.is_empty(),
        Value::Object(o) => o.is_empty(),
    }
}

/// True when a live value still reads as the shipped off: equal to it, or falsy as it is.
pub fn still_off(current: &Value, default: &Value) -> bool {
    current == default || (is_val_falsy(current) && is_val_falsy(default))
}

fn valid_flip_row(s: &str) -> bool {
    let Some((proj, num)) = s.split_once('/') else {
        return false;
    };
    let proj_ok = (1..=64).contains(&proj.len())
        && proj.as_bytes()[0].is_ascii_alphanumeric()
        && proj
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
    let num_ok = (1..=9).contains(&num.len())
        && (b'1'..=b'9').contains(&num.as_bytes()[0])
        && num.bytes().all(|b| b.is_ascii_digit());
    proj_ok && num_ok
}

fn valid_day(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.len() != 10 || bytes[4] != b'-' || bytes[7] != b'-' {
        return false;
    }
    if !bytes
        .iter()
        .enumerate()
        .all(|(i, b)| i == 4 || i == 7 || b.is_ascii_digit())
    {
        return false;
    }
    let Some((y, m, d)) = parse_date(s) else {
        return false;
    };
    civil_from_days(days_from_civil(y, m, d)) == (y, m, d)
}

fn valid_on_when(s: &str) -> bool {
    let Some(rest) = s.strip_prefix("receipt:") else {
        return false;
    };
    match rest.split_once('#') {
        Some((glob, ev)) => {
            !glob.is_empty()
                && !glob.chars().any(char::is_whitespace)
                && !ev.is_empty()
                && ev
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
        }
        None => !rest.is_empty() && !rest.chars().any(char::is_whitespace),
    }
}

fn is_not_a_switch(entry: &Value) -> bool {
    entry
        .get(VALUE_FIELD)
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty())
}

/// Shape check for a default-off record (gen3 `record_error(..., tree=None)`).
pub fn record_error(key: &str, entry: &Value) -> Option<String> {
    if !matches!(entry, Value::Object(_)) {
        return Some(format!("{key} has no record"));
    }
    if let Some(v) = entry.get(VALUE_FIELD) {
        if !matches!(v, Value::Null) {
            return if v.as_str().is_some_and(|s| !s.trim().is_empty()) {
                None
            } else {
                Some(format!("{key}: {VALUE_FIELD} must say, in words, why the falsy default is a value"))
            };
        }
    }
    let missing: Vec<&str> = FIELDS
        .iter()
        .copied()
        .filter(|f| !entry.get(f).and_then(Value::as_str).is_some_and(|s| !s.trim().is_empty()))
        .collect();
    if !missing.is_empty() {
        return Some(format!("{key} ships off and its record lacks {}", missing.join(", ")));
    }
    let off_class = entry.get("off_class").and_then(Value::as_str).unwrap_or("");
    if !CLASSES.contains(&off_class) {
        return Some(format!("{key}: off_class {off_class:?} is not one of {}", CLASSES.join(", ")));
    }
    let flip_row = entry.get("flip_row").and_then(Value::as_str).unwrap_or("");
    if !valid_flip_row(flip_row) {
        return Some(format!("{key}: flip_row {flip_row:?} is not a row (<project>/N)"));
    }
    let until = entry.get("until").and_then(Value::as_str).unwrap_or("");
    if !valid_day(until) {
        return Some(format!("{key}: until {until:?} is not a calendar day (YYYY-MM-DD)"));
    }
    if let Some(when) = entry.get("on_when").filter(|v| !matches!(v, Value::Null)) {
        if !when.as_str().is_some_and(valid_on_when) {
            return Some(format!("{key}: on_when is not a switch-on check (receipt:<glob>[#<event>])"));
        }
    }
    if let Some(by_word) = entry.get("on_when_by_word").filter(|v| !matches!(v, Value::Null)) {
        let ok = val::as_map(by_word).is_some_and(|pairs| {
            !pairs.is_empty()
                && pairs
                    .iter()
                    .all(|(w, spec)| !w.trim().is_empty() && spec.as_str().is_some_and(valid_on_when))
        });
        if !ok {
            return Some(format!(
                "{key}: on_when_by_word must map each word to a switch-on check (receipt:<glob>[#<event>])"
            ));
        }
    }
    let on_test = entry.get("on_test").and_then(Value::as_str).unwrap_or("");
    if on_test == OWED && until > OWED_BY {
        return Some(format!("{key} owes its ON test past {OWED_BY}"));
    }
    None
}

fn utc_today(now_s: f64) -> Result<String, String> {
    if !now_s.is_finite() || now_s <= 0.0 {
        return Err("invalid clock timestamp for default-off census".into());
    }
    UtcTimestamp::from_unix_parts(now_s.floor() as i64, 0)
        .map(UtcTimestamp::format_utc_date)
        .ok_or_else(|| "clock timestamp out of UTC date range".into())
}

/// Evaluate the default-off census over explicit `(product, catalog)` slices with a live value lookup.
pub fn evaluate_catalogs(
    catalogs: &[(&str, &Catalog)],
    live: &dyn Fn(&str, &str) -> Option<Value>,
    now_s: f64,
    source: &str,
) -> Result<CensusReading, String> {
    let today = utc_today(now_s)?;
    let mut switches = 0u64;
    let mut overdue = Vec::new();
    for &(product, cat) in catalogs {
        for (key, entry) in &cat.keys {
            if !is_falsy(entry) {
                continue;
            }
            if is_not_a_switch(entry) {
                continue;
            }
            switches += 1;
            if record_error(key, entry).is_some() {
                overdue.push(CensusRow {
                    product: product.to_owned(),
                    key: key.clone(),
                    why: "no record".into(),
                });
                continue;
            }
            let until = entry.get("until").and_then(Value::as_str).unwrap_or("");
            let off_class = entry.get("off_class").and_then(Value::as_str).unwrap_or("");
            let flip_row = entry.get("flip_row").and_then(Value::as_str).unwrap_or("");
            let swept = grandfathered_until(key) == Some(until) && SWEEP_BY < until;
            let due = if swept { SWEEP_BY } else { until };
            if due >= today.as_str() {
                continue;
            }
            let default = entry.get("default").unwrap_or(&Value::Null);
            if let Some(current) = live(product, key) {
                if !still_off(&current, default) {
                    continue;
                }
            }
            let tail = if swept {
                format!(", grandfathered until {until}")
            } else {
                String::new()
            };
            overdue.push(CensusRow {
                product: product.to_owned(),
                key: key.clone(),
                why: format!("{off_class} since {due} ({flip_row}){tail}"),
            });
        }
    }
    Ok(CensusReading {
        switches,
        overdue,
        source: source.to_owned(),
    })
}

/// Evaluate the default-off census over the shipped `fleet` and `fab` catalogs against `duty`'s live fold.
pub fn evaluate_shipped(duty: &SettingsDuty, now_s: f64) -> Result<CensusReading, String> {
    let fleet_cat = Catalog::cached_fleet();
    let fab_cat = Catalog::cached_fab();
    let fold = duty.fold();
    let live = |product: &str, key: &str| {
        fold.get(product)
            .and_then(|p| p.lookup_at(key, None, now_s))
            .map(|(v, _)| v)
    };
    evaluate_catalogs(
        &[("fleet", fleet_cat.as_ref()), ("fab", fab_cat.as_ref())],
        &live,
        now_s,
        "shipped_fleet.json + shipped_fab.json",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn catalog_from(raw: &str) -> Catalog {
        Catalog::from_json_str(raw).expect("valid synthetic catalog")
    }

    #[test]
    fn overdue_detects_missing_records_past_until_grandfathered_and_respects_live_on() {
        let cat = catalog_from(
            r#"{
                "keys": {
                    "a.value_only": {"type": "words", "default": [], "not_a_switch": "an empty filter list"},
                    "b.no_record": {"type": "bool", "default": false},
                    "c.future": {
                        "type": "bool", "default": false,
                        "off_because": "waiting", "off_class": "deliberate",
                        "flip_row": "task/100", "until": "2026-12-20", "on_test": "tests/a.py"
                    },
                    "d.past_still_off": {
                        "type": "bool", "default": false,
                        "off_because": "waiting", "off_class": "deliberate",
                        "flip_row": "task/101", "until": "2026-12-10", "on_test": "tests/a.py"
                    },
                    "e.past_flipped_on": {
                        "type": "bool", "default": false,
                        "off_because": "waiting", "off_class": "deliberate",
                        "flip_row": "task/102", "until": "2026-12-10", "on_test": "tests/a.py"
                    },
                    "f.choice_off": {
                        "type": "choice", "default": "off", "choices": ["off", "warn"],
                        "off_because": "waiting", "off_class": "owner",
                        "flip_row": "task/103", "until": "2026-12-01", "on_test": "tests/a.py"
                    },
                    "trash.reap_apply": {
                        "type": "bool", "default": false,
                        "off_because": "dry run", "off_class": "deliberate",
                        "flip_row": "task/12364", "until": "2026-12-15", "on_test": "tests/a.py"
                    }
                }
            }"#,
        );
        // 2026-12-13T12:00:00Z = 1797163200
        let now_s = 1_797_163_200.0;
        let live = |_prod: &str, key: &str| match key {
            "e.past_flipped_on" => Some(Value::Bool(true)),
            "d.past_still_off" => Some(Value::Bool(false)),
            _ => None,
        };
        let reading = evaluate_catalogs(&[("fleet", &cat)], &live, now_s, "test").unwrap();
        assert_eq!(reading.switches, 6, "not_a_switch is excluded from switch count");
        let keys: Vec<(&str, &str)> = reading
            .overdue
            .iter()
            .map(|r| (r.key.as_str(), r.why.as_str()))
            .collect();
        assert_eq!(
            keys,
            vec![
                ("b.no_record", "no record"),
                ("d.past_still_off", "deliberate since 2026-12-10 (task/101)"),
                ("f.choice_off", "owner since 2026-12-01 (task/103)"),
                (
                    "trash.reap_apply",
                    "deliberate since 2026-12-03 (task/12364), grandfathered until 2026-12-15"
                ),
            ]
        );
    }

    #[test]
    fn invalid_clock_fails_closed() {
        let cat = catalog_from(r#"{"keys": {}}"#);
        assert!(evaluate_catalogs(&[("fleet", &cat)], &|_, _| None, f64::NAN, "test").is_err());
        assert!(evaluate_catalogs(&[("fleet", &cat)], &|_, _| None, -1.0, "test").is_err());
    }

    #[test]
    fn evaluate_shipped_reads_real_catalogs_and_respects_live_override() {
        let dir = std::env::temp_dir().join(format!(
            "fleet-off-census-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let global = dir.join("_global");
        std::fs::create_dir_all(&global).unwrap();
        let now_s = 1_797_163_200.0; // 2026-12-13T12:00:00Z
        let duty_off = SettingsDuty::with_homes(&global, None);
        let before = evaluate_shipped(&duty_off, now_s).unwrap();
        assert!(before.switches >= 150, "expected shipped switches: {}", before.switches);
        assert!(
            before.overdue.iter().any(|r| r.key == "trash.reap_apply"),
            "trash.reap_apply should be overdue while off"
        );
        std::fs::write(global.join("settings.json"), r#"{"trash.reap_apply": true}"#).unwrap();
        let after = evaluate_shipped(&duty_off, now_s).unwrap();
        assert!(
            !after.overdue.iter().any(|r| r.key == "trash.reap_apply"),
            "flipping trash.reap_apply on live must clear it from overdue"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
