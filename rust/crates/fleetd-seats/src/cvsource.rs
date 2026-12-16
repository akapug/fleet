//! The cv source and its `sessions` projection: each lane's last activity in any harness (gen3 `fleetd/bones/sessions.py`).
//!
//! cv is an input here, never the obligation or subscription layer (owner and Ember, 11-08). `cv ls --json` lists the
//! sessions every harness keeps, newest first, with each one's cwd and last update; a pass folds only a session whose
//! update moved since the last pass (gen3 `CvSessions.poll`, emitting `session.seen`), and the projection answers each
//! worktree lane's last activity (gen3 `query`). A call costs about 1 s wall and 1.5 CPU-s (11-08, the hub), so the source
//! runs on its own cadence, `bones.cv.every_s`, never on every clock turn.
//!
//! ONE UNFROZEN READ A PASS (gen3 12-03): the read lists the live sessions too and keeps cv's catalog current, so no
//! `--frozen` read runs before it. The read goes through [`crate::sessions::cv_run`], the one cv runner, bounded by
//! `bones.read_timeout_s` and with TMPDIR set to `sessions.cv_tmpdir` when that is a directory here.

use fleetd_infra::time::UtcTimestamp;
use serde_json::{json, Value};
use std::collections::BTreeMap;

/// The newest observation of one session, as the projection folds it (gen3 `apply`).
#[derive(Clone, Debug, PartialEq)]
pub struct Seen {
    pub id: String,
    pub harness: String,
    pub cwd: String,
    pub title: String,
    pub updated: f64,
    pub messages: u64,
    pub lane: Option<String>,
}

impl Seen {
    /// The event's data, as gen3's `session.seen` carries it.
    pub fn data(&self) -> Value {
        json!({"id": self.id, "harness": self.harness, "cwd": self.cwd, "title": self.title, "updated": self.updated,
               "messages": self.messages, "lane": self.lane})
    }

    /// The event key gen3 writes: `<id>@<updated as whole seconds>`.
    pub fn key(&self) -> String {
        format!("{}@{}", self.id, self.updated as i64)
    }
}

/// The source's watermark and the projection's fold, held together: one owner, one lock.
#[derive(Debug, Default)]
pub struct CvSessions {
    seen: BTreeMap<String, f64>,
    sessions: BTreeMap<String, Seen>,
    /// Why the last read did not answer, until one does (gen3 `Source.why`).
    pub why: Option<String>,
}

/// A cv row's `updated_at` as epoch seconds (gen3 `pk.cv_stamp_epoch`): the ledger shapes, then cv's own ISO form with a
/// fraction and a numeric offset. A value neither reads is None, never a slice of itself.
pub fn stamp_epoch(value: &Value) -> Option<f64> {
    value.as_str().and_then(UtcTimestamp::parse_iso_utc).map(UtcTimestamp::as_unix_f64)
}

/// The worktree lane a cwd is in: `wt/<name>` for a `-wt-<name>` path (gen3 `WORKTREE`), else None.
pub fn lane_of(cwd: &str) -> Option<String> {
    let at = cwd.find("-wt-")?;
    let name: String = cwd[at + 4..].chars().take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')).collect();
    (!name.is_empty() && !matches!(name.as_str(), "." | "..")).then(|| format!("wt/{name}"))
}

/// The seat a cwd belongs to: `<checkout>/seats/<seat>` (gen3 `SEAT_DIR`), read from the whole path, so a lane worktree
/// under a seat dir is that seat's.
pub fn seat_of(cwd: &str) -> Option<String> {
    let mut rest = cwd;
    loop {
        let at = rest.find("seats/")?;
        let starts = at == 0 || rest.as_bytes()[at - 1] == b'/';
        let after = &rest[at + 6..];
        let name: String = after.chars().take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')).collect();
        let ends = after.len() == name.len() || after.as_bytes().get(name.len()) == Some(&b'/');
        if starts && !name.is_empty() && !matches!(name.as_str(), "." | "..") && ends {
            return Some(name);
        }
        rest = &rest[at + 6..];
    }
}

