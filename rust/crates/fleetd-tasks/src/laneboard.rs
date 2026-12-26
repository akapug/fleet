//! Each lane's worktree, branch, commits, dirty count, land verdict and last-said line ride the full lane read
//! (`lane_census::seat_rows(..., full=true)`), joined by agent id through [`LaneGrader`] without duplicating duty 10's
//! `/proc`+transcript liveness count. An unbound grader leaves the land half UNKNOWN (`on_main: null`), never guessed.

use crate::lane_ledger::{self, SessionShells, Shell};
use crate::settings::Settings;
use crate::Tasks;
use fleetd_infra::duty::CliAnswer;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

/// The lane ledger's read, bound by the front's composition (duty 8 may not depend on duty 10: planner->bones and
/// hooks->tasks is a cycle). `fleetd_planner::Planner::lanes_reader` is this exact type. ONE reader carries both halves of
/// the census (the running rows and the session's shells) — never bound beside a second `shells` reader, which would be a
/// second instrument over one `/proc`+transcript table, free to disagree with the first.
pub type LanesReader = Arc<dyn Fn(&Value) -> Value + Send + Sync>;

pub type LaneGrader = Arc<dyn Fn(&str, &Value) -> (Vec<crate::record::Row>, Option<String>) + Send + Sync>;

const SOURCE: &str = "its session's subagent transcripts";

/// `fleet q lanes [--seat S] [--json]`'s usage.
const USAGE: &str = "usage: fleet q lanes [--seat S] [--json]\n\
  A seat's lane board: the head count, shell listing, and each lane's worktree, branch, commits, dirty count, land\n\
  verdict and last-said line, read from its session's subagent transcripts and the one live census the spawn door counts.\n\
  --seat S   the seat to read (the caller's own seat is the default)\n\
  --json     the whole read as one JSON document";

/// One `fleet q lanes` call.
pub fn command(tasks: &Tasks, _st: &Settings, args: &[String], caller: Option<&str>) -> CliAnswer {
    if crate::argv::asks_help(args) {
        return CliAnswer::out(0, USAGE.split('\n').map(str::to_owned).collect());
    }
    let (mut seat, mut json_out) = (None, false);
    let mut rest = args.iter().peekable();
    while let Some(token) = rest.next() {
        match token.as_str() {
            "--json" if !json_out => json_out = true,
            "--seat" if seat.is_none() && rest.peek().is_some_and(|n| !n.starts_with('-')) => {
                seat = rest.next().map(|s| s.to_owned())
            }
            _ => {
                return CliAnswer::refuse(
                    2,
                    format!("fleet q lanes: unknown or incomplete argument {}", crate::text::repr(token)),
                )
            }
        }
    }
    let seat = seat.or_else(|| caller.filter(|c| !c.is_empty()).map(str::to_owned));
    let Some(seat) = seat else {
        return CliAnswer::out(
            0,
            vec!["lanes: name a seat (--seat S); the caller's seat is the default when fleet q knows who asked".to_owned()],
        );
    };
    let Some(reader) = tasks.lanes_reader() else {
        return CliAnswer::refuse(
            1,
            format!("lanes: UNKNOWN (no lane census is bound on this front, so {seat}'s session cannot be read)"),
        );
    };
    let keys = Keys::of(tasks.root());
    let now = crate::clock::now();
    let memo = keys.memo(&seat, now);
    let payload = memo.as_ref().and_then(|m| m.transcript.clone()).map_or_else(
        || Value::Object(Map::new()),
        |t| json!({"transcript_path": t}),
    );
    let got = reader(&payload);
    let got = if let Some(grader) = tasks.lane_grader() {
        let (graded, why) = grader(&seat, &payload);
        grade_rows(&got, &graded, why)
    } else {
        got
    };
    let hookless = hookless_dispatch(tasks, &seat, now);
    let (head, doc) = render_with_hookless(&seat, &got, &memo, now, &keys, hookless.as_ref());
    if json_out {
        return CliAnswer::out(0, vec![fleetd_infra::pyjson::dumps_value(&doc, None, true)]);
    }
    let mut lines = vec![head];
    lines.extend(rows_lines(&got));
    CliAnswer::out(0, lines)
}

