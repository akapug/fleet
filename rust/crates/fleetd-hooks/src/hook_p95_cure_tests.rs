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
    use crate::call::Decode as _;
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
                "shared.top" | "seat.home" | "shared.tracked" => Ok(Value::Null),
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

#[cfg(target_os = "linux")]
fn thread_rchar() -> u64 {
    fleetd_infra::proc::thread_read_bytes().expect("read /proc/thread-self/io rchar")
}

#[cfg(target_os = "linux")]
#[test]
fn hook_policy_pretool_repeat_turn_door_bounded_rchar() {
    use crate::duty::{HooksDuty, HooksDutyConfig};
    use fleetd_infra::duty::{Call as DutyCall, Duty, Roster};
    use std::io::Write as _;
    use std::time::Instant;

    struct NoRoster;
    impl Roster for NoRoster {
        fn known(&self, _name: &str) -> Option<bool> {
            None
        }
    }

    let root = scratch("hookpolicy-turndoor-rchar");
    let rules_dir = root.join("rules");
    fs::create_dir_all(&rules_dir).unwrap();
    let sid = "sess-td-rchar-1";
    let tpath = root.join(format!("{sid}.jsonl"));

    // Build a ~600 KiB clean Claude transcript with promptId "pid-td-1" near the start.
    let mut f = File::create(&tpath).unwrap();
    let prompt_row = json!({
        "type": "user",
        "sessionId": sid,
        "promptId": "pid-td-1",
        "uuid": "uuid-prompt-1",
        "turnOrigin": "human",
        "promptSource": "typed",
        "message": { "role": "user", "content": "just a normal coding question" }
    });
    writeln!(f, "{prompt_row}").unwrap();
    let filler = "x".repeat(4000);
    for i in 0..140 {
        let row = json!({
            "type": "assistant",
            "sessionId": sid,
            "uuid": format!("u-init-{i}"),
            "content": filler
        });
        writeln!(f, "{row}").unwrap();
    }
    f.flush().unwrap();

    let mut chain = crate::rulewall::chain(&root);
    fs::write(
        rules_dir.join("noop.ts"),
        "export const descriptor = { id: \"noop\", events: [\"PreToolUse\"], phase: \"judge\", cost: \"cheap\", facts: [], effects: [] };\nexport function judge(_call: any, _host: any) { return { kind: \"abstain\" }; }\n",
    )
    .unwrap();
    chain.rules_dir = Some(rules_dir);
    chain.rungs = vec!["noop".into()];
    let duty = HooksDuty::with_config(chain, HooksDutyConfig::default()).expect("open HooksDuty");

    let make_req = |tool_id: &str| -> Map<String, Value> {
        let mut req = Map::new();
        req.insert("event".into(), json!("PreToolUse"));
        req.insert("env".into(), json!({"FLEET_CHAT_NAME": "seat-td"}));
        req.insert(
            "payload".into(),
            json!({
                "hook_event_name": "PreToolUse",
                "session_id": sid,
                "prompt_id": "pid-td-1",
                "transcript_path": tpath.to_string_lossy(),
                "tool_name": "Bash",
                "tool_use_id": tool_id,
                "tool_input": { "command": "echo hi" },
                "cwd": root.to_string_lossy(),
            }),
        );
        req
    };

    // Cold call #1 warms the prompt lookup for pid-td-1.
    let req0 = make_req("tool-0");
    let call0 = DutyCall {
        op: "hook.policy",
        request: &req0,
        caller: None,
        roster: &NoRoster,
        deadline: Instant::now() + Duration::from_secs(10),
    };
    let ans0 = duty.call(&call0).expect("warm PreToolUse");
    assert!(ans0.get("action").is_some());

    // Now simulate 4 subsequent guarded PreToolUse calls in the SAME turn, each after ~250 KiB
    // of tool output was appended to the transcript (~1 MiB appended total).
    let mut total_rchar = 0u64;
    let big_pad = "y".repeat(25_000);
    for step in 1..=4 {
        {
            let mut af = File::options().append(true).open(&tpath).unwrap();
            for j in 0..10 {
                let row = json!({
                    "type": "tool_result",
                    "sessionId": sid,
                    "uuid": format!("u-app-{step}-{j}"),
                    "output": big_pad
                });
                writeln!(af, "{row}").unwrap();
            }
            af.flush().unwrap();
        }
        let req = make_req(&format!("tool-{step}"));
        let call = DutyCall {
            op: "hook.policy",
            request: &req,
            caller: None,
            roster: &NoRoster,
            deadline: Instant::now() + Duration::from_secs(10),
        };
        let r0 = thread_rchar();
        let ans = duty.call(&call).expect("repeat PreToolUse");
        total_rchar += thread_rchar().saturating_sub(r0);
        assert!(ans.get("action").is_some());
    }

    eprintln!("MEASURE hook_policy_pretool_repeat_turn_door_rchar={total_rchar} B (appended ~1 MiB across 4 calls)");
    assert!(
        total_rchar < 64 * 1024,
        "4 repeat PreToolUse calls in the same turn must verify only the prompt line via PROMPT_MEMO (< 64 KiB rchar), got {total_rchar} B"
    );
    let _ = fs::remove_dir_all(&root);
}

