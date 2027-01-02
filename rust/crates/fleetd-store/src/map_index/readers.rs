//! `MapIndex`'s per-source readers: the eight sources `query` answers from, and the wall-budgeted dispatch and
//! budgeting that serve them.

use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::time::Instant;

use fleetd_infra::text::dsan;
use serde_json::Value as JsonValue;

use super::folds::{CommitKey, FilesFold};
use super::folds::{format_ymd_utc, run_bounded_cmd, task_stamp, task_text, task_val_str};
use super::markdown::{best_section, md_title};
use super::render::SourceRecord;
use super::wordindex::parse_ts_epoch_str;
use super::{
    coverage, entry_typed_id, has_all, jparse, map_source_cap, read_bounded, relock, room_project,
    search_word, seat_claude_roots, short_path, wcount, ReaderOutcome, CHAT_TRIES, MAP_CAP_CHAT,
    MAP_CAP_COMMITS, MAP_CAP_TASKS, MAP_CV_LIMIT, MAP_CV_MAX_INFLIGHT, MAP_MD_PARSE_FACTOR,
    MAP_PARSE_CAP_BYTES, MAX_FILE_READ_BYTES, OPEN_STATUSES, STATE_UNREADABLE,
};
use crate::store_model::load_all_rows_shared;

impl super::MapIndex {
    fn read_store(
        &self,
        terms: &[String],
        project: Option<&str>,
        until: Instant,
        region: Option<&str>,
    ) -> ReaderOutcome {
        if Instant::now() > until {
            return ReaderOutcome::Timeout;
        }
        let floor = self.floor(terms);
        let entries = load_all_rows_shared(
            &self.fleet_global,
            region.or(project),
            crate::time::now(),
        );
        let mut hits = Vec::new();
        for e in &entries {
            if Instant::now() > until {
                return ReaderOutcome::Timeout;
            }
            let low = format!(
                "{} {} {} {} {}",
                e.id, e.statement, e.moves, e.keywords, e.display.domain
            )
            .to_lowercase();
            let matched = coverage(&low, terms);
            if matched.len() < floor {
                continue;
            }
            let owner = e.scope.strip_prefix("project:").map(str::to_string);
            let tid = entry_typed_id(e);
            let id_low = e.id.to_lowercase();
            let id_bonus = terms.iter().filter(|t| id_low.contains(t.as_str())).count();
            let pinned_bonus = if e.load_class == "always" { 1 } else { 0 };
            let score = (10 * matched.len() + 2 * id_bonus + pinned_bonus) as f64;
            let gist_src = if !e.statement.is_empty() {
                e.statement.as_str()
            } else {
                e.id.as_str()
            };
            let drill = match owner.as_deref().filter(|p| crate::store_scope::valid_project(p)) {
                Some(p) => format!("fleet store get {tid} --project {}", fleetd_infra::shell::quote(p)),
                None => format!("fleet store get {tid}"),
            };
            hits.push(self.hit(
                "store",
                tid.clone(),
                gist_src,
                drill,
                score,
                None,
                owner,
            ));
        }
        hits.sort_by(|a, b| b.score.total_cmp(&a.score));
        let n = hits.len();
        ReaderOutcome::Ok {
            hits,
            count: n,
            exact: true,
            as_of: None,
            reason: None,
        }
    }

