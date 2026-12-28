
use crate::beaconcensus::SeatSide;
use crate::owedindex::{self, Query};
use crate::readop::now_epoch;
use crate::render::{launder, truthy};
use crate::roster;
use crate::settings::Settings;
use crate::store::{dm_room, ChatStore};
use fleetd_infra::duty::CliAnswer;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

const SEATS_USAGE: &str =
    "usage: fleet chat seats [--all] [--room R]  (the roster: presence, pending, home room, status; --all shows absent seats)";
const SEATS_FOR_USAGE: &str =
    "       fleet chat seats --for <tip|meld room|review row> [--json]  (who can take that review now, and the one reason each other seat can't)";
const ROSTER_FAILED: &str =
    "  ⚠ THE ROSTER DID NOT VALIDATE — the rows below are RAW and unverified. Fix the roster before trusting this screen.";
const CLAIMS_USAGE: &str =
    "usage: fleet chat claims [--json]  (the live leases; the `lease` field is YOUR OWN token, shown only for rows this seat holds)";

fn asks_help(args: &[String]) -> bool {
    args.iter().any(|a| a == "-h" || a == "--help" || a == "help")
}

fn dot(word: &str) -> &'static str {
    match word {
        "fresh" => "\u{1f7e2}",
        "quiet" => "\u{1f7e1}",
        "unverified" | "unattended" => "\u{1f7e0}",
        "reachable" => "\u{1f535}",
        "online" => "\u{1f7e3}",
        "resting" => "\u{1f4a4}",
        "elsewhere" => "\u{1f310}",
        "unknown" => "\u{2754}",
        _ => "\u{26ab}",
    }
}

fn presence(word: &str, state: &str, reason: &str) -> &'static str {
    match state {
        "Paused" if fleetd_seats::wake::rest::says_answers(reason) => return "reachable",
        "Paused" => return "resting",
        "Unattended" => return "unattended",
        fleetd_seats::state::ELSEWHERE => return "elsewhere",
        _ => {}
    }
    match word {
        "fresh" => return "fresh",
        "quiet" => return "quiet",
        "unverified" => return "unverified",
        "unknown" => return "unknown",
        _ => {}
    }
    match state {
        "Listening" => "reachable",
        "Working" | "Frozen" | "Not listening" | "Stuck" | "Cut off" => "online",
        "Asleep" | "Saved only" | "Crashed" | "Gone" | "Retired" | "Archived" => "absent",
        _ => "unknown",
    }
}

fn roster_age(seconds: f64) -> String {
    if seconds.max(0.0) < 60.0 {
        "<1m".into()
    } else {
        fleetd_infra::time::age_m_hm(seconds)
    }
}

fn roster_clip(text: &str, limit: usize) -> String {
    let clean: String = launder(text).chars().filter(|c| *c != '\t').collect();
    let trimmed = clean.trim();
    let mut end = trimmed.len().min(limit);
    while !trimmed.is_char_boundary(end) {
        end -= 1;
    }
    trimmed[..end].to_string()
}

fn pad(text: &str, width: usize) -> String {
    let len = text.chars().count();
    if len >= width {
        text.to_owned()
    } else {
        format!("{text}{}", " ".repeat(width - len))
    }
}

fn cell(row: &Map<String, Value>, key: &str) -> String {
    match row.get(key) {
        None | Some(Value::Null) | Some(Value::Bool(false)) => String::new(),
        Some(Value::Bool(true)) => "True".into(),
        Some(Value::Number(n)) if n.as_f64() == Some(0.0) => String::new(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::String(s)) => s.clone(),
        Some(v) => v.to_string(),
    }
}

