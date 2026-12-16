//! Gen3 land/keeper.py carried_by and land/checks/learn.py's v1 store. Carrier evidence
//! explains a merge; it never chooses the first red state or the seat to notify.

use super::state::{mainline, read_json_object, write_json_atomic};
use super::tree::{imports_module, module_name, TESTS};
use crate::land::git::{self, is_oid};
use crate::pushhook::select::{select_modules, ImportMode};
use fleetd_infra::glob::fnmatch_case;
use fleetd_infra::pyjson::dumps_value;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

const CARRIED_READ: usize = 12;

/// One immutable selection for *all* culprits of a verdict. Only `learn` consumes it.
pub(super) struct Selection<'a> {
    top: &'a Path,
    bound: Duration,
    tip: &'a str,
    conf: Value,
    store: Option<PathBuf>,
    doc: Value,
}

fn matches(path: &str, key: &str) -> bool {
    if key.contains(['*', '?', '[']) { fnmatch_case(path, key) } else { path == key }
}

fn live(edge: &Value, lands: u64) -> bool {
    lands == 0 || edge["hits_since"].as_u64().unwrap_or(0) < lands
}

impl<'a> Selection<'a> {
    pub(super) fn read(top: &'a Path, tip: &'a str, bound: Duration) -> Result<Option<Self>, String> {
        let defaults = git::run(top, &["show", &format!("{tip}:fabd/defaults.json")], bound, &[]);
        if !defaults.ok() { return Ok(None); } // No Python selection on a native workspace.
        let settings: Value = fleetd_infra::json::decode(defaults.out.as_bytes()).map_err(|e| e.to_string())?;
        let conf = &settings["project"]["land"]["select"];
        if !conf.is_object() || conf["tests_root"].as_str().unwrap_or(TESTS) != TESTS { return Ok(None); }
        let mut doc = json!({"version": 1, "edges": {}});
        let mut store = None;
        if let Some(name) = conf["learned_edges_file"].as_str().filter(|n| !n.is_empty()) {
            // The judged tree cannot direct keeper writes outside the clone or into Git's own files.
            if !name.ends_with(".json") || Path::new(name).file_name().and_then(|s| s.to_str()) != Some(name) {
                return Err("learned_edges_file must be a JSON filename in the git common dir".into());
            }
            let common = git::run(top, &["rev-parse", "--path-format=absolute", "--git-common-dir"], bound, &[]);
            if !common.ok() || !Path::new(common.out.trim()).is_absolute() { return Err("git common dir unread".into()); }
            let path = Path::new(common.out.trim()).join(name);
            let prior = read_json_object(&path, "learned edges")?;
            if !prior.is_empty() || path.try_exists().map_err(|e| e.to_string())? {
                doc = Value::Object(prior);
                if doc["version"] != 1 || !doc["edges"].as_object().is_some_and(|rows| rows.values().all(|row| {
                    row.as_object().is_some_and(|edges| edges.values().all(Value::is_object))
                })) { return Err("unrecognized learned-edge store; left unchanged".into()); }
            }
            store = Some(path);
        }
        Ok(Some(Self { top, bound, tip, conf: conf.clone(), store, doc }))
    }

    fn paths(&self, before: &str, after: &str) -> Result<Vec<String>, String> {
        let (rc, out, _) = git::run_bytes(self.top, &["diff", "--name-only", "--no-renames", "-z", before, after], self.bound, &[], None);
        if rc != 0 { return Err(format!("cannot read paths at {after}")); }
        let names = std::str::from_utf8(&out).map_err(|e| e.to_string())?;
        Ok(names.split_terminator('\0').map(str::to_owned).collect())
    }

    fn lands(&self) -> u64 { self.conf["edge_lands_without_catch"].as_u64().unwrap_or(20) }

    /// The native pushhook takes import facts, not a Git revision. Supply only witnessed
    /// direct imports and touches at this child, plus live, prior v1 edges. A missing
    /// transitive/guard fact is not evidence for a carrier (nor evidence of innocence).
    fn reached(&self, child: &str, culprit: &str, modules: &BTreeSet<&str>) -> Option<BTreeSet<String>> {
        let paths = self.paths(&format!("{child}^1"), child).ok()?;
        let changed: BTreeSet<_> = paths.iter().filter_map(|p| module_name(p)).collect();
        let listed = git::run(self.top, &["ls-tree", "-r", "--name-only", "-z", child, "--", TESTS], self.bound, &[]);
        if !listed.ok() { return None; }
        let mut tests = BTreeSet::new();
        let mut imports = BTreeMap::new();
        for path in listed.out.split_terminator('\0') {
            let Some(module) = module_name(path).filter(|m| modules.contains(m.as_str())) else { continue };
            if !changed.is_empty() && !changed.contains(&module) {
                let src = git::run(self.top, &["show", &format!("{child}:{path}")], self.bound, &[]);
                if !src.ok() { return None; }
                // Only a plain import header. Don't treat an import inside a string as a fact.
                let mut deps = BTreeSet::new();
                for line in src.out.lines().map(str::trim) {
                    if line.is_empty() || line.starts_with('#') { continue; }
                    if !line.starts_with("import ") && !line.starts_with("from ") { break; }
                    deps.extend(changed.iter().filter(|m| imports_module(line, path, m)).cloned());
                }
                imports.insert(module.clone(), deps);
            }
            tests.insert(module);
        }
        let picked = select_modules(ImportMode::OneLevel, &tests, &changed, &imports, &BTreeMap::new(), &BTreeMap::new(), &changed);
        let mut reached: BTreeSet<_> = picked.modules.into_iter().collect();
        for (key, row) in self.doc["edges"].as_object()? {
            if !paths.iter().any(|path| matches(path, key)) { continue; }
            for (module, edge) in row.as_object()? {
                // A delivery retry must not credit an edge this same merge wrote earlier.
                if tests.contains(module) && edge["culprit_sha"] != culprit && live(edge, self.lands()) {
                    reached.insert(module.clone());
                }
            }
        }
        Some(reached)
    }

