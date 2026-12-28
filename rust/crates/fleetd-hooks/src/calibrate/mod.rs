
mod fires;
mod propose;
mod scan;

use fleetd_infra::fs::{create_private_dirs, open_no_follow, read_regular, replace_atomic, ReplaceOptions};
use fleetd_infra::time::{UtcTimestamp, Zone};
use fleetd_store::settings::{catalog::Catalog, products::Product, val};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::fs::OpenOptions;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

pub(crate) const LABELS: [&str; 5] = ["helped", "ignored", "overridden-legitimately", "harmful-miss", "unknown"];
pub(crate) const WHISPER: &str = "whisper";
pub(crate) const STEER: &str = "steer";
pub(crate) const BLOCK: &str = "block";
pub(crate) const CLI_NAMES: [&str; 2] = ["fab", "fleet"];
/// Calibration state directory template under the fleet global state root.
const STATE_DIR_TEMPLATE: &str = "{global}/.state/calibrate";
/// Default transcript lookback window (days) when `--days` is not passed on the CLI.
pub(crate) const DEFAULT_DAYS: f64 = 7.0;
/// Maximum proposals rehearsed per calibration run to bound hub CPU time.
pub(crate) const MAX_REHEARSALS_PER_RUN: usize = 45;
/// Maximum store/door tweaks applied per calibration run.
pub(crate) const MAX_TWEAKS_PER_RUN: usize = 15;
/// Default morning report path template (`%s` expands to local `YYYY-MM-DD`).
const MORNING_FILE_TEMPLATE: &str = "{fleet}/arc/plans/rule-calibration-%s.md";

const USAGE: &str = "usage: calibrate [-h] [--hours HOURS] [--compare END_A END_B] [--json] [--state-root STATE_ROOT] [--days DAYS] [--dry] [--out OUT] {scan,propose,run,undo,fires,relabel} [arg]";

pub(crate) fn jstr<'a>(v: &'a Value, k: &str) -> &'a str { v.get(k).and_then(Value::as_str).unwrap_or("") }
pub(crate) fn jbool(v: &Value, k: &str) -> bool { v.get(k).and_then(Value::as_bool).unwrap_or(false) }
pub(crate) fn ju64(v: &Value, k: &str) -> u64 { v.get(k).and_then(Value::as_u64).unwrap_or(0) }
pub(crate) fn jf64(v: &Value, k: &str) -> Option<f64> {
    v.get(k).and_then(|x| x.as_f64().or_else(|| x.as_i64().map(|n| n as f64)))
}
pub(crate) fn has_val(v: &Value, k: &str) -> bool { v.get(k).is_some_and(|x| !x.is_null()) }

/// Settings view over `<global>/settings.json` overlaid on the shipped Fleet catalog.
pub(crate) struct Cfg {
    pub(crate) global: PathBuf,
    pub(crate) product: Product,
}

impl Cfg {
    pub(crate) fn new(global: PathBuf) -> Self {
        let product = Product::fleet(&global, None, Catalog::shipped_fleet_arc());
        Self { global, product }
    }

    pub(crate) fn val(&self, key: &str) -> Value {
        self.product.lookup(key, None).map(|(v, _)| val::to_serde(&v)).unwrap_or(Value::Null)
    }

    pub(crate) fn bool(&self, key: &str, default: bool) -> bool { self.val(key).as_bool().unwrap_or(default) }
    pub(crate) fn str(&self, key: &str, default: &str) -> String {
        self.val(key).as_str().map(str::to_string).unwrap_or_else(|| default.to_string())
    }
    pub(crate) fn words(&self, key: &str, default: &[&str]) -> Vec<String> {
        match self.val(key) {
            Value::Array(items) => items.into_iter().filter_map(|v| v.as_str().map(str::to_string)).collect(),
            _ => default.iter().map(|s| (*s).to_string()).collect(),
        }
    }

    pub(crate) fn expand(&self, raw: &str) -> PathBuf { fleetd_store::casebook::expand(&self.global, raw) }