fn runtime_label(row: &Map<String, Value>) -> String {
    let Some(Value::Object(rt)) = row.get("runtime") else {
        return String::new();
    };
    let route: Vec<String> = [cell(rt, "agent_harness"), cell(rt, "backend")]
        .into_iter()
        .filter(|x| !x.is_empty())
        .collect();
    let parts: Vec<String> = [cell(rt, "family"), route.join("/"), cell(rt, "model")]
        .into_iter()
        .filter(|x| !x.is_empty())
        .collect();
    parts.join(" \u{b7} ")
}

fn shared_sessions(rows: &Map<String, Value>) -> BTreeMap<String, (String, Vec<String>)> {
    let mut owners: Vec<(String, Vec<String>)> = Vec::new();
    for (seat, val) in rows {
        let Some(row) = val.as_object() else { continue };
        let mut sids: Vec<String> = Vec::new();
        if let Some(s) = row.get("session").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            sids.push(s.to_owned());
        }
        if let Some(arr) = row.get("sessions").and_then(Value::as_array) {
            for item in arr {
                if let Some(s) = item.as_str().filter(|s| !s.is_empty()) {
                    sids.push(s.to_owned());
                }
            }
        }
        for sid in sids {
            match owners.iter_mut().find(|(s, _)| *s == sid) {
                Some((_, seats)) => {
                    if !seats.contains(seat) {
                        seats.push(seat.clone());
                    }
                }
                None => owners.push((sid, vec![seat.clone()])),
            }
        }
    }
    let mut out = BTreeMap::new();
    for (sid, seats) in owners {
        if seats.len() > 1 {
            for seat in &seats {
                let mut others: Vec<String> = seats.iter().filter(|s| *s != seat).cloned().collect();
                others.sort();
                out.entry(seat.clone()).or_insert((sid.clone(), others));
            }
        }
    }
    out
}

fn fmt_epoch_utc(epoch: i64) -> String {
    // Compact UTC ISO timestamp YYYY-MM-DDTHH:MMZ without external chrono dep.
    let days = epoch.div_euclid(86_400);
    let rem = epoch.rem_euclid(86_400);
    let hour = rem / 3600;
    let min = (rem % 3600) / 60;
    let (year, m, d) = fleetd_infra::time::civil_from_days(days);
    format!("{year:04}-{m:02}-{d:02}T{hour:02}:{min:02}Z")
}

pub(crate) fn serve_review(
    store: &ChatStore, settings: &Settings, duty: &fleetd_seats::SeatsDuty,
    call: &fleetd_infra::duty::Call<'_>, args: &[String], rows: &crate::meld::review::ReadRows,
    holds: &crate::meld::review::Holds,
) -> CliAnswer {
    let usage = format!("{SEATS_USAGE}\n{SEATS_FOR_USAGE}");
    if asks_help(args) {
        return CliAnswer::out(0, usage.lines().map(String::from).collect());
    }
    let (mut selector, mut json) = (None, false);
    let mut args = args.iter().map(String::as_str);
    while let Some(arg) = args.next() {
        match arg {
            "--for" if selector.is_none() => selector = args.next(),
            "--json" => json = true,
            _ if selector.is_none() && arg.starts_with("--for=") => selector = arg.strip_prefix("--for="),
            _ => return CliAnswer::refuse(2, usage),
        }
    }
    let Some(asked) = selector.map(str::trim).filter(|s| !s.is_empty() && !s.starts_with("--")) else {
        return CliAnswer::refuse(2, usage);
    };
    crate::meld::review::view(store, settings, duty, call, asked, json, (rows, holds))
}

