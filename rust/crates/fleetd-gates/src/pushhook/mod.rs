
pub mod custody;
pub mod flakes;
pub mod rust_census;
pub mod select;

use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Write};
use std::path::Path;

/// JSON CLI entrypoint wired under `fleetd land-door push-hook <custody|select|flakes|rust-census|push-tests>`.
pub fn cli_dispatch(
    args: &[String],
    stdin: &mut dyn Read,
    stdout: &mut dyn Write,
) -> Result<i32, String> {
    let Some(sub) = args.first().map(String::as_str) else {
        return Err("usage: fleetd land-door push-hook <custody|select|flakes|rust-census|push-tests>".into());
    };
    let mut raw = String::new();
    stdin
        .read_to_string(&mut raw)
        .map_err(|e| format!("reading push-hook payload: {e}"))?;
    let req: Value = if raw.trim().is_empty() {
        json!({})
    } else {
        serde_json::from_str(&raw).map_err(|e| format!("invalid push-hook json: {e}"))?
    };
    let out = match sub {
        "custody" => handle_custody(&req),
        "select" => handle_select(&req),
        "flakes" => handle_flakes(&req),
        "rust-census" => handle_rust_census(&req),
        "push-tests" => handle_push_tests(&req),
        other => return Err(format!("unknown push-hook subcommand {other:?}")),
    };
    let encoded = serde_json::to_string(&out).map_err(|e| format!("encode json: {e}"))?;
    writeln!(stdout, "{encoded}").map_err(|e| format!("write stdout: {e}"))?;
    Ok(0)
}

fn handle_custody(req: &Value) -> Value {
    let sample = custody::FixDoorRecord::default().to_value();
    let res = if req.get("fix_door").is_some() {
        custody::check_land_custody_cost(req)
    } else {
        custody::check_fix_door(if req.as_object().is_some_and(|m| m.is_empty()) {
            &sample
        } else {
            req
        })
    };
    match res {
        Ok(()) => json!({"ok": true, "fields": custody::FIX_DOOR_FIELDS}),
        Err(reason) => json!({
            "ok": false,
            "reason": reason,
            "invalid_reason": custody::INVALID_FIX_DOOR_REASON,
        }),
    }
}

fn str_vec(val: Option<&Value>) -> Vec<String> {
    let Some(arr) = val.and_then(Value::as_array) else {
        return Vec::new();
    };
    arr.iter().filter_map(Value::as_str).map(str::to_owned).collect()
}

fn str_set(val: Option<&Value>) -> BTreeSet<String> {
    str_vec(val).into_iter().collect()
}

fn str_map(val: Option<&Value>) -> BTreeMap<String, String> {
    let Some(obj) = val.and_then(Value::as_object) else {
        return BTreeMap::new();
    };
    obj.iter()
        .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_owned())))
        .collect()
}

fn str_vec_map(val: Option<&Value>) -> BTreeMap<String, Vec<String>> {
    let Some(obj) = val.and_then(Value::as_object) else {
        return BTreeMap::new();
    };
    obj.iter().map(|(k, v)| (k.clone(), str_vec(Some(v)))).collect()
}

fn str_set_map(val: Option<&Value>) -> BTreeMap<String, BTreeSet<String>> {
    let Some(obj) = val.and_then(Value::as_object) else {
        return BTreeMap::new();
    };
    obj.iter().map(|(k, v)| (k.clone(), str_set(Some(v)))).collect()
}

fn parse_kept_verdict(val: &Value) -> select::KeptVerdictRecord {
    select::KeptVerdictRecord {
        base: val.get("base").and_then(Value::as_str).unwrap_or("").to_owned(),
        head: val.get("head").and_then(Value::as_str).unwrap_or("").to_owned(),
        moved: val.get("moved").and_then(Value::as_bool).unwrap_or(false),
        modules: str_vec(val.get("modules")),
        reds: str_vec(val.get("reds")),
        flaky: str_vec(val.get("flaky")),
        unjudged: str_vec(val.get("unjudged")),
        scoped: str_vec(val.get("scoped")),
    }
}

fn parse_memo_rows(val: Option<&Value>) -> BTreeMap<String, select::MemoRow> {
    let Some(obj) = val.and_then(Value::as_object) else {
        return BTreeMap::new();
    };
    obj.iter()
        .filter_map(|(k, v)| {
            Some((
                k.clone(),
                select::MemoRow {
                    s: v.get("s").and_then(Value::as_f64)?,
                    done: v.get("done").and_then(Value::as_bool).unwrap_or(true),
                    at: v.get("at").and_then(Value::as_f64).unwrap_or(0.0),
                    wall: v.get("wall").and_then(Value::as_f64),
                },
            ))
        })
        .collect()
}