impl CvSessions {
    /// Fold one read's rows (gen3 `CvSessions.poll` then `apply`): each session's newest observation is selected before
    /// any watermark moves, so a row cv lists twice (one id under two roots) never rewinds one or emits an older row;
    /// only a session whose update moved past its watermark is returned. A read that did not answer keeps everything.
    pub fn pass(&mut self, read: Result<Vec<Value>, String>) -> Vec<Seen> {
        let rows = match read {
            Ok(rows) => rows,
            Err(why) => {
                self.why = Some(why);
                return Vec::new();
            }
        };
        let mut newest: BTreeMap<String, (f64, Value)> = BTreeMap::new();
        for row in rows {
            let (Some(id), Some(updated)) = (
                row.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned),
                row.get("updated_at").and_then(stamp_epoch),
            ) else {
                continue;
            };
            if newest.get(&id).is_none_or(|(at, _)| updated > *at) {
                newest.insert(id, (updated, row));
            }
        }
        let mut out = Vec::new();
        for (id, (updated, row)) in newest {
            if self.seen.get(&id).is_some_and(|&at| at >= updated) {
                continue;
            }
            self.seen.insert(id.clone(), updated);
            let text = |k: &str| row.get(k).and_then(Value::as_str).unwrap_or("").to_owned();
            let cwd = text("cwd");
            let seen = Seen {
                lane: lane_of(&cwd),
                harness: text("harness"),
                title: text("title").chars().take(80).collect(),
                messages: row.get("message_count").and_then(Value::as_u64).unwrap_or(0),
                id: id.clone(),
                cwd,
                updated,
            };
            self.sessions.insert(id, seen.clone());
            out.push(seen);
        }
        self.why = None;
        out
    }

    /// `fleet q sessions [--quiet MIN] [--cwd TEXT] [--all]` (gen3 `query`): each lane's last activity, newest first, at
    /// most 60 lines.
    pub fn query(&self, args: &[String], now: f64) -> Vec<String> {
        let after = |flag: &str| args.iter().position(|a| a == flag).and_then(|i| args.get(i + 1));
        let quiet = after("--quiet").and_then(|v| v.parse::<f64>().ok());
        let cwd = after("--cwd");
        let keep_all = args.iter().any(|a| a == "--all");
        let mut rows: Vec<&Seen> = self.sessions.values().collect();
        rows.sort_by(|a, b| b.updated.total_cmp(&a.updated));
        let mut out = Vec::new();
        for r in rows {
            let q = (now - r.updated) / 60.0;
            if (r.lane.is_some() || keep_all) && quiet.is_none_or(|m| q >= m) && cwd.is_none_or(|c| r.cwd.contains(c.as_str())) {
                let name = r.lane.clone().unwrap_or_else(|| {
                    let n = r.cwd.chars().count();
                    r.cwd.chars().skip(n.saturating_sub(28)).collect()
                });
                out.push(format!("{name:<28} {:<8} quiet {q:>5.0} min  {:>6} msgs  {}", r.harness, r.messages, r.title));
            }
            if out.len() == 60 {
                break;
            }
        }
        if out.is_empty() {
            out.push("no lane session read yet".into());
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lanes_and_seats_read_from_the_whole_cwd() {
        assert_eq!(lane_of("/work/x/fleet-rebuild-wt-lane.a_1/src"), Some("wt/lane.a_1".into()));
        assert_eq!(lane_of("/home/x/repo"), None);
        assert_eq!(seat_of("/home/x/repo/seats/alpha"), Some("alpha".into()));
        assert_eq!(seat_of("seats/alpha/wt-x"), Some("alpha".into()));
        assert_eq!(seat_of("/home/x/myseats/alpha"), None);
        assert_eq!(seat_of("/home/x/repo/seats/"), None);
    }

    #[test]
    fn a_session_listed_twice_folds_its_newest_row_once_and_never_rewinds() {
        let mut cv = CvSessions::default();
        let row = |at: &str, title: &str| json!({"id": "s1", "harness": "claude", "cwd": "/r-wt-a", "title": title, "updated_at": at, "message_count": 3});
        let got = cv.pass(Ok(vec![row("2026-11-07T14:07:06.499+00:00", "new"), row("2026-11-07T14:00:00Z", "old")]));
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].title, "new");
        assert!((got[0].updated - 1_794_060_426.499).abs() < 1e-6, "{}", got[0].updated);
        assert!(cv.pass(Ok(vec![row("2026-11-07T14:00:00Z", "old")])).is_empty(), "an older row never rewinds");
        assert!(cv.pass(Err("cv ls: Timeout".into())).is_empty());
        assert_eq!(cv.why.as_deref(), Some("cv ls: Timeout"));
        assert_eq!(cv.pass(Ok(vec![row("2026-11-07T06:30:00-08:00", "later")])).len(), 1, "a -08:00 stamp is UTC 14:30");
        assert!(cv.why.is_none());
        let lines = cv.query(&[], 1_794_061_800.0 + 600.0);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].starts_with("wt/a ") && lines[0].contains("quiet    10 min") && lines[0].ends_with("later"), "{lines:?}");
    }
}

#[cfg(test)]
mod hardening_w2_tests {
    use super::*;

    #[test]
    fn seat_of_and_lane_of_reject_dot_and_dotdot_components() {
        assert_eq!(seat_of("/work/repo/seats/.."), None);
        assert_eq!(seat_of("/work/repo/seats/."), None);
        assert_eq!(seat_of("/work/repo/seats/../other"), None);
        assert_eq!(lane_of("/work/repo-wt-.."), None);
        assert_eq!(lane_of("/work/repo-wt-."), None);
    }
}
