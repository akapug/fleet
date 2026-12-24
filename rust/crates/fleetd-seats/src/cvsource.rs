
use fleetd_infra::time::UtcTimestamp;
use serde_json::{json, Value};
use std::collections::BTreeMap;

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
    pub fn data(&self) -> Value {
        json!({"id": self.id, "harness": self.harness, "cwd": self.cwd, "title": self.title, "updated": self.updated,
               "messages": self.messages, "lane": self.lane})
    }

    pub fn key(&self) -> String {
        format!("{}@{}", self.id, self.updated as i64)
    }
}

/// The source's watermark and the projection's fold, held together: one owner, one lock.
#[derive(Debug, Default)]
pub struct CvSessions {
    seen: BTreeMap<String, f64>,
    sessions: BTreeMap<String, Seen>,
    pub why: Option<String>,
    /// Why nothing is read at all, while the listing is off: the line the projection answers with.
    pub off: Option<&'static str>,
}

pub fn stamp_epoch(value: &Value) -> Option<f64> {
    value.as_str().and_then(UtcTimestamp::parse_iso_utc).map(UtcTimestamp::as_unix_f64)
}

pub fn lane_of(cwd: &str) -> Option<String> {
    let at = cwd.find("-wt-")?;
    let name: String = cwd[at + 4..].chars().take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')).collect();
    (!name.is_empty() && !matches!(name.as_str(), "." | "..")).then(|| format!("wt/{name}"))
}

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
    pub fn pass(&mut self, read: Result<Vec<Value>, String>) -> Vec<Seen> {
        self.off = None;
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
            out.push(self.off.unwrap_or("no lane session read yet").into());
        }
        out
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
