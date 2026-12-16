//! `fleet seat composers [--json]` (gen3 `fleetd/seats/composers.py` `ComposerProbe`): the read-only probe for
//! HELD-BUT-UNSENT composer text, resident in fleetd.
//!
//! A seat's own resume directive typed into its composer and never submitted leaves the seat with its next instruction on
//! screen, IDLE-AND-HEALTHY to every liveness reader. The probe is KEYSTROKE-FREE: it reads each pane's input box once
//! through the pane host (`PaneHost::draft`) and compares it with the exact injections recorded in this fleet home's
//! `<global>/.state/resumeturn.json` (`recorded_injections`). Screen-read text that matches no recorded injection is the
//! harness's autosuggest and reads `clear`, never a human draft (task/11476).
//!
//! FOUR ANSWERS, NEVER TWO: `fleet-pending` (exact recorded injection, seen once), `fleet-stranded` (the same injection
//! held past PERSIST_S = 30 s, or past its freshness horizon), `clear` (empty, placeholder chrome, or text no fleet
//! record matches) and `cannot-tell` (unreadable pane, no draft read on the host, or no pane inventory). JSON:
//! `{"error": null|str, "panes": [{handle, title, worktree, state, composer, why}], "counts": {state: n}}`. The old
//! release's guarded `--submit HANDLE` actuator has not moved and is refused by name.

use super::*;

pub(super) const FLEET_PENDING: &str = "fleet-pending";
pub(super) const FLEET_STRANDED: &str = "fleet-stranded";
pub(super) const CLEAR: &str = "clear";
pub(super) const CANNOT_TELL: &str = "cannot-tell";
pub(super) const STATES: [&str; 4] = [FLEET_PENDING, FLEET_STRANDED, CLEAR, CANNOT_TELL];

const USAGE: &str = "usage: fleet seat composers [--json]";
/// How long an exact recorded injection must remain held before it reads STRANDED rather than PENDING (gen 1's
/// RECOVERY_PERSIST_S, fleet/resumeturn.py): a second independent reading, not a poll.
const PERSIST_S: f64 = 30.0;
const PLACEHOLDERS: [&str; 1] = ["press up to edit queued messages"];
const AUTOSUGGEST: &str = "composer text matches no line fleet recorded: it is the harness's autosuggest (real only once Tab is pressed), never a human draft";

/// One recorded injection: the fields the probe reads.
struct Injection {
    text: String,
    held_at: Option<f64>,
    expired: bool,
}

fn digest(text: &str) -> String {
    fleetd_infra::crypto::sha256_hex(text.as_bytes())
}

/// `{handle: injection}` for the valid records in this fleet home's resume state (`resumeturn.json` -> entry -> `injection`).
/// A record is valid when its text is non-empty, it names a generation, and its digest is the sha256 of the text (gen 3
/// `recorded_injections`). Two entries claiming one handle are ambiguous and both are dropped.
fn recorded_injections(global_dir: &Path, now: f64) -> BTreeMap<String, Injection> {
    let path = global_dir.join(".state").join("resumeturn.json");
    // fail-open-allow: gen3 recorded_injections answers {} when the resume state is absent or unreadable (OSError/ValueError).
    let Ok(bytes) = std::fs::read(&path) else { return BTreeMap::new() };
    let Ok(Value::Object(state)) = serde_json::from_slice::<Value>(&bytes) else { return BTreeMap::new() };
    let mut found: BTreeMap<String, Injection> = BTreeMap::new();
    let mut ambiguous: BTreeSet<String> = BTreeSet::new();
    for entry in state.values() {
        let Some(Value::Object(entry)) = Some(entry) else { continue };
        let Some(Value::Object(inj)) = entry.get("injection") else { continue };
        let Some(text) = inj.get("text").and_then(Value::as_str).filter(|t| !t.is_empty()) else { continue };
        if !fleetd_infra::json::truthy_opt(inj.get("generation")) { continue; }
        if inj.get("digest").and_then(Value::as_str) != Some(digest(text).as_str()) { continue; }
        let Some(handle) = inj.get("handle").and_then(Value::as_str).filter(|h| !h.is_empty()) else { continue };
        let expires_at = inj.get("expires_at").and_then(Value::as_f64);
        let expired = now > expires_at.unwrap_or(0.0);
        let held_at = inj.get("held_at").and_then(Value::as_f64);
        if found.contains_key(handle) {
            ambiguous.insert(handle.to_owned());
            continue;
        }
        found.insert(handle.to_owned(), Injection { text: text.to_owned(), held_at, expired });
    }
    for handle in ambiguous {
        found.remove(&handle);
    }
    found
}

