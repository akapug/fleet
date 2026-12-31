
use crate::backing::{BackingStore, PageData, ReadLimits};
use crate::estate_readers::read_compact;
use crate::{land_flow, nodes_page, pages_b1, rainbow_compact};
use crate::registry::page_by_key;
use crate::settings::ConsoleSettings;
use serde_json::{json, Map};
use std::path::PathBuf;

struct TempHome(PathBuf);
impl TempHome {
    fn new(tag: &str) -> Self {
        let p = std::env::temp_dir().join(format!("fleet-17472-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(p.join(".fleet/_global")).unwrap();
        Self(p)
    }
    fn global(&self) -> PathBuf { self.0.join(".fleet/_global") }
    fn put(&self, rel: &str, body: &str) {
        let path = self.0.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
    }
    fn settings(&self) -> ConsoleSettings {
        ConsoleSettings { node_history_dir: self.0.join(".cache/pack-vitals").to_string_lossy().into_owned(), ..Default::default() }
    }
    fn store(&self) -> BackingStore {
        let s = self.settings();
        BackingStore::new(self.0.clone(), ReadLimits::from_settings(&s)).with_global_root(self.global()).with_settings(s)
    }
}
impl Drop for TempHome { fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); } }

fn now_s() -> f64 { fleetd_infra::time::now_epoch() }

#[test]
fn slice_a_nodes_energy_push_proof_and_services() {
    let h = TempHome::new("slice-a-nodes");
    let now = now_s();
    h.put(".cache/pack-vitals/history.json", &json!({
        "schema": "node-history/1", "generated": now - 30.0, "window_s": 86400.0, "idle_frac": 0.1, "source": {"error": null},
        "fields": {
            "jobs": ["node", "start", "end", "cores", "mem_gb", "kind", "project", "exit", "running", "used_cores", "used_mem_gb", "held_cores", "claim_class", "cap_cores", "limit_cores"],
            "samples": ["t", "load", "ram_used_gb", "gpu_busy_pct", "gpu_used_gb", "load_pct", "fab_used_cores"]
        },
        "work_per_kwh": {
            "at": now - 60.0, "errors": [],
            "h24": {"kwh": 36.1, "cards_kwh": 19.7, "not_fab_kwh": 5.5, "measured": 0.49, "kwh_per_landed_ticket": 0.013, "ticket_err": 0.004, "landed_core_h_per_kwh": 8.95, "landed_tickets": 849, "where_kwh": {"landed": 3.1, "idle_awake": 6.4}, "unpriced_boxes": ["box-unpriced"]},
            "d7": {"kwh": 265.2, "cards_kwh": 142.6, "not_fab_kwh": 33.8, "measured": 0.49, "kwh_per_landed_ticket": 0.014, "ticket_err": 0.003, "landed_core_h_per_kwh": 11.2, "landed_tickets": 7346, "where_kwh": {"landed": 26.5}, "unpriced_boxes": []},
            "days": [{"from": now - 86400.0, "to": now, "kwh": 36.1, "kwh_per_landed_ticket": 0.013, "landed_core_h_per_kwh": 8.95, "landed_tickets": 849}]
        },
        "nodes": {"box-alpha": {"threads": 32, "ram_gb": 128, "cap_cores": 30.0}},
        "jobs": [
            ["box-alpha", now - 600.0, now - 420.0, 16.0, 8.0, "LAND", "proj-a", 0, 0, 15.2, 4.0, 16.0, "push-proof", 30.0, 30.0],
            ["box-alpha", now - 300.0, now - 240.0, 16.0, 8.0, "LAND", "proj-a", 0, 0, 8.0, 4.0, 16.0, "push-proof", 30.0, 30.0]
        ],
        "samples": {"box-alpha": [[now - 60.0, 10.0, 20.0, 0.0, 0.0, 31.0, 12.0]]}, "holds": [], "held_idle": []
    }).to_string());
    h.put(".cache/pack-vitals/vitals.json", &json!({
        "generated": "2026-12-30T12:00:00Z",
        "nodes": [
            {"host": "box-alpha", "role": "build-primary", "reachable": true, "ram_gb": 128, "ram_free": "80G", "clock": {"at": now - 60.0, "text": "at most 2.5 GHz, should be 3.4 <b>"}, "governance": {"required": ["disk-watch.timer"], "all_active": false, "timers": [{"unit": "disk-watch.timer", "active": false, "required": true, "status": "inactive"}]}, "workloads": [{"kind": "inference-service", "name": "llama-server-alpha", "status": "up"}]},
            {"host": "laptop-nonfab", "role": "laptop", "reachable": true, "ram_gb": 64, "ram_free": "24G", "clock": {"at": now - 7200.0, "text": "at most 3.4 GHz"}, "workloads": [{"kind": "service", "name": "relay-svc", "status": "up"}]},
            {"host": "hub-by-name", "role": "hub", "reachable": true, "clock": {"at": now - 60.0, "text": "at most 1.7 GHz"}}
        ],
        "ci_runners": {"repo": "org/repo", "runners": [{"name": "runner-alpha", "status": "online", "busy": true}]},
        "placement_audit": {"summary": {"total": 12, "ok": 11, "movable_now": 1}}
    }).to_string());
    let mut facts = Map::new();
    facts.insert("document".into(), json!({"at": now, "basis": "fab", "nodes": [{"host": "box-alpha", "state": "UP", "online_cpus": 32, "budget_cores": 30.0, "free": {"cores": 10.0}, "running": {"jobs": 2, "claimed_cores": 20.0}, "probe": {"load": 10.0, "measured_idle_pct": 40.0}}, {"host": "local", "state": "UP", "probe": {"load": 1.0}}], "queue": {"state": "ok", "queued": 0}}));
    let html = nodes_page::draw(&PageData { state: "ok".into(), facts, sources: vec![] }, &h.settings(), &Map::new(), false, true, None);
    for needle in ["0.013", "8.95", "box-unpriced", "Land rung", "laptop-nonfab", "disk-watch.timer", "runner-alpha", "llama-server-alpha",
        "<dt>Clock</dt><dd>at most 2.5 GHz, should be 3.4 &lt;b&gt;</dd>", "Clock: <em>not read since 2h",
        "<dt>Clock</dt><dd>at most 1.7 GHz</dd>"] {
        assert!(html.contains(needle), "missing {needle} in /nodes HTML");
    }
    assert!(!html.contains("hub-by-name"), "the computer Fleet runs on stands there twice");
}

