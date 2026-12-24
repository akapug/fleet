//! PRACTICES: the store entries a seat resolved or applied most before its compaction, carried into the first turn after it beside the standing rules.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use serde_json::Value;

use crate::pinnedlane::PinnedSource;
use crate::Object;

pub(crate) const CHARS_SETTING: &str = "compaction.practices_chars";
pub(crate) const WINDOW_SETTING: &str = "compaction.practices_window_s";
/// How many dropped practices the cut line names before it counts the rest.
const CUT_NAMES: usize = 6;

/// The section as the answer holds it (`inline`) and the whole list (`whole`), each "" when there is nothing to carry.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct Practices {
    pub inline: String,
    pub whole: String,
}

fn int(settings: &BTreeMap<String, Value>, key: &str) -> Option<i64> {
    settings.get(key).or_else(|| crate::facts::catalog_default(key)).and_then(Value::as_i64)
}

/// The typed ids a seat's fire log (and its rotated `.1`) shows used since `now - window_s`, most used first, then the
/// most recently used, then by id: `(id, uses)`. Cached incrementally per log file via `filecache::AppendLogCache`
/// so settled rotated `.1` logs read 0 bytes and growing live logs read only newly appended complete lines.
pub(crate) fn uses(log: &Path, now: f64, window_s: f64) -> Vec<(String, usize)> {
    use fleetd_infra::filecache::{AppendLogCache, FileStamp};
    use std::io::{Seek, SeekFrom};
    use std::sync::OnceLock;

    const LOG_CACHE_CAP: usize = 32;
    static CACHE: OnceLock<AppendLogCache<Vec<(f64, String)>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| AppendLogCache::new(LOG_CACHE_CAP));

    let since = now - window_s;
    let mut seen: HashMap<String, (usize, f64)> = HashMap::new();
    let mut record_event = |t: f64, id: &str| {
        if t < since || id.is_empty() {
            return;
        }
        let hit = seen.entry(id.to_string()).or_insert((0, t));
        hit.0 += 1;
        hit.1 = hit.1.max(t);
    };
    let mut rotated = log.as_os_str().to_os_string();
    rotated.push(".1");
    for path in [PathBuf::from(rotated), log.to_path_buf()] {
        // A generation last written before the window holds no row inside it.
        let modified = fs::metadata(&path).ok().and_then(|m| m.modified().ok()).and_then(|t| t.duration_since(UNIX_EPOCH).ok());
        if modified.is_none_or(|m| m.as_secs_f64() < since) {
            continue;
        }
        if let Some(evs) = cache.settled_hit(&path) {
            for (t, id) in evs {
                record_event(t, &id);
            }
            continue;
        }
        let mut opts = OpenOptions::new();
        opts.read(true);
        // fail-open-allow: an unreadable fire log carries no practices; the carry it rides never fails on it.
        let Ok(mut fh) = fleetd_infra::fs::open_no_follow(&path, &mut opts, true) else { continue };
        let Ok(meta) = fh.metadata() else { continue };
        if !meta.is_file() {
            continue;
        }
        let post_stamp = FileStamp::from_meta(&meta);
        let (mut events, mut read_to) = match cache.resume_or_hit(&path, &mut fh, post_stamp) {
            Ok(evs) => {
                for (t, id) in evs {
                    record_event(t, &id);
                }
                continue;
            }
            Err(resume) => resume,
        };
        if fh.seek(SeekFrom::Start(read_to)).is_err() {
            continue;
        }
        let _ = fleetd_infra::lines::Lines::new(&fh, read_to).for_each(|line| {
            if !line.terminated {
                return;
            }
            read_to = line.at.saturating_add(line.len);
            if line.over_long {
                return;
            }
            let Ok(row) = serde_json::from_slice::<Value>(line.bytes()) else { return };
            let t = row.get("t").and_then(Value::as_f64).unwrap_or(f64::NEG_INFINITY);
            if !t.is_finite() {
                return;
            }
            match row.get("kind").and_then(Value::as_str) {
                None => {
                    for id in row.get("fired").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str) {
                        if !id.is_empty() {
                            events.push((t, id.to_string()));
                        }
                    }
                }
                Some("check") if row.get("verdict").and_then(Value::as_str) == Some("matched") => {
                    if let Some(note) = row.get("note").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                        events.push((t, note.to_string()));
                    }
                }
                _ => {}
            }
        });
        for (t, id) in &events {
            record_event(*t, id);
        }
        cache.store(&path, &mut fh, post_stamp, read_to, events);
    }
    let mut ranked: Vec<(String, usize, f64)> = seen.into_iter().map(|(id, (n, last))| (id, n, last)).collect();
    ranked.sort_by(|a, b| b.1.cmp(&a.1).then(b.2.total_cmp(&a.2)).then_with(|| a.0.cmp(&b.0)));
    ranked.into_iter().map(|(id, n, _)| (id, n)).collect()
}

