use super::*;

/// The page `fleet seat window --help` prints, and the tail of every refusal that ends in code 2 (unknown flag, too
/// many words, a number outside the range): the first line is the usage alone, as other tests and scenarios read it.
/// Each sentence below is what [`seat_window`] does: one seat and nothing else only reads ([`window_now`]);
/// `default`/`reset`/`inherit` writes no number, so the seat takes back the one it inherits (`inherited_window`);
/// a number is written to the settings at once and reaches the program at its next start, never the one running
/// (the answer's own `status=saved_not_applied`, and `profile_said`'s "at its next start" for the same key); a seat
/// whose program takes no window number keeps the word and no number reaches it ([`windowless_program`]).
const WINDOW_USAGE: &str = "usage: fleet seat window <seat> [<tokens>|default] [--json]
The number of tokens after which the agent's program compacts its talk. With one seat and nothing else the call only reads: it prints the seat's window and the word that says it. `default` writes no number, so the seat takes back the one its settings, seat.env or family already give. A number is saved to the settings at once and counts from the agent's next start, never the one running now (status=saved_not_applied). A seat whose program takes no window number keeps the word, but no number reaches it.
example: fleet seat window my-agent 200000";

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
    let cap = crate::recipe::WINDOW_CAP_TOKENS;
    let (n, source) = window_now(global, &smap, record, seat, cap);
    n.filter(|_| source != "seatconfig.auto_compact_window").map(|n| (n, source))
}

