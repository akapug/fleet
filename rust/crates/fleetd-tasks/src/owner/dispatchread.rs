
use super::dispatch::LEDGER;
use super::reviewrows::Rows;
use super::{py, say_line};
use crate::argv::{self, Arity, Flag};
use crate::verbs::Say;
use fleetd_chat::names::recipient_matches;
use fleetd_infra::json::truthy;
use fleetd_infra::time::strict_ts_epoch;
use serde_json::Value;
use std::collections::{HashMap, HashSet};

const LIST_FLAGS: &[Flag] = &[
    Flag("--open", "open", Arity::Switch), Flag("--json", "json", Arity::Switch),
    Flag("--mine", "mine", Arity::Switch), Flag("--issued", "issued", Arity::Switch),
    Flag("--held", "held", Arity::Switch), Flag("--all", "all", Arity::Switch),
    Flag("--all-projects", "all_projects", Arity::Switch), Flag("--id-prefix", "prefix", Arity::Many),
    Flag("--to", "to", Arity::Value), Flag("--lane", "lane", Arity::Value),
];
#[cfg(test)]
pub(super) fn read(rows: &Rows, seat: &str, verb: &str, args: &[String], melds_window_h: u64) -> Say {
    let (op, rest) = match (verb, args) {
        ("fab dispatch", [op, rest @ ..]) => (op.as_str(), rest),
        (op, rest) => (op, rest),
    };
    match op {
        "list" => list(None, rows, seat, rest),
        "show" | "triage" => show(rows, rest),
        "weekly" => weekly(rows, rest, crate::clock::now()),
        "melds" => melds(rows, rest, crate::clock::now(), melds_window_h),
        _ => Say::default().fail(2, "usage: fab dispatch list | show <row-id-prefix> | weekly [--days N] [--json] | melds [--hours N]"),
    }
}

/// Dispatch read over the bounded resident book: serves `--open`/`--held` directly from hot RAM,
/// rehydrates only matching cold entries for `show`/`--id-prefix`/`weekly`/`melds`, and materializes
/// a temporary full view only for unfiltered historical `list` without pinning cold rows in RAM.
pub(super) fn read_book(
    root: &std::path::Path,
    book: &super::dispatch::Book,
    seat: &str,
    verb: &str,
    args: &[String],
    melds_window_h: u64,
) -> Result<Say, String> {
    let (op, rest) = match (verb, args) {
        ("fab dispatch", [op, rest @ ..]) => (op.as_str(), rest),
        (op, rest) => (op, rest),
    };
    match op {
        "list" => list_book(root, book, seat, rest),
        "show" | "triage" => Ok(show_book(book, rest)),
        "weekly" => weekly_book(book, rest, crate::clock::now()),
        "melds" => melds_book(book, rest, crate::clock::now(), melds_window_h),
        _ => Ok(Say::default().fail(2, "usage: fab dispatch list | show <row-id-prefix> | weekly [--days N] [--json] | melds [--hours N]")),
    }
}

// Dispatch refuses repeats and missing values instead of taking the last flag.
fn options(args: &[String], flags: &[Flag]) -> Result<Value, String> {
    let end = args.iter().position(|s| s == "--").unwrap_or(args.len());
    let opts = &args[..end];
    for Flag(flag, _, arity) in flags {
        let mut positions = opts.iter().enumerate().filter(|(_, word)| word == flag);
        let Some((first, _)) = positions.next() else { continue };
        if *arity != Arity::Many && positions.next().is_some() {
            return Err(format!("{flag} repeated"));
        }
        if *arity != Arity::Switch && std::iter::once(first).chain(positions.map(|(i, _)| i))
            .any(|i| opts.get(i + 1).is_none_or(|word| word.starts_with("--")))
        {
            return Err(format!("{flag} needs a value"));
        }
    }
    let (fields, extra) = argv::take(opts, flags)?;
    if let Some(word) = extra.first().or_else(|| args.get(end)) {
        return Err(format!("unknown argument {}", fleetd_infra::text::repr(word)));
    }
    Ok(Value::Object(fields))
}

fn text<'a>(row: &'a Value, key: &str) -> &'a str {
    row[key].as_str().unwrap_or_default()
}

fn or<'a>(a: &'a str, b: &'a str) -> &'a str {
    if a.is_empty() { b } else { a }
}

fn items(value: &Value) -> &[Value] {
    value.as_array().map_or(&[], Vec::as_slice)
}

fn json_block(rows: &[&Value]) -> Say {
    // Say splits on newlines: keep the document one block, not a page per pretty-printed line.
    match serde_json::to_string(rows) {
        Ok(block) => say_line(&block),
        Err(_) => Say::default().fail(1, "review rows could not be encoded"),
    }
}

