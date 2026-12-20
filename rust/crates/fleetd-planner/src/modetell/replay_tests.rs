//! Other families' rows land between the restarts, as they do live. The day's ledger moved antigravity MIDDLE <->
//! SIP seven times at 68-86% left (the fixture's header lists them), and `fleet creds`, judging with no ledger,
//! restamped its own `since` at every call.

use super::*;
use crate::board::Sources;
use crate::capacity::Inputs;

const FIXTURE: &str = include_str!("capacity-replay-1217.jsonl");
/// The next day's antigravity readings, with the lane census the resident measured beside them.
const FIXTURE_1218: &str = include_str!("capacity-replay-1218.jsonl");
/// One team account's readings, near its refill and far from it, as the modes ledger and the publisher recorded them.
const FIXTURE_WASTE: &str = include_str!("capacity-replay-refill-waste.jsonl");
/// Claude's, Codex's and Devin's pool readings as the modes ledger recorded them, with the lane census beside each.
const FIXTURE_FAMILIES: &str = include_str!("capacity-replay-families.jsonl");
/// The resident's pass grid (`lane_plan.pass_s`).
const PASS_S: f64 = 600.0;
const START: f64 = 1_797_494_400.0;
const START_1218: f64 = 1_797_552_000.0;
const SEAT: &str = "seat-n";

struct Sample {
    at: f64,
    account: String,
    left: f64,
}

/// A fixture's header and its meter samples.
fn fixture_of(text: &str) -> (Value, BTreeMap<String, f64>, Vec<Sample>) {
    let mut lines = text.lines().map(|l| serde_json::from_str::<Value>(l).expect("fixture row"));
    let head = lines.next().expect("header");
    let resets = head["resets"].as_object().expect("resets").iter().map(|(k, v)| (k.clone(), v.as_f64().unwrap())).collect();
    let samples = lines.filter(|r| r["account"].is_string())
        .map(|r| Sample { at: r["at"].as_f64().unwrap(), account: r["account"].as_str().unwrap().to_owned(),
                          left: r["left"].as_f64().unwrap() }).collect();
    (head, resets, samples)
}

fn fixture() -> (BTreeMap<String, f64>, Vec<Sample>) {
    let (_, resets, samples) = fixture_of(FIXTURE);
    (resets, samples)
}

/// The same day's Codex budget readings: each one's members as (member key, weekly percent used, weekly reset).
/// One codex reading: when, and each member's (key, weekly used %, weekly reset).
type CodexRow = (f64, Vec<(String, f64, f64)>);

fn codex_readings() -> Vec<CodexRow> {
    FIXTURE.lines().map(|l| serde_json::from_str::<Value>(l).expect("fixture row")).filter(|r| r["family"] == "codex")
        .map(|r| (r["at"].as_f64().unwrap(), r["accounts"].as_array().unwrap().iter()
            .map(|a| (a[0].as_str().unwrap().to_owned(), a[1].as_f64().unwrap(), a[2].as_f64().unwrap())).collect()))
        .collect()
}

fn put(root: &Path, rel: &str, doc: &Value) {
    let path = root.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, doc.to_string()).unwrap();
}

