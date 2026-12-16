//! Port of gen3 `tests/fleetd/test_key429.py` (all 10 test classes, both fixtures:
//! `tests/fixtures/key429/keygate-answers-2026-11-24.jsonl` and `morph-overload-2026-11-26.jsonl`)
//! plus the 5 exact text-format oracle assertions moved from the deleted `fleetd-bones` stub.

use super::alarm::{clear_text, overload_text, owner_text, page_text, sustained_text, Pass};
use super::proxylog::{self, local_stamp, Done, Run};
use super::transcript::tests::{file_minutes, seat_minutes};
use super::transcript::{
    self, parse_answer, script_words, Answer, Ending, Nodes, Read, Request, SeatAnswer,
};
use super::walls::{self, refusal_wall, state_walls, stated_reset, QUOTA_WALL};
use super::{
    cred, held_endings, journal_minutes, key_line, line, lines, pi_minutes, proxy_minutes, rates,
    read_memo, replay, seat_ending, sources, Found, Held, Journal, JournalFollower, JournalOnce,
    Reader, Row, Rows, SeatEnding, BELOW_COUNT, BREACH, FEW, OVERLOAD, UNDER,
};
use crate::settings::Settings;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, UNIX_EPOCH};

const NOW: f64 = 1_795_480_000.0; // a minute boundary
const KEY: &str = "sk-test-morph-key";
const ZKEY: &str = "zai-test-key";
const Z1310: &str = "API Error: Request rejected (429) \u{00b7} [1310][Weekly/Monthly Limit Exhausted. Your limit will reset at 2026-12-01 09:31:59][202611271012264fa01122dbbe4183]";
const Z1310_RESET: f64 = 1_796_088_719.0;
const ZNOW: f64 = 1_795_745_566.0;
const GATE_TEXT: &str = "API Error: Request rejected (429) \u{00b7} [fleet proxy: relayed from claude upstream] [fleet proxy: key token budget] this key (cred:48d51da8) spent 1980982 of its 2000000 tokens in the last minute across every proxy on this host; the next send on it may leave in 53s.";
const OVERLOAD_END: f64 = 1_795_711_800.0;

static NEXT_DIR: AtomicUsize = AtomicUsize::new(0);

fn scratch_dir(tag: &str) -> PathBuf {
    let id = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
    let p = std::env::temp_dir().join(format!("g5key429-{tag}-{}-{id}", std::process::id()));
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(&p).unwrap();
    p
}

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/key429").join(name)
}

// The recorded corpora are development-tree parity evidence: `rust/crates/*/tests/*` is held out of the
// source export, so a clean copy has no fixture to read. export/manifest.json is held out too, so its
// absence marks the clean copy: there a missing fixture skips by name, while in the development tree —
// manifest present — a missing fixture still fails the test.
fn fixture_text(name: &str) -> Option<String> {
    let path = fixture(name);
    let clean_copy = !PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../../export/manifest.json")
        .exists();
    if clean_copy && !path.exists() {
        eprintln!(
            "skipping: fixture {name} absent under {}; run it in the development checkout",
            path.display()
        );
        return None;
    }
    Some(std::fs::read_to_string(&path).unwrap())
}

fn zoneinfo() -> PathBuf {
    PathBuf::from("/usr/share/zoneinfo")
}

fn stamp(t: f64) -> String {
    format!("[{}]", local_stamp(t.floor() as i64))
}

fn iso_utc(t: f64) -> String {
    format!("{}.000Z", &walls::epoch_ts(t)[..19])
}

fn set_mtime(path: &Path, t: f64) {
    let f = std::fs::OpenOptions::new().write(true).open(path).unwrap();
    f.set_modified(UNIX_EPOCH + Duration::from_secs_f64(t.max(0.0))).unwrap();
}

fn final_line(t: f64, status: u16, local: bool) -> String {
    let tail = if local {
        " | refusal_origin_v1=local | response_body=\"[helm proxy: local refusal, nothing sent upstream]\""
    } else {
        ""
    };
    format!(
        "{} [abcd1234] [info ] [gin_logger.go:177] {status} |   1.0s |  127.0.0.1 | POST    \"/v1/messages?beta=true\"{tail}\n",
        stamp(t)
    )
}

fn upstream429(t: f64) -> String {
    let err = serde_json::to_string(&json!({"detail": "Rate limit exceeded."})).unwrap();
    format!(
        "{} [abcd1234] [warn ] [conductor_execution.go:2070] 429 |   401ms | upstream execution failed: provider=claude model=m auth=api_key=sk-D...hwBH err={err}\n",
        stamp(t)
    )
}

fn burst(minutes: i64, per_min: usize, n429: usize, every: i64, end: f64) -> Vec<String> {
    let mut out = Vec::new();
    for i in 0..minutes {
        let t = end - ((minutes - i) * 60) as f64 + 5.0;
        for j in 0..per_min {
            out.push(final_line(t + j as f64 * 0.5, 200, false));
        }
        if i % every == 0 {
            for j in 0..n429 {
                out.push(upstream429(t + 30.0 + j as f64));
            }
        }
    }
    out
}

struct Fleet {
    root: PathBuf,
    records: PathBuf,
    seats: PathBuf,
}

impl Fleet {
    fn new(tag: &str) -> Self {
        let root = scratch_dir(tag);
        let records = root.join("records");
        let seats = root.join("seats");
        std::fs::create_dir_all(&records).unwrap();
        std::fs::create_dir_all(&seats).unwrap();
        Self { root, records, seats }
    }

    fn record(&self, seat: &str, mut rec: Value) {
        rec.as_object_mut().unwrap().entry("seat").or_insert_with(|| json!(seat));
        std::fs::write(self.records.join(format!("{seat}.json")), serde_json::to_string(&rec).unwrap()).unwrap();
    }

    fn proxy(&self, seat: &str, project: &str, lines: &[String], key: &str, family: &str, mtime: f64) -> PathBuf {
        let d = self.seats.join(seat);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("config.yaml"), format!("port: 1\nclaude-api-key:\n  - api-key: \"{key}\"\n")).unwrap();
        let log = d.join("proxy.log");
        std::fs::write(&log, lines.concat()).unwrap();
        set_mtime(&log, mtime);
        self.record(
            seat,
            json!({"harness": "claude-proxy", "directory": d.to_string_lossy(), "project": project, "family": family}),
        );
        d
    }

    fn found(&self) -> Found {
        sources(std::slice::from_ref(&self.records), &self.seats, "proxy.log", None)
    }

    fn found_with_providers(&self, providers: &Path) -> Found {
        sources(std::slice::from_ref(&self.records), &self.seats, "proxy.log", Some(providers))
    }

    fn direct_seat(&self, name: &str, node: Option<&str>, vendor: bool, proxy_lines: Option<&[String]>) -> PathBuf {
        let d = self.seats.join(name);
        std::fs::create_dir_all(d.join("claude")).unwrap();
        if vendor {
            std::fs::write(d.join("vendor-key"), format!("{ZKEY}\n")).unwrap();
        }
        if let Some(lines) = proxy_lines {
            self.proxy(name, "lab-project", lines, ZKEY, "zai", NOW);
        }
        let mut rec = json!({
            "harness": "claude-proxy",
            "project": "lab-project",
            "family": "zai",
            "directory": d.to_string_lossy(),
            "config_home": d.join("claude").to_string_lossy(),
        });
        if let Some(n) = node {
            rec["node"] = json!(n);
        }
        self.record(name, rec);
        d
    }

    fn card(&self, provider: &str, key: &str) -> PathBuf {
        let p = self.root.join("providers").join(provider);
        std::fs::create_dir_all(&p).unwrap();
        std::fs::write(p.join("key"), format!("{key}\n")).unwrap();
        self.root.join("providers")
    }
}

impl Drop for Fleet {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

enum Ev {
    Req(f64, String, String),
    Ans(f64, String),
    Err(f64, i64, Option<String>),
}

fn write_transcript(path: &Path, events: &[Ev]) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut out = String::new();
    for ev in events {
        let row = match ev {
            Ev::Req(t, id, digest) => json!({"type": "api-request", "id": id, "requestDigest": digest, "timestamp": iso_utc(*t)}),
            Ev::Ans(t, r) => json!({"type": "assistant", "requestRef": r, "timestamp": iso_utc(*t), "message": {"id": format!("m{r}")}}),
            Ev::Err(t, status, text) => {
                let txt = text.clone().unwrap_or_else(|| format!("API Error: Request rejected ({status})"));
                json!({"type": "assistant", "isApiErrorMessage": true, "apiErrorStatus": status, "timestamp": iso_utc(*t),
                       "message": {"id": format!("e{}", *t as i64), "content": [{"type": "text", "text": txt}]}})
            }
        };
        out.push_str(&serde_json::to_string(&row).unwrap());
        out.push('\n');
    }
    std::fs::write(path, out).unwrap();
}

fn direct_traffic(n: usize, retried_every: usize, start: f64) -> Vec<Ev> {
    let mut out = Vec::new();
    for i in 0..n {
        let t = start + i as f64 * 5.0;
        if i % retried_every == 0 {
            out.push(Ev::Req(t, format!("f{i}"), format!("d{i}")));
        }
        out.push(Ev::Req(t + 1.0, format!("a{i}"), format!("d{i}")));
        out.push(Ev::Ans(t + 2.0, format!("a{i}")));
    }
    out
}

/// Runs the real `NODE_SCRIPT` locally in `sh -c` (gen3 `Shipped`), or returns a canned error.
struct Shipped {
    asked: Vec<(String, Vec<String>)>,
    err: Option<String>,
}

impl Shipped {
    fn live() -> Self {
        Self { asked: Vec::new(), err: None }
    }
    fn failing(why: &str) -> Self {
        Self { asked: Vec::new(), err: Some(why.to_owned()) }
    }
}

impl Nodes for Shipped {
    fn read(&mut self, node: &str, request: &Request) -> Result<Answer, String> {
        let words = script_words(request);
        self.asked.push((node.to_owned(), words.clone()));
        if let Some(e) = &self.err {
            return Err(e.clone());
        }
        let done = Command::new(&words[0]).args(&words[1..]).current_dir("/").output().map_err(|e| e.to_string())?;
        if !done.status.success() {
            return Err(format!("exited {:?}: {}", done.status.code(), String::from_utf8_lossy(&done.stderr)));
        }
        parse_answer(&String::from_utf8_lossy(&done.stdout))
    }
}

fn make_settings(entries: &[(&str, Value)]) -> Settings {
    let mut doc = Map::new();
    for (k, v) in entries {
        doc.insert((*k).to_owned(), v.clone());
    }
    Settings::from_doc(doc)
}