fn parse_receipt(val: &Value) -> flakes::AloneReceipt {
    let tests = val
        .get("tests")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .map(|row| flakes::TestCaseRow {
                    id: row.get("id").and_then(Value::as_str).unwrap_or("").to_owned(),
                    named: row.get("named").and_then(Value::as_bool).unwrap_or(true),
                    outcome: row.get("outcome").and_then(Value::as_str).unwrap_or("").to_owned(),
                    sigs: str_vec(row.get("sigs")),
                })
                .collect()
        })
        .unwrap_or_default();
    flakes::AloneReceipt {
        state: val.get("state").and_then(Value::as_str).unwrap_or("executed").to_owned(),
        tests,
        why: val.get("why").and_then(Value::as_str).map(str::to_owned),
    }
}

fn parse_module_answer(val: &Value) -> flakes::ModuleAnswer {
    let tip = val
        .get("tip")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().map(parse_receipt).collect())
        .unwrap_or_default();
    let base = val.get("base").filter(|v| !v.is_null()).map(parse_receipt);
    let inferred = val.get("inferred").filter(|v| v.is_object()).map(|inf| flakes::Inference {
        as_kind: inf.get("as_kind").and_then(Value::as_str).unwrap_or("").to_owned(),
        from: str_vec(inf.get("from")),
        why: inf.get("why").and_then(Value::as_str).unwrap_or("").to_owned(),
    });
    flakes::ModuleAnswer { tip, base, inferred }
}

