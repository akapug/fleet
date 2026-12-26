#![cfg(test)]

use super::*;
use std::fs::{create_dir_all, write};

const THINGS: [&str; 14] = ["garden-planner", "recipe-site", "choir-calendar", "bike-workshop", "town-library", "photo-archive", "puppet-theatre", "weather-station",
    "neighbourhood-newsletter", "chess-club", "tide-tables", "model-railway", "allotment-map", "bird-count"];
const KINDS: [&str; 6] = ["claude", "codex", "qwen", "gemini", "devin-second-writer", "opencode"];
const WORK: [&str; 8] = [
    "Show the opening hours on the first page, also on a day the building is closed for a holiday",
    "The search finds a word written without its accent",
    "Move the old pictures to the second disk and read each one back before the first copy goes",
    "A person who signs up twice gets one letter and a plain sentence that says why",
    "Print the weekly list on one sheet",
    "Count the visitors of a day once, also when the counter was started again in the middle of it",
    "The map loads in under two seconds on a slow line",
    "Say in the letter which train still gets there in time when the first one is late",
];
const SAID: [&str; 5] = [
    "The list prints on one sheet now. I read three old weeks against it, and every line stands where it stood; the last page number was wrong before and is right now.",
    "I wait for the copy of the pictures. 41,200 of 58,000 are read back whole, none differs. About forty minutes.",
    "The test on the slow line is red: the map takes 3.4 seconds, of which 2.1 are one picture nobody sees. I take that picture out next.",
    "Done: the search finds a word with and without its accent. Nothing is left on this row.",
    "I need to know which of the two calendars counts. Both say they are the right one, and they differ on eleven days in spring.",
];

fn now() -> f64 { std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64() }
fn stamp(back_s: f64) -> String { fleetd_infra::time::UtcTimestamp::from_unix_parts((now() - back_s) as i64, 0).unwrap().format_utc_seconds() }
pub(super) fn seat(i: usize) -> String { format!("{}-{}", THINGS[i % 14], KINDS[(i / 14 * 3 + i) % 6]) }
fn held(path: &Path) -> String { String::from_utf8(fleetd_infra::fs::read_regular(path).unwrap()).unwrap() }
fn put(path: PathBuf, doc: &Value) { create_dir_all(path.parent().unwrap()).unwrap(); write(path, doc.to_string()).unwrap(); }
fn lines(path: PathBuf, rows: impl IntoIterator<Item = Value>) { create_dir_all(path.parent().unwrap()).unwrap(); write(path, rows.into_iter().map(|r| format!("{r}\n")).collect::<String>()).unwrap(); }