fn passes(row: &Value) -> bool {
    row["status"] == "cancelled" || matches!(text(row, "close_reason"), "withdrawn" | "stranded" | "abandon" | "retire")
        || truthy(&row["retracted"]) || truthy(&row["cancelled_after_read"])
}

// Only actual same-work edges count. `superseded_by` can still point at a dead first successor.
struct Chains<'a>(HashMap<&'a str, Vec<&'a Value>>);

impl<'a> Chains<'a> {
    fn new(rows: &'a Rows) -> Self {
        let mut children = HashMap::<_, Vec<_>>::new();
        for child in rows.values() {
            let id = text(child, "supersedes");
            if id.is_empty() { continue; }
            let Some(parent) = rows.get(id) else { continue };
            if text(child, "chain_root") == or(text(parent, "chain_root"), id) {
                children.entry(id).or_default().push(child);
            }
        }
        Self(children)
    }

    fn answered(&self, row: &Value, concur_answers: bool) -> bool {
        let id = text(row, "id");
        let Some(children) = self.0.get(id) else { return false };
        let mut stack = vec![children];
        let mut seen = HashSet::from([id]);
        while let Some(children) = stack.pop() {
            for child in children {
                let id = text(child, "id");
                if !seen.insert(id) { continue; }
                if let Some(next) = self.0.get(id) { stack.push(next); }
                if passes(child) { continue; }
                let polarity = text(child, "polarity");
                if matches!(text(child, "close_reason"), "landed" | "carried" | "discharged" | "delivered-report" | "source-clean-landed") {
                    return true;
                }
                if child["status"] == "verdict" && polarity.is_empty() { continue; }
                if matches!(text(child, "status"), "open" | "held") || !polarity.eq_ignore_ascii_case("concur") {
                    return true;
                }
                // CONCUR never does a build, nor does re-reading the FIX's own tip cure it.
                if concur_answers && (row["polarity"] != "fix" ||
                    (truthy(&child["reviewed_tip"]) && child["reviewed_tip"] != row["reviewed_tip"])) {
                    return true;
                }
            }
        }
        false
    }

    fn owed(&self, row: &Value) -> bool {
        row["status"] == "open" && !self.answered(row, row["kind"] == "review")
    }
}

/// Both `chat seats --for` and `fab dispatch list --open` use the same chain rules.
fn holders(rows: &Rows) -> std::collections::BTreeSet<String> {
    let chains = Chains::new(rows);
    rows.values().filter(|row| chains.owed(row))
        .filter_map(|row| fleetd_chat::names::canonical(text(row, "recipient"))).collect()
}

impl super::Tasks {
    pub fn with_review_rows<T>(&self, select: impl FnOnce(&Rows, std::collections::BTreeSet<String>) -> T) -> Result<T, String> {
        self.with_dispatch_rows(|rows| select(rows, holders(rows)))
    }

    /// Whether a repository of `project`, its registered checkout or a declared extra one, holds commit `sha`; Err when
    /// none does and one could not be read.
    pub fn project_holds_commit(&self, project: &str, sha: &str) -> Result<bool, String> {
        let settings = crate::settings::Settings::load(self.root())?;
        let repos = crate::commitproof::project_checkouts(self.root(), project, &settings.union_fab_home);
        let git = crate::git::Git { timeout: std::time::Duration::from_secs(5) };
        let spec = format!("{sha}^{{commit}}");
        // Exit 1 is git's "no such commit here"; any other failure read nothing.
        let codes: Vec<_> = repos.iter().map(|r| git.call(r, &["rev-parse", "--verify", "-q", &spec], Default::default()).code).collect();
        if codes.contains(&0) { return Ok(true); }
        if codes.is_empty() || codes.iter().any(|code| *code != 1) {
            return Err(format!("the repository of your project ({project}) cannot be read, so whose this commit is stays unknown"));
        }
        Ok(false)
    }
}

fn deadline(row: &Value) -> i64 {
    row["deadline_s"].as_i64().or_else(|| text(row, "deadline_s").trim().parse().ok()).unwrap_or(0)
}

fn state(row: &Value, elapsed: Option<f64>) -> String {
    match text(row, "status") {
        "verdict" => return format!("VERDICT {}", or(text(row, "polarity"), "?")),
        "held" => "HELD",
        "cancelled" => "CANCELLED",
        "closed" => "CLOSED",
        _ if !truthy(&row["delivery_ref"]) => "PENDING VERDICT",
        _ if deadline(row) > 0 && elapsed.is_some_and(|age| age > deadline(row) as f64) => "DELIVERED-NO-VERDICT",
        _ => "PENDING VERDICT, DELIVERED",
    }.into()
}

