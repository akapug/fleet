//! `settings stale [--days N]`: read-only report of host overrides older than `settings.stale_days`
//! whose latest ledger reason names a condition (`settings.condition_words`) or trial
//! (`settings.temporary_words`), or that have no ledger row. Timed (`--until`) writes are skipped.

use std::collections::HashMap;
use std::fs::OpenOptions;

use fleetd_infra::fs::open_no_follow;
use fleetd_infra::time::UtcTimestamp;

use super::products::{read_file, Product};
use super::products_write::{temporary_phrase, TEMPORARY_WORDS};
use super::timed;
use super::val::{self, Value};

/// The days past which a conditional override is listed.
pub const STALE_DAYS: &str = "settings.stale_days";
/// The phrases that mark a reason as ending on a condition rather than a time.
pub const CONDITION_WORDS: &str = "settings.condition_words";

struct Wrote {
    at: f64,
    ts: String,
    who: String,
    why: String,
}

fn clip(text: &str, n: usize) -> String {
    let one = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if one.chars().count() <= n { one } else { format!("{}...", one.chars().take(n).collect::<String>()) }
}

impl Product {
    fn phrases(&self, key: &str) -> Vec<Value> {
        self.lookup(key, None).and_then(|(v, _)| val::as_list(&v).map(<[Value]>::to_vec)).unwrap_or_default()
    }

    /// `settings stale [--days N]` at `now` (unix seconds); `days` None reads `settings.stale_days`.
    pub fn stale_lines(&self, days: Option<f64>, now: f64) -> Vec<String> {
        let days = days.or_else(|| self.lookup(STALE_DAYS, None).and_then(|(v, _)| val::as_f64(&v))).unwrap_or(14.0);
        let head = format!("{} settings stale", self.name);
        let (raw_doc, why) = read_file(&self.own_path);
        if let Some(w) = why {
            return vec![format!("{head}: {}'s host override {w}", self.name)];
        }
        let Some((doc, pairs)) = raw_doc.as_ref().and_then(|d| val::as_map(d).map(|p| (d, p))) else {
            return vec![format!("{head}: no overrides in {}'s host override", self.name)];
        };
        let mut opts = OpenOptions::new();
        opts.read(true);
        let ledger = match open_no_follow(&self.changes_path(), &mut opts, true) {
            Ok(f) if f.metadata().is_ok_and(|m| m.is_file()) => Some(f),
            Ok(_) => return vec![format!("{head}: {}'s changes ledger is not a regular file", self.name)],
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return vec![format!("{head}: {}'s changes ledger did not read: {e}", self.name)],
        };
        let mut latest: HashMap<String, Wrote> = HashMap::new();
        if let Some(file) = ledger {
            for line in fleetd_infra::lines::Lines::new(file, 0).text().map_while(Result::ok) {
                let Ok(row) = val::loads_strict(line.trim()) else { continue };
                let field = |k: &str| row.get(k).and_then(Value::as_str);
                let key = field("key").unwrap_or("");
                // A readback row (scripts/land dial_trials) measures a change; it never wrote the key, so it is no reason.
                if key.is_empty() || field("phase") == Some("refused") || field("op") == Some("readback") {
                    continue;
                }
                let ts = field("ts").unwrap_or("");
                let Some(at) = UtcTimestamp::parse_rfc3339(ts).or_else(|| UtcTimestamp::parse_iso_utc(ts)).map(UtcTimestamp::as_unix_f64) else {
                    continue;
                };
                latest.insert(key.to_string(), Wrote {
                    at,
                    ts: ts.to_string(),
                    who: field("who").or_else(|| field("by")).unwrap_or("").to_string(),
                    why: field("why").or_else(|| field("because")).unwrap_or("").to_string(),
                });
            }
        }
        let condition = self.phrases(CONDITION_WORDS);
        let temporary = self.phrases(TEMPORARY_WORDS);
        let mut keys: Vec<(&str, &Value)> = pairs.iter().filter(|(k, _)| !k.starts_with('_')).map(|(k, v)| (k.as_str(), v)).collect();
        keys.sort_unstable_by_key(|(k, _)| *k);
        let mut listed = Vec::new();
        for &(k, v) in &keys {
            let tv = timed::view(doc, k, now);
            if tv.until.is_some() || tv.ended.is_some() {
                continue;
            }
            let shown = clip(&val::repr_py(v), 80);
            match latest.get(k) {
                None => listed.push(format!("{k} = {shown} | no ledger row: nothing records who set it or why")),
                Some(w) => {
                    let age = (now - w.at) / 86400.0;
                    if let (true, Some(p)) = (age > days, temporary_phrase(&w.why, &condition).or_else(|| temporary_phrase(&w.why, &temporary))) {
                        listed.push(format!("{k} = {shown} | set {} by {} ({age:.0} days) | [{p}] {}", w.ts, w.who, clip(&w.why, 160)));
                    }
                }
            }
        }
        let mut out = vec![format!(
            "{head}: {} of {} host overrides to review: a reason that names a condition or a trial, older than {days} days \
             ({STALE_DAYS}), or no ledger row; read only, nothing is reverted",
            listed.len(),
            keys.len()
        )];
        out.extend(listed);
        out
    }
}

#[cfg(test)]
mod fail_closed_tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn stale_refuses_symlinked_ledger_and_lists_missing_ledger_as_no_row() {
        let dir = std::env::temp_dir().join(format!("g5-stale-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let doc = serde_json::json!({"console.chat_rooms_shown": 17});
        std::fs::write(dir.join("settings.json"), doc.to_string()).unwrap();
        let product = Product::fleet(&dir, None, crate::settings::catalog::Catalog::shipped_fleet());

        let out = product.stale_lines(None, 1796688000.0);
        assert!(out.iter().any(|l| l.contains("console.chat_rooms_shown") && l.contains("no ledger row")), "{out:?}");

        let target = dir.join("real-changes.jsonl");
        std::fs::write(&target, "").unwrap();
        symlink(&target, dir.join("settings-changes.jsonl")).unwrap();
        let out = product.stale_lines(None, 1796688000.0);
        assert_eq!(out.len(), 1, "{out:?}");
        assert!(out[0].contains("changes ledger did not read"), "{out:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
