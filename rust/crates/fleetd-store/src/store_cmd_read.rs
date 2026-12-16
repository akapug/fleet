//! Gen3-exact read verbs for `fleet store`: `get`, `list`, `pinned`, `counts`, `keywords` (read),
//! `gates` (read), `gloss` (read), and `events`.

use crate::events::receipts;
use crate::store_cmd_argv::ParsedArgs;
use crate::store_model::{
    expired, load_all_rows, recency, slug, split_gate, StoreEntry, STATUS_CANDIDATE, STATUS_LIVE,
    STATUS_PROVISIONAL, TYPE_ORDER,
};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;
use std::path::Path;

const PREFIX_MIN: usize = 8;

/// Render one entry in Gen3's `commands.py:_fmt` format (`resolve`, `pinned`).
pub(crate) fn fmt_entry(entry: &StoreEntry) -> String {
    let pv = if entry.status == STATUS_PROVISIONAL {
        "[provisional] "
    } else {
        ""
    };
    let id = &entry.id;
    let text = &entry.statement;
    match entry.entry_type.as_str() {
        "prior" => {
            let tag = if entry.entry_class() == "certain" {
                "PREMISE"
            } else {
                "PRIOR"
            };
            format!("{pv}{tag} {id} [{:.2}]: {text}", entry.confidence)
        }
        "heuristic" => format!("{pv}HEURISTIC {id}: {text}"),
        "reference" => {
            let url = decorated(&entry.display.reference_url, " <", ">");
            format!("{pv}REF {id}: {text}{url}")
        }
        "lexicon" => {
            let kind = decorated(&entry.display.lexicon_kind, " (", ")");
            format!("{pv}TERM {id}{kind}: {text}")
        }
        _ => format!("{pv}{id}: {text}"),
    }
}

fn nonempty_or<'a>(s: &'a str, fallback: &'a str) -> &'a str {
    if s.is_empty() { fallback } else { s }
}

pub(crate) fn decorated(value: &str, prefix: &str, suffix: &str) -> String {
    if value.is_empty() {
        String::new()
    } else {
        format!("{prefix}{value}{suffix}")
    }
}

/// Normalize Gen3 line-tag aliases (`move:`, `term:`, `ref:`) before `split_gate`.
pub(crate) fn parse_typed_id(eid: &str) -> (Option<&'static str>, String) {
    let trimmed = eid.trim();
    if let Some((head, rest)) = trimmed.split_once(':') {
        let rest_t = rest.trim();
        if !rest_t.is_empty() {
            let normalized = match head.trim().to_ascii_lowercase().as_str() {
                "move" => Some(format!("heuristic:{rest_t}")),
                "term" => Some(format!("lexicon:{rest_t}")),
                "ref" => Some(format!("reference:{rest_t}")),
                _ => None,
            };
            if let Some(norm) = normalized {
                return split_gate(&norm);
            }
        }
    }
    split_gate(trimmed)
}

/// Gen3 `read.py:_statement_id_matches`: >=8-char prefix match on statement-shaped ids containing spaces.
pub(crate) fn statement_id_matches<'a>(
    eid: &str,
    rows: &'a [StoreEntry],
    want_type: Option<&str>,
) -> BTreeMap<String, Vec<&'a StoreEntry>> {
    let want = slug(eid);
    if want.len() < PREFIX_MIN {
        return BTreeMap::new();
    }
    let prefix = format!("{want}-");
    let mut grouped: BTreeMap<String, Vec<&'a StoreEntry>> = BTreeMap::new();
    for e in rows {
        if let Some(t) = want_type {
            if e.entry_type != t {
                continue;
            }
        }
        if e.id.chars().any(char::is_whitespace) && slug(&e.id).starts_with(&prefix) {
            grouped.entry(slug(&e.id)).or_default().push(e);
        }
    }
    grouped
}