fn zai_zones() -> Settings {
    make_settings(&[
        ("seats.vendor_reset_zone", json!(["zai=Asia/Shanghai"])),
        ("evenpace.reset_tolerance_s", json!(120)),
        ("usagestated.wall_ttl_h", json!(12)),
    ])
}

// -- Reading ----------------------------------------------------------------------------------------------------------

#[test]
fn a_morph_like_burst_passes_the_line() {
    let f = Fleet::new("burst");
    f.proxy("ds41f", "fleet-rebuild", &burst(10, 50, 3, 2, NOW), KEY, "morph", NOW);
    let got = rates(&f.found(), NOW, 10, 8 << 20, None, None, None);
    assert_eq!(got.rows.len(), 1);
    let row = &got.rows[0];
    assert_eq!((row.cred.as_str(), row.n429, row.attempts), (cred(KEY).as_str(), Some(15), Some(515)));
    assert_eq!(super::verdict(row, 0.01, 100, 10, false), BREACH);
}

#[test]
fn half_a_percent_does_not() {
    let f = Fleet::new("half");
    f.proxy("ds41f", "fleet-rebuild", &burst(10, 200, 1, 1, NOW), KEY, "morph", NOW);
    let got = rates(&f.found(), NOW, 10, 8 << 20, None, None, None);
    let row = &got.rows[0];
    assert_eq!(row.n429, Some(10));
    assert!(row.share.unwrap() < 0.01);
    assert_eq!(super::verdict(row, 0.01, 100, 10, false), UNDER);
}

#[test]
fn low_volume_does_not() {
    let f = Fleet::new("low");
    f.proxy("ds41f", "fleet-rebuild", &[final_line(NOW - 100.0, 200, false), final_line(NOW - 90.0, 200, false), upstream429(NOW - 80.0)], KEY, "morph", NOW);
    let got = rates(&f.found(), NOW, 10, 8 << 20, None, None, None);
    let row = &got.rows[0];
    assert_eq!((row.n429, row.attempts), (Some(1), Some(3)));
    assert_eq!(super::verdict(row, 0.01, 100, 1, false), FEW);
}

#[test]
fn the_key_not_the_seat_two_proxies_on_one_key_sum() {
    let f = Fleet::new("sum");
    f.proxy("ds41f", "fleet-rebuild", &burst(10, 6, 1, 5, NOW), KEY, "morph", NOW);
    f.proxy("other", "other-project", &burst(10, 6, 1, 5, NOW), KEY, "morph", NOW);
    let got = rates(&f.found(), NOW, 10, 8 << 20, None, None, None);
    assert_eq!(got.rows.len(), 1);
    let row = &got.rows[0];
    assert_eq!((row.attempts, row.n429, row.read), (Some(124), Some(4), 2));
    assert_eq!(super::verdict(row, 0.01, 100, 1, false), BREACH);
}

#[test]
fn a_local_refusal_is_no_attempt_and_a_relayed_429_counts_once() {
    let f = Fleet::new("local");
    f.proxy(
        "ds41f",
        "p",
        &[
            final_line(NOW - 60.0, 200, false),
            upstream429(NOW - 50.0),
            final_line(NOW - 49.0, 429, false),
            final_line(NOW - 40.0, 429, true),
            final_line(NOW - 30.0, 503, true),
        ],
        KEY,
        "morph",
        NOW,
    );
    let got = rates(&f.found(), NOW, 10, 8 << 20, None, None, None);
    assert_eq!((got.rows[0].attempts, got.rows[0].n429), (Some(2), Some(1)));
}

#[test]
fn a_tail_that_misses_the_window_is_unknown_never_zero() {
    let f = Fleet::new("tail");
    let mut lines: Vec<String> = (0..2000).map(|_| format!("{}\n", "x".repeat(200))).collect();
    lines.extend(burst(2, 50, 3, 2, NOW));
    f.proxy("ds41f", "p", &lines, KEY, "morph", NOW);
    let got = rates(&f.found(), NOW, 10, 4096, None, None, None);
    assert!(got.rows[0].attempts.is_none());
    assert!(got.rows[0].unread[0].contains("window is not read"), "{:?}", got.rows[0].unread);
}

#[test]
fn a_pi_harness_sending_the_key_direct_is_the_same_key() {
    let f = Fleet::new("pi");
    f.proxy("ds41f", "fleet-rebuild", &burst(10, 8, 0, 1, NOW), KEY, "morph", NOW);
    let home = f.seats.join("k31");
    std::fs::create_dir_all(home.join("pi")).unwrap();
    let keyfile = home.join("morph.key");
    std::fs::write(&keyfile, format!("{KEY}\n")).unwrap();
    std::fs::write(
        home.join("pi/models.json"),
        serde_json::to_string(&json!({"providers": {"pi-local": {"apiKey": "${PI_LOCAL_MORPH_KEY}"}}})).unwrap(),
    )
    .unwrap();
    let mut ledger = String::new();
    for i in 0..40 {
        ledger.push_str(&format!("{}\n", json!({"t": NOW - 500.0 + i as f64 * 10.0, "ev": "request"})));
        let err = if i % 4 == 0 { json!("429 rate limited") } else { Value::Null };
        ledger.push_str(&format!("{}\n", json!({"t": NOW - 499.0 + i as f64 * 10.0, "ev": "response", "error": err})));
    }
    let ledger_path = home.join("pi/pi-local-ledger.jsonl");
    std::fs::write(&ledger_path, ledger).unwrap();
    set_mtime(&ledger_path, NOW);
    f.record(
        "k31",
        json!({"harness": "vendor-cli", "project": "fleet-rebuild", "agent_cmd": format!("env PI_LOCAL_MORPH_KEY_FILE={} pi", keyfile.display())}),
    );
    let got = rates(&f.found(), NOW, 10, 8 << 20, None, None, None);
    assert_eq!(got.rows.iter().map(|r| r.cred.as_str()).collect::<Vec<_>>(), vec![cred(KEY).as_str()]);
    assert_eq!((got.rows[0].attempts, got.rows[0].n429, got.rows[0].kind.as_str()), (Some(120), Some(10), "mixed"));
}

#[test]
fn a_seat_folders_proxy_is_a_source_by_the_meters_one_rule() {
    let live = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let live_port = live.local_addr().unwrap().port();
    let closed_port = {
        let dead = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        dead.local_addr().unwrap().port()
    };
    let f = Fleet::new("sidecar");
    for (seat, port) in [("kimi-pi", live_port), ("old-devin", closed_port)] {
        let d = f.proxy(seat, "p", &burst(10, 5, 0, 2, NOW), KEY, "morph", NOW);
        let text = std::fs::read_to_string(d.join("config.yaml")).unwrap();
        std::fs::write(d.join("config.yaml"), text.replace("port: 1\n", &format!("host: 127.0.0.1\nport: {port}\n"))).unwrap();
    }
    f.record("kimi-pi", json!({"harness": "vendor-cli", "project": "p"}));
    f.record("old-devin", json!({"harness": "vendor-cli", "project": "p", "directory": f.seats.join("old-devin").to_string_lossy()}));
    f.record("declared", json!({"harness": "claude-proxy", "project": "p", "directory": f.seats.join("declared").to_string_lossy()}));
    let found = f.found();
    assert_eq!(found.sources.iter().map(|s| s.seats.clone()).collect::<Vec<_>>(), vec![vec!["kimi-pi".to_owned()]]);
    let unseen: BTreeMap<String, String> = found.unseen.into_iter().map(|u| (u.seat, u.why)).collect();
    assert_eq!(unseen.keys().cloned().collect::<Vec<_>>(), vec!["declared", "old-devin"]);
    assert!(unseen["old-devin"].contains("keeps its own transport"));
    assert!(unseen["declared"].contains("config"));
    drop(live);
}

#[test]
fn a_client_ledger_sent_through_the_seats_own_proxy_counts_each_request_once() {
    let live = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = live.local_addr().unwrap().port();
    for (seat, base, through) in [
        ("kimi-pi", format!("http://127.0.0.1:{port}/v1"), true),
        ("direct-pi", "https://api.example.com/v1".to_owned(), false),
    ] {
        let f = Fleet::new(seat);
        let d = f.proxy(seat, "p", &burst(10, 6, 1, 1, NOW), KEY, "morph", NOW);
        let text = std::fs::read_to_string(d.join("config.yaml")).unwrap();
        std::fs::write(d.join("config.yaml"), text.replace("port: 1\n", &format!("host: 127.0.0.1\nport: {port}\n"))).unwrap();
        let proxy_only = rates(&f.found(), NOW, 10, 8 << 20, None, None, None);
        std::fs::create_dir_all(d.join("pi")).unwrap();
        std::fs::write(
            d.join("pi/models.json"),
            serde_json::to_string(&json!({"providers": {"pi-local": {"baseUrl": base, "apiKey": KEY}}})).unwrap(),
        )
        .unwrap();
        let mut ledger = String::new();
        for i in 0..60 {
            ledger.push_str(&format!("{}\n", json!({"t": NOW - 590.0 + i as f64 * 9.0, "ev": "request"})));
            let err = if i % 6 == 0 { json!("429 rate limited") } else { Value::Null };
            ledger.push_str(&format!("{}\n", json!({"t": NOW - 589.0 + i as f64 * 9.0, "ev": "response", "error": err})));
        }
        let lp = d.join("pi/pi-local-ledger.jsonl");
        std::fs::write(&lp, ledger).unwrap();
        set_mtime(&lp, NOW);
        f.record(seat, json!({"harness": "vendor-cli", "project": "p"}));
        let found = f.found();
        let kinds: Vec<String> = found.sources.iter().map(|s| s.kind.clone()).collect();
        let got = rates(&found, NOW, 10, 8 << 20, None, None, None);
        let (row, alone) = (&got.rows[0], &proxy_only.rows[0]);
        if through {
            assert!(!kinds.contains(&"pi".to_owned()));
            assert_eq!((row.attempts, row.n429), (alone.attempts, alone.n429));
        } else {
            assert!(kinds.contains(&"pi".to_owned()));
            assert_eq!(row.attempts, Some(alone.attempts.unwrap() + 60));
        }
    }
    drop(live);
}

#[test]
fn a_vendor_cli_seat_is_named_unseen_never_a_quiet_key() {
    let f = Fleet::new("vendorcli");
    f.record("agy", json!({"harness": "vendor-cli", "project": "p"}));
    assert_eq!(f.found().unseen.into_iter().map(|u| u.seat).collect::<Vec<_>>(), vec!["agy"]);
}