#[cfg(target_os = "linux")]
#[test]
fn hook_policy_agy_preinvocation_checkpoint_bounded_rchar() {
    use crate::duty::{HooksDuty, HooksDutyConfig};
    use fleetd_infra::duty::{Call as DutyCall, Duty, Roster};
    use std::io::Write as _;
    use std::time::Instant;

    struct NoRoster;
    impl Roster for NoRoster {
        fn known(&self, _name: &str) -> Option<bool> {
            None
        }
    }

    let root = scratch("hookpolicy-agy-cp-rchar");
    let rules_dir = root.join("rules");
    fs::create_dir_all(&rules_dir).unwrap();

    // Main AGY transcript > 4 MiB (5 MiB) with a CHECKPOINT near the tail.
    let main_conv = "conv-main-agy-1";
    let main_logs = root.join("brain").join(main_conv).join(".system_generated").join("logs");
    fs::create_dir_all(&main_logs).unwrap();
    let main_tpath = main_logs.join("transcript.jsonl");
    {
        let mut f = File::create(&main_tpath).unwrap();
        let pad = "a".repeat(16_000);
        for i in 0..310 {
            let row = json!({
                "step_index": i,
                "type": "MODEL_OUTPUT",
                "content": pad
            });
            writeln!(f, "{row}").unwrap();
        }
        let cp = json!({
            "step_index": 310,
            "type": "CHECKPOINT",
            "content": "compacted"
        });
        writeln!(f, "{cp}").unwrap();
        let last = json!({
            "step_index": 311,
            "type": "MODEL_OUTPUT",
            "content": "continuing work"
        });
        writeln!(f, "{last}").unwrap();
        f.flush().unwrap();
    }

    // Subagent AGY transcript > 4 MiB (5 MiB) — must NEVER be read by agy_wake_checkpoint_carry.
    let sub_conv = "conv-sub-agy-1";
    let sub_logs = root.join("brain").join(sub_conv).join(".system_generated").join("logs");
    fs::create_dir_all(&sub_logs).unwrap();
    let sub_tpath = sub_logs.join("transcript.jsonl");
    {
        let mut f = File::create(&sub_tpath).unwrap();
        let pad = "b".repeat(16_000);
        for i in 0..310 {
            let row = json!({
                "step_index": i,
                "type": "MODEL_OUTPUT",
                "content": pad
            });
            writeln!(f, "{row}").unwrap();
        }
        f.flush().unwrap();
    }

    // Mark checkpoint agy:310 already consumed so agy_checkpoint_carry does not run owners::capture.
    let pc_dir = root.join(".state").join("powercompact");
    fs::create_dir_all(&pc_dir).unwrap();
    fs::write(
        pc_dir.join(format!("{main_conv}.consumed.json")),
        json!({"seen": ["agy:310"], "last_at": 1000.0}).to_string(),
    )
    .unwrap();

    let mut chain = crate::rulewall::chain(&root);
    chain.rules_dir = None;
    chain.config_state = crate::chains::ConfigState::Configured;
    chain.settings.insert("hooks.agy_wake_pinned".into(), json!(false));
    let duty = HooksDuty::with_config(chain, HooksDutyConfig::default()).expect("open HooksDuty");

    // 1. Subagent agy:PreInvocation must skip checkpoint scan altogether (< 32 KiB, NOT 4 MiB!).
    let mut sub_req = Map::new();
    sub_req.insert("event".into(), json!("agy:PreInvocation"));
    sub_req.insert("env".into(), json!({"FLEET_CHAT_NAME": "seat-agy", "FLEET_POWER_COMPACT": "1"}));
    sub_req.insert(
        "payload".into(),
        json!({
            "conversationId": sub_conv,
            "invocationNum": 1,
            "agent_id": "sub-worker-1",
            "transcriptPath": sub_tpath.to_string_lossy(),
        }),
    );
    let sub_call = DutyCall {
        op: "hook.policy",
        request: &sub_req,
        caller: None,
        roster: &NoRoster,
        deadline: Instant::now() + Duration::from_secs(10),
    };
    let r0 = thread_rchar();
    let sub_ans = duty.call(&sub_call).expect("subagent agy:PreInvocation");
    let sub_rchar = thread_rchar().saturating_sub(r0);
    assert!(sub_ans.get("action").is_some());
    eprintln!("MEASURE agy_subagent_preinvocation_rchar={sub_rchar} B");
    assert!(
        sub_rchar < 32 * 1024,
        "subagent agy:PreInvocation must not scan 4 MiB transcript for carry (< 32 KiB rchar), got {sub_rchar} B"
    );

    // 2. Main opening agy:PreInvocation (invocationNum: 0, unrouted because last row is MODEL_OUTPUT)
    //    with CHECKPOINT in the last 64 KiB: progressive scan must avoid a cold 4 MiB read!
    let mut open_req = Map::new();
    open_req.insert("event".into(), json!("agy:PreInvocation"));
    open_req.insert("env".into(), json!({"FLEET_CHAT_NAME": "seat-agy", "FLEET_POWER_COMPACT": "1"}));
    open_req.insert(
        "payload".into(),
        json!({
            "conversationId": main_conv,
            "invocationNum": 0,
            "transcriptPath": main_tpath.to_string_lossy(),
        }),
    );
    let open_call = DutyCall {
        op: "hook.policy",
        request: &open_req,
        caller: None,
        roster: &NoRoster,
        deadline: Instant::now() + Duration::from_secs(10),
    };
    let r1 = thread_rchar();
    let open_ans = duty.call(&open_call).expect("opening agy:PreInvocation");
    let open_rchar = thread_rchar().saturating_sub(r1);
    assert!(open_ans.get("action").is_some());
    eprintln!("MEASURE agy_opening_preinvocation_rchar={open_rchar} B");
    assert!(
        open_rchar < 256 * 1024,
        "opening agy:PreInvocation with CHECKPOINT in last 64 KiB must not read 4 MiB (< 256 KiB rchar), got {open_rchar} B"
    );

    // 3. Repeat unchanged + small-append agy:PreInvocation calls must stay bounded.
    let mut repeat_rchar = 0u64;
    for inv in 1..=5 {
        if inv > 2 {
            let mut af = File::options().append(true).open(&main_tpath).unwrap();
            let row = json!({
                "step_index": 311 + inv,
                "type": "MODEL_OUTPUT",
                "content": "step output"
            });
            writeln!(af, "{row}").unwrap();
            af.flush().unwrap();
        }
        let mut req = Map::new();
        req.insert("event".into(), json!("agy:PreInvocation"));
        req.insert("env".into(), json!({"FLEET_CHAT_NAME": "seat-agy", "FLEET_POWER_COMPACT": "1"}));
        req.insert(
            "payload".into(),
            json!({
                "conversationId": main_conv,
                "invocationNum": inv,
                "transcriptPath": main_tpath.to_string_lossy(),
            }),
        );
        let call = DutyCall {
            op: "hook.policy",
            request: &req,
            caller: None,
            roster: &NoRoster,
            deadline: Instant::now() + Duration::from_secs(10),
        };
        let rb = thread_rchar();
        let ans = duty.call(&call).expect("repeat agy:PreInvocation");
        repeat_rchar += thread_rchar().saturating_sub(rb);
        assert!(ans.get("action").is_some());
    }
    eprintln!("MEASURE agy_repeat_5_preinvocations_rchar={repeat_rchar} B");
    assert!(
        repeat_rchar < 64 * 1024,
        "5 repeat agy:PreInvocation calls must stay bounded (< 64 KiB rchar), got {repeat_rchar} B"
    );

    // 4. Verify live invalidation: appending a newer CHECKPOINT step is detected immediately!
    {
        let mut af = File::options().append(true).open(&main_tpath).unwrap();
        let new_cp = json!({
            "step_index": 320,
            "type": "CHECKPOINT",
            "content": "compacted again"
        });
        writeln!(af, "{new_cp}").unwrap();
        af.flush().unwrap();
    }
    let mut cp_payload = Map::new();
    cp_payload.insert("transcriptPath".into(), json!(main_tpath.to_string_lossy()));
    let obs = crate::adapters::agy_transcript_checkpoint(&cp_payload);
    assert!(
        matches!(
            obs,
            Some(crate::adapters::AgyTranscriptCheckpoint::Read {
                latest_checkpoint: Some(320),
                latest_step: Some(320),
                truncated: true,
                ..
            })
        ),
        "appended CHECKPOINT 320 must be detected immediately by incremental cache, got {obs:?}"
    );

    let _ = fs::remove_dir_all(&root);
}

