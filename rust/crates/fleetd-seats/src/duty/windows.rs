use super::*;

const WINDOW_USAGE: &str = "usage: fleet seat window <seat> [<tokens>|default] [--json]";

fn windowless_program(record: &Map<String, Value>) -> Option<String> {
    if claude_harness(record) { return None; }
    let named = record.get("cli").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned)
        .or_else(|| crate::recipe::program_row(record).map(|row| row.name)
            .filter(|name| !name.is_empty() && *name != crate::recipe::VENDOR_CLI).map(str::to_owned));
    Some(named.unwrap_or_else(|| "the program".to_owned()))
}

fn inherited_window(smap: &Map<String, Value>, record: &Map<String, Value>, seat: &str) -> (Option<i64>, String) {
    if let Some(program) = windowless_program(record) {
        return (None, format!("{program} takes no compaction-window number"));
    }
    if record.get("harness").and_then(Value::as_str) == Some(crate::recipe::CLAUDE_PROXY) {
        if let Some(&n) = start_env::home_windows(record).get(crate::recipe::WINDOW_ENV) { return (Some(n), "config_home.settings".into()); }
        let fenv = crate::recipe::family_env(&seat_env_words(smap), record.get("family").and_then(Value::as_str), Some(record.get("seat").and_then(Value::as_str).unwrap_or(seat)));
        if let Some(n) = positive_int_val(fenv.get(crate::recipe::WINDOW_ENV).map(|s| Value::String(s.clone())).as_ref()) { return (Some(n), "seat.env".into()); }
        if let Some(n) = positive_int_val(record.get("launch_env").and_then(|e| e.get("CLAUDE_CODE_AUTO_COMPACT_WINDOW"))) { return (Some(n), "record.launch_env".into()); }
        return (None, "none".into());
    }
    (positive_int_val(smap.get("seatconfig.auto_compact_window")).or(Some(1_000_000)), "seatconfig.auto_compact_window".into())
}

/// The window the settings words give `seat` and who says it: its own word, else the environment's (seat.env, the
/// record's launch words), else its memory profile's, else what it inherits.
fn window_said_by(global: &Path, smap: &Map<String, Value>, record: &Map<String, Value>, seat: &str, cap: i64) -> (Option<i64>, String) {
    if let Some(n) = crate::recipe::seat_window_override(&setting_words(smap, crate::recipe::SEAT_WINDOWS_KEY), seat, cap) {
        return (Some(n), crate::recipe::SEAT_WINDOWS_KEY.into());
    }
    let (inherited, source) = inherited_window(smap, record, seat);
    let get = |k: &str| smap.get(k);
    if crate::profiles::used(get) && !matches!(source.as_str(), "seat.env" | "record.launch_env") {
        let native = smap.get("seats.native_family").and_then(Value::as_str).or(Some("claude"));
        let named = crate::profiles::Named::of(global, seat, record, native);
        let env = crate::recipe::family_env(&seat_env_words(smap), named.family.as_deref(), Some(seat));
        let set = crate::profiles::value(get, named.who(), crate::recipe::SEAT_WINDOWS_KEY).and_then(|(name, v)| Some((name, v.parse::<i64>().ok()?)));
        if let Some((name, n)) = set.filter(|(_, n)| *n <= cap && !env.contains_key(crate::recipe::WINDOW_ENV)) {
            return (Some(n), format!("profile {name}"));
        }
    }
    (inherited, source)
}

/// The window a start of `seat` gets and who says it — [`window_said_by`]'s answer wrapped in the truth of
/// [`windowless_program`]: for a program that takes no window number every word resolved names a number that
/// reaches nobody, so the answer is none and says so (a word the seat itself is given is named as dead).
fn window_now(global: &Path, smap: &Map<String, Value>, record: &Map<String, Value>, seat: &str, cap: i64) -> (Option<i64>, String) {
    let (window, source) = window_said_by(global, smap, record, seat, cap);
    let Some(program) = windowless_program(record) else { return (window, source) };
    let said = if window.is_some() {
        format!("{program} takes no compaction-window number; {source} names one that reaches nobody")
    } else {
        format!("{program} takes no compaction-window number")
    };
    (None, said)
}