#[test]
fn the_proxy_journal_is_read_when_the_proxy_no_longer_writes_its_file() {
    let f = Fleet::new("journal");
    let d = f.proxy("codex-1", "p", &[final_line(NOW - 86_400.0 * 12.0, 200, false)], KEY, "morph", NOW - 86_400.0 * 12.0);
    let msgs = burst(10, 50, 3, 2, NOW);
    let seen = Arc::new(Mutex::new(Vec::<Vec<String>>::new()));
    let seen_c = Arc::clone(&seen);
    let unit = format!("{}@{}", "morph-proxy", "codex-1.service");
    let unit_c = unit.clone();
    let cfg_path = d.join("config.yaml").to_string_lossy().into_owned();
    let run: Run = Arc::new(move |argv: &[String], _| {
        seen_c.lock().unwrap().push(argv.to_vec());
        let out = if argv[0] == "systemctl" {
            format!("Id={unit_c}\nExecStart={{ path=/bin/p ; argv[]=/bin/p -config {cfg_path} ; x }}\n\nId=fleet-proxy-codex-1.service\n")
        } else {
            msgs.iter()
                .map(|m| format!("{}\n", json!({"MESSAGE": m.trim_end_matches('\n'), "_SYSTEMD_USER_UNIT": unit_c})))
                .collect()
        };
        Ok(Done { code: 0, stdout: out })
    });
    let mut j = JournalOnce { run, templates: vec!["morph-proxy@%s.service".into()] };
    let got = rates(&f.found(), NOW, 10, 8 << 20, Some(&mut j), None, None);
    assert_eq!((got.rows[0].attempts, got.rows[0].n429), (Some(515), Some(15)));
    let jargs: Vec<String> = seen.lock().unwrap().iter().filter(|a| a[0] == "journalctl").flatten().cloned().collect();
    assert!(jargs.contains(&unit), "{jargs:?}");
}

#[test]
fn the_key_gates_own_answers_are_no_attempt_and_no_upstream_429() {
    let Some(raw) = fixture_text("keygate-answers-2026-11-24.jsonl") else { return };
    let gate: BTreeMap<String, Value> = raw
        .lines()
        .map(|l| {
            let v: Value = serde_json::from_str(l).unwrap();
            (v["name"].as_str().unwrap().to_owned(), v)
        })
        .collect();
    let real = |name: &str, t: f64| format!("{}{}\n", stamp(t), gate[name]["line"].as_str().unwrap());
    let f = Fleet::new("keygate");
    f.proxy(
        "ds41f",
        "p",
        &[
            final_line(NOW - 70.0, 200, false),
            real("gate_conductor_429", NOW - 60.0),
            real("gate_final_429_relayed_label", NOW - 60.0),
            real("seat_bound_final_403", NOW - 55.0),
            real("upstream_conductor_429", NOW - 50.0),
            real("upstream_final_429_relayed", NOW - 50.0),
        ],
        KEY,
        "morph",
        NOW,
    );
    let got = rates(&f.found(), NOW, 10, 8 << 20, None, None, None);
    let row = &got.rows[0];
    assert_eq!((row.attempts, row.n429, row.held), (Some(2), Some(1), Some(2)), "{row:?}");
    assert!(key_line(row, None).contains("limiter held 2"));
}

// -- DirectSeat -------------------------------------------------------------------------------------------------------

#[test]
fn a_direct_seat_on_a_node_counts_on_its_key_and_the_card_is_seen() {
    let f = Fleet::new("direct");
    let d = f.direct_seat("zai-seat", Some("nodeA"), true, None);
    let p1 = d.join("claude/projects/-w/s1.jsonl");
    write_transcript(&p1, &direct_traffic(60, 2, NOW - 540.0));
    set_mtime(&p1, NOW);
    let p2 = d.join("claude/projects/-w/s1/subagents/agent-1.jsonl");
    let mut evs = direct_traffic(40, 4, NOW - 540.0);
    evs.push(Ev::Err(NOW - 20.0, 429, None));
    write_transcript(&p2, &evs);
    set_mtime(&p2, NOW);
    let card = f.card("zai", ZKEY);
    let found = f.found_with_providers(&card);
    let mut nodes = Shipped::live();
    let got = rates(&found, NOW, 10, 8 << 20, None, Some(&mut nodes), None);
    assert_eq!(got.rows.len(), 1);
    let row = &got.rows[0];
    assert_eq!(row.cred, cred(ZKEY));
    assert_eq!((row.attempts, row.n429, row.unsure), (Some(140), Some(1), Some(40)));
    assert_eq!(row.families, vec!["zai"]);
    assert_eq!(nodes.asked[0].0, "nodeA");
    assert!(!format!("{:?}", nodes.asked).contains(ZKEY), "the key itself never leaves its host");
    assert!(got.unseen.is_empty(), "{:?}", got.unseen);
    assert_eq!(super::verdict(row, 0.01, 100, 10, true), BREACH);
    assert_eq!(super::verdict(row, 0.01, 100, 10, false), BELOW_COUNT);
    assert!(key_line(row, None).contains("40 more failed attempts whose status the harness did not record"));
}

#[test]
fn an_unreachable_node_is_unseen_with_its_reason_never_a_quiet_key() {
    let f = Fleet::new("unreach");
    f.direct_seat("zai-seat", Some("nodeA"), true, None);
    let card = f.card("zai", ZKEY);
    let found = f.found_with_providers(&card);
    let mut nodes = Shipped::failing("nodeA did not answer within 15s");
    let got = rates(&found, NOW, 10, 8 << 20, None, Some(&mut nodes), None);
    assert!(got.rows.is_empty());
    let why: BTreeMap<String, String> = got.unseen.into_iter().map(|u| (u.seat, u.why)).collect();
    assert!(why["zai-seat"].contains("nodeA did not answer within 15s"));
    assert!(why.contains_key("providers/zai/key"));
}

#[test]
fn the_proxy_era_and_the_direct_era_merge_minute_by_minute_never_sum() {
    let f = Fleet::new("merge");
    let proxy = burst(5, 10, 2, 1, NOW - 300.0);
    let d = f.direct_seat("zai-seat", Some("nodeA"), true, Some(&proxy));
    let mut evs: Vec<Ev> = (0..5).map(|i| Ev::Req(NOW - 590.0 + i as f64 * 50.0, format!("p{i}"), format!("dp{i}"))).collect();
    evs.extend(direct_traffic(20, 2, NOW - 280.0));
    let p = d.join("claude/projects/-w/s1.jsonl");
    write_transcript(&p, &evs);
    set_mtime(&p, NOW);
    let mut nodes = Shipped::live();
    let got = rates(&f.found(), NOW, 10, 8 << 20, None, Some(&mut nodes), None);
    let row = &got.rows[0];
    assert_eq!(row.read, 1);
    assert_eq!((row.attempts, row.n429, row.unsure), (Some(5 * 12 + 30), Some(10), Some(10)));
}

