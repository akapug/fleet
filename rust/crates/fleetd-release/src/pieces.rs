//! `fleet pieces`: uninstall any one piece of fleet, its settings with it, and put it back.
//! Ports gen3 `fleetd/pieces.py` (759 lines) and `fleetd/piecekeys.py` (57 lines) onto Duty 7,
//! writing settings through `fleetd_store::SettingsDuty` (`Product::set_key` / `revert_keys`)
//! and storing estate records under `<global>/pieces/`.

use fleetd_infra::argv::{self, Arity, FlagSpec, Grammar, NextValue, Positionals, Repeat, Terminator, UnknownOption, ValueForm};
use fleetd_infra::crypto::{hex_encode, random_bytes};
use fleetd_infra::duty::CliAnswer;
use fleetd_infra::fs::{open_no_follow, read_regular, replace_atomic, LockGuard, ReplaceOptions};
use fleetd_infra::time::UtcTimestamp;
use fleetd_store::settings::ops::Fold;
use fleetd_store::settings::products::{self, Product};
use fleetd_store::settings::products_write::{RevertOpts, SetOpts, WriteResult};
use fleetd_store::settings::val::{self, Value as StoreVal};
use fleetd_store::SettingsDuty;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

const SHIPPED_PIECES_JSON: &str = include_str!("shipped_pieces.json");
const DIR: &str = "pieces";
const OFF: &str = "off.json";
const REMOVED: &str = "removed";
const RESTORED: &str = "restored";
const MANIFEST: &str = "manifest.json";
const JOURNAL: &str = "journal.jsonl";
const BEFORE: &str = "before";
const SEQ_FILE: &str = ".commit-seq";
const FOUNDATION: &str = "foundation";
const NEEDS_CAPS: [&str; 2] = ["settings.set", "settings.revert"];
const UNCHANGED_TAIL: &str = "nothing was written and nobody was told";
const USAGE: &str = "usage: fleet pieces [list] | fleet pieces show PIECE | fleet pieces uninstall PIECE [--apply] [--because TEXT] | fleet pieces restore RUN [--apply] [--because TEXT]";

#[derive(Debug, Deserialize)]
struct Table {
    pieces: BTreeMap<String, PieceRow>,
}

#[derive(Debug, Deserialize)]
struct PieceRow {
    kind: String,
    doc: String,
    #[serde(default)] needs: Vec<String>,
    #[serde(default)] settings: Vec<String>,
    #[serde(default)] routes: Vec<String>,
    #[serde(default)] members: BTreeMap<String, Vec<String>>,
    #[serde(default)] services: Vec<String>,
    #[serde(default)] links: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
enum Step {
    Off { prefixes: Vec<String> },
    Member {
        product: String,
        key: String,
        item: String,
        before: Vec<String>,
        after: Vec<String>,
        had_override: bool,
        #[serde(default)]
        absent_before: bool,
    },
    Key { product: String, key: String, value: Value },
    Kept {
        product: String,
        key: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        item: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        value: Option<Value>,
    },
}

#[derive(Debug, Serialize, Deserialize)]
struct RunManifest {
    run: String,
    piece: String,
    who: String,
    because: String,
    at: String,
    steps: Vec<Step>,
}

#[derive(Debug, Deserialize)]
struct JournalRow {
    step: usize,
}

enum PiecesErr {
    Refused(String),
    RawRefused(String),
    Unchanged { subject: String, state: String },
}

fn shipped_table() -> &'static Table {
    static TABLE: OnceLock<Table> = OnceLock::new();
    TABLE.get_or_init(|| serde_json::from_str(SHIPPED_PIECES_JSON).expect("shipped_pieces.json"))
}

fn prefixes_of(row: &PieceRow) -> Vec<String> {
    row.settings.iter().map(|p| if p.contains('.') { p.clone() } else { format!("{p}.") }).collect()
}

fn key_owner<'a>(table: &'a Table, key: &str) -> Option<&'a str> {
    let mut best: Option<(usize, &'a str)> = None;
    for (name, row) in &table.pieces {
        for prefix in prefixes_of(row) {
            if key.starts_with(&prefix) && best.is_none_or(|(len, _)| prefix.len() > len) {
                best = Some((prefix.len(), name.as_str()));
            }
        }
    }
    best.map(|(_, name)| name)
}

fn join_or(items: &[String], empty: &str) -> String { if items.is_empty() { empty.to_owned() } else { items.join(", ") } }
fn json_str(v: &Value) -> String { serde_json::to_string(v).unwrap_or_else(|_| "null".to_owned()) }
fn os_err(e: impl std::fmt::Display) -> PiecesErr { PiecesErr::Refused(format!("OSError: {e}")) }
fn val_err(e: impl std::fmt::Display) -> PiecesErr { PiecesErr::Refused(format!("ValueError: {e}")) }
fn off_run<'a>(off: &'a Map<String, Value>, name: &str) -> Option<&'a str> { off.get(name).and_then(|r| r.get("run")).and_then(Value::as_str) }
fn ok_lines(lines: Vec<String>) -> Result<CliAnswer, PiecesErr> { Ok(CliAnswer { lines, notes: Vec::new(), rc: 0 }) }
fn has_cap(caps: &BTreeSet<String>, cap: &str) -> bool { caps.contains("*") || caps.contains(cap) }
fn lookup_list(product: &Product, key: &str) -> Vec<String> { product.lookup(key, None).map(|(v, _)| list_strings(&v)).unwrap_or_default() }