/// The window words of the settings give `seat` (its own, its environment's, its profile's), and which; None when it only
/// inherits `seatconfig.auto_compact_window`, and None for a program that takes no window number at all
/// ([`windowless_program`]: a word fleet keeps reaches it nobody, so it sizes nothing). For the readers that size a
/// session whose process and record do not say.
pub fn window_said(global: &Path, record: &Map<String, Value>, seat: &str) -> Option<(i64, String)> {
    let smap = start_settings_map(global).ok()?; // fail-open-allow: the caller reads seatconfig.auto_compact_window next and reports its fault
    // start_settings_map already merges the shipped catalog's defaults under the file's words, so the cap reads
    // seat.window_cap's shipped default (4,000,000) when the file says nothing: the catalog's value, never a copy of it.
    let cap = smap.get(crate::recipe::WINDOW_CAP_KEY).and_then(Value::as_i64).unwrap_or_else(|| shipped_num(crate::recipe::WINDOW_CAP_KEY) as i64);
    let (n, source) = window_now(global, &smap, record, seat, cap);
    n.filter(|_| source != "seatconfig.auto_compact_window").map(|n| (n, source))
}

impl SeatsDuty {
    /// What `fleet settings explain KEY --seat S` says: the value S reads for a key a memory profile may set, and which word won.
    pub fn profile_said(&self, seat: Option<&str>, key: &str) -> Vec<String> {
        use crate::recipe::{SEAT_WINDOWS_KEY, WINDOW_CAP_KEY};
        use fleetd_infra::scoped_words::{ARMS, PROFILES, PROFILE_KEYS};
        let smap = match start_settings_map(&self.global_dir) { Ok(m) => m, Err(err) => return vec![format!("  the settings did not read: {err}")] };
        let records = match self.records() { Ok(r) => r, Err(err) => return vec![format!("  the register did not read: {err}")] };
        let get = |k: &str| smap.get(k);
        let native = smap.get("seats.native_family").and_then(Value::as_str);
        let mut out = Vec::new();
        if key == "runnext.move_seats" {
            let unheard: Vec<&str> = crate::profiles::list(smap.get(key)).into_iter()
                .filter(|w| *w != "measured" && !records.contains_key(*w)).collect();
            if !unheard.is_empty() {
                out.push(format!("  {key}: {} names no seat fleet knows (it reads bare seat names; `fleet seat list` has them)", unheard.join(", ")));
            }
            return out;
        }
        if let Some(seat) = seat {
            let Some(record) = records.get(seat) else { return vec![format!("  no seat named {seat}")] };
            let named = crate::profiles::Named::of(&self.global_dir, seat, record, native);
            let tier = named.tier.as_deref().unwrap_or("UNKNOWN");
            let tier = fleetd_infra::scoped_words::TIERS.iter().find(|(_, word)| *word == tier).map_or_else(|| tier.to_owned(), |(number, word)| format!("{word}, {number}"));
            let who = format!("  {seat} (family {}, tier {})", named.family.as_deref().unwrap_or("UNKNOWN"), tier);
            let profile = crate::profiles::value(get, named.who(), key);
            let env = crate::recipe::family_env(&seat_env_words(&smap), named.family.as_deref(), Some(seat));
            out.push(if key == PROFILES {
                crate::profiles::whole(get, named.who()).to_string()
            } else if !PROFILE_KEYS.iter().any(|(k, _)| *k == key) {
                format!("{who}: no profile sets {key}; the value above is every seat's")
            } else if key == SEAT_WINDOWS_KEY {
                let cap = smap.get(WINDOW_CAP_KEY).and_then(Value::as_i64).unwrap_or_else(|| shipped_num(WINDOW_CAP_KEY) as i64);
                let (n, source) = window_now(&self.global_dir, &smap, record, seat, cap);
                if windowless_program(record).is_some() {
                    format!("{who}: {source}")
                } else {
                    format!("{who}: {} from {source}, at its next start", n.map_or_else(|| "Claude Code's own".to_owned(), |n| n.to_string()))
                }
            } else if key == ARMS {
                match crate::profiles::arm(get, named.who()) {
                    Some((f, source)) => format!("{who}: {f} from {source}, at its next start"),
                    None => format!("{who}: Claude Code's own, no word names it"),
                }
            } else if let Some(pct) = env.get("FLEET_CARRY_MAX_PCT").filter(|_| key == "compaction.carry_max_pct") {
                format!("{who}: {pct} from seat.env, which wins over a profile, at its next start")
            } else if let Some((name, value)) = profile {
                format!("{who}: {value} from profile {name}")
            } else {
                format!("{who}: the value above, no profile of it sets {key}")
            });
        }
        let table = crate::tiers::load_tier_table(&self.global_dir);
        // A family the release names itself (zai) is no slip of this host's when it runs none.
        let shipped = crate::profiles::list(shipped_defaults().get(crate::profiles::OF));
        let named_other = |name: &str| native == Some(name) || shipped.iter().any(|w| w.split_once('=').is_some_and(|(n, _)| n == name))
            || records.values().any(|r| r.get("family").and_then(Value::as_str) == Some(name))
            || table.iter().any(|m| m.get("tier").and_then(Value::as_str) == Some(name));
        out.extend(crate::profiles::unheard(get, |s| records.contains_key(s), named_other).into_iter().map(|l| format!("  {l}")));
        out
    }
}