/// Gen3 `read.py:find_typed`: resolves by `type:id` (with `move:`/`term:`/`ref:` aliases), exact slug,
/// or unique >=8-char statement-id prefix, breaking ties by `TYPE_ORDER`.
pub(crate) fn find_typed(
    state_root: &Path,
    eid: &str,
    project: Option<&str>,
    types_filter: Option<&[&str]>,
    now: f64,
) -> Option<StoreEntry> {
    let (want_type, want_slug) = parse_typed_id(eid);
    if let (Some(wt), Some(allowed)) = (want_type, types_filter) {
        if !allowed.contains(&wt) {
            return None;
        }
    }
    let rows = load_all_rows(state_root, project, now);
    let matches_filter = |e: &StoreEntry| -> bool {
        if let Some(wt) = want_type {
            if e.entry_type != wt {
                return false;
            }
        }
        if let Some(allowed) = types_filter {
            if !allowed.contains(&e.entry_type.as_str()) {
                return false;
            }
        }
        true
    };
    let mut hits: Vec<&StoreEntry> = rows
        .iter()
        .filter(|e| e.slug == want_slug && matches_filter(e))
        .collect();
    if hits.is_empty() {
        let grouped = statement_id_matches(eid, &rows, want_type);
        if grouped.len() == 1 {
            if let Some(only) = grouped.into_values().next() {
                hits = only.into_iter().filter(|e| matches_filter(e)).collect();
            }
        }
    }
    for kind in TYPE_ORDER {
        if let Some(found) = hits.iter().find(|e| e.entry_type == kind) {
            return Some((*found).clone());
        }
    }
    None
}

/// Shipped hook text pulled by `fleet store get hook:<kind>` (gen3 `rust/crates/fleetd-hooks/src/store.rs`
/// `hooktext_from_store_id`, hotfix `a818b892b8ff`). Every `hook:<kind>` pointer a hook prints resolves here;
/// an unknown kind returns `None` so `cmd_get` falls through to `not found`.
fn hooktext_from_store_id(eid: &str) -> Option<String> {
    let kind = eid.strip_prefix("hook:")?;
    let body = match kind {
        "inbox" => concat!(
            "An addressed row is waiting. Handled? `fleet chat ack <id> <id>` clears them. Else act: `fleet chat read --id <id> ",
            "--full` prints a cut row whole; `fleet chat read --caught-up` passes the whole set. A re-stop passes. ",
            "`fleet chat read` delivers a row but does not act on it. `read --caught-up` moves your read positions to now, and ",
            "an ask among them stays yours to ack. Ids past the first few are named on a `fleet chat read --id` line; `fleet chat pending` is only what you sent. With no live beacon ",
            "this blocks once per pending set, and a re-stop on the same rows passes; with a live beacon it blocks only on ",
            "rows the beacon will not wake you on. A row shown whole here counts as delivered once the answer has left; a ",
            "cut one still owes its read."
        ),
        "beacon" => concat!(
            "No live `fleet chat wait --seat <seat>`: nothing wakes this seat, rows wait unread, dispatch stalls. Arm it BEFORE ",
            "ending the turn: Bash(command: \"fleet chat wait --seat <seat>\", run_in_background: true), a harness background ",
            "task, not a detached shell or /dev/null; a re-stop passes. ",
            "Owing no dispatch work does not excuse it: the waiter is the answering machine for whatever arrives next (store ",
            "inbox-beacon-can-die-rearm). A row addressed to an unarmed seat waits unread until someone types into its pane; ",
            "dispatch work it holds stalls. Run the arm as a harness background task, not a detached shell or a redirect ",
            "to /dev/null: the task's exit delivers the wake, and it has no time cap (a Monitor ends at the harness's 30-min ",
            "cap). This blocks once per unchanged missing state."
        ),
        "paused" => concat!(
            "A row you called paused on capacity has an idle capable seat: move it, or say what actually blocks it. A re-stop ",
            "passes. ",
            "The claim is false when the row's own holder is in a dry family (capacity `dry_mode`: WALLED, or a ",
            "table mode whose pace rule is zero; SIP is not dry, it rebuilds room) AND a seat of a family that can still ",
            "take work has idle lanes. A line that names no row, a row whose holder is not dry, or a row with no idle ",
            "capable seat passes; a row whose holder's family or the idle reading did not read is UNKNOWN and passes. The ",
            "same line never blocks twice."
        ),
        "doorbell" => concat!(
            "A ring names the first row whole, then `+N waiting, M new` and the pull command. Pull exactly those rows with ",
            "`fleet chat read --id <id> …` (the ids the ring prints), or the room command it prints for a row with no id. The ",
            "rest of what a ring counts: a per-kind breakdown (addressed, DM, @all, reactions, room rows, how many from the ",
            "owner), the places to act on them, and an orphaned count when a counted row has no live room to ring. A row the ",
            "bell only counted — addressed to no one, an @all, a reaction, room chatter — clears by READING, not by ack: pull ",
            "it and read what is addressed first. A row you already handled clears in ONE call, `fleet chat ack <id> <id> …`, ",
            "one row for them all. A meld HOLD turn (`say --marker HOLD`, or a body ending `[HOLD]` / leading `HOLDING:`) never ",
            "rings on its own: it queues for the next row that does, and that ring counts and pulls it too. It rings again when a ",
            "new row lands, or on the backstop while a row it only counted stays unread."
        ),
        "owner-directives" => concat!(
            "An open directive is his own ask typed at this seat that no close line answers; it is said every prompt until ",
            "one does, and a passive headline names its [slug] once it is owner_directives.headline_after_min minutes old. ",
            "Close it with what closed it: fleet chat ack <id> done --sha S|--task T|--reply TEXT (<id> is the full id, or a ",
            "prefix naming one row; fleet chat ack <id> reopen undoes a close by a second line). Name the work: fleet chat ack ",
            "<id> slug <word> renames it. Every prompt lists the open ones."
        ),
        _ => return None,
    };
    Some(format!("{eid} [hook text, shipped with fleetd]: {body}"))
}