/// One pane's draft -> `(state, why)` (gen 3 `composers.classify`): ONLY an exact match against a recorded fleet
/// injection is ever fleet's, and everything else reads `clear`.
fn classify(draft: &str, injection: Option<&Injection>, now: f64) -> (&'static str, String) {
    let flat = draft.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.is_empty() {
        return (CLEAR, "composer empty".into());
    }
    if PLACEHOLDERS.iter().any(|p| flat.eq_ignore_ascii_case(p)) {
        return (CLEAR, "composer holds only placeholder chrome".into());
    }
    let text = injection.map(|i| i.text.split_whitespace().collect::<Vec<_>>().join(" ")).unwrap_or_default();
    if text.is_empty() || flat != text {
        return (CLEAR, AUTOSUGGEST.into());
    }
    let injection = injection.expect("text non-empty implies injection");
    match injection.held_at {
        Some(held_at) if now - held_at >= PERSIST_S => {}
        _ => return (FLEET_PENDING, "composer exactly matches fleet's recorded injection; a later independent reading must prove persistence".into()),
    }
    if injection.expired {
        return (FLEET_STRANDED, "composer exactly matches a fleet injection PAST ITS FRESHNESS HORIZON — identity is proven, so this is fleet's text, never a human draft".into());
    }
    (FLEET_STRANDED, "composer exactly matches a persistent fleet injection, never a human draft".into())
}

/// `fleet seat composers [--json]` over the pane hosts `hosts` builds, as [`seat_fold_undo_on`] is `fleet seat fold undo`
/// over a given host registry: the router arm passes the one the record or settings names, a test its own.
pub fn seat_composers_on(duty: &SeatsDuty, rest: &[String], hosts: HostOf<'_>) -> CliAnswer {
    let host = match hosts("") {
        Ok(host) => Some(host),
        Err(e) => return inventory_error(rest, format!("pane inventory unavailable: {e}")),
    };
    seat_composers_with(duty, rest, host.as_deref())
}

pub(super) fn seat_composers(duty: &SeatsDuty, rest: &[String]) -> CliAnswer {
    let hosts = |_name: &str| -> Result<Box<dyn crate::host::PaneHost>, crate::host::HostError> {
        resolve_host(duty, None, "composers").map_err(crate::host::HostError::unreadable)
    };
    seat_composers_on(duty, rest, &hosts)
}

/// The answer when no pane host could be built: `--json` keeps gen3's shape with `error` set and rc 2; plain refuses rc 2.
fn inventory_error(rest: &[String], err: String) -> CliAnswer {
    if rest.iter().any(|a| a == "--submit" || a.starts_with("--submit=")) {
        return CliAnswer::refuse(2, "fleet seat composers --submit: the guarded bare-Enter actuator has not moved to 0.1; `fleet seat composers --json` reads the composer, and the pane is resolved by hand".into());
    }
    let as_json = match parse(rest, &["--json"]) {
        Scan::Words(words, flags) if words.is_empty() => flags.contains("--json"),
        _ => return CliAnswer::refuse(2, USAGE.into()),
    };
    if as_json {
        let counts: Map<String, Value> = STATES.iter().map(|s| ((*s).to_owned(), json!(0))).collect();
        let mut answer = json_answer(&json!({"panes": Vec::<Value>::new(), "counts": counts, "error": err}));
        answer.rc = 2;
        return answer;
    }
    CliAnswer::refuse(2, format!("fleet seat composers: no pane inventory — {err}"))
}

