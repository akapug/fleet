use super::hold::qa_remedy;
use super::{
    emit_json, has_check, resolve_single_id, FIRST_RECORD, NEXT_CELL_CHARS, LIST_TITLE_CHARS, Asker,
    Caller, Home, legacy, now, rank_word, s, Map, PRIORITIES, Path, Record, Row, Say, Settings, Today,
    Value, after, ago, closed, f, flag, iso, nonempty, repr, switch, task_usage, text, truthy,
};

// ---- reads ----------------------------------------------------------------------------------------------------

pub(crate) fn show(
    record: &Record, mut say: Say, fields: &Map<String, Value>, words: &[String],
    union: Option<&Result<std::sync::Arc<crate::union::Rows>, String>>, asker: &Asker, chat: &fleetd_chat::ChatStore,
) -> Say {
    if words.len() > 1 {
        let mut code = 0;
        for word in words {
            let alone = [word.clone()];
            let mut said = show(record, Say::default(), fields, &alone, union, asker, chat);
            code = code.max(said.code);
            say.out.append(&mut said.out);
            say.err.append(&mut said.err);
            if said.code != 0 { say.gave = None; }
        }
        say.code = code;
        return say;
    }
    let rid = match resolve_single_id(record, "show", words, ". Nothing was read", asker) {
        Ok(rid) => rid,
        Err(msg) => return say.fail(2, &msg),
    };
    let want = flag(fields, "ledger");
    if let Some(other) = want.filter(|w| !matches!(*w, "native" | "union")) {
        return say.fail(2, &format!("fab task show: --ledger {} is not a ledger this verb reads; it answers from two — `native` (the clock record `fleet step` writes) or `union` (the routed task fold the ledger gate counts)\n{}", repr(other), task_usage()));
    }
    let native = record.get(&rid);
    let legacy = match union {
        Some(Ok(rows)) if rows.bound || want != Some("union") => rows.get(&rid),
        Some(Err(why)) if want == Some("union") || (want.is_none() && native.is_none_or(closed)) => {
            return say.fail(2, &format!("fab task show: routed task union UNKNOWN: {why}"));
        }
        _ if want == Some("union") => {
            return say.fail(2, "fab task show --ledger union: this record is not bound to a task fold, so there is no union row to read. Nothing was read");
        }
        _ => None,
    };
    // The same precedence as `fab task close`. An explicit ledger never substitutes a row from the other one.
    let (rec, is_legacy) = match want {
        Some("native") => (native, false),
        Some("union") => (legacy, true),
        _ => match legacy::pick(native, legacy) {
            Home::Native => (native, false),
            Home::Legacy => (legacy, true),
            Home::Absent => (None, false),
        },
    };
    let Some(rec) = rec else {
        let looked = match want {
            Some("union") => "the routed task union",
            Some("native") => "the native record",
            _ => "the native record and the routed task union",
        };
        let way_on = match want {
            Some("union") if native.is_some() => format!("It stands in the native record: fab task show {rid} --ledger native"),
            Some("native") if legacy.is_some() => format!("It stands in the routed task union: fab task show {rid} --ledger union"),
            _ => format!("A task enters the native record with `fleet step {rid} --act TEXT --due WHEN`; `fab task list` shows what is open"),
        };
        return say.fail(1, &format!("fab task show: no record {rid} in {looked}. {way_on}"));
    };
    // Rehydrate cold-slimmed closed rows on demand so `fab task show` (text and --json) prints note, closed_reason, and comments whole.
    let rehydrated = if is_legacy {
        match union {
            Some(Ok(rows)) => match rows.full(&rid) {
                Ok(full) => full,
                Err(why) => return say.fail(2, &format!("fab task show: routed task union UNKNOWN: {why}")),
            },
            _ => None,
        }
    } else {
        match record.full(&rid) {
            Ok(full) => full,
            Err(why) => return say.fail(2, &format!("fab task show: native task record UNKNOWN: {why}")),
        }
    };
    let rec = rehydrated.as_ref().unwrap_or(rec);
    if switch(fields, "json") {
        let mut shown = if is_legacy { rec.clone() } else { shown_row(record, rec, now()) };
        if shown.get("comment_archives").and_then(Value::as_array).is_some_and(|a| !a.is_empty()) {
            shown.insert("comment_archives_read_with".into(), Value::from(format!("fab task history {rid} --json")));
        }
        emit_json(&mut say, fleetd_infra::json::encode(&shown));
    } else if is_legacy {
        say.out(&format!("{} [{}] {} (routed task union)", s(rec, "id"), s(rec, "status"), label(rec)));
        for key in ["owner", "priority", "project", "next", "note", "closed_reason"] {
            let value = s(rec, key);
            if !value.is_empty() { say.out(&format!("  {key:<13} {value}")); }
        }
    } else {
        let comment_limit = if switch(fields, "comments") || switch(fields, "all") {
            match flag(fields, "limit") {
                Some(v) => v.trim().parse::<usize>().ok().map(CommentView::Cut),
                None => Some(CommentView::All),
            }
        } else {
            None
        };
        let asked_all = comment_limit.is_some();
        let lines = show_lines_cut(record, rec, comment_limit);
        let whole = switch(fields, "whole") || asked_all;
        let (body, trailer) = if whole { (lines, String::new()) } else { show_short(s(rec, "id"), &lines) };
        for line in &body { say.out(line); }
        if !switch(fields, "json") {
            let routed = union.and_then(|u| u.as_ref().ok()).map(std::sync::Arc::as_ref);
            let freed_at = f(rec, "after_freed");
            let waits: Vec<String> = after::items_of(rec).into_iter()
                .map(|item| {
                    let state = after::state_of(item, s(rec, "after_repo"), &|id| after::row_in(record, routed, id), &|| fleetd_chat::whereheis::read(chat, now() as i64));
                    if freed_at.is_some() && item.starts_with("live:") && state == "not live yet" {
                        item.to_owned()
                    } else {
                        format!("{item} ({state})")
                    }
                })
                .collect();
            if !waits.is_empty() {
                match freed_at {
                    Some(at) => say.out(&format!("  waited for {}; free since {}", waits.join(", "), iso(at))),
                    None => say.out(&format!("  waits for {}", waits.join(", "))),
                }
            }
            if let Some(p) = obj(rec, "close_proposal") {
                say.out(&format!("  not closed: {} proposed {}; another expert of the project confirms with the same evidence", s(p, "by"), s(p, "reason")));
            }
        }
        if !trailer.is_empty() { say.out(&trailer); }
    }
    say
}