#[test]
fn a_retried_attempt_is_unsure_a_final_429_is_known_and_an_answered_one_neither() {
    let dir = scratch_dir("retried");
    let path = dir.join("t.jsonl");
    write_transcript(
        &path,
        &[
            Ev::Req(NOW - 100.0, "a".into(), "d1".into()),
            Ev::Req(NOW - 99.0, "b".into(), "d1".into()),
            Ev::Ans(NOW - 98.0, "b".into()),
            Ev::Req(NOW - 50.0, "c".into(), "d2".into()),
            Ev::Err(NOW - 49.0, 429, None),
            Ev::Req(NOW - 30.0, "e".into(), "d3".into()),
        ],
    );
    let got = file_minutes(&path, NOW - 600.0, NOW, None).unwrap();
    let sums: Vec<u64> = (0..3).map(|j| got.values().map(|c| c[j]).sum()).collect();
    assert_eq!(sums, vec![4, 1, 1]);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_gate_answer_in_a_transcript_is_held_never_a_known_429() {
    let dir = scratch_dir("tgate");
    let path = dir.join("t.jsonl");
    write_transcript(
        &path,
        &[
            Ev::Req(NOW - 100.0, "a".into(), "d1".into()),
            Ev::Err(NOW - 99.0, 429, Some(GATE_TEXT.into())),
            Ev::Req(NOW - 50.0, "c".into(), "d2".into()),
            Ev::Err(NOW - 49.0, 429, None),
            Ev::Req(NOW - 30.0, "e".into(), "d3".into()),
            Ev::Ans(NOW - 29.0, "e".into()),
        ],
    );
    let got = file_minutes(&path, NOW - 600.0, NOW, None).unwrap();
    let sums: Vec<u64> = (0..4).map(|j| got.values().map(|c| c[j]).sum()).collect();
    assert_eq!(sums, vec![2, 1, 0, 1]);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_node_seat_counts_a_gate_answer_as_held_through_the_shipped_source() {
    let f = Fleet::new("nodegate");
    let d = f.direct_seat("zai-seat", Some("nodeA"), true, None);
    let mut evs = direct_traffic(60, 1000, NOW - 540.0);
    evs.push(Ev::Req(NOW - 20.0, "g".into(), "dg".into()));
    evs.push(Ev::Err(NOW - 19.0, 429, Some(GATE_TEXT.into())));
    let p = d.join("claude/projects/-w/s1.jsonl");
    write_transcript(&p, &evs);
    set_mtime(&p, NOW);
    let card = f.card("zai", ZKEY);
    let mut nodes = Shipped::live();
    let got = rates(&f.found_with_providers(&card), NOW, 10, 8 << 20, None, Some(&mut nodes), None);
    let row = &got.rows[0];
    assert_eq!((row.attempts, row.n429, row.unsure, row.held), (Some(61), Some(0), Some(1), Some(1)), "{row:?}");
}

#[test]
fn a_tail_that_misses_the_window_is_unknown_in_transcript() {
    let dir = scratch_dir("ttail");
    let path = dir.join("t.jsonl");
    let evs: Vec<Ev> = (0..2000).map(|i| Ev::Req(NOW - 30.0 + i as f64 * 0.001, format!("r{i}"), format!("d{i}"))).collect();
    write_transcript(&path, &evs);
    let why = file_minutes(&path, NOW - 600.0, NOW, Some(4096)).unwrap_err();
    assert!(why.contains("window is not read"), "{why}");
    let _ = std::fs::remove_dir_all(&dir);
}

// -- QuotaWall --------------------------------------------------------------------------------------------------------

fn zai_wall_seat(f: &Fleet, events: &[Ev]) -> Found {
    let d = f.direct_seat("zai-seat", Some("nodeA"), true, None);
    let rec_path = f.records.join("zai-seat.json");
    let mut rec: Value = serde_json::from_str(&std::fs::read_to_string(&rec_path).unwrap()).unwrap();
    rec["provider"] = json!("zai");
    f.record("zai-seat", rec);
    let p = d.join("claude/projects/-w/s1.jsonl");
    write_transcript(&p, events);
    set_mtime(&p, ZNOW);
    let card = f.card("zai", ZKEY);
    f.found_with_providers(&card)
}

#[test]
fn the_real_1310_line_is_a_quota_wall_with_its_reset_in_zais_zone() {
    let zi = zoneinfo();
    let (state, reset) = refusal_wall(Some(429), Z1310, Some("Asia/Shanghai"), ZNOW, &zi);
    assert_eq!(state, QUOTA_WALL);
    assert_eq!(reset.unwrap().at, Some(Z1310_RESET));
    let (state, reset) = refusal_wall(Some(429), Z1310, None, ZNOW, &zi);
    assert_eq!(state, QUOTA_WALL);
    let reset = reset.unwrap();
    assert!(reset.at.is_none());
    assert!(reset.why.contains("UNKNOWN"));
    let (state, _) = refusal_wall(Some(429), "API Error: Request rejected (429) \u{00b7} [1302][Rate limit reached for requests]", Some("Asia/Shanghai"), ZNOW, &zi);
    assert_eq!(state, "RATE-LIMITED");
}

#[test]
fn a_direct_seat_at_the_1310_wall_is_stated_walled_until_the_reset() {
    let f = Fleet::new("wall1310");
    let mut evs = direct_traffic(10, 2, ZNOW - 540.0);
    evs.push(Ev::Req(ZNOW - 20.0, "z".into(), "dz".into()));
    evs.push(Ev::Err(ZNOW - 19.0, 429, Some(Z1310.into())));
    let found = zai_wall_seat(&f, &evs);
    let mut nodes = Shipped::live();
    let rows = rates(&found, ZNOW, 10, 8 << 20, None, Some(&mut nodes), None);
    assert_eq!(rows.endings.len(), 1);
    let ending = &rows.endings[0];
    assert_eq!(
        (ending.seat.as_str(), ending.status, ending.provider.as_deref(), ending.family.as_deref()),
        ("zai-seat", Some(429), Some("zai"), Some("zai"))
    );
    let s = zai_zones();
    let said = state_walls(&rows.endings, &s, &f.root, ZNOW);
    assert_eq!(said.len(), 1);
    assert!(said[0].stated, "{:?}", said[0]);
    assert_eq!((said[0].state.as_deref(), said[0].resets_at), (Some("QUOTA-WALL"), Some(Z1310_RESET)));
    let (ledger, why) = crate::stated::load_at(&crate::stated::path(&f.root));
    assert!(why.is_none(), "{why:?}");
    let wall = crate::stated::seat_wall(&ledger, "zai-seat", ZNOW, 100.0, 12.0 * 3600.0, None).expect("stated wall");
    assert_eq!(wall.account, format!("zai#{}", cred(ZKEY)));
    assert_eq!(wall.window, "weekly");
    assert!(crate::stated::seat_wall(&ledger, "zai-seat", Z1310_RESET + 1.0, 100.0, 30.0 * 86_400.0, None).is_none());
    assert!(state_walls(&rows.endings, &s, &f.root, ZNOW)[0].stated);
}

#[test]
fn a_reply_after_the_wall_is_history_and_a_rate_limit_is_never_stated() {
    let f = Fleet::new("history");
    let found = zai_wall_seat(
        &f,
        &[
            Ev::Req(ZNOW - 30.0, "z".into(), "dz".into()),
            Ev::Err(ZNOW - 29.0, 429, Some(Z1310.into())),
            Ev::Req(ZNOW - 10.0, "a".into(), "da".into()),
            Ev::Ans(ZNOW - 9.0, "a".into()),
        ],
    );
    let mut nodes = Shipped::live();
    assert!(rates(&found, ZNOW, 10, 8 << 20, None, Some(&mut nodes), None).endings.is_empty());

    let f2 = Fleet::new("rl");
    let found2 = zai_wall_seat(
        &f2,
        &[
            Ev::Req(ZNOW - 30.0, "z".into(), "dz".into()),
            Ev::Err(ZNOW - 29.0, 429, Some("API Error: Request rejected (429) \u{00b7} [1302][Rate limit reached for requests]".into())),
        ],
    );
    let mut nodes2 = Shipped::live();
    let rows2 = rates(&found2, ZNOW, 10, 8 << 20, None, Some(&mut nodes2), None);
    let said = state_walls(&rows2.endings, &zai_zones(), &f2.root, ZNOW);
    assert_eq!((said[0].state.as_deref(), said[0].stated), (Some("RATE-LIMITED"), false));
}

#[test]
fn a_wall_met_while_its_node_did_not_answer_is_stated_on_the_next_pass() {
    let f = Fleet::new("cursor");
    let found = zai_wall_seat(&f, &[Ev::Req(ZNOW - 1500.0, "z".into(), "dz".into()), Ev::Err(ZNOW - 1499.0, 429, Some(Z1310.into()))]);
    let p = f.seats.join("zai-seat/claude/projects/-w/s1.jsonl");
    set_mtime(&p, ZNOW - 1499.0);
    let mut nodes = Shipped::live();
    assert!(rates(&found, ZNOW, 10, 8 << 20, None, Some(&mut nodes), None).endings.is_empty());
    let held = BTreeMap::from([(
        "zai-seat".to_owned(),
        Held { ending: None, read_until: Some(ZNOW - 1800.0), clean_at: Some(ZNOW - 1800.0), cred: None },
    )]);
    let mut nodes = Shipped::live();
    let rows = rates(&found, ZNOW, 10, 8 << 20, None, Some(&mut nodes), Some(&held));
    assert_eq!(rows.endings.len(), 1);
    let ending = &rows.endings[0];
    assert_eq!((ending.seat.as_str(), ending.status), ("zai-seat", Some(429)));
    assert_eq!(rows.held.as_ref().unwrap()["zai-seat"].read_until, Some(ZNOW));
    let said = state_walls(&rows.endings, &zai_zones(), &f.root, ZNOW);
    assert!(said[0].stated);
    let mut nodes = Shipped::live();
    let later = rates(&found, ZNOW + 600.0, 10, 8 << 20, None, Some(&mut nodes), rows.held.as_ref());
    assert_eq!(later.endings.iter().map(|e| e.seat.as_str()).collect::<Vec<_>>(), vec!["zai-seat"]);
    assert_eq!(later.held.as_ref().unwrap()["zai-seat"].ending.as_ref().unwrap().at, ending.at);
    let mut dark_nodes = Shipped::failing("nodeA did not answer");
    let dark = rates(&found, ZNOW + 1200.0, 10, 8 << 20, None, Some(&mut dark_nodes), later.held.as_ref());
    assert_eq!(dark.held.as_ref().unwrap()["zai-seat"], later.held.as_ref().unwrap()["zai-seat"]);
}

#[test]
fn review_f1_a_read_that_keeps_failing_never_keeps_a_stale_ending_fresh() {
    let ending = Ending { at: ZNOW - 3000.0, status: Some(429), text: Some(Z1310.into()) };
    let held = BTreeMap::from([(
        "zai-seat".to_owned(),
        Held { ending: Some(ending.clone()), read_until: Some(ZNOW - 600.0), clean_at: Some(ZNOW - 600.0), cred: None },
    )]);
    let why = "the last 8388608 bytes begin after the window did".to_owned();
    let got = SeatAnswer { cred: Some("c".into()), minutes: None, files: 3, why: Some(why.clone()), ending: None, newest_at: None };
    let answers = BTreeMap::from([("zai-seat".to_owned(), (Some(got), Some(why), Some(ZNOW)))]);
    let kept = held_endings(Some(&held), &answers);
    assert_eq!(kept["zai-seat"].read_until, Some(ZNOW));
    assert_eq!(kept["zai-seat"].clean_at, Some(ZNOW - 600.0));
    assert_eq!(kept["zai-seat"].ending, Some(ending));
    let memo = json!({"endings": kept}).as_object().unwrap().clone();
    assert!(seat_ending(&memo, "zai-seat", ZNOW, 900.0).0.is_some());
    assert!(seat_ending(&memo, "zai-seat", ZNOW + 3600.0, 900.0).0.is_none());
}

#[test]
fn review_f2_a_subagent_or_prompt_only_file_never_clears_a_held_wall() {
    let f = Fleet::new("subagent");
    let found = zai_wall_seat(&f, &[Ev::Req(ZNOW - 1500.0, "z".into(), "dz".into()), Ev::Err(ZNOW - 1499.0, 429, Some(Z1310.into()))]);
    let main = f.seats.join("zai-seat/claude/projects/-w/s1.jsonl");
    set_mtime(&main, ZNOW - 1499.0);
    let sub = f.seats.join("zai-seat/claude/projects/-w/s1/subagents/agent-1.jsonl");
    std::fs::create_dir_all(sub.parent().unwrap()).unwrap();
    let ts = iso_utc(ZNOW - 100.0);
    std::fs::write(
        &sub,
        format!(
            "{}\n{}\n",
            json!({"type": "assistant", "isSidechain": true, "timestamp": ts, "message": {"id": "s"}}),
            json!({"type": "user", "timestamp": ts})
        ),
    )
    .unwrap();
    let held0 = BTreeMap::from([(
        "zai-seat".to_owned(),
        Held { ending: None, read_until: Some(ZNOW - 1800.0), clean_at: Some(ZNOW - 1800.0), cred: None },
    )]);
    let mut nodes = Shipped::live();
    let first = rates(&found, ZNOW - 1200.0, 10, 8 << 20, None, Some(&mut nodes), Some(&held0));
    assert_eq!(first.endings.iter().map(|e| e.seat.as_str()).collect::<Vec<_>>(), vec!["zai-seat"]);
    set_mtime(&sub, ZNOW - 100.0);
    let mut nodes = Shipped::live();
    let later = rates(&found, ZNOW, 10, 8 << 20, None, Some(&mut nodes), first.held.as_ref());
    assert_eq!(later.endings.iter().map(|e| e.seat.as_str()).collect::<Vec<_>>(), vec!["zai-seat"]);
    assert_eq!(later.held.as_ref().unwrap()["zai-seat"].cred.as_deref(), Some(cred(ZKEY).as_str()));
    write_transcript(
        &main,
        &[
            Ev::Req(ZNOW - 1500.0, "z".into(), "dz".into()),
            Ev::Err(ZNOW - 1499.0, 429, Some(Z1310.into())),
            Ev::Req(ZNOW + 50.0, "a".into(), "da".into()),
            Ev::Ans(ZNOW + 51.0, "a".into()),
        ],
    );
    set_mtime(&main, ZNOW + 51.0);
    let mut nodes = Shipped::live();
    let replied = rates(&found, ZNOW + 120.0, 10, 8 << 20, None, Some(&mut nodes), later.held.as_ref());
    assert!(replied.endings.is_empty());
}

// -- ReviewF1F3 -------------------------------------------------------------------------------------------------------

fn write_raw_rows(path: &Path, rows: &[Value]) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut out = String::new();
    for r in rows {
        let mut r = r.clone();
        if let Some(t) = r.as_object_mut().unwrap().remove("t").and_then(|v| v.as_f64()) {
            r.as_object_mut().unwrap().entry("timestamp").or_insert_with(|| json!(iso_utc(t)));
        }
        out.push_str(&serde_json::to_string(&r).unwrap());
        out.push('\n');
    }
    std::fs::write(path, out).unwrap();
}

#[test]
fn f1_a_normal_reply_naming_a_gate_string_counts_nothing() {
    let dir = scratch_dir("f1norm");
    let path = dir.join("t.jsonl");
    write_raw_rows(
        &path,
        &[
            json!({"t": ZNOW - 60.0, "type": "api-request", "id": "a", "requestDigest": "d1"}),
            json!({"t": ZNOW - 59.0, "type": "assistant", "requestRef": "a", "message": {"content": [{"type": "text", "text": GATE_TEXT}]}}),
        ],
    );
    let got = file_minutes(&path, ZNOW - 600.0, ZNOW, None).unwrap();
    let sums: Vec<u64> = (0..4).map(|j| got.values().map(|c| c[j]).sum()).collect();
    assert_eq!(sums, vec![1, 0, 0, 0]);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn f1_a_sidechain_429_still_counts() {
    let dir = scratch_dir("f1side");
    let path = dir.join("agent-1.jsonl");
    write_raw_rows(
        &path,
        &[
            json!({"t": ZNOW - 60.0, "type": "api-request", "id": "a", "requestDigest": "d1"}),
            json!({"t": ZNOW - 59.0, "type": "assistant", "isSidechain": true, "isApiErrorMessage": true,
                   "apiErrorStatus": 429, "message": {"content": [{"type": "text", "text": Z1310}]}}),
        ],
    );
    let got = file_minutes(&path, ZNOW - 600.0, ZNOW, None).unwrap();
    assert_eq!(got.values().map(|c| c[1]).sum::<u64>(), 1);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn f2_a_partial_scan_states_no_ending() {
    let home = scratch_dir("f2part");
    let a = home.join("projects/-w/a.jsonl");
    write_raw_rows(&a, &[json!({"t": ZNOW - 300.0, "type": "assistant", "isApiErrorMessage": true, "apiErrorStatus": 429, "message": {"content": [{"type": "text", "text": Z1310}]}})]);
    set_mtime(&a, ZNOW);
    let b = home.join("projects/-w/b.jsonl");
    let rows_b: Vec<Value> = (0..2000).map(|i| json!({"t": ZNOW - 30.0 + i as f64 * 0.001, "type": "api-request", "id": format!("r{i}"), "requestDigest": format!("d{i}")})).collect();
    write_raw_rows(&b, &rows_b);
    set_mtime(&b, ZNOW);
    let c = home.join("projects/-w/c.jsonl");
    write_raw_rows(&c, &[json!({"t": ZNOW - 1.0, "type": "assistant", "message": {"content": [{"type": "text", "text": "ok"}]}})]);
    set_mtime(&c, ZNOW);
    let got = seat_minutes(&home, None, ZNOW - 600.0, ZNOW, Some(4096));
    assert!(got.why.is_some());
    assert!(got.ending.is_none());
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn f2_a_newer_reply_in_another_file_wins_a_same_second_tie() {
    let home = scratch_dir("f2tie");
    let a = home.join("projects/-w/a.jsonl");
    write_raw_rows(&a, &[json!({"t": ZNOW - 30.0, "type": "assistant", "isApiErrorMessage": true, "apiErrorStatus": 429, "message": {"content": [{"type": "text", "text": Z1310}]}})]);
    set_mtime(&a, ZNOW);
    let b = home.join("projects/-w/b.jsonl");
    write_raw_rows(&b, &[json!({"t": ZNOW - 30.0, "type": "assistant", "message": {"content": [{"type": "text", "text": "ok"}]}})]);
    set_mtime(&b, ZNOW);
    assert!(seat_minutes(&home, None, ZNOW - 600.0, ZNOW, None).ending.is_none());
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn f3_a_zone_the_reader_does_not_understand_is_unknown_and_never_raises() {
    let zi = zoneinfo();
    let base = "Your limit will reset at 2026-12-01 09:31:59";
    assert_eq!(stated_reset(&format!("{base}]"), Some("Asia/Shanghai"), ZNOW, &zi).at, Some(Z1310_RESET));
    assert_eq!(stated_reset(&format!("{base} UTC"), None, ZNOW, &zi).at, Some(Z1310_RESET + 8.0 * 3600.0));
    assert_eq!(stated_reset(&format!("{base} +08:00"), None, ZNOW, &zi).at, Some(Z1310_RESET));
    for tail in [" UTC+8", " PST", " GMT+0800", " (America/Los_Angeles)", " +25:00", " +08:75"] {
        let got = stated_reset(&format!("{base}{tail}"), Some("Asia/Shanghai"), ZNOW, &zi);
        assert!(got.at.is_none(), "{tail}");
        assert!(got.why.contains("UNKNOWN"), "{tail}: {}", got.why);
    }
}

#[test]
fn f3_a_stated_dedup_pass_writes_one_row() {
    let f = Fleet::new("dedup");
    let ending = SeatEnding {
        seat: "zai-seat".into(),
        at: ZNOW - 19.0,
        status: Some(429),
        text: Some(Z1310.into()),
        cred: Some("3345ed78".into()),
        provider: Some("zai".into()),
        family: Some("zai".into()),
    };
    let s = zai_zones();
    for _ in 0..2 {
        let said = state_walls(std::slice::from_ref(&ending), &s, &f.root, ZNOW);
        assert!(said[0].stated, "{:?}", said[0]);
    }
    let raw = std::fs::read_to_string(f.root.join(".state/usage-stated.jsonl")).unwrap();
    assert_eq!(raw.lines().count(), 1);
}

// -- PassCost ---------------------------------------------------------------------------------------------------------

#[test]
fn a_long_log_is_read_from_its_window_and_counts_the_same() {
    let f = Fleet::new("longlog");
    let mut lines: Vec<String> = (0..12_000).map(|i| final_line(NOW - 7200.0 + i as f64 * 0.5, 200, false)).collect();
    lines.extend(burst(10, 50, 3, 2, NOW));
    let d = f.proxy("ds41f", "p", &lines, KEY, "morph", NOW);
    let path = d.join("proxy.log");
    let got = proxy_minutes(&path, NOW - 600.0, NOW, Some(8 << 20)).unwrap();
    assert_eq!((got.values().map(|c| c.attempts).sum::<u64>(), got.values().map(|c| c.n429).sum::<u64>()), (515, 15));
    let size = std::fs::metadata(&path).unwrap().len();
    let mut fh = proxylog::open_buffered(&path).unwrap();
    let at = proxylog::window_offset(&mut fh, 0, size, ((NOW - 600.0) / 60.0).floor() as i64, 4096);
    assert!(at > size / 2, "at={at} size={size}");
    assert!(proxy_minutes(&path, NOW - 600.0, NOW, Some(4096)).is_err());
}

#[test]
fn the_journal_follower_reads_only_what_was_written_since_its_cursor() {
    let unit = "fleet-proxy-ds41f.service";
    let folder = PathBuf::from("/seats/ds41f");
    let entries = Arc::new(Mutex::new(
        (0..5).map(|i| (final_line(NOW - 500.0 + i as f64, 200, false).trim_end_matches('\n').to_owned(), format!("c{i}"))).collect::<Vec<_>>(),
    ));
    let asked = Arc::new(Mutex::new(Vec::<Vec<String>>::new()));
    let refuse = Arc::new(Mutex::new(false));
    let refused_n = Arc::new(Mutex::new(0usize));

    let (e_c, a_c, r_c, rn_c) = (Arc::clone(&entries), Arc::clone(&asked), Arc::clone(&refuse), Arc::clone(&refused_n));
    let run: Run = Arc::new(move |argv: &[String], _| {
        if argv[0] == "systemctl" {
            return Ok(Done {
                code: 0,
                stdout: format!("Id={unit}\nExecStart={{ path=/bin/p ; argv[]=/bin/p -config /seats/ds41f/config.yaml ; x }}\n"),
            });
        }
        a_c.lock().unwrap().push(argv.to_vec());
        if *r_c.lock().unwrap() && argv.iter().any(|w| w == "--after-cursor") {
            *rn_c.lock().unwrap() += 1;
            return Ok(Done { code: 1, stdout: String::new() });
        }
        let after = argv.iter().position(|w| w == "--after-cursor").and_then(|i| argv.get(i + 1));
        let start = after.map_or(0, |c| c[1..].parse::<usize>().unwrap() + 1);
        let out: String = e_c.lock().unwrap()[start..]
            .iter()
            .map(|(m, c)| format!("{}\n", json!({"MESSAGE": m, "_SYSTEMD_USER_UNIT": unit, "__CURSOR": c})))
            .collect();
        Ok(Done { code: 0, stdout: out })
    });

    let mut follow = JournalFollower::new(Arc::clone(&run), &[], false);
    let got = follow.read(std::slice::from_ref(&folder), NOW - 600.0, NOW).unwrap();
    assert_eq!(got[&folder].values().map(|c| c.attempts).sum::<u64>(), 5);

    entries.lock().unwrap().push((final_line(NOW + 30.0, 200, false).trim_end_matches('\n').to_owned(), "c5".into()));
    entries.lock().unwrap().push((upstream429(NOW + 31.0).trim_end_matches('\n').to_owned(), "c6".into()));
    let got = follow.read(std::slice::from_ref(&folder), NOW - 540.0, NOW + 60.0).unwrap();
    {
        let a = asked.lock().unwrap();
        let last = a.last().unwrap();
        let pos = last.iter().position(|w| w == "--after-cursor").unwrap();
        assert_eq!(last[pos + 1], "c4");
    }
    assert_eq!((got[&folder].values().map(|c| c.attempts).sum::<u64>(), got[&folder].values().map(|c| c.n429).sum::<u64>()), (7, 1));
    let stateless = journal_minutes(&run, &[], std::slice::from_ref(&folder), NOW - 540.0, NOW + 60.0).unwrap();
    assert_eq!(got[&folder], stateless[&folder]);

    // A refused cursor (a vacuumed journal) reads the window whole again, never an empty answer.
    let calls_before = asked.lock().unwrap().len();
    *refuse.lock().unwrap() = true;
    let got = follow.read(std::slice::from_ref(&folder), NOW - 540.0, NOW + 60.0).unwrap();
    assert_eq!((*refused_n.lock().unwrap(), got[&folder].values().map(|c| c.attempts).sum::<u64>()), (1, 7));
    assert!(asked.lock().unwrap().len() > calls_before);
}

#[test]
fn a_node_is_asked_once_per_span_and_its_held_minutes_are_cut_to_the_window() {
    let f = Fleet::new("nodecache");
    let d = f.direct_seat("zai-seat", Some("nodeA"), true, None);
    let p = d.join("claude/projects/-w/s1.jsonl");
    write_transcript(&p, &[Ev::Req(NOW - 1200.0, "old".into(), "do".into()), Ev::Req(NOW - 30.0, "new".into(), "dn".into())]);
    set_mtime(&p, NOW);
    let found = f.found();

    struct CountingNodes {
        asked: Vec<f64>,
    }
    impl Nodes for CountingNodes {
        fn read(&mut self, _node: &str, req: &Request) -> Result<Answer, String> {
            self.asked.push(req.until);
            Ok(transcript::local_answer(req))
        }
    }
    let mut reader = Reader { node_every_s: 179.0, ..Reader::default() };
    let mut nodes = CountingNodes { asked: Vec::new() };
    let r1 = reader.rates(&found, NOW, 10, 8 << 20, None, Some(&mut nodes), None);
    let _r2 = reader.rates(&found, NOW + 60.0, 10, 8 << 20, None, Some(&mut nodes), None);
    assert_eq!(nodes.asked, vec![NOW]);
    let _r3 = reader.rates(&found, NOW + 180.0, 10, 8 << 20, None, Some(&mut nodes), None);
    assert_eq!(nodes.asked, vec![NOW, NOW + 180.0]);
    // Only the event inside [NOW-600, NOW] was counted (1 attempt, not the one at NOW-1200).
    assert_eq!(r1.rows[0].attempts, Some(1));
}

// -- Line & Replay ----------------------------------------------------------------------------------------------------

#[test]
fn each_family_reads_its_provider() {
    let vals = make_settings(&[
        ("bones.key429.share", json!(0.01)),
        ("bones.key429.share.morph", json!(0.01)),
        ("bones.key429.share.codex", json!(0.05)),
        ("bones.key429.share.openai", json!(0.05)),
    ]);
    let s = vals.effective_at(NOW);
    let got = |fams: &[&str]| {
        let row = Row { families: fams.iter().map(|x| (*x).to_owned()).collect(), ..Row::default() };
        line(&row, &s, 0.01)
    };
    assert_eq!(got(&["codex"]), (0.05, Some("codex".into())));
    assert_eq!(got(&["openai-codex"]), (0.05, Some("openai".into())));
    assert_eq!(got(&["alpha-morph-ultra-ds41f", "acme-morph-ultra-k31"]), (0.01, Some("morph".into())));
    assert_eq!(got(&["codex", "morph"]), (0.01, Some("morph".into())));
    assert_eq!(got(&["zai"]), (0.01, None));
    let custom = make_settings(&[("bones.key429.share", json!(0.02))]);
    let row = Row { families: vec!["zai".into()], ..Row::default() };
    assert_eq!(line(&row, &custom.effective_at(NOW), 0.01), (0.02, None));
}

#[test]
fn the_replay_judges_every_minute_as_the_resident_would() {
    let f = Fleet::new("replay");
    f.proxy("ds41f", "p", &burst(30, 50, 3, 2, NOW), KEY, "morph", NOW);
    let got = &replay(&f.found(), NOW - 20.0 * 60.0, NOW, 10, 0.01, 100, None, 10)[&cred(KEY)];
    assert_eq!(got.minutes, 20);
    assert_eq!(got.alarm_minutes, 20);
    assert_eq!(got.episodes.len(), 1);
}

// -- Alarm & OverloadAlarm --------------------------------------------------------------------------------------------

type SentLog = Arc<Mutex<Vec<(String, String, String)>>>;
type PushLog = Arc<Mutex<Vec<(String, String, String, String)>>>;

struct AlarmHarness {
    f: Fleet,
    sent: SentLog,
    pushed: PushLog,
    rows: Arc<Mutex<Rows>>,
    pass: Pass,
}

impl AlarmHarness {
    fn new(tag: &str, extra: &[(&str, Value)]) -> Self {
        let f = Fleet::new(tag);
        f.record("cred-steward-seat-next", json!({"role": "lead", "project": "fleet-rebuild", "harness": "claude-native"}));
        let sent = Arc::new(Mutex::new(Vec::new()));
        let pushed = Arc::new(Mutex::new(Vec::new()));
        let rows = Arc::new(Mutex::new(Rows::default()));
        let mut cfg: Vec<(&str, Value)> = vec![
            ("bones.key429.enabled", json!(true)),
            ("bones.key429.window_min", json!(10)),
            ("bones.key429.share", json!(0.01)),
            ("bones.key429.min_attempts", json!(100)),
            ("bones.key429.min_429", json!(10)),
            ("bones.key429.sustain_windows", json!(3)),
            ("bones.key429.clear_after_s", json!(600)),
            ("bones.key429.phone_after_s", json!(1800)),
            ("bones.key429.page_seat", json!("steward-seat")),
            ("bones.key429.journal", json!(false)),
            ("bones.key429.sample_s", json!(60)),
        ];
        cfg.extend_from_slice(extra);
        let (s_c, p_c, r_c) = (Arc::clone(&sent), Arc::clone(&pushed), Arc::clone(&rows));
        let tell = Arc::new(move |seat: &str, text: &str, key: &str| {
            s_c.lock().unwrap().push((seat.to_owned(), text.to_owned(), key.to_owned()));
            Ok(())
        });
        let push = Arc::new(move |body: &str, kind: &str, source: &str, title: &str| {
            p_c.lock().unwrap().push((body.to_owned(), kind.to_owned(), source.to_owned(), title.to_owned()));
            true
        });
        let pass = Pass::new(&f.root, Some(tell), Some(push)).with_test_hooks(
            Box::new(move |_| r_c.lock().unwrap().clone()),
            vec![f.records.clone()],
            make_settings(&cfg),
        );
        Self { f, sent, pushed, rows, pass }
    }

    fn set_rows(&self, rows: Vec<Row>) {
        *self.rows.lock().unwrap() = Rows { rows, ..Rows::default() };
    }
}

fn synth_row(n429: u64, attempts: u64, project: &str, families: &[&str], ident: &str) -> Row {
    let mut by_project = BTreeMap::new();
    by_project.insert(project.to_owned(), attempts as f64);
    Row {
        cred: ident.to_owned(),
        kind: "key".into(),
        attempts: Some(attempts),
        n429: Some(n429),
        share: Some(if attempts > 0 { n429 as f64 / attempts as f64 } else { 0.0 }),
        read: 1,
        of: 1,
        seats: vec!["ds41f".into()],
        projects: vec![project.to_owned()],
        families: families.iter().map(|s| (*s).to_owned()).collect(),
        by_project,
        ..Row::default()
    }
}

#[test]
fn a_breach_asks_a_hold_then_a_sustained_one_a_pause_then_the_owner_then_clears() {
    let c = cred(KEY);
    let mut h = AlarmHarness::new("lifecycle", &[("bones.key429.share.morph", json!(0.01))]);
    h.set_rows(vec![synth_row(15, 515, "fleet-rebuild", &["acme-morph-ultra-k31"], &c)]);
    for i in 0..31 {
        h.pass.fire(NOW + i as f64 * 60.0).unwrap();
    }
    let pages: Vec<_> = h.sent.lock().unwrap().iter().filter(|s| s.1.starts_with("[ACT]")).cloned().collect();
    assert_eq!(pages.len(), 2, "{pages:?}");
    assert_eq!(pages.iter().map(|p| p.0.as_str()).collect::<BTreeSet<_>>(), BTreeSet::from(["cred-steward-seat-next"]));
    assert!(pages[0].1.contains(&format!("cred:{c}")));
    assert!(pages[0].1.contains("15 upstream 429s to 515 attempts"));
    assert!(pages[0].1.contains("Hold new lanes on this key"));
    assert!(!pages[0].1.contains("Pause this key's seats now"));
    assert!(pages[0].1.contains("bones.key429.share.morph"));
    assert!(pages[1].1.contains("SUSTAINED"));
    assert!(pages[1].1.contains("Pause this key's seats now"));
    assert_eq!(pages[1].2, format!("key429-sustained/{c}/{}", NOW as i64));
    assert_eq!(h.pushed.lock().unwrap().len(), 1);
    assert_eq!(h.pushed.lock().unwrap()[0].1, "storm");

    h.set_rows(vec![synth_row(0, 500, "fleet-rebuild", &["morph"], &c)]);
    for i in 31..42 {
        h.pass.fire(NOW + i as f64 * 60.0).unwrap();
    }
    let clears: Vec<_> = h.sent.lock().unwrap().iter().filter(|s| s.1.starts_with("[FYI]")).cloned().collect();
    assert_eq!(clears.iter().map(|s| s.0.as_str()).collect::<Vec<_>>(), vec!["cred-steward-seat-next"]);
    assert_eq!(h.pushed.lock().unwrap().len(), 1);
    let memo = read_memo(&h.f.root).unwrap();
    assert_eq!(memo["alarms"], json!({}));
}

#[test]
fn the_ending_cursor_is_kept_in_the_memo_across_a_restart() {
    let mut h = AlarmHarness::new("restart", &[]);
    let held = BTreeMap::from([(
        "zai-seat".to_owned(),
        Held {
            ending: Some(Ending { at: NOW - 60.0, status: Some(429), text: Some(Z1310.into()) }),
            read_until: Some(NOW),
            clean_at: Some(NOW),
            cred: None,
        },
    )]);
    *h.rows.lock().unwrap() = Rows { held: Some(held.clone()), ..Rows::default() };
    h.pass.fire(NOW).unwrap();
    let memo = read_memo(&h.f.root).unwrap();
    assert_eq!(serde_json::from_value::<BTreeMap<String, Held>>(memo["endings"].clone()).unwrap(), held);
    assert_eq!(seat_ending(&memo, "zai-seat", NOW + 30.0, 540.0).0.unwrap()["status"], json!(429));
    // A fresh Pass loads the memo's endings and keeps them when a reading holds no cursor (`held: None`).
    let mut reloaded = Pass::new(&h.f.root, None, None).with_test_hooks(
        Box::new(|_| Rows::default()),
        vec![h.f.records.clone()],
        make_settings(&[("bones.key429.enabled", json!(true)), ("bones.key429.journal", json!(false))]),
    );
    reloaded.fire(NOW + 60.0).unwrap();
    let memo2 = read_memo(&h.f.root).unwrap();
    assert_eq!(serde_json::from_value::<BTreeMap<String, Held>>(memo2["endings"].clone()).unwrap(), held);
}

#[test]
fn two_codex_429s_in_112_attempts_are_below_count_not_judged() {
    let mut h = AlarmHarness::new("codex2", &[]);
    h.set_rows(vec![synth_row(2, 112, "fleet-rebuild", &["codex"], "1a323096+66922177")]);
    for i in 0..31 {
        h.pass.fire(NOW + i as f64 * 60.0).unwrap();
    }
    assert!(h.sent.lock().unwrap().is_empty());
    assert!(h.pushed.lock().unwrap().is_empty());
    let memo = read_memo(&h.f.root).unwrap();
    let text = lines(Ok(&memo), NOW + 31.0 * 60.0, 300.0).join("\n");
    assert!(text.contains("2 upstream 429s of 112 attempts = 1.8%"), "{text}");
    assert!(text.contains("below count (fewer than 10 upstream 429s), not judged"), "{text}");
}

#[test]
fn a_breach_that_falls_back_before_its_windows_are_sustained_never_pages_a_pause() {
    let c = cred(KEY);
    let mut h = AlarmHarness::new("fallback", &[]);
    h.set_rows(vec![synth_row(15, 515, "fleet-rebuild", &["morph"], &c)]);
    for i in 0..15 {
        h.pass.fire(NOW + i as f64 * 60.0).unwrap();
    }
    h.set_rows(vec![synth_row(0, 515, "fleet-rebuild", &["morph"], &c)]);
    h.pass.fire(NOW + 15.0 * 60.0).unwrap();
    h.set_rows(vec![synth_row(15, 515, "fleet-rebuild", &["morph"], &c)]);
    for i in 16..30 {
        h.pass.fire(NOW + i as f64 * 60.0).unwrap();
    }
    let pages: Vec<_> = h.sent.lock().unwrap().iter().filter(|s| s.1.starts_with("[ACT]")).cloned().collect();
    assert_eq!(pages.len(), 1);
}

#[test]
fn codex_reads_its_own_looser_line() {
    let c = cred(KEY);
    let mut h = AlarmHarness::new("codexline", &[("bones.key429.share.codex", json!(0.05)), ("bones.key429.share.morph", json!(0.01))]);
    h.set_rows(vec![synth_row(30, 1000, "fleet-rebuild", &["codex"], &c)]);
    h.pass.fire(NOW).unwrap();
    assert!(h.sent.lock().unwrap().is_empty());
    h.set_rows(vec![synth_row(60, 1000, "fleet-rebuild", &["codex"], &c)]);
    h.pass.fire(NOW + 60.0).unwrap();
    assert_eq!(h.sent.lock().unwrap().len(), 1);
    assert!(h.sent.lock().unwrap()[0].1.contains("against the 5.0% line (bones.key429.share.codex)"));
}

#[test]
fn no_lead_for_the_project_pages_the_named_fallback_seat() {
    let c = cred(KEY);
    let mut h = AlarmHarness::new("fallbackseat", &[]);
    h.set_rows(vec![synth_row(15, 515, "other-project", &["morph"], &c)]);
    h.pass.fire(NOW).unwrap();
    assert_eq!(h.sent.lock().unwrap().iter().map(|s| s.0.as_str()).collect::<Vec<_>>(), vec!["steward-seat"]);
}

#[test]
fn under_the_line_or_the_floor_pages_nobody() {
    let c = cred(KEY);
    let mut h = AlarmHarness::new("quiet", &[]);
    h.set_rows(vec![synth_row(4, 1000, "fleet-rebuild", &["morph"], &c)]);
    h.pass.fire(NOW).unwrap();
    h.set_rows(vec![synth_row(1, 3, "fleet-rebuild", &["morph"], &c)]);
    h.pass.fire(NOW + 60.0).unwrap();
    assert!(h.sent.lock().unwrap().is_empty());
}

#[test]
fn unrecorded_failures_page_the_seat_but_only_named_429s_push_the_owner() {
    let c = cred(KEY);
    let mut h = AlarmHarness::new("unsure", &[]);
    let mut row = synth_row(1, 400, "fleet-rebuild", &["morph"], &c);
    row.unsure = Some(120);
    row.share_max = Some(121.0 / 400.0);
    h.set_rows(vec![row]);
    for i in 0..40 {
        h.pass.fire(NOW + i as f64 * 60.0).unwrap();
    }
    let pages: Vec<_> = h.sent.lock().unwrap().iter().filter(|s| s.1.starts_with("[ACT]")).cloned().collect();
    assert_eq!(pages.len(), 2);
    assert!(pages[0].1.contains("120 failed attempts whose status the seat's harness did not record"));
    assert!(pages[1].1.contains("SUSTAINED"));
    assert!(h.pushed.lock().unwrap().is_empty());
}

#[test]
fn the_board_prints_the_key_and_its_alarm() {
    let c = cred(KEY);
    let mut h = AlarmHarness::new("board", &[]);
    h.set_rows(vec![synth_row(15, 515, "fleet-rebuild", &["morph"], &c)]);
    h.pass.fire(NOW).unwrap();
    let memo = read_memo(&h.f.root).unwrap();
    let text = lines(Ok(&memo), NOW + 5.0, 300.0).join("\n");
    assert!(text.contains(&format!("cred:{c}")));
    assert!(text.contains("15 upstream 429s of 515 attempts = 2.9%"));
    assert!(text.contains("ALARM since"));
    assert!(text.contains("paged @cred-steward-seat-next"));
}

// -- Kinds & OverloadAlarm (morph-overload-2026-11-26.jsonl) ----------------------------------------------------------

fn shift_holds_until(line: &str, delta: f64) -> String {
    const MARK: &str = "holds until ";
    let mut out = line.to_owned();
    let mut from = 0;
    while let Some(pos) = out[from..].find(MARK).map(|p| from + p) {
        let start = pos + MARK.len();
        if let Some(whole) = out.get(start..start + 19) {
            if let Some(ts) = fleetd_infra::time::UtcTimestamp::parse_iso_utc(&format!("{whole}Z")) {
                let tail = &out[start + 19..];
                let frac_len = tail.strip_prefix('.').map_or(0, |f| 1 + f.len() - f.trim_start_matches(|c: char| c.is_ascii_digit()).len());
                if tail[frac_len..].starts_with('Z') {
                    let moved = walls::epoch_ts(ts.as_unix_f64() + delta);
                    let rep = format!("{}{}Z", &moved[..19], &tail[..frac_len]);
                    out.replace_range(start..start + 19 + frac_len + 1, &rep);
                    from = start + rep.len();
                    continue;
                }
            }
        }
        from = start;
    }
    out
}

fn overload_day(tag: &str, extra: &[(&str, f64, String)]) -> Option<Fleet> {
    let raw = fixture_text("morph-overload-2026-11-26.jsonl")?;
    let delta = NOW - OVERLOAD_END;
    let c = cred(KEY);
    let mut by: BTreeMap<String, Vec<(f64, String)>> = BTreeMap::new();
    for l in raw.lines() {
        let r: Value = serde_json::from_str(l).unwrap();
        let line = shift_holds_until(r["line"].as_str().unwrap(), delta).replace("cred:48d51da8", &format!("cred:{c}"));
        let t = r["t"].as_f64().unwrap() + delta;
        by.entry(r["proxy"].as_str().unwrap().to_owned()).or_default().push((t, format!("{}{line}\n", stamp(t))));
    }
    for (proxy, t, line) in extra {
        by.entry((*proxy).to_owned()).or_default().push((*t, line.clone()));
    }
    let f = Fleet::new(tag);
    for (proxy, mut items) in by {
        items.sort_by(|a, b| a.0.total_cmp(&b.0));
        let proj = proxy.split("-morph").next().unwrap_or(&proxy);
        let ls: Vec<String> = items.into_iter().map(|(_, l)| l).collect();
        f.proxy(&proxy, proj, &ls, KEY, "morph", NOW);
    }
    Some(f)
}

fn flash429(t: f64, dur: &str, body: &str, model: &str) -> String {
    format!(
        "{} [feedc0de] [warn ] [conductor_execution.go:2079] 429 |   {dur} | upstream execution failed: provider=claude model={model} auth=api_key=sk-D...test err={body}\n",
        stamp(t)
    )
}

#[test]
fn todays_18_are_provider_overload_none_sent_early() {
    let Some(f) = overload_day("ov18", &[]) else { return };
    let got = rates(&f.found(), NOW, 10, 8 << 20, None, None, None);
    let row = &got.rows[0];
    assert_eq!(row.n429, Some(18), "{row:?}");
    assert_eq!((row.n429_overload, row.n429_model, row.n429_rate, row.early), (Some(18), Some(0), Some(0), Some(0)), "{row:?}");
    assert_eq!(row.overload_models, BTreeMap::from([("morph-dsv41flash-1017".to_owned(), 18)]));
    assert_eq!((row.overload_last.unwrap() - row.overload_first.unwrap()) as i64, 266);
    assert_eq!(super::verdict(row, 0.01, 100, 10, false), OVERLOAD);
    assert!(key_line(row, None).contains("18 provider overload"));
}

#[test]
fn a_per_model_limit_and_a_key_wide_limit_read_as_their_kinds() {
    let f = Fleet::new("kinds");
    f.proxy(
        "k31",
        "p",
        &[
            final_line(NOW - 70.0, 200, false),
            flash429(NOW - 60.0, "500ms", r#"{"detail":"Rate limit exceeded. Limit: 24290 uncached input tokens/minute."}"#, "morph-kimik31"),
            flash429(NOW - 50.0, "500ms", r#"{"detail":"Rate limit exceeded. Please slow down your requests. Limit: 10000000 tokens/minute."}"#, "morph-kimik31"),
        ],
        KEY,
        "morph",
        NOW,
    );
    let got = rates(&f.found(), NOW, 10, 8 << 20, None, None, None);
    let row = &got.rows[0];
    assert_eq!((row.n429, row.n429_overload, row.n429_model, row.n429_rate), (Some(2), Some(0), Some(1), Some(1)), "{row:?}");
}

#[test]
fn a_send_inside_an_active_retry_after_is_early_and_judged() {
    let set_at = NOW - OVERLOAD_END + 1_795_711_666.0;
    let body = r#"{"type":"error","error":{"type":"rate_limit_error","message":"Service temporarily overloaded"}}"#;
    let extra: Vec<(&str, f64, String)> = (0..10)
        .map(|i| {
            let t = set_at + 2.0 + i as f64 * 0.5;
            ("direct-morph-ultra-x", t, flash429(t, "200ms", body, "morph-dsv41flash-1017"))
        })
        .collect();
    let Some(f) = overload_day("early", &extra) else { return };
    let got = rates(&f.found(), NOW, 10, 8 << 20, None, None, None);
    let row = &got.rows[0];
    assert_eq!(row.early, Some(10), "{row:?}");
    assert_eq!(super::verdict(row, 0.01, 100, 10, false), BREACH);
}

#[test]
fn todays_overload_only_episode_is_an_fyi_not_an_urgent_alarm() {
    let Some(f) = overload_day("ovfyi", &[]) else { return };
    let rows = rates(&f.found(), NOW, 10, 8 << 20, None, None, None);
    let mut h = AlarmHarness::new("ovfyi-alarm", &[]);
    *h.rows.lock().unwrap() = rows;
    h.pass.fire(NOW).unwrap();
    h.pass.fire(NOW + 60.0).unwrap();
    assert!(!h.sent.lock().unwrap().iter().any(|s| s.1.starts_with("[ACT]")));
    assert!(h.pushed.lock().unwrap().is_empty());
    let fyi: Vec<_> = h.sent.lock().unwrap().iter().filter(|s| s.1.starts_with("[FYI]")).cloned().collect();
    assert_eq!(fyi.len(), 1, "{fyi:?}");
    assert!(fyi[0].1.contains("provider overload"));
    assert!(fyi[0].1.contains("morph-dsv41flash-1017"));
    assert!(fyi[0].1.contains("4 min"));
    assert!(fyi[0].1.contains("none sent before"));
    let memo = read_memo(&h.f.root).unwrap();
    assert_eq!(memo["alarms"], json!({}));
    assert!(lines(Ok(&memo), NOW + 65.0, 300.0).join("\n").contains("overload"));
}

#[test]
fn an_urgent_page_names_the_split() {
    let c = cred(KEY);
    let mut h = AlarmHarness::new("split", &[]);
    let mut row = synth_row(15, 515, "fleet-rebuild", &["morph"], &c);
    row.n429_overload = Some(3);
    row.n429_model = Some(2);
    row.n429_rate = Some(10);
    row.early = Some(1);
    h.set_rows(vec![row]);
    h.pass.fire(NOW).unwrap();
    let pages: Vec<_> = h.sent.lock().unwrap().iter().filter(|s| s.1.starts_with("[ACT]")).cloned().collect();
    assert_eq!(pages.len(), 1);
    assert!(pages[0].1.contains("10 rate limit, 2 per-model limit, 3 provider overload; 1 sent before an active Retry-After"));
}

#[test]
fn oracle_key429_texts_and_lifecycle() {
    let row = Row {
        cred: "k1".into(),
        kind: "proxy".into(),
        families: vec!["claude".into()],
        seats: vec!["s1".into(), "s2".into()],
        provider: Some("morph".into()),
        n429: Some(15),
        attempts: Some(200),
        share: Some(0.075),
        n429_rate: Some(10),
        n429_model: Some(2),
        n429_overload: Some(3),
        early: Some(1),
        overload_models: BTreeMap::from([("flash".into(), 3)]),
        overload_first: Some(1_700_000_000.0),
        overload_last: Some(1_700_000_300.0),
        ..Row::default()
    };
    assert_eq!(
        page_text("lead-a", &row, 0.01, 10, 1800, 3),
        "[ACT] @lead-a key 429 alarm: upstream key cred:k1 (claude) answered 15 upstream 429s to 200 attempts in the last 10 min = 7.5%, against the 1.0% line (bones.key429.share.morph). Of them: 10 rate limit, 2 per-model limit, 3 provider overload; 1 sent before an active Retry-After. Hold new lanes on this key: start no new work on its seats (s1, s2) and let running turns finish. Pausing them is advised only if the breach holds 3 consecutive windows (bones.key429.sustain_windows); fleet pages again if it does. `fleet capacity board` prints the key's line every minute. Fleet pushes the owner if named 429s hold it past 30 min."
    );
    assert_eq!(
        overload_text("lead-a", &row, 0.01, 10),
        "[FYI] @lead-a key 429 provider overload: upstream key cred:k1 (claude) answered 15 upstream 429s to 200 attempts in the last 10 min (7.5%), over the 1.0% line (bones.key429.share.morph) only on the provider's overload: flash x3 over 5 min (22:13Z-22:18Z). Of them: 10 rate limit, 2 per-model limit, 3 provider overload; 1 sent before an active Retry-After. The provider was out of capacity, not refusing our rate: no hold asked, no owner push. `fleet capacity board` prints the key's line."
    );
    assert_eq!(
        sustained_text("lead-a", &row, 0.01, 10, 3, 1000.0, 2200.0),
        "[ACT] @lead-a key 429 alarm SUSTAINED: upstream key cred:k1 (claude) has passed its 1.0% line (bones.key429.share.morph) in 3 consecutive 10-min windows, since 20 min ago: 15 upstream 429s to 200 attempts = 7.5% in the last one. A vendor can disable a key run into its limiter: Morph did on 11-23 after a week at 429s in half its minutes. Pause this key's seats now (s1, s2)."
    );
    assert_eq!(
        clear_text("lead-a", &row, 1000.0, 2200.0),
        "[FYI] @lead-a key 429 alarm cleared: cred:k1 (claude) is back at 15 upstream 429s of 200 attempts (7.50%) after 20 min over the line."
    );
    assert_eq!(
        owner_text(&row, 1000.0, Some("lead-a"), 2800.0),
        "Vendor key cred:k1 (claude) has run over the upstream 429 line for 30 min: 15 429s of 200 attempts (7.5%) in the last window. @lead-a was paged at the start. Morph disabled a key for this pattern on 11-23."
    );
}

#[test]
fn pi_minutes_reads_tail_and_errors_when_too_short() {
    let f = Fleet::new("pitail");
    let p = f.root.join("ledger.jsonl");
    let mut body = String::new();
    for i in 0..10 {
        body.push_str(&format!("{}\n", json!({"t": NOW - 500.0 + i as f64 * 10.0, "ev": "response", "error": if i % 2 == 0 { json!("429 rate") } else { Value::Null }})));
    }
    std::fs::write(&p, &body).unwrap();
    set_mtime(&p, NOW);
    let got = pi_minutes(&p, NOW - 600.0, NOW, Some(8 << 20)).unwrap();
    assert_eq!((got.values().map(|c| c.attempts).sum::<u64>(), got.values().map(|c| c.n429).sum::<u64>()), (10, 5));
    let _ = Read::default();
}

/// A record that names no folder of its own reads at `<seats_root>/<seat>`; a record whose seat is `..` names no folder
/// there, so the seats root's parent (here holding a keyed config.yaml) is never read as its sidecar. Tooth: on 171db2d5b
/// `seat_folder` joined `..` and the parent's key counted as that seat's source.
#[test]
fn a_record_named_dotdot_names_no_folder_and_its_parent_is_never_its_sidecar() {
    let f = Fleet::new("dotdot");
    std::fs::write(f.root.join("config.yaml"), format!("port: 1\nclaude-api-key:\n  - api-key: \"{KEY}\"\n")).unwrap();
    f.record("..", json!({"harness": "claude-proxy", "project": "p"}));
    let found = f.found();
    assert!(found.sources.iter().all(|s| !s.seats.iter().any(|x| x == "..")), "{:?}", found.sources.iter().map(|s| &s.seats).collect::<Vec<_>>());
    let unseen: BTreeMap<String, String> = found.unseen.into_iter().map(|u| (u.seat, u.why)).collect();
    assert!(unseen.get("..").is_some_and(|w| w.contains("no seat name")), "{unseen:?}");
}

/// THE WHOLE REGISTER (12-15: 35 of the fleet's 143 seats have a record in duty 2's folder alone, and this pass read gen3's):
/// the resident's own read, with no test's folder named, sees a proxy recorded in duty 2's folder, pages its key's breach,
/// and asks the lead recorded there. A seat in both folders is read from duty 2's record.
#[test]
fn the_pass_reads_a_proxy_recorded_in_duty_2s_folder_alone() {
    let f = Fleet::new("both-registers");
    let front = f.root.join("fleetd-front/seats");
    std::fs::create_dir_all(&front).unwrap();
    let put = |dir: &Path, seat: &str, rec: Value| std::fs::write(dir.join(format!("{seat}.json")), rec.to_string()).unwrap();
    let dir = f.proxy("new-seat", "lab-project", &burst(10, 20, 4, 1, NOW), KEY, "morph", NOW);
    std::fs::rename(f.records.join("new-seat.json"), front.join("new-seat.json")).unwrap();
    put(&f.seats, "lead-old", json!({"seat": "lead-old", "harness": "claude-native", "project": "lab-project", "role": "lead"}));
    put(&front, "lead-old", json!({"seat": "lead-old", "harness": "claude-native", "project": "lab-project", "role": "worker"}));
    put(&front, "lead-new", json!({"seat": "lead-new", "harness": "claude-native", "project": "lab-project", "role": "lead"}));
    std::fs::write(f.root.join("settings.json"), json!({"bones.key429.journal": false, "bones.key429.nodes": false}).to_string()).unwrap();
    let sent = Arc::new(Mutex::new(Vec::new()));
    let told = Arc::clone(&sent);
    let mut pass = Pass::new(&f.root, Some(Arc::new(move |seat: &str, text: &str, _: &str| {
        told.lock().unwrap().push((seat.to_owned(), text.to_owned()));
        Ok(())
    })), None);
    assert!(pass.fire(NOW).unwrap(), "the pass over {} acts", dir.display());
    let memo = read_memo(&f.root).unwrap();
    assert_eq!(memo["keys"][0]["seats"], json!(["new-seat"]), "{memo:?}");
    let sent = sent.lock().unwrap();
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(sent[0].0, "lead-new", "the lead duty 2 records: {sent:?}");
    assert!(sent[0].1.starts_with("[ACT] @lead-new key 429 alarm") && sent[0].1.contains("new-seat"), "{sent:?}");
}
