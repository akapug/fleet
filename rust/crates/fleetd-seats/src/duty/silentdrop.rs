//! `fleet seat silent-drop [--seat S] [--once] [--dry-run] [--quiet] [--json]` (gen3 `fleetd/seats/silentdrop.py`
//! `serve` :278, `check` :231, `scan` :192, `finding` :121, `storm_reading` :84): the empty-completion detector over a
//! proxy seat's transcript tail, its delivered-only latch (`.state/silent_drop.json`) and its keyed machine alert row.
//!
//! The detector's row predicates are gen5's own (`gather.rs`, the seat reading's silent-drop fact); the latch, the alert
//! and the CLI are this module. A finding is latched by `(session, ts)` and the latch's `seats.drop_latch_s` window; the
//! preview (`--dry-run`) creates no lock file and writes nothing; `--quiet` writes the batch without posting. A failed
//! post stays owed (`pending_at` kept) and never spends the latch.

use super::*;
use crate::autocompact::binding as transcript_binding;
use crate::gather::{followed_by_nudge, is_drop, tail_lines};
use crate::pytext::{self, py_str};
use std::path::{Path, PathBuf};

const USAGE: &str = "usage: fleet seat silent-drop [--seat S] [--once] [--dry-run] [--quiet] [--json]";

/// The latch file's JSON object and its per-seat entries, as gen3 writes them.
type Latch = Map<String, Value>;
/// One finding row of the scan result.
type Finding = Map<String, Value>;

/// A delivery of one alert row: Ok(true) when the chat post landed, Ok(false) when it returned no receipt, Err on a
/// failed post. Gen3 raises from `post.machine_row`; a failed delivery stays owed and never spends the latch budget.
pub type DropPoster = Arc<dyn Fn(&Finding) -> Result<bool, String> + Send + Sync>;

fn num_of(v: Option<&Value>, default: f64) -> f64 { v.and_then(Value::as_f64).unwrap_or(default) }

fn int_of(v: Option<&Value>, default: i64) -> i64 {
    match v {
        Some(Value::Number(n)) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)).unwrap_or(default),
        Some(Value::Bool(b)) => i64::from(*b),
        _ => default,
    }
}

/// gen3 `silentdrop.epoch` (:55): one ISO timestamp as epoch seconds, None when it does not parse.
fn epoch(ts: Option<&Value>) -> Option<f64> {
    let text = ts?.as_str()?;
    fleetd_infra::time::UtcTimestamp::parse_iso_utc(text).map(|t| t.as_unix_f64())
}


/// gen3 `silentdrop.finding` (:121) over the last `count` lines: the newest drop row a nudge follows within
/// `lookahead`, as the finding map (or None).
fn finding(seat: &str, session: &str, transcript: &str, family: Option<&str>, lines: &[String], count: usize, lookahead: usize) -> Option<Finding> {
    let start = lines.len().saturating_sub(count);
    let tail = &lines[start..];
    let mut newest: Option<Finding> = None;
    for (index, line) in tail.iter().enumerate() {
        let Ok(Value::Object(row)) = serde_json::from_str::<Value>(line) else { continue };
        if is_drop(&row) && followed_by_nudge(tail, index, lookahead) {
            let mut m = Map::new();
            m.insert("seat".into(), json!(seat));
            m.insert("family".into(), family.map_or(Value::Null, |f| json!(f)));
            m.insert("transcript".into(), json!(transcript));
            m.insert("session".into(), json!(session));
            m.insert("ts".into(), row.get("timestamp").cloned().unwrap_or(Value::Null));
            let tokens = row.get("message").and_then(|m| m.get("usage")).and_then(|u| u.get("output_tokens")).cloned().unwrap_or(Value::Null);
            m.insert("output_tokens".into(), tokens);
            newest = Some(m);
        }
    }
    newest
}

/// One seat's transcript tail: `(session, transcript, family, lines, mtime)` or why it cannot be read (gen3
/// `Transcripts.read` :207 + `binding` :98).
#[allow(clippy::type_complexity)]
fn read_tail(seat: &str, record: &Map<String, Value>, census: &crate::census::Census, limit: u64) -> Result<(String, String, Option<String>, Vec<String>, f64), String> {
    if record.get("error").is_some() {
        return Err("seat record UNKNOWN".to_owned());
    }
    let (home, session) = transcript_binding(seat, record, census).map_err(str::to_owned)?;
    let path = crate::facts::newest_transcript(&home, &session)
        .ok_or_else(|| "no transcript to read (no session bound to this seat) — a drop here cannot be seen".to_owned())?;
    let lines = tail_lines(&path, limit).ok_or_else(|| "transcript vanished or could not be read".to_owned())?;
    let meta = std::fs::metadata(&path).map_err(|_| "transcript vanished or could not be read".to_owned())?;
    let mtime = meta.modified().ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    let family = record.get("family").and_then(Value::as_str).map(str::to_owned);
    let transcript = path.to_string_lossy().to_string();
    Ok((session, transcript, family, lines, mtime))
}