pub(crate) fn history(record: &Record, mut say: Say, fields: &Map<String, Value>, words: &[String], asker: &Asker) -> Say {
    let rid = match resolve_single_id(record, "history", words, "", asker) {
        Ok(rid) => rid,
        Err(msg) => return say.fail(2, &msg),
    };
    let hist = match record.history(&rid) {
        Ok(hist) => hist,
        Err(why) => return say.fail(1, &format!("fab task history: {why}")),
    };
    if hist.is_empty() { return say.fail(1, &format!("fab task: no record history {rid}")); }
    if switch(fields, "json") {
        emit_json(&mut say, fleetd_infra::json::encode(&hist));
        return say;
    }
    for h in &hist {
        say.out(&format!("{}  {:<9} {:<16} {}", iso(f(h, "at").unwrap_or(0.0)), s(h, "ev"), text::cut(s(h, "by"), 16), s(h, "note")));
    }
    say
}

pub(crate) fn rank(row: &Row, now: f64) -> (usize, f64, f64, &str) {
    let at = row.get("priority").and_then(Value::as_str).and_then(|p| PRIORITIES.iter().position(|r| *r == p));
    let clock = if crate::resident::offer::is_waiting(row, now).is_some() {
        crate::resident::offer::wait_end(row, now).unwrap_or(f64::INFINITY)
    } else {
        deadline(row).map_or(f64::INFINITY, |d| d.0)
    };
    (
        at.unwrap_or(PRIORITIES.len()),
        clock,
        // A routed row says when it was filed in its numeric `ts`.
        row.get("created").and_then(Value::as_f64).or_else(|| row.get("ts").and_then(Value::as_f64)).unwrap_or(0.0),
        s(row, "id"),
    )
}

pub fn tagged_project(row: &Row) -> Option<&str> {
    [s(row, "about"), s(row, "project")]
        .into_iter()
        .find(|p| !p.is_empty())
}

/// The rows a list shows, each with whether it is a native record: `keep`'s native rows (open ones, or all), then `keep`'s
/// routed ones. One line an id: a closed native record a routed row stands over is that row's.
/// native-only: the native half of the union, read with `legacy::routed` beside it
pub(crate) fn listed<'a>(record: &'a Record, fold: &'a crate::union::Rows, all: bool, keep: impl Fn(&'a Row) -> bool) -> Vec<(&'a Row, bool)> {
    let native = record.items(all).into_iter()
        .filter(|r| keep(r) && legacy::pick(Some(*r), fold.get(s(r, "id"))) == Home::Native)
        .map(|row| (row, true));
    let routed: Vec<(&str, &Row)> = if all { legacy::routed(fold, record).collect() } else { legacy::routed_open(fold, record).collect() };
    native.chain(routed.into_iter().map(|(_, row)| row).filter(|row| keep(row)).map(|row| (row, false))).collect()
}

