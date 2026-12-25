//! `MapIndex`'s public answer half: `query`, `regions` and `trailhead`, the three forms `fleet map` serves.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::Path;
use std::os::unix::fs::MetadataExt;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Instant;

use fleetd_infra::text::{dsan, launder};
use serde_json::{Map as JsonMap, Value as JsonValue};

use super::folds::{task_stamp, task_val_str, RoomsFold};
use super::markdown::md_title;
use super::render::{QueryResult, RegionEntry, RegionsResult, SourceRecord, TrailheadResult};
use super::{
    boxmap, jparse, relock, short_path, terms_of, ReaderOutcome, BUILDING, FOLDED, OPEN_STATUSES,
    SOURCES, STATE_BUILDING, STATE_NOT_SET_UP, STATE_TIMED_OUT, STATE_UNREADABLE,
};
use crate::store_model::load_all_rows_shared;

impl super::MapIndex {
    pub fn query(
        self: &Arc<Self>,
        q: &str,
        budget: Option<usize>,
        sources: Option<&[String]>,
        project: Option<&str>,
        deadline_s: Option<f64>,
        region: Option<&str>,
    ) -> QueryResult {
        let t0 = Instant::now();
        let budget = budget.unwrap_or_else(|| self.int_setting("map.budget_lines", 30));
        let key_name = if deadline_s.is_none() {
            "map.wall_budget_s"
        } else {
            "the caller's deadline_s"
        };
        let deadline_s = deadline_s.unwrap_or_else(|| self.float_setting("map.wall_budget_s", 3.0));
        let want: Vec<String> = match sources {
            Some(s) if !s.is_empty() => s.to_vec(),
            _ => SOURCES.iter().map(|s| s.to_string()).collect(),
        };
        let terms = terms_of(q, &self.stopwords());
        let mut out = QueryResult {
            query: q.to_string(),
            terms: terms.clone(),
            budget,
            project: project.map(str::to_string),
            elapsed_ms: 0,
            error: None,
            region: None,
            sources: Vec::new(),
            answered: Vec::new(),
            unanswered: Vec::new(),
            partial: false,
        };
        let bad: Vec<&str> = want
            .iter()
            .map(String::as_str)
            .filter(|s| !SOURCES.contains(s))
            .collect();
        if !bad.is_empty() {
            out.error = Some(format!(
                "unknown source: {} (sources: {})",
                bad.join(", "),
                SOURCES.join(", ")
            ));
            return out;
        }
        if terms.is_empty() {
            out.error = Some(format!("empty query: '{q}' has no searchable words"));
            return out;
        }
        let mut region_name: Option<String> = None;
        if let Some(reg) = region {
            let (kind, name, why) = self.region_project(reg);
            let mut rm = JsonMap::new();
            rm.insert("address".into(), JsonValue::String(reg.to_string()));
            rm.insert("kind".into(), JsonValue::String(kind));
            rm.insert(
                "project".into(),
                match &name {
                    Some(n) => JsonValue::String(n.clone()),
                    None => JsonValue::Null,
                },
            );
            rm.insert("known".into(), JsonValue::Bool(why.is_none()));
            rm.insert(
                "reason".into(),
                match &why {
                    Some(w) => JsonValue::String(w.clone()),
                    None => JsonValue::Null,
                },
            );
            out.region = Some(JsonValue::Object(rm));
            if let Some(w) = why {
                out.error = Some(w.clone());
                out.sources = want
                    .iter()
                    .map(|s| SourceRecord::unknown(s, STATE_UNREADABLE, w.clone(), 0))
                    .collect();
                return out;
            }
            region_name = name;
        }

        let until = t0 + fleetd_infra::time::safe_duration_secs(deadline_s.max(0.0));
        let rem_for_build = until
            .saturating_duration_since(Instant::now())
            .as_secs_f64();
        self.current(true, Some(rem_for_build));

        // Run `cv` in a parallel thread beside the in-memory readers.
        let cv_slot: Arc<Mutex<Option<(ReaderOutcome, Instant, Instant)>>> =
            Arc::new(Mutex::new(None));
        let cv_cv = Arc::new(Condvar::new());
        let has_cv = want.iter().any(|s| s == "cv");
        if has_cv {
            let me = Arc::clone(self);
            let terms_c = terms.clone();
            let proj_c = project.map(str::to_string);
            let reg_c = region_name.clone();
            let slot_c = Arc::clone(&cv_slot);
            let cv_c = Arc::clone(&cv_cv);
            let _ = thread::Builder::new()
                .name("map-cv".to_string())
                .spawn(move || {
                    let res = fleetd_infra::dutyio::fold("map-cv", || me.run_source("cv", &terms_c, proj_c.as_deref(), until, reg_c.as_deref()));
                    *relock(&slot_c) = Some(res);
                    cv_c.notify_all();
                });
        }

        let mut got: HashMap<String, (ReaderOutcome, Instant, Instant)> = HashMap::new();
        for s in &want {
            if s != "cv" {
                let res = self.run_source(s, &terms, project, until, region_name.as_deref());
                got.insert(s.clone(), res);
            }
        }

        if has_cv {
            let mut guard = relock(&cv_slot);
            while guard.is_none() {
                let now = Instant::now();
                if now >= until {
                    break;
                }
                let rem = until.saturating_duration_since(now);
                let (g, tr) = cv_cv
                    .wait_timeout(guard, rem)
                    .unwrap_or_else(|e| e.into_inner());
                guard = g;
                if tr.timed_out() {
                    break;
                }
            }
            if let Some(res) = guard.take() {
                got.insert("cv".to_string(), res);
            }
        }

        let mut recs = Vec::with_capacity(want.len());
        for s in &want {
            let (outcome, began, ended) = got
                .remove(s)
                .unwrap_or((ReaderOutcome::Timeout, t0, Instant::now()));
            let ms = ended.saturating_duration_since(began).as_millis() as i64;
            match outcome {
                ReaderOutcome::Timeout => {
                    if FOLDED.contains(&s.as_str()) {
                        if let Some((st, why)) = self.not_built(s) {
                            recs.push(SourceRecord::unknown(s, st, why, ms));
                            continue;
                        }
                    }
                    let msg = if began > until {
                        format!(
                            "timed out: the wall was {deadline_s}s ({key_name}) and was spent before this source started"
                        )
                    } else {
                        format!(
                            "timed out: the wall was {deadline_s}s ({key_name}); this source was cut after {ms} ms"
                        )
                    };
                    recs.push(SourceRecord::unknown(s, STATE_TIMED_OUT, msg, ms));
                }
                ReaderOutcome::Unready { state, why } => {
                    recs.push(SourceRecord::unknown(s, state, why, ms));
                }
                ReaderOutcome::Ok {
                    mut hits,
                    mut count,
                    exact,
                    as_of,
                    reason,
                } => {
                    if let Some(ref reg) = region_name {
                        let before = hits.len();
                        hits.retain(|h| h.project.as_deref() == Some(reg.as_str()));
                        count = count.saturating_sub(before - hits.len());
                    }
                    recs.push(SourceRecord::ok(s, count, exact, ms, as_of, hits, reason));
                }
            }
        }

        self.allot(&mut recs, budget);
        out.answered = recs
            .iter()
            .filter(|r| r.readable)
            .map(|r| r.source.clone())
            .collect();
        out.unanswered = recs
            .iter()
            .filter(|r| !r.readable)
            .map(|r| (r.source.clone(), r.state.clone(), r.reason.clone()))
            .collect();
        out.partial = !out.unanswered.is_empty()
            || recs.iter().any(|r| r.readable && r.reason.is_some());
        out.sources = recs;
        out.elapsed_ms = t0.elapsed().as_millis() as i64;
        out
    }

