
use crate::events::receipts;
use crate::store_cmd_argv::{project_flag, ParsedArgs};
use fleetd_infra::shell::quote;
use crate::store_model::{
    expired, load_all_rows, recency, scoped_roots, slug, split_gate, StoreEntry, StoreRoot,
    STATUS_CANDIDATE, STATUS_LIVE, STATUS_PROVISIONAL, TYPE_ORDER,
};
use crate::store_retag::kw_list;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;
use std::path::{Path, PathBuf};

const PREFIX_MIN: usize = 8;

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

/// Normalize the short type names (`move:`, `term:`, `ref:`, `lex:`) before `split_gate`.
pub(crate) fn parse_typed_id(eid: &str) -> (Option<&'static str>, String) {
    let trimmed = eid.trim();
    if let Some((head, rest)) = trimmed.split_once(':') {
        let rest_t = rest.trim();
        if !rest_t.is_empty() {
            let normalized = match head.trim().to_ascii_lowercase().as_str() {
                "move" => Some(format!("heuristic:{rest_t}")),
                "term" | "lex" => Some(format!("lexicon:{rest_t}")),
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

pub(crate) fn find_typed(
    state_root: &Path,
    eid: &str,
    project: Option<&str>,
    types_filter: Option<&[&str]>,
    now: f64,
) -> Option<StoreEntry> {
    let (want_type, want_slug) = parse_typed_id(eid);
    fn canonical(t: &str) -> &str {
        if t == "premise" { "prior" } else { t }
    }
    if let (Some(wt), Some(allowed)) = (want_type, types_filter) {
        if !allowed.iter().any(|t| canonical(t) == wt) {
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
            if !allowed.iter().any(|t| canonical(t) == e.entry_type.as_str()) {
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

/// The entry a write verb would change and the root it lives in, or the verb's own refusal.
pub(crate) fn writable(
    state_root: &Path,
    eid: &str,
    project: Option<&str>,
    types_filter: Option<&[&str]>,
    now: f64,
) -> Result<(PathBuf, StoreRoot), String> {
    let found = find_typed(state_root, eid, project, types_filter, now)
        .ok_or_else(|| format!("'{eid}' not found"))?;
    let root = scoped_roots(state_root, &BTreeMap::new(), project)
        .into_iter()
        .find(|r| r.name == found.source_root)
        .ok_or_else(|| format!("'{eid}': root {} not in this lens", found.source_root))?;
    Ok((found.path, root))
}

fn hooktext_from_store_id(eid: &str) -> Option<String> {
    let kind = eid.strip_prefix("hook:")?;
    let body = match kind {
        "inbox" => concat!(
            "Rows to you stand unread. Do what they ask: your reply ends an ask, `fleet chat ack <id> blocked --note WHY` says no, ",
            "and a row that asks nothing needs no receipt. `fleet chat read --id <id> --full` prints a cut row whole; `fleet chat read --caught-up` passes the whole set. A re-stop passes. ",
            "`fleet chat read` delivers a row but does not act on it. `read --caught-up` moves your read positions to now, and ",
            "an ask among them stays yours to answer. Ids past the first few are named on a `fleet chat read --id` line; `fleet chat pending` is only what you sent. With no live beacon ",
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
            "to /dev/null: the task's exit delivers the wake, and it has no time cap. This blocks once per unchanged missing state."
        ),
        "doorbell" => concat!(
            "Under a `--follow` wait a ring brings every waiting row whole, in up to three events a second apart, a long one over lines ",
            "that open with `| `, and `(+N waiting — …)` names a read only for the rows left out: a row shown whole needs no read. ",
            "Any other ring ends with `+N waiting, M new` and the pull command. Pull exactly those rows with ",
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
            "one does. ",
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
    if eid.is_empty() {
        return (String::new(), "usage: fleet store get [TYPE:]ID\n".to_string(), 2);
    }
    if let Some(said) = hooktext_from_store_id(&eid) {
        return (format!("{said}\n"), String::new(), 0);
    }
    let Some(e) = find_typed(state_root, &eid, project, None, now) else {
        let mut out = format!("fleet store: '{eid}' not found\n");
        // A meld ref is chat's, not the store's.
        let room = eid.strip_prefix("meld:").unwrap_or(&eid);
        if eid.starts_with("meld:") || room.starts_with("meld-") {
            let room = if room.starts_with("meld-") { room } else { "meld-..." };
            let _ = writeln!(out, "  it names a meld, not a store entry: read its room with fleet chat read --room {room}");
        }
        if let Some(n) = eid.strip_prefix("task:").or_else(|| eid.strip_prefix("task/")) {
            let _ = writeln!(out, "  it names a task, not a store entry: read it with fab task show task/{n}");
        }
        if let Some(id) = eid.strip_prefix("chat:") {
            let _ = writeln!(out, "  it names a chat row, not a store entry: read it with fleet chat read --id {id}");
        }
        if matches!(eid.len(), 8 | 12) && eid.bytes().all(|b| b.is_ascii_hexdigit()) {
            let _ = writeln!(out, "  that looks like a chat message: fleet chat read --id {eid} --full");
        }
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
        if out.lines().count() == 1 {
            let words = eid.rsplit(':').next().unwrap_or(&eid).replace(['.', '_', '-', '\''], " ");
            let _ = writeln!(out, "  find it by its words: fleet store search '{}'", words.trim());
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
    let fields: [(&str, &str); 15] = [
        ("gloss", &e.gloss),
        ("keywords", &e.keywords),
        ("gates", &e.gates),
        ("gate_probes", &e.gate_probes),
        ("source", e.source()),
        ("seen_on", e.seen_on()),
        ("about", e.about()),
        ("proof", e.proof()),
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
        let pflag = project_flag(project);
        let _ = writeln!(
            out,
            "  STAGED REVISION — `fleet store confirm {}{pflag}` installs this under the SAME id:",
            quote(&e.id)
        );
        let _ = writeln!(out, "    {}", e.display.pending_revision_statement);
        let ts = nonempty_or(&e.display.pending_revision_ts, "at an unrecorded time");
        if e.display.pending_revision_by.is_empty() {
            let _ = writeln!(out, "    staged {ts}");
        } else {
            let _ = writeln!(out, "    staged {ts} by {}", e.display.pending_revision_by);
        }
    }
    if !e.display.previous_statement.is_empty() {
        let pflag = project_flag(project);
        let _ = writeln!(
            out,
            "  PREVIOUS WORDING — `fleet store revise {} --undo{pflag}` restores this:",
            quote(&e.id)
        );
        let _ = writeln!(out, "    {}", e.display.previous_statement);
        let ts = nonempty_or(&e.display.previous_ts, "at an unrecorded time");
        if e.display.previous_by.is_empty() {
            let _ = writeln!(out, "    replaced {ts}");
        } else {
            let _ = writeln!(out, "    replaced {ts} by {}", e.display.previous_by);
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
        let pflag = project_flag(project);
        for e in &cs {
            let dq = if by_slug.get(&slug(&e.id)).copied().unwrap_or(0) > 1 {
                format!(" --type {}", e.entry_type)
            } else {
                String::new()
            };
            let src = nonempty_or(&e.display.source, "?");
            let stmt: String = e.statement.chars().take(100).collect();
            let qid = quote(&e.id);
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
                "      confirm: fleet store confirm {qid}{dq}{pflag}   reject: fleet store reject {qid}{dq}{pflag}"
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

    if ns.has("--unread") {
        let mut ur: Vec<StoreEntry> = rows
            .into_iter()
            .filter(|e| {
                e.status == STATUS_LIVE
                    && !expired(e, now)
                    && type_filter.is_none_or(|t| e.entry_type == t)
                    && !e.display.previous_statement.trim().is_empty()
                    && e.display.xrev_by.trim().is_empty()
            })
            .collect();
        if ur.is_empty() {
            return (
                "fleet store list --unread: empty (no unread live revisions)\n".to_string(),
                String::new(),
                0,
            );
        }
        ur.sort_by(|a, b| {
            a.display
                .previous_ts
                .cmp(&b.display.previous_ts)
                .then_with(|| a.id.cmp(&b.id))
        });
        let mut by_slug: BTreeMap<String, usize> = BTreeMap::new();
        for e in &ur {
            *by_slug.entry(slug(&e.id)).or_insert(0) += 1;
        }
        let mut out = format!(
            "fleet store list --unread ({} — live revisions awaiting a read by another family):\n",
            ur.len()
        );
        let pflag = project_flag(project);
        for e in &ur {
            let dq = if by_slug.get(&slug(&e.id)).copied().unwrap_or(0) > 1 {
                format!(" --type {}", e.entry_type)
            } else {
                String::new()
            };
            let by = nonempty_or(&e.display.previous_by, "?");
            let at = nonempty_or(&e.display.previous_ts, "?");
            let stmt: String = e.statement.chars().take(100).collect();
            let prev: String = e.display.previous_statement.chars().take(100).collect();
            let qid = quote(&e.id);
            let _ = writeln!(
                out,
                "  * {} [{} {} by={} at={}]: {}",
                e.id,
                e.entry_type,
                e.scope_label(),
                by,
                at,
                stmt
            );
            let _ = writeln!(out, "      was:  {prev}");
            let _ = writeln!(
                out,
                "      read: fleet store xrev-clear {qid}{dq}{pflag} --by <reviewer>   undo: fleet store revise {qid} --undo{dq}{pflag}"
            );
        }
        return (out, String::new(), 0);
    }

    // A type nothing has is a mistyped word, not an empty store.
    if let Some(t) = type_filter {
        let mut types: std::collections::BTreeSet<&str> = ["prior", "premise", "lexicon", "heuristic", "reference"].into();
        types.extend(rows.iter().map(|e| e.entry_type.as_str()));
        if !types.contains(t) {
            let there = types.into_iter().collect::<Vec<_>>().join("|");
            return (String::new(), format!("fleet store list: unknown type '{t}' ({there})\n"), 1);
        }
    }

    let include_all = ns.has("--all");
    let superseded = if include_all {
        std::collections::HashSet::new()
    } else {
        crate::store_resolve::superseded_row_indices(&rows, project, now)
    };
    let mut es: Vec<StoreEntry> = rows
        .into_iter()
        .enumerate()
        .filter(|(i, e)| {
            if let Some(t) = type_filter {
                if e.entry_type != t {
                    return false;
                }
            }
            if !include_all {
                if superseded.contains(i) {
                    return false;
                }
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
        .map(|(_, e)| e)
        .collect();
    if let (true, Some(t)) = (es.is_empty(), type_filter) {
        return (format!("fleet store: no {t} row is in force here (--all shows the others)\n"), String::new(), 0);
    }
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
    let rows = load_all_rows(state_root, project, now);
    let superseded = crate::store_resolve::superseded_row_indices(&rows, project, now);
    let mut always: Vec<StoreEntry> = rows
        .into_iter()
        .enumerate()
        .filter(|(i, e)| {
            !superseded.contains(i)
                && matches!(e.status.as_str(), STATUS_LIVE | STATUS_PROVISIONAL)
                && !expired(e, now)
                && (e.pin || e.load_class == "always")
                && project.is_none_or(|p| e.injects_into(Some(p), true))
        })
        .map(|(_, e)| e)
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
        let budget = crate::settings::products::fleet_at(state_root)
            .lookup_at("inject.pinned_budget", project, now)
            .and_then(|(v, _)| crate::settings::val::as_i64(&v))
            .and_then(|n| usize::try_from(n).ok())
            .unwrap_or(1860);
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
            let pflag = project_flag(project);
            let _ = writeln!(
                out,
                "  shorten an entry ahead of them, or: fleet store demote <id>{pflag} <reason...>"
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

/// Deduplicate CSV cells while preserving case-insensitive uniqueness and declaring cells.
pub(crate) fn merge_csv(current: &str, add: Option<&str>, remove: Option<&str>, replace: Option<&str>) -> String {
    let mut items: Vec<String> = kw_list(replace.unwrap_or(current));
    if let Some(rem) = remove {
        let drop: BTreeSet<String> = kw_list(rem).into_iter().map(|s| s.to_lowercase()).collect();
        items.retain(|s| !drop.contains(&s.to_lowercase()));
    }
    if let Some(to_add) = add {
        let mut seen: BTreeSet<String> = items.iter().map(|s| s.to_lowercase()).collect();
        for k in kw_list(to_add) {
            if seen.insert(k.to_lowercase()) {
                items.push(k);
            }
        }
    }
    items.join(", ")
}