pub(crate) fn list(
    record: &Record, mut say: Say, verb: &str, fields: &Map<String, Value>, words: &[String], caller: &Caller,
    union: Option<&Result<std::sync::Arc<crate::union::Rows>, String>>,
) -> Say {
    if let Some(word) = words.first() {
        return say.fail(2, &format!("fab task {verb}: unexpected {}\n{}", repr(word), task_usage()));
    }
    if fields.contains_key("since") {
        return say.fail(2, &format!("fab task {verb}: --since goes with fab task list --mine --moved"));
    }
    let project = flag(fields, "project");
    if switch(fields, "all_projects") {
        if let Some(p) = project {
            return say.fail(2, &format!("fab task {verb}: --project {p} and --all-projects name two different scopes and cannot be combined; pass --project {p} for that project's rows, or --all-projects for every project's"));
        }
    }
    if switch(fields, "evidence") {
        let narrowed: Vec<&str> = [
            ("--owner", fields.contains_key("owner")), ("--mine", switch(fields, "mine")),
            ("--project", project.is_some()), ("--all-projects", switch(fields, "all_projects")), ("--all", switch(fields, "all")),
        ].into_iter().filter_map(|(flag, on)| on.then_some(flag)).collect();
        if !narrowed.is_empty() {
            return say.fail(2, &format!("fab task list: --evidence counts the fold's ended rows and cannot be narrowed by {} — it answers the whole fold or nothing", narrowed.join(", ")));
        }
        return say.fail(2, "fab task list --evidence: this record is not bound to a task fold, so the count is UNKNOWN, not zero");
    }
    let owner = if switch(fields, "mine") {
        let Some(name) = caller.name else {
            return say.fail(2, &format!("fab task {verb} --mine: no seat key was proved on this call, so there is no 'mine'"));
        };
        Some(name)
    } else {
        flag(fields, "owner")
    };
    // A row keeps the project's word of its day: it is asked for, and named to whoever reads the JSON, by the name of today.
    let today = Today::of(record.root());
    let of = |r| tagged_project(r).map(|p| today.name(p));
    let project = project.filter(|_| !switch(fields, "all_projects")).map(|p| today.name(p));
    let all = switch(fields, "all");
    let words_raw = flag(fields, "words");
    let words_ask = words_raw.map(str::trim).filter(|s| !s.is_empty());
    let held = |row: &Row, word: &str| {
        ["title", "next", "criterion", "criteria"]
            .iter()
            .filter_map(|key| row.get(*key))
            .filter_map(|v| v.as_array().map_or_else(|| Some(std::slice::from_ref(v)), |a| Some(a.as_slice())))
            .flatten()
            .filter_map(Value::as_str)
            .any(|part| crate::brief::holds_word(part, word))
    };
    // The fold's rows that speak for their id (`legacy::routed`, the one rule every reader of both records asks), narrowed by
    // the same owner and project. The owner filter applies only after that, so a handoff's old owner cannot rediscover the
    // row through its obsolete union copy.
    let fold = match union {
        Some(Ok(rows)) => &**rows,
        Some(Err(why)) => return say.fail(2, &format!("fab task {verb}: the canonical task fold is UNKNOWN: {why}")),
        None => return say.fail(2, &format!("fab task {verb}: this record is not bound to a task fold, so the union tail is UNKNOWN, not absent")),
    };
    let front = record.root().join("fleetd-front");
    let seats = fleetd_seats::record::SameSeats::new(record.root(), &front);
    let matches_owner = |row: &Row, o: &str| seats.same(s(row, "owner"), o);
    let mut rows = listed(record, fold, all, |row| owner.is_none_or(|o| matches_owner(row, o)) && project.is_none_or(|p| of(row) == Some(p)));
    let now = now();
    if verb == "list" && words_raw.is_some() {
        let asked = words_raw.map(str::trim).unwrap_or_default();
        if asked.is_empty() {
            return say.fail(2, &format!("fab task {verb}: --words takes at least one word, not an empty string"));
        }
        let cut = fleetd_chat::askedbefore::cut_words(asked);
        // A word is dropped whole when the ask reader keeps NOTHING for it (a stop word, a path, an id, a number). Asking
        // the cutter per word — not comparing the raw word to the kept list — is exact whatever the case and whatever a
        // hyphen does: "RSpec" keeps "rspec", "next-step" keeps "next" and "step", "the" keeps nothing.
        let dropped: Vec<String> = asked.split_whitespace()
            .filter(|w| fleetd_chat::askedbefore::cut_words(w).is_empty())
            .map(str::to_owned)
            .collect();
        if !dropped.is_empty() {
            return say.fail(2, &format!("fab task {verb}: --words names {} the ask reader drops whole ({}), so it answers no row; ask with the words {} remain", dropped.len(), dropped.join(", "), if cut.is_empty() { "none".to_string() } else { cut.join(", ") }));
        }
        if cut.is_empty() {
            return say.fail(2, &format!("fab task {verb}: --words ({asked}) leaves no word after the ask reader's cut, so it answers no row"));
        }
        let mut kept: Vec<(&Row, bool)> = Vec::new();
        for &(row, native) in &rows {
            if cut.iter().all(|word| held(row, word)) {
                kept.push((row, native));
            }
        }
        rows = kept;
        if rows.is_empty() && !switch(fields, "json") {
            // None found says so in one line; under --json the empty answer is [], which the json branch below prints.
            let open = if all { "" } else { "open " };
            let whose = owner.map(|o| format!(" owned by {o}")).unwrap_or_default();
            say.out(&format!("no {open}records{whose} hold {}. {FIRST_RECORD}", asked));
            return say;
        }
    }
    if verb == "priorities" {
        rows.sort_by(|(a, _), (b, _)| rank(a, now).partial_cmp(&rank(b, now)).unwrap_or(std::cmp::Ordering::Equal));
    } else if switch(fields, "mine") {
        // Your late rows stand first, the longest late on top; the rest keep their order.
        rows.sort_by(|(a, _), (b, _)| crate::health::late_by(b, now).partial_cmp(&crate::health::late_by(a, now)).unwrap_or(std::cmp::Ordering::Equal));
    } else if verb == "list" && words_ask.is_some() {
        rows.sort_by(|(a, _), (b, _)| rank(a, now).partial_cmp(&rank(b, now)).unwrap_or(std::cmp::Ordering::Equal));
    }
    if !all {
        let shown: std::collections::BTreeSet<&str> = rows.iter().map(|(r, _)| s(r, "id")).collect();
        let native_hidden = record.items_where(closed).into_iter()
            .filter(|r| owner.is_none_or(|o| matches_owner(r, o)) && project.is_none_or(|p| of(r) == Some(p)))
            .filter(|r| legacy::pick(Some(r), fold.get(s(r, "id"))) == Home::Native && !shown.contains(s(r, "id")))
            .count();
        let routed_hidden = legacy::routed(fold, record)
            .filter(|(id, row)| !shown.contains(id) && owner.is_none_or(|o| matches_owner(row, o)) && project.is_none_or(|p| of(row) == Some(p)))
            .count();
        let left = native_hidden + routed_hidden;
        if left > 0 {
            say.err(&format!("{left} finished rows left out; --all shows them"));
        }
    }
    if let Some(word) = flag(fields, "limit") {
        let Ok(limit) = word.trim().parse::<usize>() else { return say.fail(2, &format!("fab task {verb}: --limit takes a whole number, not {word}")) };
        if rows.len() > limit {
            say.err(&format!("{} more row(s) not printed (--limit {limit})", rows.len() - limit));
            rows.truncate(limit);
        }
    } else if verb == "list" && words_ask.is_some() && rows.len() > 40 {
        say.err(&format!("{} more row(s) not printed (--limit N shows them)", rows.len() - 40));
        rows.truncate(40);
    }
    if switch(fields, "json") {
        let mut shown = Vec::with_capacity(rows.len());
        if all {
            let native_cold: Vec<(usize, &str)> = rows
                .iter()
                .enumerate()
                .filter(|&(_, &(r, native))| native && record.is_cold(s(r, "id")))
                .map(|(i, &(r, _))| (i, s(r, "id")))
                .collect();
            let routed_all: Vec<(usize, &str)> = rows
                .iter()
                .enumerate()
                .filter(|&(_, &(_, native))| !native)
                .map(|(i, &(r, _))| (i, s(r, "id")))
                .collect();
            let native_ids: Vec<&str> = native_cold.iter().map(|&(_, id)| id).collect();
            let native_full = match record.full_batch(&native_ids) {
                Ok(v) => v,
                Err(why) => return say.fail(2, &format!("fab task {verb}: native task record UNKNOWN: {why}")),
            };
            let routed_ids: Vec<&str> = routed_all.iter().map(|&(_, id)| id).collect();
            let routed_full = match fold.full_batch(&routed_ids) {
                Ok(v) => v,
                Err(why) => return say.fail(2, &format!("fab task {verb}: the canonical task fold is UNKNOWN: {why}")),
            };
            let mut ni = 0usize;
            let mut ri = 0usize;
            for (idx, &(r, native)) in rows.iter().enumerate() {
                if native {
                    if native_cold.get(ni).is_some_and(|&(k, _)| k == idx) {
                        match &native_full[ni] {
                            Some(full) => shown.push(shown_row(record, full, now)),
                            None => shown.push(shown_row(record, r, now)),
                        }
                        ni += 1;
                    } else {
                        shown.push(shown_row(record, r, now));
                    }
                } else {
                    match &routed_full[ri] {
                        Some(full) => shown.push(full.clone()),
                        None => shown.push(r.clone()),
                    }
                    ri += 1;
                }
            }
        } else {
            for &(r, native) in &rows {
                if native {
                    shown.push(shown_row(record, r, now));
                } else {
                    shown.push(r.clone());
                }
            }
        }
        shown.iter_mut().for_each(|row| today.row(row));
        if verb == "list" && !switch(fields, "comments") {
            let mut left = 0;
            for (row, &(r, native)) in shown.iter_mut().zip(&rows) {
                let ended = if native { closed(r) } else { !legacy::open(r) };
                let held = row.get("comments").and_then(Value::as_array).map_or(0, Vec::len);
                if ended && held > 0 {
                    row.remove("comments");
                    row.insert("comments_left_out".into(), Value::from(held));
                    left += 1;
                }
            }
            if left > 0 {
                say.err(&format!("the comments of {left} finished rows left out (comments_left_out counts them); --comments puts them in, `fab task show ID --comments` reads one row's"));
            }
        }
        emit_json(&mut say, fleetd_infra::json::encode(&shown));
        return say;
    }
    if rows.is_empty() {
        let open = if all { "" } else { "open " };
        let whose = owner.map(|o| format!(" owned by {o}")).unwrap_or_default();
        say.out(&format!("no {open}records{whose}. {FIRST_RECORD}"));
        return say;
    }
    let asked = !say.marks.is_empty();
    let marks = if asked { std::mem::take(&mut say.marks) } else {
        landed_marks(record.root(), &record.settings, rows.iter().filter(|&&(r, native)| if native { !closed(r) } else { legacy::open(r) }).map(|&(r, _)| r))
    };
    for &(rec, native) in &rows {
        if !native {
            let field = |key: &str| rec.get(key).filter(|v| truthy(v)).map(plain).unwrap_or_default();
            let dash = |v: String| if v.is_empty() { "-".to_owned() } else { v };
            say.out(&format!("{:<3} {:<12} {:<9} {:<16} {:<18} {:<36} {}{}{}",
                dash(field("priority")), dash(field("id")), dash(field("status")), text::cut(&field("owner"), 16), "-", next_cell(rec),
                landed_prefix(&marks, rec), intent_prefix(rec, &record.settings.work_default), text::cut(&field("title"), 70)));
            continue;
        }
        let id = s(rec, "id");
        let is_cold = all && record.is_cold(id);
        let shown = shown_state(record, rec, now);
        let rest = crate::actuator::standdown_rests_until(rec, now, crate::resident::idleassigned::STANDDOWN_LIFT_S);
        let d = if shown == STALE {
            "-".to_owned()
        } else if let Some(until) = rest {
            let stamp = iso(until);
            format!("rests until {}", stamp.get(5..16).unwrap_or(&stamp))
        } else if let Some(late) = crate::health::late_by(rec, now) {
            let due = iso(now - late);
            format!("LATE {} due {}", crate::clock::span(late as u64), due.get(5..10).unwrap_or(&due))
        } else if crate::resident::offer::is_waiting(rec, now).is_some() {
            match crate::resident::offer::wait_end(rec, now) {
                Some(at) => {
                    let stamp = iso(at);
                    format!("waits {}", stamp.get(5..16).unwrap_or(&stamp))
                }
                // A wait whose every item is a date already past is no wait: its due shows as today (the deadline
                // answers it). A wait on anything else — a date still ahead, or something with no date at all (a row,
                // a live commit) — reads "waits", never its past due, even beside a past `at:` item.
                None if crate::resident::offer::wait_over(rec, now) => deadline(rec).map(|(at, what)| {
                    let stamp = iso(at);
                    format!("{what} {}", stamp.get(5..16).unwrap_or(&stamp))
                }).unwrap_or_else(|| "-".into()),
                None => "waits".to_owned(),
            }
        } else {
            deadline(rec).map(|(at, what)| {
                let stamp = iso(at);
                format!("{what} {}", stamp.get(5..16).unwrap_or(&stamp))
            }).unwrap_or_else(|| "-".into())
        };
        let next_col = if is_cold {
            record.cold_next(id).unwrap_or("-").to_owned()
        } else {
            next_cell(rec)
        };
        let landed = if closed(rec) { "" } else { landed_prefix(&marks, rec) };
        let title_cell = format!("{landed}{}{}", intent_prefix(rec, &record.settings.work_default), list_title(rec));
        say.out(&format!("{:<3} {:<12} {:<9} {:<16} {:<18} {:<36} {}",
            nonempty(rec, "priority", "-"), id, shown, text::cut(s(rec, "owner"), 16), d, next_col,
            title_cell));
    }
    if verb == "list" {
        // --all changes which rows are shown, not which of them count as open.
        let (mut open, mut excluding) = (0usize, 0usize);
        for (row, _) in rows.into_iter().filter(|&(r, native)| !closed(r) && (native || !legacy::continued(r))) {
            open += 1;
            if !row.get("labels").and_then(Value::as_array)
                .is_some_and(|labels| labels.iter().any(|l| l.as_str() == Some(crate::settings::ROADMAP_LABEL))) {
                excluding += 1;
            }
        }
        say.out(&format!("{open} open, {excluding} excluding roadmap"));
    }
    say
}