pub(crate) fn cmd_get(
    state_root: &Path,
    ns: &ParsedArgs,
    project: Option<&str>,
    now: f64,
) -> (String, String, u8) {
    let eid = ns.pos.join(" ").trim().to_string();
    if let Some(said) = hooktext_from_store_id(&eid) {
        return (format!("{said}\n"), String::new(), 0);
    }
    let Some(e) = find_typed(state_root, &eid, project, None, now) else {
        let mut out = format!("fleet store: '{eid}' not found\n");
        let rows = load_all_rows(state_root, project, now);
        let grouped = statement_id_matches(&eid, &rows, None);
        if grouped.len() > 1 {
            let _ = writeln!(
                out,
                "  ambiguous — {} statement-shaped ids start with that token; extend the prefix:",
                grouped.len()
            );
            for entries in grouped.values() {
                if let Some(any_e) = entries.first() {
                    let truncated: String = any_e.id.chars().take(100).collect();
                    let _ = writeln!(out, "    {truncated}");
                }
            }
        }
        return (out, String::new(), 1);
    };

    let mut out = String::new();
    let _ = writeln!(
        out,
        "{} [{} {} {:.2}/{} {} root={} scope={}]: {}",
        e.id,
        e.entry_type,
        e.entry_class(),
        e.confidence,
        e.load_class,
        e.status,
        e.source_root,
        e.scope_label(),
        e.statement
    );
    let fields: [(&str, &str); 11] = [
        ("gloss", &e.gloss),
        ("keywords", &e.keywords),
        ("gates", &e.gates),
        ("gate_probes", &e.gate_probes),
        ("domain", &e.display.domain),
        ("url", &e.display.reference_url),
        ("supersedes", &e.display.supersedes),
        (
            "replaced_by",
            if !e.display.replaced_by.is_empty() {
                &e.display.replaced_by
            } else {
                &e.superseded_by
            },
        ),
        ("xrev_by", &e.display.xrev_by),
        ("xrev_ts", &e.display.xrev_ts),
        ("retired_why", &e.display.retired_why),
    ];
    for (k, v) in fields {
        if !v.is_empty() {
            let _ = writeln!(out, "  {k}: {v}");
        }
    }
    if !e.display.retracted_ts.is_empty() || !e.owner_said.is_empty() {
        let _ = writeln!(
            out,
            "  RETRACTED — the owner withdrew this premise; it no longer answers as live."
        );
        let _ = writeln!(out, "    retracted_ts: {}", nonempty_or(&e.display.retracted_ts, "?"));
        let _ = writeln!(
            out,
            "    retracted_by: {}",
            nonempty_or(&e.display.retracted_by, "an unrecorded seat")
        );
        let _ = writeln!(out, "    owner said: {}", nonempty_or(&e.owner_said, "?"));
    }
    if !e.display.pending_revision_statement.is_empty() {
        let _ = writeln!(
            out,
            "  STAGED REVISION — `fleet store confirm {}` installs this under the SAME id:",
            e.id
        );
        let _ = writeln!(out, "    {}", e.display.pending_revision_statement);
        let ts = nonempty_or(&e.display.pending_revision_ts, "at an unrecorded time");
        if e.display.pending_revision_by.is_empty() {
            let _ = writeln!(out, "    staged {ts}");
        } else {
            let _ = writeln!(out, "    staged {ts} by {}", e.display.pending_revision_by);
        }
    }
    let _ = writeln!(out, "  path: {}", e.path.display());
    (out, String::new(), 0)
}