    pub fn regions(&self, project: Option<&str>) -> RegionsResult {
        let t0 = Instant::now();
        let mut regs: Vec<RegionEntry> = Vec::new();
        let mut avail: Vec<SourceRecord> = Vec::new();

        // 1. projects
        {
            let b = Instant::now();
            let mut rows = Vec::new();
            for (n, rec) in self.active_projects(project) {
                let p = rec.get("path").and_then(JsonValue::as_str).unwrap_or("");
                rows.push(RegionEntry {
                    kind: "project".into(),
                    name: n.clone(),
                    address: format!("project:{n}"),
                    drill: format!("fleet map --trailhead {n}"),
                    count: None,
                    gist: self.gist(&short_path(p)),
                    project: Some(n),
                    source: "projects".into(),
                    extra: JsonMap::new(),
                });
            }
            avail.push(SourceRecord::avail("projects", rows.len(), b.elapsed().as_millis() as i64));
            regs.extend(rows);
        }

        // 2. lanes
        {
            let b = Instant::now();
            let mut rows = Vec::new();
            for (n, rec) in self.active_projects(project) {
                let p = rec.get("path").and_then(JsonValue::as_str).unwrap_or("");
                let wt = Path::new(p).join(".git").join("worktrees");
                if let Ok(rd) = fs::read_dir(&wt) {
                    let trees = rd.count();
                    rows.push(RegionEntry {
                        kind: "lanes".into(),
                        name: n.clone(),
                        address: format!("lanes:{n}"),
                        drill: format!("fab work list --json (in {})", short_path(p)),
                        count: Some(trees),
                        gist: self.gist("worktrees"),
                        project: Some(n),
                        source: "lanes".into(),
                        extra: JsonMap::new(),
                    });
                }
            }
            avail.push(SourceRecord::avail("lanes", rows.len(), b.elapsed().as_millis() as i64));
            regs.extend(rows);
        }

        // 3. rooms
        {
            let b = Instant::now();
            match &self.chat_dir {
                None => {
                    avail.push(SourceRecord::unknown(
                        "rooms",
                        STATE_UNREADABLE,
                        "no chat index is bound to this fleetd".to_string(),
                        b.elapsed().as_millis() as i64,
                    ));
                }
                Some(chat_dir) => match RoomsFold::list_rooms(chat_dir) {
                    Err(e) => {
                        avail.push(SourceRecord::unknown(
                            "rooms",
                            STATE_UNREADABLE,
                            launder(&e),
                            b.elapsed().as_millis() as i64,
                        ));
                    }
                    Ok(_) if self.replaying.load(Ordering::Acquire) => {
                        avail.push(SourceRecord::unknown(
                            "rooms",
                            STATE_BUILDING,
                            BUILDING.to_string(),
                            b.elapsed().as_millis() as i64,
                        ));
                    }
                    Ok(all_names) => {
                        let names: Vec<String> = all_names
                            .into_iter()
                            .filter(|n| project.is_none_or(|p| n.starts_with(p)))
                            .collect();
                        let state = relock(&self.rooms.state);
                        let mut rows = Vec::new();
                        for room in names {
                            let (count, last_bytes) = match state.rooms.get(&room) {
                                Some(h) => (Some(h.rows), Some(h.last.as_slice())),
                                None => (None, None),
                            };
                            let gist_raw = last_bytes
                                .and_then(|b| std::str::from_utf8(b).ok())
                                .and_then(|s| jparse(s).ok())
                                .and_then(|v| match v {
                                    JsonValue::Object(m) => {
                                        let from = m.get("from").and_then(JsonValue::as_str).unwrap_or("");
                                        let text = m.get("text").and_then(JsonValue::as_str).unwrap_or("");
                                        Some(format!("{}: {text}", dsan(from)))
                                    }
                                    _ => None,
                                })
                                .unwrap_or_default();
                            rows.push(RegionEntry {
                                kind: "room".into(),
                                name: room.clone(),
                                address: format!("room:{room}"),
                                drill: format!("fleet chat read --room {room}"),
                                count,
                                gist: self.gist(&gist_raw),
                                project: None,
                                source: "rooms".into(),
                                extra: JsonMap::new(),
                            });
                        }
                        avail.push(SourceRecord::avail("rooms", rows.len(), b.elapsed().as_millis() as i64));
                        regs.extend(rows);
                    }
                },
            }
        }

        // 4. store
        {
            let b = Instant::now();
            let entries = load_all_rows_shared(
                &self.fleet_global,
                project,
                crate::time::now(),
            );
            let mut by: BTreeMap<String, usize> = BTreeMap::new();
            for e in entries {
                let t = if e.entry_type.is_empty() { "?" } else { e.entry_type.as_str() };
                *by.entry(format!("store:{t}")).or_insert(0) += 1;
                if !e.display.domain.is_empty() {
                    *by.entry(format!("store:domain:{}", e.display.domain)).or_insert(0) += 1;
                }
            }
            let mut rows = Vec::new();
            let pflag = crate::store_cmd_argv::project_flag(project);
            for (k, c) in by {
                let name = k.strip_prefix("store:").unwrap_or(&k).to_string();
                let drill = if k.matches(':').count() == 1 {
                    format!("fleet store list --type {name}{pflag}")
                } else {
                    format!("fleet store list --all{pflag}")
                };
                rows.push(RegionEntry {
                    kind: "store-domain".into(),
                    name,
                    address: k,
                    drill,
                    count: Some(c),
                    gist: String::new(),
                    project: project.map(str::to_string),
                    source: "store".into(),
                    extra: JsonMap::new(),
                });
            }
            avail.push(SourceRecord::avail("store", rows.len(), b.elapsed().as_millis() as i64));
            regs.extend(rows);
        }

        // 5. journals
        {
            let b = Instant::now();
            let mut rows = Vec::new();
            for d in self.journal_roots() {
                let name = Path::new(&d)
                    .parent()
                    .and_then(Path::file_name)
                    .and_then(|s| s.to_str())
                    .unwrap_or("")
                    .to_string();
                if let Some(p) = project {
                    if name != p {
                        continue;
                    }
                }
                let files = self.journals.walk(Path::new(&d));
                let newest = files
                    .iter()
                    .filter_map(|p| {
                        let m = fs::metadata(p).ok()?;
                        let ns = (m.mtime() as i128) * 1_000_000_000 + (m.mtime_nsec() as i128);
                        let base = Path::new(p).file_name()?.to_str()?.to_string();
                        Some((ns, base))
                    })
                    .max()
                    .map(|(_, b)| b)
                    .unwrap_or_default();
                rows.push(RegionEntry {
                    kind: "journal".into(),
                    name: name.clone(),
                    address: short_path(&d),
                    drill: format!("ls {d}"),
                    count: Some(files.len()),
                    gist: self.gist(&newest),
                    project: Some(name),
                    source: "journals".into(),
                    extra: JsonMap::new(),
                });
            }
            avail.push(SourceRecord::avail("journals", rows.len(), b.elapsed().as_millis() as i64));
            regs.extend(rows);
        }

        // 6. docs
        {
            let b = Instant::now();
            let roots = self.doc_roots();
            let missing: Vec<&String> = roots.iter().filter(|r| !Path::new(r).is_dir()).collect();
            if !missing.is_empty() {
                let joined = missing.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", ");
                avail.push(SourceRecord::unknown(
                    "docs",
                    STATE_UNREADABLE,
                    format!("doc root {joined} is not a directory (map.doc_roots)"),
                    b.elapsed().as_millis() as i64,
                ));
            } else {
                let mut rows = Vec::new();
                for r in &roots {
                    let base = Path::new(r)
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or(r)
                        .to_string();
                    let count = self.docs.walk(Path::new(r)).len();
                    rows.push(RegionEntry {
                        kind: "docs".into(),
                        name: base,
                        address: short_path(r),
                        drill: format!("ls {r}"),
                        count: Some(count),
                        gist: String::new(),
                        project: None,
                        source: "docs".into(),
                        extra: JsonMap::new(),
                    });
                }
                avail.push(SourceRecord::avail("docs", rows.len(), b.elapsed().as_millis() as i64));
                regs.extend(rows);
            }
        }