fn handle_select(req: &Value) -> Value {
    let left_s = req.get("left_s").and_then(Value::as_f64).unwrap_or(240.0);
    let wait_s = req
        .get("wait_s")
        .and_then(Value::as_f64)
        .unwrap_or(select::SELECT_JOB_WAIT_DEFAULT_S);
    let timeout_s = select::select_job_timeout(left_s, wait_s);
    let select_job = req.get("select_job").and_then(Value::as_bool).unwrap_or(true);
    let land = req.get("land").and_then(Value::as_bool).unwrap_or(true);
    let node_answer = req.get("node_answer").filter(|v| v.is_array()).map(|v| str_vec(Some(v)));
    let node_why = req.get("node_why").and_then(Value::as_str).unwrap_or("no answer");
    let elapsed_s = req.get("elapsed_s").and_then(Value::as_f64).unwrap_or(timeout_s);
    let hub_modules = str_vec(req.get("hub_modules"));
    let outcome = select::resolve_node_selection(
        select_job,
        land,
        node_answer,
        node_why,
        elapsed_s,
        || hub_modules,
    );
    let on_hub = req.get("on_hub").and_then(Value::as_bool).unwrap_or(!select_job);
    let commit = req.get("commit").and_then(Value::as_str).unwrap_or("");
    let receipt_modules = str_set(req.get("receipt_modules"));
    let node_rerun = req.get("node_rerun").filter(|v| v.is_array()).map(|v| str_set(Some(v)));
    let hub_rerun = str_set(req.get("hub_rerun"));
    let cover: select::LaneCoverResult =
        select::lane_cover(on_hub, commit, &receipt_modules, node_rerun.as_ref(), || hub_rerun);
    let kept = req.get("kept_verdict").filter(|v| v.is_object()).map(parse_kept_verdict);
    let base = req.get("base").and_then(Value::as_str).unwrap_or("");
    let head = req.get("head").and_then(Value::as_str).unwrap_or("");
    let reuse_clean_merge = req.get("reuse_clean_merge").and_then(Value::as_bool).unwrap_or(true);
    let same: Option<select::SamePairAnswer> =
        select::same_pair_verdict(kept.as_ref(), base, head, land, reuse_clean_merge);
    let mode = match req.get("mode").and_then(Value::as_str) {
        Some("one-level") => select::ImportMode::OneLevel,
        Some("closure") => select::ImportMode::Closure,
        _ => select::ImportMode::TwoLevel,
    };
    let tests = str_set(req.get("tests"));
    let known = str_set(req.get("known"));
    let static_imports = str_set_map(req.get("static_imports"));
    let parents = str_set_map(req.get("parents"));
    let declared = str_vec_map(req.get("declared"));
    let changed_modules = str_set(req.get("changed_modules"));
    let mut picked: select::SelectionPick = select::select_modules(
        mode,
        &tests,
        &known,
        &static_imports,
        &parents,
        &declared,
        &changed_modules,
    );
    let changed_paths = str_vec(req.get("changed"));
    let reach_modules = str_map(req.get("modules"));
    let reach_texts = str_map(req.get("texts"));
    let go_roots = str_vec(req.get("go_roots"));
    let crate_inputs = str_vec_map(req.get("crate_inputs"));
    select::extend_with_build_reach(
        &mut picked,
        &tests,
        &select::BuildReachInput {
            changed: &changed_paths,
            modules: &reach_modules,
            texts: &reach_texts,
            go_roots: &go_roots,
            crate_inputs: &crate_inputs,
        },
    );
    let order = req
        .get("order")
        .filter(|v| v.is_array())
        .map(|v| str_vec(Some(v)))
        .unwrap_or_else(|| picked.modules.clone());
    let protected = str_set(req.get("protected"));
    let named = str_map(req.get("named"));
    let wider = str_map(req.get("wider"));
    let direct_candidates = req
        .get("direct")
        .filter(|v| v.is_array())
        .map(|v| str_set(Some(v)))
        .unwrap_or_else(|| picked.direct.iter().cloned().collect());
    let memo = parse_memo_rows(req.get("memo"));
    let wall = req.get("wall").and_then(Value::as_f64).unwrap_or(182.0);
    let slots = req.get("slots").and_then(Value::as_u64).unwrap_or(1) as usize;
    let cap = req.get("cap").and_then(Value::as_f64).unwrap_or(wall);
    let max_age = req.get("max_age").and_then(Value::as_f64).unwrap_or(86_400.0);
    let now = req.get("now").and_then(Value::as_f64).unwrap_or(0.0);
    let plan: select::DirectBudgetPlan = select::plan_budget_with_direct(
        &order,
        &protected,
        &named,
        &wider,
        &direct_candidates,
        &memo,
        wall,
        slots,
        cap,
        max_age,
        now,
    );
    let (code, node_modules, node_notes) = match outcome {
        select::NodeSelectionOutcome::Failed { code, notes, .. } => (code, Vec::new(), notes),
        select::NodeSelectionOutcome::Selected { modules, notes } => ("SELECTED".to_owned(), modules, notes),
    };
    let lane_covered = cover.covered.len();
    let same_pair = same.is_some();
    let same_pair_notes = same.map(|a| a.notes).unwrap_or_default();
    let scratch_gb = req
        .get("select_job_scratch_gb")
        .and_then(Value::as_f64)
        .unwrap_or(select::SELECT_SCRATCH_DEFAULT_GB);
    let key_prefix = req
        .get("key_prefix")
        .and_then(Value::as_str)
        .unwrap_or("push-proof-");
    let priority = req.get("priority").and_then(Value::as_str);
    let blocks = req.get("blocks").and_then(Value::as_str);
    let serves = select::select_serves_map(base, head, blocks);
    let select_words = select::select_job_words(key_prefix, priority, &serves, scratch_gb);
    let select_running_sample = req
        .get("running_line")
        .and_then(Value::as_str)
        .is_some_and(select::is_selection_running_line);
    let selection_job_out = req
        .get("selection_argv")
        .and_then(Value::as_array)
        .map(|_| {
            let argv = str_vec(req.get("selection_argv"));
            let cwd = req.get("cwd").and_then(Value::as_str).unwrap_or(".");
            let env = str_map(req.get("selection_env"));
            let wall_ms = req.get("selection_timeout_ms").and_then(Value::as_u64).unwrap_or(5_000);
            let queue_ms = req.get("selection_queue_ms").and_then(Value::as_u64);
            let drain_ms = req.get("selection_drain_ms").and_then(Value::as_u64).unwrap_or(1_000);
            match select::selection_job(
                &argv,
                std::path::Path::new(cwd),
                &env,
                std::time::Duration::from_millis(wall_ms),
                queue_ms.map(std::time::Duration::from_millis),
                std::time::Duration::from_millis(drain_ms),
            ) {
                Ok(v) => json!({"ok": true, "answer": v}),
                Err(why) => json!({"ok": false, "why": why}),
            }
        });
    let orig_plan = select::RerunPlanAnswer {
        modules: str_vec(req.get("orig_modules")),
        unknown: str_vec(req.get("orig_unknown")),
        by: str_vec_map(req.get("orig_by")),
    };
    let orig_known = orig_plan.is_known();
    let alt_specs = str_vec(req.get("alt_specs"));
    let priced = select::retry_plans(&alt_specs, std::time::Duration::from_millis(100), |s| {
        Ok(select::RerunPlanAnswer {
            modules: vec![s.clone()],
            unknown: Vec::new(),
            by: BTreeMap::new(),
        })
    });
    let alt_tuples: Vec<(String, BTreeSet<String>, Option<select::RerunPlanAnswer>)> = alt_specs
        .into_iter()
        .zip(priced)
        .map(|(s, ans)| (s, BTreeSet::new(), ans))
        .collect();
    let audits = str_set(req.get("audits"));
    let orig_ran = str_set(req.get("orig_ran"));
    let linked = req.get("linked").and_then(Value::as_bool).unwrap_or(true);
    let linked_count = select::retry_linked_modules(&orig_plan, &audits, &orig_ran).len();
    let chosen_retry = select::cheapest_retry(&orig_ran, &orig_plan, &alt_tuples, &audits, linked)
        .map(|(id, _, count)| json!({"id": id, "count": count}));
    json!({
        "timeout_s": timeout_s,
        "code": code,
        "node_modules": node_modules,
        "node_notes": node_notes,
        "unanswered_code": select::SELECT_JOB_UNANSWERED,
        "past_budget": select::PAST_BUDGET,
        "shares": [select::SELECTION_SHARE, select::SELECT_JOB_SHARE],
        "select_mark": select::SELECT_MARK,
        "select_scratch_key": select::SELECT_SCRATCH_KEY,
        "retry_sibling_limit_key": select::RETRY_SIBLING_LIMIT_KEY,
        "retry_sibling_limit_default": select::RETRY_SIBLING_LIMIT_DEFAULT,
        "retry_sibling_limit_max": select::RETRY_SIBLING_LIMIT_MAX,
        "select_words": select_words,
        "select_running": select_running_sample,
        "selection_job": selection_job_out,
        "orig_known": orig_known,
        "linked_count": linked_count,
        "cheapest_retry": chosen_retry,
        "lane_covered": lane_covered,
        "lane_covered_modules": cover.covered,
        "lane_cover_notes": cover.said,
        "same_pair": same_pair,
        "same_pair_notes": same_pair_notes,
        "direct_slow": plan.direct_slow_run,
        "left": plan.left,
        "budget_notes": plan.notes,
        "selected": picked.modules,
        "direct": picked.direct,
        "why": picked.why,
    })
}