/// gen3 `SilentDrop.scan` (:192): `(findings, blind)` for `seats`, reading the tail of each whose record is readable.
fn scan(duty: &SeatsDuty, seats: &[String], settings: &Map<String, Value>, now: f64, census: &crate::census::Census) -> (Vec<Finding>, Vec<Value>) {
    let mut found = Vec::new();
    let mut blind = Vec::new();
    let recent = num_of(settings.get("seats.drop_recent_s"), 1200.0);
    let count = int_of(settings.get("seats.drop_recent_lines"), 400).max(0) as usize;
    let lookahead = int_of(settings.get("seats.drop_lookahead"), 8).max(0) as usize;
    let limit = int_of(settings.get("seats.transcript_tail_bytes"), 262_144).max(1) as u64;
    let reg = duty.register();
    for seat in seats {
        let record = match reg.get_map(seat) {
            Ok(Some(rec)) if rec.get("error").is_none() => rec,
            _ => { blind.push(json!({"seat": seat, "why": "seat record UNKNOWN"})); continue; }
        };
        let (session, transcript, family, lines, mtime) = match read_tail(seat, &record, census, limit) {
            Ok(tail) => tail,
            Err(why) => { blind.push(json!({"seat": seat, "why": why})); continue; }
        };
        if let Some(row) = finding(seat, &session, &transcript, family.as_deref(), &lines, count, lookahead) {
            let at = epoch(row.get("ts"));
            if at.is_none_or(|at| now - at <= recent) {
                found.push(row);
            }
        }
        if now - mtime > recent {
            blind.push(json!({"seat": seat, "why": format!(
                "silent for {:.1}h — older than the {}-minute alert window, so no finding is possible; quiet, not clean",
                (now - mtime) / 3600.0, (recent / 60.0) as i64
            )}));
        }
    }
    (found, blind)
}

fn latch_error(why: &str) -> String {
    format!("silent-drop latch UNKNOWN; nothing posted ({why})")
}

/// The latch as gen3's `read_json` reads it: a missing file is `{}`; anything that does not decode as a JSON object is
/// UNKNOWN, never an empty latch (which would re-alert every finding and lose the drops kept).
fn load_latch(path: &Path) -> Result<Latch, String> {
    match fleetd_infra::fs::read_regular(path) {
        Ok(bytes) => match serde_json::from_slice::<Value>(&bytes) {
            Ok(Value::Object(m)) => Ok(m),
            _ => Err(latch_error("the file is not a JSON object")),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Map::new()),
        Err(e) => Err(latch_error(&e.to_string())),
    }
}

fn write_latch(path: &Path, latch: &Latch) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("silent-drop latch write refused: {e}"))?;
    }
    let body = format!("{}\n", serde_json::to_string_pretty(latch).unwrap_or_else(|_| "{}".into()));
    fleetd_infra::fs::replace_atomic(path, body.as_bytes(), fleetd_infra::fs::ReplaceOptions { mode: 0o600 })
        .map_err(|e| format!("silent-drop latch write refused: {e}"))
}

fn lock_latch(path: &Path) -> Result<fleetd_infra::fs::LockGuard, String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|_| "silent-drop latch lock refused".to_owned())?;
    }
    let lock = PathBuf::from(format!("{}.lock", path.display()));
    fleetd_infra::fs::LockGuard::exclusive_until(&lock, std::time::Instant::now() + std::time::Duration::from_secs(10), std::time::Duration::from_millis(10))
        .map_err(|_| "silent-drop latch lock refused".to_owned())
}

fn drops_of(entry: &Value, row: &Finding, kept: i64) -> Vec<Value> {
    let mut drops: Vec<Value> = entry.get("drops").and_then(Value::as_array).cloned().filter(|a| !a.is_empty()).unwrap_or_default();
    if drops.is_empty() {
        if let Some(ts) = entry.get("ts").filter(|v| !v.is_null()) {
            drops.push(ts.clone());
        }
    }
    if let Some(ts) = row.get("ts").filter(|v| !v.is_null()) {
        if !drops.contains(ts) {
            drops.push(ts.clone());
        }
    }
    let keep = kept.max(0) as usize;
    if drops.len() > keep {
        drops.drain(..drops.len() - keep);
    }
    drops
}