pub(crate) fn next_cell(rec: &Row) -> String {
    let act = s(rec, "next").split_whitespace().collect::<Vec<_>>().join(" ");
    if act.is_empty() { "-".into() } else if act.chars().count() <= NEXT_CELL_CHARS { act } else { format!("{}…", text::cut(&act, NEXT_CELL_CHARS - 1)) }
}

pub(crate) fn list_title(rec: &Row) -> String {
    let title = s(rec, "title");
    if title.is_empty() || title == s(rec, "id") { String::new() } else { text::cut(title, LIST_TITLE_CHARS) }
}

pub(crate) fn intent_prefix(rec: &Row, default: &str) -> String {
    fleetd_infra::intent::prefix_map(rec, default)
}

/// What each open row's trunk commit reads as before its title, by sha: `[live <sha>] ` when the live release holds the
/// commit, else `[on main <sha>] `, which is all the record itself proves. It says a commit naming the row is there, not
/// that the row is met. git is asked once per checkout, and only for commits not yet judged against this release; a
/// commit or release git cannot read is never called live.
pub(crate) fn landed_marks<'a>(root: &Path, settings: &Settings, rows: impl Iterator<Item = &'a Row>) -> std::collections::BTreeMap<String, String> {
    let live = fleetd_seats::duty::live_release_commit(root);
    let mut by_repo: std::collections::BTreeMap<&str, Vec<&str>> = Default::default();
    for (repo, sha) in rows.filter_map(crate::finished::trunk_commit) { by_repo.entry(repo).or_default().push(sha); }
    if let Some(live) = live.as_deref() {
        for repo in by_repo.keys() {
            crate::commitproof::out_set_warm(Path::new(repo), live);
        }
    }
    let git = crate::git::Git { timeout: settings.lanes.git_timeout };
    let mut marks = std::collections::BTreeMap::new();
    for (repo, shas) in by_repo {
        // The commits of this checkout the live release lacks.
        let lacked = std::cell::OnceCell::new();
        for &sha in &shas {
            let on_live = live.as_deref().is_some_and(|live| {
                let ancestor = fleetd_infra::revlist_cache::is_ancestor(Path::new(repo), sha, live, || {
                    lacked.get_or_init(|| {
                        let not_live = format!("^{live}");
                        let args: Vec<&str> = ["rev-list"].into_iter().chain(shas.iter().copied()).chain([not_live.as_str(), "--"]).collect();
                        let ran = git.run(Path::new(repo), &args);
                        ran.ok().then(|| ran.out.lines().map(str::to_owned).collect::<std::collections::HashSet<_>>()).ok_or(ran.err)
                    }).as_ref().map(|lacked| !lacked.contains(sha)).map_err(Clone::clone)
                }).unwrap_or(false);
                ancestor && crate::commitproof::taken_out_at(Path::new(repo), sha, live) == Some(false)
            });
            marks.insert(sha.to_owned(), format!("[{} {}] ", if on_live { "live" } else { "on main" }, &sha[..10]));
        }
    }
    marks
}