fn list(root: Option<&std::path::Path>, rows: &Rows, seat: &str, args: &[String]) -> Say {
    let opts = match options(args, LIST_FLAGS) {
        Ok(opts) => opts,
        Err(why) => return Say::default().fail(2, &format!("fab dispatch: {why}")),
    };
    let open = (opts["open"] == true).then(|| Chains::new(rows));
    let prefixes = items(&opts["prefix"]);
    let to = text(&opts, "to");
    let lane = text(&opts, "lane");
    let front = root.map(|r| r.join("fleetd-front"));
    let seats = root.zip(front.as_deref()).map(|(g, f)| fleetd_seats::record::SameSeats::new(g, f));
    let same = |a: &str, b: &str| seats.as_ref().map_or_else(|| recipient_matches(a, b), |s| s.same(a, b));
    let mut selected: Vec<_> = rows.values().filter(|r| {
        (prefixes.is_empty() || prefixes.iter().any(|p| text(r, "id").starts_with(p.as_str().unwrap_or_default())))
            && (opts["held"] != true || r["status"] == "held")
            && (opts["mine"] != true || same(seat, text(r, "recipient")))
            && (opts["issued"] != true || same(seat, text(r, "sender")))
            && (to.is_empty() || same(to, text(r, "recipient")))
            && (lane.is_empty() || r["lane"] == lane)
            && open.as_ref().is_none_or(|chains| chains.owed(r))
    }).collect();
    selected.sort_unstable_by_key(|r| (text(r, "ts"), text(r, "id")));
    if opts["json"] == true { return json_block(&selected); }
    let suffix = if open.is_some() { ", OPEN AND STILL OWED only" } else { "" };
    let mut say = say_line(&format!("fab dispatch — {} rows{suffix}", selected.len()));
    let now = crate::clock::now();
    for row in selected {
        let elapsed = strict_ts_epoch(text(row, "ts")).map(|ts| now - ts);
        say.out(&format!(" · {}  {:<16} {:<24} {:<36} {}m/{}m  {:.12}", text(row, "id"), py(row.get("recipient")),
            py(row.get("lane")), state(row, elapsed), elapsed.map_or(-1, |age| (age / 60.0) as i64), deadline(row) / 60, text(row, "tip")));
    }
    say
}

fn list_book(root: &std::path::Path, book: &super::dispatch::Book, seat: &str, args: &[String]) -> Result<Say, String> {
    let opts = match options(args, LIST_FLAGS) {
        Ok(opts) => opts,
        Err(why) => return Ok(Say::default().fail(2, &format!("fab dispatch: {why}"))),
    };
    if book.cold.is_empty() || opts["open"] == true || opts["held"] == true {
        return Ok(list(Some(root), &book.rows, seat, args));
    }
    let prefixes = items(&opts["prefix"]);
    if !prefixes.is_empty() {
        let mut subset = Rows::new();
        for (id, row) in &book.rows {
            if prefixes.iter().any(|p| id.starts_with(p.as_str().unwrap_or_default())) {
                subset.insert(id.clone(), row.clone());
            }
        }
        let cold = book.rehydrate_matching(|e| prefixes.iter().any(|p| e.id.starts_with(p.as_str().unwrap_or_default())))?;
        for row in cold {
            subset.insert(text(&row, "id").to_owned(), row);
        }
        return Ok(list(Some(root), &subset, seat, args));
    }
    let full = book.materialize_full()?;
    Ok(list(Some(root), &full, seat, args))
}