pub(super) fn seat_window(duty: &SeatsDuty, call: &Call<'_>, rest: &[String]) -> CliAnswer {
    use crate::recipe::{MIN_WINDOW_TOKENS, SEAT_WINDOWS_KEY, WINDOW_CAP_KEY};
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
    let smap = match read_settings_file(&duty.global_dir) { Ok(m) => m, Err(err) => return CliAnswer::refuse(1, format!("fleet seat window: {err}")) };
    let cap = smap.get(WINDOW_CAP_KEY).and_then(Value::as_i64).unwrap_or_else(|| shipped_num(WINDOW_CAP_KEY) as i64);
    let ((reset_target, reset_source), as_json) = (inherited_window(&smap, &record, seat), flags.contains("--json"));
    if words.len() == 1 {
        let (window, source) = window_now(&duty.global_dir, &smap, &record, seat, cap);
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
    let Some(write) = &duty.seat_word else { return CliAnswer::refuse(1, "fleet seat window: no settings writer is bound to this front's duty 2".into()) };
    let who = call.caller_text("name").filter(|s| !s.is_empty()).unwrap_or("caller");
    let edit = |held: &[String]| crate::recipe::set_window_word(held, seat, tokens);
    if let Err(err) = write(who, SEAT_WINDOWS_KEY, &format!("fleet seat window {seat} {raw}"), &edit) {
        return CliAnswer::refuse(1, format!("fleet seat window: settings write failed: {err}"));
    }
    let (window, source) = match windowless_program(&record) {
        Some(program) if tokens.is_some() => (None, format!("{program} takes no compaction-window number; {SEAT_WINDOWS_KEY} names one that reaches nobody")),
        _ => (tokens.or(reset_target), if tokens.is_some() { SEAT_WINDOWS_KEY.to_owned() } else { reset_source }),
    };
    if as_json { return CliAnswer::out(0, vec![json!({"seat": seat, "window": window, "requested": tokens, "source": source, "status": "saved_not_applied"}).to_string()]); }
    CliAnswer::out(0, vec![format!("fleet seat window: {seat} -> {} ({source}); status=saved_not_applied", window.map(|v| v.to_string()).unwrap_or_else(|| "none".into()))])
}