/// 25 agents, 60 open tasks, 12 accounts, 8 open questions, 90 lanes, 14 projects, 18 rooms and an hour's turns.
pub(super) fn plant(root: &Path) {
    let (t, global) = (now(), root.join("_global"));
    let state = global.join(".state");
    let states = ["Working", "Working", "Listening", "Working", "Asleep", "Paused", "Unattended", "Working", "Crashed", "Parked", "Listening", "Cut off", "Asleep"];
    let (mut places, mut boot) = (Map::new(), Vec::new());
    for i in 0..25 {
        let (s, project, family) = (seat(i), THINGS[i % 14], KINDS[(i / 14 * 3 + i) % 6]);
        let (run, home) = ((i * 5 % 7) as u64, root.join("homes").join(&s));
        let dot = |color: &str, detail: &str| json!({"color": color, "detail": detail});
        let turns = (0..14).flat_map(|n| {
            let at = stamp(60.0 * (15 - n) as f64 + i as f64 * 300.0);
            [json!({"type": "user", "timestamp": at, "origin": {"kind": "human"}, "message": {"role": "user", "content": WORK[(n + i) % 8]}}),
             json!({"type": "assistant", "timestamp": at, "message": {"role": "assistant", "stop_reason": "end_turn", "content": [{"type": "text", "text": SAID[(n + i) % 5].repeat(if n % 4 == 3 { 5 } else { 1 })}]}})]
        });
        lines(home.join(format!("projects/-srv-x/sess-{s}.jsonl")), turns);
        put(root.join(format!("seats/{s}.json")), &json!({"seat": s, "state": states[i % 13], "project": project, "family": family, "harness": "claude-code", "model": format!("{family}-large-4-2026"),
            "session": format!("sess-{s}"), "config_home": home, "directory": format!("/srv/{project}"), "updated": t - i as f64 * 700.0, "last_turn_age": 40 + i * i * 90, "running": run, "cap": 8,
            "traits": {"hooks": if i % 5 == 0 { dot("red", "settings.json is missing in its home, so no hook of it runs") } else { dot("green", "read") }, "rules": dot("green", "read"), "waiter": dot(if i % 3 == 0 { "yellow" } else { "green" }, "no waiter runs")}}));
        let row = json!({"seat": s, "live": states[i % 13], "running": run, "cap": 8, "cap_source": "subagent_cap.family of the settings", "available": 8 - run, "family": family, "registered_family": family, "memo_age_s": 40,
            "effective_cap": 8, "effective_cap_evidence": {"pool_id": family}, "free_places": {"running": run, "free": 8 - run, "tasks": i % 6, "start": i % 4, "idle": i % 4 > 0 && run < 8, "held": null}});
        places.entry(project).or_insert_with(|| json!({"seats": []}))["seats"].as_array_mut().unwrap().push(row);
        put(state.join(format!("seat-mood/{s}.json")), &json!({"seat": s, "word": "focused", "rating": 2 + i % 4, "at": t - 600.0}));
        boot.push(json!({"action": "resumed", "seat": s, "why": "its session was open when the computer went down, and it answered after it was started again"}));
    }
    put(root.join("board.json"), &json!({"at": t, "projects": places, "pools": {"rooms": []}, "modes": []}));
    put(state.join("seat-wake.json"), &json!({"boot": boot, "done_at": stamp(90_000.0)}));

    // On You: a card, seven more questions, twelve answered, fourteen things he asked for.
    waiting(root);
    let card = |i: usize, open: bool| json!({"id": format!("card{i}"), "ts": stamp(9_000.0 * i as f64), "kind": "decision", "title": format!("{}: which of the two do we keep?", WORK[i % 8]),
        "context": "Both work today. The first is older and three pages lean on it; the second is shorter, and nobody has used it for longer than a week. Nothing breaks while this waits.",
        "options": [{"key": "a", "label": "Keep the older one", "consequence": "Nothing changes for anybody. The short one is thrown away.", "recommended": true}, {"key": "b", "label": "Keep the shorter one", "consequence": "The three pages move over. About a day of work.", "recommended": false},
            {"key": "c", "label": "Keep both until spring", "consequence": "Each change is made twice until then.", "recommended": false}],
        "asker": seat(i), "refs": [], "source": "cli", "status": if open { "open" } else { "answered" }, "comments": [], "rev": 1, "revisions": [], "owner_pushed_ts": stamp(9_000.0 * i as f64),
        "delivered_ref": if open || i < 6 { Value::Null } else { json!("chat:made-up") },
        "verdict": if open { Value::Null } else { json!({"by": "sam", "choice": "a", "label": "Keep the older one", "comment": "Yes, and say so on the page.", "ts": stamp(8_000.0 * i as f64), "rev": 1}) },
        "last_updated": stamp(8_000.0 * i as f64), "rev_ts": stamp(9_000.0 * i as f64)});
    let cards = held(&global.join("owner-decisions.jsonl"));
    write(global.join("owner-decisions.jsonl"), cards + &(1..16).map(|i| format!("{}\n", card(i, i < 4))).collect::<String>()).unwrap();
    let mut tasks: Vec<Value> = serde_json::from_str(&held(&root.join("tasks.json"))).unwrap();
    tasks.extend((0..57).map(|i| json!({"id": format!("task/{}", 14_100 + i), "state": (["open", "active", "in_progress", "open"])[i % 4], "status": "open", "owner": seat(i % 25), "title": WORK[i % 8], "about": THINGS[i % 14], "project": THINGS[i % 14],
        "priority": format!("P{}", i % 4), "labels": if i % 4 == 0 { json!(["owner-ask"]) } else { json!([]) }, "due": t + (i as f64 - 8.0) * 40_000.0, "created": t - 90_000.0 * i as f64, "touched": t - 5_000.0 * i as f64, "last_updated": t - 5_000.0 * i as f64,
        "next": "Read the numbers of last week again, then write the change and show it on the page."})));
    put(root.join("tasks.json"), &json!(tasks));
    lines(global.join("follow.jsonl"), tasks);

    // 14 projects, 90 lanes in their folders, half of them held; the landings of each.
    let (mut projects, mut claims) = (Map::new(), Map::new());
    for (p, name) in THINGS.iter().enumerate() {
        let repo = root.join("repos").join(name);
        for l in (0..90).filter(|l| l % 14 == p) {
            let lane = format!("{}-{:04}", WORK[l % 8].split(' ').take(5).collect::<Vec<_>>().join("-").to_lowercase().replace(',', ""), 1_100 + l);
            create_dir_all(repo.join(".git/worktrees").join(&lane)).unwrap();
            let room = root.join("repos").join(format!("{name}-wt")).join(&lane);
            create_dir_all(&room).unwrap();
            write(room.join(".git"), "gitdir: made up\n").unwrap();
            if l % 2 == 0 { claims.insert(format!("worktree:{name}:{lane}"), json!({"holder": seat(l % 25), "exp_wall": t + 9_000.0, "repo": repo.join(".git")})); }
        }
        projects.insert((*name).into(), json!({"name": name, "path": repo, "kind": "git", "status": "active", "last_seen": t - 9_000.0 * p as f64, "active_days": 20, "sessions": {"claude": 40, "codex": 12}, "cwds": [repo], "home": if p % 5 == 0 { json!(root.join("old").join(name)) } else { Value::Null }}));
        let sha = |i: usize| format!("{:040x}", (p * 1_000 + i + 1) as u128 * 0x1234_5678_9abc_def1);
        put(state.join(format!("trunk-lands/{name}.json")), &json!({"v": 1, "ref": "origin/main", "root": repo, "tip": sha(0), "limits": [300, 30, 30],
            "lands": (0..30).map(|i| json!({"sha": sha(i), "at": (t - 2_000.0 * (i * 3 + p) as f64) as i64, "subject": format!("fix({name}): {}", WORK[(i + p) % 8]), "merge": false, "body_ids": [format!("task/{}", 14_100 + i)], "commits": [], "commits_cut": false})).collect::<Vec<_>>()}));
    }
    put(global.join("registry.json"), &json!({"version": 1, "projects": projects, "generated_ts": stamp(60.0)}));
    let hex = |c: char| c.to_string().repeat(40);
    lines(global.join("land/garden-planner.jsonl"), (0..5).flat_map(|i| {
        let (id, at) = (format!("lane/the-old-lists-go-{i}"), ((t - 3_000.0 * i as f64) * 1000.0) as u64);
        let merge = format!("{:040x}", 0xabc_0000u64 + i);
        [json!({"seq": i * 2 + 1, "at_ms": at, "event": {"asked": {"id": id, "project": "garden-planner", "author": seat(i as usize), "author_family": "claude", "tip": hex('b'), "base": hex('c'), "asked_at_ms": at}}}),
         json!({"seq": i * 2 + 2, "at_ms": at, "event": {"landed": {"change": id, "author": seat(i as usize), "place": {"commit": merge, "tree": hex('d'), "parent": hex('c')},
            "touched": {"paths": ["lists/old_lists.sql", "lists/reader.py", "lists/letters_to_members.py"], "parts": [], "dangers": [(["deletes", "money", "login", "guard"])[i as usize % 4]]}, "chosen": [], "asked_at_ms": at, "waited": [], "unread": true}}})]
    }));
    put(root.join("chat/.claims.json"), &Value::Object(claims));

    // Twelve accounts in five families, their pools, and what was declared.
    let account = |i: usize| format!("{}-{}", ["anna", "piano-lessons", "kitchen-table", "summer-house"][i % 4], ["one", "two", "three"][i / 4]);
    let vendor = |i: usize| ["anthropic", "codex", "devin", "opencode", "gemini"][i % 5];
    put(global.join("accounts.json"), &json!({"version": 1, "accounts": (0..12).map(|i| (account(i), json!({"vendor": vendor(i), "plan": "max, twenty times", "price_month": "200", "good_for": "long work that reads much and writes little",
        "not_for": "short questions, which the small plan answers at a tenth of the price", "reach": "claude and the proxy", "notes": "Paid from the shared card until spring; then ask again.", "count": 1, "billing": "month", "updated_at": stamp(500_000.0)}))).collect::<Map<_, _>>()}));
    put(state.join("even-pace.json"), &json!({"ts": t - 40.0, "pools": (0..5).map(|v| {
        let of: Vec<usize> = (0..12).filter(|i| i % 5 == v).collect();
        json!({"name": format!("{} week", vendor(v)), "family": vendor(v), "scope": if v < 3 { "shared" } else { "own" }, "state": (["ON PACE", "AHEAD", "SPENT", "BEHIND", "UNKNOWN"])[v], "remaining_pct": 71.0 - 17.0 * v as f64, "capacity_pct": 100.0 * of.len() as f64, "actual_pct_per_h": 0.7, "ts": t - 40.0,
            "accounts": of.len(), "draw": of.iter().map(|i| json!({"label": account(*i), "remaining_pct": 60.0, "reset_at": t + 200_000.0})).collect::<Vec<_>>(),
            "account_details": of.iter().map(|i| json!({"label": account(*i), "weekly_used_pct": 40.0, "remaining_pct": 60.0, "reset_at": t + 200_000.0})).collect::<Vec<_>>(),
            "member_labels": of.iter().map(|i| (format!("m-{i}"), json!(account(*i)))).collect::<Map<_, _>>()})
    }).collect::<Vec<_>>()}));
    put(state.join("burn-declarations.json"), &json!({"families": (0..5).map(|v| (vendor(v).to_owned(), json!({"colour": (["green", "yellow", "red"])[v % 3], "declared_at": t - 9_000.0, "until": t + 90_000.0, "why": "It fills again on Thursday; use it for the long work first and leave a fifth for the weekend."}))).collect::<Map<_, _>>()}));

    // Machines, days, experts, skills, whispers.
    let boxes: Vec<Value> = (0..7).map(|i| json!({"host": format!("box-{}", ["attic", "cellar", "kitchen", "shed", "porch", "loft", "study"][i]), "state": if i == 5 { "DOWN" } else { "UP" }, "budget_cores": 12, "online_cpus": 16, "free": {"cores": 2.0 + i as f64},
        "running": {"jobs": 5, "claimed_cores": 10.0, "busy_cores": 6.5}, "probe": {"load": 14.0, "stale_s": 4.0}, "holds": [{"holder": seat(i), "reason": "the long copy of the pictures runs here until it is read back", "source": "maint", "cores": 4, "expires_at": t + 3_600.0}]})).collect();
    let fab = root.join("fab");
    write(&fab, format!("#!/bin/sh\ncat <<'EOF'\n{}\nEOF\n", json!({"now": t, "nodes": boxes, "placement": {"queued": 14}, "queued": (0..14).map(|i| json!({"job": format!("job_{i:024x}"), "project": THINGS[i], "kind": "TEST", "cores": 4, "age_s": 60 * i, "seat": seat(i)})).collect::<Vec<_>>()}))).unwrap();
    std::fs::set_permissions(&fab, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    put(root.parent().unwrap().join(".cache/fleet/vitals.json"), &json!({"schema": 1, "generated": stamp(30.0), "nodes": boxes.iter().map(|b| json!({"host": b["host"], "load": "3.1", "threads": 16, "ram_gb": 64, "ram_free": "25.3G", "gpu": "none",
        "disks": (0..5).map(|d| json!({"mount": (["/", "/home", "/pictures", "/copies", "/work"])[d], "fstype": "ext4", "used_pct": format!("{}%", 40 + d * 12), "excluded": false, "note": ""})).collect::<Vec<_>>()})).collect::<Vec<_>>()}));
    lines(state.join("burndown/days.jsonl"), (0..60).map(|d| json!({"at": t - 86_400.0 * (60 - d) as f64, "day": stamp(86_400.0 * (60 - d) as f64)[..10], "total": {"open": 160 - d, "opened": 12, "closed": 13, "net": -1}, "projects": {"garden-planner": {"open": 40, "opened": 3, "closed": 3}}})));
    put(global.join("session-experts.json"), &Value::Object((0..24).map(|i| (format!("{i:08x}-0000-4000-8000-000000000000"), json!({"domain": format!("{} pages and their printed lists", THINGS[i % 14]), "topic": THINGS[i % 14], "registered": stamp(400_000.0), "last_refreshed": stamp(9_000.0 * i as f64), "harness": "claude-code", "seat": seat(i), "note": ""}))).collect()));
    for i in 0..40 {
        let dir = global.join(format!("skills-hub/{}-{i}", THINGS[i % 14]));
        create_dir_all(&dir).unwrap();
        write(dir.join("SKILL.md"), format!("---\nname: {}-{i}\ndescription: Use it when {}\n---\n", THINGS[i % 14], WORK[i % 8])).unwrap();
    }
    put(root.join("whispers.json"), &Value::Object((0..12).map(|i| (seat(i), json!((0..12).map(|n| json!({"t": t - 200.0 * (n * 12 + i) as f64, "seat": seat(i), "turn": n, "session": "s1", "arrival": "prompt", "fired": ["prior:read-the-old-list-first", "premise:one-sheet-is-enough", "prior:say-what-you-measured"]})).collect::<Vec<_>>()))).collect()));
    let trace: Vec<Value> = (0..25).map(|i| json!({"ph": "M", "name": "process_name", "pid": i, "tid": 0, "args": {"name": seat(i)}}))
        .chain((0..200).map(|i| json!({"ph": "X", "cat": (["tool", "hook"])[i % 2], "name": WORK[i % 8], "pid": i % 25, "tid": 1, "ts": ((t - 15.0 * i as f64) * 1e6) as i64, "dur": 900_000}))).collect();
    put(root.join("trace.json"), &json!({"traceEvents": trace, "otherData": {"from": stamp(3_600.0), "until": stamp(0.0), "events": {"tool": 100, "hook": 100}, "edges": {}, "notes": []}}));
}

/// The rooms, over what [`estate_over`] wrote: 16 rooms of 40 rows, each agent's private lane, and one lane of 60.
pub(super) fn talk(s: &Served) {
    let mut settings = json!({"chat.owner_names": ["sam"], "console.window_ttl_s": 2_592_000, "console.owner_devices": ["sam@example.invalid/phone"], "console.worker_devices": ["build/worker"],
        "stack.fab.capacity_argv": [s.root.join("fab"), "capacity", "--json"], "repeat.enabled": true});
    for (i, key) in ["land.meter.fix_due_h", "console.lands_shown", "subagent_cap.default", "inject.prompt_budget", "stack.fab_timeout_s"].iter().enumerate() { settings[*key] = json!(10 + i); }
    put(s.root.join("_global/settings.json"), &settings);
    put(s.root.join("chat/.roster.json"), &Value::Object((0..25).map(|i| (seat(i), json!({"last_seen": now() - 60.0 * i as f64}))).collect()));
    let row = |id: usize, from: &str, text: &str, back: f64| json!({"id": format!("b{id:011x}"), "from": from, "text": text, "ts": stamp(back)});
    let rows = |room: &str, n: usize, of: &dyn Fn(usize) -> (String, String)| lines(s.root.join("chat").join(format!("{room}.jsonl")), (0..n).map(|i| {
        let (from, text) = of(i);
        let mut said = row(i + room.len() * 1_000, &from, &text, 400.0 * (n - i) as f64);
        if room.starts_with("dm/") { said["dm"] = if from == "sam" { json!("its agent") } else { json!("sam") }; }
        said
    }));
    for (r, name) in THINGS.iter().enumerate().chain([(14, &"alpha"), (15, &"beta")]) {
        rows(name, 40, &|i| (seat((i * 3 + r) % 25), if i == 38 { format!("@sam {}", SAID[4]) } else { SAID[(i + r) % 5].to_owned() }));
    }
    for i in 0..25 {
        let lane = fleetd_chat::store::dm_room(&seat(i));
        rows(&format!("dm/{}", lane.trim_start_matches("dm-")), if i == 0 { 60 } else { 6 }, &|n| if n % 3 == 0 { ("sam".into(), WORK[(n + i) % 8].to_owned()) } else { (seat(i), vec![SAID[(n + i) % 5]; 1 + n % 3].join(" ")) });
    }
}

/// What the console asks the front, answered from the planted files.
pub(super) fn op(root: PathBuf) -> crate::live::LocalOp {
    Arc::new(move |op: &str, asked: Map<String, Value>| {
        let read = |name: &str| Ok::<String, String>(held(&root.join(name)));
        let words = asked.get("words").map(ToString::to_string).unwrap_or_default();
        match op {
            "task.list" => Ok(json!({"stdout": read("tasks.json")?, "stderr": "", "exit": 0})),
            "store.command" => Ok(json!({"stdout": read("whispers.json")?, "stderr": "", "rc": 0})),
            _ if words.contains("trace") => Ok(json!({"rc": 0, "notes": [], "lines": [read("trace.json")?]})),
            _ if words.contains("board") => Ok(json!({"rc": 0, "notes": [], "lines": [read("board.json")?]})),
            _ => Err(format!("{op} is not in the made-up estate")),
        }
    })
}

/// Every address the menu and its tabs reach, one record of each kind, and each of the owner's forms open.
pub(super) fn pages(p: &mut Page, s: &Served) -> Vec<String> {
    let (one, lane) = (seat(0), fleetd_chat::store::dm_room(&seat(0)));
    let mut all: Vec<String> = crate::PAGES.iter().map(|page| page.path.to_owned()).chain(["/activity".to_owned()]).collect();
    let mut at = 0;
    while at < all.len() {
        p.open(&s.url(&all[at]));
        let near = p.js("[...document.querySelectorAll('nav a[href],.tabs a[href]')].map(a => new URL(a.href)).filter(u => u.origin === location.origin && (!u.search || /^[?]tab=[a-z]+$/.test(u.search))).filter(u => !/^[/](chat|seats|sensors)[/]./.test(u.pathname)).map(u => u.pathname + u.search)");
        for path in near.as_array().unwrap().iter().filter_map(Value::as_str) { if !all.iter().any(|a| a == path) { all.push(path.to_owned()); } }
        at += 1;
        assert!(all.len() < 200, "the menu does not end: {all:?}");
    }
    all.extend([format!("/seats?seat={one}"), format!("/chat/{lane}"), "/chat/garden-planner".into(), "/work?task=task%2F14100".into(), "/lanes?project=garden-planner".into(),
        "/capacity?tab=accounts&account=anna-one".into(), "/capacity?tab=accounts&account=".into(), format!("/capacity?tab=seats&cap={one}"), format!("/seats?seat={one}&cap={one}"), format!("/seats?seat={one}&action=rest"),
        "/models?model=claude-large-4-2026".into(), "/settings?setting=repeat.enabled".into(), "/settings?q=console".into(), "/capacity?tab=accounts&declare=1".into(), "/actuators?dial=1".into(), "/projects?project=garden-planner".into()]);
    all
}

/// One page against the pass line: at 390 px at most 5,000 high, else 2,900; nothing wider than the window, no column cut, no
/// text under 12 px, and on a phone nothing meant to be pressed under 32 px high or under something else.
pub(super) const MEASURE: &str = r#"(() => {
  const phone = innerWidth < 760, out = {high: document.documentElement.scrollHeight, wide: document.documentElement.scrollWidth - innerWidth};
  const said = e => (e.textContent.trim() || e.getAttribute('aria-label') || e.name || e.className || e.tagName).replace(/\s+/g, ' ').slice(0, 34);
  const seen = [...document.querySelectorAll('body *')].filter(e => e.checkVisibility({visibilityProperty: true, opacityProperty: true}));
  const kinds = list => { const n = {}; for (const [k, v] of list) (n[k] ??= []).push(v); return Object.entries(n).map(([k, v]) => k + ' x' + v.length + ': ' + [...new Set(v)].slice(0, 3).join(' | ')); };
  const where = e => { const c = e.closest('[class]'); return e.tagName.toLowerCase() + (c ? '.' + String(c.className.baseVal ?? c.className).trim().split(/\s+/).join('.') : ''); };
  out.small = kinds(seen.filter(e => [...e.childNodes].some(n => n.nodeType === 3 && n.data.trim()) && parseFloat(getComputedStyle(e).fontSize) < 12).map(e => [where(e), said(e)]));
  out.cut = kinds(seen.filter(e => { const o = getComputedStyle(e).overflowX; return e.closest('main') && e.clientWidth && e.scrollWidth > e.clientWidth + 2 && (/auto|scroll/.test(o) || (/hidden|clip/.test(o) && e.querySelector('td'))) && !/^(TEXTAREA|INPUT|SELECT|PRE|svg)$/.test(e.tagName); }).map(e => [where(e), said(e) + ' ' + e.scrollWidth + '>' + e.clientWidth]));
  if (!phone) return out;
  // The whole heading of a fold takes the press, not its arrow alone.
  const press = seen.map(e => e.matches('.tf') ? e.parentElement : e).filter(e => e.querySelector(':scope>.tf') || e.matches('button,summary,select,input:not([type=hidden]):not([type=checkbox]):not([type=radio]),textarea,a[href]') && !(e.tagName === 'A' && getComputedStyle(e).display === 'inline'));
  out.low = kinds(press.filter(e => { const r = e.getBoundingClientRect(); return r.width > 1 && r.height > 1 && r.height < 31.5; }).map(e => [where(e), said(e) + ' ' + Math.round(e.getBoundingClientRect().height)]));
  const from = scrollY, under = [];
  for (const e of press) {
    e.scrollIntoView({block: 'center'});
    const r = e.getBoundingClientRect(); if (r.width < 2 || r.height < 2) continue;
    const top = document.elementFromPoint(Math.min(innerWidth - 1, Math.max(0, r.x + r.width / 2)), r.y + Math.min(r.height / 2, 20));
    if (top && top !== e && !e.contains(top) && !top.contains(e)) under.push([where(e), said(e) + ' under ' + where(top)]);
  }
  scrollTo(0, from);
  out.under = kinds(under);
  out.top = Math.round([...document.querySelectorAll('main h1,main h2,main table,main .card,main article,main p')].find(e => e.checkVisibility())?.getBoundingClientRect().top ?? -1);
  return out;
})()"#;