fn format_show_row(say: &mut Say, row: &Value, now: f64) {
    let elapsed = strict_ts_epoch(text(row, "ts")).map(|ts| now - ts);
    say.out(&format!("{:.12} {} {} {}", text(row, "id"), state(row, elapsed), py(row.get("recipient")), py(row.get("lane"))));
    say.out(&format!("  from {}, {}, at {:.12}, {}", py(row.get("sender")), or(text(row, "kind"), "?"),
        text(row, "tip"), py(row.get("ts"))));
    for (key, label) in [("verdict_ref", "verdict"), ("hold_reason", "held"), ("close_reason", "closed"), ("retire_reason", "retired")] {
        if truthy(&row[key]) { say.out(&format!("  {label}: {}", py(row.get(key)))); }
    }
    if truthy(&row["superseded_by"]) { say.out(&format!("  carried on by {:.12}", text(row, "superseded_by"))); }
    if truthy(&row["task"]) { say.out(&format!("  task: {}", py(row.get("task")))); }
    let tasks = items(&row["finding_tasks"]);
    let findings = items(&row["findings"]);
    for i in 0..tasks.len().max(findings.len()) {
        let task = tasks.get(i).filter(|t| truthy(t)).map_or_else(|| "-".into(), |t| py(Some(t)));
        let finding = findings.get(i).filter(|v| truthy(v)).map(|v| py(Some(v))).unwrap_or_default();
        say.out(&format!("  finding {task}: {finding}"));
    }
    if !findings.is_empty() && tasks.is_empty() {
        say.out("  findings kept on this row: no task to file them on, and a finding is never a new row");
    }
    if truthy(&row["findings_standalone"]) {
        say.out("  findings filed standalone by an older release: each is its own row, not a comment on this one");
    }
    for kept in items(&row["unbound_verdicts"]).iter().filter(|r| r.is_object()) {
        say.out(&format!("  UNBOUND verdict by @{} at {} — {}/{} at {:.12}, REFUSED (it authorizes nothing): {}",
            or(text(kept, "recorded_by"), "?"), or(text(kept, "ts"), "?"), or(text(kept, "polarity"), "?").to_uppercase(),
            or(text(kept, "basis"), "UNMARKED").to_uppercase(), or(text(kept, "reviewed_tip"), "?"), or(text(kept, "refused"), "?")));
        for (key, label) in [("findings", "finding"), ("findings_carried", "finding carried"),
            ("design_findings", "design finding"), ("worse_than_main_paths", "worse than main"), ("notes", "note")] {
            for value in items(&kept[key]) { say.out(&format!("    {label}: {}", py(Some(value)))); }
        }
        for (key, label) in [("patch_tip", "patch tip"), ("no_patch_because", "no cure committed, because"), ("verdict_ref", "evidence")] {
            if truthy(&kept[key]) { say.out(&format!("    {label}: {}", text(kept, key))); }
        }
    }
}

fn show_book(book: &super::dispatch::Book, args: &[String]) -> Say {
    let mut ids = args.iter().filter(|a| !a.starts_with('-')).peekable();
    if ids.peek().is_none() {
        return Say::default().fail(2, "usage: fab dispatch show <row-id-prefix>");
    }
    let mut say = Say::default();
    let now = crate::clock::now();
    for id in ids {
        match book.resolve_owned(id) {
            Ok(row) => format_show_row(&mut say, &row, now),
            Err(why) => {
                say.err(&format!("fab dispatch: {why}"));
                say.code = 1;
            }
        }
    }
    say
}

#[cfg(test)]
fn show(rows: &Rows, args: &[String]) -> Say {
    let mut ids = args.iter().filter(|a| !a.starts_with('-')).peekable();
    if ids.peek().is_none() {
        return Say::default().fail(2, "usage: fab dispatch show <row-id-prefix>");
    }
    let mut say = Say::default();
    let now = crate::clock::now();
    for id in ids {
        match super::reviewrows::resolve(rows, id) {
            Ok(row) => format_show_row(&mut say, row, now),
            Err(why) => {
                say.err(&format!("fab dispatch: {why}"));
                say.code = 1;
            }
        }
    }
    say
}

fn melds_book(book: &super::dispatch::Book, args: &[String], now: f64, default_hours: u64) -> Result<Say, String> {
    let opts = match options(args, &[Flag("--hours", "hours", Arity::Value)]) {
        Ok(opts) => opts,
        Err(why) => return Ok(Say::default().fail(2, &format!("fab dispatch: {why}"))),
    };
    let Some(hours) = window(&opts["hours"], default_hours) else {
        return Ok(Say::default().fail(2, "fab dispatch: --hours needs a positive integer"));
    };
    if book.cold.is_empty() {
        return Ok(melds(&book.rows, args, now, default_hours));
    }
    let since_i64 = (now - hours as f64 * 3600.0).floor() as i64 - 1;
    let mut subset = book.rows.clone();
    let cold = book.rehydrate_matching(|e| e.is_review && (e.unknown_ts || e.latest_ts >= since_i64))?;
    for row in cold {
        subset.insert(text(&row, "id").to_owned(), row);
    }
    Ok(melds(&subset, args, now, default_hours))
}