fn scratch(tag: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!("g5replay-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    std::fs::canonicalize(root).unwrap()
}

/// The live settings that shape this family's judgement, one working main seat on the ambient login.
fn estate(root: &Path) {
    put(root, crate::settings::OVERRIDES, &json!({
        "capacity.provider_families": ["gemini-agy=antigravity", "codex=codex", "anthropic=claude"],
        "autoswitch.agy_accounts": ["acct1=", "acct2=HOME=/h/agy-homes/acct2"],
        "capacity.pool_accounts": ["gemini models pool=acct1"],
        "capacity.promised_resets": ["antigravity:gemini models:weekly=1@2026-12-19T22:32:00Z"],
        "pace.main_burst": [format!("{SEAT}=burst:until=20261220T0000Z")],
        "subagent_cap.by_family": [format!("{SEAT}=10")],
        "subagent_cap.default": 1,
        "stopguard.slots_memo_s": 1800,
        "planner.usage_record": root.join(".cache/fleet/usage-reader.json").display().to_string(),
    }));
    put(root, &format!("seats/{SEAT}.json"), &json!({"v": 2, "seat": SEAT, "family": "gemini-agy", "project": "project-n",
                                                    "provider": "antigravity", "agent_cmd": "agy --model m"}));
    put(root, "chat/.roster.json", &json!({SEAT: {}}));
}

/// What the meter and the pane host had written by `now`: each login's samples so far, its last one as its row, and the
/// seat's slots memo counting `running` child lanes.
fn readings(root: &Path, now: f64, resets: &BTreeMap<String, f64>, samples: &[Sample], running: i64) {
    let seen: Vec<&Sample> = samples.iter().filter(|x| x.at <= now).collect();
    let mut rows = Vec::new();
    let mut history = serde_json::Map::new();
    for (name, reset) in resets {
        let mine: Vec<&&Sample> = seen.iter().filter(|x| x.account == *name).collect();
        let Some(last) = mine.last() else { continue };
        history.insert(name.clone(), json!(mine.iter().map(|x| json!([x.at, x.left])).collect::<Vec<_>>()));
        rows.push(json!({"name": name, "account_id": format!("orca-{name}"), "ambient": name == "acct1", "group": "Gemini Models",
                         "remaining": last.left, "resets_at": reset, "read_at": last.at, "why": null}));
    }
    put(root, ".state/agy-usage.json", &json!({"v": 1, "at": now, "bucket": "gemini-weekly", "source": "orca",
                                              "accounts": rows, "history": history}));
    // The pane host's pool of the ambient login, as it publishes it (its own day-long burn beside the meter's).
    let a1: Vec<&&Sample> = seen.iter().filter(|x| x.account == "acct1").collect();
    let (first, last) = (a1.first().unwrap(), a1.last().unwrap());
    let burn = if last.at > first.at { 100.0 * (first.left - last.left) * 3600.0 / (last.at - first.at) } else { 0.0 };
    let reset = resets["acct1"];
    put(root, ".state/even-pace.json", &json!({"ts": now, "fresh_until": now + 3600.0, "pools": [{
        "name": "gemini models pool", "family": "antigravity", "quota_group": "gemini models", "scope": "shared", "state": "AHEAD",
        "quota_known": true, "remaining_pct": 100.0 * last.left, "capacity_pct": 100.0, "actual_pct_per_h": burn, "ts": now,
        "next_reset_at": reset, "reset_walk": {"known": true, "dry_at": null, "through": reset,
                                               "break_even_pct_per_h": 100.0 * last.left * 3600.0 / (reset - now)}}]}));
    put(root, &format!(".state/stopguard-slots-{SEAT}.json"), &json!({"v": 1, "at": now, "seat": SEAT, "family": "gemini-agy",
        "project": "project-n", "free": 1, "running": running, "effective": running + 1}));
}

/// Another family's edges, about as many bytes as an hour of the live ledger's other rows.
fn other_rows(path: &Path, now: f64) {
    for i in 0..48 {
        let row = json!({"family": format!("other{}", i % 6), "mode": "MIDDLE", "since": now, "at": now, "pad": "x".repeat(1500)});
        append(path, &row).unwrap();
    }
}

#[derive(Debug)]
struct Seen {
    at: f64,
    mode: String,
    lanes: Option<i64>,
    since: f64,
    was: Option<String>,
    edge: bool,
    held: bool,
    creds: Option<(String, f64)>,
    /// The window's own lane count, before the step (the target the stated lanes walk toward).
    window: Option<i64>,
    row: Value,
}

fn replay(tag: &str) -> Vec<Seen> {
    let (resets, samples) = fixture();
    let last = samples.last().unwrap().at;
    replay_with(tag, "antigravity", START, last, &|root, now| readings(root, now, &resets, &samples, 0))
}

fn replay_with(tag: &str, family: &str, start: f64, last: f64, write: &dyn Fn(&Path, f64)) -> Vec<Seen> {
    let root = scratch(tag);
    estate(&root);
    let (mut prev, mut unread): (Option<BTreeMap<String, Value>>, BTreeMap<String, f64>) = (None, BTreeMap::new());
    let mut out = Vec::new();
    let mut now = start;
    let mut n = 0;
    while now <= last {
        write(&root, now);
        let inputs = Inputs::load(&root, now);
        let s = inputs.settings.clone().expect("settings");
        let path = s.path(&root, "planner.modes_ledger");
        // A restart every hour: the held rows are dropped and read back from the ledger, after the other families' rows.
        if n > 0 && n % 6 == 0 {
            other_rows(&path, now);
            prev = None;
        }
        let room = Room::load(&root, &inputs.settings, now);
        let held = prev.get_or_insert_with(|| room.prev.clone().expect("the ledger reads"));
        let modes = reading::judge(&inputs, &room, Ok(&*held), &mut unread, &s, now);
        let mut notes = Vec::new();
        let rows = record(&path, modes, held, &mut notes);
        assert!(notes.is_empty(), "{notes:?}");
        let sources = Sources::default();
        let call = crate::Verb { state_root: &root, caller: crate::Caller::default(), stdin: None, now, sources: &sources, deadline: None };
        let creds: Value = serde_json::from_str(&crate::creds::serve(&call, &["--json".into()]).lines[0]).expect("creds json");
        let said = &creds["family_modes"][family];
        let (m, edge, was) = rows.into_iter().find(|r| r.0.family == family).unwrap_or_else(|| panic!("no {family} row"));
        if n == 0 { eprintln!("line: {}", m.line()); }
        out.push(Seen { at: now, mode: m.mode.clone(), lanes: m.lanes, since: m.since, was, edge, held: m.held,
                        creds: said["mode"].as_str().map(|w| (w.to_owned(), said["since"].as_f64().unwrap_or_default())),
                        window: m.window_lanes, row: m.to_json() });
        now += PASS_S;
        n += 1;
    }
    let _ = std::fs::remove_dir_all(&root);
    out
}

fn hm(t: f64) -> String {
    crate::clock::utc_stamp(t).get(11..16).unwrap_or_default().to_owned()
}

#[test]
fn the_1217_readings_replay_without_flapping_or_restamping() {
    let seen = replay("1217");
    let s = Settings::empty();
    let dwell = s.number("capacity.mode_min_dwell_s").unwrap_or_default();
    assert!(dwell > 0.0, "the dwell is a shipped default");
    for x in &seen {
        eprintln!("{} {:<7} lanes {:?} since {} {}{}{} creds {:?} | {}", hm(x.at), x.mode, x.lanes, hm(x.since),
                  if x.edge { "EDGE " } else { "" }, x.was.as_deref().map_or(String::new(), |w| format!("from {w} ")),
                  if x.held { "held " } else { "" }, x.creds.as_ref().map(|(m, t)| format!("{m} since {}", hm(*t))),
                  x.row["why"].as_str().unwrap_or_default());
    }
    let moves: Vec<&Seen> = seen.iter().skip(1).filter(|x| x.edge && x.was.is_some()).collect();
    eprintln!("moves: {:?}", moves.iter().map(|x| format!("{} {}->{}", hm(x.at), x.was.as_deref().unwrap_or("?"), x.mode)).collect::<Vec<_>>());
    // A restart reloads the family's last row: its since stands, and nothing is announced again.
    let restamped: Vec<String> = seen.iter().skip(1).filter(|x| x.edge && x.was.is_none() && x.since == x.at).map(|x| hm(x.at)).collect();
    assert!(restamped.is_empty(), "the since restarted at {restamped:?}");
    // fleet creds reads the planner's row: the same mode, since the same instant.
    let differ: Vec<String> = seen.iter().filter(|x| x.creds.as_ref() != Some(&(x.mode.clone(), x.since)))
        .map(|x| format!("{} planner {} since {} creds {:?}", hm(x.at), x.mode, hm(x.since), x.creds)).collect();
    assert!(differ.is_empty(), "fleet creds disagrees with the planner: {differ:?}");
    // Both logins are members, and the soonest dated refill is acct2's.
    let last = &seen.last().unwrap().row;
    assert_eq!(last["members"], json!(["acct1", "acct2"]), "{last}");
    assert_eq!(last["main_pace"][0]["refill"]["who"], "acct2", "{last}");
    // At most one step per dwell: the morning's fast burn (2.5-4%/h over two hours, dry a day before acct2's refill) is
    // one move to SIP, the afternoon's ~1.1%/h one move back; the swings between are held, never moved on.
    for w in moves.windows(2) {
        assert!(w[1].at - w[0].at >= dwell, "moved twice inside the dwell: {} and {}", hm(w[0].at), hm(w[1].at));
    }
    assert!(moves.len() <= 2, "the reading moved the mode {} times: {:?}", moves.len(),
            moves.iter().map(|x| format!("{} {}", hm(x.at), x.mode)).collect::<Vec<_>>());
    // Lanes move in steps of at most capacity.lane_step_max, never to no number while the mode reads.
    let step = s.number("capacity.lane_step_max").unwrap_or_default() as i64;
    for w in seen.windows(2) {
        if let (Some(a), Some(b)) = (w[0].lanes, w[1].lanes) {
            assert!((a - b).abs() <= step, "lanes {a} -> {b} at {}", hm(w[1].at));
        }
    }
    assert!(seen.iter().skip(1).all(|x| x.lanes.is_some()), "a lane count went missing mid-day");
    // The live promise names the quota group ("gemini models"), not a member: it is acct2, whose refill falls 40 minutes
    // before its date, and the walk holds that refill already: 0 more, said so, never unmatched and never +100.
    assert!(last["promised_notes"].as_array().unwrap().iter().any(|n| n.as_str().is_some_and(|n| n.contains("for gemini models (its member acct2")
        && n.contains("in the dated walk already, counted 0 more"))), "{last}");
    assert_eq!(last["promised_pct"].as_f64(), Some(0.0), "{last}");
    assert!(!last["events"].as_array().unwrap().iter().any(|e| e["kind"] == "promise"), "{last}");
    // The other end: acct2 refills first, at 0% left, so the walk strands nothing there.
    assert_eq!((last["waste"]["who"].as_str(), last["waste"]["pct"].as_f64()), (Some("acct2"), Some(0.0)), "{last}");
}

/// The Codex pool as the publisher would print it from one budget reading: every read member's week summed, the pool's
/// pace the drop since the reading before, its dated walk to the members' resets.
fn codex_pool(root: &Path, now: f64, all: &[CodexRow]) {
    let seen: Vec<&CodexRow> = all.iter().filter(|r| r.0 <= now).collect();
    let Some(cur) = seen.last() else { return };
    let left = |r: &CodexRow| r.1.iter().map(|a| 100.0 - a.1).sum::<f64>();
    let burn = seen.iter().rev().nth(4).filter(|p| cur.0 > p.0).map_or(0.0, |p| ((left(p) - left(cur)) * 3600.0 / (cur.0 - p.0)).max(0.0));
    let room = left(cur);
    let through = cur.1.iter().map(|a| a.2).fold(now, f64::max);
    let dry = (burn > 0.0).then(|| now + room * 3600.0 / burn).filter(|d| *d < through);
    let mut pools = std::fs::read(root.join(".state/even-pace.json")).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        .unwrap_or_else(|| json!({"pools": []}));
    pools["ts"] = json!(now);
    pools["fresh_until"] = json!(now + 3600.0);
    let list = pools["pools"].as_array_mut().unwrap();
    list.retain(|p| p["family"] != "codex");
    list.push(json!({"name": "codex pool", "family": "codex", "scope": "shared", "state": "AHEAD", "quota_known": true,
        "remaining_pct": room, "capacity_pct": 100.0 * cur.1.len() as f64, "actual_pct_per_h": burn, "ts": cur.0,
        "members": cur.1.iter().map(|a| a.0.clone()).collect::<Vec<_>>(),
        "next_reset_at": cur.1.iter().map(|a| a.2).fold(f64::INFINITY, f64::min),
        "reset_walk": {"known": true, "dry_at": dry, "through": through, "break_even_pct_per_h": room * 3600.0 / (through - now)}}));
    put(root, ".state/even-pace.json", &pools);
    put(root, ".state/stopguard-slots-seat-c.json", &json!({"v": 1, "at": now, "seat": "seat-c", "family": "codex",
        "project": "project-c", "free": 1, "running": 1, "effective": 2}));
    put(root, "seats/seat-c.json", &json!({"v": 2, "seat": "seat-c", "family": "codex", "project": "project-c", "provider": "codex"}));
    put(root, "chat/.roster.json", &json!({SEAT: {}, "seat-c": {}}));
}

#[test]
fn the_1217_codex_readings_replay_with_no_flap_and_no_restamp() {
    let all = codex_readings();
    let last = all.last().unwrap().0;
    let seen = replay_with("codex", "codex", START, last, &|root, now| codex_pool(root, now, &all));
    let dwell = Settings::empty().number("capacity.mode_min_dwell_s").unwrap_or_default();
    for x in &seen {
        eprintln!("{} {:<7} lanes {:?} since {} {}{}{} creds {:?} | {}", hm(x.at), x.mode, x.lanes, hm(x.since),
                  if x.edge { "EDGE " } else { "" }, x.was.as_deref().map_or(String::new(), |w| format!("from {w} ")),
                  if x.held { "held " } else { "" }, x.creds.as_ref().map(|(m, t)| format!("{m} since {}", hm(*t))),
                  x.row["why"].as_str().unwrap_or_default());
    }
    let moves: Vec<&Seen> = seen.iter().skip(1).filter(|x| x.edge && x.was.is_some()).collect();
    for w in moves.windows(2) {
        assert!(w[1].at - w[0].at >= dwell, "moved twice inside the dwell: {} and {}", hm(w[0].at), hm(w[1].at));
    }
    let restamped: Vec<String> = seen.iter().skip(1).filter(|x| x.edge && x.was.is_none() && x.since == x.at).map(|x| hm(x.at)).collect();
    assert!(restamped.is_empty(), "the since restarted at {restamped:?}");
    let differ: Vec<String> = seen.iter().filter(|x| x.creds.as_ref() != Some(&(x.mode.clone(), x.since)))
        .map(|x| format!("{} planner {} creds {:?}", hm(x.at), x.mode, x.creds)).collect();
    assert!(differ.is_empty(), "fleet creds disagrees with the planner: {differ:?}");
}

/// The lane census at `now`: the last count the resident measured at or before it (0 before the first).
fn running_at(head: &Value, now: f64) -> i64 {
    head["running"].as_array().expect("running").iter().rfind(|r| r[0].as_f64().unwrap() <= now)
        .map_or(0, |r| r[1].as_i64().unwrap())
}

#[test]
fn the_1218_readings_step_the_lanes_on_a_steady_drain() {
    // The resident moved antigravity's lanes 16 times, 12 of them as a "lane_jump" that skipped the step because the
    // room had drained more than capacity.mode.min_hold_escape_pct since the last MODE edge (3 -> 1 -> 3 -> 1 within
    // the hour).
    let (head, resets, samples) = fixture_of(FIXTURE_1218);
    let last = samples.last().unwrap().at;
    let seen = replay_with("1218", "antigravity", START_1218, last,
                           &|root, now| readings(root, now, &resets, &samples, running_at(&head, now)));
    let s = Settings::empty();
    let (step, dwell) = (s.number("capacity.lane_step_max").unwrap_or_default() as i64, s.number("capacity.mode_min_dwell_s").unwrap_or_default());
    assert!(step > 0 && dwell > 0.0, "the step and dwell are shipped defaults");
    for x in &seen {
        eprintln!("{} {:<7} lanes {:?} window {:?} running {} {}| {}", hm(x.at), x.mode, x.lanes, x.window,
                  running_at(&head, x.at), if x.edge { "EDGE " } else { "" }, x.row["lanes_why"].as_str().unwrap_or_default());
    }
    assert!(seen.len() > 100, "the replay ran {} passes", seen.len());
    // The census did move the target: a replay whose target never moved proves nothing about the step.
    let targets: BTreeSet<i64> = seen.iter().filter_map(|x| x.window).collect();
    assert!(targets.len() > 2, "the window target never moved: {targets:?}");
    // No refill fell in the day, so no pass may skip the step.
    let jumps: Vec<String> = seen.iter().flat_map(|x| x.row["events"].as_array().unwrap().iter()
        .filter(|e| e["kind"] == "lane_jump").map(|e| format!("{} {}", hm(x.at), e["why"].as_str().unwrap_or_default())).collect::<Vec<_>>())
        .collect();
    assert!(jumps.is_empty(), "a drain skipped the lane step: {jumps:?}");
    // At most one step per pass, and one move per dwell.
    let mut moved: Option<f64> = None;
    for w in seen.windows(2) {
        let (Some(a), Some(b)) = (w[0].lanes, w[1].lanes) else { continue };
        assert!((a - b).abs() <= step, "lanes {a} -> {b} at {}", hm(w[1].at));
        if a != b {
            if let Some(t) = moved {
                assert!(w[1].at - t >= dwell, "lanes moved at {} and again at {} ({a} -> {b}), inside the dwell", hm(t), hm(w[1].at));
            }
            moved = Some(w[1].at);
        }
    }
    // A mode that paces (not a wall, an empty pool or a reserve) always names a lane: never no number and never 0.
    let none: Vec<String> = seen.iter().skip(1).filter(|x| !modes::LOUD.contains(&x.mode.as_str()) && x.mode != "UNKNOWN" && x.lanes.unwrap_or(0) < 1)
        .map(|x| format!("{} {} {:?}", hm(x.at), x.mode, x.lanes)).collect();
    assert!(none.is_empty(), "a pacing mode named no lane: {none:?}");
}

/// One family's readings in the families fixture: the header (what the resident recorded of each family's lanes over the
/// span, the pool words, the live settings the replay lays), the pool's family word, and the readings in order.
fn family_readings(family: &str) -> (Value, String, Vec<Value>) {
    let mut lines = FIXTURE_FAMILIES.lines().map(|l| serde_json::from_str::<Value>(l).expect("fixture row"));
    let head = lines.next().expect("header");
    let word = head["families"][family].as_str().expect("the family's pool word").to_owned();
    (head, word, lines.filter(|r| r["family"] == family).collect())
}

/// The family's pool as the publisher printed it at `now`: the last recorded reading at or before it, walked to its reset
/// at the pace the resident judged on that row (else the room's own break-even), and one working seat of the family whose
/// slots memo counts the census recorded beside it. The header's live settings ride the estate's overrides.
fn ledger_pool(root: &Path, now: f64, family: &str, word: &str, head: &Value, rows: &[Value]) {
    if now <= rows[0]["at"].as_f64().unwrap() {
        let path = root.join(crate::settings::OVERRIDES);
        let mut doc: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        for (k, v) in head["settings"].as_object().into_iter().flatten() {
            doc[k] = v.clone();
        }
        put(root, crate::settings::OVERRIDES, &doc);
    }
    let r = rows.iter().rfind(|r| r["at"].as_f64().unwrap() <= now).unwrap_or(&rows[0]);
    let (left, reset) = (r["left"].as_f64(), r["reset"].as_f64());
    let even = r["pace"].as_f64().or_else(|| left.zip(reset).filter(|(_, t)| *t > now).map(|(l, t)| l * 3600.0 / (t - now)));
    let mut pool = json!({"name": format!("{family} pool"), "family": word, "scope": "shared", "state": "AHEAD",
        "quota_known": left.is_some(), "remaining_pct": left, "capacity_pct": r["capacity"], "actual_pct_per_h": r["burn"],
        "ts": r["read_at"].as_f64().unwrap_or(now), "next_reset_at": reset,
        "reset_walk": {"known": reset.is_some(), "dry_at": r["dry"], "through": reset, "break_even_pct_per_h": even}});
    if r["meter"] == "free" {
        pool["meter"] = json!(modes::FREE_METER);
        pool["meter_models"] = json!(["swe-2-flash"]);
    }
    put(root, ".state/even-pace.json", &json!({"ts": now, "fresh_until": now + 3600.0, "pools": [pool]}));
    let (seat, project) = (format!("seat-{family}"), format!("project-{family}"));
    let running = r["running"].as_i64().unwrap_or(0);
    put(root, &format!(".state/stopguard-slots-{seat}.json"), &json!({"v": 1, "at": now, "seat": seat, "family": family,
        "project": project, "free": 1, "running": running, "effective": running + 1}));
    put(root, &format!("seats/{seat}.json"), &json!({"v": 2, "seat": seat, "family": family, "project": project, "provider": family}));
    put(root, "chat/.roster.json", &json!({SEAT: {}, seat: {}}));
}

/// `family`'s recorded readings replayed on the resident's grid, held to the step: the lanes move at most
/// capacity.lane_step_max per pass and once per capacity.mode_min_dwell_s, except a `lane_jump`, which moves past the step
/// only on the data gap it names (the room rose since the last row: a refill, a reset). -> (the passes, the most the lanes
/// moved in one pass, each jump).
fn family_replay(family: &str) -> (Vec<Seen>, i64, Vec<String>) {
    let (head, word, rows) = family_readings(family);
    let observed = &head["observed"][family];
    let (start, last) = (rows[0]["at"].as_f64().unwrap(), rows.last().unwrap()["at"].as_f64().unwrap());
    let seen = replay_with(&format!("fam-{family}"), family, start, last, &|root, now| ledger_pool(root, now, family, &word, &head, &rows));
    let s = Settings::empty();
    let (step, dwell) = (s.number("capacity.lane_step_max").unwrap_or_default() as i64, s.number("capacity.mode_min_dwell_s").unwrap_or_default());
    assert!(step > 0 && dwell > 0.0, "the step and dwell are shipped defaults");
    for x in &seen {
        eprintln!("{} {:<7} lanes {:?} window {:?} {}| {}", hm(x.at), x.mode, x.lanes, x.window, if x.edge { "EDGE " } else { "" },
                  x.row["lanes_why"].as_str().unwrap_or_default());
    }
    assert!(seen.len() > 30, "the replay ran {} passes", seen.len());
    let (mut most, mut jumps, mut moved): (i64, Vec<String>, Option<f64>) = (0, Vec::new(), None);
    for w in seen.windows(2) {
        let (Some(a), Some(b)) = (w[0].lanes, w[1].lanes) else { continue };
        most = most.max((a - b).abs());
        let jump = w[1].row["events"].as_array().unwrap().iter().find(|e| e["kind"] == "lane_jump").and_then(|e| e["why"].as_str());
        match jump {
            Some(why) => {
                assert!((a - b).abs() > step, "a lane_jump {a} -> {b} at {} that the step covers: {why}", hm(w[1].at));
                assert!(why.contains("since the last row (a refill or a reset)"), "a lane_jump at {} named no data gap: {why}", hm(w[1].at));
                jumps.push(format!("{} {a} -> {b}", hm(w[1].at)));
            }
            None => {
                assert!((a - b).abs() <= step, "lanes {a} -> {b} at {}: past capacity.lane_step_max {step} with no data gap", hm(w[1].at));
                if let Some(t) = moved.filter(|_| a != b) {
                    assert!(w[1].at - t >= dwell, "lanes moved at {} and again at {} ({a} -> {b}), inside the dwell", hm(t), hm(w[1].at));
                }
            }
        }
        if a != b {
            moved = Some(w[1].at);
        }
    }
    eprintln!("{family}: recorded {} lane moves, {} of them lane_jumps, the most {} in a row; replayed the most {most} in a pass, jumps {jumps:?}",
              observed["lane_moves"], observed["lane_jumps"], observed["max_step"]);
    (seen, most, jumps)
}

#[test]
fn the_claude_readings_step_the_lanes() {
    let (seen, most, jumps) = family_replay("claude");
    let targets: BTreeSet<i64> = seen.iter().filter_map(|x| x.window).collect();
    assert!(targets.len() > 2, "the window target never moved: {targets:?}");
    assert!(jumps.is_empty() && most <= 2, "the drain jumped: {jumps:?}, most {most}");
}

#[test]
fn the_codex_readings_step_the_lanes() {
    let (seen, _, jumps) = family_replay("codex");
    let targets: BTreeSet<i64> = seen.iter().filter_map(|x| x.window).collect();
    assert!(targets.len() > 1, "the window target never moved: {targets:?}");
    eprintln!("codex jumps, each on its named data gap: {jumps:?}");
}

#[test]
fn the_devin_refill_moves_the_lanes_once_and_says_why() {
    // Leaving the wall on that refill is the one move past the step the replay allows, named and paged; every pass
    // that paces states a lane.
    let (seen, _, jumps) = family_replay("devin");
    assert_eq!(jumps.len(), 1, "{jumps:?}");
    let zero: Vec<String> = seen.iter().filter(|x| !modes::LOUD.contains(&x.mode.as_str()) && x.mode != "UNKNOWN" && x.lanes.unwrap_or(0) < 1)
        .map(|x| format!("{} {} {:?}", hm(x.at), x.mode, x.lanes)).collect();
    assert!(zero.is_empty(), "a pacing mode named no lane: {zero:?}");
}

/// One reading of the fixture's team account, by name.
fn team_reading(name: &str) -> Value {
    FIXTURE_WASTE.lines().map(|l| serde_json::from_str::<Value>(l).expect("fixture row")).find(|r| r["name"] == name)
        .unwrap_or_else(|| panic!("no {name} reading"))
}

/// One member of the team pool: its key, the room it has left and its refill.
type Member = (&'static str, f64, f64);

/// The team pool as the publisher records it at `now`: its `members`, its pool reading taken `aged_s` ago, its walk the
/// publisher's own (kernel `forecast`) at `burn`. Its seat works, idle: no child lane running. `extra` settings ride the
/// estate's overrides. The family's last row (the ledger's, from reading `r`) is laid before the first pass.
#[allow(clippy::too_many_arguments)]
fn team_pool(root: &Path, now: f64, r: &Value, members: &[Member], burn: f64, aged_s: f64, extra: &Value, start: f64) {
    let rows: Vec<crate::publisher::kernel::Row> = members.iter().map(|(key, left, reset)| (json!({"key": key, "label": key}),
        crate::publisher::kernel::window(&json!("weekly"), Some(100.0 - left), Some(*reset), None, None))).collect();
    let sizes: BTreeMap<String, f64> = members.iter().map(|m| (m.0.to_owned(), 1.0)).collect();
    let walk = crate::publisher::kernel::forecast(&rows, &sizes, Some(burn), now, 168.0, 0.0, 0.0, None, None, &[], &[]);
    let left: f64 = members.iter().map(|m| m.1).sum();
    let next = members.iter().map(|m| m.2).fold(f64::INFINITY, f64::min);
    put(root, ".state/even-pace.json", &json!({"ts": now, "fresh_until": now + 3600.0, "pools": [{
        "name": "team pool", "family": "anthropic", "scope": "shared", "state": "BEHIND", "quota_known": true,
        "remaining_pct": left, "capacity_pct": 100.0 * members.len() as f64, "actual_pct_per_h": burn, "ts": now - aged_s,
        "next_reset_at": next, "members": members.iter().map(|m| m.0).collect::<Vec<_>>(), "reset_walk": walk}]}));
    put(root, ".state/stopguard-slots-seat-t.json", &json!({"v": 1, "at": now, "seat": "seat-t", "family": "claude",
        "project": "project-t", "free": 1, "running": 0, "effective": 1}));
    put(root, "seats/seat-t.json", &json!({"v": 2, "seat": "seat-t", "family": "claude", "project": "project-t", "provider": "claude"}));
    put(root, "chat/.roster.json", &json!({SEAT: {}, "seat-t": {}}));
    if now == start {
        let path = root.join(crate::settings::OVERRIDES);
        let mut doc: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        for (k, v) in extra.as_object().into_iter().flatten() {
            doc[k] = v.clone();
        }
        put(root, crate::settings::OVERRIDES, &doc);
        let ledger = root.join(".state/capacity-modes.jsonl");
        std::fs::create_dir_all(ledger.parent().unwrap()).unwrap();
        append(&ledger, &json!({"family": "claude", "pool": "team pool", "mode": r["mode"], "since": start - PASS_S, "at": start - PASS_S,
                                "auto": true, "lanes": r["lanes"], "lanes_since": start - PASS_S, "read_pct": left, "hold_room": left,
                                "basis": "measured over 1 working main session", "kinds": []})).unwrap();
    }
}

/// Three hours of passes over one held pool (its seat idle, so neither its room nor its pace moves).
fn team_replay_with(tag: &str, r: &Value, members: &[Member], burn: f64, aged_s: f64, extra: Value) -> Vec<Seen> {
    let start = r["at"].as_f64().unwrap();
    let seen = replay_with(tag, "claude", start, start + 3.0 * crate::publisher::kernel::HOUR,
                           &|root, now| team_pool(root, now, r, members, burn, aged_s, &extra, start));
    for x in &seen {
        eprintln!("{} {:<7} lanes {:?} window {:?} waste {} | {} | {}", hm(x.at), x.mode, x.lanes, x.window, x.row["waste"],
                  x.row["lanes_why"].as_str().unwrap_or_default(), x.row["why"].as_str().unwrap_or_default());
    }
    seen
}

/// The fixture's reading `name` replayed as recorded, its room `left` unless a control moves it.
fn team_replay(tag: &str, name: &str, left: Option<f64>, aged_s: f64, extra: Value) -> Vec<Seen> {
    let r = team_reading(name);
    let left = left.unwrap_or_else(|| r["left"].as_f64().unwrap());
    let member = ("member-t", left, r["reset_at"].as_f64().unwrap());
    team_replay_with(tag, &r, &[member], r["burn"].as_f64().unwrap(), aged_s, extra)
}

/// Whether some pass's count stands past the mode's own window count.
fn lifted(seen: &[Seen]) -> bool {
    seen.iter().any(|x| x.lanes.zip(x.window).is_some_and(|(n, w)| n > w))
}

fn waste_events(seen: &[Seen]) -> Vec<String> {
    seen.iter().flat_map(|x| x.row["events"].as_array().unwrap().iter().filter(|e| e["kind"] == "waste")
        .map(|e| format!("{} {}", hm(x.at), e["why"].as_str().unwrap_or_default())).collect::<Vec<_>>()).collect()
}

#[test]
fn the_room_a_near_refill_would_strand_steps_the_lanes_up() {
    let seen = team_replay("waste-near", "near", None, 0.0, json!({}));
    let s = Settings::empty();
    let (step, dwell) = (s.number("capacity.lane_step_max").unwrap_or_default() as i64, s.number("capacity.mode_min_dwell_s").unwrap_or_default());
    assert!(step > 0 && dwell > 0.0, "the step and dwell are shipped defaults");
    let first = &seen[0].row;
    let waste = first["waste"]["pct"].as_f64().unwrap_or_default();
    let share = s.number("capacity.mode.refill_waste_pct").unwrap_or_default();
    assert!(waste > share, "the reading strands {waste}% at its refill, past capacity.mode.refill_waste_pct {share}: {first}");
    assert!(seen.iter().all(|x| x.mode == "MIDDLE"), "the reading stays MIDDLE: {:?}", seen.iter().map(|x| &x.mode).collect::<Vec<_>>());
    // The tooth: the stranded room moves the lanes up, and says so.
    let top = seen.iter().filter_map(|x| x.lanes).max().unwrap_or_default();
    assert!(top > 1 + step && lifted(&seen), "the stranded room moved no lane past the mode's own count: lanes {:?}, windows {:?}",
            seen.iter().map(|x| x.lanes).collect::<Vec<_>>(), seen.iter().map(|x| x.window).collect::<Vec<_>>());
    assert!(!waste_events(&seen).is_empty(), "no pass said why the lanes rose");
    // Through the bounded step: at most capacity.lane_step_max per dwell, never a jump.
    let mut moved: Option<f64> = None;
    for w in seen.windows(2) {
        let (Some(a), Some(b)) = (w[0].lanes, w[1].lanes) else { continue };
        assert!(b >= a, "lanes fell {a} -> {b} at {} on a reading that only strands room", hm(w[1].at));
        assert!(b - a <= step, "lanes {a} -> {b} at {}: past capacity.lane_step_max {step}", hm(w[1].at));
        if a != b {
            assert!(moved.is_none_or(|t| w[1].at - t >= dwell), "lanes moved inside the dwell at {}", hm(w[1].at));
            moved = Some(w[1].at);
        }
    }
    let jumps: Vec<&Seen> = seen.iter().filter(|x| x.row["events"].as_array().unwrap().iter().any(|e| e["kind"] == "lane_jump")).collect();
    assert!(jumps.is_empty(), "a lane_jump skipped the step");
}

#[test]
fn inside_its_window_the_reserve_no_longer_holds_the_stranded_room_back() {
    // Owner canon (store claude-pool-ration-to-the-reset): near the reset spend every remaining percent.
    let s = Settings::empty();
    let (reserve, share) = (s.number("evenpace.reserve_pct").unwrap_or_default(), s.number("capacity.mode.refill_waste_pct").unwrap_or_default());
    let seen = team_replay("waste-reserve-in", "near", Some(reserve), 0.0, json!({}));
    assert!(seen[0].row["waste"]["pct"].as_f64().unwrap_or_default() > share, "{}", seen[0].row);
    assert!(lifted(&seen) && !waste_events(&seen).is_empty(), "at the reserve inside the window the stranded room moved no lane: {:?}",
            seen.iter().map(|x| (x.lanes, x.window)).collect::<Vec<_>>());
}

#[test]
fn outside_its_window_or_stale_or_behind_a_long_wall_the_stranded_room_moves_nothing() {
    let s = Settings::empty();
    let (reserve, share) = (s.number("evenpace.reserve_pct").unwrap_or_default(), s.number("capacity.mode.refill_waste_pct").unwrap_or_default());
    let max_age = s.number("capacity.mode.refill_waste_max_age_s").unwrap_or_default();
    let short_wall_h = s.number("capacity.mode.short_wall_h").unwrap_or_default();
    // The same reading at the reserve, its refill 11.5h out, past a window drawn at 6h: the reserve stands.
    let reserve_out = team_replay("waste-reserve-out", "near", Some(reserve), 0.0, json!({"capacity.mode.refill_waste_within_h": 6}));
    assert!(reserve_out[0].row["waste"]["pct"].as_f64().unwrap_or_default() > share, "{}", reserve_out[0].row);
    // A stale reading: the same room, read one pass past capacity.mode.refill_waste_max_age_s ago.
    let stale = team_replay("waste-stale", "near", None, max_age + PASS_S, json!({}));
    // Far from its refill.
    let far = team_replay("waste-far", "far", None, 0.0, json!({}));
    assert!(far[0].row["waste"]["pct"].as_f64().unwrap_or_default() > share, "{}", far[0].row);
    // The near member still strands 25 of the pool's 200 points at its refill, and the pool then runs dry about 36h
    // before the second member's refill, far past capacity.mode.short_wall_h: the wall outranks the waste.
    let r = team_reading("near");
    let (start, reset) = (r["at"].as_f64().unwrap(), r["reset_at"].as_f64().unwrap());
    let members = [("member-t", r["left"].as_f64().unwrap(), reset), ("member-w", 2.0, start + 150.0 * crate::publisher::kernel::HOUR)];
    let wall = team_replay_with("waste-wall", &r, &members, 1.0, 0.0, json!({}));
    let first = &wall[0].row;
    assert!(100.0 * first["waste"]["pct"].as_f64().unwrap_or_default() / 200.0 > share, "{first}");
    let dry: Vec<&Seen> = wall.iter().filter(|x| x.row["why"].as_str().is_some_and(|w| w.contains("whole pool dry in"))).collect();
    assert!(!dry.is_empty() && short_wall_h < 36.0, "the long-wall reading never read its wall: {:?}",
            wall.iter().map(|x| x.row["why"].as_str().unwrap_or_default()).collect::<Vec<_>>());
    for (what, seen) in [("at the reserve outside the window", &reserve_out), ("stale", &stale), ("far from its refill", &far),
                         ("behind a long wall", &wall)] {
        let said = waste_events(seen);
        assert!(said.is_empty(), "{what}: the stranded room moved the lanes: {said:?}");
        // The mode's own pace may still move its count; nothing lifts it past that count.
        for w in seen.windows(2) {
            let (Some(a), Some(b)) = (w[0].lanes, w[1].lanes) else { continue };
            assert!(b <= a || w[1].window.is_some_and(|n| b <= n), "{what}: lanes {a} -> {b} at {}, past the mode's own {:?}",
                    hm(w[1].at), w[1].window);
        }
    }
}

/// Lay a single codex pool (either a measured reading or an unread/floor UNKNOWN reading) and one working seat.
fn lay_codex_room(root: &Path, now: f64, pool: Value, extra_settings: Value) {
    let overrides = root.join(crate::settings::OVERRIDES);
    if !overrides.exists() {
        estate(root);
        let mut doc: Value = serde_json::from_slice(&std::fs::read(&overrides).unwrap()).unwrap();
        for (k, v) in extra_settings.as_object().into_iter().flatten() {
            doc[k] = v.clone();
        }
        put(root, crate::settings::OVERRIDES, &doc);
        put(root, "seats/seat-c.json", &json!({"v": 2, "seat": "seat-c", "family": "codex", "project": "project-c", "provider": "codex"}));
        put(root, "chat/.roster.json", &json!({SEAT: {}, "seat-c": {}}));
    }
    put(root, ".state/even-pace.json", &json!({"ts": now, "fresh_until": now + 3600.0, "pools": [pool]}));
    put(root, ".state/stopguard-slots-seat-c.json", &json!({"v": 1, "at": now, "seat": "seat-c", "family": "codex",
        "project": "project-c", "free": 1, "running": 1, "effective": 2}));
}

fn measured_codex_pool(now: f64, left: f64, burn: f64, dry_h: Option<f64>) -> Value {
    let through = now + 48.0 * 3600.0;
    let dry = dry_h.map(|h| now + h * 3600.0);
    json!({"name": "codex pool", "family": "codex", "scope": "shared", "state": if left <= 0.0 { "SPENT" } else { "BEHIND" },
           "quota_known": true, "remaining_pct": left, "capacity_pct": 100.0, "actual_pct_per_h": burn, "ts": now,
           "members": ["acct-a", "acct-b"], "next_reset_at": through,
           "reset_walk": {"known": true, "dry_at": dry, "through": through, "break_even_pct_per_h": (left / 48.0).max(0.1)}})
}

fn missing_codex_pool(now: f64, why: &str) -> Value {
    json!({"name": "codex pool", "family": "codex", "scope": "shared", "state": "UNKNOWN",
           "quota_known": false, "takeability_known": false, "remaining_pct": null, "capacity_pct": 100.0,
           "actual_pct_per_h": null, "ts": now, "why": why, "members": ["acct-a", "acct-b"]})
}

fn floor_codex_pool(now: f64, floor_pct: f64) -> Value {
    json!({"name": "codex pool", "family": "codex", "scope": "shared", "state": "UNKNOWN",
           "quota_known": false, "takeability_known": false, "remaining_pct": null, "capacity_pct": 200.0,
           "ts": now, "why": "quota UNKNOWN; takeability UNKNOWN; current burn UNKNOWN",
           "members": ["acct-a", "acct-b"],
           "fold": {"room": {"pct": floor_pct, "of_pct": 200.0, "unread": ["acct-b"], "lifted": [], "credit_pct": 0.0},
                    "accounts": [{"label": "acct-a", "state": "fresh", "read_at": now - 60.0, "left_pct": floor_pct},
                                 {"label": "acct-b", "state": "unread", "read_at": now - 1200.0, "why": "idle since, last read 20m ago"}],
                    "dry": {"at": now + 20.0 * 3600.0, "break_even_pct_per_h": 1.5, "known": true, "pct_per_h": 3.0,
                            "window": "24h", "through": now + 48.0 * 3600.0, "floor": true},
                    "next_reset": {"at": now + 48.0 * 3600.0}, "pace": [], "ledger": {}}})
}

fn step_codex(root: &Path, now: f64, prev: &mut Option<BTreeMap<String, Value>>, unread: &mut BTreeMap<String, f64>)
              -> (Mode, bool, Option<String>) {
    let inputs = Inputs::load(root, now);
    let s = inputs.settings.clone().expect("settings");
    let path = s.path(root, "planner.modes_ledger");
    let room = Room::load(root, &inputs.settings, now);
    let held = prev.get_or_insert_with(|| room.prev.clone().expect("ledger reads"));
    let judged = reading::judge(&inputs, &room, Ok(&*held), unread, &s, now);
    let mut notes = Vec::new();
    let rows = record(&path, judged, held, &mut notes);
    assert!(notes.is_empty(), "{notes:?}");
    rows.into_iter().find(|r| r.0.family == "codex").expect("codex row")
}

fn last_ledger_row(root: &Path) -> Value {
    let text = std::fs::read_to_string(root.join(".state/capacity-modes.jsonl")).expect("ledger exists");
    serde_json::from_str(text.lines().last().expect("at least one ledger row")).expect("valid json row")
}

fn escape_events(m: &Mode) -> Vec<&str> {
    m.events.iter().filter(|e| e.0 == "escape").map(|e| e.1.as_str()).collect()
}

#[test]
fn measured_76_missing_measured_76_has_no_numeric_escape_across_ledger_reload() {
    let root = scratch("t14077-76-missing-76");
    let t0 = START;
    let (mut prev, mut unread) = (None, BTreeMap::new());

    // 1. Measured 76% in SIP (dry in 19h, before 48h reset).
    lay_codex_room(&root, t0, measured_codex_pool(t0, 76.0, 4.0, Some(19.0)), json!({}));
    let (m0, edge0, _) = step_codex(&root, t0, &mut prev, &mut unread);
    assert_eq!(m0.mode, "SIP", "{m0:?}");
    assert!(edge0);
    assert_eq!(last_ledger_row(&root)["hold_room"], json!(76.0));
    assert_eq!(last_ledger_row(&root)["read_pct"], json!(76.0));

    // 2. Missing reading inside unknown_hold_s (600s) and min_hold_s (1800s): held as SIP, no escape.
    let t1 = t0 + 300.0;
    lay_codex_room(&root, t1, missing_codex_pool(t1, "mixed sizes unproven"), json!({}));
    let (m1, edge1, _) = step_codex(&root, t1, &mut prev, &mut unread);
    assert_eq!(m1.mode, "SIP", "{m1:?}");
    assert!(m1.held, "{m1:?}");
    assert!(!edge1);
    assert!(escape_events(&m1).is_empty(), "held unread must not emit escape: {:?}", m1.events);

    // 3. Past unknown_hold_s (600s elapsed since t1), still inside min_hold_s (900s < 1800s):
    //    moves to UNKNOWN cleanly, NO "76% -> 0%" escape, and writes hold_room: null.
    let t2 = t0 + 900.0;
    lay_codex_room(&root, t2, missing_codex_pool(t2, "mixed sizes unproven"), json!({}));
    let (m2, edge2, was2) = step_codex(&root, t2, &mut prev, &mut unread);
    assert_eq!(m2.mode, "UNKNOWN", "{m2:?}");
    assert!(!m2.held, "{m2:?}");
    assert!(edge2);
    assert_eq!(was2.as_deref(), Some("SIP"));
    assert!(escape_events(&m2).is_empty(), "missing room must never fire numeric escape: {:?}", m2.events);
    let unk_row = last_ledger_row(&root);
    assert_eq!(unk_row["mode"], json!("UNKNOWN"), "{unk_row}");
    assert!(unk_row["read_pct"].is_null(), "UNKNOWN must keep read_pct null: {unk_row}");
    assert!(unk_row["hold_room"].is_null(), "UNKNOWN must not write synthetic 0.0 hold_room: {unk_row}");

    // 4. Reload ledger from disk and recover to measured 76% inside min_hold_s (300s after UNKNOWN edge):
    //    recovers immediately to SIP with NO "0% -> 76%" escape and NO lane_jump.
    prev = None;
    let t3 = t0 + 1200.0;
    lay_codex_room(&root, t3, measured_codex_pool(t3, 76.0, 4.0, Some(19.0)), json!({}));
    let (m3, edge3, was3) = step_codex(&root, t3, &mut prev, &mut unread);
    assert_eq!(m3.mode, "SIP", "{m3:?}");
    assert!(!m3.held, "{m3:?}");
    assert!(edge3);
    assert_eq!(was3.as_deref(), Some("UNKNOWN"));
    assert!(escape_events(&m3).is_empty(), "recovery after UNKNOWN must not fire numeric escape: {:?}", m3.events);
    assert!(!m3.events.iter().any(|e| e.0 == "lane_jump"), "recovery must not fire lane_jump: {:?}", m3.events);
    let rec_row = last_ledger_row(&root);
    assert_eq!(rec_row["hold_room"], json!(76.0), "{rec_row}");
    assert_eq!(rec_row["read_pct"], json!(76.0), "{rec_row}");

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn legacy_synthetic_zero_hold_room_on_unknown_is_rejected_on_reload() {
    let root = scratch("t14077-legacy-unknown");
    let t0 = START;
    lay_codex_room(&root, t0, missing_codex_pool(t0, "mixed sizes unproven"), json!({}));
    let ledger = root.join(".state/capacity-modes.jsonl");
    append(&ledger, &json!({
        "family": "codex", "pool": "codex pool", "mode": "UNKNOWN", "since": t0, "at": t0,
        "auto": true, "lanes": null, "read_pct": null, "hold_room": 0.0, "kinds": ["stale_legacy"]
    })).unwrap();

    // A) Still UNKNOWN past unknown_hold_s with changed kinds (!moved): must NOT carry forward synthetic 0.0 hold_room.
    let (mut prev, mut unread) = (None, BTreeMap::from([("codex".to_owned(), t0 - 1200.0)]));
    let t1 = t0 + 120.0;
    lay_codex_room(&root, t1, missing_codex_pool(t1, "mixed sizes unproven"), json!({}));
    let (m1, edge1, _) = step_codex(&root, t1, &mut prev, &mut unread);
    assert_eq!(m1.mode, "UNKNOWN", "{m1:?}");
    assert!(edge1);
    assert!(last_ledger_row(&root)["hold_room"].is_null(),
            "re-recording UNKNOWN must not carry legacy synthetic 0.0: {}", last_ledger_row(&root));

    // B) Fresh reload directly from a legacy UNKNOWN row with hold_room=0.0, recovering to measured 76% inside min_hold_s.
    let root2 = scratch("t14077-legacy-unknown-recover");
    lay_codex_room(&root2, t0 + 300.0, measured_codex_pool(t0 + 300.0, 76.0, 4.0, Some(19.0)), json!({}));
    append(&root2.join(".state/capacity-modes.jsonl"), &json!({
        "family": "codex", "pool": "codex pool", "mode": "UNKNOWN", "since": t0, "at": t0,
        "auto": true, "lanes": null, "read_pct": null, "hold_room": 0.0, "kinds": []
    })).unwrap();
    let (mut prev2, mut unread2) = (None, BTreeMap::new());
    let (m2, edge2, was2) = step_codex(&root2, t0 + 300.0, &mut prev2, &mut unread2);
    assert_eq!(m2.mode, "SIP", "{m2:?}");
    assert!(!m2.held, "{m2:?}");
    assert!(edge2);
    assert_eq!(was2.as_deref(), Some("UNKNOWN"));
    assert!(escape_events(&m2).is_empty(), "legacy synthetic 0.0 on UNKNOWN must not invent a 0% -> 76% escape: {:?}", m2.events);
    assert_eq!(last_ledger_row(&root2)["hold_room"], json!(76.0));

    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&root2);
}

#[test]
fn unknown_is_timed_by_unread_and_floor_holds_not_min_hold_or_fictional_drain() {
    // A) Room = 8% (<= escape 10%): past unknown_hold_s (600s) inside min_hold_s (1800s), SIP -> UNKNOWN moves on time,
    //    and recovery UNKNOWN -> SIP (8%) moves immediately without waiting min_hold_s.
    let root = scratch("t14077-low-room-timing");
    let t0 = START;
    let (mut prev, mut unread) = (None, BTreeMap::new());
    lay_codex_room(&root, t0, measured_codex_pool(t0, 8.0, 1.0, Some(8.0)), json!({}));
    let (m0, _, _) = step_codex(&root, t0, &mut prev, &mut unread);
    assert_eq!(m0.mode, "SIP", "{m0:?}");

    let t1 = t0 + 300.0;
    lay_codex_room(&root, t1, missing_codex_pool(t1, "mixed sizes unproven"), json!({}));
    let (m1, _, _) = step_codex(&root, t1, &mut prev, &mut unread);
    assert_eq!(m1.mode, "SIP", "{m1:?}");
    assert!(m1.held, "inside unknown_hold_s: {m1:?}");

    let t2 = t0 + 900.0;
    lay_codex_room(&root, t2, missing_codex_pool(t2, "mixed sizes unproven"), json!({}));
    let (m2, _, _) = step_codex(&root, t2, &mut prev, &mut unread);
    assert_eq!(m2.mode, "UNKNOWN", "past unknown_hold_s must not be trapped in min_hold_s: {m2:?}");
    assert!(!m2.held, "{m2:?}");
    assert!(escape_events(&m2).is_empty(), "{:?}", m2.events);
    assert!(last_ledger_row(&root)["hold_room"].is_null());

    prev = None;
    let t3 = t0 + 1200.0;
    lay_codex_room(&root, t3, measured_codex_pool(t3, 8.0, 1.0, Some(8.0)), json!({}));
    let (m3, _, _) = step_codex(&root, t3, &mut prev, &mut unread);
    assert_eq!(m3.mode, "SIP", "recovery from UNKNOWN at 8% must not be trapped in min_hold_s: {m3:?}");
    assert!(!m3.held, "{m3:?}");
    assert!(escape_events(&m3).is_empty(), "{:?}", m3.events);

    // B) Floor hold: SIP (76%) -> partial floor (51%) holds past unknown_hold_s up to floor_hold_s,
    //    then transitions to UNKNOWN cleanly with no fictional 76% -> 0% escape.
    let root_f = scratch("t14077-floor-timing");
    let (mut prev_f, mut unread_f) = (None, BTreeMap::new());
    lay_codex_room(&root_f, t0, measured_codex_pool(t0, 76.0, 4.0, Some(19.0)), json!({}));
    assert_eq!(step_codex(&root_f, t0, &mut prev_f, &mut unread_f).0.mode, "SIP");

    let tf1 = t0 + 300.0;
    lay_codex_room(&root_f, tf1, floor_codex_pool(tf1, 51.0), json!({}));
    let (mf1, _, _) = step_codex(&root_f, tf1, &mut prev_f, &mut unread_f);
    assert_eq!(mf1.mode, "SIP");
    assert!(mf1.held);

    let tf2 = tf1 + 1200.0; // past unknown_hold_s (600s), inside floor_hold_s (3600s)
    lay_codex_room(&root_f, tf2, floor_codex_pool(tf2, 51.0), json!({}));
    let (mf2, _, _) = step_codex(&root_f, tf2, &mut prev_f, &mut unread_f);
    assert_eq!(mf2.mode, "SIP", "floor hold must keep SIP past unknown_hold_s: {mf2:?}");
    assert!(mf2.held && mf2.why.contains("its reading is a floor"), "{mf2:?}");
    assert!(escape_events(&mf2).is_empty(), "{:?}", mf2.events);

    let tf3 = tf1 + 3600.0; // at floor_hold_s expiry
    lay_codex_room(&root_f, tf3, floor_codex_pool(tf3, 51.0), json!({}));
    let (mf3, _, _) = step_codex(&root_f, tf3, &mut prev_f, &mut unread_f);
    assert_eq!(mf3.mode, "UNKNOWN", "at floor_hold_s expiry must move to UNKNOWN: {mf3:?}");
    assert!(!mf3.held, "{mf3:?}");
    assert!(escape_events(&mf3).is_empty(), "floor expiry must not emit fictional 76% -> 0% escape: {:?}", mf3.events);
    assert!(last_ledger_row(&root_f)["hold_room"].is_null());

    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&root_f);
}

#[test]
fn real_measured_zero_refill_and_unread_reserved_controls_hold() {
    let root = scratch("t14077-controls-zero-refill");
    let t0 = START;
    let (mut prev, mut unread) = (None, BTreeMap::new());

    // 1. SIP at 76%, then REAL measured 0% inside min_hold_s (300s < 1800s): MUST fire 76% -> 0% escape and write hold_room=0.0.
    lay_codex_room(&root, t0, measured_codex_pool(t0, 76.0, 4.0, Some(19.0)), json!({}));
    assert_eq!(step_codex(&root, t0, &mut prev, &mut unread).0.mode, "SIP");

    let t1 = t0 + 300.0;
    lay_codex_room(&root, t1, measured_codex_pool(t1, 0.0, 4.0, None), json!({}));
    let (m1, edge1, was1) = step_codex(&root, t1, &mut prev, &mut unread);
    assert_eq!(m1.mode, "EMPTY", "real measured 0% must escape min_hold immediately: {m1:?}");
    assert!(!m1.held && edge1 && was1.as_deref() == Some("SIP"));
    assert!(escape_events(&m1).iter().any(|w| w.contains("76% -> 0%")),
            "real measured 0% must emit 76% -> 0% escape: {:?}", m1.events);
    let zero_row = last_ledger_row(&root);
    assert_eq!(zero_row["mode"], json!("EMPTY"));
    assert_eq!(zero_row["read_pct"], json!(0.0));
    assert_eq!(zero_row["hold_room"], json!(0.0));

    // 2. Reload from real measured 0% EMPTY row, then real refill to 100% inside min_hold_s (300s later):
    //    MUST fire 0% -> 100% escape and move immediately to MIDDLE.
    prev = None;
    let t2 = t1 + 300.0;
    lay_codex_room(&root, t2, measured_codex_pool(t2, 100.0, 1.0, None), json!({}));
    let (m2, edge2, was2) = step_codex(&root, t2, &mut prev, &mut unread);
    assert_eq!(m2.mode, "MIDDLE", "real refill from measured 0% must escape min_hold immediately: {m2:?}");
    assert!(!m2.held && edge2 && was2.as_deref() == Some("EMPTY"));
    assert!(escape_events(&m2).iter().any(|w| w.contains("0% -> 100%")),
            "real refill must emit 0% -> 100% escape: {:?}", m2.events);
    assert_eq!(last_ledger_row(&root)["hold_room"], json!(100.0));

    // 3. Unread RESERVED control: with hard_reserve codex=15, RESERVED stays RESERVED past unknown_hold_s and min_hold_s while unread;
    //    only a fresh reading with room lifts it.
    let root_r = scratch("t14077-controls-reserved");
    let (mut prev_r, mut unread_r) = (None, BTreeMap::new());
    lay_codex_room(&root_r, t0, measured_codex_pool(t0, 10.0, 1.0, Some(10.0)), json!({"capacity.hard_reserve": ["codex=15"]}));
    let (mr0, _, _) = step_codex(&root_r, t0, &mut prev_r, &mut unread_r);
    assert_eq!(mr0.mode, "RESERVED", "{mr0:?}");
    assert_eq!(mr0.lanes, Some(0));

    for dt in [300.0, 900.0, 3000.0] {
        let tn = t0 + dt;
        lay_codex_room(&root_r, tn, missing_codex_pool(tn, "mixed sizes unproven"), json!({}));
        let (mr, _, _) = step_codex(&root_r, tn, &mut prev_r, &mut unread_r);
        assert_eq!(mr.mode, "RESERVED", "unread RESERVED lifted at +{dt}s: {mr:?}");
        assert_eq!(mr.lanes, Some(0), "{mr:?}");
        assert!(mr.held, "{mr:?}");
        assert!(escape_events(&mr).is_empty(), "{:?}", mr.events);
    }
    let tr_fresh = t0 + 3300.0;
    lay_codex_room(&root_r, tr_fresh, measured_codex_pool(tr_fresh, 60.0, 1.0, None), json!({}));
    let (mr_up, _, _) = step_codex(&root_r, tr_fresh, &mut prev_r, &mut unread_r);
    assert_eq!(mr_up.mode, "MIDDLE", "fresh reading with room must lift RESERVED: {mr_up:?}");

    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&root_r);
}