        // 7. verbs
        {
            let b = Instant::now();
            match self.verbs() {
                Err(why) => {
                    avail.push(SourceRecord::unknown(
                        "verbs",
                        STATE_UNREADABLE,
                        why,
                        b.elapsed().as_millis() as i64,
                    ));
                }
                Ok(vrows) => {
                    let mut rows = Vec::with_capacity(vrows.len());
                    for (n, doc) in vrows {
                        rows.push(RegionEntry {
                            kind: "highway".into(),
                            name: n.clone(),
                            address: n.clone(),
                            drill: format!("{n} --help"),
                            count: None,
                            gist: self.gist(doc),
                            project: None,
                            source: "verbs".into(),
                            extra: JsonMap::new(),
                        });
                    }
                    avail.push(SourceRecord::avail("verbs", rows.len(), b.elapsed().as_millis() as i64));
                    regs.extend(rows);
                }
            }
        }

        {
            let b = Instant::now();
            let policy = boxmap::Policy {
                url: self.str_setting("map.box_map.url", ""),
                timeout_s: self.float_setting("map.box_map.timeout_s", 2.0),
                max_bytes: self.int_setting("map.box_map.max_bytes", 1_048_576),
                stale_after_s: self.float_setting("map.box_map.stale_after_s", 2100.0),
            };
            match boxmap::read(&policy) {
                Err(_) if policy.url.is_empty() => avail.push(SourceRecord::unknown("boxes", STATE_NOT_SET_UP, "map.box_map.url names no box map".into(), 0)),
                Err(why) => avail.push(SourceRecord::unknown(
                    "boxes",
                    STATE_UNREADABLE,
                    why,
                    b.elapsed().as_millis() as i64,
                )),
                Ok(map) => {
                    let rows = map.regions(|g| self.gist(g));
                    let mut rec = SourceRecord::avail("boxes", rows.len(), b.elapsed().as_millis() as i64);
                    rec.as_of = Some(map.as_of);
                    rec.extra = map.meta;
                    avail.push(rec);
                    regs.extend(rows);
                }
            }
        }