pub(crate) fn cmd_list(
    state_root: &Path,
    ns: &ParsedArgs,
    project: Option<&str>,
    now: f64,
) -> (String, String, u8) {
    let type_filter = ns.get("--type");
    let rows = load_all_rows(state_root, project, now);

    if ns.has("--candidates") {
        let mut cs: Vec<StoreEntry> = rows
            .into_iter()
            .filter(|e| {
                e.status == STATUS_CANDIDATE
                    && type_filter.is_none_or(|t| e.entry_type == t)
            })
            .collect();
        if cs.is_empty() {
            return (
                "fleet store: no candidates (safe-inferred capture is empty)\n".to_string(),
                String::new(),
                0,
            );
        }
        cs.sort_by(|a, b| a.entry_type.cmp(&b.entry_type).then_with(|| a.id.cmp(&b.id)));
        let mut by_slug: BTreeMap<String, usize> = BTreeMap::new();
        for e in &cs {
            *by_slug.entry(slug(&e.id)).or_insert(0) += 1;
        }
        let mut out = format!(
            "fleet store list --candidates ({} — excluded from inject until confirmed):\n",
            cs.len()
        );
        for e in &cs {
            let dq = if by_slug.get(&slug(&e.id)).copied().unwrap_or(0) > 1 {
                format!(" --type {}", e.entry_type)
            } else {
                String::new()
            };
            let src = nonempty_or(&e.display.source, "?");
            let stmt: String = e.statement.chars().take(100).collect();
            let _ = writeln!(
                out,
                "  ? {} [{} src={} {}]: {}",
                e.id,
                e.entry_type,
                src,
                e.scope_label(),
                stmt
            );
            let _ = writeln!(
                out,
                "      confirm: fleet store confirm {}{}   reject: fleet store reject {}{}",
                e.id, dq, e.id, dq
            );
        }
        return (out, String::new(), 0);
    }

    if ns.has("--retire-queue") {
        let mut rq: Vec<StoreEntry> = rows
            .into_iter()
            .filter(|e| e.status == STATUS_LIVE && expired(e, now))
            .collect();
        if rq.is_empty() {
            return (
                "fleet store list --retire-queue: empty (no live entries past their valid_until)\n"
                    .to_string(),
                String::new(),
                0,
            );
        }
        rq.sort_by(|a, b| a.valid_until.cmp(&b.valid_until));
        let mut out = format!(
            "fleet store list --retire-queue ({} — live but past valid_until, not resolving):\n",
            rq.len()
        );
        for e in &rq {
            let until = nonempty_or(&e.valid_until, "?");
            let stmt: String = e.statement.chars().take(100).collect();
            let _ = writeln!(
                out,
                "  - {} [{} {:.2}/{} {} valid_until={}]: {}",
                e.id,
                e.entry_type,
                e.confidence,
                e.load_class,
                e.scope_label(),
                until,
                stmt
            );
        }
        return (out, String::new(), 0);
    }

    let include_all = ns.has("--all");
    let mut es: Vec<StoreEntry> = rows
        .into_iter()
        .filter(|e| {
            if let Some(t) = type_filter {
                if e.entry_type != t {
                    return false;
                }
            }
            if !include_all {
                if !matches!(e.status.as_str(), STATUS_LIVE | STATUS_PROVISIONAL) {
                    return false;
                }
                if expired(e, now) {
                    return false;
                }
                if e.load_class == "dormant" {
                    return false;
                }
            }
            true
        })
        .collect();
    if es.is_empty() {
        return (
            "fleet store: empty. Add one: fleet store add prior <id> | <statement>\n".to_string(),
            String::new(),
            0,
        );
    }
    es.sort_by(|a, b| {
        a.entry_type
            .cmp(&b.entry_type)
            .then_with(|| b.confidence.total_cmp(&a.confidence))
            .then_with(|| a.id.cmp(&b.id))
    });
    let mut out = format!("fleet store ({} entries):\n", es.len());
    for e in &es {
        let mark = if e.status == STATUS_LIVE {
            String::new()
        } else {
            format!(" [{}]", e.status)
        };
        let stmt: String = e.statement.chars().take(100).collect();
        let _ = writeln!(
            out,
            "  - {}{} [{} {:.2}/{} {}]: {}",
            e.id,
            mark,
            e.entry_type,
            e.confidence,
            e.load_class,
            e.scope_label(),
            stmt
        );
    }
    (out, String::new(), 0)
}