/// Dispatch-row running/stale counts for a hookless seat whose harness runs no fleet hook host
/// (bounded by `hookless.row_stale_factor` via `fleetd_bones::seat_passes::hookless::stale_dispatch_queue`).
struct HooklessReading {
    running: usize,
    stale: usize,
    why: Option<String>,
}

fn seat_is_hookless(tasks: &Tasks, seat: &str) -> bool {
    let seats_dir = tasks.state_root().join("seats");
    if !seats_dir.is_dir() {
        return false;
    }
    let reg = fleetd_seats::record::Register::new(seats_dir.clone(), seats_dir);
    let Ok(members) = reg.members() else {
        return false;
    };
    let Some(rec) = members.get(seat) else {
        return false;
    };
    let rec_map = serde_json::to_value(rec)
        .ok()
        .and_then(|v| v.as_object().cloned());
    let harness = rec_map
        .as_ref()
        .and_then(|m| m.get("harness"))
        .and_then(Value::as_str)
        .unwrap_or("");
    !harness.is_empty() && fleetd_seats::recipe::hookless(harness, rec_map.as_ref())
}

fn hookless_dispatch(tasks: &Tasks, seat: &str, now: f64) -> Option<HooklessReading> {
    if !seat_is_hookless(tasks, seat) {
        return None;
    }
    let bones_settings = fleetd_bones::settings::Settings::load(tasks.root())
        .unwrap_or_else(|_| fleetd_bones::settings::Settings::defaults());
    let rows: Vec<Value> = match tasks.with_dispatch_rows(|r| r.values().cloned().collect()) {
        Ok(v) => v,
        Err(_) => return None,
    };
    let part = fleetd_bones::seat_passes::hookless::stale_dispatch_queue(
        &rows,
        seat,
        now,
        &bones_settings,
    );
    let why = (!part.unaged.is_empty()).then(|| part.unaged.join("; "));
    Some(HooklessReading {
        running: part.running.len(),
        stale: part.stale.len(),
        why,
    })
}

/// Join the census's rows with the branch-first grading's (`lane_census::seat_rows`'s FULL read), by agent id. The census
/// owns each row's liveness and the grading owns its land half; where the grading did not read, or names no such agent,
/// the census's row stands alone and its land half stays UNKNOWN (and so `on_main` null). The census's rows keep their
/// order and count: the grading adds nothing to the board and removes nothing from it.
fn grade_rows(got: &Value, graded: &[crate::record::Row], why: Option<String>) -> Value {
    let mut out = got.clone();
    let Some(rows) = out.get_mut("rows").and_then(Value::as_array_mut) else { return out };
    let by_id: HashMap<&str, &crate::record::Row> = graded.iter().filter_map(|r| r.get("agent").and_then(Value::as_str).map(|id| (id, r))).collect();
    for row in rows.iter_mut() {
        let Some(id) = row.get("agent").and_then(Value::as_str) else { continue };
        let Some(from) = by_id.get(id) else { continue };
        // Only the full-read lane columns cross: the census's `running` is duty 10's ONE verdict, so the grader never
        // overwrites it. A null on the graded side says "no read answered" and is left alone rather than clobbering.
        for key in [
            "state", "landed_tip", "landed_on", "landed_why", "tip", "branch", "branch_tip", "branch_tip_name",
            "commits", "ahead", "placed", "common", "git_unknown", "state_why",
            "worktree", "exists", "label", "row", "age_min", "dirty", "dirty_files",
            "last_say", "last_say_age_s", "last_say_read",
        ] {
            if let (Some(v), Some(obj)) = (from.get(key).filter(|v| !v.is_null()), row.as_object_mut()) {
                obj.insert(key.to_owned(), v.clone());
            }
        }
    }
    // The grading's own unread reason rides beside the census's, so a reader sees which half did not answer.
    if let (Some(why), Some(obj)) = (why, out.as_object_mut()) {
        obj.insert("graded_why".into(), json!(why));
    }
    out
}

struct Keys {
    slots_dir: PathBuf,
    memo_s: f64,
    first_commit_min: f64,
}

