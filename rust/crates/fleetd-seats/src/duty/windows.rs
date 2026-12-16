use super::*;

const WINDOW_USAGE: &str = "usage: fleet seat window <seat> [<tokens>|default] [--json]";

fn inherited_window(smap: &Map<String, Value>, record: &Map<String, Value>, seat: &str) -> (Option<i64>, &'static str) {
    if record.get("harness").and_then(Value::as_str) == Some(crate::recipe::CLAUDE_PROXY) {
        if let Some(&n) = start_env::home_windows(record).get(crate::recipe::WINDOW_ENV) { return (Some(n), "config_home.settings"); }
        let fenv = crate::recipe::family_env(&seat_env_words(smap), record.get("family").and_then(Value::as_str), Some(record.get("seat").and_then(Value::as_str).unwrap_or(seat)));
        if let Some(n) = positive_int_val(fenv.get(crate::recipe::WINDOW_ENV).map(|s| Value::String(s.clone())).as_ref()) { return (Some(n), "seat.env"); }
        if let Some(n) = positive_int_val(record.get("launch_env").and_then(|e| e.get("CLAUDE_CODE_AUTO_COMPACT_WINDOW"))) { return (Some(n), "record.launch_env"); }
        return (None, "none");
    }
    (positive_int_val(smap.get("seatconfig.auto_compact_window")).or(Some(1_000_000)), "seatconfig.auto_compact_window")
}

/// `fleet seat window <seat> [<tokens>|default] [--json]` (gen3 `cli_window.rs` / `window.py`, hotfix `9e5adc01890b`).
pub(super) fn seat_window(duty: &SeatsDuty, call: &Call<'_>, rest: &[String]) -> CliAnswer {
    use crate::recipe::{DEFAULT_WINDOW_CAP, MIN_WINDOW_TOKENS, SEAT_WINDOWS_KEY, WINDOW_CAP_KEY};
    let (words, flags) = match parse(rest, &["--json"]) {
        Scan::Help => return CliAnswer::refuse(2, WINDOW_USAGE.into()),
        Scan::Unknown(flag) => return CliAnswer::refuse(2, format!("fleet seat window: unknown flag {flag}\n{WINDOW_USAGE}")),
        Scan::Words(w, f) => (w, f),
    };
    if !(1..=2).contains(&words.len()) { return CliAnswer::refuse(2, format!("fleet seat window: one seat and optional tokens|default\n{WINDOW_USAGE}")); }
    let seat = &words[0];
    let record = match duty.register().get_map(seat) {
        Ok(Some(rec)) => rec,
        Ok(None) => return CliAnswer::refuse(1, format!("fleet seat window: no seat named {seat}")),
        Err(err) => return CliAnswer::refuse(1, format!("fleet seat window: the register did not read: {err}")),
    };
    // Raw, not resolved: this verb rewrites the whole file, and a resolved read would write lapsed doses' priors back
    // without their ledger rows.
    let mut smap = match read_settings_file(&duty.global_dir) { Ok(m) => (*m).clone(), Err(err) => return CliAnswer::refuse(1, format!("fleet seat window: {err}")) };
    let cap = smap.get(WINDOW_CAP_KEY).and_then(Value::as_i64).unwrap_or(DEFAULT_WINDOW_CAP);
    let (held, (reset_target, reset_source), as_json) = (setting_words(&smap, SEAT_WINDOWS_KEY), inherited_window(&smap, &record, seat), flags.contains("--json"));
    if words.len() == 1 {
        let (window, source) = match crate::recipe::seat_window_override(&held, seat, cap) { Some(n) => (Some(n), SEAT_WINDOWS_KEY), None => (reset_target, reset_source) };
        if as_json { return CliAnswer::out(0, vec![json!({"seat": seat, "window": window, "source": source, "reset_target": reset_target, "reset_source": reset_source}).to_string()]); }
        let show = |n: Option<i64>| n.map(|v| v.to_string()).unwrap_or_else(|| "none".into());
        return CliAnswer::out(0, vec![format!("{seat}: window={} ({source}); reset_target={} ({reset_source})", show(window), show(reset_target))]);
    }
    if let Err(ans) = require_manage(duty, call, "fleet seat window", Some(seat)) { return ans; }
    let raw = &words[1];
    let tokens = if matches!(raw.to_lowercase().as_str(), "default" | "reset" | "inherit") { None } else {
        let Some(n) = crate::recipe::parse_py_int(raw) else {
            return CliAnswer::refuse(2, format!("fleet seat window: '{raw}' is not an integer in [{MIN_WINDOW_TOKENS}, {cap}] or default\n{WINDOW_USAGE}"));
        };
        if !(MIN_WINDOW_TOKENS..=cap).contains(&n) {
            return CliAnswer::refuse(2, format!("fleet seat window: {n} is outside [{MIN_WINDOW_TOKENS}, {cap}] ({WINDOW_CAP_KEY})\n{WINDOW_USAGE}"));
        }
        Some(n)
    };
    if tokens.is_some() && record.get("launcher").is_some_and(|v| !matches!(v, Value::Null | Value::Bool(false)) && v.as_str() != Some("")) {
        return CliAnswer::refuse(2, format!("fleet seat window: refused - seat {seat} uses a registered launcher that owns its launch command; reset to default is still permitted"));
    }
    smap.insert(SEAT_WINDOWS_KEY.into(), Value::Array(crate::recipe::set_window_word(&held, seat, tokens).into_iter().map(Value::String).collect()));
    let mut bytes = match serde_json::to_vec_pretty(&Value::Object(smap)) { Ok(b) => b, Err(err) => return CliAnswer::refuse(1, format!("fleet seat window: settings encode failed: {err}")) };
    bytes.push(b'\n');
    if let Err(err) = fleetd_infra::fs::replace_atomic(&duty.global_dir.join("settings.json"), &bytes, fleetd_infra::fs::ReplaceOptions { mode: 0o600 }) {
        return CliAnswer::refuse(1, format!("fleet seat window: settings write failed: {err}"));
    }
    let (window, source) = (tokens.or(reset_target), if tokens.is_some() { SEAT_WINDOWS_KEY } else { reset_source });
    if as_json { return CliAnswer::out(0, vec![json!({"seat": seat, "window": window, "requested": tokens, "source": source, "status": "saved_not_applied"}).to_string()]); }
    CliAnswer::out(0, vec![format!("fleet seat window: {seat} -> {} ({source}); status=saved_not_applied", window.map(|v| v.to_string()).unwrap_or_else(|| "none".into()))])
}