    fn read_tasks(
        &self,
        terms: &[String],
        until: Instant,
        region: Option<&str>,
    ) -> ReaderOutcome {
        if Instant::now() > until {
            return ReaderOutcome::Timeout;
        }
        if let Some((st, why)) = self.not_built("tasks") {
            return ReaderOutcome::Unready { state: st, why };
        }
        let (union, docs, pos, as_of, why) = {
            let g = relock(&self.tasks.state);
            (
                g.union.clone(),
                g.docs.clone(),
                g.pos.clone(),
                g.as_of,
                g.why.clone(),
            )
        };
        if let Some(w) = why {
            return ReaderOutcome::Unready {
                state: STATE_UNREADABLE,
                why: w,
            };
        }
        let Some(union) = union else {
            return ReaderOutcome::Unready {
                state: STATE_UNREADABLE,
                why: "no task fold is bound to this fleetd".to_string(),
            };
        };
        let floor = self.floor(terms);
        let (counts, exact) = self.tasks.words.counted(terms);
        let cap = MAP_CAP_TASKS;

        if let (Some(counts), true) = (counts, exact) {
            let mut ranked: Vec<(i64, f64, usize, String)> = Vec::new();
            for (slot, n) in counts {
                if n < floor {
                    continue;
                }
                let Some(rid) = self.tasks.words.get_key(slot) else {
                    continue;
                };
                let Some(held) = docs.get(&rid) else {
                    continue;
                };
                if held.slot != slot {
                    continue;
                }
                if let Some(reg) = region {
                    if held.project.as_deref() != Some(reg) {
                        continue;
                    }
                }
                let title_hits = terms
                    .iter()
                    .filter(|t| held.title_low.contains(t.as_str()))
                    .count();
                let score = (10 * n + if held.is_open { 4 } else { 0 } + 2 * title_hits) as i64;
                let p = pos.get(&rid).copied().unwrap_or(usize::MAX);
                ranked.push((score, held.stamp.unwrap_or(0.0), p, rid));
                if ranked.len().is_multiple_of(4096) && Instant::now() > until {
                    return ReaderOutcome::Timeout;
                }
            }
            ranked.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.total_cmp(&a.1)).then_with(|| a.2.cmp(&b.2)));
            let total = ranked.len();
            let mut hits = Vec::new();
            for (score, _, _, rid) in ranked.into_iter().take(cap) {
                let held = docs.get(&rid);
                let urow = union.get(&rid);
                let title = urow
                    .map(|r| task_val_str(r.whole.get("title")))
                    .unwrap_or_default();
                let priority = urow
                    .map(|r| task_val_str(r.whole.get("priority")))
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "-".to_string());
                let status = urow
                    .map(|r| task_val_str(r.whole.get("status")))
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "?".to_string());
                hits.push(self.hit(
                    "tasks",
                    rid.clone(),
                    &format!("[{priority} {status}] {title}"),
                    format!("fab task show {rid}"),
                    score as f64,
                    held.and_then(|h| h.stamp),
                    held.and_then(|h| h.project.clone()),
                ));
            }
            return ReaderOutcome::Ok {
                hits,
                count: total,
                exact: true,
                as_of,
                reason: None,
            };
        }

        // Non-exact fallback: scan candidate rids.
        let mut hits = Vec::new();
        for urow in &union.rows {
            if Instant::now() > until {
                return ReaderOutcome::Timeout;
            }
            let row = &urow.whole;
            let proj = row.get("project").and_then(JsonValue::as_str);
            if let Some(reg) = region {
                if proj != Some(reg) {
                    continue;
                }
            }
            let full = super::folds::resolve_task_row(urow);
            let low = task_text(&urow.rid, &full).to_lowercase();
            let matched = coverage(&low, terms);
            if matched.len() < floor {
                continue;
            }
            let title = task_val_str(row.get("title"));
            let title_low = title.to_lowercase();
            let status = task_val_str(row.get("status"));
            let status_s = if status.is_empty() { "?" } else { status.as_str() };
            let priority = task_val_str(row.get("priority"));
            let prio_s = if priority.is_empty() { "-" } else { priority.as_str() };
            let score = (10 * matched.len()
                + if OPEN_STATUSES.contains(&status_s) { 4 } else { 0 }
                + 2 * terms.iter().filter(|t| title_low.contains(t.as_str())).count())
                as f64;
            hits.push(self.hit(
                "tasks",
                urow.rid.clone(),
                &format!("[{prio_s} {status_s}] {title}"),
                format!("fab task show {}", urow.rid),
                score,
                task_stamp(row),
                proj.map(str::to_string),
            ));
        }
        hits.sort_by(|a, b| {
            b.score
                .total_cmp(&a.score)
                .then_with(|| b.ts.unwrap_or(0.0).total_cmp(&a.ts.unwrap_or(0.0)))
        });
        let total = hits.len();
        ReaderOutcome::Ok {
            hits,
            count: total,
            exact: true,
            as_of,
            reason: None,
        }
    }

    #[allow(clippy::too_many_arguments)] // the source's fold, terms, deadline and its two row filters
    fn read_md<F, K>(
        &self,
        source: &str,
        fold: &FilesFold,
        terms: &[String],
        until: Instant,
        recency: bool,
        owner: F,
        keep_root: K,
    ) -> ReaderOutcome
    where
        F: Fn(&str) -> Option<String>,
        K: Fn(&str) -> bool,
    {
        if Instant::now() > until {
            return ReaderOutcome::Timeout;
        }
        if let Some((st, why)) = self.not_built(source) {
            return ReaderOutcome::Unready { state: st, why };
        }
        let (docs, pos, order, missing) = {
            let g = relock(&fold.state);
            (
                g.docs.clone(),
                g.pos.clone(),
                g.order.clone(),
                g.missing.clone(),
            )
        };
        if !missing.is_empty() {
            return ReaderOutcome::Unready {
                state: STATE_UNREADABLE,
                why: format!("root {} is not a directory", missing.join(", ")),
            };
        }
        let (matched_paths, exact) = fold.words.match_keys(terms, terms.len());
        let candidates: Vec<String> = match matched_paths {
            None => order,
            Some(set) => {
                let mut v: Vec<String> = set.into_iter().filter(|p| pos.contains_key(p)).collect();
                v.sort_by_key(|p| pos.get(p).copied().unwrap_or(usize::MAX));
                v
            }
        };

        let mut found: Vec<(String, i128, usize)> = Vec::new();
        for path in candidates {
            let Some(held) = docs.get(&path) else {
                continue;
            };
            if !keep_root(&path) {
                continue;
            }
            if Instant::now() > until {
                return ReaderOutcome::Timeout;
            }
            if exact && recency {
                found.push((path, held.mtime_ns(), 0));
                continue;
            }
            let Ok(raw) = read_bounded(Path::new(&path), MAX_FILE_READ_BYTES) else {
                continue;
            };
            let low = String::from_utf8_lossy(&raw).to_lowercase();
            if has_all(&low, terms) {
                let occ: usize = terms.iter().map(|t| wcount(&low, t, false)).sum();
                found.push((path, held.mtime_ns(), occ));
            }
        }

        let named = |path: &str| -> usize {
            let base = Path::new(path)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_lowercase();
            terms.iter().filter(|t| base.contains(t.as_str())).count()
        };
        found.sort_by(|a, b| {
            let na = named(&a.0);
            let nb = named(&b.0);
            let va: i128 = if recency { a.1 } else { a.2 as i128 };
            let vb: i128 = if recency { b.1 } else { b.2 as i128 };
            nb.cmp(&na).then_with(|| vb.cmp(&va))
        });

        let cap_src = map_source_cap(source);
        let factor = MAP_MD_PARSE_FACTOR;
        let takes_len = (cap_src * factor).min(found.len());
        let parse_cap = MAP_PARSE_CAP_BYTES;

        let mut hits = Vec::new();
        let mut cut: Option<String> = None;
        let mut parsed = 0usize;
        let mut capped = 0usize;

        for (path, mtime_ns, _) in &found[..takes_len] {
            if Instant::now() > until {
                cut = Some(format!(
                    "the wall cut the section parse after {parsed} of {takes_len} files"
                ));
                break;
            }
            let file_size = docs.get(path).map(|m| m.sig.size).unwrap_or(0);
            if parse_cap > 0 && file_size > parse_cap {
                let (line, head) = md_title(Path::new(path));
                let gist_s = if head.is_empty() {
                    "(over the parse cap)".to_string()
                } else {
                    head
                };
                hits.push(self.hit(
                    source,
                    format!("{}:{line}", short_path(path)),
                    &gist_s,
                    format!("Read {path} offset {line}"),
                    (4 * named(path) + 2) as f64,
                    Some((*mtime_ns as f64) / 1e9),
                    owner(path),
                ));
                capped += 1;
                continue;
            }
            let sec = match best_section(Path::new(path), terms, until) {
                Ok(s) => s,
                Err("timeout") => {
                    cut = Some(format!(
                        "the wall cut the section parse after {parsed} of {takes_len} files"
                    ));
                    break;
                }
                Err(_) => continue,
            };
            parsed += 1;
            let head_low = sec.head.to_lowercase();
            let gist_raw = if !sec.head.is_empty() && terms.iter().any(|t| head_low.contains(t.as_str())) {
                sec.head.as_str()
            } else {
                let trimmed = sec.text.trim_matches(|c| matches!(c, '#' | '-' | '*' | ' '));
                if !trimmed.is_empty() {
                    trimmed
                } else {
                    sec.head.as_str()
                }
            };
            let score = (4 * named(path) + if sec.whole { 2 } else { 0 }) as f64
                + (sec.occ.min(50) as f64) / 50.0;
            hits.push(self.hit(
                source,
                format!("{}:{}", short_path(path), sec.line),
                gist_raw,
                format!("Read {path} offset {}", sec.line),
                score,
                Some((*mtime_ns as f64) / 1e9),
                owner(path),
            ));
        }

        if capped > 0 {
            let plural = if capped == 1 { "" } else { "s" };
            let over = format!(
                "{capped} file{plural} over the {parse_cap}-byte parse cap named by title, not read for a section"
            );
            cut = match cut {
                None => Some(over),
                Some(prev) => Some(format!("{prev}; {over}")),
            };
        }

        if recency {
            hits.sort_by(|a, b| {
                let sa = (a.score / 2.0).floor() as i64;
                let sb = (b.score / 2.0).floor() as i64;
                sb.cmp(&sa)
                    .then_with(|| b.ts.unwrap_or(0.0).total_cmp(&a.ts.unwrap_or(0.0)))
            });
        } else {
            hits.sort_by(|a, b| {
                b.score
                    .total_cmp(&a.score)
                    .then_with(|| b.ts.unwrap_or(0.0).total_cmp(&a.ts.unwrap_or(0.0)))
            });
        }

        ReaderOutcome::Ok {
            hits,
            count: found.len(),
            exact: true,
            as_of: None,
            reason: cut,
        }
    }

    fn read_journals(&self, terms: &[String], until: Instant, region: Option<&str>) -> ReaderOutcome {
        let owner = |path: &str| -> Option<String> {
            Path::new(path)
                .parent()
                .and_then(Path::parent)
                .and_then(Path::file_name)
                .and_then(|s| s.to_str())
                .map(str::to_string)
        };
        self.read_md("journals", &self.journals, terms, until, true, owner, |p| {
            match region {
                None => true,
                Some(r) => owner(p).as_deref() == Some(r),
            }
        })
    }

    fn read_docs(&self, terms: &[String], until: Instant, region: Option<&str>) -> ReaderOutcome {
        let owned: Vec<(String, Option<String>)> = if region.is_some() {
            self.doc_roots()
                .into_iter()
                .map(|r| {
                    let o = self.project_for_cwd(&r);
                    (r, o)
                })
                .collect()
        } else {
            Vec::new()
        };
        let owner = |path: &str| -> Option<String> {
            for (r, o) in &owned {
                let prefix = format!("{}/", r.trim_end_matches('/'));
                if path.starts_with(&prefix) {
                    return o.clone();
                }
            }
            None
        };
        self.read_md("docs", &self.docs, terms, until, false, owner, |p| {
            match region {
                None => true,
                Some(r) => owner(p).as_deref() == Some(r),
            }
        })
    }

    fn read_commits(&self, terms: &[String], until: Instant, region: Option<&str>) -> ReaderOutcome {
        if Instant::now() > until {
            return ReaderOutcome::Timeout;
        }
        if let Some((st, why)) = self.not_built("commits") {
            return ReaderOutcome::Unready { state: st, why };
        }
        let (held, why_map, as_of) = {
            let g = relock(&self.commits.state);
            (g.held.clone(), g.why.clone(), g.as_of)
        };
        let mut notes: Vec<String> = why_map
            .iter()
            .map(|(n, w)| format!("repo {n} UNKNOWN: {w}"))
            .collect();
        if held.is_empty() {
            if !notes.is_empty() {
                return ReaderOutcome::Unready {
                    state: STATE_UNREADABLE,
                    why: notes.join("; "),
                };
            }
            return ReaderOutcome::Ok {
                hits: Vec::new(),
                count: 0,
                exact: true,
                as_of,
                reason: None,
            };
        }
        let floor = self.floor(terms);
        let (counts_opt, mut exact) = self.commits.words.counted(terms);
        let mut capped_repos: Vec<&super::folds::RepoHeld> = held
            .values()
            .filter(|h| h.truncated && region.is_none_or(|reg| h.project.as_deref() == Some(reg)))
            .collect();
        capped_repos.sort_by(|a, b| a.name.cmp(&b.name));
        for h in capped_repos {
            exact = false;
            let cap = h.window.1;
            let note = match h.slots.iter().map(|(ts, _)| *ts).min() {
                Some(oldest) => format!(
                    "repo {} commits capped at {cap} (oldest indexed {}; older commits omitted)",
                    h.name,
                    format_ymd_utc(oldest)
                ),
                None => format!("repo {} commits capped at {cap} (older commits omitted)", h.name),
            };
            notes.push(note);
        }
        let counts: HashMap<usize, usize> = match counts_opt {
            Some(c) => c,
            None => {
                exact = false;
                let mut m = HashMap::new();
                for h in held.values() {
                    for &(_, s) in &h.slots {
                        if let Some(k) = self.commits.words.get_key(s) {
                            m.insert(s, coverage(&k.subject_low, terms).len());
                        }
                    }
                }
                m
            }
        };
        let mut ranked: Vec<(i64, i64, usize, CommitKey)> = Vec::new();
        for (idx, (slot, n)) in counts.into_iter().enumerate() {
            if idx % 4096 == 0 && Instant::now() > until {
                return ReaderOutcome::Timeout;
            }
            if n < floor {
                continue;
            }
            let Some(k) = self.commits.words.get_key(slot) else {
                continue;
            };
            if let Some(reg) = region {
                if k.project.as_deref() != Some(reg) {
                    continue;
                }
            }
            let subj_bonus = terms
                .iter()
                .filter(|t| k.subject_low.contains(t.as_str()))
                .count();
            let score = (10 * n + 2 * subj_bonus) as i64;
            ranked.push((score, k.ts, slot, k));
        }
        ranked.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)).then_with(|| a.2.cmp(&b.2)));
        let total = ranked.len();
        let cap = MAP_CAP_COMMITS;
        let mut hits = Vec::new();
        for (score, _, _, k) in ranked.into_iter().take(cap) {
            let short_sha: String = k.sha.chars().take(10).collect();
            let date = format_ymd_utc(k.ts);
            hits.push(self.hit(
                "commits",
                format!("{}:{short_sha}", k.name),
                &format!("{date} {}", k.subject),
                format!("git -C {} show {short_sha}", short_path(&k.path)),
                score as f64,
                Some(k.ts as f64),
                k.project,
            ));
        }
        ReaderOutcome::Ok {
            hits,
            count: total,
            exact,
            as_of,
            reason: if notes.is_empty() { None } else { Some(notes.join("; ")) },
        }
    }

    fn read_chat(&self, terms: &[String], until: Instant, region: Option<&str>) -> ReaderOutcome {
        if Instant::now() > until {
            return ReaderOutcome::Timeout;
        }
        if let Some((st, why)) = self.not_built("chat") {
            return ReaderOutcome::Unready { state: st, why };
        }
        let Some(chat_dir) = &self.chat_dir else {
            return ReaderOutcome::Unready {
                state: STATE_UNREADABLE,
                why: "no chat dir is bound to this fleetd".to_string(),
            };
        };
        let (slots_opt, exact) = self.rooms.words.slots(terms, terms.len());
        let slots: Vec<usize> = match slots_opt {
            Some(s) => s.into_iter().collect(),
            None => self.rooms.words.live_slots(),
        };
        let project_names: Vec<String> = if region.is_some() {
            self.projects().keys().cloned().collect()
        } else {
            Vec::new()
        };
        let cap = MAP_CAP_CHAT;

        let (order, room_names, offsets, lengths, stamps) = {
            let g = relock(&self.rooms.state);
            let ord: HashMap<String, usize> = g
                .rooms
                .keys()
                .enumerate()
                .map(|(i, r)| (r.clone(), i))
                .collect();
            (
                ord,
                g.room_names.clone(),
                g.offset.clone(),
                g.length.clone(),
                g.ts.clone(),
            )
        };

        let mut mine: HashMap<String, bool> = HashMap::new();
        let mut matched_rows: Vec<(f64, usize, u64, usize, String)> = Vec::new();
        for (i, s) in slots.into_iter().enumerate() {
            if i % 4096 == 0 && Instant::now() > until {
                return ReaderOutcome::Timeout;
            }
            let Some(rid) = self.rooms.words.get_key(s) else {
                continue;
            };
            let Some(room) = room_names.get(rid) else {
                continue;
            };
            let Some(&ord) = order.get(room) else {
                continue;
            };
            if let Some(reg) = region {
                let ok = *mine
                    .entry(room.clone())
                    .or_insert_with(|| room_project(room, &project_names).as_deref() == Some(reg));
                if !ok {
                    continue;
                }
            }
            let ts = stamps.get(s).copied().unwrap_or(f64::NAN);
            let ts_key = if ts.is_nan() { 0.0 } else { ts };
            let off = offsets.get(s).copied().unwrap_or(0);
            matched_rows.push((ts_key, ord, off, s, room.clone()));
        }

        let seen_total = matched_rows.len();
        matched_rows.sort_by(|a, b| {
            b.0.total_cmp(&a.0)
                .then_with(|| a.1.cmp(&b.1))
                .then_with(|| a.2.cmp(&b.2))
        });
        let take_n = if exact { cap } else { cap.saturating_mul(CHAT_TRIES) };
        let mut count: usize = if exact { seen_total } else { 0 };
        let mut hits = Vec::new();
        let mut handles: HashMap<String, File> = HashMap::new();

        for (_, _, at, s, room) in matched_rows.into_iter().take(take_n) {
            if exact && hits.len() >= cap {
                break;
            }
            if Instant::now() > until {
                return ReaderOutcome::Timeout;
            }
            let len = lengths.get(s).copied().unwrap_or(0) as usize;
            let file = match handles.entry(room.clone()) {
                std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
                std::collections::hash_map::Entry::Vacant(v) => {
                    let Ok(f) = File::open(chat_dir.join(format!("{room}.jsonl"))) else {
                        continue;
                    };
                    v.insert(f)
                }
            };
            if file.seek(SeekFrom::Start(at)).is_err() {
                continue;
            }
            let mut raw = vec![0u8; len];
            if file.read_exact(&mut raw).is_err() {
                continue;
            }
            let raw_str = String::from_utf8_lossy(&raw);
            if !exact && !has_all(&raw_str.to_lowercase(), terms) {
                continue;
            }
            let Ok(JsonValue::Object(obj)) = jparse(&raw_str) else {
                if exact {
                    count = count.saturating_sub(1);
                }
                continue;
            };
            let text = obj
                .get("text")
                .and_then(JsonValue::as_str)
                .unwrap_or("");
            if !has_all(&text.to_lowercase(), terms) {
                if exact {
                    count = count.saturating_sub(1);
                }
                continue;
            }
            if !exact {
                count += 1;
            }
            if hits.len() < cap {
                let rid = obj
                    .get("id")
                    .and_then(JsonValue::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("?");
                let from = obj
                    .get("from")
                    .and_then(JsonValue::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("?");
                // `pk.parse_ts_epoch(m.get("ts"))`: only a string is a timestamp (a number is None, as in Python).
                let ts_val = obj.get("ts").and_then(|v| match v {
                    JsonValue::String(s) => parse_ts_epoch_str(s).map(|n| n as f64),
                    _ => None,
                });
                hits.push(self.hit(
                    "chat",
                    format!("room:{room}:{rid}"),
                    &format!("{}: {text}", dsan(from)),
                    format!("fleet chat read --id {rid} --full"),
                    1.0,
                    ts_val,
                    region.map(str::to_string),
                ));
            }
        }
        ReaderOutcome::Ok {
            hits,
            count,
            exact: true,
            as_of: None,
            reason: None,
        }
    }

    fn read_cv(&self, terms: &[String], until: Instant, region: Option<&str>) -> ReaderOutcome {
        // With no cv here the source answers empty and says why: nothing is asked, and nothing reads as broken.
        let exe = match fleetd_infra::cv::cv_here(&self.str_setting("sessions.cv_exe")) {
            Ok(Ok(program)) => program,
            Ok(Err(why)) => return ReaderOutcome::Unready { state: STATE_UNREADABLE, why },
            Err(_) => {
                let reason = Some(fleetd_infra::cv::NO_CV_HERE.to_owned());
                return ReaderOutcome::Ok { hits: Vec::new(), count: 0, exact: true, as_of: None, reason };
            }
        };
        let limit = MAP_CV_LIMIT;
        let now = Instant::now();
        if now >= until {
            return ReaderOutcome::Timeout;
        }
        let left = until.saturating_duration_since(now);
        let refused: Vec<&String> = terms.iter().filter(|t| !search_word(t)).collect();
        if !refused.is_empty() || terms.is_empty() {
            let repr = format!(
                "[{}]",
                refused
                    .iter()
                    .map(|s| format!("'{s}'"))
                    .collect::<Vec<_>>()
                    .join(", ")
            );
            return ReaderOutcome::Unready {
                state: STATE_UNREADABLE,
                why: format!(
                    "cv query refused: punctuation fragments or numbers {repr}; no terms were dropped"
                ),
            };
        }
        let ceiling = MAP_CV_MAX_INFLIGHT;
        {
            let mut seats = relock(&self.cv_seats);
            if *seats >= ceiling {
                return ReaderOutcome::Unready {
                    state: STATE_UNREADABLE,
                    why: format!(
                        "cv is already running {ceiling} searches; this one was refused, not queued"
                    ),
                };
            }
            *seats += 1;
        }
        let query_str = terms.join(" ");
        let args = vec![
            "--frozen".to_string(),
            "search".to_string(),
            "--json".to_string(),
            "--limit".to_string(),
            limit.to_string(),
            "--".to_string(),
            query_str,
        ];
        // catalog.py `cv_env(home)`: the caller's CLUSTERVISION_CLAUDE_ROOTS first, then every seat's transcript root
        // (deduped, first seen), so cv searches the seats' sessions as the Python front's cv leg does; and
        // `with_cv_tmpdir`: `sessions.cv_tmpdir` becomes TMPDIR only when it names a directory here.
        let mut envs: Vec<(&str, String)> = Vec::new();
        let mut roots: Vec<String> = std::env::var("CLUSTERVISION_CLAUDE_ROOTS")
            .unwrap_or_default()
            .split(':')
            .filter(|part| !part.is_empty())
            .map(String::from)
            .collect();
        for seat_root in seat_claude_roots(&self.fleet_global) {
            if !roots.contains(&seat_root) {
                roots.push(seat_root);
            }
        }
        if !roots.is_empty() {
            envs.push(("CLUSTERVISION_CLAUDE_ROOTS", roots.join(":")));
        }
        let tmpdir = fleetd_infra::settings_read::off_if_unread(
            self.setting("sessions.cv_tmpdir")
                .and_then(|v| v.as_str().map(str::to_string)),
        )
        .trim()
        .to_string();
        if !tmpdir.is_empty() && Path::new(&tmpdir).is_dir() {
            envs.push(("TMPDIR", tmpdir));
        }
        let env_refs: Vec<(&str, &str)> = envs.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let cmd_res = run_bounded_cmd(&exe, &args, &env_refs, left);
        {
            let mut seats = relock(&self.cv_seats);
            *seats = seats.saturating_sub(1);
        }
        let (rc, out, _err) = match cmd_res {
            Ok(v) => v,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return ReaderOutcome::Unready {
                    state: STATE_UNREADABLE,
                    why: fleetd_infra::cv::CV_CLAUSE.to_string(),
                };
            }
            Err(e) if e.kind() == std::io::ErrorKind::TimedOut => {
                return ReaderOutcome::Timeout;
            }
            Err(e) => {
                return ReaderOutcome::Unready {
                    state: STATE_UNREADABLE,
                    why: format!("OSError: {e}"),
                };
            }
        };
        let out_str = String::from_utf8_lossy(&out);
        let trimmed = out_str.trim();
        if rc != 0 || !(trimmed.starts_with('[') || trimmed.starts_with('{')) {
            return ReaderOutcome::Unready {
                state: STATE_UNREADABLE,
                why: "cv search answered without its JSON hits".to_string(),
            };
        }
        let Ok(parsed) = jparse(trimmed) else {
            return ReaderOutcome::Unready {
                state: STATE_UNREADABLE,
                why: "cv search answered without its JSON hits".to_string(),
            };
        };
        let (rows, total) = match parsed {
            JsonValue::Array(a) => (a, None),
            JsonValue::Object(m) => {
                let total = match m.get("total") {
                    Some(JsonValue::Number(n)) => n.as_u64().map(|u| u as usize),
                    _ => None,
                };
                match m.get("hits") {
                    Some(JsonValue::Array(a)) => (a.clone(), total),
                    _ => {
                        return ReaderOutcome::Unready {
                            state: STATE_UNREADABLE,
                            why: "cv search answered without its JSON hits".to_string(),
                        };
                    }
                }
            }
            _ => {
                return ReaderOutcome::Unready {
                    state: STATE_UNREADABLE,
                    why: "cv search answered without its JSON hits".to_string(),
                };
            }
        };
        let raw_len = rows.len();
        let mut hits = Vec::new();
        for h in rows {
            let sid = h
                .get("id")
                .and_then(JsonValue::as_str)
                .unwrap_or("")
                .to_string();
            let owner = if region.is_some() {
                let cwd = h.get("cwd").and_then(JsonValue::as_str).unwrap_or("");
                self.project_for_cwd(cwd)
            } else {
                None
            };
            if let Some(reg) = region {
                if owner.as_deref() != Some(reg) {
                    continue;
                }
            }
            let updated: String = h
                .get("updated_at")
                .and_then(JsonValue::as_str)
                .unwrap_or("")
                .chars()
                .take(10)
                .collect();
            let title = h
                .get("title")
                .and_then(JsonValue::as_str)
                .filter(|s| !s.is_empty())
                .or_else(|| h.get("snippet").and_then(JsonValue::as_str))
                .unwrap_or("");
            let score = match h.get("score") {
                Some(JsonValue::Number(n)) => n.as_f64().unwrap_or(0.0),
                _ => 0.0,
            };
            hits.push(self.hit(
                "cv",
                format!("cv:{sid}"),
                &format!("{updated} {title}"),
                format!("cv show {sid}"),
                score,
                None,
                owner,
            ));
        }
        if region.is_none() {
            if let Some(t) = total {
                return ReaderOutcome::Ok {
                    hits,
                    count: t,
                    exact: true,
                    as_of: None,
                    reason: None,
                };
            }
        }
        let count = hits.len();
        ReaderOutcome::Ok {
            hits,
            count,
            exact: raw_len < limit,
            as_of: None,
            reason: None,
        }
    }

    fn read_verbs(&self, terms: &[String], until: Instant, region: Option<&str>) -> ReaderOutcome {
        if region.is_some() {
            return ReaderOutcome::Ok {
                hits: Vec::new(),
                count: 0,
                exact: true,
                as_of: None,
                reason: None,
            };
        }
        if Instant::now() > until {
            return ReaderOutcome::Timeout;
        }
        let rows = match self.verbs() {
            Ok(r) => r,
            Err(why) => {
                return ReaderOutcome::Unready {
                    state: STATE_UNREADABLE,
                    why,
                };
            }
        };
        let mut hits = Vec::new();
        for (name, doc) in rows {
            if Instant::now() > until {
                return ReaderOutcome::Timeout;
            }
            let combined = format!("{name} {doc}").to_lowercase();
            if !has_all(&combined, terms) {
                continue;
            }
            let name_low = name.to_lowercase();
            let name_hits = terms.iter().filter(|t| name_low.contains(t.as_str())).count();
            let score = (3 * name_hits) as f64 + 1.0 / (1.0 + (doc.len() as f64) / 400.0);
            hits.push(self.hit(
                "verbs",
                name.clone(),
                doc,
                format!("{name} --help"),
                score,
                None,
                None,
            ));
        }
        hits.sort_by(|a, b| b.score.total_cmp(&a.score));
        let count = hits.len();
        ReaderOutcome::Ok {
            hits,
            count,
            exact: true,
            as_of: None,
            reason: None,
        }
    }

    pub(super) fn run_source(
        &self,
        source: &str,
        terms: &[String],
        project: Option<&str>,
        until: Instant,
        region: Option<&str>,
    ) -> (ReaderOutcome, Instant, Instant) {
        let began = Instant::now();
        let outcome = if began > until {
            ReaderOutcome::Timeout
        } else {
            match source {
                "store" => self.read_store(terms, project, until, region),
                "tasks" => self.read_tasks(terms, until, region),
                "journals" => self.read_journals(terms, until, region),
                "docs" => self.read_docs(terms, until, region),
                "commits" => self.read_commits(terms, until, region),
                "chat" => self.read_chat(terms, until, region),
                "cv" => self.read_cv(terms, until, region),
                "verbs" => self.read_verbs(terms, until, region),
                _ => ReaderOutcome::Unready {
                    state: STATE_UNREADABLE,
                    why: format!("unknown source: {source}"),
                },
            }
        };
        let ended = Instant::now();
        (outcome, began, ended)
    }

    pub(super) fn allot(&self, recs: &mut [SourceRecord], budget: usize) {
        let mut room = budget.saturating_sub(recs.len());
        let caps: Vec<usize> = recs
            .iter()
            .map(|r| map_source_cap(&r.source).min(r.hits.len()))
            .collect();
        let mut take = vec![0usize; recs.len()];
        let mut moved = true;
        while room > 0 && moved {
            moved = false;
            for i in 0..recs.len() {
                if room > 0 && take[i] < caps[i] {
                    take[i] += 1;
                    room -= 1;
                    moved = true;
                }
            }
        }
        for (i, r) in recs.iter_mut().enumerate() {
            r.hits.truncate(take[i]);
            r.shown = r.hits.len();
            if r.readable {
                r.truncated = r.shown < r.count.unwrap_or(0) || !r.count_exact;
            }
        }
    }

    // -- public query / regions / trailhead ------------------------------
}