fn handle_flakes(req: &Value) -> Value {
    let rows = str_vec_map(req.get("rows"));
    let mut answers: BTreeMap<String, flakes::ModuleAnswer> = req
        .get("answers")
        .and_then(Value::as_object)
        .map(|m| m.iter().map(|(k, v)| (k.clone(), parse_module_answer(v))).collect())
        .unwrap_or_default();
    let known_flakes = str_vec(req.get("known_flakes").or_else(|| req.get("keeper_flaky")));
    let keeper_flaky: BTreeSet<String> = known_flakes.iter().cloned().collect();
    let v: flakes::Verdict = flakes::judge(&rows, &answers, &keeper_flaky);
    let after = if let Some(qa_obj) = req.get("quiet_answers").and_then(Value::as_object) {
        let quiet_answers: BTreeMap<String, (Option<flakes::AloneReceipt>, Option<flakes::AloneReceipt>)> = qa_obj
            .iter()
            .map(|(k, entry)| {
                let tip = entry.get("tip").filter(|v| !v.is_null()).map(parse_receipt);
                let base = entry.get("base").filter(|v| !v.is_null()).map(parse_receipt);
                (k.clone(), (tip, base))
            })
            .collect();
        flakes::confirm_quiet(&rows, &mut answers, &v, &keeper_flaky, |mods, _flags| {
            mods.iter()
                .filter_map(|m| quiet_answers.get(m).map(|pair| (m.clone(), pair.clone())))
                .collect()
        })
    } else {
        v
    };
    let answered: BTreeMap<String, (flakes::AloneReceipt, flakes::AloneReceipt, Vec<String>)> = req
        .get("answered")
        .and_then(Value::as_object)
        .map(|m| {
            m.iter()
                .filter_map(|(k, entry)| {
                    let tip = parse_receipt(entry.get("tip")?);
                    let base = parse_receipt(entry.get("base")?);
                    let lines = str_vec(entry.get("lines"));
                    Some((k.clone(), (tip, base, lines)))
                })
                .collect()
        })
        .unwrap_or_default();
    let first = str_vec(req.get("first"));
    let stop = req.get("stop").and_then(Value::as_u64).unwrap_or(1) as usize;
    let cap = req.get("cap").and_then(Value::as_u64).unwrap_or(20) as usize;
    let inferred = flakes::infer(&answered, &first, stop, cap, &known_flakes);
    let stopped = flakes::caused_stop(&answered, stop, &known_flakes);
    let selected = str_vec(req.get("selected"));
    let flake_modules: Vec<String> = selected
        .iter()
        .filter(|m| flakes::flake_module(m, &known_flakes))
        .cloned()
        .collect();
    let jobenv = flakes::build_known_flakes_jobenv(&known_flakes, &selected);
    let inherited = str_map(req.get("inherited_env"));
    let applied = flakes::apply_jobenv(&inherited, &jobenv);
    let applied_keys = applied.len();
    json!({
        "env": flakes::KNOWN_FLAKES_ENV,
        "confirm_needed": flakes::FLAKE_CONFIRM_NEEDED,
        "quiet_flag": flakes::QUIET_NODE_FLAG,
        "unset": flakes::JOB_SCRIPT_UNSET,
        "pending": after.pending_flakes.len(),
        "pending_flakes": after.pending_flakes,
        "caused": after.caused,
        "flaky": after.flaky,
        "inherited": after.inherited,
        "unanswered": after.unanswered,
        "unread": after.unread,
        "keeper_flaky": after.keeper_flaky,
        "flake_modules": flake_modules,
        "inferred": inferred.map(|i| json!({"as_kind": i.as_kind, "from": i.from, "why": i.why})),
        "caused_stop": stopped,
        "jobenv": jobenv,
        "applied_env": applied,
        "applied_env_keys": applied_keys,
    })
}