fn list_strings(v: &StoreVal) -> Vec<String> {
    val::as_list(v).map(|xs| xs.iter().filter_map(StoreVal::as_str).map(str::to_owned).collect()).unwrap_or_default()
}

fn ensure_dir_0700(dir: &Path) -> Result<(), PiecesErr> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new().mode(0o700).recursive(true).create(dir).map_err(os_err)
    }
    #[cfg(not(unix))]
    { fs::create_dir_all(dir).map_err(os_err) }
}

fn read_json_optional(path: &Path) -> Result<Option<Value>, PiecesErr> {
    match read_regular(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map(Some).map_err(val_err),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(os_err(e)),
    }
}

fn write_json_atomic(path: &Path, value: &Value) -> Result<(), PiecesErr> {
    if let Some(parent) = path.parent() { ensure_dir_0700(parent)?; }
    let mut out = serde_json::to_string_pretty(value).map_err(val_err)?;
    out.push('\n');
    replace_atomic(path, out.as_bytes(), ReplaceOptions { mode: 0o600 }).map_err(os_err)
}

fn append_journal(bundle: &Path, step: usize, phase: &str) -> Result<(), PiecesErr> {
    let mut row = Map::new();
    row.insert("step".into(), json!(step));
    row.insert(phase.into(), json!(true));
    let line = serde_json::to_string(&Value::Object(row)).map_err(val_err)?;
    let mut file = open_no_follow(&bundle.join(JOURNAL), OpenOptions::new().create(true).append(true), true).map_err(os_err)?;
    writeln!(file, "{line}").map_err(os_err)?;
    file.sync_all().map_err(os_err)
}

fn caller_caps(caller: Option<&Value>) -> BTreeSet<String> {
    caller.and_then(|c| c.get("capabilities")).and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_str).map(str::to_owned).collect())
        .unwrap_or_default()
}

fn caller_name(caller: Option<&Value>) -> String {
    caller.and_then(|c| c.get("name")).and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or("unknown").to_owned()
}

fn format_utc_iso(now_secs: u64) -> String {
    UtcTimestamp::from_unix_parts(now_secs as i64, 0).map(|ts| ts.format_utc_seconds()).unwrap_or_else(|| format!("{now_secs}"))
}

fn insert_at_prior_pos(now: &[String], item: &str, before: &[String]) -> Vec<String> {
    let mut out = now.to_vec();
    let after = before.iter().position(|x| x == item).map_or(&[][..], |idx| &before[idx + 1..]);
    let pos = after.iter().find_map(|f| now.iter().position(|x| x == f)).unwrap_or(out.len());
    out.insert(pos, item.to_owned());
    out
}

fn describe_step(step: &Step) -> String {
    match step {
        Step::Off { prefixes } => {
            let suffix = if prefixes.is_empty() { "" } else { " (the front answers them as uninstalled)" };
            format!("mark it uninstalled; verbs off: {}{suffix}", join_or(prefixes, "none"))
        }
        Step::Member { key, item, after, .. } => format!("{key}: drop {item} ({} entries left)", after.len()),
        Step::Kept { product, key, item, value } => {
            let detail = match item {
                Some(it) => format!("entry {it}"),
                None => format!("now {}", json_str(value.as_ref().unwrap_or(&Value::Null))),
            };
            format!("{product} {key}: kept: the old release reads it ({detail})")
        }
        Step::Key { product, key, value } => {
            format!("{product} {key}: revert the override (now {}) to its default", json_str(value))
        }
    }
}

struct ParsedArgs { sub: &'static str, target: Option<String>, apply: bool, because: Option<String> }

const ARGS_GRAMMAR: Grammar<'static> = Grammar {
    flags: &[
        FlagSpec { name: "--apply", aliases: &[], arity: Arity::Switch, repeat: Repeat::Last },
        FlagSpec { name: "--because", aliases: &[], arity: Arity::Value(ValueForm::Either(NextValue::Any)), repeat: Repeat::Last },
    ],
    positionals: Positionals::Intermixed, unknown: UnknownOption::Reject, terminator: Terminator::DoubleDash,
};

type OwnedKeys = BTreeMap<&'static str, BTreeMap<String, Value>>;
type MembersMap = BTreeMap<String, (Vec<String>, Vec<String>)>;