/// Bare `fleet chat seats [--all] [--room R]`.
pub fn serve_seats(
    store: &ChatStore,
    _settings: &Settings,
    seats_side: Option<&dyn SeatSide>,
    args: &[String],
) -> CliAnswer {
    if asks_help(args) {
        return CliAnswer::out(0, vec![SEATS_USAGE.into(), SEATS_FOR_USAGE.into()]);
    }

    let mut show_all = false;
    let mut room_filter: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--all" => {
                show_all = true;
                i += 1;
            }
            "--room" => {
                let Some(val) = args.get(i + 1) else {
                    return CliAnswer::refuse(2, format!("{SEATS_USAGE}\n--room wants one value"));
                };
                room_filter = Some(val.trim_start_matches('#').to_owned());
                i += 2;
            }
            other if other.starts_with('-') => {
                return CliAnswer::refuse(2, format!("{SEATS_USAGE}\n{other} is not served here"));
            }
            _ => return CliAnswer::refuse(2, SEATS_USAGE.to_owned()),
        }
    }

    let (rows, failed) = roster::roster_checked(store);
    if rows.is_empty() {
        let lines = if failed {
            vec![
                ROSTER_FAILED.to_owned(),
                "fleet chat: THE SEAT LIST IS UNKNOWN, not empty — the roster did not validate".to_owned(),
            ]
        } else {
            vec!["fleet chat: no seats yet — sessions join on their next start".to_owned()]
        };
        return CliAnswer::out(0, lines);
    }

    const ROSTER_FRESH_S: f64 = 120.0;
    const ROSTER_QUIET_S: f64 = 900.0;
    let now = now_epoch() as f64;
    let fresh_s = ROSTER_FRESH_S;
    let quiet_s = ROSTER_QUIET_S;
    let shared = shared_sessions(&rows);

    let mut seat_names: Vec<String> = rows.keys().cloned().collect();
    seat_names.sort();

    type ShownRow<'a> = (String, &'a Map<String, Value>, &'static str, String, String);
    let mut shown: Vec<ShownRow<'_>> = Vec::new();
    let mut hidden = 0usize;
    let empty_map = Map::new();

    let kept_names: Vec<String> = seat_names
        .into_iter()
        .filter(|seat| {
            let Some(ref want_room) = room_filter else { return true };
            let row = rows.get(seat).and_then(Value::as_object).unwrap_or(&empty_map);
            let hr = cell(row, "home_room");
            hr.is_empty() || hr == *want_room
        })
        .collect();
    let mut verdicts = seats_side.map(|side| side.seat_verdict_pass(&kept_names));

    for seat in kept_names {
        let row = rows.get(&seat).and_then(Value::as_object).unwrap_or(&empty_map);
        let (state, reason) = match verdicts.as_mut() {
            Some(map) => match map.remove(&seat) {
                Some(Ok(pair)) => pair,
                Some(Err(why)) => ("Unknown".to_owned(), why),
                None => ("Unknown".to_owned(), "seat verdict missing".to_owned()),
            },
            None => ("Unknown".to_owned(), "seat verdict unbound".to_owned()),
        };
        let word = match roster::last_seen(store, &seat, Some(row)) {
            None => "absent",
            Some(0.0) => "absent",
            Some(seen) => {
                let age = now - seen;
                let w = if age < fresh_s {
                    "fresh"
                } else if age < quiet_s {
                    "quiet"
                } else {
                    "absent"
                };
                if shared.contains_key(&seat) && w != "absent" {
                    "unverified"
                } else {
                    w
                }
            }
        };
        let p = presence(word, &state, &reason);
        if p == "absent" && !show_all {
            hidden += 1;
            continue;
        }
        shown.push((seat, row, p, state, reason));
    }

    let mut lines = Vec::new();
    if failed {
        lines.push(ROSTER_FAILED.to_owned());
    }
    if shown.is_empty() && hidden == 0 {
        lines.push(
            if failed {
                "fleet chat: THE SEAT LIST IS UNKNOWN, not empty — the roster did not validate"
            } else {
                "fleet chat: no seats yet — sessions join on their next start"
            }
            .to_owned(),
        );
        return CliAnswer::out(0, lines);
    }

    // Batch-query pending counts across all shown seats in one owed-index pass.
    let mut queries = Vec::with_capacity(shown.len());
    for (seat, _, _, _, _) in &shown {
        let mut qnames: BTreeSet<String> = BTreeSet::new();
        qnames.insert(seat.clone());
        qnames.insert(format!("room:{}", dm_room(seat)));
        for alias in roster::alias_names(seat, &rows, now as i64) {
            qnames.insert(alias.clone());
            qnames.insert(format!("room:{}", dm_room(&alias)));
        }
        queries.push(Query::To {
            names: qnames,
            only_from_fold: None,
        });
    }
    let mut faults = Vec::new();
    let owed_batches = owedindex::query_batch(store, &queries, &mut faults);
    let faulted = !faults.is_empty();

    let labels: Vec<String> = shown
        .iter()
        .map(|(seat, row, ..)| {
            let rt = runtime_label(row);
            if rt.is_empty() {
                seat.clone()
            } else {
                format!("{seat} [{rt}]")
            }
        })
        .collect();
    let wide = labels.iter().map(|l| l.chars().count()).max().unwrap_or(0);

    for ((label, (seat, row, p, state, reason)), owes) in
        labels.iter().zip(&shown).zip(owed_batches.iter())
    {
        let pending = if faulted {
            "?".to_owned()
        } else {
            owes.len().to_string()
        };
        let home = if truthy(row.get("home_room")) {
            format!("#{}", cell(row, "home_room"))
        } else {
            "all".to_owned()
        };
        let source = if truthy(row.get("home_room_source")) {
            format!(" ({})", cell(row, "home_room_source"))
        } else {
            String::new()
        };
        let mut alias = String::new();
        for (old, until) in roster::rename_aliases(Some(row), now as i64) {
            alias += &format!(" \u{b7} was @{old} until {}", fmt_epoch_utc(until));
        }
        let said = cell(row, "status").trim().to_owned();
        let (line, src) = if !said.is_empty() {
            (roster_clip(&said, 160), "status")
        } else if truthy(row.get("home_room")) {
            (roster_clip(&format!("in #{}", cell(row, "home_room")), 160), "home")
        } else {
            let proj = cell(row, "project");
            (
                roster_clip(&if proj.is_empty() { String::new() } else { format!("in {proj}") }, 160),
                "home",
            )
        };
        let status = if !line.is_empty() && src != "home" {
            let mut extra = String::new();
            if let Some(ts) = row.get("status_ts").and_then(Value::as_f64) {
                if now - ts >= -300.0 {
                    extra = format!(" ({})", roster_age(now - ts));
                }
            }
            if truthy(row.get("status_by")) {
                extra += &format!(" (by {})", roster_clip(&cell(row, "status_by"), 40));
            }
            format!(" \u{25b8} {line}{extra}")
        } else {
            String::new()
        };
        let warn = match shared.get(seat) {
            Some((sid, others)) => {
                let short_sid: String = sid.chars().take(8).collect();
                format!(
                    " \u{26a0} presence UNVERIFIED \u{2014} session {short_sid} is also on {}, so this row's beat may be another process's \u{2014} `fleet chat seat disown {seat} {short_sid}`",
                    others.join(", ")
                )
            }
            None => String::new(),
        };
        lines.push(format!(
            "  {} {}  {}  pending {} {} \u{b7} home {home}{source}{alias}{status}{warn}",
            dot(p),
            pad(label, wide),
            pad(p, 10),
            pad(&pending, 3),
            cell(row, "project")
        ));
        if *p != "absent" {
            lines.push(format!("      state: {state} \u{2014} {}", roster_clip(reason, 400)));
        }
    }
    if hidden > 0 {
        lines.push(format!(
            "  ({hidden} absent seat{} hidden \u{2014} --all shows them; `fleet chat seat gc` prunes evidence-free rows)",
            if hidden != 1 { "s" } else { "" }
        ));
    }
    CliAnswer::out(0, lines)
}