/// `push-tests`: the duty-4 test-selection rung, run as `fleetd land-door push-hook push-tests` by the
/// pre-push hook (pending:push-tests-hook). The caller sends git's ref-update lines as `refs`
/// (`<local ref> <local sha> <remote ref> <remote sha>` per line); the answer's `rc` is the hook's
/// exit code and `lines` are the verdict lines the hook writes to stderr.
fn handle_push_tests(req: &Value) -> Value {
    use crate::land::pushtests::{self, Push, RungSettings};
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    let refs = req.get("refs").and_then(Value::as_str).unwrap_or("").to_owned();
    let root = req
        .get("root")
        .and_then(Value::as_str)
        .map(PathBuf::from)
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_default();
    let trunk_ref = req
        .get("trunk_ref")
        .and_then(Value::as_str)
        .unwrap_or("refs/heads/main")
        .to_owned();
    let land = req
        .get("land")
        .and_then(Value::as_bool)
        .or_else(|| std::env::var(pushtests::LAND_ENV).ok().map(|v| v == "1"))
        .unwrap_or(false);
    let train = req
        .get("train")
        .and_then(Value::as_bool)
        .or_else(|| std::env::var(pushtests::TRAIN_ENV).ok().map(|v| v == "1"))
        .unwrap_or(false);
    let at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    let fab_home = req
        .get("fab_home")
        .and_then(Value::as_str)
        .map(PathBuf::from)
        .or_else(fleetd_infra::fabhome::fab_home);
    let mut settings = fab_home.map_or_else(RungSettings::default, |home| RungSettings::read(&home, at));
    settings.fleet_home = req.get("fleet_home").and_then(Value::as_str).map(PathBuf::from);
    settings.destination = req.get("destination").and_then(Value::as_str).filter(|d| crate::land::git::is_oid(d)).map(str::to_owned);
    settings.reuse &= settings.destination.is_some(); // older hook: no destination binding, so run everything
    let warm = if !land && settings.warm_selection && std::env::var(pushtests::WARM_ENV).map_or(true, |v| v != "0") {
        warm_line(root.as_path(), &refs, &trunk_ref, &settings)
    } else {
        String::new()
    };
    let said = pushtests::push_tests(&Push { root: root.as_path(), trunk_ref: &trunk_ref, land, train }, &refs, &settings);
    let mut lines = said.lines;
    if !warm.is_empty() {
        lines.insert(0, format!("{} {warm}", pushtests::TEST_RUNG));
    }
    json!({"rc": said.rc, "lines": lines})
}

