//!   tick `after-free`  every `tasks.after.look_s`: each held row all of whose items have ENDED is stamped `after_freed`, and the
//!   starter is woken for the row's owner at once (event `task.freed`), its own clock left as it is.
//!
//! The row keeps `after_freed` and, from its first lane claim, helper or claim after that, `after_begun`: `fleet q lane-fill`
//! says from the two how long freed work waits ([`freed_line`]).
//!
//! ENDED: the row is closed (or done, archived, abandoned), or its close is proposed with a commit cited (the close door proved
//! it). A comment that says so ends nothing. A `live:` commit has ended when the live release holds it, the reading
//! `liveseen` takes. A blocker nobody can read has not ended.

use super::offer::RowMap;
use super::{mount_row_watch, row_ended, tell_once, values, Rows, Tell};
use fleetd_bones::clock::Outcome;
use fleetd_bones::Bones;
use serde_json::{Map, Value};
use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;

pub const TICK: &str = "timer:kernel:tick:after-free";
pub const LOOK_S: &str = "tasks.after.look_s";
pub const LOOK_S_DEFAULT: f64 = 60.0;
/// The event a stamp posts, its data the row's owner as `seat`.
pub const FREED: &str = "task.freed";

/// Stamps one row free, at the instant given.
pub type Free = Arc<dyn Fn(&str, f64) -> Result<(), String> + Send + Sync>;

pub struct Binds {
    pub rows: Rows,
    pub free: Free,
    pub tell: Tell,
}

/// The items `row` waits for, as written.
pub(crate) fn items_of(row: &Map<String, Value>) -> Vec<&str> {
    row.get("after").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).collect()
}

/// Whether the blocker `row` has ended (module doc).
pub(crate) fn ended(row: &Map<String, Value>) -> bool {
    if row_ended(row) {
        return true;
    }
    fleetd_bones::seat_passes::lifecycle::close_proposal_stands(row, crate::clock::now())
        && row.get("close_proposal").and_then(|p| p.get("reason")).and_then(Value::as_str).is_some_and(|reason| {
            let reason = reason.trim_start();
            !reason.starts_with("met-by ") && !reason.starts_with("measured ") && crate::text::commit_cited(reason)
        })
}

/// An `at:STAMP` item's instant, epoch seconds, when `STAMP` is one stamp this reads ([`crate::clock::parse_stamp`]).
pub(crate) fn at_instant(item: &str) -> Option<f64> {
    crate::clock::parse_stamp(item.strip_prefix("at:")?)
}

/// How `item` of a waiting row reads now, for `fab task show`.
pub(crate) fn state_of(item: &str, row_of: &dyn Fn(&str) -> Option<Map<String, Value>>) -> String {
    if item.starts_with("live:") {
        return "not live yet".into();
    }
    if let Some(at) = at_instant(item) {
        return if crate::clock::now() >= at { "ended".into() } else { format!("waits until {}", crate::clock::iso(at)) };
    }
    match row_of(item) {
        None => "unknown".into(),
        Some(row) if ended(&row) => "ended".into(),
        Some(row) => ["state", "status"].iter().find_map(|k| row.get(*k).and_then(Value::as_str)).unwrap_or("open").to_owned(),
    }
}

/// Row `id` as a task verb reads it: the native record's or the routed union's, by `legacy::pick`.
pub(crate) fn row_in(record: &crate::record::Record, union: Option<&crate::union::Rows>, id: &str) -> Option<Map<String, Value>> {
    let (native, routed) = (record.get(id), union.and_then(|u| u.get(id)));
    match crate::legacy::pick(native, routed) {
        crate::legacy::Home::Native => native.cloned(),
        crate::legacy::Home::Legacy => routed.cloned(),
        crate::legacy::Home::Absent => None,
    }
}

/// `sha` as the checkout at `cwd` reads it: (the full commit, the repository that holds it).
pub(crate) fn full_sha(cwd: Option<&str>, sha: &str) -> Option<(String, String)> {
    let cwd = Path::new(cwd?);
    let git = crate::git::Git { timeout: std::time::Duration::from_secs(30) };
    let commit = format!("{sha}^{{commit}}");
    let full = git.run(cwd, &["rev-parse", "--verify", "--quiet", "--end-of-options", &commit]);
    let dir = git.run(cwd, &["rev-parse", "--path-format=absolute", "--git-common-dir"]);
    (full.ok() && dir.ok()).then(|| (full.out.trim().to_owned(), dir.out.trim().to_owned()))
}