fn weekly_book(book: &super::dispatch::Book, args: &[String], now: f64) -> Result<Say, String> {
    const FLAGS: &[Flag] = &[Flag("--days", "days", Arity::Value), Flag("--json", "json", Arity::Switch)];
    let opts = match options(args, FLAGS) {
        Ok(opts) => opts,
        Err(why) => return Ok(Say::default().fail(2, &format!("fab dispatch: {why}"))),
    };
    let Some(days) = window(&opts["days"], 7) else {
        return Ok(Say::default().fail(2, "fab dispatch: --days needs a positive integer"));
    };
    if book.cold.is_empty() {
        return Ok(weekly(&book.rows, args, now));
    }
    let since_i64 = (now - days as f64 * 86_400.0).floor() as i64 - 1;
    let mut subset = book.rows.clone();
    let cold = book.rehydrate_matching(|e| e.is_review && (e.unknown_ts || e.latest_ts >= since_i64))?;
    for row in cold {
        subset.insert(text(&row, "id").to_owned(), row);
    }
    Ok(weekly(&subset, args, now))
}

fn window(raw: &Value, default: u64) -> Option<u64> {
    let Some(raw) = raw.as_str() else { return Some(default) };
    raw.parse().ok().filter(|n| *n > 0 && raw.bytes().all(|b| b.is_ascii_digit()))
}

fn melds(rows: &Rows, args: &[String], now: f64, default_hours: u64) -> Say {
    let opts = match options(args, &[Flag("--hours", "hours", Arity::Value)]) {
        Ok(opts) => opts,
        Err(why) => return Say::default().fail(2, &format!("fab dispatch: {why}")),
    };
    let Some(hours) = window(&opts["hours"], default_hours) else {
        return Say::default().fail(2, "fab dispatch: --hours needs a positive integer");
    };
    let since = now - hours as f64 * 3600.0;
    let mut minutes: Vec<_> = rows.values().filter(|row| row["kind"] == "review" && row["polarity"] == "concur")
        .filter_map(|row| {
            let began = strict_ts_epoch(text(row, "ts"))?;
            let ended = strict_ts_epoch(text(row, "verdict_ts"))?;
            (began != 0.0 && ended != 0.0 && ended >= since).then_some((ended - began) / 60.0)
        }).collect();
    let prefix = format!("ask to first CONCUR, last {hours}h");
    let n = minutes.len();
    if n == 0 { return say_line(&format!("{prefix}: no read in the window")); }
    let (_, middle, upper) = minutes.select_nth_unstable_by(n / 2, f64::total_cmp);
    let slowest = upper.iter().copied().fold(*middle, f64::max);
    say_line(&format!("{prefix}: {n} reads, median {middle:.0} min, slowest {slowest:.0} min"))
}