fn liveness_mark(liveness: &str, resource: &str) -> String {
    match liveness {
        "stale" => format!("  STALE \u{2014} holder is dead; `fab work release {resource} --stale`"),
        "unknown" => "  UNKNOWN \u{2014} liveness unprovable; NOT releasable".to_owned(),
        _ => String::new(),
    }
}

fn listedness_mark(listedness: &str) -> &'static str {
    match listedness {
        "unmeasurable" => {
            "  HOLDER UNREADABLE \u{2014} this claim names no comparable holder, so whether it is on the roster cannot be decided"
        }
        "unlisted" => {
            "  NO SEAT ROW \u{2014} this holder is not on the roster, so nothing can dispatch to them"
        }
        "unknown" => "  ROSTER UNREADABLE \u{2014} cannot say whether this holder is listed",
        _ => "",
    }
}

fn listedness(holder: Option<&str>, roster_rows: &Map<String, Value>, failed: bool) -> &'static str {
    let Some(h) = holder.filter(|s| !s.is_empty()) else {
        return "unmeasurable";
    };
    if failed {
        return "unknown";
    }
    if roster_rows.contains_key(h) {
        "listed"
    } else {
        "unlisted"
    }
}

/// The sentence for a book that did not read: at `path`, or with none when the settings name no readable place for it.
fn unread_claims(path: Option<&Path>, why: &str) -> String {
    format!(
        "fleet chat: claims UNKNOWN, not empty \u{2014} the lease ledger {}did not read ({why}). Re-read with `fleet chat claims` \
once the ledger is repaired; `fab work list` reads the same ledger.",
        path.map(|p| format!("{} ", p.display())).unwrap_or_default()
    )
}