/// The asked words as the row stores them, or why not. `me` is the row being changed (None for a new one), `row_of` reads
/// any row, `full_sha` resolves a commit in the caller's checkout to (full sha, that repository).
/// Returns the items and the repository the `live:` ones are read in.
pub(crate) fn asked(
    me: Option<&str>,
    words: &[&str],
    row_of: &dyn Fn(&str) -> Option<Map<String, Value>>,
    full_sha: &dyn Fn(&str) -> Option<(String, String)>,
) -> Result<(Vec<String>, Option<String>), String> {
    let (mut items, mut repo) = (Vec::new(), None);
    let mut unknown = Vec::new();
    for word in words.iter().map(|w| w.trim()) {
        let item = if let Some(stamp) = word.strip_prefix("at:") {
            let at = crate::clock::parse_stamp(stamp)
                .ok_or_else(|| format!("--after {word}: want a stamp this reads, as 2026-12-27T09:00 or 2026-12-27"))?;
            format!("at:{}", crate::clock::iso(at))
        } else if let Some(sha) = word.strip_prefix("live:") {
            let Some((full, at)) = full_sha(sha) else {
                return Err(format!("--after {word}: no such commit in the checkout this was asked from"));
            };
            repo = Some(at);
            format!("live:{full}")
        } else if crate::verbs::full_task_id(word) {
            if Some(word) == me {
                return Err(format!("--after {word}: a row cannot wait for itself"));
            }
            if row_of(word).is_none() {
                unknown.push(word.to_owned());
            }
            word.to_owned()
        } else {
            return Err(format!("--after {word}: want a full row id (task/N), live:SHA or at:STAMP"));
        };
        if !items.contains(&item) {
            items.push(item);
        }
    }
    if !unknown.is_empty() {
        return Err(format!("--after names no such row: {}", unknown.join(", ")));
    }
    if let Some(me) = me {
        let (mut seen, mut walk) = (BTreeSet::new(), items.iter().map(|i| vec![i.clone()]).collect::<Vec<_>>());
        while let Some(path) = walk.pop() {
            let at = path.last().cloned().unwrap_or_default();
            if at == me {
                return Err(format!("--after would close a circle: {me} waits for {}", path.join(" waits for ")));
            }
            if !seen.insert(at.clone()) {
                continue;
            }
            let Some(row) = row_of(&at).filter(|r| !ended(r) && r.get("after_freed").is_none_or(Value::is_null)) else { continue };
            for next in items_of(&row) {
                let mut longer = path.clone();
                longer.push(next.to_owned());
                walk.push(longer);
            }
        }
    }
    Ok((items, repo))
}

/// Whether `row` is held by what it waits for: the one block reader ([`fleetd_bones::row_block::after_wait`]), read where the resident reads it.
pub fn waiting(row: &Map<String, Value>) -> bool {
    fleetd_bones::row_block::after_wait(row).is_some()
}

/// The open rows that wait and whose items have all ended; `is_live` answers for a `live:` commit of a repository.
pub(crate) fn freeable(rows: &RowMap, now: f64, is_live: &dyn Fn(&str, &str) -> bool) -> Vec<String> {
    let mut out = Vec::new();
    for (id, row) in rows {
        let items = items_of(row);
        if items.is_empty() || row_ended(row) || row.get("after_freed").is_some_and(|v| !v.is_null()) {
            continue;
        }
        let repo = row.get("after_repo").and_then(Value::as_str).unwrap_or("");
        let done = items.iter().all(|item| match item.strip_prefix("live:") {
            Some(sha) => !repo.is_empty() && is_live(repo, sha),
            // An `at:STAMP` item has ended when its moment has come: the hold ends by itself.
            None if item.starts_with("at:") => at_instant(item).is_some_and(|at| now >= at),
            None => rows.get(*item).is_some_and(|b| ended(b)),
        });
        if done {
            out.push(id.clone());
        }
    }
    out
}

/// Whether the live release holds `sha` of `repo`; a commit git cannot read is never called live.
fn is_live(global: &Path, repo: &str, sha: &str) -> bool {
    let Some(live) = fleetd_seats::duty::live_release_commit(global) else { return false };
    let git = crate::git::Git { timeout: std::time::Duration::from_secs(30) };
    fleetd_infra::revlist_cache::is_ancestor(Path::new(repo), sha, &live, || {
        let ran = git.run(Path::new(repo), &["merge-base", "--is-ancestor", sha, &live]);
        match ran.code {
            0 => Ok(true),
            1 => Ok(false),
            _ => Err(ran.err),
        }
    })
    .unwrap_or(false)
}