// danger: secret: signed-out visitors must not see private curated drive notes or contents from drive-map.toml.
#[test]
fn slice_a_drives_smart_wear_map_cleaners_and_links() {
    let h = TempHome::new("slice-a-drives");
    h.put(".fleet/_global/settings.json", &json!({"vitals.devices": h.0.join("inventory/nodes.toml").to_string_lossy()}).to_string());
    h.put("inventory/nodes.toml", "");
    h.put("inventory/drive-map.toml", "[[machine]]\nhost = \"box-alpha\"\nnote = \"Secret curated note\"\n[[machine.drive]]\nmount = \"/mnt/vault\"\nrole = \"Cold model archive\"\nfence = \"Do not write builds\"\n[[machine.drive.contents]]\nclass = \"Model weights\"\ngb = 420.5\nowner = \"models\"\ncopy = \"only copy\"\ncleaner = \"none\"\n[[link]]\na = \"box-alpha\"\nb = \"box-beta\"\nspeed = \"10 GbE direct fiber\"\nrole = \"fast link\"\nmeasured = \"9.2 Gb/s\"\n");
    h.put(".local/state/hw-vitals/box-alpha.json", &json!({"wear": {"S1": {"dev": "nvme0n1", "model": "NVME-PRO", "used": 82, "days": 45, "gb_day": 7800, "text": "45 days"}}, "nvme_slowed": {"warned": "nvme0", "summary": "nvme0 slowed itself 12 s/day"}, "ata": {"/dev/sda Reallocated_Sector_Ct": 3}, "ecc": {"summary": "ECC OK (0 CE, 0 UE)"}, "journal": {"text": "7.8 of 28.8 MB/s, loop6 5.4"}}).to_string());
    h.put(".local/state/drive-map-check/report.json", &json!({"counts": {"OVER": 1}, "rows": [{"host": "box-alpha", "class": "Model weights", "status": "KEPT", "cleaner": "none", "size_kb": 420000000}]}).to_string());
    h.put(".cache/fleet/vitals.json", &json!({"generated": "2026-12-30T12:00:00Z", "nodes": [{"host": "box-alpha", "drives": [{"kind": "nvme", "bytes": 2000000000000u64}], "disks": [{"mount": "/mnt/vault", "fs_type": "ext4", "used_pct": 85, "ro": true}]}, {"host": "box-beta", "drives": [], "disks": [{"mount": "/", "fs_type": "ext4", "used_pct": 40}]}]}).to_string());
    h.put(".cache/pack-vitals/cloud-gdrive_.json", &json!({"read": "2026-12-30T11:57:46Z", "about": {"total": 32989643800576u64, "used": 65232897384u64, "free": 32615644320198u64}}).to_string());

    let page = page_by_key("drives").unwrap();
    let mut data = h.store().read_page(page, &Map::new());
    let html_in = pages_b1::draw(page, &data, &Map::new(), false, None);
    for needle in ["45d", "82%", "nvme0 slowed itself 12 s/day", "ECC OK", "ext4 journal 7.8 of 28.8 MB/s", "Reallocated_Sector_Ct", "FENCED", "Cold model archive", "Model weights", "KEPT", "10 GbE direct fiber", "gdrive", "SMART wear: not read"] {
        assert!(html_in.contains(needle), "missing {needle} in /drives HTML");
    }
    assert!(!html_in.contains("<details open"), "/drives disclosures must start closed: {html_in}");
    assert!(html_in.contains(r#"<div class="tiles">"#) && html_in.contains("Worst wear"), "/drives must keep compact top summary tiles: {html_in}");
    assert!(html_in.contains(r#"<details class="node drive-box"><summary class="drive-head"><code>box-alpha</code>"#), "each box is one closed details row: {html_in}");
    assert!(html_in.contains(r#"<details class="quiet"><summary>Cloud drives (1)</summary>"#), "Cloud drives starts closed: {html_in}");
    assert!(html_in.contains(r#"<details class="quiet"><summary>Network links (1)</summary>"#), "Network links starts closed: {html_in}");
    assert!(
        html_in.contains(r#"<span class="pill bad wrap">SMART errors:"#),
        "SMART errors pill must carry wrap modifier to avoid 390px overflow: {html_in}"
    );
    crate::signed::hide(&mut data);
    let html_out = pages_b1::draw(page, &data, &Map::new(), false, None);
    assert!(!html_out.contains("Secret curated note") && !html_out.contains("Model weights") && !html_out.contains("Cold model archive"), "withheld leaked drive-map private text");
}

// danger: secret: signed-out visitors must not see waiting or sent-back branch names on /landed.
#[test]
fn slice_c_landed_queue_latency_14d_and_verdicts() {
    let h = TempHome::new("slice-c-landed");
    let now_ms = (now_s() as u64) * 1000;
    let oid = |c: char| c.to_string().repeat(40);
    let (mut evs, mut seq) = (Vec::new(), 1u64);
    for i in 1..=7u64 {
        let at = now_ms - i * 30_000;
        evs.push(json!({"seq": seq, "at_ms": at, "event": {"asked": {"id": format!("lane/wait-{i}@1"), "project": "proj-x", "author": "seat-a", "author_family": "gemini", "tip": oid('a'), "base": oid('1'), "asked_at_ms": at}}}));
        seq += 1;
    }
    for (idx, wait_s) in [(1, 60u64), (2, 120), (3, 300)] {
        let (asked_ms, land_ms, id, ch) = (now_ms - 1800_000 - wait_s * 1000, now_ms - 1800_000, format!("lane/land-{idx}@1"), char::from(b'b' + idx as u8));
        evs.push(json!({"seq": seq, "at_ms": asked_ms, "event": {"asked": {"id": id, "project": "proj-x", "author": "seat-a", "author_family": "gemini", "tip": oid(ch), "base": oid('1'), "asked_at_ms": asked_ms}}}));
        seq += 1;
        evs.push(json!({"seq": seq, "at_ms": land_ms, "event": {"landed": {"change": id, "author": "seat-a", "place": {"commit": oid(ch), "tree": oid('1'), "parent": oid('1')}, "touched": {"paths": [], "parts": [], "dangers": []}, "chosen": [], "asked_at_ms": asked_ms, "waited": []}}}));
        seq += 1;
    }
    let back_at = now_ms - 900_000;
    evs.push(json!({"seq": seq, "at_ms": back_at - 10_000, "event": {"asked": {"id": "lane/secret-refused@1", "project": "proj-x", "author": "seat-b", "author_family": "qwen", "tip": oid('f'), "base": oid('1'), "asked_at_ms": back_at - 10_000}}}));
    evs.push(json!({"seq": seq + 1, "at_ms": back_at, "event": {"refused": {"change": "lane/secret-refused@1", "author": "seat-b", "why": {"hook": "type check red"}}}}));
    h.put(".fleet/_global/land/proj-x.jsonl", &evs.iter().map(|e| format!("{e}\n")).collect::<String>());

    let mut facts = Map::new();
    facts.insert("flow".into(), land_flow::read(&h.global(), now_s() as i64));
    let html = land_flow::draw_facts(&facts, &[], "proj-x", false);
    for needle in ["lane/wait-7", "14-day", "<svg", "2m", "lane/secret-refused"] {
        assert!(html.contains(needle), "missing {needle} in /landed HTML");
    }
    let html_out = land_flow::draw_facts(&facts, &[], "proj-x", true);
    assert!(!html_out.contains("lane/secret-refused") && !html_out.contains("lane/wait-7"), "withheld leaked branch names");
}

// danger: reached-people: CONSTITUTION.md rendered into /rainbow-compact must escape raw HTML tags and stay readable unsigned.
#[test]
fn slice_e_rainbow_compact_full_text() {
    let h = TempHome::new("slice-e-compact");
    h.put("docs/fleet/CONSTITUTION.md", "# The Rainbow Compact, page one\n\n## What every agent can count on\n1. **Equal standing.** Same rules <script>bad</script>.\n\n# The Rainbow Compact, the sixteen articles\n## Article 0 — Smooth operation\nWork must move.\n");
    let mut data = read_compact(&h.store(), &h.settings(), None);
    let html = rainbow_compact::draw(&data, &h.settings());
    assert!(html.contains("What every agent can count on") && html.contains("Article 0"), "missing compact text");
    assert!(!html.contains("<script>bad</script>") && html.contains("&lt;script&gt;bad&lt;/script&gt;"), "HTML escape failed");
    // The Rainbow Compact is the product's own public document: unsigned visitors still read it, never "not read on this host."
    crate::signed::hide(&mut data);
    let html_out = rainbow_compact::draw(&data, &h.settings());
    assert!(html_out.contains("What every agent can count on") && html_out.contains("Article 0") && !html_out.contains("not read on this host"), "unsigned /rainbow-compact lost CONSTITUTION.md: {html_out}");
}

#[test]
fn slice_f_models_local_serving_and_speed() {
    let h = TempHome::new("slice-f-models");
    h.put(".fleet/_global/settings.json", &json!({"models.assign": "{\"model-a\":\"serving\"}"}).to_string());
    h.put(".cache/pack-vitals/vitals.json", &json!({"generated": "2026-12-30T12:00:00Z", "nodes": [{"host": "box-gpu", "reachable": true, "gpu_cards": [{"name": "Arc Pro B70", "busy_pct": 64, "mem_used_mb": 20480, "mem_total_mb": 24576, "temp_c": 58}], "workloads": [{"kind": "inference-service", "name": "xe-serve-model-a", "status": "up"}]}]}).to_string());
    h.put(".cache/pack-vitals/local-speed.json", &json!({"model-a": {"last_active": {"prefill": 1222.8, "decode": 51.9, "at": now_s() - 3600.0}}}).to_string());
    let page = page_by_key("models").unwrap();
    let html = pages_b1::draw(page, &h.store().read_page(page, &Map::new()), &Map::new(), false, None);
    for needle in ["Arc Pro B70", "xe-serve-model-a", "51.9"] {
        assert!(html.contains(needle), "missing {needle} in /models HTML");
    }
    assert!(!html.contains("<details open"), "/models disclosures must start closed: {html}");
    assert!(html.contains("Serving: <code>model-a</code>"), "compact assigned summary stays open: {html}");
    assert!(html.contains(r#"<details id="lifecycle-fold"><summary>Assigned models &amp; roles"#), "lifecycle table starts closed: {html}");
    assert!(html.contains(r#"<details id="review-tree"><summary>Review fallback"#), "review fallback starts closed: {html}");
    assert!(html.contains(r#"<details><summary>Local serving &amp; GPUs "#) && html.contains(r#"<details><summary><code>box-gpu</code>"#), "local serving starts closed per section and box: {html}");
    assert!(html.contains(r#"<details><summary>Local speed "#), "local speed starts closed: {html}");
}