/// The mark `landed_marks` gives this row, or nothing.
fn landed_prefix<'m>(marks: &'m std::collections::BTreeMap<String, String>, rec: &Row) -> &'m str {
    crate::finished::trunk_commit(rec).and_then(|(_, sha)| marks.get(sha)).map_or("", String::as_str)
}

pub(crate) fn label(rec: &Row) -> String {
    let title = s(rec, "title");
    if !title.is_empty() && title != s(rec, "id") { title.to_owned() } else { format!("next: {}", nonempty(rec, "next", "not named")) }
}

pub(crate) fn obj<'a>(rec: &'a Row, key: &str) -> Option<&'a Row> {
    rec.get(key)
        .and_then(Value::as_object)
        .filter(|o| !o.is_empty())
}

pub(crate) const STALE: &str = "abandoned(stale)";

pub(crate) fn shown_state(record: &Record, rec: &Row, now: f64) -> String {
    let state = s(rec, "state");
    if s(rec, "kind") != "task" || !matches!(state, "open" | "active" | "late") {
        return state.to_owned();
    }
    if record.settings.stale_days > 0.0 && now >= stale_at(record, rec) {
        return STALE.to_owned();
    }
    if state == "late" { "open".to_owned() } else { state.to_owned() }
}

/// When an open task row turns stale: `tasks.stale_days` past the last time it was spoken for (0 turns the clock off:
/// `shown_state` asks this only when it is on).
pub(crate) fn stale_at(record: &Record, rec: &Row) -> f64 {
    spoken_at(rec) + record.settings.stale_days * 86_400.0
}