    pub(super) fn carried_by(&self, before: &str, culprit: &str, modules: &BTreeSet<&str>) -> Option<Vec<String>> {
        let parents = git::run(self.top, &["log", "-1", "--format=%P", culprit], self.bound, &[]);
        if !parents.ok() || parents.out.split_whitespace().count() < 2 { return None; }
        let commits = git::run(self.top, &["log", "--no-merges", "--format=%H %s", &format!("--max-count={}", CARRIED_READ + 1),
            &format!("{before}..{culprit}")], self.bound, &[]);
        if !commits.ok() || commits.out.lines().count() > CARRIED_READ { return None; }
        let mut counts = BTreeMap::new();
        let mut carried = Vec::new();
        for line in commits.out.lines() {
            let (child, subject) = line.split_once(' ')?;
            if !is_oid(child) { return None; }
            let mut include = false;
            for module in self.reached(child, culprit, modules)? {
                let n = counts.entry(module).or_insert(0);
                *n += 1;
                include |= *n <= 4;
            }
            if include { carried.push(format!("{} {}", &child[..8], subject.chars().take(60).collect::<String>())); }
        }
        Some(carried)
    }

    /// A whole, fully read verdict without a new red has no attribution pass to age its edges.
    pub(super) fn age(self, reference: &str, state_dir: &Path) -> Result<(), String> {
        if self.doc["edges"].as_object().is_none_or(Map::is_empty) { return Ok(()); }
        let steps = match self.doc["aged_through"].as_str().filter(|s| is_oid(s)) {
            Some(aged) if aged == self.tip => return Ok(()),
            Some(aged) => mainline(self.top, aged, self.tip, reference, self.bound, state_dir)?,
            None => Vec::new(),
        };
        self.learn(&steps, &BTreeMap::new(), 0.0)
    }

    pub(super) fn learn(mut self, steps: &[(String, String)], caught: &BTreeMap<usize, BTreeSet<&str>>, now: f64) -> Result<(), String> {
        let Some(path) = self.store.as_ref() else { return Ok(()) };
        let lands = self.lands();
        let start = steps.iter().position(|(_, after)| self.doc["aged_through"] == *after).map_or(0, |i| i + 1);
        let mut hits = Vec::new();
        for (i, (before, after)) in steps.iter().enumerate() {
            // The watermark bounds aging, not catches: a previously unread red can
            // become attributable on a later pass through this very same range.
            if i < start && !caught.contains_key(&i) { continue; }
            let paths = self.paths(before, after)?;
            if i < start {
                hits.push((after, paths, &caught[&i]));
                continue;
            }
            for (key, row) in self.doc["edges"].as_object_mut().unwrap() {
                if !paths.iter().any(|p| matches(p, key)) { continue; }
                for (module, edge) in row.as_object_mut().unwrap() {
                    if !caught.get(&i).is_some_and(|ms| ms.contains(module.as_str())) {
                        edge["hits_since"] = json!(edge["hits_since"].as_u64().unwrap_or(0).saturating_add(1));
                    }
                }
            }
            if let Some(modules) = caught.get(&i) { hits.push((after, paths, modules)); }
        }
        for (culprit, paths, modules) in hits {
            for p in paths {
                for module in modules {
                    if self.doc["edges"][&p][*module]["culprit_sha"] != *culprit {
                        self.doc["edges"][&p][*module] = json!({"created_at": now, "culprit_sha": culprit, "hits_since": 0});
                    }
                }
            }
        }
        self.doc["aged_through"] = json!(self.tip);
        // Gen3 learn.fit: evict expired, then oldest, before an atomic whole-store replacement.
        let cap = self.conf["learned_edges_max"].as_u64().unwrap_or(200) as usize;
        let bytes = self.conf["learned_edges_bytes"].as_u64().unwrap_or(65536) as usize;
        let mut rows = Vec::new();
        for (key, row) in self.doc["edges"].as_object().unwrap() {
            for (module, edge) in row.as_object().unwrap() {
                rows.push((live(edge, lands), edge["created_at"].as_f64().unwrap_or(0.0), key.clone(), module.clone()));
            }
        }
        rows.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.total_cmp(&b.1)));
        let mut rows = rows.into_iter();
        while (cap > 0 && rows.len() > cap) || (bytes > 0 && dumps_value(&self.doc, Some(1), true).len() + 1 > bytes) {
            let (_, _, key, module) = rows.next().ok_or("learned_edges_bytes too small even for empty store")?;
            let row = self.doc["edges"][&key].as_object_mut().unwrap();
            row.remove(&module);
            if row.is_empty() { self.doc["edges"].as_object_mut().unwrap().remove(&key); }
        }
        write_json_atomic(path, &self.doc)
    }
}