#[cfg(target_os = "linux")]
#[test]
fn chatdelivery_discharge_large_room_avoids_offset_zero_thrash() {
    use crate::chatdelivery::{answer, Boundary, BoundaryOutcome, BoundaryPass, ChatBoundary, ChatSeam, RULE};
    use crate::host::{Fault, RuleAnswer, RuleVerdict};
    use fleetd_chat::store::ChatStore;
    use std::io::Write as _;
    use std::os::unix::fs::MetadataExt as _;

    struct TailWindowStub {
        chat_dir: PathBuf,
        global_dir: PathBuf,
        room: String,
    }
    impl ChatBoundary for TailWindowStub {
        fn chat_dir(&self) -> &Path {
            &self.chat_dir
        }
        fn state_root(&self) -> Option<&Path> {
            Some(&self.global_dir)
        }
        fn seen(&self, seat: &str) -> PathBuf {
            self.chat_dir.join(format!("{seat}.seen"))
        }
        fn pass(&self, ask: &crate::chatdelivery::BoundaryAsk<'_>) -> BoundaryPass {
            let store = ChatStore::new(&self.chat_dir, &self.global_dir);
            let cur = fleetd_chat::cursor::checked(&store, &self.room, ask.seat, ask.session, false)
                .0
                .unwrap_or_else(|| json!({"off": 0}));
            let _ = fleetd_chat::delivery::window(&store, &self.room, &cur, None);
            BoundaryPass {
                outcome: BoundaryOutcome::Quiet,
                seen: self.seen(ask.seat),
                moves: Vec::new(),
                quiet_until: None,
            }
        }
        fn spend(&self, _: &[Value]) -> Result<(), String> {
            Ok(())
        }
    }

    let root = scratch("chatdelivery-discharge-thrash");
    let chat_dir = root.join("chat");
    fs::create_dir_all(&chat_dir).unwrap();
    let room = "bus";
    let room_path = chat_dir.join(format!("{room}.jsonl"));
    {
        let mut f = File::create(&room_path).unwrap();
        let pad = "m".repeat(1200);
        for i in 0..1300 {
            let row = json!({
                "id": format!("row{i:05}abcdef12"),
                "ts": "2026-12-20T12:00:00Z",
                "from": "peer",
                "text": format!("msg {i} {pad}")
            });
            writeln!(f, "{row}").unwrap();
        }
        f.flush().unwrap();
    }
    let meta = fs::metadata(&room_path).unwrap();
    let file_size = meta.len();
    assert!(file_size > 1_500_000, "fixture room must exceed 1.5 MiB, got {file_size}");

    // Place both delivery and wake cursors at EOF (settled state right after fleet chat read).
    let store = ChatStore::new(&chat_dir, &root);
    let eof_cur = fleetd_chat::cursor::state(
        meta.dev(),
        meta.ino(),
        file_size,
        Some("row01299abcdef12"),
        None,
        true,
        file_size,
        fleetd_chat::cursor::Anchor::Key("row01299abcdef12"),
    );
    let eof_val = Value::Object(eof_cur);
    let deliv_path = fleetd_chat::cursor::cursor_path(&store, room, "seat-a", Some("sess-1"), false);
    let wake_path = fleetd_chat::cursor::cursor_path(&store, room, "seat-a", Some("sess-1"), true);
    fs::create_dir_all(deliv_path.parent().unwrap()).unwrap();
    fleetd_chat::cursor::write_image(&deliv_path, &eof_val).unwrap();
    fleetd_chat::cursor::write_image(&wake_path, &eof_val).unwrap();

    // Also test 1 row behind EOF (unread tail): discharge must read from delivery_cur, not offset 0.
    let tail_off = file_size;
    {
        let mut f = File::options().append(true).open(&room_path).unwrap();
        let last_row = json!({
            "id": "deadbeef12345678",
            "ts": "2026-12-20T12:00:05Z",
            "from": "peer",
            "text": "final ask"
        });
        writeln!(f, "{last_row}").unwrap();
        f.flush().unwrap();
    }
    assert!(tail_off > 1_500_000);

    let seam = ChatSeam(Arc::new(TailWindowStub {
        chat_dir: chat_dir.clone(),
        global_dir: root.clone(),
        room: room.to_string(),
    }));

    let mut payload = Map::new();
    payload.insert("tool_name".into(), json!("Bash"));
    payload.insert("session_id".into(), json!("sess-1"));
    payload.insert("tool_input".into(), json!({"command": format!("fleet chat read --room {room}")}));
    payload.insert(
        "tool_response".into(),
        json!({"stdout": "[1] cafebabe 2026-12-20 12:00 peer: other row\n", "stderr": ""}),
    );
    let boundary = Boundary {
        seat: Some("seat-a"),
        harness: Some("sess-1"),
        session: Some("sess-1"),
        cwd: None,
        sidechain: false,
        key_file: None,
        rest: Ok(None),
        held: false,
        global_dir: &root,
        now: 1000.0,
        payload: Some(&payload),
        tool_use_id: Some("tu-1"),
        helper_agent: None,
        tasks: None,
    };

    // Warm once.
    let mut ans0 = RuleAnswer {
        id: RULE.into(),
        verdict: RuleVerdict::CannotDecide {
            why: "not_moved:chat-delivery.owed".into(),
            fault: Fault::Rule,
        },
        effects: Vec::new(),
    };
    answer(&seam, &boundary, &mut ans0);

    // 5 repeat PostToolUse calls with fleet chat read output must NOT re-read 512 KiB from offset 0.
    let r0 = thread_rchar();
    for _ in 0..5 {
        let mut ans = RuleAnswer {
            id: RULE.into(),
            verdict: RuleVerdict::CannotDecide {
                why: "not_moved:chat-delivery.owed".into(),
                fault: Fault::Rule,
            },
            effects: Vec::new(),
        };
        answer(&seam, &boundary, &mut ans);
    }
    let delta = thread_rchar().saturating_sub(r0);
    eprintln!("MEASURE chatdelivery_discharge_5_repeat_rchar={delta} B (room_len={file_size} B)");
    assert!(
        delta < 128 * 1024,
        "5 repeat chatdelivery::answer discharge calls on a 1.5 MiB room must not thrash offset-0 512 KiB reads (< 128 KiB rchar), got {delta} B"
    );

    let _ = fs::remove_dir_all(&root);
}