impl Keys {
    fn of(root: &std::path::Path) -> Keys {
        // The same no-follow read duty 10's settings loader uses (`fleetd_infra::fs::read_no_follow`, O_NOFOLLOW): a
        // symlinked settings.json is refused rather than followed, and an unreadable document falls back to the defaults.
        let doc = fleetd_infra::fs::read_no_follow(&root.join("settings.json"), 16 << 20, false)
            .ok()
            .and_then(|(bytes, _)| fleetd_infra::json::decode::<Value>(&bytes).ok())
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default();
        let number = |key: &str, default: f64| doc.get(key).and_then(Value::as_f64).unwrap_or(default);
        let raw_slots_dir = doc
            .get("planner.slots_dir")
            .and_then(Value::as_str)
            .map_or(".state", str::trim);
        let slots_dir = if raw_slots_dir.is_empty()
            || raw_slots_dir.starts_with('/')
            || raw_slots_dir.contains(['\\', '\0'])
            || std::path::Path::new(raw_slots_dir)
                .components()
                .any(|c| !matches!(c, std::path::Component::Normal(_) | std::path::Component::CurDir))
        {
            ".state"
        } else {
            raw_slots_dir
        };
        Keys { slots_dir: root.join(slots_dir), memo_s: number("stopguard.slots_memo_s", 300.0), first_commit_min: number("lane_ledger.first_commit_min", 20.0) }
    }

    fn memo(&self, seat: &str, now: f64) -> Option<Memo> {
        let path = crate::laneboard::memo_path(&self.slots_dir, seat);
        let (bytes, _) = fleetd_infra::fs::read_no_follow(&path, 65_536, false).ok()?;
        let doc: Value = fleetd_infra::json::decode(&bytes).ok()?;
        if !fleetd_infra::json::py_eq_int(doc.get("v"), 1) || doc["seat"].as_str().map(str::to_lowercase) != Some(seat.to_lowercase()) {
            return None;
        }
        let at = doc["at"].as_f64()?;
        if !(0.0..self.memo_s).contains(&(now - at)) {
            return None;
        }
        Some(Memo {
            running: doc["alive"].as_i64().or_else(|| doc["running"].as_i64()),
            effective: doc["effective"].as_i64(),
            at,
            transcript: doc["subagents"]["transcript_path"].as_str().filter(|t| !t.is_empty()).map(str::to_owned),
        })
    }
}

/// One seat's fresh memo, as the readers check and the census payload read it.
struct Memo {
    running: Option<i64>,
    effective: Option<i64>,
    at: f64,
    transcript: Option<String>,
}

fn memo_path(dir: &std::path::Path, seat: &str) -> PathBuf {
    let safe: String = seat.to_lowercase().chars().filter(|c| c.is_alphanumeric() || matches!(c, '-' | '_')).collect();
    dir.join(format!("stopguard-slots-{}.json", if safe.is_empty() { "seat" } else { &safe }))
}

/// The head line and the `--json` document, from the one reader's answer (`{live, rows?, shells?, why?, shells_why?}`): the
/// rows and the shell half BOTH ride `got` (one census, one table). An unread session is
/// `lanes of <seat>: UNKNOWN (<source> did not read: <why>)`; a shell half that did not read is `shells UNKNOWN (<why>)` on
/// the head and `{own: [], why}` in the listing — never a confident zero.
#[cfg(test)]
fn render(seat: &str, got: &Value, memo: &Option<Memo>, now: f64, keys: &Keys) -> (String, Value) {
    render_with_hookless(seat, got, memo, now, keys, None)
}