/// Clippy's part of the warm, said beside it: the crates the push's diff touches (the land's own selection, one crate
/// dir per changed path under rust/crates/), or why nothing runs. It is a warm, not a verdict: its red reaches the
/// author through the job's log before the land's gate would say it.
fn clippy_line(root: &Path, base: &str, head: &str, settings: &crate::land::pushtests::RungSettings) -> String {
    let diff = crate::land::git::run(root, &["diff", "--name-only", "--no-renames", base, head], std::time::Duration::from_secs(60), &crate::gate_reuse::PINNED_GIT);
    if !diff.ok() {
        return " Clippy: not warmed (the diff cannot be read)".into();
    }
    let paths: Vec<&str> = diff.out.lines().filter(|l| l.starts_with("rust/")).collect();
    if paths.is_empty() {
        return " Clippy: nothing to warm (the change touches no rust path)".into();
    }
    let all_crates = paths.iter().all(|p| p.strip_prefix("rust/crates/").is_some_and(|r| r.contains('/')));
    if !all_crates {
        return " Clippy: not warmed (the change touches the workspace itself, so it would be the whole workspace)".into();
    }
    let mut dirs: Vec<&str> = paths.iter().filter_map(|p| p.strip_prefix("rust/crates/")?.split('/').next()).collect();
    // A crate dir whose Cargo.toml did not change still builds its deps; the land's clippy selection is the same one.

    dirs.sort_unstable();
    dirs.dedup();
    let mut pkgs = Vec::new();
    for dir in dirs {
        // fail-open-allow: a crate dir with no readable manifest just warms nothing; the land's own Clippy names it.
        let manifest = fleetd_infra::fs::read_regular(&root.join("rust/crates").join(dir).join("Cargo.toml"))
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned()).unwrap_or_default();
        let name = manifest.lines().skip_while(|l| l.trim() != "[package]").find_map(|l| l.trim().strip_prefix("name = \"")?.strip_suffix('"').map(str::to_owned));
        match name {
            Some(n) => pkgs.push(n),
            None => return format!(" Clippy: not warmed (rust/crates/{dir} names no package)"),
        }
    }
    let script = format!("cd rust && cargo clippy {} --all-targets --offline --locked -- -D warnings", pkgs.iter().map(|p| format!("-p {p}")).collect::<Vec<_>>().join(" "));
    let clippy = detached_test(root, head, &script, &settings.fab);
    let clippy = match clippy {
        Ok(job) => format!(" Clippy on {}: warming {job}", pkgs.join(", ")),
        Err(why) => format!(" Clippy: {why}"),
    };
    format!("{clippy}{}", rules_line(root, &diff.out, head, settings))
}

const RULE_STRIP_TEST: &str = "every_rule_strips_to_the_js_prior_ships";

/// The rule-strip leg of the warm, said like Clippy's: run only when the diff touches a rule (rules/*.ts), as one detached
/// fab job of the one test that judges them all.
fn rules_line(root: &Path, diff: &str, head: &str, settings: &crate::land::pushtests::RungSettings) -> String {
    let touched: Vec<&str> = diff.lines().filter(|l| l.strip_prefix("rules/").is_some_and(|r| r.ends_with(".ts"))).collect();
    if touched.is_empty() {
        return String::new();
    }
    let script = format!("cd rust && cargo test -p fleetd-hooks --offline --locked --test suite {RULE_STRIP_TEST}");
    match detached_test(root, head, &script, &settings.fab) {
        Ok(job) => format!("; rule-strip ({} rules changed): warming {job}", touched.len()),
        Err(why) => format!("; rule-strip: {why}"),
    }
}

/// One detached fab job of `script` on `head`, returning its id: the warm's one way to start work, shared by every leg.
fn detached_test(root: &Path, head: &str, script: &str, fab: &str) -> Result<String, String> {
    let mut cmd = std::process::Command::new(fab);
    cmd.args(["test", "--repo", &root.to_string_lossy(), "--ref", head, "--detach", "--", "bash", "-c", script]).current_dir(root);
    match cmd.output() {
        Ok(o) if o.status.success() => {
            let text = String::from_utf8_lossy(&o.stdout);
            // `fab: id=job_...` is the detached answer's id line.
            text.split_whitespace().map(|w| w.rsplit('=').next().unwrap_or(w)).find(|w| w.starts_with("job_")).map(str::to_owned)
                .ok_or_else(|| "the warm job answered no id".into())
        }
        Ok(o) => Err(format!("not warmed ({})", String::from_utf8_lossy(&o.stderr).lines().last().unwrap_or("refused").trim())),
        Err(e) => Err(format!("not warmed ({e})")),
    }
}

/// The warm line a lane push's hook reads: the detached job that builds the units `base..head` selects, started before
/// the land door judges the push (its export check and gate wait on the same tree's build). Best effort: a warm that
/// cannot start says why and changes no verdict. A tip the destination does not hold yet (a new branch) has no base.
fn warm_line(root: &Path, refs: &str, trunk_ref: &str, settings: &crate::land::pushtests::RungSettings) -> String {
    let Some(update) = refs.lines().map(|l| l.split_whitespace().collect::<Vec<_>>()).find(|w| w.len() == 4 && w[2] == trunk_ref) else {
        return String::new();
    };
    let (head, base) = (update[1], update[3]);
    if base.chars().all(|c| c == '0') || !crate::land::git::is_oid(base) || !crate::land::git::is_oid(head) {
        return "warming nothing: the destination holds no trunk to compare with".into();
    }
    match crate::land::pushtests::warm_push(root, base, head, settings) {
        Ok(job) => format!("warming {job}: the build of the selected units runs detached; `fab tail {job}` reads it (FAB_PUSH_WARM=0 turns this off).{}", clippy_line(root, base, head, settings)),
        Err(why) => format!("warming nothing: {why}"),
    }
}

