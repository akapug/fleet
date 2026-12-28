//! `settings stale [--days N]`: read-only report of the host overrides that outlived their reason: a key of no
//! catalog entry of this release, a value equal to its shipped default, one older than `settings.stale_days` whose
//! latest ledger reason names a condition (`settings.condition_words`) or trial (`settings.temporary_words`), or one
//! with no ledger row. Timed (`--until`) writes are skipped. An override that looks like one of the first two and still
//! decides is named apart, so a sweep of the report never takes it ([`Product::still_decides`]).

use std::collections::HashMap;
use std::fs::OpenOptions;

use fleetd_infra::fs::open_no_follow;
use fleetd_infra::role_traits::{KEY as ROLE_TRAITS, REPLACED};
use fleetd_infra::time::UtcTimestamp;

use super::changes_cache::{self, LedgerErr, LedgerRead};
use super::products::{read_file, Product};
use super::products_write::{temporary_phrase, TEMPORARY_WORDS};
use super::timed;
use super::val::{self, Value};

/// The days past which a conditional override is listed.
pub const STALE_DAYS: &str = "settings.stale_days";
/// The phrases that mark a reason as ending on a condition rather than a time (the write side asks the same
/// words for an end at the door: products_write.rs `unnamed_end_refusal`).
pub use super::products_write::{condition_word_values, CONDITION_WORDS};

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

    /// Why the override `k` still decides although the catalog has no entry of it or its value is the default, or None:
    /// an old name whose successor is not set, a key read through another, one a program reads by itself, or one that
    /// counts because it is set at all (the entry's `set_counts`).
    fn still_decides(&self, doc: &Value, k: &str, v: &Value, now: f64) -> Option<String> {
        if let Some(entry) = self.cat.entry(k) {
            let why = entry.get("set_counts").and_then(Value::as_str)?;
            return entry.get("default").is_some_and(|d| val::py_eq(v, d)).then(|| format!("equals its shipped default, and it counts that it is set: {why}"));
        }
        if let Some(canon) = self.cat.resolve_key(k) {
            return timed::view(doc, canon, now).value.is_none()
                .then(|| format!("the old name of {canon}, which reads it here; `settings revert {k} --default` puts {canon} back to its default"));
        }
        if self.name == "fleet" && REPLACED.contains(&k) {
            return Some(format!("read through as rows of {ROLE_TRAITS}: write those rows there before you revert it"));
        }
        self.cat.read_elsewhere.get(k).map(|place| format!("read in another place: {place}"))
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
        let mut latest_owned: HashMap<String, Wrote> = HashMap::new();
        let cached_ledger = match changes_cache::load(&self.changes_path()) {
            Ok(LedgerRead::Absent) => None,
            Ok(LedgerRead::Cached(c)) => Some(c),
            Ok(LedgerRead::TooLarge) => {
                let mut opts = OpenOptions::new();
                opts.read(true);
                let file = match open_no_follow(&self.changes_path(), &mut opts, true) {
                    Ok(f) if f.metadata().is_ok_and(|m| m.is_file()) => f,
                    Ok(_) => return vec![format!("{head}: {}'s changes ledger is not a regular file", self.name)],
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        return Self::render_stale_lines(&head, doc, pairs, self, days, now, &latest_owned, None);
                    }
                    Err(e) => return vec![format!("{head}: {}'s changes ledger did not read: {e}", self.name)],
                };
                for line in fleetd_infra::lines::Lines::new(file, 0).text().map_while(Result::ok) {
                    let Ok(row) = val::loads_strict(line.trim()) else { continue };
                    let field = |k: &str| row.get(k).and_then(Value::as_str);
                    let key = field("key").unwrap_or("");
                    if key.is_empty() || field("phase") == Some("refused") || field("op") == Some("readback")
                        || field("op") == Some("lapse")
                    {
                        continue;
                    }
                    let ts = field("ts").unwrap_or("");
                    let Some(at) = UtcTimestamp::parse_rfc3339(ts).or_else(|| UtcTimestamp::parse_iso_utc(ts)).map(UtcTimestamp::as_unix_f64) else {
                        continue;
                    };
                    latest_owned.insert(key.to_string(), Wrote {
                        at,
                        ts: ts.to_string(),
                        who: field("who").or_else(|| field("by")).unwrap_or("").to_string(),
                        why: field("why").or_else(|| field("because")).unwrap_or("").to_string(),
                    });
                }
                None
            }
            Err(LedgerErr::NotRegular) => {
                return vec![format!("{head}: {}'s changes ledger is not a regular file", self.name)];
            }
            Err(LedgerErr::Io(e)) => {
                return vec![format!("{head}: {}'s changes ledger did not read: {e}", self.name)];
            }
        };
        Self::render_stale_lines(&head, doc, pairs, self, days, now, &latest_owned, cached_ledger.as_deref())
    }

    #[allow(clippy::too_many_arguments)]
    fn render_stale_lines(
        head: &str,
        doc: &Value,
        pairs: &[(String, Value)],
        product: &Product,
        days: f64,
        now: f64,
        latest_owned: &HashMap<String, Wrote>,
        cached: Option<&changes_cache::CachedChanges>,
    ) -> Vec<String> {
        let condition = condition_word_values();
        let temporary = product.phrases(TEMPORARY_WORDS);
        let mut keys: Vec<(&str, &Value)> = pairs.iter().filter(|(k, _)| !k.starts_with('_')).map(|(k, v)| (k.as_str(), v)).collect();
        keys.sort_unstable_by_key(|(k, _)| *k);
        let mut listed = Vec::new();
        let (mut absent, mut equal, mut still) = (Vec::new(), Vec::new(), Vec::new());
        for &(k, v) in &keys {
            let tv = timed::view(doc, k, now);
            if tv.until.is_some() || tv.ended.is_some() {
                continue;
            }
            let shown = clip(&val::repr_py(v), 80);
            if let Some(why) = product.still_decides(doc, k, v, now) {
                still.push(format!("{k} = {shown} | {why}"));
                continue;
            }
            // `settings revert KEY` ends either, so they are named beside the review rows, not among them.
            let cat = &product.cat;
            if !cat.has(k) {
                let why = match cat.resolve_key(k) {
                    Some(canon) => format!("the old name of {canon}, which is set by its own name; `settings revert {k}` takes out this one alone"),
                    None => {
                        let why = product.known_elsewhere(k).unwrap_or_else(|| "no reader is known here; look for the name before you revert it".to_string());
                        format!("{why}; `settings revert {k}` ends it")
                    }
                };
                absent.push(format!("{k} = {shown} | no catalog entry: {why}"));
                continue;
            }
            if let Some(default) = cat.default_of(k) {
                let effective = cat
                    .entry(k)
                    .and_then(|e| super::catalog::resolve_words_override(e, default, v))
                    .map(|(resolved, _)| resolved);
                let cmp = effective.as_ref().unwrap_or(v);
                if val::py_eq(cmp, default) {
                    equal.push(format!("{k} = {shown} | equals its shipped default: the override changes nothing; `settings revert {k} --default` ends it"));
                    continue;
                }
            }
            let found = cached
                .and_then(|c| c.latest_writes.get(k))
                .map(|w| (w.at, w.ts.as_str(), w.who.as_str(), w.why.as_str()))
                .or_else(|| latest_owned.get(k).map(|w| (w.at, w.ts.as_str(), w.who.as_str(), w.why.as_str())));
            match found {
                None => listed.push(format!("{k} = {shown} | no ledger row: nothing records who set it or why")),
                Some((at, ts, who, why)) => {
                    let age = (now - at) / 86400.0;
                    if let (true, Some(p)) = (age > days, temporary_phrase(why, &condition).or_else(|| temporary_phrase(why, &temporary))) {
                        listed.push(format!("{k} = {shown} | set {ts} by {who} ({age:.0} days) | [{p}] {}", clip(why, 160)));
                    }
                }
            }
        }
        let mut out = vec![format!(
            "{head}: {} of {} host overrides to review: a reason that names a condition or a trial older than {days} \
             days ({STALE_DAYS}), or no ledger row; read only, nothing is reverted",
            listed.len(),
            keys.len()
        )];
        out.extend(listed);
        if absent.len() + equal.len() > 0 {
            out.push(format!(
                "{head}: {} overrides of {} change nothing: {} stand in no catalog entry of this release and {} equal \
                 their shipped default; `settings revert KEY --default --because TEXT` ends each, nothing here reverts it. Read \
                 `settings history KEY` first: the reason may hold a person's order that something else has to carry",
                absent.len() + equal.len(),
                keys.len(),
                absent.len(),
                equal.len()
            ));
            out.extend(absent.into_iter().chain(equal));
        }
        if !still.is_empty() {
            out.push(format!("{head}: {} overrides of {} still decide, though they look like the kinds above: no sweep may take them", still.len(), keys.len()));
            out.extend(still);
        }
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