fn render_with_hookless(
    seat: &str,
    got: &Value,
    memo: &Option<Memo>,
    now: f64,
    keys: &Keys,
    hookless: Option<&HooklessReading>,
) -> (String, Value) {
    let deadline = keys.first_commit_min as i64;
    let rows: Vec<crate::record::Row> = got["rows"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|r| r.as_object().cloned())
        .collect();
    let shells_why = got["shells_why"].as_str().map(str::to_owned);
    let shells = build_shells(got, shells_why);
    let published = memo.as_ref().and_then(|m| m.running.map(|r| (r, m.effective)));
    let use_published = got["why"].is_string()
        && published.is_some()
        && (hookless.is_some() || memo.as_ref().is_none_or(|m| m.transcript.is_none()));
    let (head, why) = match (got["why"].as_str(), hookless) {
        (Some(_), _) if use_published => {
            let (run, eff) = published.expect("checked above");
            let file = memo_path(&keys.slots_dir, seat);
            let source = file.file_name().and_then(|n| n.to_str()).unwrap_or("stopguard-slots");
            let of = eff.map_or_else(String::new, |e| format!(" of {e}"));
            (format!("lanes of {seat}: {run}{of} running, read from {source}"), Value::Null)
        }
        (Some(_), Some(h)) => {
            let stale = if h.stale > 0 {
                format!(", {} stale past the age bound", h.stale)
            } else {
                String::new()
            };
            let note = h.why.as_deref().map_or_else(String::new, |w| format!("; {w}"));
            (
                format!(
                    "lanes of {seat}: no hook: {} running (dispatch){stale} (its harness runs no fleet hook host, so no session is known here){note}",
                    h.running
                ),
                Value::Null,
            )
        }
        (Some(why), None) => (
            format!("lanes of {seat}: UNKNOWN ({SOURCE} did not read: {why})"),
            json!(why),
        ),
        (None, _) => {
            let counts = lane_ledger::counts(&rows, Some(&shells));
            (
                format!("lanes of {seat}: {counts}, read from {SOURCE}, deadline {deadline}m for a first commit"),
                Value::Null,
            )
        }
    };
    let listed: Vec<Value> = rows
        .iter()
        .map(|r| {
            let mut out = Value::Object(r.clone());
            if let Some(obj) = out.as_object_mut() {
                obj.insert("on_main".into(), json!(lane_ledger::on_main(r)));
            }
            out
        })
        .collect();
    let running_val = match (got["why"].as_str(), hookless) {
        (Some(_), _) if use_published => json!(published.expect("checked above").0),
        (Some(_), Some(h)) => json!(h.running),
        _ => running(got, &rows, &shells),
    };
    let mut doc = json!({
        "seat": seat, "at": now, "deadline_min": deadline, "why": why,
        "rows": listed, "session_shells": lane_ledger::shells_json(&shells, now),
        "running": running_val,
        "readers": readers(seat, got, running_val.as_i64(), memo, now),
    });
    if let (Some(h), Some(obj)) = (hookless, doc.as_object_mut()) {
        let (run, sources) = if use_published {
            (json!(published.expect("checked above").0), "stopguard-slots")
        } else {
            (json!(h.running), "dispatch")
        };
        obj.insert(
            "hookless".into(),
            json!({"running": run, "stale": h.stale, "sources": sources, "why": h.why}),
        );
    }
    (head, doc)
}

/// The [`SessionShells`] the four `_shells_for` owes build, from the shell half's list: the census dropped shells older
/// than the live harness, sorted each shell's pids, and split proved owners from unproven (a search that could not read)
/// from young pending ones. `work`/`own_work` ride the session's OWN shells only, from [`own_work`].
fn build_shells(got: &Value, why: Option<String>) -> SessionShells {
    if let Some(why) = why {
        return SessionShells::unread(why);
    }
    let list = got["shells"].as_array();
    let mut out = SessionShells::default();
    for s in list.into_iter().flatten() {
        let shell = Shell {
            id: s["id"].as_str().unwrap_or_default().to_owned(),
            pids: s["pids"].as_array().map_or_else(Vec::new, |p| p.iter().filter_map(Value::as_i64).collect()),
            started: s["started"].as_f64(),
            work: false,
        };
        let owner = s["owner"].as_str().map(PathBuf::from);
        match lane_ledger::classify(owner.as_deref(), s["unproven"].as_bool().unwrap_or(false)) {
            lane_ledger::ShellFate::Own => out.own.push(shell),
            lane_ledger::ShellFate::Unproven => out.unknown.push(shell),
            lane_ledger::ShellFate::Pending => out.pending.push(shell),
            lane_ledger::ShellFate::Lane => {}
        }
    }
    for shell in &mut out.own {
        shell.work = own_work(&shell.pids);
        out.own_work += i64::from(shell.work);
    }
    out
}

pub fn own_work(pids: &[i64]) -> bool {
    own_work_under(pids, std::path::Path::new("/proc"))
}