        RegionsResult {
            project: project.map(str::to_string),
            regions: regs,
            sources: avail,
            elapsed_ms: t0.elapsed().as_millis() as i64,
        }
    }

    pub fn trailhead(self: &Arc<Self>, project: &str) -> TrailheadResult {
        let t0 = Instant::now();
        let budget = self.int_setting("map.trailhead_lines", 24);
        let each = self.int_setting("map.trailhead_each", 3);
        let rec = self.projects().get(project).cloned();
        let proj_path = rec
            .as_ref()
            .and_then(|r| r.get("path"))
            .and_then(JsonValue::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("UNREGISTERED");
        let mut lines = vec![format!("trailhead {project}: {}", short_path(proj_path))];
        self.current(true, None);
        let mut avail: Vec<SourceRecord> = Vec::new();

        // 1. journals
        if self.replaying.load(Ordering::Acquire) {
            lines.push(format!("journals: {BUILDING}"));
            avail.push(SourceRecord::unknown("journals", STATE_BUILDING, BUILDING.to_string(), 0));
        } else {
            let docs = relock(&self.journals.state).docs.clone();
            let mut files: Vec<(i128, String)> = docs
                .into_iter()
                .filter(|(p, _)| {
                    Path::new(p)
                        .parent()
                        .and_then(Path::parent)
                        .and_then(Path::file_name)
                        .and_then(|s| s.to_str())
                        == Some(project)
                })
                .map(|(p, m)| (m.mtime_ns(), p))
                .collect();
            files.sort_by(|a, b| b.cmp(a));
            let mut out = Vec::new();
            for (_, p) in files.into_iter().take(each) {
                let (line, title) = md_title(Path::new(&p));
                let fallback = Path::new(&p)
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or(&p);
                let g = if title.is_empty() { fallback } else { title.as_str() };
                out.push(format!("  journal {}:{line} {}", short_path(&p), self.gist(g)));
            }
            lines.push(format!("journals {}", out.len()));
            avail.push(SourceRecord::avail("journals", out.len(), 0));
            lines.extend(out);
        }

        // 2. tasks
        {
            let not_built = self.not_built("tasks");
            let (union, why) = {
                let g = relock(&self.tasks.state);
                (g.union.clone(), g.why.clone())
            };
            let err = not_built.or_else(|| why.map(|w| (STATE_UNREADABLE, w)));
            if let Some((state, w)) = err {
                if state == STATE_BUILDING {
                    lines.push(format!("tasks: {w}"));
                } else {
                    lines.push(format!("tasks {}: {w}", state.to_uppercase()));
                }
                avail.push(SourceRecord::unknown("tasks", state, w, 0));
            } else if let Some(union) = union {
                let ranks: Vec<String> = self
                    .setting("tasks.priorities")
                    .and_then(|v| match v {
                        JsonValue::Array(a) => Some(
                            a.into_iter()
                                .filter_map(|x| x.as_str().map(str::to_string))
                                .collect(),
                        ),
                        _ => None,
                    })
                    .filter(|v: &Vec<String>| !v.is_empty())
                    .unwrap_or_else(|| vec!["P0".into(), "P1".into(), "P2".into(), "P3".into()]);
                let shown: Vec<String> = ranks.into_iter().take(2).collect();
                let mut rows: Vec<(usize, f64, String, String, String)> = Vec::new();
                for urow in &union.rows {
                    let r = &urow.whole;
                    if r.get("project").and_then(JsonValue::as_str) != Some(project) {
                        continue;
                    }
                    let status = task_val_str(r.get("status"));
                    if !OPEN_STATUSES.contains(&status.as_str()) {
                        continue;
                    }
                    let prio = task_val_str(r.get("priority"));
                    let Some(rank_idx) = shown.iter().position(|s| s == &prio) else {
                        continue;
                    };
                    let title = task_val_str(r.get("title"));
                    rows.push((rank_idx, task_stamp(r).unwrap_or(0.0), urow.rid.clone(), prio, title));
                }
                rows.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| b.1.total_cmp(&a.1)));
                let mut out = Vec::new();
                for (_, _, rid, prio, title) in rows.into_iter().take(each) {
                    out.push(format!(
                        "  task {rid} {}",
                        self.gist(&format!("[{prio}] {title}"))
                    ));
                }
                lines.push(format!("tasks {}", out.len()));
                avail.push(SourceRecord::avail("tasks", out.len(), 0));
                lines.extend(out);
            } else {
                let w = "no task fold is bound to this fleetd".to_string();
                lines.push(format!("tasks UNREADABLE: {w}"));
                avail.push(SourceRecord::unknown("tasks", STATE_UNREADABLE, w, 0));
            }
        }

        // 3. store
        {
            let target_scope = format!("project:{project}");
            let es = load_all_rows_shared(
                &self.fleet_global,
                Some(project),
                crate::time::now(),
            )
            .into_iter()
            .filter(|e| e.scope == target_scope)
            .collect::<Vec<_>>();
            let pinned = es.iter().filter(|e| e.load_class == "always").count();
            let line = format!(
                "  store fleet store list --project {project} {} project entries, {pinned} pinned",
                es.len()
            );
            lines.push("store 1".to_string());
            lines.push(line);
            avail.push(SourceRecord::avail("store", 1, 0));
        }

        // 4. rooms
        if self.replaying.load(Ordering::Acquire) {
            lines.push(format!("rooms: {BUILDING}"));
            avail.push(SourceRecord::unknown("rooms", STATE_BUILDING, BUILDING.to_string(), 0));
        } else {
            let state = relock(&self.rooms.state);
            let mut rows: Vec<(usize, String)> = state
                .rooms
                .iter()
                .filter(|(n, _)| n.starts_with(project))
                .map(|(n, h)| (h.rows, n.clone()))
                .collect();
            rows.sort_by(|a, b| b.cmp(a));
            let mut out = Vec::new();
            for (c, n) in rows.into_iter().take(each) {
                out.push(format!("  room room:{n} {c} rows"));
            }
            lines.push(format!("rooms {}", out.len()));
            avail.push(SourceRecord::avail("rooms", out.len(), 0));
            lines.extend(out);
        }

        // 5. verbs
        {
            let mut out = Vec::new();
            if let Ok(vrows) = self.verbs() {
                for (n, doc) in vrows.iter().take(each) {
                    out.push(format!("  verb {n} {}", self.gist(doc)));
                }
            }
            lines.push(format!("verbs {}", out.len()));
            avail.push(SourceRecord::avail("verbs", out.len(), 0));
            lines.extend(out);
        }

        lines.truncate(budget);
        TrailheadResult {
            project: project.to_string(),
            lines,
            sources: avail,
            elapsed_ms: t0.elapsed().as_millis() as i64,
        }
    }
}