/// Count by verdict time, not dispatch time. Each kept refusal is independent of
/// the row's final state, so a later standing verdict can count on the same row.
fn weekly<'a>(rows: &'a Rows, args: &[String], now: f64) -> Say {
    const FLAGS: &[Flag] = &[Flag("--days", "days", Arity::Value), Flag("--json", "json", Arity::Switch)];
    let opts = match options(args, FLAGS) {
        Ok(opts) => opts,
        Err(why) => return Say::default().fail(2, &format!("fab dispatch: {why}")),
    };
    let Some(days) = window(&opts["days"], 7) else {
        return Say::default().fail(2, "fab dispatch: --days needs a positive integer");
    };
    let since = now - days as f64 * 86_400.0;
    #[derive(Default, serde::Serialize)]
    struct Outcomes {
        accepted: usize,
        fixed: usize,
        rejected: usize,
    }
    let mut outcomes = Outcomes::default();
    let mut by_reviewer = std::collections::BTreeMap::new();
    let mut unknown_time = 0usize;
    let mut count = |reviewer: &'a str, stamp: &str, standing: &str| {
        let Some(ts) = strict_ts_epoch(stamp) else {
            unknown_time += 1;
            return;
        };
        if !(since..=now).contains(&ts) { return; }
        let reviewer = by_reviewer.entry(or(reviewer, "?")).or_default();
        for counts in [&mut outcomes, reviewer] {
            match standing {
                "concur" => counts.accepted += 1,
                "fix" => counts.fixed += 1,
                _ => counts.rejected += 1,
            }
        }
    };
    for row in rows.values().filter(|row| row["kind"] == "review") {
        for kept in items(&row["unbound_verdicts"]).iter().filter(|r| r.is_object()) {
            count(text(kept, "recorded_by"), text(kept, "ts"), "");
        }
        if !matches!(text(row, "status"), "verdict" | "closed") || !truthy(&row["polarity"]) { continue; }
        let tip = text(row, "reviewed_tip");
        let standing = matches!(tip.len(), 40 | 64) && tip.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
            && row["tip"] == tip && !passes(row);
        count(text(row, "recipient"), text(row, "verdict_ts"), if standing { text(row, "polarity") } else { "" });
    }
    let Outcomes { accepted, fixed, rejected } = outcomes;
    let verdicts = accepted + fixed + rejected;
    if opts["json"] == true {
        return say_line(&serde_json::json!({
            "days":days, "verdicts":verdicts, "outcomes":outcomes, "by_reviewer":by_reviewer,
            "unknown_time":unknown_time, "source":LEDGER,
        }).to_string());
    }
    let mut say = say_line(&format!("review verdicts, last {days}d: {verdicts}; unknown time {unknown_time}"));
    say.out(&format!("accepted {accepted}; fixed {fixed}; rejected {rejected}"));
    say.out(&format!("accepted is a standing CONCUR, fixed a standing FIX, rejected a verdict that does not stand \
        or a kept UNBOUND verdict the door refused; source: {LEDGER}"));
    for (name, Outcomes { accepted, fixed, rejected }) in by_reviewer {
        say.out(&format!("  {name}: accepted {accepted}, fixed {fixed}, rejected {rejected}"));
    }
    say
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::owner::reviewrows;
    use serde_json::json;

    fn fold(events: &[Value]) -> Rows {
        let mut rows = Rows::new();
        for ev in events {
            reviewrows::apply_event(&mut rows, ev);
        }
        rows
    }

    fn run(rows: &Rows, verb: &str, words: &[&str]) -> Say {
        let args = words.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        read(rows, "seat-x", verb, &args, 168)
    }

    fn ids(say: Say) -> Vec<String> {
        assert_eq!(say.code, 0, "{}", say.stderr());
        assert_eq!(say.lines().len(), 1);
        let rows: Vec<Value> = serde_json::from_str(&say.lines()[0]).unwrap();
        rows.iter().map(|r| r["id"].as_str().unwrap().to_owned()).collect()
    }

    #[test]
    fn list_intersects_exact_seats_lane_and_prefix_union_in_stamp_order() {
        let rows = fold(&[
            json!({"id":"a", "recipient":"@SEAT-X", "sender":"seat-x", "ts":"3", "lane":"project-p"}),
            json!({"id":"ab", "recipient":"seat-x", "sender":"seat-x", "ts":"2", "lane":"project-p"}),
            json!({"id":"b", "recipient":"seat-x", "sender":"seat-x", "ts":"1", "lane":"project-p"}),
            json!({"id":"c", "recipient":"seat-x", "sender":"seat-x", "ts":"1", "lane":"project-p"}),
            json!({"id":"ad", "recipient":"seat-x-other", "sender":"seat-x", "lane":"project-p"}),
            json!({"id":"ae", "recipient":"seat-x", "sender":"node-a", "lane":"project-p"}),
            json!({"id":"af", "recipient":"seat-x", "sender":"seat-x"}),
            json!({"event":"hold", "id":"ab", "reason":"wait"}),
        ]);
        assert_eq!(ids(run(&rows, "fab dispatch", &["list", "--all", "--all-projects", "--mine", "--issued", "--json",
            "--to", "@seat-x", "--lane", "project-p", "--id-prefix", "a", "--id-prefix", "b"])), ["b", "ab", "a"]);
        assert_eq!(ids(run(&rows, "list", &["--held", "--json"])), ["ab"]);
        assert_eq!(ids(run(&rows, "list", &["--to", "seat", "--json"])), Vec::<String>::new());
        assert_eq!(ids(run(&rows, "list", &["--open", "--held", "--json"])), Vec::<String>::new());
    }

    #[test]
    fn status_distinguishes_delivered_expired_and_held() {
        let rows = fold(&[
            json!({"id":"a", "recipient":"seat-x", "ts":"2000-01-01T00:00:00Z", "deadline_s":"60", "delivery_ref":"receipt"}),
            json!({"id":"b", "recipient":"seat-x", "delivery_ref":"receipt", "deadline_s":"bad"}),
            json!({"id":"c", "recipient":"seat-x", "status":"held", "delivery_ref":"receipt"}),
            json!({"id":"d", "recipient":"seat-x"}),
        ]);
        let say = run(&rows, "list", &[]);
        assert_eq!(say.code, 0);
        assert_eq!(say.lines()[0], "fab dispatch — 4 rows");
        assert!(say.lines()[1].contains("PENDING VERDICT, DELIVERED"));
        assert!(say.lines()[2].contains("HELD"));
        assert!(say.lines()[3].contains("PENDING VERDICT "));
        assert!(say.lines()[4].contains("DELIVERED-NO-VERDICT"));
    }

    #[test]
    fn show_continues_past_ambiguous_prefix_and_keeps_unbound_evidence() {
        let tip = "a".repeat(40);
        let rows = fold(&[
            json!({"id":"aa", "recipient":"seat-x", "lane":"project-p", "tip":tip}),
            json!({"id":"ab", "recipient":"seat-x"}),
            json!({"id":"aa", "event":"unbound-verdict", "reviewed_tip":tip, "ts":"2026-01-01T00:00:00Z",
                "recorded_by":"seat-x", "refused":"stale", "polarity":"fix", "findings_carried":["prior"],
                "notes":["note"], "verdict_ref":"proof"}),
            json!({"id":"aa", "event":"verdict", "reviewed_tip":tip, "polarity":"fix", "verdict_ref":"measurement",
                "findings":["one", "two"], "finding_tasks":["task/1"], "findings_standalone":true}),
        ]);
        let say = run(&rows, "triage", &["a", "aa", "z"]);
        assert_eq!(say.code, 1);
        assert_eq!(say.notes(), ["fab dispatch: a is ambiguous: 2 rows start with it", "fab dispatch: no row z (fab dispatch list)"]);
        let out = say.stdout();
        for word in ["aa VERDICT fix seat-x project-p", "verdict: measurement", "finding task/1: one", "finding -: two",
            "filed standalone", "UNBOUND verdict by @seat-x", "FIX/UNMARKED", "REFUSED (it authorizes nothing): stale",
            "finding carried: prior", "note: note", "evidence: proof"] {
            assert!(out.contains(word), "{word} missing in {out}");
        }
    }

    #[test]
    fn melds_uses_the_verdict_boundary_and_skips_unreadable_times() {
        let ts = "2026-01-01T00:00:00Z";
        let end = strict_ts_epoch(ts).unwrap();
        let tip = "a".repeat(40);
        let rows = fold(&[
            json!({"id":"a", "kind":"review", "recipient":"seat-a", "tip":tip, "ts":"2025-12-31T23:55:00Z"}),
            json!({"id":"a", "event":"verdict", "reviewed_tip":tip, "polarity":"concur", "ts":ts}),
            json!({"id":"b", "kind":"review", "recipient":"seat-b", "tip":tip, "ts":"bad"}),
            json!({"id":"b", "event":"verdict", "reviewed_tip":tip, "polarity":"concur", "ts":ts}),
        ]);
        assert_eq!(melds(&rows, &[], end + 3600.0, 1).lines()[0],
            "ask to first CONCUR, last 1h: 1 reads, median 5 min, slowest 5 min");
        assert_eq!(melds(&rows, &[], end + 3601.0, 1).lines()[0],
            "ask to first CONCUR, last 1h: no read in the window");
        for value in ["0", "-1", "+2", "1.5", "２"] {
            assert_eq!(melds(&rows, &["--hours".into(), value.into()], end, 1).code, 2);
        }
    }

    #[test]
    fn weekly_includes_both_window_edges_and_never_substitutes_the_ask_time() {
        let start = "2026-01-01T00:00:00Z";
        let end = "2026-01-03T00:00:00Z";
        let before = "2025-12-31T23:59:59Z";
        let after = "2026-01-03T00:00:01Z";
        let tip = "a".repeat(64);
        let mut rows = fold(&[
            json!({"id":"a", "kind":"review", "recipient":"seat-a", "tip":tip, "ts":before}),
            json!({"id":"a", "event":"verdict", "reviewed_tip":tip, "polarity":"concur", "ts":start}),
            json!({"id":"a", "event":"close-landed"}),
            json!({"id":"b", "kind":"review", "recipient":"seat-a", "tip":tip}),
            json!({"id":"b", "event":"verdict", "reviewed_tip":tip, "polarity":"fix", "ts":end}),
            json!({"id":"c", "kind":"review", "recipient":"seat-b", "tip":tip, "ts":end}),
            json!({"id":"c", "event":"verdict", "reviewed_tip":tip, "polarity":"fix", "ts":before}),
            json!({"id":"d", "kind":"review", "recipient":"seat-b", "tip":tip}),
            json!({"id":"d", "event":"verdict", "reviewed_tip":tip, "polarity":"fix", "ts":after}),
            json!({"id":"e", "kind":"review", "recipient":"seat-b", "tip":tip, "ts":start}),
            json!({"id":"e", "event":"verdict", "reviewed_tip":tip, "polarity":"fix"}),
            json!({"id":"f", "kind":"review", "recipient":"seat-b", "status":"held"}),
            json!({"id":"g", "kind":"build", "recipient":"seat-b", "tip":tip}),
            json!({"id":"g", "event":"verdict", "reviewed_tip":tip, "polarity":"fix", "ts":end}),
        ]);
        rows.get_mut("f").unwrap()["unbound_verdicts"] = json!([
            {"ts":start}, {"ts":end}, {"ts":before}, {"ts":after}, {"ts":"bad"}, null
        ]);
        let say = weekly(&rows, &["--days".into(), "2".into(), "--json".into()], strict_ts_epoch(end).unwrap());
        assert_eq!(say.code, 0, "{}", say.stderr());
        assert_eq!(serde_json::from_str::<Value>(&say.stdout()).unwrap(), json!({
            "days":2, "verdicts":4, "unknown_time":2, "source":"dispatches.jsonl",
            "outcomes":{"accepted":1, "fixed":1, "rejected":2},
            "by_reviewer":{
                "seat-a":{"accepted":1, "fixed":1, "rejected":0},
                "?":{"accepted":0, "fixed":0, "rejected":2}
            }
        }));
    }

    #[test]
    fn weekly_rejects_nonstanding_verdicts() {
        let tip = "a".repeat(40);
        let ts = "2026-01-01T00:00:00Z";
        for change in [json!({"retracted":true}), json!({"cancelled_after_read":true}), json!({"close_reason":"retire"}),
            json!({"tip":"b".repeat(40)}), json!({"polarity":"approve"}), json!({"tip":"abc", "reviewed_tip":"abc"}),
            json!({"tip":"A".repeat(40), "reviewed_tip":"A".repeat(40)})] {
            let mut row = json!({"kind":"review", "status":"verdict", "polarity":"concur", "tip":tip,
                "reviewed_tip":tip, "verdict_ts":ts, "recipient":"seat-a"});
            row.as_object_mut().unwrap().extend(change.as_object().unwrap().clone());
            let rows = Rows::from([("a".into(), row)]);
            let say = weekly(&rows, &[], strict_ts_epoch(ts).unwrap());
            assert_eq!(say.lines()[1], "accepted 0; fixed 0; rejected 1", "{change}");
        }
    }

    #[test]
    fn holders_follow_the_live_successor_and_revert_on_cancellation() {
        let mut rows = fold(&[
            json!({"id":"a1", "kind":"build", "recipient":"seat-y"}),
            json!({"id":"b1", "kind":"review", "recipient":"seat-z", "chain_root":"a1", "supersedes":"a1"}),
        ]);
        assert_eq!(holders(&rows), std::collections::BTreeSet::from(["seat-z".into()]));
        reviewrows::apply_event(&mut rows, &json!({"id":"b1", "event":"cancel"}));
        assert_eq!(holders(&rows), std::collections::BTreeSet::from(["seat-y".into()]));
    }

    #[test]
    fn open_walks_same_chain_through_dead_successors_and_concur_only_answers_reviews() {
        let rows = fold(&[
            json!({"id":"a", "recipient":"seat-x", "kind":"review", "superseded_by":"b"}),
            json!({"id":"b", "recipient":"seat-x", "chain_root":"a", "supersedes":"a", "status":"cancelled"}),
            json!({"id":"c", "recipient":"seat-x", "chain_root":"a", "supersedes":"b", "status":"verdict", "polarity":"concur"}),
            json!({"id":"d", "recipient":"seat-x", "kind":"build"}),
            json!({"id":"e", "recipient":"seat-x", "chain_root":"d", "supersedes":"d", "status":"verdict", "polarity":"concur"}),
            json!({"id":"f", "recipient":"seat-x", "kind":"review", "superseded_by":"g"}),
            json!({"id":"g", "recipient":"seat-x", "chain_root":"other", "supersedes":"f", "status":"held"}),
        ]);
        assert_eq!(ids(run(&rows, "list", &["--open", "--json"])), ["d", "f"]);
    }

    #[test]
    fn malformed_args_do_not_return_an_empty_success() {
        for (verb, args, note) in [("list", vec!["--mine", "--mine"], "--mine repeated"),
            ("list", vec!["--id-prefix", "--json"], "--id-prefix needs a value"),
            ("list", vec!["--to", "seat-x", "--to", "seat-x"], "--to repeated"),
            ("list", vec!["--", "--json"], "unknown argument"), ("show", vec![], "usage:"),
            ("weekly", vec!["--days"], "needs a value"), ("weekly", vec!["--days", "1", "--days", "2"], "repeated"),
            ("weekly", vec!["--json", "--json"], "repeated"), ("weekly", vec!["--mine"], "unknown argument"),
            ("weekly", vec!["--days", "-1"], "positive integer"), ("weekly", vec!["--days", "+1"], "positive integer"),
            ("weekly", vec!["--days", "1.5"], "positive integer"), ("weekly", vec!["--days", "２"], "positive integer")] {
            let say = run(&Rows::new(), verb, &args);
            assert_eq!(say.code, 2);
            assert!(say.stderr().contains(note), "{}", say.stderr());
        }
    }
}