    pub(crate) fn state_dir(&self) -> PathBuf { self.expand(STATE_DIR_TEMPLATE) }
    pub(crate) fn state_path(&self, name: &str) -> PathBuf { self.state_dir().join(name) }
}

pub(crate) use fleetd_infra::time::now_epoch as now_epoch_f64;
pub(crate) fn sha256_hex(text: &str) -> String { fleetd_infra::crypto::sha256_hex(text.as_bytes()) }
pub(crate) fn epoch_iso(epoch: i64) -> String {
    UtcTimestamp::from_unix_parts(epoch, 0).map(|t| t.format_utc_seconds()).unwrap_or_else(|| "1970-01-01T00:00:00Z".to_string())
}
pub(crate) fn strict_iso_epoch(ts: &str) -> Option<i64> { fleetd_infra::time::strict_ts_epoch(ts).map(|e| e as i64) }
pub(crate) fn read_json_or(path: &Path, default: Value) -> Value {
    match read_regular(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or(default),
        Err(_) => default,
    }
}

fn local_date(now: f64) -> String {
    let (y, m, d) = Zone::local().date_at(now as i64);
    format!("{y:04}-{m:02}-{d:02}")
}
fn r_id(r: &Value) -> &str { r.get("id").and_then(Value::as_str).unwrap_or("-") }

pub(crate) fn write_json_atomic(path: &Path, doc: &Value) -> io::Result<()> {
    if let Some(parent) = path.parent() { create_private_dirs(parent)?; }
    let body = serde_json::to_string(doc).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    replace_atomic(path, body.as_bytes(), ReplaceOptions { mode: 0o600 }).map_err(|e| io::Error::other(e.to_string()))
}

pub(crate) fn append_jsonl(path: &Path, rows: &[Value]) -> io::Result<()> {
    if rows.is_empty() { return Ok(()); }
    if let Some(parent) = path.parent() { create_private_dirs(parent)?; }
    use std::os::unix::fs::OpenOptionsExt as _;
    let mut opts = OpenOptions::new();
    opts.create(true).append(true).mode(0o600);
    let mut fh = open_no_follow(path, &mut opts, true)?;
    if !fh.metadata()?.is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a regular file"));
    }
    let mut buf = String::new();
    for r in rows {
        if let Ok(line) = serde_json::to_string(r) {
            buf.push_str(&line);
            buf.push('\n');
        }
    }
    fh.write_all(buf.as_bytes())
}

pub(crate) fn counts(rows: &[Value]) -> BTreeMap<&'static str, (usize, usize)> {
    let mut out: BTreeMap<&'static str, (usize, usize)> = LABELS.iter().map(|&k| (k, (0, 0))).collect();
    for r in rows {
        if let Some(slot) = out.get_mut(jstr(r, "label")) {
            if jstr(r, "how") == "MEASURED" { slot.0 += 1; } else { slot.1 += 1; }
        }
    }
    out
}

pub(crate) fn said(r: &Value) -> String {
    let mut parts = Vec::new();
    if let Some(tw) = r.get("tweak").and_then(Value::as_array) {
        if tw.len() > 2 {
            let tail: Vec<&str> = tw[2..].iter().filter_map(Value::as_str).collect();
            parts.push(format!("`{}`", tail.join(" ")));
        }
    }
    if let Some(door) = r.get("door").and_then(Value::as_object) {
        parts.push(format!("door.rules {}", door.get("action").and_then(Value::as_str).unwrap_or("?")));
    }
    if parts.is_empty() { "(drafted)".to_string() } else { parts.join(" + ") }
}

fn fmt_days(days: f64) -> String {
    if (days - days.round()).abs() < 1e-9 && days.abs() < 1e12 { format!("{}", days.round() as i64) } else { format!("{days}") }
}