/// "24 h" for a whole number of hours, else seconds.
fn span(window_s: i64) -> String {
    if window_s % 3600 == 0 { format!("{} h", window_s / 3600) } else { format!("{window_s} s") }
}

/// This seat's PRACTICES section: `log` is its fire log, `whole_at` the file the whole list is written to (the fold
/// fallback's rules file, None when unbound: the cut line then names the fire log the list is ranked from).
pub(crate) fn restore(
    settings: &BTreeMap<String, Value>,
    log: &Path,
    lane: Option<&PinnedSource>,
    payload: &Object,
    now: f64,
    whole_at: Option<&Path>,
) -> Practices {
    let (Some(budget), Some(lane)) = (int(settings, CHARS_SETTING).filter(|n| *n > 0), lane) else {
        return Practices::default();
    };
    let window = int(settings, WINDOW_SETTING).filter(|n| *n > 0).unwrap_or(86_400);
    let used = uses(log, now, window as f64);
    let wanted: HashSet<String> = used.iter().map(|(id, _)| id.clone()).collect();
    let entries = lane.practice_entries(payload, &wanted);
    let listed: Vec<(&str, String)> = used
        .iter()
        .filter_map(|(id, n)| entries.get(id).map(|e| (id.as_str(), format!("- {n}x {}", crate::pinned::entry_line_whole(e)))))
        .collect();
    if listed.is_empty() {
        return Practices::default();
    }
    let head = format!(
        "PRACTICES you resolved or applied most in the last {} before this compaction (store entries by use, from your fire log; full text: fleet store get <type>:<id>):",
        span(window)
    );
    // Strict rank order: the first line past the budget ends the inline list, so no less-used practice stands in for a
    // more-used one. The budget charges the practice lines, as `compaction.rules_chars` charges the rule lines.
    let (mut spent, mut kept) = (0usize, 0usize);
    for (_, line) in &listed {
        if spent + line.len() + 1 > budget as usize {
            break;
        }
        spent += line.len() + 1;
        kept += 1;
    }
    let whole = std::iter::once(head.as_str()).chain(listed.iter().map(|(_, l)| l.as_str())).collect::<Vec<_>>().join("\n");
    let mut inline: Vec<String> = std::iter::once(head.clone()).chain(listed[..kept].iter().map(|(_, l)| l.clone())).collect();
    let dropped = &listed[kept..];
    if !dropped.is_empty() {
        let named: Vec<String> = dropped
            .iter()
            .take(CUT_NAMES)
            .map(|(id, _)| format!("{id} ({}x)", used.iter().find(|(u, _)| u == id).map_or(0, |(_, n)| *n)))
            .collect();
        let more = dropped.len().saturating_sub(CUT_NAMES);
        let more = if more > 0 { format!(" and {more} more") } else { String::new() };
        let at = match whole_at {
            Some(p) => p.display().to_string(),
            None => format!("{} (the fire log it is ranked from)", log.display()),
        };
        inline.push(format!(
            "Cut to keep {CHARS_SETTING}={budget}: {} practices ({}{more}); the whole list: {at}.",
            dropped.len(),
            named.join(", ")
        ));
    }
    Practices { inline: inline.join("\n"), whole }
}