/// [`own_work`] against `root` instead of the host `/proc`. The copied-prefix census passes the table it already walks.
pub fn own_work_under(pids: &[i64], root: &std::path::Path) -> bool {
    use fleetd_seats::census::{ProcFs, RealProc};
    let proc = RealProc { root: root.to_path_buf() };
    for &raw_pid in pids {
        let Ok(pid) = i32::try_from(raw_pid) else { continue };
        if pid <= 0 {
            continue;
        }
        let Ok(Some(stat)) = proc.stat(pid) else { continue };
        if stat.comm == "Z" || stat.comm == "X" {
            continue;
        }
        let argv = match proc.file(pid, "cmdline") {
            Ok(bytes) => cmdline(&bytes),
            Err(_) => return true, // an unreadable argv proves no waiter: WORK
        };
        if argv.iter().any(|w| w.contains("shell-snapshots/snapshot-bash-")) {
            continue; // the harness's idle wrapper, not work
        }
        if fleetd_seats::wake::waiters::words(&argv).is_none() {
            return true;
        }
    }
    false
}

/// A cmdline's NUL-separated words.
fn cmdline(bytes: &[u8]) -> Vec<String> {
    bytes.split(|b| *b == 0).filter(|w| !w.is_empty()).map(|w| String::from_utf8_lossy(w).into_owned()).collect()
}

/// This read's `N running` for `--json`: the whole running total, or UNKNOWN (null) when an unproven shell, an unread
/// session or an unread process table keeps the head a lower bound or the whole read UNKNOWN.
fn running(got: &Value, rows: &[crate::record::Row], shells: &SessionShells) -> Value {
    if got["why"].is_string() || shells.why.is_some() || !shells.unknown.is_empty() {
        return Value::Null;
    }
    json!(lane_ledger::running_total(rows, Some(shells)))
}

fn readers(seat: &str, got: &Value, lanes_running: Option<i64>, memo: &Option<Memo>, now: f64) -> Value {
    let r = lane_ledger::readers(
        seat,
        lanes_running,
        got["live"]["live"].as_i64(),
        memo.as_ref().and_then(|m| m.running).zip(memo.as_ref().map(|m| m.at)),
        now,
    );
    json!({"agree": r.agree, "says": r.says, "lanes": r.lanes, "fold": r.fold, "memo": r.memo, "memo_age_s": r.memo_age_s})
}