fn parse_args(args: &[String]) -> Result<ParsedArgs, &'static str> {
    let parsed = argv::parse(ARGS_GRAMMAR, args).map_err(|_| USAGE)?;
    let sub = match parsed.remaining.first().map_or("list", |t| t.text.as_str()) {
        "list" => "list",
        "show" => "show",
        "uninstall" => "uninstall",
        "restore" => "restore",
        _ => return Err(USAGE),
    };
    let rest_len = parsed.remaining.len().saturating_sub(1);
    if rest_len != usize::from(sub != "list")
        || (!parsed.modes.is_empty() && matches!(sub, "list" | "show"))
    {
        return Err(USAGE);
    }
    let target = parsed.remaining.get(1).map(|t| t.text.clone());
    let apply = parsed.effective("--apply").next().is_some();
    let because = parsed.effective("--because").next().and_then(|m| m.value.as_ref()).map(|t| t.text.clone());
    Ok(ParsedArgs { sub, target, apply, because })
}

struct Estate<'a> {
    root: PathBuf,
    fold: &'a Fold,
    table: &'a Table,
}

impl<'a> Estate<'a> {
    fn products(&self) -> Vec<(&'static str, &'a Product)> {
        [("fab", self.fold.fab.as_ref()), ("fleet", self.fold.fleet.as_ref())]
            .into_iter().filter_map(|(n, p)| p.map(|p| (n, p))).collect()
    }

    fn off(&self) -> Result<Map<String, Value>, PiecesErr> {
        match read_json_optional(&self.root.join(OFF))? {
            None => Ok(Map::new()),
            Some(Value::Object(m)) => Ok(m),
            Some(_) => Err(PiecesErr::Refused("pieces/off.json is not a JSON object".to_owned())),
        }
    }

    fn override_doc(&self, product: &Product) -> Result<BTreeMap<String, StoreVal>, PiecesErr> {
        let (doc, why) = products::read_file_fresh(&product.own_path);
        if let Some(w) = why {
            return Err(PiecesErr::Refused(format!("{}'s host override {w}; nothing changed", product.name)));
        }
        Ok(match doc {
            Some(StoreVal::Object(pairs)) => pairs.into_iter().collect(),
            _ => BTreeMap::new(),
        })
    }

    fn owned_keys(&self, name: &str) -> Result<OwnedKeys, PiecesErr> {
        let mut out = BTreeMap::new();
        for (pname, product) in self.products() {
            let mine: BTreeMap<String, Value> = self.override_doc(product)?.into_iter()
                .filter(|(k, _)| product.cat.has(k) && !product.cat.is_cross_read(k) && key_owner(self.table, k) == Some(name))
                .map(|(k, v)| (k, val::to_serde(&v)))
                .collect();
            if !mine.is_empty() {
                out.insert(pname, mine);
            }
        }
        Ok(out)
    }