pub(crate) fn cmd_pinned(
    state_root: &Path,
    ns: &ParsedArgs,
    project: Option<&str>,
    now: f64,
) -> (String, String, u8) {
    let mut always: Vec<StoreEntry> = load_all_rows(state_root, project, now)
        .into_iter()
        .filter(|e| {
            matches!(e.status.as_str(), STATUS_LIVE | STATUS_PROVISIONAL)
                && !expired(e, now)
                && (e.pin || e.load_class == "always")
        })
        .collect();
    always.sort_by(|a, b| {
        b.confidence
            .total_cmp(&a.confidence)
            .then_with(|| recency(&b.last_updated).total_cmp(&recency(&a.last_updated)))
            .then_with(|| a.id.cmp(&b.id))
    });
    if ns.has("--stats") {
        if always.is_empty() {
            return (
                "fleet store pinned: no always-entries\n".to_string(),
                String::new(),
                0,
            );
        }
        let budget = 2400usize;
        let width = always.iter().map(|e| e.id.len()).max().unwrap_or(1);
        let mut out = format!(
            "pinned lane ({} always, budget {budget}B, walk: confidence > recency > id):\n",
            always.len()
        );
        let mut used = 0usize;
        let mut cannot = Vec::new();
        for e in &always {
            let line_len = e.whisper_line().len() + 1;
            let fits = used + line_len <= budget;
            if fits {
                used += line_len;
            } else {
                cannot.push(format!("{}:{}", e.entry_type, e.id));
            }
            let mark = if fits { "+" } else { "-" };
            let _ = writeln!(out, "  {mark} {:<width$}  no ledger rows", e.id);
        }
        if !cannot.is_empty() {
            let _ = writeln!(
                out,
                "{} of {} always-entries cannot fit in the {budget}B pinned budget ({used}B used):",
                cannot.len(),
                always.len()
            );
            let _ = writeln!(out, "  {}", cannot.join(", "));
            let _ = writeln!(
                out,
                "  shorten an entry ahead of them, or: fleet store demote <id> <reason...>"
            );
        }
        let _ = writeln!(
            out,
            "no fire-ledger rows with a pinned lane yet — historical counts arrive as turns run"
        );
        return (out, String::new(), 0);
    }
    let mut out = String::new();
    for e in &always {
        let _ = writeln!(out, "{}", fmt_entry(e));
    }
    (out, String::new(), 0)
}