/// The lane rows the read carried, one line each with liveness and any full-read details (branch, worktree, commits,
/// dirty count, land verdict, and last-said line) joined from the lane grader.
fn rows_lines(got: &Value) -> Vec<String> {
    got["rows"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|r| {
            let word = match r["running"].as_bool() {
                Some(true) => "running",
                Some(false) => "ended",
                None => "running UNKNOWN",
            };
            let mut parts = Vec::new();
            if let Some(state) = r["state"].as_str().filter(|s| !s.is_empty()) {
                parts.push(state.to_owned());
            }
            if let Some(branch) = r["branch"].as_str().filter(|s| !s.is_empty()) {
                parts.push(format!("branch {branch}"));
            }
            if let Some(tree) = r["worktree"].as_str().filter(|s| !s.is_empty()) {
                let leaf = tree.rsplit('/').next().unwrap_or(tree);
                parts.push(format!("wt {leaf}"));
            }
            if let Some(commits) = r["commits"].as_u64() {
                parts.push(format!("{commits} commit(s)"));
            }
            if let Some(dirty) = r["dirty"].as_u64() {
                parts.push(format!("{dirty} dirty"));
            }
            if let Some(tip) = r["landed_tip"].as_str().filter(|s| !s.is_empty()) {
                let short: String = tip.chars().take(10).collect();
                parts.push(format!("landed {short}"));
            }
            if let Some(say) = r["last_say"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
                let one_line: String = say.split_whitespace().collect::<Vec<_>>().join(" ");
                let clipped: String = one_line.chars().take(60).collect();
                parts.push(format!("said \"{clipped}\""));
            }
            let tail = if parts.is_empty() {
                String::new()
            } else {
                format!(" ({})", parts.join(", "))
            };
            format!("  lane {}: {word}{tail}", r["agent"].as_str().unwrap_or("?"))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memo_uses_python_equality_for_version() {
        let dir = std::env::temp_dir().join(format!("laneboard-memo-v1-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let keys = Keys { slots_dir: dir.clone(), memo_s: 300.0, first_commit_min: 20.0 };
        let path = memo_path(&dir, "lead");
        for v in [json!(1), json!(1.0), json!(true)] {
            let doc = json!({"v": v, "seat": "Lead", "at": 95.0, "running": 2, "subagents": {"transcript_path": "/t"}});
            std::fs::write(&path, doc.to_string()).unwrap();
            let m = keys.memo("lead", 100.0);
            assert!(m.is_some(), "v {v} must be accepted");
            assert_eq!(m.unwrap().running, Some(2));
        }
        for v in [json!("1"), json!(false), json!(2)] {
            let doc = json!({"v": v, "seat": "Lead", "at": 95.0, "running": 2, "subagents": {"transcript_path": "/t"}});
            std::fs::write(&path, doc.to_string()).unwrap();
            assert!(keys.memo("lead", 100.0).is_none(), "v {v} must be rejected");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn memo_refuses_symlink() {
        let dir = std::env::temp_dir().join(format!("laneboard-memo-sym-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let keys = Keys { slots_dir: dir.clone(), memo_s: 300.0, first_commit_min: 20.0 };
        let target = dir.join("real.json");
        let doc = json!({"v": 1, "seat": "lead", "at": 95.0, "running": 2, "subagents": {"transcript_path": "/t"}});
        std::fs::write(&target, doc.to_string()).unwrap();
        std::os::unix::fs::symlink(&target, memo_path(&dir, "lead")).unwrap();
        let got = keys.memo("lead", 100.0);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(got.is_none(), "Keys::memo must refuse symlinked memo file");
    }
}

#[cfg(test)]
mod hardening_w3_tests {
    use super::*;

    #[test]
    fn keys_of_rejects_traversal_and_absolute_slots_dir() {
        let outer = std::env::temp_dir().join(format!("g5-laneboard-w3-slots-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&outer);
        let root = outer.join("root");
        let outside = outer.join("outside");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let doc = json!({
            "v": 1,
            "seat": "lead",
            "at": 95.0,
            "running": 2,
            "subagents": {"transcript_path": "/t"}
        });
        std::fs::write(memo_path(&outside, "lead"), doc.to_string()).unwrap();

        std::fs::write(
            root.join("settings.json"),
            json!({"planner.slots_dir": "../outside"}).to_string(),
        )
        .unwrap();
        assert!(
            Keys::of(&root).memo("lead", 100.0).is_none(),
            "relative traversal planner.slots_dir must not escape root"
        );

        std::fs::write(
            root.join("settings.json"),
            json!({"planner.slots_dir": outside.to_string_lossy()}).to_string(),
        )
        .unwrap();
        let escaped_abs = Keys::of(&root).memo("lead", 100.0);
        let _ = std::fs::remove_dir_all(&outer);
        assert!(
            escaped_abs.is_none(),
            "absolute planner.slots_dir must not escape root"
        );
    }

    #[test]
    fn own_work_rejects_non_positive_and_u32_overflow_pids() {
        let wrapped_self = (1_i64 << 32) + i64::from(std::process::id());
        let shell = Shell {
            id: "s1".to_owned(),
            pids: vec![wrapped_self],
            started: None,
            work: false,
        };
        assert!(
            !own_work(&shell.pids),
            "own_work must not truncate out-of-range i64 pid into a live process id"
        );
    }
}

/// Falsifier: drop the derivation and this reads `None` for `on_main` on a lane main provably holds.
#[test]
fn a_landed_lane_reaches_the_board_as_on_main_naming_the_trunk_and_tip() {
    const TIP: &str = "abcdef1234567890abcdef1234567890abcdef12";
    let keys = Keys { slots_dir: PathBuf::from("/nope"), memo_s: 300.0, first_commit_min: 20.0 };
    // One row already graded by the full read: a proved ancestor, so the branch's tip is on the trunk named here.
    let got = json!({"rows": [{
        "agent": "a-lane", "running": false, "lane": true, "state": "landed",
        "landed_tip": TIP, "landed_on": "main", "landed_why": "branch lane/qwen", "tip": TIP,
    }], "live": {"live": 1}});
    let (_head, doc) = render("lead", &got, &None, 1_700_000_000.0, &keys);
    let row = doc["rows"][0].clone();
    assert_eq!(row["on_main"], json!(true), "a proved ancestor is on main: {row}");
    assert_eq!(row["landed_tip"], json!(TIP), "the tip that reached main is named: {row}");
    assert_eq!(row["landed_on"], json!("main"), "the trunk it landed on is named: {row}");
}

#[test]
fn an_ungraded_lane_is_on_main_null_never_false_and_a_proved_negative_is_false() {
    let keys = Keys { slots_dir: PathBuf::from("/nope"), memo_s: 300.0, first_commit_min: 20.0 };
    let got = json!({"rows": [
        {"agent": "a-ended", "running": false, "lane": true, "state": "ended without landing"},
        {"agent": "a-unknown", "running": true, "lane": true},
    ], "live": {"live": 2}});
    let (_head, doc) = render("lead", &got, &None, 1_700_000_000.0, &keys);
    let ended = &doc["rows"][0];
    let unknown = &doc["rows"][1];
    assert_eq!(ended["on_main"], json!(false), "a proved non-ancestor is off main: {ended}");
    assert!(unknown.get("on_main").is_none_or(Value::is_null), "an ungraded lane stays UNKNOWN: {unknown}");
}

#[test]
fn the_grading_adds_only_the_land_half_and_leaves_an_unnamed_row_unknown() {
    let got = json!({"rows": [
        {"agent": "a-lane", "running": false, "lane": true, "state": null},
        {"agent": "a-ungraded", "running": true, "lane": true},
    ]});
    let graded: Vec<crate::record::Row> = vec![json!({"agent": "a-lane", "state": "landed", "landed_tip": "abc123",
                                                     "landed_on": "main", "running": true})
        .as_object().unwrap().clone()];
    let out = grade_rows(&got, &graded, None);
    assert_eq!(out["rows"].as_array().map(Vec::len), Some(2), "the grading adds no row: {out}");
    let lane = &out["rows"][0];
    assert_eq!(lane["state"], json!("landed"), "the graded land half crossed: {lane}");
    assert_eq!(lane["landed_tip"], json!("abc123"), "{lane}");
    assert_eq!(lane["running"], json!(false), "the census owns `running`, the grading never overwrites it: {lane}");
    let unnamed = &out["rows"][1];
    assert!(unnamed.get("landed_tip").is_none_or(Value::is_null), "an unnamed row keeps UNKNOWN: {unnamed}");
    // An unread grading rides beside the rows rather than replacing them.
    let out = grade_rows(&got, &[], Some("settings unread".into()));
    assert_eq!(out["rows"].as_array().map(Vec::len), Some(2), "{out}");
    assert_eq!(out["graded_why"], json!("settings unread"), "{out}");
}

#[test]
fn full_read_columns_join_and_render_on_text_and_json() {
    let got = json!({"rows": [{"agent": "a-lane", "running": true, "lane": true}], "live": {"live": 1}});
    let graded: Vec<crate::record::Row> = vec![json!({
        "agent": "a-lane",
        "worktree": "/work/repo-wt/fix",
        "exists": true,
        "branch": "lane/fix-1",
        "commits": 2,
        "dirty": 3,
        "state": "working",
        "last_say": "all tests green"
    })
    .as_object()
    .unwrap()
    .clone()];
    let merged = grade_rows(&got, &graded, None);
    let lines = rows_lines(&merged);
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0].contains("branch lane/fix-1"), "{lines:?}");
    assert!(lines[0].contains("wt fix"), "{lines:?}");
    assert!(lines[0].contains("2 commit(s)"), "{lines:?}");
    assert!(lines[0].contains("3 dirty"), "{lines:?}");
    assert!(lines[0].contains("said \"all tests green\""), "{lines:?}");
    let keys = Keys { slots_dir: PathBuf::from("/nope"), memo_s: 300.0, first_commit_min: 20.0 };
    let (_head, doc) = render("lead", &merged, &None, 1_700_000_000.0, &keys);
    assert_eq!(doc["rows"][0]["worktree"], json!("/work/repo-wt/fix"));
    assert_eq!(doc["rows"][0]["dirty"], json!(3));
    assert_eq!(doc["rows"][0]["last_say"], json!("all tests green"));
    assert!(doc.get("not_read").is_none(), "stale not_read stub must be absent: {doc}");
}

#[test]
fn hookless_seat_laneboard_renders_dispatch_counts_under_row_stale_factor() {
    let keys = Keys { slots_dir: PathBuf::from("/nope"), memo_s: 300.0, first_commit_min: 20.0 };
    let got = json!({"why": "no live session"});
    let now = 1_800_003_000.0;
    let rows = vec![
        json!({"status": "open", "recipient": "hookless-seat", "lane": "l-edge", "ts": 1_800_000_000.0, "deadline_s": 1000}),
        json!({"status": "open", "recipient": "hookless-seat", "lane": "l-fresh", "ts": 1_800_002_500.0, "deadline_s": 1000}),
    ];
    let s3 = fleetd_bones::settings::Settings::defaults();
    let p3 = fleetd_bones::seat_passes::hookless::stale_dispatch_queue(&rows, "hookless-seat", now, &s3);
    let h3 = HooklessReading { running: p3.running.len(), stale: p3.stale.len(), why: None };
    let (head3, doc3) = render_with_hookless("hookless-seat", &got, &None, now, &keys, Some(&h3));
    assert!(head3.contains("no hook: 1 running (dispatch), 1 stale past the age bound"), "{head3}");
    assert_eq!(doc3["running"], json!(1));
    assert_eq!(doc3["hookless"]["stale"], json!(1));

    let mut m4 = Map::new();
    m4.insert("hookless.row_stale_factor".into(), json!(4));
    let s4 = fleetd_bones::settings::Settings::from_values(m4).unwrap();
    let p4 = fleetd_bones::seat_passes::hookless::stale_dispatch_queue(&rows, "hookless-seat", now, &s4);
    let h4 = HooklessReading { running: p4.running.len(), stale: p4.stale.len(), why: None };
    let (head4, doc4) = render_with_hookless("hookless-seat", &got, &None, now, &keys, Some(&h4));
    assert!(head4.contains("no hook: 2 running (dispatch)"), "{head4}");
    assert!(!head4.contains("stale past the age bound"), "{head4}");
    assert_eq!(doc4["running"], json!(2));
    assert_eq!(doc4["hookless"]["stale"], json!(0));
}

#[test]
fn devin_seat_laneboard_head_reads_published_stopguard_slots_count() {
    let dir = std::env::temp_dir().join(format!("laneboard-devin-7-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let (now, seat) = (1_800_003_000.0, "fleet-devin-demovb");
    let doc = json!({"v": 1, "seat": seat, "at": now - 5.0, "alive": 7, "running": 7, "effective": 7, "subagents": {"session_id": "devin:live"}});
    std::fs::write(memo_path(&dir, seat), doc.to_string()).unwrap();
    let keys = Keys { slots_dir: dir.clone(), memo_s: 300.0, first_commit_min: 20.0 };
    let memo = keys.memo(seat, now);
    let _ = std::fs::remove_dir_all(&dir);
    let got = json!({"why": "no live session"});
    let h = HooklessReading { running: 0, stale: 21, why: None };
    let (head, out) = render_with_hookless(seat, &got, &memo, now, &keys, Some(&h));
    assert!(head.contains("7 of 7 running") && !head.contains("0 running") && !head.contains("21 stale"), "{head}");
    assert_eq!((&out["running"], &out["why"], &out["readers"]["lanes"], &out["readers"]["memo"]), (&json!(7), &Value::Null, &json!(7), &json!(7)));
    let hooked = Some(Memo { running: Some(3), effective: Some(4), at: now - 5.0, transcript: Some("/t.jsonl".into()) });
    let (h_head, h_out) = render_with_hookless("fleet-demorb-claude", &got, &hooked, now, &keys, None);
    assert!(h_head.contains("UNKNOWN") && h_out["running"].is_null(), "{h_head} {h_out}");
}