pub(crate) fn morning(rows: &[Value], proposals: &[Value], receipts: &[Value], days: f64, now: f64, top: usize) -> String {
    let c = counts(rows);
    let mut by_force: HashMap<&str, usize> = HashMap::new();
    for f in rows.iter().map(|r| jstr(r, "force")).filter(|f| !f.is_empty()) { *by_force.entry(f).or_insert(0) += 1; }
    let mut force_sorted: Vec<(&str, usize)> = by_force.into_iter().collect();
    force_sorted.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));

    let applied: Vec<&Value> = receipts.iter().filter(|r| jstr(r, "status") == "applied").collect();
    let prot: Vec<&Value> = applied.iter().copied().filter(|r| jbool(r, "protection")).collect();
    let rehearsed: Vec<&Value> = receipts.iter().filter(|r| jstr(r, "status") == "rehearsed").collect();
    let mut lines = vec![
        format!("# Rule calibration, {}", local_date(now)), String::new(),
        format!("## Applied this pass ({}, {} touching a protection)", applied.len(), prot.len()), String::new(),
    ];
    if applied.is_empty() {
        let tail = if rehearsed.is_empty() { String::new() } else {
            format!(": writes are off (calibrate.apply), so {} tweak(s) that rehearsed clean are listed below, not written", rehearsed.len())
        };
        lines.extend([format!("None written to the store this pass{tail}."), String::new()]);
    }
    for r in prot.iter().copied().chain(applied.iter().copied().filter(|r| !jbool(r, "protection"))) {
        let pfx = if jbool(r, "protection") { "PROTECTION, listed first. " } else { "" };
        let replay = r.get("replay").and_then(Value::as_str).or_else(|| r.get("rehearsal").and_then(Value::as_str)).unwrap_or("");
        lines.push(format!("- {pfx}`{}`: {} {}. {}. Replay: {replay}. Undo: `fleetd tick calibrate undo {}`",
            jstr(r, "rule"), jstr(r, "kind"), said(r), jstr(r, "why"), r_id(r)));
    }
    if !applied.is_empty() { lines.push(String::new()); }
    if !rehearsed.is_empty() {
        let summary: Vec<String> = rehearsed.iter().take(20).map(|r| format!("`{}` {} {}", jstr(r, "rule"), jstr(r, "kind"), said(r))).collect();
        lines.extend([format!("Rehearsed clean, not written ({}): {}", rehearsed.len(), summary.join("; ")), String::new()]);
    }
    let refused: Vec<&Value> = receipts.iter().filter(|r| matches!(jstr(r, "status"), "refused" | "reverted")).collect();
    if !refused.is_empty() {
        let summary: Vec<String> = refused.iter().take(10).map(|r| {
            let reason = ["error", "rehearsal", "replay"].iter()
                .find_map(|k| r.get(*k).and_then(Value::as_str).map(str::to_string))
                .or_else(|| r.get("store").map(|v| v.to_string())).unwrap_or_default();
            format!("`{}` {reason}", jstr(r, "rule"))
        }).collect();
        lines.extend([format!("Refused or reverted by the replay ({}): {}", refused.len(), summary.join("; ")), String::new()]);
    }
    let mut kinds: HashMap<String, usize> = HashMap::new();
    for p in proposals {
        let k = if jbool(p, "applies") { jstr(p, "kind").to_string() } else { format!("{} (drafted)", jstr(p, "kind")) };
        *kinds.entry(k).or_insert(0) += 1;
    }
    let mut kind_vec: Vec<(String, usize)> = kinds.into_iter().collect();
    kind_vec.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let kinds_str = if kind_vec.is_empty() { "none".to_string() } else { kind_vec.iter().map(|(k, n)| format!("{n} {k}")).collect::<Vec<_>>().join(", ") };
    let force_str = force_sorted.iter().map(|(f, n)| format!("{n} {f}{}", if *n != 1 { "s" } else { "" })).collect::<Vec<_>>().join(", ");
    lines.extend([
        format!("Proposed by kind: {kinds_str}."), String::new(), "## Counts by label".to_string(), String::new(),
        format!("Every time a rule fired in the last {} days of this laptop's transcripts, labelled by what the seat did next. The measure is how often rules fire correctly, not how many there are.", fmt_days(days)),
        String::new(), format!("{} firings read: {force_str}.", rows.len()), String::new(),
        "| Label | Measured | Inferred |".to_string(), "|---|---|---|".to_string(),
    ]);
    lines.extend(LABELS.iter().map(|k| format!("| {k} | {} | {} |", c[k].0, c[k].1)));
    lines.extend([
        String::new(),
        "Measured means read straight off the record (a pass flag on the retried command, the same refusal again, `fleet store get` of the rule). Inferred is a rule of thumb over it (the next command differs, the reply names the rule, an owner correction a rule's words match).".to_string(),
        String::new(), format!("## Top {top} adjustments"), String::new(),
        "| # | Rule | Force | Labels (helped/ignored/overridden/miss) | Tweak | Replay case it adds | Status |".to_string(),
        "|---|---|---|---|---|---|---|".to_string(),
    ]);
    let status_map: HashMap<&str, &str> = receipts.iter().filter_map(|r| Some((r.get("rule")?.as_str()?, r.get("status")?.as_str()?))).collect();
    for (idx, p) in proposals.iter().take(top).enumerate() {
        let lab = p.get("labels").and_then(Value::as_object);
        let n_of = |k: &str| -> usize { lab.and_then(|m| m.get(k)).and_then(Value::as_object).map(|v| v.values().filter_map(Value::as_u64).map(|x| x as usize).sum()).unwrap_or(0) };
        let (rule, kind) = (jstr(p, "rule"), jstr(p, "kind"));
        let tweak = if has_val(p, "tweak") || has_val(p, "door") { format!("{kind} {}", said(p)) } else { format!("{kind} (code: drafted)") };
        let first_s = |k: &str| p.get(k).and_then(Value::as_array).and_then(|a| a.first()).and_then(Value::as_str).filter(|s| !s.is_empty());
        let case_cell = first_s("quiet").map(|q| ("--quiet", q)).or_else(|| first_s("fires").map(|f| ("--fires", f)))
            .map_or_else(String::new, |(flag, s)| format!("`{flag} {}`", s.chars().take(60).collect::<String>().replace('|', "/")));
        let st = status_map.get(rule).copied().unwrap_or(if !jbool(p, "applies") { "drafted" } else { "not reached" });
        lines.push(format!("| {} | `{rule}` | {} | {}/{}/{}/{} | {} | {case_cell} | {st} |",
            idx + 1, jstr(p, "force"), n_of("helped"), n_of("ignored"), n_of("overridden-legitimately"), n_of("harmful-miss"), tweak.replace('|', "/")));
    }
    lines.extend([String::new(), "Why each, in order:".to_string(), String::new()]);
    lines.extend(proposals.iter().take(top).enumerate().map(|(idx, p)| format!("{}. `{}`: {}.", idx + 1, jstr(p, "rule"), jstr(p, "why"))));
    lines.join("\n") + "\n"
}