impl SeatsDuty {
    /// What `fleet settings explain KEY --seat S` says: the value S reads for a key a memory profile may set, and which word won.
    pub fn profile_said(&self, seat: Option<&str>, key: &str) -> Vec<String> {
        use crate::recipe::{SEAT_WINDOWS_KEY, WINDOW_CAP_TOKENS};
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
                let cap = WINDOW_CAP_TOKENS;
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

/// The least window a start of this seat can hand Claude Code.
fn least_window(record: &Map<String, Value>) -> i64 {
    let model = record.get("model").and_then(Value::as_str);
    if crate::recipe::not_claudes_model(model) { crate::recipe::MIN_WINDOW_TOKENS } else { crate::recipe::CLAUDE_MIN_WINDOW_TOKENS }
}

/// How long `fleet seat add` waits for a model server to list its models.
const SERVER_LIMIT: std::time::Duration = std::time::Duration::from_secs(2);
/// A model list past this is not read.
const SERVER_REPLY_BYTES: usize = 4 * 1024 * 1024;

/// The `max_model_len` the model server at `url` lists for `model` in `/v1/models`, asked once with the seat's own key
/// where it names one. The key goes to curl on stdin, never argv; no redirect is followed.
fn served_window(url: &str, token_file: Option<&str>, model: &str) -> Result<i64, String> {
    let mut config = Vec::new();
    let mut line = |name: &str, value: &str| {
        config.extend_from_slice(format!("{name} = ").as_bytes());
        fleetd_infra::curlcfg::curl_quote(&mut config, value.as_bytes());
        config.push(b'\n');
    };
    line("url", &format!("{}/v1/models", url.trim_end_matches('/')));
    line("noproxy", "127.0.0.1,localhost,::1");
    if let Some(path) = token_file {
        let key = fleetd_infra::fs::read_regular(Path::new(path)).map_err(|e| format!("the key file did not read: {e}"))?;
        let key = String::from_utf8(key).map_err(|_| "the key file is not text".to_owned())?;
        line("header", &format!("Authorization: Bearer {}", key.trim()));
    }
    let limit = SERVER_LIMIT.as_secs().to_string();
    let mut cmd = std::process::Command::new("curl");
    cmd.args(["-q", "--silent", "--fail", "--globoff", "--proto", "=https,http", "--max-redirs", "0", "--max-time", &limit, "--config", "-"]);
    let got = fleetd_infra::child::capped(&mut cmd, Some(&config), SERVER_LIMIT + std::time::Duration::from_secs(1), SERVER_REPLY_BYTES)
        .map_err(|e| format!("curl did not start: {e}"))?;
    if !got.finished() || got.code() != Some(0) { return Err("the server gave no model list in 2 s".into()); }
    let doc: Value = serde_json::from_slice(&got.out).map_err(|_| "the server's model list is not JSON".to_owned())?;
    let listed = doc.get("data").and_then(Value::as_array).into_iter().flatten().find(|m| m.get("id").and_then(Value::as_str) == Some(model))
        .ok_or_else(|| format!("the server does not list {model}"))?;
    listed.get("max_model_len").and_then(Value::as_i64).filter(|n| *n > 0).ok_or_else(|| "the server's list names no max_model_len for it".into())
}

/// What `fleet seat add` says and does about the window of a seat on a model server of its own (`--endpoint`):
/// Claude Code takes such a model for a larger one and the server refuses the prompt. The server's `max_model_len`
/// becomes the seat's window through `seat window`'s one write; a window already set for the seat by hand stays,
/// and nothing is asked. None for any other seat.
pub(super) fn window_from_server(duty: &SeatsDuty, call: &Call<'_>, seat: &str, record: &Map<String, Value>) -> Option<String> {
    use crate::recipe::{SEAT_WINDOWS_KEY, WINDOW_CAP_TOKENS, WINDOW_NAMES};
    let url = record.get("endpoint").and_then(Value::as_str).filter(|_| claude_harness(record))?;
    let by_hand = format!("`fleet seat window {seat} TOKENS` sets it");
    let unknown = |why: String| Some(format!("  the window of this model is not known ({why}); {by_hand}"));
    let smap = match start_settings_map(&duty.global_dir) { Ok(m) => m, Err(err) => return unknown(format!("the settings did not read: {err}")) };
    let own = |words: &[String]| words.iter().any(|w| w.split_once('=').is_some_and(|(name, _)| name == seat));
    let env = crate::recipe::family_env(&seat_env_words(&smap), record.get("family").and_then(Value::as_str), Some(seat));
    if own(&setting_words(&smap, SEAT_WINDOWS_KEY)) || WINDOW_NAMES.iter().any(|n| env.contains_key(*n)) {
        return Some(format!("  its window: kept as set by hand (`fleet seat window {seat}` shows it)"));
    }
    let Some(model) = record.get("model").and_then(Value::as_str).filter(|m| !m.is_empty()) else { return unknown("no --model names one".into()) };
    let token_file = record.get("token_file").and_then(Value::as_str);
    let tokens = match served_window(url, token_file, model) { Ok(n) => n, Err(why) => return unknown(why) };
    let least = least_window(record);
    if !(least..=WINDOW_CAP_TOKENS).contains(&tokens) {
        return Some(format!("  the server takes {tokens} tokens for {model}, outside the [{least}, {WINDOW_CAP_TOKENS}] a window can be: none was set"));
    }
    if require_manage(duty, call, "fleet seat add", Some(seat)).is_err() {
        return unknown(format!("the server takes {tokens}, and you may not set this seat's window"));
    }
    let Some(write) = &duty.seat_word else { return unknown("no settings writer is bound".into()) };
    let who = call.caller_text("name").filter(|s| !s.is_empty()).unwrap_or("caller");
    // A word written since the read above is a hand's: it stays.
    let edit = |held: &[String]| if own(held) { held.to_vec() } else { crate::recipe::set_window_word(held, seat, Some(tokens)) };
    match write(who, SEAT_WINDOWS_KEY, &format!("fleet seat add {seat}: the model server lists max_model_len {tokens}"), &edit) {
        Ok(()) => Some(format!("  its window: {tokens} tokens, what the server lists for {model} ({SEAT_WINDOWS_KEY})")),
        Err(err) => unknown(format!("the server takes {tokens}; the settings write failed: {err}")),
    }
}

pub(super) fn seat_window(duty: &SeatsDuty, call: &Call<'_>, rest: &[String]) -> CliAnswer {
    use crate::recipe::{SEAT_WINDOWS_KEY, WINDOW_CAP_TOKENS};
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
    let cap = WINDOW_CAP_TOKENS;
    let ((reset_target, reset_source), as_json) = (inherited_window(&smap, &record, seat), flags.contains("--json"));
    if words.len() == 1 {
        let (window, source) = window_now(&duty.global_dir, &smap, &record, seat, cap);
        if as_json { return CliAnswer::out(0, vec![json!({"seat": seat, "window": window, "source": source, "reset_target": reset_target, "reset_source": reset_source}).to_string()]); }
        let show = |n: Option<i64>| n.map(|v| v.to_string()).unwrap_or_else(|| "none".into());
        return CliAnswer::out(0, vec![format!("{seat}: window={} ({source}); reset_target={} ({reset_source})", show(window), show(reset_target))]);
    }
    if let Err(ans) = require_manage(duty, call, "fleet seat window", Some(seat)) { return ans; }
    let raw = &words[1];
    // A window reaches a program that takes no number at all from nowhere, so its word is held to fleet's least only.
    let least = if windowless_program(&record).is_some() { crate::recipe::MIN_WINDOW_TOKENS } else { least_window(&record) };
    let tokens = if matches!(raw.to_lowercase().as_str(), "default" | "reset" | "inherit") { None } else {
        let Some(n) = crate::recipe::parse_py_int(raw) else {
            return CliAnswer::refuse(2, format!("fleet seat window: '{raw}' is not an integer in [{least}, {cap}] or default\n{WINDOW_USAGE}"));
        };
        if !(least..=cap).contains(&n) {
            let why = if n >= crate::recipe::MIN_WINDOW_TOKENS && n < least { format!(" (Claude Code takes no smaller window than {least} for a Claude model)") } else { String::new() };
            return CliAnswer::refuse(2, format!("fleet seat window: {n} is outside [{least}, {cap}]{why}\n{WINDOW_USAGE}"));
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

#[cfg(test)]
mod window_help {
    use super::*;

    /// The help keeps its first line, says in a sentence what the call does and shows one that can be typed.
    #[test]
    fn help_of_window_says_what_the_number_is() {
        for (page, first, example) in [
            (WINDOW_USAGE, "usage: fleet seat window <seat> [<tokens>|default] [--json]", "example: fleet seat window "),
        ] {
            assert_eq!(page.lines().next(), Some(first));
            assert!(page.lines().any(|l| l.trim_start().starts_with(example)), "no line {example:?} in: {page}");
            assert!(page.lines().skip(1).any(|l| l.trim_end().ends_with('.') && l.split_whitespace().count() > 6), "no sentence in: {page}");
        }
    }
}
