use std::collections::BTreeMap;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use serde_json::{json, Map, Value};

use crate::facts::git::cached_registry;
use crate::facts::lane_stop::{build_reply_index_v2, project_for_cwd};
use crate::facts::{CallFactHost, FactCaps, LiveFactContext, Scalars};
use crate::host::FactHost;
use crate::pinned::PinnedConfig;
use crate::pinnedlane::PinnedSource;
use crate::Event;

fn scratch(tag: &str) -> PathBuf {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "fleetd-hooks-p95-cure-{tag}-{}-{}-{seq}",
        std::process::id(),
        SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create scratch dir");
    dir
}

fn write_settled(path: &Path, contents: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create parent");
    }
    fs::write(path, contents).expect("write file");
    let past = SystemTime::now()
        .checked_sub(Duration::from_secs(3600))
        .expect("past timestamp");
    let file = File::options().write(true).open(path).expect("open for mtime");
    file.set_modified(past).expect("backdate mtime");
}

fn store_md(etype: &str, id: &str, load_class: &str, project: &str, statement: &str, keywords: &str) -> String {
    format!(
        "---\nname: {etype}-{id}\nmetadata:\n  type: {etype}\n  id: {id}\n  statement: {statement}\n  gloss: {statement}\n  confidence: 0.90\n  load_class: {load_class}\n  status: live\n  keywords: {keywords}\n  project: {project}\n  stated_ts: 2026-12-01T00:00:00Z\n  last_updated: 2026-12-01T00:00:00Z\n---\n\n{statement}\n"
    )
}

fn make_ctx(global: &Path, cwd: Option<&str>, event: Event) -> LiveFactContext {
    let mut payload = Map::new();
    if let Some(c) = cwd {
        payload.insert("cwd".into(), Value::String(c.to_string()));
    }
    payload.insert("last_assistant_message".into(), Value::String("done checking".into()));
    let scalars = Scalars::from_payload_with_seat(event, &payload, None);
    LiveFactContext::new(
        global.to_path_buf(),
        global.to_path_buf(),
        scalars,
        payload,
        BTreeMap::new(),
        Arc::new(BTreeMap::new()),
        Arc::new(FactCaps::default()),
        None,
    )
}