fn seat_composers_with(duty: &SeatsDuty, rest: &[String], host: Option<&dyn crate::host::PaneHost>) -> CliAnswer {
    if rest.iter().any(|a| a == "--submit" || a.starts_with("--submit=")) {
        return CliAnswer::refuse(2, "fleet seat composers --submit: the guarded bare-Enter actuator has not moved to 0.1; `fleet seat composers --json` reads the composer, and the pane is resolved by hand".into());
    }
    let as_json = match parse(rest, &["--json"]) {
        Scan::Words(words, flags) if words.is_empty() => flags.contains("--json"),
        _ => return CliAnswer::refuse(2, USAGE.into()),
    };
    let now = UtcTimestamp::now().map(|t| t.as_unix_f64()).unwrap_or(0.0);
    let (rows, err): (Vec<Value>, Option<String>) = match host {
        None => (Vec::new(), Some("pane inventory unavailable: no pane host".to_owned())),
        Some(host) => match host.list(None) {
            Err(e) => (Vec::new(), Some(format!("pane inventory unavailable: {}", e))),
            Ok(panes) => {
                let injections = recorded_injections(&duty.global_dir, now);
                let mut rows = Vec::new();
                for pane in panes {
                    let handle = pane.handle.clone();
                    let title = pane.title.clone().unwrap_or_default();
                    let worktree = pane.cwd.clone().unwrap_or_default();
                    let mut row = json!({"handle": handle, "title": title, "worktree": worktree});
                    match host.draft(&handle) {
                        None => {
                            row["state"] = json!(CANNOT_TELL);
                            row["composer"] = json!("");
                            row["why"] = json!("the seat's pane host has no draft read");
                        }
                        Some(Err(e)) => {
                            row["state"] = json!(CANNOT_TELL);
                            row["composer"] = json!("");
                            row["why"] = json!(format!("pane read failed: {}", e));
                        }
                        Some(Ok((draft, _))) => {
                            let (state, why) = classify(&draft, injections.get(&handle), now);
                            row["state"] = json!(state);
                            row["composer"] = json!(draft.split_whitespace().collect::<Vec<_>>().join(" "));
                            row["why"] = json!(why);
                        }
                    }
                    rows.push(row);
                }
                (rows, None)
            }
        },
    };
    let count = |state: &str| rows.iter().filter(|r| r["state"].as_str() == Some(state)).count();
    let counts: Map<String, Value> = STATES.iter().map(|s| ((*s).to_owned(), json!(count(s)))).collect();
    let unsafe_n = counts[FLEET_PENDING].as_u64().unwrap_or(0) + counts[FLEET_STRANDED].as_u64().unwrap_or(0);
    if as_json {
        let mut answer = json_answer(&json!({"panes": rows, "counts": counts, "error": err}));
        answer.rc = if err.is_none() && unsafe_n > 0 { 1 } else if err.is_some() { 2 } else { 0 };
        return answer;
    }
    if let Some(err) = err {
        return CliAnswer::refuse(2, format!("fleet seat composers: no pane inventory — {err}"));
    }
    let mut lines = Vec::new();
    for row in &rows {
        let state = row["state"].as_str().unwrap_or("");
        let handle = row["handle"].as_str().unwrap_or("");
        let title = row["title"].as_str().filter(|t| !t.is_empty()).unwrap_or("-");
        let short_title: String = title.chars().take(34).collect();
        let why = row["why"].as_str().unwrap_or("");
        match state {
            FLEET_STRANDED => {
                lines.push(format!("OURS! {handle:<42} {short_title}"));
                lines.push(format!("        {why}"));
            }
            FLEET_PENDING => {
                lines.push(format!("OURS? {handle:<42} {short_title}"));
                lines.push("        recorded injection; waiting for a later persistence read".into());
            }
            CANNOT_TELL => {
                let why: String = why.chars().take(70).collect();
                lines.push(format!("?     {handle:<42} {why}"));
            }
            _ => {}
        }
    }
    let n = rows.len();
    let plural = if n == 1 { "" } else { "s" };
    lines.push(format!(
        "{} fleet-pending · {} fleet-stranded · {} clear · {} cannot-tell (of {n} pane{plural})",
        counts[FLEET_PENDING], counts[FLEET_STRANDED], counts[CLEAR], counts[CANNOT_TELL]
    ));
    if count(CANNOT_TELL) > 0 {
        let c = count(CANNOT_TELL);
        lines.push(format!(
            "  NOTE: {c} pane{} could NOT be inspected — this is NOT a clean fleet, it is a partial one",
            if c == 1 { "" } else { "s" }
        ));
    }
    CliAnswer::out(if unsafe_n > 0 { 1 } else { 0 }, lines)
}