/// `<fold fallback folder>/<session>.first-turn.txt`: what the seat's first prompt after a compaction carries.
fn first_turn_path(state_root: &Path, session: &str) -> Option<PathBuf> {
    let name = super::safe_name(session);
    (!session.is_empty() && name == session).then(|| super::fallback::folder(state_root).join(format!("{name}.first-turn.txt")))
}

/// The bound on a staged first-turn message read back: both budgets' ceilings and their cut lines.
const FIRST_TURN_MAX_BYTES: u64 = 16 * 1024;

/// Between the parts of a staged message: each prompt answer takes one, so none passes the 10,000 characters at which Claude
/// Code files an answer away.
const PART: char = '\u{c}';

/// The staged message of `first` and then `page`, each its own prompt answer's; an empty one takes no turn.
pub(crate) fn in_turns(first: &str, page: &str) -> String {
    [first, page].into_iter().filter(|p| !p.trim().is_empty()).collect::<Vec<_>>().join(&PART.to_string())
}

/// Stage (or, for "", clear) the session's first-turn message: the start's settle, once its answer has left.
pub(crate) fn stage_first_turn(state_root: &Path, session: &str, text: &str, generation: u64) {
    let Some(path) = first_turn_path(state_root, session) else { return };
    super::fallback::with_first_turn_lock(&path, Some(generation), || {
        if text.is_empty() {
            return match fs::remove_file(&path) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                result => result,
            };
        }
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        fleetd_infra::fs::replace_atomic(&path, text.as_bytes(), fleetd_infra::fs::ReplaceOptions { mode: 0o600 })
            .map_err(std::io::Error::other)
    });
}

/// The staged first-turn message and its digest, for the session's next prompt answer; None when none waits.
pub(crate) fn pending_first_turn(state_root: &Path, session: &str) -> Option<(String, String)> {
    let path = first_turn_path(state_root, session)?;
    // fail-open-allow: no staged message, or one this read cannot take whole, adds nothing to the prompt's answer.
    let (bytes, cut) = fleetd_infra::fs::read_no_follow(&path, FIRST_TURN_MAX_BYTES, false).ok()?;
    let text = String::from_utf8(bytes).ok().filter(|t| !cut && !t.trim().is_empty())?;
    let text = text.split(PART).next().unwrap_or_default().to_owned();
    Some((fleetd_infra::crypto::sha256_hex(text.as_bytes()), text))
}