/// Writes on a freed `row` that somebody began it, once; false where there is nothing to write.
pub(crate) fn begin(row: &mut Map<String, Value>, now: f64) -> bool {
    let owed = row.get("after_freed").is_some_and(|v| !v.is_null()) && row.get("after_begun").is_none_or(Value::is_null);
    if owed {
        row.insert("after_begun".into(), Value::from(now));
    }
    owed
}

/// The one line of `fleet q lane-fill` on freed work, from the rows' own stamps. `because` says why an open freed row nobody
/// began still waits. A row that ended with no start stamp is UNKNOWN, neither begun nor waiting.
pub(crate) fn freed_line(rows: &RowMap, now: f64, because: &dyn Fn(&str, &Map<String, Value>) -> String) -> String {
    let at = |row: &Map<String, Value>, key: &str| row.get(key).and_then(Value::as_f64);
    let (mut freed, mut begun, mut unknown) = (0u64, 0u64, 0u64);
    let mut longest: Option<(f64, &str, &Map<String, Value>)> = None;
    for (id, row) in rows {
        let Some(free) = at(row, "after_freed") else { continue };
        let started = at(row, "after_begun");
        let ended = row_ended(row);
        if now - free <= 86_400.0 {
            freed += 1;
            begun += u64::from(started.is_some_and(|s| s - free <= 3600.0));
            unknown += u64::from(started.is_none() && ended);
        }
        if started.is_none() && !ended && longest.is_none_or(|(waited, ..)| now - free > waited) {
            longest = Some((now - free, id, row));
        }
    }
    let mut out = format!("freed work: {freed} freed in 24 h");
    if freed > 0 {
        let known = freed - unknown;
        let percent = (begun * 100 + known / 2).checked_div(known).map_or_else(|| "UNKNOWN".to_owned(), |p| p.to_string());
        out.push_str(&format!(", {begun} begun within an hour ({percent} percent)"));
        if unknown > 0 {
            out.push_str(&format!(", {unknown} UNKNOWN (ended with no start stamp)"));
        }
    }
    match longest {
        None => out.push_str(", longest wait now: none"),
        Some((waited, id, row)) => {
            let minutes = (waited.max(0.0) / 60.0) as u64;
            out.push_str(&format!(", longest wait now: {id} {}:{:02}, because {}", minutes / 60, minutes % 60, because(id, row)));
        }
    }
    out
}