/// The last time a row was spoken for: its filing, its newest comment, its newest observation (a seat's, or a commit on
/// the trunk naming it: fleetd-gates land meter `trunk_cites`), or its last add (`fleet step` reopens a row by adding it
/// again). A claim, a handoff or a clock move is bookkeeping, not a word on the work, so it never counts.
pub(crate) fn spoken_at(rec: &Row) -> f64 {
    let comments = rec.get("comments").and_then(Value::as_array).into_iter().flatten()
        .filter_map(|c| c.get("at").or_else(|| c.get("ts")).and_then(Value::as_f64));
    let observed = obj(rec, "observed").and_then(|o| f(o, "ts"));
    let added = matches!(s(rec, "ev"), "add" | "comment" | "observed").then(|| f(rec, "at")).flatten();
    [f(rec, "created"), observed, added].into_iter().flatten().chain(comments).fold(0.0, f64::max)
}

/// A row as a reader shows it: `state` is `shown_state`, and the state the record holds rides beside it as `recorded_state`
/// when the two differ.
pub(crate) fn shown_row(record: &Record, rec: &Row, now: f64) -> Row {
    let mut row = rec.clone();
    let shown = shown_state(record, rec, now);
    if shown != s(rec, "state") {
        row.insert("recorded_state".into(), Value::from(s(rec, "state")));
        row.insert("state".into(), Value::from(shown));
    }
    row
}

/// When the time a row's `--recheck` set comes: its last touch plus that. A checked goal's is its round's ([`round_at`]).
pub(crate) fn recheck_at(rec: &Row) -> Option<f64> {
    if matches!(s(rec, "state"), "met" | "orphaned") { return None; }
    let recheck = f(rec, "recheck_s").filter(|r| *r != 0.0)?;
    (!has_check(rec)).then(|| f(rec, "touched").unwrap_or(0.0) + recheck)
}

pub(crate) fn deadline(rec: &Row) -> Option<(f64, &'static str)> {
    let state = s(rec, "state");
    if closed(rec) || matches!(state, "met" | "orphaned") {
        return None;
    }
    let mut cands: Vec<(f64, &'static str)> = Vec::new();
    if state != "late" {
        if let Some(due) = f(rec, "due") { cands.push((due, "due")); }
        cands.extend(recheck_at(rec).map(|at| (at, "stale")));
    }
    if let Some(at) = round_at(rec) { cands.push((at, "round")); }
    cands.into_iter().min_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(b.1)))
}

pub(crate) fn round_at(rec: &Row) -> Option<f64> {
    if closed(rec) || matches!(s(rec, "state"), "met" | "orphaned") { return None; }
    let recheck = f(rec, "recheck_s").filter(|r| *r != 0.0)?;
    has_check(rec).then(|| f(rec, "touched").unwrap_or(0.0) + recheck)
}

/// Python's %g for the numbers a row carries: whole numbers without a point (see [`fleetd_infra::pyjson::num_word`]).
pub(crate) use fleetd_infra::pyjson::num_word as g;

pub(crate) fn show_lines(record: &Record, rec: &Row) -> Vec<String> {
    show_lines_cut(record, rec, None)
}

pub(crate) enum CommentView {
    All,
    Cut(usize),
}