fn read_claims_book(path: &Path) -> Result<Map<String, Value>, String> {
    // fail-open-allow: a missing book is proven empty; every other IO/parse error returns Err -> UNKNOWN
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Map::new()),
        Err(e) => return Err(format!("claim state is unreadable: {e}")),
    };
    if bytes.iter().all(|b| b.is_ascii_whitespace()) {
        return Err("claim state is unreadable".to_owned());
    }
    let val: Value = fleetd_infra::json::decode_strict(&bytes)
        .map_err(|e| format!("claim state is unreadable: {e}"))?;
    let Value::Object(map) = val else {
        return Err("claim state is unreadable: expected an object".to_owned());
    };
    let mut highest = 0u64;
    let mut any = false;
    for (resource, row) in &map {
        if resource == "_fence" {
            continue;
        }
        let Some(obj) = row.as_object() else {
            return Err("claim state is unreadable: malformed grant".to_owned());
        };
        let fence = obj
            .get("fence")
            .and_then(Value::as_u64)
            .filter(|f| *f > 0)
            .ok_or_else(|| "claim state is unreadable: malformed fence".to_owned())?;
        highest = highest.max(fence);
        any = true;
    }
    if any {
        let top = map
            .get("_fence")
            .and_then(Value::as_u64)
            .ok_or_else(|| "claim state is unreadable: malformed fence".to_owned())?;
        if top < highest {
            return Err("claim state is unreadable: malformed fence".to_owned());
        }
    }
    Ok(map)
}