#[cfg(target_os = "linux")]
#[test]
fn editcheck_deliver_skips_findings_read_when_cursor_caught_up() {
    let root = scratch("editcheck-deliver-rchar");
    let sid = "sess-ec-1";
    let sd = crate::settle::session_dir(&root, sid);
    fs::create_dir_all(&sd).unwrap();
    let findings = sd.join("editcheck-findings.jsonl");
    let body = "{\"file\":\"/tmp/a.rs\",\"line\":1,\"msg\":\"err\"}\n".repeat(12_000);
    fs::write(&findings, &body).unwrap();
    fs::write(sd.join("editcheck-delivered"), body.len().to_string()).unwrap();

    let mut payload = Map::new();
    payload.insert("session_id".into(), json!(sid));

    let r0 = thread_rchar();
    for _ in 0..10 {
        let mut notes = Vec::new();
        let mut after = Vec::new();
        crate::editcheck::deliver(&root, &payload, &mut notes, &mut after);
        assert!(notes.is_empty());
        assert!(after.is_empty());
    }
    let delta = thread_rchar().saturating_sub(r0);
    eprintln!("MEASURE editcheck_deliver_10_caught_up_rchar={delta} B (findings_len={} B)", body.len());
    assert!(
        delta < 32 * 1024,
        "10 caught-up editcheck::deliver calls must not re-read findings.jsonl (< 32 KiB rchar), got {delta} B"
    );

    let _ = fs::remove_dir_all(&root);
}