/// `comment_view` is the `--comments [--limit N]` view; `None` is the plain show's last `show_comment_count`.
pub(crate) fn show_lines_cut(record: &Record, rec: &Row, comment_view: Option<CommentView>) -> Vec<String> {
    let now = now();
    let shown = shown_state(record, rec, now);
    let state = shown.as_str();
    let priority = s(rec, "priority");
    let head = format!("{} [{}] {}{}", s(rec, "id"), state, intent_prefix(rec, &record.settings.work_default), label(rec));
    let mut out = vec![
        head,
        format!("  owner     {}{}", s(rec, "owner"), if priority.is_empty() { String::new() } else { format!("  priority {priority}") }),
    ];
    if let Some(asked) = crate::fromoutside::asked_line(record.root(), rec) {
        out.push(format!("  asked     {asked}"));
    }
    let rest = crate::actuator::standdown_rests_until(rec, now, crate::resident::idleassigned::STANDDOWN_LIFT_S);
    if let Some(until) = rest {
        let reason = rec.get("standdown").and_then(Value::as_object)
            .and_then(|sd| sd.get("reason")).and_then(Value::as_str).map(str::trim).filter(|t| !t.is_empty());
        out.push(format!("  rests     until {}{}", iso(until), reason.map_or(String::new(), |r| format!(": {r}"))));
    }
    if !s(rec, "lander").is_empty() {
        out.push(format!("  lander    {}", s(rec, "lander")));
    }
    if let Some(line) = crate::resident::lookrun::look_words(rec) {
        out.push(format!("  look      {line}"));
    }
    if !closed(rec) && fleetd_seats::duty::live_release_commit(record.root()).is_some()
        && landed_marks(record.root(), &record.settings, std::iter::once(rec)).values().any(|m| m.starts_with("[on main"))
    {
        out.push("  look      landed, look owed: not in the live version yet".into());
    }
    let waiting = crate::resident::offer::is_waiting(rec, now).is_some();
    let clock_cell = if state == STALE {
        format!("stopped ({state})")
    } else if waiting {
        match (deadline(rec), crate::resident::offer::wait_end(rec, now)) {
            (Some((at, _)), _) if at > now => format!("wakes somebody at {} if nothing else did", iso(at)),
            (_, Some(end)) => format!("its wait ends {}", iso(end)),
            (Some((at, _)), None) => format!("nobody is woken: its clock ran out {}", iso(at)),
            (None, _) => format!("stopped ({state})"),
        }
    } else {
        deadline(rec).map_or(format!("stopped ({state})"), |(at, what)| format!("{what} at {}", iso(at)))
    };
    out.extend([
        format!("  next      {}", nonempty(rec, "next", "not named")),
        format!("  due       {}", if state == STALE { "none".to_owned() } else if waiting { "none while it waits; its backstop is the clock below".to_owned() } else { f(rec, "due").map_or("none".into(), |d| format!("{} ({})", iso(d), ago(now - d))) }),
        format!("  recheck   {}", f(rec, "recheck_s").filter(|r| *r != 0.0).map_or("none".into(), |r| format!("every {}", ago(-r).replace(" from now", "")))),
        format!("  clock     {clock_cell}"),
    ]);
    if let Some(ids) = crate::brief::stored_same_shape(rec) {
        out.push(format!("  shape     same shape: {ids}"));
    }
    let dropped = s(rec, "dropped_because");
    if !dropped.trim().is_empty() {
        out.push(format!("  dropped   {dropped}"));
    }
    let waits = s(rec, "waits_for").trim();
    if !waits.is_empty() {
        out.push(format!("  waits-for {waits}"));
    }
    if let Some(c) = obj(rec, "check") {
        let (bar, repo) = (obj(c, "bar"), s(c, "repo"));
        out.push(format!("  check     {}  bar {}{}{}", s(c, "cmd"), bar.map_or("", |b| s(b, "op")),
            g(bar.and_then(|b| f(b, "value")).unwrap_or(0.0)), if repo.is_empty() { String::new() } else { format!("  repo {repo}") }));
        if !s(c, "host").is_empty() {
            out.push(format!("  host      {}  (host-bound: every round runs there, or records RED)", s(c, "host")));
        }
        for path in c.get("inputs").and_then(Value::as_array).into_iter().flatten() {
            out.push(format!("  input     {}", path.as_str().unwrap_or("")));
        }
    }
    if let Some(r) = obj(rec, "round") {
        let pass = r.get("pass") == Some(&Value::Bool(true));
        let what = match f(r, "metric") {
            Some(m) => format!("{} vs {}", g(m), r.get("bar").map(plain).unwrap_or_default()),
            None => s(r, "why").to_owned(),
        };
        let rounds = rec.get("rounds").and_then(Value::as_u64).unwrap_or(0);
        out.push(format!("  last      round {rounds} {} {what} at {}", if pass { "PASS" } else { "FAIL" }, iso(f(r, "at").unwrap_or(0.0))));
        if !s(r, "next_bar").is_empty() {
            out.push(format!("  next bar  {} proposed (accept: fab goal revise {} --bar '{}')", s(r, "next_bar"), s(rec, "id"), s(r, "next_bar")));
        }
    }
    for (key, word) in [("criteria", "criterion"), ("refs", "ref      ")] {
        for item in rec.get(key).and_then(Value::as_array).into_iter().flatten() {
            out.push(format!("  {word} {}", plain(item)));
        }
    }
    for (key, word) in [("continues", "continues"), ("slowed", "slowed   ")] {
        if rec.get(key).is_some_and(truthy) {
            out.push(format!("  {word} {}", plain(&rec[key])));
        }
    }
    if let Some(t) = obj(rec, "told") {
        out.push(format!("  told      {} at {}", plain(t.get("why").unwrap_or(&Value::Null)), iso(f(t, "at").unwrap_or(0.0))));
    }
    if let Some(l) = obj(rec, "led") {
        out.push(format!("  lead      {} at {} ({})", nonempty(l, "lead", "UNREAD"), iso(f(l, "at").unwrap_or(0.0)), nonempty(l, "how", "?")));
    }
    if let Some(p) = obj(rec, "paged") {
        if p.get("held").is_some_and(truthy) {
            out.push(format!("  phone     held at {}: {}", iso(f(p, "at").unwrap_or(0.0)), plain(&p["held"])));
        } else {
            let delivered = match p.get("delivered") {
                Some(Value::Bool(true)) => "delivered",
                Some(Value::Bool(false)) => "undelivered",
                _ => "sending",
            };
            out.push(format!("  paged     {} at {}, {delivered}", plain(p.get("why").unwrap_or(&Value::Null)), iso(f(p, "at").unwrap_or(0.0))));
        }
    }
    if let (Some(qa), false) = (obj(rec, "qa_close"), closed(rec)) {
        if obj(rec, "close_proposal").is_some() {
            out.push(format!("  QA        not closed: {}; the project lead's close with the proposed reason is the check", s(qa, "why")));
        } else {
            let (command, who) = qa_remedy(s(rec, "id"));
            out.push(format!("  QA        not closed: {}; {who}: `{command}`", s(qa, "why")));
        }
    }
    if let Some(o) = obj(rec, "observed") {
        let marks = landed_marks(record.root(), &record.settings, std::iter::once(rec));
        out.push(format!("  {} by {}: {}{}", rank_word(o), s(o, "by"), landed_prefix(&marks, rec), s(o, "evidence")));
    }
    if let Some(c) = obj(rec, "closed") {
        out.push(format!("  closed    {state}, {} by {}: {}", rank_word(c), s(c, "by"), s(c, "why")));
        if closed(rec) {
            if let Some(look) = c.get("look").and_then(Value::as_object) {
                match s(look, "state") {
                    crate::close_proposal::ENDED_LOOK_OWED => {
                        if let Some(dropped) = crate::close_proposal::look_drop_line(rec, now) {
                            out.push(format!("  look      {dropped}"));
                        } else if let Some(ev) = crate::close_proposal::look_event(rec) {
                            let label = if crate::close_proposal::look_event_ready(rec) { "event came" } else { "waits for" };
                            out.push(format!(
                                "  look      {} (by {}, {label}: {}, due {})",
                                crate::close_proposal::ENDED_LOOK_OWED,
                                s(look, "by"),
                                ev,
                                iso(f(look, "due_by").unwrap_or(0.0))
                            ));
                        } else {
                            out.push(format!(
                                "  look      {} (by {}, due {})",
                                crate::close_proposal::ENDED_LOOK_OWED,
                                s(look, "by"),
                                iso(f(look, "due_by").unwrap_or(0.0))
                            ));
                        }
                    }
                    crate::close_proposal::ENDED_LOOK_DROPPED => {
                        let line = crate::close_proposal::look_drop_line(rec, now)
                            .unwrap_or_else(|| "dropped from owed looks after 30 days without event".into());
                        out.push(format!("  look      {line}"));
                    }
                    "looked" => out.push(format!(
                        "  look      looked by {} at {}",
                        s(look, "looked_by"),
                        iso(f(look, "looked_at").unwrap_or(0.0))
                    )),
                    _ => {}
                }
            }
        }
    }
    if !closed(rec) {
        if let Some(rw) = obj(rec, "reopened_wrong_end") {
            out.push(format!("  reopened  wrong end by {}, opened by {}: {}", s(rw, "closed_by"), s(rw, "by"), s(rw, "reason")));
        }
    }
    if let Some(u) = obj(rec, "closed_unverified") {
        out.push(format!("  unverified {} (by {})", nonempty(u, "why", "closed on prose"), nonempty(u, "by", "unknown")));
    }
    let archive = crate::archive::Archive::of(&record.settings);
    out.extend(crate::archive::summary_line(rec, archive.dir.as_deref()).map(|l| l[2..].to_owned()));
    out.extend(comment_lines(record, rec, comment_view));
    let rounds = rec.get("rounds").and_then(Value::as_u64).unwrap_or(0);
    let rev = rec.get("rev").and_then(Value::as_u64).filter(|r| *r != 0).unwrap_or(1);
    out.push(format!("  rev {rev}, {rounds} round{}", if rounds == 1 { "" } else { "s" }));
    out
}