pub(crate) fn cmd_counts(
    state_root: &Path,
    project: Option<&str>,
    now: f64,
) -> (String, String, u8) {
    let rows = load_all_rows(state_root, project, now);
    let mut by_root: BTreeMap<String, BTreeMap<String, usize>> = BTreeMap::new();
    by_root.insert("adopted".to_string(), BTreeMap::new());
    by_root.insert("fleet-global".to_string(), BTreeMap::new());
    if project.is_some() {
        by_root.insert("project".to_string(), BTreeMap::new());
    }
    let (mut fleet, mut own, mut unscoped_fleet, mut unscoped_artifact, mut foreign) =
        (0usize, 0usize, 0usize, 0usize, 0usize);
    for e in &rows {
        *by_root
            .entry(e.source_root.clone())
            .or_default()
            .entry(e.entry_type.clone())
            .or_insert(0) += 1;
        let has_explicit = !e.project.trim().is_empty()
            || e.scope
                .strip_prefix("project:")
                .is_some_and(|p| !p.is_empty());
        let owner = e.project_owner();
        if !has_explicit {
            if owner == "*" {
                unscoped_fleet += 1;
            } else {
                unscoped_artifact += 1;
            }
        } else if owner == "*" {
            fleet += 1;
        } else if project == Some(owner) {
            own += 1;
        } else {
            foreign += 1;
        }
    }
    let mut out = "fleet store counts:\n".to_string();
    for (root, per) in &by_root {
        let total: usize = per.values().sum();
        let row = if per.is_empty() {
            "-".to_string()
        } else {
            per.iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect::<Vec<_>>()
                .join(" ")
        };
        let _ = writeln!(out, "  {root:<11} {total:4}  {row}");
    }
    let _ = writeln!(
        out,
        "  {:<11} fleet={fleet} own={own} unscoped-derived-fleet={unscoped_fleet} unscoped-derived-artifact={unscoped_artifact} foreign={foreign}",
        "scope"
    );
    let derived = unscoped_fleet + unscoped_artifact;
    if derived > 0 {
        let noun = if derived == 1 { "entry" } else { "entries" };
        let _ = writeln!(
            out,
            "  {derived} {noun} record no project — {unscoped_fleet} reach every seat by default and {unscoped_artifact} are held to the fleet project because their statement names a fleet artifact; `fleet store rescope <id> <project|*>` records one"
        );
    }
    (out, String::new(), 0)
}

fn lookup_read_target(
    state_root: &Path,
    ns: &ParsedArgs,
    project: Option<&str>,
    now: f64,
    verb: &str,
    usage: &str,
) -> Result<StoreEntry, (String, String, u8)> {
    if ns.pos.is_empty() {
        return Err((String::new(), usage.to_string(), 2));
    }
    let eid = ns.at(0);
    let types = ns.get("--type").map(|t| vec![t]);
    find_typed(state_root, eid, project, types.as_deref(), now).ok_or_else(|| {
        (
            String::new(),
            format!("fleet store {verb}: '{eid}' not found\n"),
            1,
        )
    })
}

fn fmt_csv_field(e: &StoreEntry, noun: &str, raw: &str) -> (String, String, u8) {
    let items = kw_list(raw);
    let mut out = format!(
        "{} [{}] — {} {noun}{}\n",
        e.id,
        e.entry_type,
        items.len(),
        if items.len() == 1 { "" } else { "s" }
    );
    for item in items {
        let _ = writeln!(out, "  {item}");
    }
    (out, String::new(), 0)
}

pub(crate) fn cmd_keywords_read(
    state_root: &Path,
    ns: &ParsedArgs,
    project: Option<&str>,
    now: f64,
) -> (String, String, u8) {
    let usage = "usage: fleet store keywords <id> [--add CSV] [--remove CSV] [--set CSV] [--type T]   (no flags = print them)\n";
    match lookup_read_target(state_root, ns, project, now, "keywords", usage) {
        Ok(e) => fmt_csv_field(&e, "keyword", &e.keywords),
        Err(r) => r,
    }
}