fn handle_rust_census(req: &Value) -> Value {
    let modules = str_vec(req.get("modules"));
    let sources = str_map(req.get("sources"));
    let lease_enabled = req.get("rust_lease_enabled").and_then(Value::as_bool).unwrap_or(true);
    let warm_target_dir = req.get("warm_target_dir").and_then(Value::as_str).unwrap_or("");
    let hooks = str_map(req.get("hooks"));
    let builders = rust_census::rust_builders(&modules, |m| sources.get(m).cloned());
    let lease: rust_census::RustLeaseRequest =
        rust_census::rust_lease_args(&modules, lease_enabled, warm_target_dir, |m| {
            sources.get(m).cloned()
        });
    let prebuild: rust_census::PrebuildRunReport =
        rust_census::run_build_only_helpers(&modules, |m| {
            hooks.get(m).map(|state| {
                if let Some(msg) = state.strip_prefix("skipped:") {
                    rust_census::HookOutcome::Skipped(msg.to_owned())
                } else if let Some(msg) = state.strip_prefix("failed:") {
                    rust_census::HookOutcome::Failed(msg.to_owned())
                } else {
                    rust_census::HookOutcome::Built
                }
            })
        });
    json!({
        "builders": builders,
        "lease_flags": lease.flags,
        "cargo_target_dir": lease.cargo_target_dir,
        "prebuild_hook": rust_census::PREBUILD_HOOK,
        "prebuild_ok": prebuild.ok,
        "prebuild_called": prebuild.called,
        "prebuild_errors": prebuild.errors,
    })
}

#[cfg(test)]
mod tests {
    use super::{cli_dispatch, rules_line, RULE_STRIP_TEST};
    use serde_json::{json, Value};

    fn run_sub(sub: &str, payload: &Value) -> Value {
        let body = payload.to_string();
        let mut stdin = body.as_bytes();
        let mut stdout = Vec::new();
        let rc = cli_dispatch(&[sub.to_owned()], &mut stdin, &mut stdout).expect("cli_dispatch");
        assert_eq!(rc, 0);
        serde_json::from_slice(&stdout).expect("valid json output")
    }

    #[test]
    fn push_hook_select_wires_real_selection_and_direct_budget_plan() {
        let req = json!({
            "left_s": 240.0,
            "wait_s": 180.0,
            "select_job": true,
            "land": true,
            "node_answer": ["tests.test_direct", "tests.test_two_hops"],
            "mode": "two-level",
            "tests": ["tests.test_direct", "tests.test_two_hops", "tests.test_other"],
            "known": [
                "fleetd.hooks.judge",
                "fleetd.hooks.rungs.fable_spawn",
                "tests.test_direct",
                "tests.test_two_hops",
                "tests.test_other"
            ],
            "static_imports": {
                "tests.test_two_hops": ["fleetd.hooks.judge"]
            },
            "declared": {
                "fleetd.hooks.judge": ["fleetd.hooks.rungs.*"],
                "tests.test_direct": ["fleetd.hooks.rungs.fable_spawn"]
            },
            "changed_modules": ["fleetd.hooks.rungs.fable_spawn"],
            "memo": {
                "tests.test_direct": {"s": 372.0, "done": true, "at": 1000.0, "wall": 182.0},
                "tests.test_two_hops": {"s": 372.0, "done": true, "at": 1000.0, "wall": 182.0}
            },
            "wall": 182.0,
            "slots": 4,
            "cap": 182.0,
            "max_age": 86400.0,
            "now": 1000.0,
            "base": "1111111111111111111111111111111111111111",
            "head": "2222222222222222222222222222222222222222",
            "kept_verdict": {
                "base": "1111111111111111111111111111111111111111",
                "head": "2222222222222222222222222222222222222222",
                "modules": ["tests.test_direct"]
            }
        });
        let out = run_sub("select", &req);
        assert_eq!(out["code"], "SELECTED");
        assert_eq!(out["same_pair"], true);
        assert_eq!(out["selected"], json!(["tests.test_direct", "tests.test_two_hops"]));
        assert_eq!(out["direct"], json!(["tests.test_direct"]));
        assert_eq!(out["direct_slow"], json!(["tests.test_direct"]));
        assert!(out["left"]["tests.test_two_hops"].as_str().is_some_and(|s| s.contains("372")));
        assert!(out["left"].get("tests.test_direct").is_none());
    }