/// The classify pass of gen3 `SilentDrop.check` (:242): marks each finding latched or alerted, and mutates `state`.
fn classify(state: &mut Latch, findings: &mut [Finding], now: f64, dry: bool, quiet: bool, latch_s: f64, kept: i64) -> Vec<Finding> {
    let mut alerted = Vec::new();
    for slot in findings.iter_mut() {
        let mut row = slot.clone();
        let seat = row.get("seat").and_then(Value::as_str).unwrap_or("").to_owned();
        let mut entry = state.get(&seat).cloned().filter(|v| v.is_object()).unwrap_or_else(|| json!({}));
        let same = entry.get("session") == row.get("session") && entry.get("ts") == row.get("ts");
        let alerted_at = entry.get("alerted_at").filter(|v| pytext::py_truthy(Some(v))).map(|v| v.as_f64().unwrap_or(0.0));
        let latched = alerted_at.is_some_and(|at| same || now - at < latch_s);
        if latched {
            row.insert("latched".into(), json!(true));
            if !dry && !same {
                let suppressed = entry.get("suppressed").and_then(Value::as_i64).unwrap_or(0) + 1;
                entry["suppressed"] = json!(suppressed);
                entry["drops"] = json!(drops_of(&entry, &row, kept));
                state.insert(seat.clone(), entry);
            }
            *slot = row;
            continue;
        }
        row.insert("latched".into(), json!(false));
        row.insert("suppressed_since_last".into(), json!(entry.get("suppressed").and_then(Value::as_i64).unwrap_or(0)));
        alerted.push(row.clone());
        if !dry {
            let mut next = Map::new();
            next.insert("ts".into(), row.get("ts").cloned().unwrap_or(Value::Null));
            next.insert("session".into(), row.get("session").cloned().unwrap_or(Value::Null));
            next.insert("suppressed".into(), json!(0));
            next.insert("drops".into(), json!(drops_of(&entry, &row, kept)));
            next.insert(if quiet { "alerted_at".into() } else { "pending_at".into() }, json!(now));
            state.insert(seat, Value::Object(next));
        }
        *slot = row;
    }
    alerted
}

/// gen3 `SilentDrop.check` (:231): `(result, notes)` or Err (the refusal text).
fn check(
    duty: &SeatsDuty,
    seats: &[String],
    settings: &Map<String, Value>,
    now: f64,
    dry: bool,
    quiet: bool,
    poster: &DropPoster,
) -> Result<(Value, Vec<String>), String> {
    let path = duty.global_dir.join(".state").join("silent_drop.json");
    let census = duty.walk_census();
    let (mut findings, blind) = scan(duty, seats, settings, now, &census);
    let latch_s = num_of(settings.get("seats.drop_latch_s"), 900.0);
    let kept = int_of(settings.get("seats.drop_instants_kept"), 10);
    let mut notes: Vec<String> = Vec::new();
    let alerted = if dry {
        let mut state = load_latch(&path)?;
        classify(&mut state, &mut findings, now, true, quiet, latch_s, kept)
    } else {
        let _guard = lock_latch(&path)?;
        let mut state = load_latch(&path)?;
        let alerted = classify(&mut state, &mut findings, now, false, quiet, latch_s, kept);
        write_latch(&path, &state)?;
        alerted
    };
    if !dry && !quiet {
        for row in &alerted {
            let seat = row.get("seat").and_then(Value::as_str).unwrap_or("");
            let landed = match poster(row) {
                Ok(receipt) if receipt => true,
                Ok(_) => { notes.push(format!("fleet seat silent-drop: chat post failed ({seat}): no delivery receipt")); false }
                Err(why) => { notes.push(format!("fleet seat silent-drop: chat post failed ({seat}): {why}")); false }
            };
            let _guard = lock_latch(&path).map_err(|_| "silent-drop confirmation lock refused; delivery remains owed".to_owned())?;
            let mut state = load_latch(&path)?;
            if let Some(Value::Object(mut entry)) = state.get(seat).cloned() {
                if entry.get("pending_at").and_then(Value::as_f64) == Some(now) {
                    entry.remove("pending_at");
                    if landed {
                        entry.insert("alerted_at".into(), json!(now));
                    }
                    state.insert(seat.to_owned(), Value::Object(entry));
                    write_latch(&path, &state)?;
                }
            }
        }
    }
    Ok((json!({"findings": findings, "alerted": alerted, "blind": blind}), notes))
}

