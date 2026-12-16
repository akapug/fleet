//! Pure standalone JSON-on-stdin reader door (`fleetd fab-eval stack|reading|overflow`):
//! exposes `fleetd_bones::stack_pass::{summarize_fab, fab_items}` and
//! `fleetd_front::utilization::{reading, overflow, PRIMARY_ROLE}` with no daemon, socket,
//! key file, or state mutation so external monitors can drop gen3 Python imports.

use crate::utilization;
use fleetd_bones::stack_pass::{fab_items, summarize_fab, FabSettings};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{self, Read, Write};

const MAX_STDIN_BYTES: usize = 16 * 1024 * 1024;
const ROUTING_COVERAGE_ERR: &str = "routing_order must name every UP host; primary-only is not full routing coverage";
const USAGE: &str = "usage: fleetd fab-eval <stack|reading|overflow>
  Pure JSON reader on stdin -> JSON on stdout (opens no socket, state root or key).
  stack     stdin: {\"capacity\": {...}, \"now\": N[, \"at\": N, \"queue_wait_max_min\": N, ...]}
            stdout: {\"summary\": {...}, \"items\": [...]}
  reading   stdin: {\"capacity\": {...}, \"status\": {...}}
            stdout: {\"primary_role\": \"build-primary\", \"nodes\": [...], \"unknown\": [...]}
  overflow  stdin: {\"nodes\": [...]} or {\"capacity\": {...}, \"status\": {...}[, \"routing_order\": [...]]}
            stdout: {\"primary_role\": \"build-primary\", \"overflow\": {job_id: [host, cores, earlier]}, ...}";

/// `fleetd fab-eval <stack|reading|overflow>` entry point.
pub fn cli(args: &[String]) -> i32 {
    run(args, &mut io::stdin().lock(), &mut io::stdout().lock(), &mut io::stderr().lock())
}

fn run(args: &[String], input: &mut dyn Read, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let Some(sub) = args.first().map(String::as_str) else { let _ = writeln!(err, "{USAGE}"); return 2; };
    if args.len() == 1 && matches!(sub, "--help" | "-h" | "help") { let _ = writeln!(out, "{USAGE}"); return 0; }
    if args.len() != 1 { let _ = writeln!(err, "fleetd fab-eval: unexpected arguments: {:?}\n{USAGE}", &args[1..]); return 2; }
    let eval: fn(&Map<String, Value>) -> Result<Value, String> = match sub {
        "stack" => eval_stack,
        "reading" => eval_reading,
        "overflow" => eval_overflow,
        other => { let _ = writeln!(err, "fleetd fab-eval: unknown subcommand {other:?}\n{USAGE}"); return 2; }
    };
    match read_object(input).and_then(|req| eval(&req)).and_then(|doc| serde_json::to_string(&doc).map_err(|e| format!("encode failed: {e}"))) {
        Ok(text) => { let _ = writeln!(out, "{text}"); 0 }
        Err(why) => { let _ = writeln!(err, "fleetd fab-eval {sub}: {why}"); 2 }
    }
}

fn read_object(input: &mut dyn Read) -> Result<Map<String, Value>, String> {
    let mut buf = Vec::new();
    io::Read::take(input, (MAX_STDIN_BYTES + 1) as u64).read_to_end(&mut buf).map_err(|e| format!("stdin read failed: {e}"))?;
    if buf.len() > MAX_STDIN_BYTES { return Err(format!("stdin exceeds {MAX_STDIN_BYTES} bytes")); }
    match serde_json::from_slice::<Value>(&buf).map_err(|e| format!("invalid JSON: {e}"))? {
        Value::Object(map) => Ok(map),
        _ => Err("stdin must be a JSON object".into()),
    }
}

fn req_obj<'a>(req: &'a Map<String, Value>, key: &str, err: &str) -> Result<&'a Value, String> {
    req.get(key).filter(|v| v.is_object()).ok_or_else(|| err.to_owned())
}

fn finite_num(req: &Map<String, Value>, key: &str) -> Result<Option<f64>, String> {
    match req.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v.as_f64().filter(|n| n.is_finite()).map(Some).ok_or_else(|| format!("{key} must be a finite number")),
    }
}

/// The queue-age judgement (also `fleetd fab-alarm`'s, crate::fab_alarm, in process).
pub(crate) fn eval_stack(req: &Map<String, Value>) -> Result<Value, String> {
    let capacity = req_obj(req, "capacity", "capacity must be a JSON object")?;
    let now = finite_num(req, "now")?.ok_or_else(|| "now must be a finite number".to_owned())?;
    let at = finite_num(req, "at")?.unwrap_or(now);
    let mut settings = FabSettings::default();
    for (key, slot) in [
        ("queue_wait_max_min", &mut settings.queue_wait_max_min),
        ("max_age_s", &mut settings.max_age_s),
        ("min_up_pct", &mut settings.min_up_pct),
        ("disk_fill_max_pct", &mut settings.disk_fill_max_pct),
        ("infra_fail_max_pct", &mut settings.infra_fail_max_pct),
    ] {
        if let Some(v) = finite_num(req, key)? { *slot = v; }
    }
    let summary = summarize_fab(capacity);
    let items = fab_items(&settings, Some(&summary), Some(at), None, now);
    Ok(json!({"summary": summary, "items": items}))
}

fn eval_reading(req: &Map<String, Value>) -> Result<Value, String> {
    let capacity = req_obj(req, "capacity", "capacity must be a JSON object")?;
    let status = req_obj(req, "status", "status must be a JSON object")?;
    let (nodes, unknown) = utilization::reading(Some(capacity), Some(status));
    Ok(json!({"primary_role": utilization::PRIMARY_ROLE, "nodes": nodes, "unknown": unknown}))
}

fn overflow_map(seen: &BTreeMap<String, (String, f64, String)>) -> Map<String, Value> {
    seen.iter().map(|(job_id, (host, cores, earlier))| (job_id.clone(), json!([host, cores, earlier]))).collect()
}

fn set_roles(node: &Value, roles: Value) -> Value {
    let mut out = node.clone();
    if let Some(obj) = out.as_object_mut() { obj.insert("roles".into(), roles); }
    out
}

fn eval_overflow(req: &Map<String, Value>) -> Result<Value, String> {
    if let Some(nodes_val) = req.get("nodes") {
        let nodes = nodes_val.as_array().ok_or_else(|| "nodes must be a JSON array".to_owned())?;
        return Ok(json!({"primary_role": utilization::PRIMARY_ROLE, "overflow": overflow_map(&utilization::overflow(nodes))}));
    }
    let capacity = req_obj(req, "capacity", "nodes or capacity must be provided")?;
    let status = req_obj(req, "status", "status must be a JSON object")?;
    let (nodes, unknown) = utilization::reading(Some(capacity), Some(status));
    let Some(order_val) = req.get("routing_order") else {
        return Ok(json!({"primary_role": utilization::PRIMARY_ROLE, "nodes": nodes, "unknown": unknown, "overflow": overflow_map(&utilization::overflow(&nodes))}));
    };
    let order_arr = order_val.as_array().ok_or_else(|| "routing_order must be an array of non-empty strings".to_owned())?;
    if order_arr.is_empty() { return Err(ROUTING_COVERAGE_ERR.into()); }
    let mut rank = HashMap::new();
    for (idx, item) in order_arr.iter().enumerate() {
        let host = item.as_str().filter(|s| !s.is_empty()).ok_or_else(|| "routing_order must contain non-empty strings".to_owned())?;
        if rank.insert(host, idx).is_some() { return Err("duplicate routing_order".into()); }
    }
    let available: HashSet<&str> = capacity.get("nodes").and_then(Value::as_array).into_iter().flatten()
        .filter(|n| !n.get("excluded").and_then(Value::as_bool).unwrap_or(false) && !n.get("held").and_then(Value::as_bool).unwrap_or(false))
        .filter_map(|n| n.get("host").and_then(Value::as_str)).collect();
    let mut eligible = Vec::new();
    for n in &nodes {
        let host = n.get("host").and_then(Value::as_str).unwrap_or("");
        if n.get("state").and_then(Value::as_str) == Some("UP") && available.contains(host) {
            let &pos = rank.get(host).ok_or_else(|| ROUTING_COVERAGE_ERR.to_owned())?;
            eligible.push((n, pos));
        }
    }
    eligible.sort_by_key(|(_, pos)| *pos);
    let (mut seen_by_job, mut seen_pairs) = (BTreeMap::new(), BTreeMap::new());
    for &(later_node, later_pos) in &eligible {
        for &(earlier_node, earlier_pos) in &eligible {
            if earlier_pos >= later_pos { continue; }
            let pair = [set_roles(earlier_node, json!([utilization::PRIMARY_ROLE])), set_roles(later_node, json!([]))];
            for (job_id, (host, cores, earlier)) in utilization::overflow(&pair) {
                seen_pairs.entry((host.clone(), job_id.clone())).or_insert_with(|| (cores, earlier.clone()));
                seen_by_job.entry(job_id).or_insert((host, cores, earlier));
            }
        }
    }
    let matches: Vec<Value> = seen_pairs.into_iter()
        .map(|((host, job_id), (cores, earlier))| json!({"job_id": job_id, "host": host, "cores": cores, "earlier": earlier}))
        .collect();
    Ok(json!({"primary_role": utilization::PRIMARY_ROLE, "nodes": nodes, "unknown": unknown, "overflow": overflow_map(&seen_by_job), "matches": matches}))
}