fn show_short(id: &str, lines: &[String]) -> (Vec<String>, String) {
    /// What the row is, whose, what comes next, and every line that says where it stands or why it is not closed.
    const KEPT: [&str; 19] = [
        "owner", "asked", "rests", "next", "due", "waits-for", "criterion", "check", "last", "slowed", "QA", "measured",
        "ruled", "said", "closed", "look", "reopened", "unverified", "dropped",
    ];
    let newest = lines.iter().rposition(|l| l.starts_with("  comment   "));
    let comments = lines.iter().find_map(|l| l.strip_prefix("  comments ")?.split(' ').next()?.parse::<usize>().ok()).unwrap_or(0);
    let archived = lines.iter().any(|l| l.contains(" archived off the row in "));
    // A waiting row has no due: the clock line is then the one that says when somebody wakes for it.
    let waiting = lines.iter().any(|l| l.starts_with("  due       none while it waits"));
    let (mut out, mut rest) = (Vec::new(), Vec::<&str>::new());
    if comments > 1 || archived { rest.push("older comments"); }
    for (i, line) in lines.iter().enumerate() {
        let key = line.trim_end();
        let word = key.split_whitespace().next().unwrap_or("");
        let most = match word {
            _ if Some(i) == newest => super::SHOW_SHORT_COMMENT,
            "comment" | "comments" => continue,
            "criterion" => usize::MAX,
            "due" if key.split_whitespace().nth(1) == Some("none") => continue,
            "clock" if waiting => super::SHOW_SHORT_LINE,
            _ if i == 0 || KEPT.contains(&word) => super::SHOW_SHORT_LINE,
            _ => {
                if !word.is_empty() && !rest.contains(&word) { rest.push(word); }
                continue;
            }
        };
        out.push(if key.chars().count() > most { format!("{}…", text::cut(key, most - 1)) } else { key.to_owned() });
    }
    let every = if comments > 1 { format!("; all {comments} comments: --comments") } else { String::new() };
    (out, format!("the rest ({}): fab task show {id} {}{every}", rest.join(", "), super::SHOW_WHOLE_WORD))
}

/// The comments a row carries, in order, with text.
fn row_comments(rec: &Row) -> Vec<&Row> {
    rec.get("comments").and_then(Value::as_array).into_iter().flatten()
        .filter_map(Value::as_object).filter(|c| c.get("text").is_some_and(truthy)).collect()
}

fn comment_lines(record: &Record, rec: &Row, view: Option<CommentView>) -> Vec<String> {
    let all = row_comments(rec);
    if all.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    match view {
        None => {
            let shown = record.settings.show_comment_count.min(all.len());
            let door = if rec.get("comment_archives").and_then(Value::as_array).is_none_or(Vec::is_empty) { "; all: --json" } else { "" };
            out.push(format!("  comments {} (last {shown} shown{door})", all.len()));
            for c in &all[all.len() - shown..] {
                out.push(format!("  comment   {} {}: {}", nonempty(c, "by", "unknown"), iso(f(c, "at").unwrap_or(0.0)), plain(&c["text"])));
            }
        }
        Some(CommentView::All) => {
            out.push(format!("  comments {} (all shown)", all.len()));
            for c in &all {
                out.push(format!("  comment   {} {}: {}", nonempty(c, "by", "unknown"), iso(f(c, "at").unwrap_or(0.0)), plain(&c["text"])));
            }
        }
        Some(CommentView::Cut(n)) => {
            let shown = n.min(all.len());
            let back = all.len() - shown;
            out.push(format!("  comments {} (--limit {shown})", all.len()));
            for c in &all[all.len() - shown..] {
                out.push(format!("  comment   {} {}: {}", nonempty(c, "by", "unknown"), iso(f(c, "at").unwrap_or(0.0)), plain(&c["text"])));
            }
            if back > 0 {
                out.push(format!("  {back} more comment(s) not printed (--limit {shown}); the count above counts every one."));
            }
        }
    }
    out
}

/// A member as Python's `%s` prints it, for the strings and numbers rows carry.
pub(crate) fn plain(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => "None".into(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        other => other.to_string(),
    }
}