struct CliArgs {
    verb: String, arg: Option<String>, hours: Option<f64>, compare: Option<(String, String)>,
    as_json: bool, state_root: Option<PathBuf>, days: Option<f64>, dry: bool, out: Option<PathBuf>,
}

fn cli_err(msg: &str) -> (i32, String) { (2, format!("{USAGE}\ncalibrate: error: {msg}\n")) }

fn parse_cli(args: &[String]) -> Result<CliArgs, (i32, String)> {
    let (mut verb, mut arg, mut hours, mut compare) = (None, None, None, None);
    let (mut as_json, mut state_root, mut days, mut dry, mut out) = (false, None, None, false, None);
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => return Err((0, format!("{USAGE}\n"))),
            "--json" => as_json = true,
            "--dry" => dry = true,
            a @ ("--hours" | "--days" | "--state-root" | "--out") => {
                let Some(v) = args.get(i + 1) else { return Err(cli_err(&format!("argument {a}: expected one argument"))); };
                match a {
                    "--hours" | "--days" => {
                        let f = v.parse::<f64>().map_err(|_| cli_err(&format!("argument {a}: invalid float value: '{v}'")))?;
                        if a == "--hours" { hours = Some(f); } else { days = Some(f); }
                    }
                    "--state-root" => state_root = Some(PathBuf::from(v)),
                    _ => out = Some(PathBuf::from(v)),
                }
                i += 2; continue;
            }
            "--compare" => {
                let (Some(a1), Some(a2)) = (args.get(i + 1), args.get(i + 2)) else { return Err(cli_err("argument --compare: expected 2 arguments")); };
                compare = Some((a1.clone(), a2.clone()));
                i += 3; continue;
            }
            s if s.starts_with('-') => return Err(cli_err(&format!("unrecognized arguments: {s}"))),
            s if verb.is_none() => {
                if !matches!(s, "scan" | "propose" | "run" | "undo" | "fires" | "relabel") {
                    return Err(cli_err(&format!("argument verb: invalid choice: '{s}' (choose from 'scan', 'propose', 'run', 'undo', 'fires', 'relabel')")));
                }
                verb = Some(s.to_string());
            }
            s if arg.is_none() => arg = Some(s.to_string()),
            s => return Err(cli_err(&format!("unrecognized arguments: {s}"))),
        }
        i += 1;
    }
    let Some(verb) = verb else { return Err(cli_err("the following arguments are required: verb")); };
    Ok(CliArgs { verb, arg, hours, compare, as_json, state_root, days, dry, out })
}

