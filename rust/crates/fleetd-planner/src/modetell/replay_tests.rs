//! Other families' rows land between the restarts, as they do live. The day's ledger moved antigravity MIDDLE <->
//! SIP seven times at 68-86% left (the fixture's header lists them), and `fleet creds`, judging with no ledger,
//! restamped its own `since` at every call.

use super::*;
use crate::board::Sources;
use crate::capacity::Inputs;

const FIXTURE: &str = include_str!("capacity-replay-1217.jsonl");
/// The resident's pass grid (`lane_plan.pass_s`).
const PASS_S: f64 = 600.0;
const START: f64 = 1_797_494_400.0;
const SEAT: &str = "seat-n";

struct Sample {
    at: f64,
    account: String,
    left: f64,
}

fn fixture() -> (BTreeMap<String, f64>, Vec<Sample>) {
    let mut lines = FIXTURE.lines().map(|l| serde_json::from_str::<Value>(l).expect("fixture row"));
    let head = lines.next().expect("header");
    let resets = head["resets"].as_object().expect("resets").iter().map(|(k, v)| (k.clone(), v.as_f64().unwrap())).collect();
    let samples = lines.filter(|r| r["account"].is_string())
        .map(|r| Sample { at: r["at"].as_f64().unwrap(), account: r["account"].as_str().unwrap().to_owned(),
                          left: r["left"].as_f64().unwrap() }).collect();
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
        "capacity.provider_families": ["gemini-agy=antigravity", "codex=codex"],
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

/// What the meter and the pane host had written by `now`: each login's samples so far, its last one as its row.
fn readings(root: &Path, now: f64, resets: &BTreeMap<String, f64>, samples: &[Sample]) {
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
        "project": "project-n", "free": 1, "running": 0, "effective": 2}));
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
    row: Value,
}

fn replay(tag: &str) -> Vec<Seen> {
    let (resets, samples) = fixture();
    let last = samples.last().unwrap().at;
    replay_with(tag, "antigravity", last, &|root, now| readings(root, now, &resets, &samples))
}

fn replay_with(tag: &str, family: &str, last: f64, write: &dyn Fn(&Path, f64)) -> Vec<Seen> {
    let root = scratch(tag);
    estate(&root);
    let (mut prev, mut unread): (Option<BTreeMap<String, Value>>, BTreeMap<String, f64>) = (None, BTreeMap::new());
    let mut out = Vec::new();
    let mut now = START;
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
                        row: m.to_json() });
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
    let seen = replay_with("codex", "codex", last, &|root, now| codex_pool(root, now, &all));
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