fn json_text(v: &Value) -> String { serde_json::to_string(v).unwrap_or_else(|_| "null".into()) }

fn serve(duty: &SeatsDuty, call: &Call<'_>, rest: &[String], poster: &DropPoster) -> CliAnswer {
    let usage = || CliAnswer::refuse(2, USAGE.to_owned());
    let (mut flags, mut seat_arg, mut i) = (std::collections::BTreeSet::new(), None::<String>, 0usize);
    while i < rest.len() {
        match rest[i].as_str() {
            "--seat" => {
                let Some(v) = rest.get(i + 1) else { return usage() };
                seat_arg = Some(v.clone());
                i += 2;
            }
            w @ ("--once" | "--dry-run" | "--quiet" | "--json") => { flags.insert(w.to_owned()); i += 1; }
            _ => return usage(),
        }
    }
    if seat_arg.as_deref().is_some_and(|s| !fleetd_infra::seat_name::valid_name(s)) {
        return usage();
    }
    let reg = duty.register();
    let seats: Vec<String> = match &seat_arg {
        Some(s) => vec![s.clone()],
        None => {
            let names = reg.names().unwrap_or_default();
            names.into_iter().filter(|s| {
                reg.get_map(s).ok().flatten().and_then(|r| r.get("harness").and_then(Value::as_str).map(|h| h == "claude-proxy")).unwrap_or(false)
            }).collect()
        }
    };
    let dry = flags.contains("--dry-run");
    let quiet = flags.contains("--quiet");
    if !dry {
        for seat in &seats {
            if let Some(denied) = may_act(duty, call, "silent-drop", seat) {
                return denied;
            }
        }
    }
    let settings = match start_settings_map(&duty.global_dir) {
        Ok(m) => m,
        Err(why) => return CliAnswer::refuse(1, format!("fleet seat silent-drop: the settings did not read: {why}")),
    };
    let now = record::now_epoch();
    let (result, notes) = match check(duty, &seats, &settings, now, dry, quiet, poster) {
        Ok(done) => done,
        Err(why) => {
            let mut a = CliAnswer::refuse(1, format!("fleet seat silent-drop: {why}"));
            a.rc = 1;
            return a;
        }
    };
    let mut answer = if flags.contains("--json") {
        CliAnswer::out(0, vec![json_text(&result)])
    } else {
        let findings = result.get("findings").and_then(Value::as_array).cloned().unwrap_or_default();
        let blind = result.get("blind").and_then(Value::as_array).cloned().unwrap_or_default();
        let mut lines: Vec<String> = findings.iter().map(|r| {
            let tail = if r.get("latched").and_then(Value::as_bool) == Some(true) { " (latched)" }
                else if dry { " WOULD ALERT" } else { " ALERTED" };
            let tokens = match r.get("output_tokens") {
                Some(Value::Null) | None => "None".to_owned(),
                Some(v) => py_str(Some(v)),
            };
            format!("{}: drop output_tokens={} ts={}{}", py_str(r.get("seat")), tokens, py_str(r.get("ts")), tail)
        }).collect();
        if lines.is_empty() {
            if blind.is_empty() {
                lines.push("no drops detected".to_owned());
            } else {
                lines.push(format!(
                    "no drops detected in {} seat(s) — {} COULD NOT BE SCANNED, so this is not a clean bill",
                    seats.len().saturating_sub(blind.len()), blind.len()
                ));
            }
        }
        for b in &blind {
            lines.push(format!("  UNSCANNED {:<9} {}", py_str(b.get("seat")), py_str(b.get("why"))));
        }
        CliAnswer::out(0, lines)
    };
    answer.notes = notes;
    answer
}

/// `fleet seat silent-drop` router arm: uses the duty's bound poster (`with_drop_poster`), else a poster that names the
/// missing binding (a failed delivery stays owed, never latches).
pub(super) fn seat_silent_drop(duty: &SeatsDuty, call: &Call<'_>, rest: &[String]) -> CliAnswer {
    let poster: DropPoster = duty.drop_poster.clone().unwrap_or_else(|| Arc::new(|_| Err("no chat poster is bound to this front's duty 2".to_owned())));
    seat_silent_drop_on(duty, call, rest, poster)
}

/// `fleet seat silent-drop` over an injected poster (the `seat_fold_undo_on` seam pattern; a tooth binds its fake).
pub fn seat_silent_drop_on(duty: &SeatsDuty, call: &Call<'_>, rest: &[String], poster: DropPoster) -> CliAnswer {
    serve(duty, call, rest, &poster)
}