pub(crate) fn cmd_gates_read(
    state_root: &Path,
    ns: &ParsedArgs,
    project: Option<&str>,
    now: f64,
) -> (String, String, u8) {
    let usage = "usage: fleet store gates <id> [--add CSV] [--remove CSV] [--set CSV] [--type T]   (no flags = print them)\n";
    match lookup_read_target(state_root, ns, project, now, "gates", usage) {
        Ok(e) => fmt_csv_field(&e, "gate", &e.gates),
        Err(r) => r,
    }
}

pub(crate) fn cmd_gloss_read(
    state_root: &Path,
    ns: &ParsedArgs,
    project: Option<&str>,
    now: f64,
) -> (String, String, u8) {
    let usage = "usage: fleet store gloss <id> [--type T] [--set TEXT... | --clear]   (no flags = print it)\n";
    let e = match lookup_read_target(state_root, ns, project, now, "gloss", usage) {
        Ok(e) => e,
        Err(r) => return r,
    };
    let gl = e.gloss.trim();
    let tail = if gl.is_empty() {
        "no gloss".to_string()
    } else {
        format!("gloss: {gl}")
    };
    (format!("{} [{}] — {tail}\n", e.id, e.entry_type), String::new(), 0)
}

pub(crate) fn cmd_events(state_root: &Path, ns: &ParsedArgs) -> (String, String, u8) {
    let raw_limit = ns.get("--limit").unwrap_or("20");
    let Ok(limit) = raw_limit.parse::<usize>() else {
        return (
            String::new(),
            "usage: fleet store events [--limit N]\n".to_string(),
            2,
        );
    };
    let rows = receipts::recent(state_root, limit);
    if rows.is_empty() {
        return (
            format!(
                "fleet store events: no mutation receipts yet (writers journal to {})\n",
                receipts::path(state_root).display()
            ),
            String::new(),
            0,
        );
    }
    let mut out = format!("fleet store events (last {}):\n", rows.len());
    for r in &rows {
        let text = |key: &str| {
            r.get(key)
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("-")
        };
        let actor: String = text("actor").chars().take(10).collect();
        let _ = writeln!(
            out,
            "  {}  {:<10} {:<16} {} — {}",
            text("ts"),
            actor,
            text("verb"),
            text("target"),
            r.get("summary").and_then(|v| v.as_str()).unwrap_or("")
        );
    }
    (out, String::new(), 0)
}

/// Gen3 `write.py:_kw_list`: ordered, case-insensitively deduplicated CSV cells, preserving
/// declaring cells (`route:`, `notice:`, `answer:`) and author casing (unlike `store_model::cells`,
/// which returns lowercased word-probe cells only).
pub(crate) fn kw_list(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    for part in raw.split(',') {
        let k = part.split_whitespace().collect::<Vec<_>>().join(" ");
        if !k.is_empty() && seen.insert(k.to_ascii_lowercase()) {
            out.push(k);
        }
    }
    out
}

/// Deduplicate CSV cells while preserving case-insensitive uniqueness and declaring cells.
pub(crate) fn merge_csv(current: &str, add: Option<&str>, remove: Option<&str>, replace: Option<&str>) -> String {
    let mut items: Vec<String> = kw_list(replace.unwrap_or(current));
    if let Some(rem) = remove {
        let drop: BTreeSet<String> = kw_list(rem).into_iter().map(|s| s.to_ascii_lowercase()).collect();
        items.retain(|s| !drop.contains(&s.to_ascii_lowercase()));
    }
    if let Some(to_add) = add {
        let mut seen: BTreeSet<String> = items.iter().map(|s| s.to_ascii_lowercase()).collect();
        for k in kw_list(to_add) {
            if seen.insert(k.to_ascii_lowercase()) {
                items.push(k);
            }
        }
    }
    items.join(", ")
}