/// Each page at each width: a line of what is wrong with it, and the whole page as a picture.
pub(super) fn walk(p: &mut Page, s: &Served, out: &Path, widths: &[u32], tag: &str) {
    p.size(960, 900);
    p.open(&s.url("/"));
    let (all, only) = (pages(p, s), std::env::var("CONSOLE_PICTURES_PAGES").ok());
    let mut bad = std::collections::BTreeSet::new();
    let asked: Vec<&String> = all.iter().filter(|a| only.as_deref().is_none_or(|o| o.split(',').any(|o| o == a.as_str()))).collect();
    for path in &asked {
        for &w in widths {
            let tall = if w < 760 { 844 } else { 900 };
            p.size(w, tall);
            p.open(&s.url(path));
            p.as_wide_as_arial();
            p.js("new Promise(drawn => setTimeout(() => requestAnimationFrame(() => drawn(1)), 250))");
            let m = p.js(MEASURE);
            let high = m["high"].as_i64().unwrap();
            let fail = high > if w < 760 { 5_000 } else { 2_900 } || m["wide"].as_i64().unwrap() > 0 || ["small", "cut", "low", "under"].iter().any(|k| m[k].as_array().is_some_and(|a| !a.is_empty()));
            if fail { bad.insert((*path).clone()); }
            println!("PAGE {} {w} {path} {m}", if fail { "FAIL" } else { "pass" });
            let name = path.trim_matches('/').replace(['/', '?', '=', '&', '%'], "-");
            let shot = p.call("Page.captureScreenshot", json!({"format": "png", "captureBeyondViewport": true, "clip": {"x": 0, "y": 0, "width": w, "height": high.min(7_000), "scale": 1}}));
            std::fs::write(out.join(format!("signed-{}-{w}{tag}.png", if name.is_empty() { "home" } else { &name })), fleetd_infra::crypto::base64_decode(shot["data"].as_str().unwrap()).unwrap()).unwrap();
        }
    }
    println!("WALK {} pages, {} fail: {bad:?}", asked.len(), bad.len());
}