#[test]
fn pinned_source_keeps_multiple_project_lenses_warm_and_invalidates_on_change() {
    // Nest `store_dir` under a private `<root>/_global` (matching production `<fleet_home>/_global`)
    // and pass a private empty `release_root` so `scoped_roots_in_release` / `project_roots` never
    // probe `$TMPDIR/alpha` or `$TMPDIR/beta` (which share `$TMPDIR` with concurrent workspace tests)
    // and never fall back to ambient `FLEET_RELEASE_ROOT`.
    let root = scratch("pinned-lenses");
    let dir = root.join("_global");
    let release_root = root.join("release");
    fs::create_dir_all(&release_root).expect("create private release root");
    let alpha_file = dir.join("premises/alpha-rule.md");
    let beta_file = dir.join("premises/beta-rule.md");
    write_settled(
        &alpha_file,
        &store_md("premise", "alpha-rule", "always", "alpha", "Alpha rule v1", "alpha"),
    );
    write_settled(
        &beta_file,
        &store_md("premise", "beta-rule", "always", "beta", "Beta rule v1", "beta"),
    );

    let source = PinnedSource::new(
        Vec::new(),
        Some(dir.clone()),
        Some(release_root),
        Arc::new(BTreeMap::new()),
        PinnedConfig::default(),
    );

    let a1 = source.cached_lane(Some("alpha")).expect("alpha lens lane");
    assert!(a1.always.iter().any(|r| r.statement == "Alpha rule v1"), "alpha fixture must load");
    let b1 = source.cached_lane(Some("beta")).expect("beta lens lane");
    assert!(b1.always.iter().any(|r| r.statement == "Beta rule v1"), "beta fixture must load");
    let a2 = source.cached_lane(Some("alpha")).expect("alpha lens lane again");

    assert!(
        Arc::ptr_eq(&a1, &a2),
        "alternating project lenses must stay warm in PinnedSource instead of thrashing a single-slot cache \
         (cached_lenses={}, a1={:p}, a2={:p}, dir={})",
        source.cached_lens_count(),
        Arc::as_ptr(&a1),
        Arc::as_ptr(&a2),
        dir.display(),
    );

    // Mutate alpha's premise and verify immediate invalidation.
    fs::write(
        &alpha_file,
        store_md("premise", "alpha-rule", "always", "alpha", "Alpha rule v2", "alpha"),
    )
    .unwrap();
    let a3 = source.cached_lane(Some("alpha")).expect("alpha lens lane after edit");
    assert!(!Arc::ptr_eq(&a1, &a3), "modified store file must invalidate cached lens");
    assert!(
        a3.always.iter().any(|r| r.statement == "Alpha rule v2"),
        "updated premise text must be visible immediately after edit"
    );

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn pinned_source_nested_global_dir_isolates_from_sibling_parent_project_writes() {
    // Regression proof: when `store_dir` sits directly under a shared parent directory (`outer/flat`),
    // `project_roots` walks `outer/alpha`, so a sibling's fresh write in `outer/alpha/premises/`
    // (within `racy_s`) prevents `PinnedSource` from caching the lens (`!Arc::ptr_eq(&a1, &a2)`).
    // Nesting `store_dir` under `outer/nested/_global` keeps `project_roots` confined to `outer/nested`.
    let outer = scratch("pinned-lenses-isolation");
    let sibling_fresh = outer.join("alpha/premises/sibling-fresh.md");
    fs::create_dir_all(sibling_fresh.parent().unwrap()).unwrap();
    fs::write(
        &sibling_fresh,
        store_md("premise", "sibling-fresh", "always", "alpha", "Sibling fresh", "alpha"),
    )
    .unwrap();

    let flat_dir = outer.join("flat");
    write_settled(
        &flat_dir.join("premises/alpha-rule.md"),
        &store_md("premise", "alpha-rule", "always", "alpha", "Alpha rule v1", "alpha"),
    );
    let flat_source = PinnedSource::new(
        Vec::new(),
        Some(flat_dir),
        Some(outer.join("release-flat")),
        Arc::new(BTreeMap::new()),
        PinnedConfig::default(),
    );
    let f1 = flat_source.cached_lane(Some("alpha")).expect("flat alpha lens");
    let f2 = flat_source.cached_lane(Some("alpha")).expect("flat alpha lens again");
    assert!(
        !Arc::ptr_eq(&f1, &f2),
        "unnested store_dir escapes into parent/alpha and must miss cache on fresh sibling write"
    );

    let nested_dir = outer.join("nested/_global");
    write_settled(
        &nested_dir.join("premises/alpha-rule.md"),
        &store_md("premise", "alpha-rule", "always", "alpha", "Alpha rule v1", "alpha"),
    );
    let nested_source = PinnedSource::new(
        Vec::new(),
        Some(nested_dir),
        Some(outer.join("nested/release")),
        Arc::new(BTreeMap::new()),
        PinnedConfig::default(),
    );
    let n1 = nested_source.cached_lane(Some("alpha")).expect("nested alpha lens");
    let n2 = nested_source.cached_lane(Some("alpha")).expect("nested alpha lens again");
    assert!(
        Arc::ptr_eq(&n1, &n2),
        "nested <root>/_global store_dir must stay isolated from parent/alpha and hit cache"
    );

    let _ = fs::remove_dir_all(&outer);
}

#[test]
fn project_for_cwd_caches_settled_registry_and_invalidates_on_change() {
    let dir = scratch("registry-cache");
    let target_root = dir.join("repos/target-proj");
    let target_sub = target_root.join("src/nested");
    fs::create_dir_all(&target_sub).unwrap();

    let mut projects = Map::new();
    for i in 0..240 {
        let p = dir.join(format!("repos/proj-{i:03}"));
        fs::create_dir_all(&p).unwrap();
        projects.insert(format!("proj-{i:03}"), json!({ "path": p.to_string_lossy() }));
    }
    projects.insert("target-proj".into(), json!({ "path": target_root.to_string_lossy() }));
    let reg_path = dir.join("registry.json");
    write_settled(&reg_path, &json!({ "projects": projects }).to_string());

    let ctx = make_ctx(&dir, None, Event::PreToolUse);
    let sub_str = target_sub.to_string_lossy().into_owned();
    let r1 = cached_registry(&ctx);
    let r2 = cached_registry(&ctx);
    assert!(
        Arc::ptr_eq(&r1, &r2),
        "settled registry.json must hit the stat-keyed cache without re-parsing or re-calling realpath"
    );
    assert_eq!(project_for_cwd(&ctx, &sub_str).as_deref(), Some("target-proj"));

    // Update registry.json and verify immediate invalidation.
    projects.remove("target-proj");
    projects.insert("renamed-proj".into(), json!({ "path": target_root.to_string_lossy() }));
    fs::write(&reg_path, json!({ "projects": projects }).to_string()).unwrap();
    let r3 = cached_registry(&ctx);
    assert!(!Arc::ptr_eq(&r1, &r3), "modified registry.json must invalidate cached registry");
    assert_eq!(project_for_cwd(&ctx, &sub_str).as_deref(), Some("renamed-proj"));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn stop_reply_data_caches_settled_index_and_skips_census_when_empty() {
    let dir = scratch("stop-reply-cache");
    for i in 0..32 {
        let f = dir.join(format!("heuristics/h-{i:03}.md"));
        write_settled(
            &f,
            &store_md(
                "heuristic",
                &format!("h-{i:03}"),
                "jit",
                "*",
                "Regular non-reply heuristic",
                "general, note",
            ),
        );
    }
    let mut df = Map::new();
    for i in 0..2000 {
        df.insert(format!("word{i:04}"), json!(i % 50 + 1));
    }
    write_settled(
        &dir.join(".state/prompt-census.json"),
        &json!({ "turns": 500, "df": df }).to_string(),
    );

    // 1. With no arrival.reply entries, census must not be loaded/marshalled into QuickJS.
    let mut host = CallFactHost::with_live_readers(Arc::new(make_ctx(&dir, None, Event::Stop)));
    let empty_ans = host.read("stop.reply_data", &Value::Null).expect("stop.reply_data empty");
    assert_eq!(empty_ans["entries"].as_array().map(Vec::len), Some(0));
    assert_eq!(
        empty_ans["census"]["df"].as_object().map(Map::len),
        Some(0),
        "stop.reply_data must skip loading/marshalling prompt-census.json when entries is empty"
    );

    // 2. Add a settled arrival.reply entry: now census IS loaded and repeated Stop calls hit the index cache.
    write_settled(
        &dir.join("heuristics/reply-1.md"),
        &store_md(
            "heuristic",
            "reply-1",
            "jit",
            "*",
            "Check reply wording",
            "route:arrival.reply, verification, groundtruth",
        ),
    );
    let ctx1 = make_ctx(&dir, None, Event::Stop);
    let idx1 = build_reply_index_v2(&ctx1);
    let idx2 = build_reply_index_v2(&ctx1);
    assert_eq!(idx1.0.len(), 1);
    assert!(
        Arc::ptr_eq(&idx1, &idx2),
        "settled stop-reply store index must hit the stat-keyed cache across Stop calls"
    );
    let mut host = CallFactHost::with_live_readers(Arc::new(make_ctx(&dir, None, Event::Stop)));
    let warm = host.read("stop.reply_data", &Value::Null).expect("stop.reply_data warm");
    assert_eq!(warm["entries"].as_array().map(Vec::len), Some(1));
    assert_eq!(warm["census"]["turns"].as_i64(), Some(500));

    // 3. Add another arrival.reply entry and verify immediate invalidation.
    fs::write(
        dir.join("heuristics/reply-2.md"),
        store_md(
            "heuristic",
            "reply-2",
            "jit",
            "*",
            "Second reply rule",
            "route:arrival.reply, secondary, check",
        ),
    )
    .unwrap();
    let idx3 = build_reply_index_v2(&ctx1);
    assert!(!Arc::ptr_eq(&idx1, &idx3), "new arrival.reply file must invalidate cached reply index");
    let mut host = CallFactHost::with_live_readers(Arc::new(make_ctx(&dir, None, Event::Stop)));
    let after = host.read("stop.reply_data", &Value::Null).expect("stop.reply_data invalidated");
    assert_eq!(after["entries"].as_array().map(Vec::len), Some(2));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn settle_record_parses_shell_once_and_skips_eager_rtext_dumps() {
    let dir = scratch("settle-record-work");
    let mut settings = BTreeMap::new();
    settings.insert("record.loop_rearm_verbs".into(), json!(["chat wait"]));
    settings.insert("record.dirty_probe_s".into(), json!(3600.0));
    let env = crate::settle::record::Env {
        global_dir: &dir,
        state_root: &dir,
        settings: &settings,
        home: Some("/mock/user"),
    };

    // Case 1: Bash command containing BOTH "commit" and "fleet" with a large JSON tool_response
    // and rc == 0 (non-minting). Before cure:
    // - `git_commit`, `coordination_write`, `workingset::note`, and `rearm_only` called
    //   `shell::read` 4 separate times on the exact same command string!
    // - `rtext` eagerly ran `pyjson::dumps_spaced` on the full JSON tool_response even though
    //   `rc == 0`, not minted, not failed, and `tool_response` has no bg keys!
    let big_stdout = "line of output\n".repeat(4000);
    let mut bash_payload = Map::new();
    bash_payload.insert("session_id".into(), json!("sess-rec-1"));
    bash_payload.insert("tool_name".into(), json!("Bash"));
    bash_payload.insert("hook_event_name".into(), json!("PostToolUse"));
    bash_payload.insert(
        "tool_input".into(),
        json!({ "command": "fleet chat read --last 5 && git log -n 1 --grep commit" }),
    );
    bash_payload.insert(
        "tool_response".into(),
        json!({ "exitCode": 0, "stdout": big_stdout }),
    );

    let _ = crate::settle::record::test_take_counts();
    crate::settle::record::record(&env, &bash_payload, 1_700_000_000.0, None).unwrap();
    let (bash_shell_reads, bash_rtext_dumps) = crate::settle::record::test_take_counts();

    // Case 2: Passive Read tool with a huge JSON tool_response.
    // Before cure: `rtext` unconditionally ran `pyjson::dumps_spaced` on the full response
    // even though `PASSIVE.contains(&"Read")` skips `stuck` and `workingset` never reads `rtext` for Read!
    let mut read_payload = Map::new();
    read_payload.insert("session_id".into(), json!("sess-rec-1"));
    read_payload.insert("tool_name".into(), json!("Read"));
    read_payload.insert("hook_event_name".into(), json!("PostToolUse"));
    read_payload.insert("tool_input".into(), json!({ "file_path": "/work/src/lib.rs" }));
    read_payload.insert(
        "tool_response".into(),
        json!({ "file": { "content": "pub fn f() {}\n".repeat(4000) } }),
    );
    crate::settle::record::record(&env, &read_payload, 1_700_000_001.0, None).unwrap();
    let (read_shell_reads, read_rtext_dumps) = crate::settle::record::test_take_counts();

    eprintln!(
        "SETTLE_RECORD_WORK bash=(shell_reads={bash_shell_reads}, rtext_dumps={bash_rtext_dumps}) read=(shell_reads={read_shell_reads}, rtext_dumps={read_rtext_dumps})"
    );

    assert_eq!(
        bash_shell_reads, 1,
        "PostToolUse:Bash must parse shell command at most ONCE across git_commit/coordination_write/workingset/rearm_only, got {bash_shell_reads}"
    );
    assert_eq!(
        bash_rtext_dumps, 0,
        "PostToolUse:Bash with rc==0 and non-minted/no-bg output must not eagerly JSON-dump tool_response, got {bash_rtext_dumps}"
    );
    assert_eq!(read_shell_reads, 0);
    assert_eq!(
        read_rtext_dumps, 0,
        "PostToolUse:Read must not eagerly JSON-dump tool_response when unused, got {read_rtext_dumps}"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn saiddone_turn_avoids_double_parsing_claude_tool_results_and_prior_agy_turns() {
    let dir = scratch("saiddone-turn-work");

    // Case 1: Claude transcript with 30 tool_result user lines (each ~4 KiB) in the latest turn.
    // Before cure: backward opener scan parsed all 30 tool_result lines (since they have `"type":"user"`)
    // and discarded them, then the forward loop parsed all 30 AGAIN (61+ total `pyjson::loads` calls).
    let claude_path = dir.join("claude.jsonl");
    let mut claude_buf = String::new();
    claude_buf.push_str(r#"{"type":"user","promptId":"p0","message":{"content":"older turn"}}"#);
    claude_buf.push('\n');
    claude_buf.push_str(r#"{"type":"user","promptId":"p1","message":{"content":"run all checks"}}"#);
    claude_buf.push('\n');
    let pad = "a".repeat(3500);
    for i in 0..30 {
        claude_buf.push_str(
            &json!({
                "type": "assistant",
                "message": {
                    "content": [{
                        "type": "tool_use",
                        "id": format!("t{i}"),
                        "name": "Read",
                        "input": { "path": format!("/work/f{i}.rs") }
                    }]
                }
            })
            .to_string(),
        );
        claude_buf.push('\n');
        claude_buf.push_str(
            &json!({
                "type": "user",
                "message": {
                    "content": [{
                        "type": "tool_result",
                        "tool_use_id": format!("t{i}"),
                        "content": format!("ok-{i}-{pad}")
                    }]
                }
            })
            .to_string(),
        );
        claude_buf.push('\n');
    }
    claude_buf.push_str(r#"{"type":"assistant","message":{"content":[{"type":"text","text":"all done"}]}}"#);
    claude_buf.push('\n');
    fs::write(&claude_path, &claude_buf).unwrap();

    let ctx = Arc::new(make_ctx(&dir, None, Event::Stop));
    let mut host = CallFactHost::with_live_readers(Arc::clone(&ctx));
    let _ = crate::facts::saiddone::test_take_pyjson_loads();
    let claude_ans = host
        .read(
            "saiddone.turn",
            &json!({ "path": claude_path.to_string_lossy(), "scan_bytes": 512 * 1024 }),
        )
        .expect("saiddone.turn claude");
    let claude_loads = crate::facts::saiddone::test_take_pyjson_loads();
    assert_eq!(claude_ans["prompt_id"], "p1");
    assert_eq!(claude_ans["parts"].as_array().map(Vec::len), Some(31));
    assert_eq!(claude_ans["results"].as_object().map(Map::len), Some(30));

    // Case 2: Agy transcript with 100 prior-turn records before the newest USER_INPUT.
    // Before cure: `agy_turn` parsed ALL 102 lines before slicing from the newest USER_INPUT.
    let agy_path = dir.join("agy.jsonl");
    let mut agy_buf = String::new();
    for i in 0..100 {
        let kind = if i % 10 == 0 {
            "USER_INPUT"
        } else if i % 3 == 0 {
            "CHECKPOINT"
        } else {
            "PLANNER_RESPONSE"
        };
        agy_buf.push_str(
            &json!({
                "step_index": i,
                "type": kind,
                "content": format!("step-{i}"),
                "tool_calls": []
            })
            .to_string(),
        );
        agy_buf.push('\n');
    }
    agy_buf.push_str(r#"{"step_index":100,"type":"USER_INPUT","content":"<USER_REQUEST>final</USER_REQUEST>"}"#);
    agy_buf.push('\n');
    agy_buf.push_str(r#"{"step_index":101,"type":"PLANNER_RESPONSE","content":"done","tool_calls":[]}"#);
    agy_buf.push('\n');
    fs::write(&agy_path, &agy_buf).unwrap();

    let mut host2 = CallFactHost::with_live_readers(ctx);
    let _ = crate::facts::saiddone::test_take_pyjson_loads();
    let agy_ans = host2
        .read(
            "saiddone.turn",
            &json!({ "path": agy_path.to_string_lossy(), "scan_bytes": 512 * 1024 }),
        )
        .expect("saiddone.turn agy");
    let agy_loads = crate::facts::saiddone::test_take_pyjson_loads();
    assert_eq!(agy_ans["agy"].as_array().map(Vec::len), Some(2));
    assert_eq!(agy_ans["agy"][0]["step_index"], 100);

    eprintln!("SAIDDONE_WORK claude_loads={claude_loads} agy_loads={agy_loads}");

    // 1 opener + 30 tool_result + 31 assistant = 62 lines in turn -> at most 62 parses (no double parse of 30 tool_results!)
    assert!(
        claude_loads <= 62,
        "claude_turn must parse each line at most once (no double-parse of tool_result lines), got {claude_loads}"
    );
    // Agy: 1 is_agy hit + 2 newest-turn rows -> <= 5 parses instead of 103!
    assert!(
        agy_loads <= 5,
        "agy_turn must scan backward to newest USER_INPUT instead of parsing all 100 prior rows, got {agy_loads}"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn file_write_dedups_per_call_ffi_facts_on_multipath_bash_and_edit() {
    use crate::host::Engine;
    use crate::quickjs::{QuickJsConfig, QuickJsEngine, QuickJsLimits};
    use crate::{Call, RuleVerdict, ScriptOutcome};
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct CountingFileWriteHost {
        reads: Arc<AtomicUsize>,
        realpath_reads: Arc<AtomicUsize>,
        stat_reads: Arc<AtomicUsize>,
    }

    impl FactHost for CountingFileWriteHost {
        fn read(&mut self, name: &str, args: &Value) -> Result<Value, String> {
            self.reads.fetch_add(1, Ordering::SeqCst);
            match name {
                "env" if args == "HOME" => Ok(json!("/mock/user")),
                "payload" if args == "tool_input" => Ok(json!({
                    "file_path": "/work/repo/src/a.rs",
                    "old_string": "foo",
                    "new_string": "bar"
                })),
                "shell.parse" => Ok(json!({
                    "commands": [{
                        "program": "touch",
                        "args": [
                            {"text": "/work/repo/src/f1.rs", "dynamic": false, "glob": false},
                            {"text": "/work/repo/src/f2.rs", "dynamic": false, "glob": false},
                            {"text": "/work/repo/src/f3.rs", "dynamic": false, "glob": false},
                            {"text": "/work/repo/src/f4.rs", "dynamic": false, "glob": false},
                            {"text": "/work/repo/src/f5.rs", "dynamic": false, "glob": false},
                            {"text": "/work/repo/src/f6.rs", "dynamic": false, "glob": false}
                        ],
                        "words": [
                            {"text": "touch", "dynamic": false, "glob": false},
                            {"text": "/work/repo/src/f1.rs", "dynamic": false, "glob": false},
                            {"text": "/work/repo/src/f2.rs", "dynamic": false, "glob": false},
                            {"text": "/work/repo/src/f3.rs", "dynamic": false, "glob": false},
                            {"text": "/work/repo/src/f4.rs", "dynamic": false, "glob": false},
                            {"text": "/work/repo/src/f5.rs", "dynamic": false, "glob": false},
                            {"text": "/work/repo/src/f6.rs", "dynamic": false, "glob": false}
                        ],
                        "assigns": {},
                        "redirects": [],
                        "wrapped": [],
                        "cwd": "/work/repo",
                        "cwds": ["/work/repo"],
                        "cwd_unsettled": false,
                        "origin": "top",
                        "host": null,
                        "piped_from": null,
                        "stdin_body": null
                    }],
                    "assigned": [],
                    "bound": {},
                    "scripts": [],
                    "unread": null,
                    "cwd_unsettled": false,
                    "loops": 0
                })),
                "git.calls" => Ok(json!([])),
                "setting" => match args.as_str().unwrap_or("") {
                    "judge.protected_write_paths" => Ok(json!([
                        "judge.json", "gateaudits.json", "gateaudits.d/**", ".judge/**",
                        "scripts/run_judge.py", ".github/workflows/**", "~/.git-hooks/**",
                        "/Users/*/.git-hooks/**", "/home/*/.git-hooks/**", "~/.claude/**",
                        "!~/.claude/CLAUDE.md", "!~/.claude/AGENTS.md", "!~/.claude/**/CLAUDE.md",
                        "!~/.claude/**/AGENTS.md", "!~/.claude/projects/*/memory/**",
                        "!~/.claude/plans/**", "~/.codex/**", ".git/**", "/etc/**"
                    ])),
                    "judge.authorized_write_paths" | "judge.staging_write_overrides" => Ok(json!([])),
                    "judge.rail_profile" => Ok(json!("")),
                    "judge.hub_host_writes" | "judge.node_host_writes" => Ok(json!("refuse")),
                    _ => Ok(Value::Null),
                },
                "path.realpath" => {
                    self.realpath_reads.fetch_add(1, Ordering::SeqCst);
                    Ok(args.clone())
                }
                "path.stat" => {
                    self.stat_reads.fetch_add(1, Ordering::SeqCst);
                    let p = args.get("path").and_then(Value::as_str).unwrap_or("");
                    if matches!(p, "/work/repo/.git" | "/work/repo" | "/work/repo/src") {
                        Ok(json!({ "exists": true, "kind": "dir", "size": 4096 }))
                    } else {
                        Ok(json!({ "exists": false, "kind": "missing", "error": "ENOENT" }))
                    }
                }
                "shared.top" => Ok(Value::Null),
                _ => Err(format!("unexpected fact {name}({args})")),
            }
        }
    }

    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(3)
        .expect("repo root");
    let src = fs::read_to_string(repo_root.join("rules/file_write.ts")).expect("read file_write.ts");
    let engine = QuickJsEngine::new(QuickJsConfig {
        limits: QuickJsLimits {
            wall_us: 10_000_000,
            ..QuickJsLimits::default()
        },
        ..QuickJsConfig::default()
    });
    let compiled = engine.compile("rules/file_write.ts", &src).expect("compile file_write.ts");

    let bash_payload = json!({
        "hook_event_name": "PreToolUse",
        "tool_name": "Bash",
        "cwd": "/work/repo",
        "tool_input": { "command": "touch /work/repo/src/f1.rs /work/repo/src/f2.rs /work/repo/src/f3.rs /work/repo/src/f4.rs /work/repo/src/f5.rs /work/repo/src/f6.rs" }
    });
    let bash_call = Call::decode(Event::PreToolUse, bash_payload.to_string().as_bytes()).unwrap();
    let (reads, rp, st) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let mut host = CountingFileWriteHost {
        reads: Arc::clone(&reads),
        realpath_reads: Arc::clone(&rp),
        stat_reads: Arc::clone(&st),
    };
    let out = engine.run(&compiled, &bash_call, &mut host);
    assert!(matches!(out, ScriptOutcome::Verdict { verdict: RuleVerdict::Abstain, .. }), "unexpected outcome: {out:?}");
    let total_reads = reads.load(Ordering::SeqCst);
    let rp_reads = rp.load(Ordering::SeqCst);
    let st_reads = st.load(Ordering::SeqCst);
    eprintln!("FILE_WRITE_WORK 6-target-bash: total_reads={total_reads} realpath={rp_reads} stat={st_reads}");

    // Before cure: 6 targets * (~13 host-pattern realpaths + target realpaths + repeated stats + settings) = 150+ FFI calls!
    // After cure: per-call memo deduplicates host-pattern realpaths, directory stats, and settings -> <= 40 total FFI calls.
    assert!(
        total_reads <= 40 && rp_reads <= 25 && st_reads <= 12,
        "file_write 6-target Bash made too many duplicate FFI fact calls: total={total_reads} realpath={rp_reads} stat={st_reads}"
    );
}