pub fn tick_main<F>(args: &[String], default_global: Option<PathBuf>, out: &mut dyn Write, err: &mut dyn Write, post_room: F) -> i32
where
    F: Fn(&Path, &str, &str) -> Result<(), String>,
{
    let cli = match parse_cli(args) {
        Ok(c) => c,
        Err((0, msg)) => { let _ = out.write_all(msg.as_bytes()); return 0; }
        Err((rc, msg)) => { let _ = err.write_all(msg.as_bytes()); return rc; }
    };
    let Some(global) = cli.state_root.or(default_global) else {
        let _ = writeln!(err, "calibrate: no fleet home: set FLEET_HOME or pass --state-root");
        return 2;
    };
    let (cfg, now) = (Cfg::new(global), now_epoch_f64());

    match cli.verb.as_str() {
        "undo" => {
            let Some(id) = cli.arg.as_deref() else { let _ = writeln!(out, "not undone: no receipt id given"); return 1; };
            let (ok, why) = propose::undo(&cfg, id);
            let _ = writeln!(out, "{}{why}", if ok { "undone: " } else { "not undone: " });
            return if ok { 0 } else { 1 };
        }
        "fires" => return fires::fires_cli(&cfg, cli.hours, cli.compare.as_ref(), cli.as_json, now, out),
        "relabel" => {
            let report = scan::relabel(&cfg, cli.days, Some(now), None, !cli.dry);
            let _ = writeln!(out, "{}", fleetd_infra::pyjson::dumps_value(&report, None, true));
            return 0;
        }
        _ => {}
    }

    let (days, t0) = (cli.days.unwrap_or(DEFAULT_DAYS), now_epoch_f64());
    let new = if cli.verb == "scan" || cli.verb == "run" { scan::scan(&cfg, None, Some(days), Some(now), None) } else { Vec::new() };
    let rows = scan::read_labels(&cfg, now_epoch_f64() - days * 86400.0);
    let _ = writeln!(out, "calibrate: {} new labels, {} in the window, {:.1} s", new.len(), rows.len(), (now_epoch_f64() - t0).max(0.0));
    if cli.verb == "scan" || cli.verb == "run" {
        let recs = fires::record_fires(&cfg, Some(now), None);
        let complete = recs.iter().filter(|r| jbool(r, "complete")).count();
        let _ = writeln!(out, "{}: {} interval(s) recorded, {complete} complete", fires::FIRES_V, recs.len());
    }
    let per_day = scan::corrections_per_day(&cfg);
    if !per_day.is_empty() {
        let total: usize = per_day.iter().filter_map(|d| d.get("count").and_then(Value::as_u64)).map(|n| n as usize).sum();
        let days_n = per_day.len();
        let parts: Vec<String> = per_day.iter().map(|d| format!("{} {}", jstr(d, "day"), d.get("count").and_then(Value::as_u64).unwrap_or(0))).collect();
        let _ = writeln!(out, "corrections-census: INFERRED (keyword) {total} corrections over {days_n} day(s): {}", parts.join(", "));
    } else {
        let _ = writeln!(out, "corrections-census: INFERRED (keyword) 0 corrections in the ledger");
    }
    // A reader that goes blind goes on and says nothing: what it labelled against what was sent, every pass, and once a
    // day to the room when it is under a tenth. The last hour's hints may still be open, so the window ends before it.
    let until = now - 3600.0;
    let (labelled, sent) = scan::hints_seen(&cfg, until - 86400.0, until);
    let _ = writeln!(out, "hints: the loop sees {labelled} of {sent} hints sent in the day to an hour ago");
    let room = fleetd_infra::settings_read::off_if_unread(cfg.val("calibrate.room").as_str().map(str::to_string));
    if cli.verb == "run" && !cli.dry && !room.is_empty() && labelled.saturating_mul(10) < sent {
        let said_path = cfg.state_path("hints-said.json");
        let day = local_date(now);
        if jstr(&read_json_or(&said_path, json!({})), "day") != day
            && post_room(&cfg.global, &room, &format!("[FYI] calibrate: the loop sees {labelled} of {sent} hints (labelled of sent, the last day); it can narrow nothing it does not see")).is_ok()
        {
            let _ = write_json_atomic(&said_path, &json!({"day": day}));
        }
    }
    if cli.verb == "scan" { return 0; }

    let (snap, doors) = (propose::StoreSnap::load(&cfg, now), propose::door_rules(&cfg));
    let proposals = propose::propose(&cfg, &rows, snap.as_ref(), Some(&doors.1));
    let mut receipts = Vec::new();
    if cli.verb == "run" && !cli.dry && cfg.bool("calibrate.apply", false) {
        if let Some(snap_ref) = snap.as_ref() {
            receipts = propose::apply(&cfg, &proposals, snap_ref, now, None, Some(&doors), |rec| {
                if room.is_empty() { return; }
                let text = if jstr(rec, "status") == "reverted" {
                    let cut: String = jstr(rec, "replay").chars().take(120).collect();
                    format!("calibrate REVERTED {} on {}: its replay broke after the write ({cut}); the store is back as it was", said(rec), jstr(rec, "rule"))
                } else {
                    let cut: String = jstr(rec, "why").chars().take(160).collect();
                    format!("[FYI] calibrate applied {} on {} (protection, listed for the record): {cut}; undo {}", said(rec), jstr(rec, "rule"), r_id(rec))
                };
                let _ = post_room(&cfg.global, &room, &text);
            });
        }
    } else if let Some(snap_ref) = snap.as_ref() {
        let (cb, mut budget) = (read_json_or(&cfg.state_path("casebook.json"), json!({})), MAX_REHEARSALS_PER_RUN);
        for p in proposals.iter().filter(|p| jbool(p, "applies") && (has_val(p, "tweak") || has_val(p, "door"))) {
            if budget == 0 { break; }
            let (mut last_cand, mut ok, mut detail) = (p.clone(), false, String::new());
            for cand in propose::candidates(p) {
                if budget == 0 { break; }
                budget -= 1;
                let (h, d) = propose::rehearse(&cand, snap_ref, &cb, &doors);
                (last_cand, ok, detail) = (cand, h, d);
                if ok { break; }
            }
            receipts.push(json!({
                "rule": last_cand.get("rule").cloned().unwrap_or(Value::Null), "status": if ok { "rehearsed" } else { "refused" },
                "rehearsal": detail, "kind": last_cand.get("kind").cloned().unwrap_or(Value::Null),
                "tweak": last_cand.get("tweak").cloned().unwrap_or(Value::Null), "door": last_cand.get("door").cloned().unwrap_or(Value::Null),
                "why": last_cand.get("why").cloned().unwrap_or(Value::Null),
                "protection": last_cand.get("protection").cloned().unwrap_or(Value::Bool(false)), "id": "-"
            }));
        }
    }

    let date_s = local_date(now);
    let out_path = cli.out.unwrap_or_else(|| cfg.expand(&MORNING_FILE_TEMPLATE.replace("%s", &date_s)));
    if let Some(parent) = out_path.parent() { let _ = std::fs::create_dir_all(parent); }
    let report_md = morning(&rows, &proposals, &receipts, days, now, 15);
    if let Err(e) = replace_atomic(&out_path, report_md.as_bytes(), ReplaceOptions { mode: 0o644 }) {
        let _ = writeln!(err, "calibrate: could not write morning file {}: {e}", out_path.display());
        return 1;
    }

    let c = counts(&rows);
    let lbl_parts: Vec<String> = LABELS.iter().map(|k| format!("{k} {}/{}", c[k].0, c[k].1)).collect();
    let _ = writeln!(out, "labels: {} (measured/inferred)", lbl_parts.join(", "));
    let mut applies_kinds: BTreeMap<String, usize> = BTreeMap::new();
    for p in proposals.iter().filter(|p| jbool(p, "applies")) { *applies_kinds.entry(jstr(p, "kind").to_string()).or_insert(0) += 1; }
    let kind_summary: Vec<String> = applies_kinds.iter().map(|(k, n)| format!("{k} {n}")).collect();
    let applied_n = receipts.iter().filter(|r| jstr(r, "status") == "applied").count();
    let refused_n = receipts.iter().filter(|r| matches!(jstr(r, "status"), "refused" | "reverted")).count();
    let _ = writeln!(out, "proposals {} ({}), applied {applied_n} (cap {}), refused {refused_n}; morning file {}",
        proposals.len(), kind_summary.join(", "), MAX_TWEAKS_PER_RUN, out_path.display());
    for r in receipts.iter().filter(|r| jstr(r, "status") == "applied") {
        let _ = writeln!(out, "applied {} {} {} receipt {}", jstr(r, "rule"), jstr(r, "kind"), said(r), r_id(r));
    }
    0
}

#[cfg(test)]
mod hardening_w3_tests {
    use super::*;
    use std::process::Command;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::mpsc;
    use std::time::Duration;

    #[test]
    fn append_jsonl_does_not_block_on_fifo() {
        static SEQ: AtomicU64 = AtomicU64::new(1);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("g5-calmod-w3-fifo-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let fifo = dir.join("receipts.jsonl");
        assert!(Command::new("mkfifo").arg(&fifo).status().unwrap().success());

        let (tx, rx) = mpsc::channel();
        let fifo_clone = fifo.clone();
        let handle = std::thread::spawn(move || {
            let _ = tx.send(append_jsonl(&fifo_clone, &[json!({"id": "r1"})]).is_err());
        });
        match rx.recv_timeout(Duration::from_secs(2)) {
            Ok(is_err) => {
                let _ = handle.join();
                let _ = std::fs::remove_dir_all(&dir);
                assert!(is_err, "append_jsonl must reject FIFO");
            }
            Err(_) => {
                let _ = OpenOptions::new().read(true).open(&fifo);
                let _ = handle.join();
                let _ = std::fs::remove_dir_all(&dir);
                panic!("append_jsonl blocked on FIFO");
            }
        }
    }
}