/// Mount the tick.
pub fn mount(bones: &Bones, global: &Path, binds: Binds) -> Result<(), String> {
    let global = global.to_path_buf();
    let Binds { rows, free, tell } = binds;
    let poster = bones.poster();
    let look = |global: &Path| crate::settings::number(&values(global), LOOK_S, LOOK_S_DEFAULT, 1.0, 1_000_000.0).unwrap_or(LOOK_S_DEFAULT);
    mount_row_watch(
        bones,
        TICK,
        "each open task row that waits for rows or live commits is stamped free once all of them have ended, so the starter takes it at its next look",
        look(&global),
        move |_root, now, told| {
            let look_s = look(&global);
            let rows = match rows() {
                Ok(r) => r,
                Err(why) => return (look_s, Outcome::Failed(format!("the task rows did not read ({why})"))),
            };
            let due = freeable(&rows, now, &|repo, sha| is_live(&global, repo, sha));
            let stamp = |id: &String| {
                free(id, now)?;
                let owner = rows.get(id).and_then(|row| row.get("owner")).and_then(Value::as_str).unwrap_or("");
                poster.post(FREED, id, serde_json::json!({"seat": owner}))
            };
            let failed: Vec<String> = due.iter().filter_map(|id| stamp(id).err().map(|why| format!("{id}: {why}"))).collect();
            let fyi_failed: Vec<String> = due.iter().filter_map(|id| {
                let owner = rows.get(id).and_then(|row| row.get("owner")).and_then(Value::as_str).unwrap_or("");
                if owner.is_empty() {
                    return None;
                }
                let key = format!("after-free/{id}");
                let text = format!("[FYI] {id} is free: BLOCKER ended");
                tell_once(&tell, told, owner, &text, key, id).err()
            }).collect();
            let all_failed = failed.into_iter().chain(fyi_failed).collect::<Vec<_>>();
            match (due.is_empty(), all_failed.is_empty()) {
                (true, _) => (look_s, Outcome::Unchanged),
                (false, true) => (look_s, Outcome::Changed),
                (false, false) => (look_s, Outcome::Failed(all_failed.join("; "))),
            }
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn rows(list: Value) -> RowMap {
        list.as_object().unwrap().iter().map(|(id, row)| (id.clone(), Arc::new(row.as_object().unwrap().clone()))).collect()
    }

    #[test]
    fn a_row_is_freed_only_once_every_blocker_has_ended() {
        let sha = "0123456789abcdef0123456789abcdef01234567";
        let mut all = json!({
            "task/1": {"state": "open", "comments": [{"by": "seat-a", "text": "DONE, landed"}]},
            "task/2": {"state": "open", "close_proposal": {"by": "seat-a", "at": 1.0, "reason": "all of it is done"}},
            "task/3": {"state": "open", "after": ["task/1"]},
            "task/4": {"state": "open", "after": ["task/1", "task/2"]},
            "task/5": {"state": "open", "after": ["task/9"]},
            "task/6": {"state": "open", "after": [format!("live:{sha}")], "after_repo": "/r"},
            "task/7": {"state": "open", "after": ["at:2099-12-26T00:00:00Z"]},
            "task/8": {"state": "open", "after": ["at:not-a-stamp"]},
        });
        let none = |_: &str, _: &str| false;
        let now = 1_800_000_000.0;
        assert!(freeable(&rows(all.clone()), now, &none).is_empty(), "a comment, a proposal with no commit and a missing row end nothing");
        assert!(freeable(&rows(all.clone()), now, &none).is_empty(), "an at: moment still ahead, and a stamp no one can read, hold their rows");
        all["task/1"]["state"] = json!("done");
        assert_eq!(freeable(&rows(all.clone()), now, &none), ["task/3"]);
        all["task/2"]["close_proposal"]["reason"] = json!(format!("landed {sha}: the line shows"));
        assert_eq!(freeable(&rows(all.clone()), now, &none), ["task/3", "task/4"]);
        all["task/3"]["after_freed"] = json!(5.0);
        all["task/7"]["after"] = json!(["at:2000-01-01T00:00:00Z"]);
        all["task/9"] = json!({"state": "open"});
        assert_eq!(
            freeable(&rows(all), now, &|repo, got| repo == "/r" && got == sha),
            ["task/4", "task/6", "task/7"],
            "an at: hold ends by itself at its moment"
        );
    }

    #[test]
    fn freed_work_is_counted_from_the_rows_own_stamps_and_a_missing_one_is_unknown() {
        let why = |id: &str, _: &Map<String, Value>| format!("{id} has no place");
        let now = 200_000.0;
        assert_eq!(freed_line(&rows(json!({})), now, &why), "freed work: 0 freed in 24 h, longest wait now: none");
        let all = rows(json!({
            "task/1": {"state": "done", "after_freed": now - 9000.0, "after_begun": now - 8000.0},
            "task/2": {"state": "open", "after_freed": now - 9000.0, "after_begun": now - 100.0},
            "task/3": {"state": "done", "after_freed": now - 9000.0},
            "task/4": {"state": "open", "after_freed": now - 7500.0},
            "task/5": {"state": "open", "after_freed": now - 90_000.0},
        }));
        assert_eq!(
            freed_line(&all, now, &why),
            "freed work: 4 freed in 24 h, 1 begun within an hour (33 percent), 1 UNKNOWN (ended with no start stamp), longest wait now: task/5 25:00, because task/5 has no place"
        );
    }

    #[test]
    fn a_circle_and_an_unknown_row_are_refused_with_the_rows_named() {
        let all = rows(json!({"task/1": {"state": "open"}, "task/2": {"state": "open", "after": ["task/1"]}, "task/3": {"state": "open", "after": ["task/2"]}}));
        let row_of = |id: &str| all.get(id).map(|r| r.as_ref().clone());
        let no_sha = |_: &str| None;
        assert_eq!(
            asked(Some("task/1"), &["task/3"], &row_of, &no_sha).unwrap_err(),
            "--after would close a circle: task/1 waits for task/3 waits for task/2 waits for task/1"
        );
        assert_eq!(asked(Some("task/1"), &["task/7", "task/8"], &row_of, &no_sha).unwrap_err(), "--after names no such row: task/7, task/8");
        assert!(asked(None, &["7"], &row_of, &no_sha).is_err());
        assert_eq!(asked(Some("task/3"), &["task/1", "task/1"], &row_of, &no_sha).unwrap().0, ["task/1"]);
    }
}