/// Serve `fleet chat claims [--json]`.
pub fn serve_claims(
    store: &ChatStore,
    seats_side: Option<&dyn SeatSide>,
    actor: Option<&str>,
    args: &[String],
) -> CliAnswer {
    if asks_help(args) {
        return CliAnswer::out(0, vec![CLAIMS_USAGE.to_owned()]);
    }
    let mut as_json = false;
    for a in args {
        match a.as_str() {
            "--json" => as_json = true,
            other if other.starts_with('-') => {
                return CliAnswer::refuse(2, format!("{CLAIMS_USAGE}\n{other} is not served here"));
            }
            _ => return CliAnswer::refuse(2, CLAIMS_USAGE.to_owned()),
        }
    }

    let raw = match fleetd_infra::claimsbook::path(store.settings_root()).map_err(|why| (None, why)).and_then(|path| read_claims_book(&path).map_err(|why| (Some(path), why))) {
        Ok(m) => m,
        Err((path, why)) => {
            let msg = unread_claims(path.as_deref(), &why);
            if as_json {
                let doc = json!({"claims": "UNKNOWN", "why": msg});
                let rendered = serde_json::to_string_pretty(&doc).unwrap_or_else(|_| doc.to_string());
                return CliAnswer::out(0, rendered.lines().map(String::from).collect());
            }
            return CliAnswer::out(1, vec![msg]);
        }
    };

    let now = now_epoch() as f64;
    let (roster_rows, roster_failed) = roster::roster_checked(store);

    struct ClaimRow {
        resource: String,
        holder: String,
        fence: u64,
        remaining: i64,
        liveness: String,
        listed: &'static str,
        own_lease: Option<String>,
    }

    let mut board: Vec<ClaimRow> = Vec::new();
    let mut liveness_pass = seats_side.map(SeatSide::holder_liveness_pass);
    let mut liveness_seen: std::collections::HashMap<(String, Option<String>), String> = std::collections::HashMap::new();
    for (resource, val) in &raw {
        if resource == "_fence" {
            continue;
        }
        let Some(grant) = val.as_object() else { continue };
        let Some(exp_wall) = grant.get("exp_wall").and_then(Value::as_f64) else {
            continue;
        };
        if exp_wall <= now {
            continue;
        }
        let remaining = (exp_wall - now).round().max(0.0) as i64;
        let holder = grant.get("holder").and_then(Value::as_str).unwrap_or("").to_owned();
        let session = grant.get("session").and_then(Value::as_str);
        let fence = grant.get("fence").and_then(Value::as_u64).unwrap_or(0);
        let liveness = if !holder.is_empty() {
            if let Some(check) = liveness_pass.as_mut() {
                let key = (holder.clone(), session.map(str::to_owned));
                liveness_seen
                    .entry(key)
                    .or_insert_with(|| check(&holder, session))
                    .clone()
            } else {
                "unknown".to_owned()
            }
        } else {
            "unknown".to_owned()
        };
        let listed = listedness((!holder.is_empty()).then_some(holder.as_str()), &roster_rows, roster_failed);
        let own_lease = actor
            .filter(|a| !a.is_empty() && *a == holder.as_str())
            .and_then(|_| grant.get("lease").and_then(Value::as_str))
            .filter(|l| !l.is_empty())
            .map(str::to_owned);
        board.push(ClaimRow {
            resource: resource.clone(),
            holder,
            fence,
            remaining,
            liveness,
            listed,
            own_lease,
        });
    }

    if as_json {
        let list: Vec<Value> = board
            .iter()
            .map(|r| {
                json!({
                    "resource": r.resource,
                    "holder": r.holder,
                    "fence": r.fence,
                    "remaining": r.remaining,
                    "liveness": r.liveness,
                    "listedness": r.listed,
                })
            })
            .collect();
        let rendered = serde_json::to_string_pretty(&list).unwrap_or_else(|_| "[]".to_owned());
        return CliAnswer::out(0, rendered.lines().map(String::from).collect());
    }

    if board.is_empty() {
        return CliAnswer::out(0, vec!["fleet chat: no live claims".to_owned()]);
    }
    let lines = board
        .iter()
        .map(|r| {
            format!(
                "  {} -> {} ({}s left, fence {}){}{}{}",
                r.resource,
                r.holder,
                r.remaining,
                r.fence,
                liveness_mark(&r.liveness, &r.resource),
                listedness_mark(r.listed),
                r.own_lease
                    .as_ref()
                    .map(|l| format!("  lease {l} (yours)"))
                    .unwrap_or_default()
            )
        })
        .collect();
    CliAnswer::out(0, lines)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::beaconcensus::{Procs, Proof, SeatFacts};
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct FakeSide {
        verdicts: BTreeMap<String, Result<(String, String), String>>,
        liveness: BTreeMap<String, String>,
    }

    impl SeatSide for FakeSide {
        fn procs(&self) -> Procs { Procs { complete: true, ..Default::default() } }
        fn record(&self, _: &str) -> Map<String, Value> { Map::new() }
        fn facts(&self, _: &str) -> SeatFacts { SeatFacts::default() }
        fn prove(&self, _: u64) -> Option<Proof> { None }
        fn alive(&self, _: &Value) -> bool { false }
        fn rest(&self, _: &str, _: f64) -> (&'static str, String) { ("", String::new()) }
        fn hookless(&self, _: &Map<String, Value>) -> bool { false }
        fn last_turn(&self, _: Option<&str>, _: f64) -> Option<f64> { None }
        fn turn_opened(&self, _: &str, _: f64) -> Result<Option<f64>, String> { Ok(None) }
        fn process_start(&self, _: &str, _: &Map<String, Value>) -> Result<f64, String> { Err("none".into()) }
        fn seat_verdict(&self, seat: &str) -> Result<(String, String), String> {
            self.verdicts.get(seat).cloned().unwrap_or_else(|| Ok(("Listening".into(), "ok".into())))
        }
        fn holder_liveness(&self, holder: &str, _: Option<&str>) -> String {
            self.liveness.get(holder).cloned().unwrap_or_else(|| "unknown".into())
        }
    }

    fn tmp(tag: &str) -> std::path::PathBuf {
        static N: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "fleetd-chat-read-{tag}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn w(words: &[&str]) -> Vec<String> {
        words.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn seats_empty_and_invalid_roster_and_single_seat_fault_isolation() {
        let dir = tmp("seats");
        let store = ChatStore::new(&dir, &dir);
        let settings = Settings::new(&dir);

        let a = serve_seats(&store, &settings, None, &[]);
        assert_eq!(a.rc, 0);
        assert_eq!(a.lines, vec!["fleet chat: no seats yet — sessions join on their next start"]);

        std::fs::write(dir.join(".roster.json"), "[1]").unwrap();
        let a = serve_seats(&store, &settings, None, &w(&["--all"]));
        assert_eq!(a.rc, 0);
        assert!(a.lines.iter().any(|l| l.contains("THE SEAT LIST IS UNKNOWN")), "{:?}", a.lines);

        let now = now_epoch();
        std::fs::write(
            dir.join(".roster.json"),
            json!({
                "good-seat": {"project": "fleet", "home_room": "ops", "last_seen": now},
                "bad-seat": {"project": "fleet", "home_room": "ops", "last_seen": now},
                "away-seat": {"project": "fleet", "home_room": "ops", "last_seen": 1}
            })
            .to_string(),
        )
        .unwrap();
        let mut verdicts = BTreeMap::new();
        verdicts.insert("good-seat".into(), Ok(("Listening".into(), "live".into())));
        verdicts.insert("bad-seat".into(), Err("proc unreadable".into()));
        verdicts.insert("away-seat".into(), Ok((fleetd_seats::state::ELSEWHERE.into(), "runs on another computer".into())));
        let side = FakeSide { verdicts, liveness: BTreeMap::new() };

        let a = serve_seats(&store, &settings, Some(&side), &[]);
        assert_eq!(a.rc, 0);
        let joined = a.lines.join("\n");
        assert!(joined.contains("good-seat"), "{joined}");
        assert!(joined.contains("bad-seat"), "{joined}");
        assert!(joined.contains("Unknown — proc unreadable"), "{joined}");
        assert!(a.lines.iter().any(|l| l.contains("away-seat") && l.contains("elsewhere")), "a seat on another computer is neither unknown nor hidden: {joined}");

        let bad_flag = serve_seats(&store, &settings, Some(&side), &w(&["--json"]));
        assert_eq!(bad_flag.rc, 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn seats_room_filter_shows_only_that_rooms_seats_and_needs_a_value() {
        let dir = tmp("seats-room");
        let store = ChatStore::new(&dir, &dir);
        let settings = Settings::new(&dir);
        let now = now_epoch();
        std::fs::write(
            dir.join(".roster.json"),
            json!({
                "seat-a": {"project": "fleet", "home_room": "lab-one", "last_seen": now},
                "seat-b": {"project": "fleet", "home_room": "lab-two", "last_seen": now}
            })
            .to_string(),
        )
        .unwrap();

        let a = serve_seats(&store, &settings, None, &w(&["--room", "lab-one"]));
        assert_eq!(a.rc, 0);
        let joined = a.lines.join("\n");
        assert!(joined.contains("seat-a"), "{joined}");
        assert!(!joined.contains("seat-b"), "{joined}");

        let b = serve_seats(&store, &settings, None, &w(&["--room", "#lab-two"]));
        assert_eq!(b.rc, 0);
        let joined_b = b.lines.join("\n");
        assert!(joined_b.contains("seat-b"), "{joined_b}");
        assert!(!joined_b.contains("seat-a"), "{joined_b}");

        let c = serve_seats(&store, &settings, None, &w(&["--room"]));
        assert_eq!(c.rc, 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn claims_reads_exp_wall_hides_foreign_lease_and_marks_unreadable_unknown() {
        let dir = tmp("claims");
        let store = ChatStore::new(&dir, &dir);

        let empty = serve_claims(&store, None, Some("seat-a"), &[]);
        assert_eq!(empty.rc, 0);
        assert_eq!(empty.lines, vec!["fleet chat: no live claims"]);

        let empty_json = serve_claims(&store, None, Some("seat-a"), &w(&["--json"]));
        assert_eq!(empty_json.rc, 0);
        assert_eq!(empty_json.lines, vec!["[]"]);

        let bad_flag = serve_claims(&store, None, Some("seat-a"), &w(&["--seat", "x"]));
        assert_eq!(bad_flag.rc, 2);

        let book = dir.join("chat/.claims.json");
        std::fs::create_dir_all(book.parent().unwrap()).unwrap();
        std::fs::write(&book, " \n").unwrap();
        let bad = serve_claims(&store, None, Some("seat-a"), &[]);
        assert_eq!(bad.rc, 1);
        assert!(bad.lines[0].contains("claims UNKNOWN"), "{:?}", bad.lines);

        let exp_wall = now_epoch() as f64 + 3600.0;
        std::fs::write(
            &book,
            json!({
                "_fence": 2,
                "lane:a": {"holder": "seat-a", "session": null, "lease": "tok-1", "fence": 2, "exp_wall": exp_wall, "ts": "t"}
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(dir.join(".roster.json"), r#"{"seat-a": {}}"#).unwrap();

        let mut liveness = BTreeMap::new();
        liveness.insert("seat-a".into(), "live".into());
        let side = FakeSide { verdicts: BTreeMap::new(), liveness };

        let mine = serve_claims(&store, Some(&side), Some("seat-a"), &[]);
        assert_eq!(mine.rc, 0);
        assert!(mine.lines[0].starts_with("  lane:a -> seat-a ("), "{:?}", mine.lines);
        assert!(mine.lines[0].ends_with("  lease tok-1 (yours)"), "{:?}", mine.lines);

        let other = serve_claims(&store, Some(&side), Some("seat-b"), &[]);
        assert_eq!(other.rc, 0);
        assert!(!other.lines[0].contains("lease"), "{:?}", other.lines);

        let as_json = serve_claims(&store, Some(&side), Some("seat-a"), &w(&["--json"]));
        assert_eq!(as_json.rc, 0);
        let parsed: Value = serde_json::from_str(&as_json.lines.join("\n")).unwrap();
        assert_eq!(parsed[0]["resource"], "lane:a");
        assert_eq!(parsed[0]["listedness"], "listed");
        assert!(parsed[0].get("lease").is_none(), "lease token never appears in --json");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