/// The first-turn message reached the seat: its next part takes its place, or it is removed, unless a newer start staged another since (its digest differs).
pub(crate) fn first_turn_delivered(state_root: &Path, session: &str, digest: &str) {
    let Some(path) = first_turn_path(state_root, session) else { return };
    super::fallback::with_first_turn_lock(&path, None, || {
        if pending_first_turn(state_root, session).is_none_or(|(d, _)| d != digest) {
            return Ok(());
        }
        let (bytes, _) = fleetd_infra::fs::read_no_follow(&path, FIRST_TURN_MAX_BYTES, false)?;
        match String::from_utf8_lossy(&bytes).split_once(PART) {
            Some((_, next)) => fleetd_infra::fs::replace_atomic(&path, next.as_bytes(), fleetd_infra::fs::ReplaceOptions { mode: 0o600 })
                .map_err(std::io::Error::other),
            None => fs::remove_file(&path),
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::Write as _;

    fn dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("g5-practices-uses-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn now() -> f64 {
        std::time::SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs_f64()
    }

    /// Fired ids and matched checks each count one use; a not-matched check, a row before the window and a torn last
    /// line count none; the rotated generation is read too; ties go to the most recent use.
    #[test]
    fn uses_counts_fired_and_matched_inside_the_window_across_the_rotation() {
        let d = dir("count");
        let log = d.join("heron.jsonl");
        let t = now();
        let mut old = fs::File::create(d.join("heron.jsonl.1")).unwrap();
        writeln!(old, "{}", json!({"t": t - 600.0, "fired": ["prior:a", "prior:b"]})).unwrap();
        writeln!(old, "{}", json!({"t": t - 90_000.0, "fired": ["prior:gone"]})).unwrap();
        let mut cur = fs::File::create(&log).unwrap();
        writeln!(cur, "{}", json!({"t": t - 300.0, "fired": ["prior:a"]})).unwrap();
        writeln!(cur, "{}", json!({"t": t - 200.0, "kind": "check", "note": "prior:b", "verdict": "matched"})).unwrap();
        writeln!(cur, "{}", json!({"t": t - 100.0, "kind": "check", "note": "prior:c", "verdict": "not matched"})).unwrap();
        writeln!(cur, "{}", json!({"t": t - 50.0, "fired": ["prior:c"]})).unwrap();
        // A torn last line: the writer has not finished it.
        let torn = json!({"t": t, "fired": ["prior:torn"]}).to_string();
        write!(cur, "{}", &torn[..torn.len() - 4]).unwrap();
        let got = uses(&log, t, 86_400.0);
        assert_eq!(got, vec![("prior:b".into(), 2), ("prior:a".into(), 2), ("prior:c".into(), 1)], "{got:?}");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn a_missing_log_has_no_uses() {
        let d = dir("missing");
        assert!(uses(&d.join("nobody.jsonl"), now(), 86_400.0).is_empty());
        let _ = fs::remove_dir_all(&d);
    }

    /// Staged once, read whole, removed by its own digest only: a newer stage survives an older delivery.
    #[test]
    fn a_first_turn_message_is_said_once_and_a_newer_one_survives_an_older_delivery() {
        let d = dir("first");
        assert!(pending_first_turn(&d, "s-1").is_none());
        stage_first_turn(&d, "s-1", "RULES AND PRACTICES", 1);
        let (old, text) = pending_first_turn(&d, "s-1").expect("staged");
        assert_eq!(text, "RULES AND PRACTICES");
        stage_first_turn(&d, "s-1", "NEWER", 2);
        stage_first_turn(&d, "s-1", "STALE", 1);
        first_turn_delivered(&d, "s-1", &old);
        let (newer, text) = pending_first_turn(&d, "s-1").expect("the newer stage survives the older delivery");
        assert_eq!(text, "NEWER");
        first_turn_delivered(&d, "s-1", &newer);
        assert!(pending_first_turn(&d, "s-1").is_none(), "delivered once, gone");
        stage_first_turn(&d, "s-1", "NEWER", 2);
        assert!(pending_first_turn(&d, "s-1").is_none(), "replay after delivery");
        stage_first_turn(&d, "s-1", "", 4);
        stage_first_turn(&d, "s-1", "STALE", 3);
        assert!(pending_first_turn(&d, "s-1").is_none(), "older stage after clear");
        stage_first_turn(&d, "../x", "escape", 5);
        assert!(!d.join("x.first-turn.txt").exists() && pending_first_turn(&d, "../x").is_none());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn the_window_reads_in_hours() {
        assert_eq!(span(86_400), "24 h");
        assert_eq!(span(90), "90 s");
    }

    #[test]
    fn uses_caches_settled_firelog_and_reads_only_growth() {
        let d = dir("cache");
        let log = d.join("seat.jsonl");
        let t = now();
        let pad = "p".repeat(16_384);
        let row = format!("{}\n", json!({"t": t - 60.0, "fired": ["prior:a"], "pad": pad}));
        fs::write(&log, &row).unwrap();
        let _clk = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(5));
        assert_eq!(uses(&log, t, 86_400.0), vec![("prior:a".into(), 1)]);
        if let Some(r0) = fleetd_infra::proc::thread_read_bytes() {
            for _ in 0..10 {
                assert_eq!(uses(&log, t, 86_400.0), vec![("prior:a".into(), 1)]);
            }
            let delta = fleetd_infra::proc::thread_read_bytes().unwrap_or(r0).saturating_sub(r0);
            assert!(delta < 32_768, "10 settled practices::uses calls must hit cache (read {delta} B)");
        }
        let mut f = fs::OpenOptions::new().append(true).open(&log).unwrap();
        writeln!(f, "{}", json!({"t": t - 10.0, "fired": ["prior:a", "prior:b"]})).unwrap();
        assert_eq!(uses(&log, t, 86_400.0), vec![("prior:a".into(), 2), ("prior:b".into(), 1)]);
        let _ = fs::remove_dir_all(&d);
    }
}