    #[test]
    fn push_hook_flakes_wires_real_judge_confirm_quiet_infer_and_flake_module() {
        let red = json!({
            "state": "executed",
            "tests": [{"id": "tests.test_a.A.test_x", "named": true, "outcome": "failed", "sigs": ["AssertionError: bad"]}]
        });
        let green = json!({
            "state": "executed",
            "tests": [{"id": "tests.test_a.A.test_x", "named": true, "outcome": "passed", "sigs": []}]
        });
        let req = json!({
            "rows": {"tests.test_a": ["tests.test_a.A.test_x"]},
            "answers": {"tests.test_a": {"tip": [red], "base": green}},
            "known_flakes": ["tests.test_a.A.test_x"],
            "answered": {"tests.test_a": {"tip": red, "base": green, "lines": ["AssertionError: bad"]}},
            "first": ["AssertionError: bad"],
            "stop": 1,
            "cap": 20,
            "selected": ["tests.test_a", "tests.test_plain"],
            "inherited_env": {"FAB_PUSH_KNOWN_FLAKES": "tests.stale", "KEEP": "1"}
        });
        let pending = run_sub("flakes", &req);
        assert_eq!(pending["pending"], 1);
        assert_eq!(pending["flake_modules"], json!(["tests.test_a"]));
        assert!(pending["inferred"].is_null());
        assert_eq!(pending["caused_stop"], json!([]));
        assert_eq!(pending["applied_env"]["FAB_PUSH_KNOWN_FLAKES"], "tests.test_a.A.test_x");
        assert_eq!(pending["applied_env"]["KEEP"], "1");

        // With quiet confirmation showing an exact named tip pass, the pending flake clears.
        let mut with_quiet = req.clone();
        with_quiet["quiet_answers"] = json!({"tests.test_a": {"tip": green, "base": null}});
        let cleared = run_sub("flakes", &with_quiet);
        assert_eq!(cleared["pending"], 0);
        assert_eq!(cleared["flaky"]["tests.test_a.A.test_x"], "tests.test_a");

        // Without known_flakes, the same answered sample triggers both infer and caused_stop.
        let mut no_flakes = req;
        no_flakes["known_flakes"] = json!([]);
        let inferred = run_sub("flakes", &no_flakes);
        assert_eq!(inferred["inferred"]["as_kind"], "caused");
        assert_eq!(inferred["caused_stop"], json!(["tests.test_a"]));
    }

    #[test]
    fn push_hook_rust_census_wires_real_transitive_census_lease_and_hooks() {
        let req = json!({
            "modules": ["tests.test_p", "tests.test_plain"],
            "sources": {
                "tests.helper": "from tests import rustbuild\n",
                "tests.test_p": "from tests import helper\n",
                "tests.test_plain": "import unittest\n"
            },
            "rust_lease_enabled": true,
            "warm_target_dir": "/var/cache/fleet/warm",
            "hooks": {
                "tests.test_p": "built"
            }
        });
        let out = run_sub("rust-census", &req);
        assert_eq!(out["builders"], json!(["tests.test_p"]));
        assert_eq!(out["lease_flags"], json!(["--compiler-use", "rust"]));
        assert_eq!(out["cargo_target_dir"], "/var/cache/fleet/warm");
        assert_eq!(out["prebuild_ok"], true);
        assert_eq!(out["prebuild_called"], json!(["tests.test_p"]));
    }

    /// The rule-strip leg runs only when the diff touches a rule (.ts), starts one detached job of the one test that
    /// judges them all, and is said beside the warm, never as a verdict.
    #[test]
    fn the_warm_runs_the_rule_strip_test_only_when_a_rule_changed() {
        let root = std::env::temp_dir().join(format!("ph-rules-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let runs = root.join("fab-runs");
        let fab = root.join("fab-stub");
        std::fs::write(&fab, format!("#!/bin/sh\n{{ printf '%s' \"$*\" | tr '\n' ' '; echo; }} >>{}\necho 'fab: id=job_rulesstub'\n", runs.display())).unwrap();
        std::fs::set_permissions(&fab, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        let s = crate::land::pushtests::RungSettings { fab: fab.to_string_lossy().into_owned(), ..Default::default() };
        let head = "2".repeat(40);
        assert_eq!(rules_line(&root, "rust/crates/a/src/lib.rs\nREADME\n", &head, &s), "", "no rule changed, no leg");
        let said = rules_line(&root, "rules/actions.ts\nrules/angle_wait.ts\n", &head, &s);
        assert_eq!(said, "; rule-strip (2 rules changed): warming job_rulesstub", "{said}");
        let line = std::fs::read_to_string(&runs).unwrap();
        assert_eq!(line, format!("test --repo {} --ref {head} --detach -- bash -c cd rust && cargo test -p fleetd-hooks --offline --locked --test suite {RULE_STRIP_TEST}\n", root.display()));
        let _ = std::fs::remove_dir_all(root);
    }
}