    fn list_product(&self, list_key: &str) -> Result<&'a Product, PiecesErr> {
        self.products().into_iter()
            .find(|(_, p)| p.cat.has(list_key) && !p.cat.is_cross_read(list_key))
            .map(|(_, p)| p)
            .ok_or_else(|| PiecesErr::Refused(format!("no settings product ships {list_key}")))
    }

    fn members(&self, name: &str) -> Result<MembersMap, PiecesErr> {
        let mut out = BTreeMap::new();
        for (list_key, items) in &self.table.pieces[name].members {
            let whole = lookup_list(self.list_product(list_key)?, list_key);
            let present = items.iter().filter(|i| whole.contains(i)).cloned().collect();
            out.insert(list_key.clone(), (present, whole));
        }
        Ok(out)
    }

    fn dependents(&self, name: &str) -> Result<Vec<String>, PiecesErr> {
        let off = self.off()?;
        let (mut found, mut todo) = (BTreeSet::new(), vec![name.to_owned()]);
        while let Some(need) = todo.pop() {
            for (other, row) in &self.table.pieces {
                if row.needs.iter().any(|n| n.as_str() == need) && !off.contains_key(other) && found.insert(other.clone()) {
                    todo.push(other.clone());
                }
            }
        }
        Ok(found.into_iter().collect())
    }

    fn absent_before(&self, list_key: &str) -> Result<bool, PiecesErr> {
        for row in self.off()?.values() {
            let Some(run) = row.get("run").and_then(Value::as_str) else { continue };
            let Ok(Some(val)) = read_json_optional(&self.root.join(REMOVED).join(run).join(MANIFEST)) else { continue };
            let Ok(manifest) = serde_json::from_value::<RunManifest>(val) else { continue };
            if manifest.steps.iter().any(|s| matches!(
                s,
                Step::Member { key, had_override, absent_before, .. }
                    if key == list_key && (*absent_before || !*had_override)
            )) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn gone_reason(&self, pname: &str, key: &str) -> Option<String> {
        let Some(product) = self.fold.get(pname) else {
            return Some(format!("{pname} settings are not composed here"));
        };
        (!product.cat.has(key)).then(|| format!("{pname} {key} is no setting in this release"))
    }

    fn admit_steps(&self, steps: &[Step], caps: &BTreeSet<String>) -> Result<(), PiecesErr> {
        for step in steps {
            let (pname, key) = match step {
                Step::Member { product, key, .. } | Step::Key { product, key, .. } => (product.as_str(), key.as_str()),
                Step::Off { .. } | Step::Kept { .. } => continue,
            };
            if self.gone_reason(pname, key).is_some() {
                continue;
            }
            if let Some(product) = self.fold.get(pname) {
                admit_product_key(product, key, caps).map_err(PiecesErr::Refused)?;
            }
        }
        Ok(())
    }

    fn list_lines(&self) -> Result<Vec<String>, PiecesErr> {
        let off = self.off()?;
        let mut items: Vec<(&str, &PieceRow)> = self.table.pieces.iter().map(|(k, v)| (k.as_str(), v)).collect();
        items.sort_by_key(|(name, row)| (!off.contains_key(*name), row.kind != FOUNDATION, *name));
        let mut lines = Vec::with_capacity(items.len() + 1);
        for (name, row) in items {
            let state = match off_run(&off, name) {
                Some(run) => format!("uninstalled (run {run})"),
                None => "installed".to_owned(),
            };
            lines.push(format!("{name:<17} {:<10} {state:<34} {}", row.kind, row.doc));
        }
        lines.push(format!(
            "{} pieces, {} uninstalled. fleet pieces show PIECE says what one owns; fleet pieces uninstall PIECE takes one out (a dry run until --apply)",
            self.table.pieces.len(), off.len()
        ));
        Ok(lines)
    }

    fn show_lines(&self, name: &str) -> Result<Vec<String>, PiecesErr> {
        let Some(row) = self.table.pieces.get(name) else {
            return Err(PiecesErr::Refused(format!("{name} is not a piece (fleet pieces list names them)")));
        };
        let off = self.off()?;
        let state = match off_run(&off, name) {
            Some(run) => format!("uninstalled, run {run}"),
            None => "installed".to_owned(),
        };
        let deps = self.dependents(name)?;
        let prefs = prefixes_of(row);
        let mut lines = vec![
            format!("{name} ({}): {}", row.kind, row.doc),
            format!("  state: {state}"),
            format!("  needs: {}", join_or(&row.needs, "nothing")),
            format!("  needed by (installed): {}", join_or(&deps, "nothing")),
            format!("  settings it owns: {}", join_or(&prefs, "none")),
            format!("  verbs: {}", join_or(&row.routes, "none")),
        ];
        for (list_key, items) in &row.members {
            lines.push(format!("  entries in {list_key}: {}", items.join(", ")));
        }
        if !row.services.is_empty() {
            lines.push(format!("  services (the release door's): {}", row.services.join(", ")));
        }
        if !row.links.is_empty() {
            lines.push(format!("  links (the release door's): {}", row.links.join(", ")));
        }
        let ov: Vec<String> = self.owned_keys(name)?.into_iter()
            .flat_map(|(p, keys)| keys.into_keys().map(move |k| format!("{p} {k}")))
            .collect();
        lines.push(format!("  overrides here now: {}", join_or(&ov, "none")));
        Ok(lines)
    }

    fn plan_uninstall(&self, name: &str, caps: &BTreeSet<String>) -> Result<Vec<Step>, PiecesErr> {
        let Some(row) = self.table.pieces.get(name) else {
            return Err(PiecesErr::Refused(format!("{name} is not a piece (fleet pieces list names them)")));
        };
        if row.kind == FOUNDATION {
            return Err(PiecesErr::Refused(format!(
                "{name} is a foundation piece ({}): it comes out only with its release, by the release door (fab release door rollback to a release without it)",
                row.doc
            )));
        }
        let off = self.off()?;
        if off.contains_key(name) {
            let run = off_run(&off, name).unwrap_or("");
            return Err(PiecesErr::Unchanged {
                subject: format!("fleet pieces uninstall {name}"),
                state: format!("uninstalled (run {run}; fleet pieces restore {run} puts it back)"),
            });
        }
        let needed_by = self.dependents(name)?;
        if !needed_by.is_empty() {
            let (plural, pronoun) = if needed_by.len() > 1 { ("s", "those") } else { ("", "it") };
            return Err(PiecesErr::Refused(format!(
                "{name} is needed by installed piece{plural} {}; uninstall {pronoun} first",
                needed_by.join(", ")
            )));
        }
        let mut steps = vec![Step::Off { prefixes: row.routes.clone() }];
        for (list_key, (items, mut whole)) in self.members(name)? {
            let product = self.list_product(&list_key)?;
            let mut had = self.override_doc(product)?.contains_key(&list_key);
            let absent = !had || self.absent_before(&list_key)?;
            for item in items {
                let after: Vec<String> = whole.iter().filter(|x| x.as_str() != item).cloned().collect();
                steps.push(Step::Member {
                    product: product.name.to_owned(), key: list_key.clone(), item,
                    before: whole, after: after.clone(), had_override: had, absent_before: absent,
                });
                whole = after;
                had = true;
            }
        }
        for (pname, keys) in self.owned_keys(name)? {
            for (key, value) in keys {
                steps.push(Step::Key { product: pname.to_owned(), key, value });
            }
        }
        self.admit_steps(&steps, caps)?;
        Ok(steps)
    }

    fn lock(&self) -> Result<LockGuard, PiecesErr> {
        ensure_dir_0700(&self.root)?;
        LockGuard::exclusive_until(
            &self.root.join(".lock"), Instant::now() + Duration::from_secs(10), Duration::from_millis(10),
        ).map_err(|e| PiecesErr::Refused(format!("lock failed: {e}")))
    }

    fn next_commit_seq(&self) -> Result<u64, PiecesErr> {
        let path = self.root.join(SEQ_FILE);
        let prev = match read_regular(&path) {
            Ok(bytes) => String::from_utf8_lossy(&bytes).trim().parse::<u64>().unwrap_or(0),
            Err(e) if e.kind() == io::ErrorKind::NotFound => 0,
            Err(e) => return Err(os_err(e)),
        };
        let next = prev.saturating_add(1);
        replace_atomic(&path, format!("{next}\n").as_bytes(), ReplaceOptions { mode: 0o600 }).map_err(os_err)?;
        Ok(next)
    }

    fn uninstall(
        &self, name: &str, because: &str, who: &str, caps: &BTreeSet<String>, now_secs: u64,
    ) -> Result<(String, Vec<String>, u64), PiecesErr> {
        let _guard = self.lock()?;
        let steps = self.plan_uninstall(name, caps)?;
        let hex = random_bytes::<2>().map(|b| hex_encode(&b)).unwrap_or_else(|_| "0000".to_owned());
        let stamp = format_utc_iso(now_secs).replace(['-', ':'], "");
        let run = format!("{name}-{stamp}-{hex}");
        let bundle = self.root.join(REMOVED).join(&run);
        ensure_dir_0700(&bundle.join(BEFORE))?;
        for (pname, product) in self.products() {
            match read_regular(&product.own_path) {
                Ok(bytes) => replace_atomic(
                    &bundle.join(BEFORE).join(format!("{pname}-settings.json")),
                    &bytes, ReplaceOptions { mode: 0o600 },
                ).map_err(os_err)?,
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(os_err(e)),
            }
        }
        let manifest = RunManifest {
            run: run.clone(), piece: name.to_owned(), who: who.to_owned(),
            because: because.to_owned(), at: format_utc_iso(now_secs), steps: steps.clone(),
        };
        write_json_atomic(&bundle.join(MANIFEST), &serde_json::to_value(&manifest).map_err(val_err)?)?;
        let why = format!("{because} (fleet pieces uninstall {name}, run {run})");
        let mut lines = Vec::with_capacity(steps.len());
        for (idx, step) in steps.iter().enumerate() {
            append_journal(&bundle, idx, "begun")?;
            lines.push(self.take_step(step, name, &run, &why, who, caps)?);
            append_journal(&bundle, idx, "done")?;
        }
        Ok((run, lines, self.next_commit_seq()?))
    }

    fn take_step(
        &self, step: &Step, name: &str, run: &str, why: &str, who: &str, caps: &BTreeSet<String>,
    ) -> Result<String, PiecesErr> {
        match step {
            Step::Off { prefixes } => {
                let mut off = self.off()?;
                off.insert(name.to_owned(), json!({"run": run}));
                write_json_atomic(&self.root.join(OFF), &Value::Object(off))?;
                Ok(format!("marked uninstalled; verbs off: {}", join_or(prefixes, "none")))
            }
            Step::Kept { .. } => Ok(describe_step(step)),
            Step::Member { product, key, item, after, .. } => {
                let val = StoreVal::Array(after.iter().cloned().map(StoreVal::Str).collect());
                write_set(self.require_product(product)?, key, val, why, who, caps, Some(run))?;
                Ok(format!("{key}: dropped {item}"))
            }
            Step::Key { product, key, value } => {
                write_revert(self.require_product(product)?, key, why, who, caps, Some(run))?;
                Ok(format!("{product} {key}: override reverted (was {})", json_str(value)))
            }
        }
    }

    fn require_product(&self, pname: &str) -> Result<&'a Product, PiecesErr> {
        self.fold.get(pname).ok_or_else(|| PiecesErr::Refused(format!("{pname} settings are not composed here")))
    }

    fn load_bundle(&self, run: &str) -> Result<(RunManifest, Vec<Step>), PiecesErr> {
        if run.is_empty() || run == "." || run == ".." || run.contains(['/', '\\']) {
            return Err(PiecesErr::Refused(format!("{run:?} is not a run")));
        }
        let bundle = self.root.join(REMOVED).join(run);
        let Some(mval) = read_json_optional(&bundle.join(MANIFEST))? else {
            if self.root.join(RESTORED).join(run).is_dir() {
                return Err(PiecesErr::Unchanged {
                    subject: format!("fleet pieces restore {run}"),
                    state: "restored".to_owned(),
                });
            }
            return Err(PiecesErr::Refused(format!("run {run} is not a removal on this estate")));
        };
        let manifest: RunManifest = serde_json::from_value(mval).map_err(val_err)?;
        let mut done = BTreeSet::new();
        match read_regular(&bundle.join(JOURNAL)) {
            Ok(bytes) => {
                for line in String::from_utf8_lossy(&bytes).lines().filter(|l| !l.trim().is_empty()) {
                    let row: JournalRow = serde_json::from_str(line).map_err(val_err)?;
                    done.insert(row.step);
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(os_err(e)),
        }
        let ran = manifest.steps.iter().enumerate()
            .filter(|(idx, _)| done.contains(idx)).map(|(_, s)| s.clone()).collect();
        Ok((manifest, ran))
    }

    fn plan_restore(&self, run: &str, caps: &BTreeSet<String>) -> Result<(RunManifest, Vec<Step>), PiecesErr> {
        let (manifest, steps) = self.load_bundle(run)?;
        let off = self.off()?;
        if let Some(row) = self.table.pieces.get(&manifest.piece) {
            let mut gone: Vec<String> = row.needs.iter().filter(|n| off.contains_key(n.as_str())).cloned().collect();
            gone.sort();
            if !gone.is_empty() {
                let runs: Vec<String> = gone.iter().map(|n| format!("run {}", off_run(&off, n).unwrap_or(""))).collect();
                let pronoun = if gone.len() > 1 { "those" } else { "it" };
                return Err(PiecesErr::Refused(format!(
                    "{} needs {}, uninstalled ({}); restore {pronoun} first",
                    manifest.piece, gone.join(", "), runs.join(", ")
                )));
            }
        }
        self.admit_steps(&steps, caps)?;
        Ok((manifest, steps))
    }

    fn restore(&self, run: &str, because: &str, who: &str, caps: &BTreeSet<String>) -> Result<(String, Vec<String>, u64), PiecesErr> {
        let _guard = self.lock()?;
        let (manifest, steps) = self.plan_restore(run, caps)?;
        let name = manifest.piece.clone();
        let why = format!("{because} (fleet pieces restore {run})");
        let mut lines = Vec::with_capacity(steps.len());
        for step in steps.iter().rev() {
            lines.push(self.put_step(step, &name, run, &why, who, caps)?);
        }
        ensure_dir_0700(&self.root.join(RESTORED))?;
        fs::rename(self.root.join(REMOVED).join(run), self.root.join(RESTORED).join(run)).map_err(os_err)?;
        Ok((name, lines, self.next_commit_seq()?))
    }

    fn put_step(
        &self, step: &Step, name: &str, run: &str, why: &str, who: &str, caps: &BTreeSet<String>,
    ) -> Result<String, PiecesErr> {
        match step {
            Step::Off { prefixes } => {
                let mut off = self.off()?;
                if off_run(&off, name) == Some(run) {
                    off.remove(name);
                    write_json_atomic(&self.root.join(OFF), &Value::Object(off))?;
                }
                Ok(format!("marked installed; verbs back: {}", join_or(prefixes, "none")))
            }
            Step::Kept { product, key, .. } => Ok(format!("{product} {key}: left as it was (the old release reads it)")),
            Step::Key { product, key, value } => {
                if let Some(gone) = self.gone_reason(product, key) {
                    return Ok(format!("skipped: {gone}; what it held ({}) stays in this run's manifest", json_str(value)));
                }
                let prod = self.require_product(product)?;
                if let Some(cur) = self.override_doc(prod)?.get(key) {
                    return Ok(format!("{product} {key}: kept as set since ({}); the removed value was {}", json_str(&val::to_serde(cur)), json_str(value)));
                }
                write_set(prod, key, val::from_serde(value), why, who, caps, None)?;
                Ok(format!("{product} {key}: override back ({})", json_str(value)))
            }
            Step::Member { product, key, item, before, had_override, absent_before, .. } => {
                if let Some(gone) = self.gone_reason(product, key) {
                    return Ok(format!("skipped: {gone}; what it held ({}) stays in this run's manifest", json_str(&Value::String(item.clone()))));
                }
                let prod = self.require_product(product)?;
                let now = lookup_list(prod, key);
                if now.contains(item) {
                    return Ok(format!("{key}: {item} is in it already"));
                }
                let target = insert_at_prior_pos(&now, item, before);
                let def = prod.cat.default_of(key).map(list_strings);
                if (*absent_before || !*had_override) && def.as_deref() == Some(target.as_slice()) {
                    write_revert(prod, key, why, who, caps, None)?;
                } else {
                    let val = StoreVal::Array(target.into_iter().map(StoreVal::Str).collect());
                    write_set(prod, key, val, why, who, caps, None)?;
                }
                Ok(format!("{key}: {item} back"))
            }
        }
    }
}

fn write_set(
    prod: &Product, key: &str, val: StoreVal, why: &str, who: &str, caps: &BTreeSet<String>, run: Option<&str>,
) -> Result<(), PiecesErr> {
    let opts = SetOpts { because: why, ends_elsewhere: true, ..Default::default() };
    check_write(prod.set_key(key, val, who, &opts, &|k| admit_product_key(prod, k, caps)), key, run)
}

fn write_revert(
    prod: &Product, key: &str, why: &str, who: &str, caps: &BTreeSet<String>, run: Option<&str>,
) -> Result<(), PiecesErr> {
    let opts = RevertOpts { because: why, ..Default::default() };
    let keys = [key.to_owned()];
    check_write(prod.revert_keys(Some(&keys), false, who, &opts, &|k| admit_product_key(prod, k, caps)), key, run)
}

fn admit_product_key(product: &Product, key: &str, caps: &BTreeSet<String>) -> Result<(), String> {
    if product.cat.entry(key).and_then(|e| e.get("owner_only")).and_then(val::as_bool) == Some(true) {
        return Err(format!("{key} is owner-only: a write of it is his call; nothing changed"));
    }
    if let Some(grant) = product.cat.authority_of(key).and_then(|a| a.get("write"))
        .and_then(StoreVal::as_str).filter(|g| !g.is_empty() && !has_cap(caps, g))
    {
        return Err(format!("{key} needs the {grant} grant (its catalog entry's authority); nothing changed"));
    }
    Ok(())
}

fn check_write(res: WriteResult, key: &str, uninstall_run: Option<&str>) -> Result<(), PiecesErr> {
    let err = match res {
        WriteResult::Wrote { .. } | WriteResult::Unchanged(_) => return Ok(()),
        WriteResult::Refused(m) | WriteResult::AdmitDenied(m) | WriteResult::UnknownKey(m) => m,
        WriteResult::VersionConflict => "version conflict".to_owned(),
    };
    let msg = match uninstall_run {
        Some(run) => format!("stopped at {key}: {err}; what was taken so far is in run {run}, and fleet pieces restore {run} puts it back"),
        None => format!("restore stopped at {key}: {err}"),
    };
    Err(PiecesErr::Refused(msg))
}

/// `fleet q pieces`: [`serve`]'s list and show answers as duty 5's projection, so the q path reads the estate through
/// this crate's one reader instead of a copy of it. Mounted by the front (the crate that holds both duty 7 and the clock).
pub struct PiecesProjection {
    global: PathBuf,
}

impl PiecesProjection {
    pub fn new(global: PathBuf) -> Self {
        Self { global }
    }
}

impl fleetd_bones::clock::Body for PiecesProjection {
    /// A read of the artifact estate: nothing to fold.
    fn run(&mut self, _ctx: &mut fleetd_bones::clock::Ctx) -> fleetd_bones::clock::Outcome {
        fleetd_bones::clock::Outcome::Unchanged
    }

    fn answer(&self, args: &[String]) -> Option<Result<Vec<String>, String>> {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
        let words: Vec<String> = std::iter::once("pieces".to_string()).chain(args.iter().cloned()).collect();
        let ans = serve(&self.global, &words, None, now);
        // A refusal keeps its lines and says its word when it has none, so no failure reads as empty.
        Some(if ans.rc == 0 {
            Ok(ans.lines)
        } else if ans.lines.is_empty() {
            Err("fleet q pieces: the call failed and said nothing".to_string())
        } else {
            Err(ans.lines.join("\n"))
        })
    }
}

fn run_pieces(global: &Path, parsed: &ParsedArgs, caller: Option<&Value>, now_secs: u64) -> Result<CliAnswer, PiecesErr> {
    let settings_duty = SettingsDuty::new(global);
    let estate = Estate { root: global.join(DIR), fold: settings_duty.fold(), table: shipped_table() };
    let target = parsed.target.as_deref().unwrap_or("");
    match parsed.sub {
        "list" => ok_lines(estate.list_lines()?),
        "show" => ok_lines(estate.show_lines(target)?),
        sub => {
            let caps = caller_caps(caller);
            let head = format!("fleet pieces {sub} {target}");
            if !parsed.apply {
                let mut lines = Vec::new();
                if sub == "uninstall" {
                    let steps = estate.plan_uninstall(target, &caps)?;
                    lines.push(format!("{head}: dry run, nothing changed (--apply does it)"));
                    lines.extend(steps.iter().map(|s| format!("  {}", describe_step(s))));
                    lines.push("  aside: both host overrides as they are now, and each value taken, kept under the fleet home's _global/pieces/removed/<run>; fleet pieces restore <run> puts it back".to_owned());
                    if steps.iter().any(|s| matches!(s, Step::Kept { .. })) {
                        lines.push("  kept: the paired old release reads those keys from the same override files; they come out with the next uninstall once the pair ends".to_owned());
                    }
                } else {
                    let (manifest, steps) = estate.plan_restore(target, &caps)?;
                    lines.push(format!("{head}: dry run, nothing changed (--apply does it); puts back {}", manifest.piece));
                    for step in steps.iter().rev() {
                        let gone = match step {
                            Step::Member { product, key, .. } | Step::Key { product, key, .. } => estate.gone_reason(product, key),
                            _ => None,
                        };
                        lines.push(match gone {
                            Some(why) => format!("  skip: {why}"),
                            None => format!("  undo: {}", describe_step(step)),
                        });
                    }
                }
                return ok_lines(lines);
            }
            let missing: Vec<&str> = NEEDS_CAPS.iter().copied().filter(|c| !has_cap(&caps, c)).collect();
            if !missing.is_empty() {
                return Err(PiecesErr::RawRefused(format!("{head} --apply: needs {}; the dry run needs nothing", missing.join(" and "))));
            }
            let because = parsed.because.clone().unwrap_or_else(|| format!("{sub} {target}"));
            let who = caller_name(caller);
            let op_id = random_bytes::<8>().map(|b| hex_encode(&b)).unwrap_or_else(|_| format!("{now_secs}"));
            let (mut lines, step_lines, seq, put_back) = if sub == "uninstall" {
                let (run, step_lines, seq) = estate.uninstall(target, &because, &who, &caps, now_secs)?;
                (vec![format!("{head}: done, run {run}")], step_lines, seq, Some(format!("  put back: fleet pieces restore {run} --apply")))
            } else {
                let (piece, step_lines, seq) = estate.restore(target, &because, &who, &caps)?;
                (vec![format!("{head}: {piece} is back")], step_lines, seq, None)
            };
            lines.extend(step_lines.into_iter().map(|l| format!("  {l}")));
            lines.push(format!("  receipt: op {op_id}, commit {seq}"));
            if let Some(tail) = put_back {
                lines.push(tail);
            }
            ok_lines(lines)
        }
    }
}

pub(crate) fn serve(global: &Path, args: &[String], caller: Option<&Value>, now_secs: u64) -> CliAnswer {
    let parsed = match parse_args(args) {
        Ok(p) => p,
        Err(usage) => return CliAnswer::refuse(2, usage.to_owned()),
    };
    match run_pieces(global, &parsed, caller, now_secs) {
        Ok(ans) => ans,
        Err(PiecesErr::Unchanged { subject, state }) => CliAnswer {
            lines: vec![format!("{subject}: already {state}: {UNCHANGED_TAIL}")],
            notes: Vec::new(),
            rc: 0,
        },
        Err(PiecesErr::Refused(msg)) => CliAnswer::refuse(1, format!("fleet pieces {}: {msg}", parsed.sub)),
        Err(PiecesErr::RawRefused(msg)) => CliAnswer::refuse(1, msg),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_args_uses_infra_argv_grammar() {
        let bare = parse_args(&[]).unwrap();
        assert_eq!((bare.sub, bare.target.as_deref(), bare.apply, bare.because.as_deref()), ("list", None, false, None));
        let inline = parse_args(&["uninstall".into(), "tuning".into(), "--because=why".into(), "--apply".into()]).unwrap();
        assert_eq!((inline.sub, inline.target.as_deref(), inline.apply, inline.because.as_deref()), ("uninstall", Some("tuning"), true, Some("why")));
        let dashed = parse_args(&["show".into(), "--".into(), "tuning".into()]).unwrap();
        assert_eq!((dashed.sub, dashed.target.as_deref()), ("show", Some("tuning")));
        assert!(parse_args(&["list".into(), "--apply".into()]).is_err());
        assert!(parse_args(&["uninstall".into(), "tuning".into(), "--because".into()]).is_err());
    }

    #[test]
    fn insert_at_prior_pos_restores_before_surviving_follower() {
        let before: Vec<String> = ["a", "b", "c", "d"].into_iter().map(str::to_owned).collect();
        let now: Vec<String> = ["a", "d"].into_iter().map(str::to_owned).collect();
        assert_eq!(insert_at_prior_pos(&now, "b", &before), vec!["a", "b", "d"]);
        let end: Vec<String> = ["a"].into_iter().map(str::to_owned).collect();
        assert_eq!(insert_at_prior_pos(&end, "c", &before), vec!["a", "c"]);
    }

    #[test]
    fn foundation_piece_refusal_names_gen5_release_door() {
        let dir = std::env::temp_dir().join(format!("fleetd-pieces-found-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let ans = serve(&dir, &["uninstall".into(), "fleetd".into()], None, 0);
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(ans.rc, 1);
        let msg = ans.notes.join("\n");
        assert!(msg.contains("fab release door rollback"), "{msg}");
        assert!(!msg.contains("scripts/deploy.py"), "{msg}");
    }
}
