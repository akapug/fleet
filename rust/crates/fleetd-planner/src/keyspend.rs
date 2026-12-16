//! Key-gate proxy log spend reader and binding allowance-share rooms (gen3 `fleetd/keyspend.py` + `capacity.py`, a45e5f726e39).

use crate::meters::{MeterCatalog, MeterRow, Price};
use crate::settings::Settings;
use fleetd_infra::fs::{open_no_follow, read_no_follow, replace_atomic, ReplaceOptions};
use fleetd_infra::time::UtcTimestamp;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::OpenOptions;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};

const DAY: f64 = 86400.0;
const SCAN_CAP: usize = 128;
const SCAN_PROOF_BYTES: usize = 64;

#[derive(Clone)]
struct Usage { cred: String, send: String, group: String, unc: u64, cached: u64, cw: u64, out: u64, cutoff: bool }

type LogStamp = (u64, u64, u64, i64, i64, i64, i64);

#[derive(Clone)]
struct LogScan {
    seq: u64,
    stamp: LogStamp,
    offset: u64,
    proof: Vec<u8>,
    /// Lowest timestamp retained when this scan was built (a colder `min_keep` resets to read older rows).
    retained_from: f64,
    events: Vec<(f64, Usage)>,
}

#[derive(Default)]
struct KeyspendCache {
    seq: u64,
    scans: HashMap<PathBuf, LogScan>,
}

static KEYSPEND_SCANS: LazyLock<Mutex<KeyspendCache>> = LazyLock::new(|| Mutex::new(KeyspendCache::default()));

fn log_stamp(meta: &std::fs::Metadata) -> LogStamp {
    (
        meta.dev(),
        meta.ino(),
        meta.len(),
        meta.mtime(),
        meta.mtime_nsec(),
        meta.ctime(),
        meta.ctime_nsec(),
    )
}

fn read_proof(file: &mut std::fs::File, offset: u64, len: usize) -> Option<Vec<u8>> {
    if len == 0 || offset < len as u64 {
        return Some(Vec::new());
    }
    file.seek(SeekFrom::Start(offset - len as u64)).ok()?;
    let mut buf = vec![0u8; len];
    file.read_exact(&mut buf).ok()?;
    Some(buf)
}

fn store_scan(path: PathBuf, mut scan: LogScan) {
    let mut cache = KEYSPEND_SCANS.lock().unwrap_or_else(|p| p.into_inner());
    if cache.scans.len() >= SCAN_CAP && !cache.scans.contains_key(&path) {
        let mut by_age: Vec<(u64, PathBuf)> = cache
            .scans
            .iter()
            .map(|(k, v)| (v.seq, k.clone()))
            .collect();
        by_age.sort_unstable_by_key(|(s, _)| *s);
        let drop_n = by_age.len() / 2;
        for (_, old_key) in by_age.into_iter().take(drop_n) {
            cache.scans.remove(&old_key);
        }
    }
    let seq = cache.seq.wrapping_add(1);
    cache.seq = seq;
    scan.seq = seq;
    cache.scans.insert(path, scan);
}

/// Incrementally follow a keygate log file by byte offset with a trailing proof guard:
/// - unchanged file: 0 log bytes read;
/// - appended file: only newly appended bytes read;
/// - rotated / truncated / rewritten-in-place file: reset cleanly from byte 0.
fn read_source_events(path: &Path, min_keep: f64) -> Result<Vec<(f64, Usage)>, std::io::Error> {
    let mut file = open_no_follow(path, OpenOptions::new().read(true), true)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "not a regular file"));
    }
    let stamp = log_stamp(&meta);
    let file_len = stamp.2;
    let keep_floor = (min_keep - DAY).max(0.0);

    let prior = {
        let mut cache = KEYSPEND_SCANS.lock().unwrap_or_else(|p| p.into_inner());
        let seq = cache.seq.wrapping_add(1);
        cache.seq = seq;
        if let Some(entry) = cache.scans.get_mut(path) {
            if entry.stamp == stamp && entry.retained_from <= min_keep {
                entry.seq = seq;
                return Ok(entry.events.clone());
            }
            Some(entry.clone())
        } else {
            None
        }
    };

    let (mut events, start_offset, retained_from) = match prior {
        Some(entry)
            if entry.stamp.0 == stamp.0
                && entry.stamp.1 == stamp.1
                && file_len >= entry.offset
                && entry.retained_from <= min_keep
                && read_proof(&mut file, entry.offset, entry.proof.len()).as_deref() == Some(entry.proof.as_slice()) =>
        {
            (entry.events, entry.offset, entry.retained_from)
        }
        _ => (Vec::new(), 0u64, keep_floor),
    };

    file.seek(SeekFrom::Start(start_offset))?;
    let to_read = file_len.saturating_sub(start_offset);
    let mut reader = BufReader::with_capacity(64 << 10, Read::by_ref(&mut file).take(to_read));
    let mut committed = start_offset;
    let mut raw = Vec::new();
    let mut extra: Vec<(f64, Usage)> = Vec::new();
    loop {
        raw.clear();
        let n = reader.read_until(b'\n', &mut raw)?;
        if n == 0 {
            break;
        }
        let complete = raw.ends_with(b"\n");
        if complete {
            committed = committed.saturating_add(n as u64);
        }
        if !raw.windows(14).any(|w| w == b"keygate: cred:") {
            continue;
        }
        let Ok(line) = std::str::from_utf8(&raw) else { continue };
        let line = line.trim_end_matches(['\r', '\n']);
        let (Some(u), Some(when)) = (usage_of(line), stamp_epoch(line)) else { continue };
        if when < keep_floor {
            continue;
        }
        if complete {
            events.push((when, u));
        } else {
            extra.push((when, u));
        }
    }
    events.retain(|(when, _)| *when >= keep_floor);
    let new_retained_from = retained_from.max(keep_floor);
    let proof_len = SCAN_PROOF_BYTES.min(committed as usize);
    let proof = read_proof(&mut file, committed, proof_len).unwrap_or_default();
    let mut out = events.clone();
    out.extend(extra);
    store_scan(
        path.to_path_buf(),
        LogScan {
            seq: 0,
            stamp,
            offset: committed,
            proof,
            retained_from: new_retained_from,
            events,
        },
    );
    Ok(out)
}
#[derive(Default)]
struct Cell { usd: f64, reqs: u64, unc: u64, cached: u64, cw: u64, out: u64, unpriced: u64, cutoff: u64, recent: f64 }
#[derive(Default)]
struct CredAcc { groups: BTreeMap<String, Cell>, members: BTreeSet<String>, unseen: Vec<Value>, unread: Vec<String> }

fn pu(v: Option<&&str>) -> u64 { v.and_then(|s| s.parse().ok()).unwrap_or(0) }
fn rnd(v: f64, s: f64) -> f64 { (v * s).round() / s }

fn usage_of(line: &str) -> Option<Usage> {
    let rest = &line[line.find("keygate: cred:")? + 14..];
    let (cred, after) = rest.split_once(' ')?;
    let (send, tail) = after.strip_prefix("usage send=")?.split_once(' ').unwrap_or((after.strip_prefix("usage send=")?, ""));
    let kv: BTreeMap<&str, &str> = tail.split_whitespace().filter_map(|t| t.split_once('=')).collect();
    let (prompt, pc) = (pu(kv.get("prompt")), pu(kv.get("prompt_cached")));
    let unc = if kv.contains_key("uncached") { pu(kv.get("uncached")) } else { pu(kv.get("input")).saturating_add(prompt.saturating_sub(pc)) };
    let (cr, cw, out) = (pu(kv.get("cache_read")), pu(kv.get("cache_write")), pu(kv.get("output")).saturating_add(pu(kv.get("completion"))));
    let cached = cr.saturating_add(pc);
    let total_in = unc.saturating_add(cached).saturating_add(cw);
    Some(Usage { cred: cred.into(), send: send.into(), group: kv.get("group").copied().unwrap_or("?").into(),
        unc, cached, cw, out, cutoff: out == 0 && total_in > 0 })
}

fn stamp_epoch(line: &str) -> Option<f64> {
    let s = line.strip_prefix('[')?.get(..19)?;
    if !s.is_ascii() { return None; }
    UtcTimestamp::parse_iso_utc(&format!("{}T{}Z", &s[..10], &s[11..19])).map(UtcTimestamp::as_unix_f64)
}

fn day_start(now: f64, reset_utc: &str) -> f64 {
    let (hh, mm) = reset_utc.split_once(':').unwrap_or(("0", "0"));
    let off = (hh.parse::<f64>().unwrap_or(0.0) * 60.0 + mm.parse::<f64>().unwrap_or(0.0)) * 60.0;
    ((now - off) / DAY).floor() * DAY + off
}

/// Refresh `.state/keyspend.json` from `.state/keyspend-sources.json` when present, honoring `keyspend.cutoff_rows`.
pub(crate) fn refresh_if_sources(root: &Path, s: &Settings, cat: &MeterCatalog, now: f64) {
    let Ok((bytes, _)) = read_no_follow(&root.join(".state/keyspend-sources.json"), 4 << 20, false) else { return };
    let Ok(doc) = fleetd_infra::json::decode::<Value>(&bytes) else { return };
    let Some(sources) = doc["sources"].as_array() else { return };
    let skip_cutoff = s.text("keyspend.cutoff_rows") != "count";
    let declared = cat.declared(None, Some("keyspend"), None);
    let min_keep = declared
        .iter()
        .map(|row| {
            let day = day_start(now, row.reset_utc.as_deref().unwrap_or("00:00"));
            let win = row.pace_window_s.unwrap_or(3600.0);
            day.min(now - win)
        })
        .fold(now - DAY, f64::min);
    let mut keys = Map::new();
    for row in declared {
        let by_grp: BTreeMap<&str, (&str, &Price)> = row.prices.iter().map(|(m, p)| (p.group.as_str(), (m.as_str(), p))).collect();
        let (day, win) = (day_start(now, row.reset_utc.as_deref().unwrap_or("00:00")), row.pace_window_s.unwrap_or(3600.0));
        let limit = if row.note.is_some() { None } else { row.limit_usd.filter(|l| *l > 0.0) };
        let (mut by_cred, mut seen): (BTreeMap<String, CredAcc>, BTreeSet<String>) = (BTreeMap::new(), BTreeSet::new());
        for src in sources {
            let creds: Vec<String> = src["creds"].as_array().into_iter().flatten().filter_map(|v| v.as_str().map(str::to_owned)).collect();
            if creds.is_empty() { continue; }
            if src["kind"].as_str() != Some("key") {
                for c in &creds { by_cred.entry(c.clone()).or_default().unseen.push(json!({"source": src["path"], "why": "not a key source"})); }
                continue;
            }
            let path = src["path"].as_str().unwrap_or_default();
            let mems: Vec<String> = src["families"].as_array().into_iter().flatten().chain(src["seats"].as_array().into_iter().flatten()).filter_map(|v| v.as_str().map(str::to_owned)).collect();
            let events = match read_source_events(Path::new(path), min_keep) {
                Ok(events) => events,
                Err(e) => {
                    for c in &creds { by_cred.entry(c.clone()).or_default().unread.push(format!("{path} did not read ({e})")); }
                    continue;
                }
            };
            for (when, u) in events {
                if when < day || when > now + 60.0 || !seen.insert(u.send.clone()) { continue; }
                let entry = by_cred.entry(u.cred.clone()).or_default();
                entry.members.extend(mems.iter().cloned());
                let c = entry.groups.entry(u.group.clone()).or_default();
                let cost = by_grp.get(u.group.as_str()).map(|(_, p)| (u.unc as f64 * p.input + u.cached as f64 * p.cached_input + u.cw as f64 * p.input + u.out as f64 * p.output) / 1e6);
                if u.cutoff { c.cutoff += 1; if skip_cutoff { c.reqs += 1; c.unpriced += 1; continue; } }
                let d = cost.unwrap_or(0.0);
                c.usd += d; c.reqs = c.reqs.saturating_add(1u64); c.unc = c.unc.saturating_add(u.unc);
                c.cached = c.cached.saturating_add(u.cached); c.cw = c.cw.saturating_add(u.cw); c.out = c.out.saturating_add(u.out);
                if cost.is_none() { c.unpriced += 1; }
                if when >= now - win { c.recent += d; }
            }
        }
        for (cred, acc) in by_cred {
            let (mut models, mut spent, mut win_usd, mut rec_grp, mut unp) = (Map::new(), 0.0, 0.0, BTreeMap::new(), BTreeSet::new());
            let mems: Vec<String> = acc.members.into_iter().collect();
            for (grp, c) in acc.groups {
                let priced = by_grp.get(grp.as_str());
                if priced.is_none() || c.unpriced > 0 { unp.insert(grp.clone()); }
                spent += c.usd; win_usd += c.recent; rec_grp.insert(grp.clone(), c.recent);
                models.insert(priced.map_or(grp.as_str(), |(m, _)| *m).into(), json!({"group": grp, "priced": priced.is_some(), "usd": rnd(c.usd, 1e6),
                    "requests": c.reqs, "uncached": c.unc, "cached": c.cached, "cache_write": c.cw, "output": c.out,
                    "unpriced_requests": c.unpriced, "cutoff_requests": c.cutoff, "members": mems}));
            }
            if !models.values().any(|m| m["priced"] == true) { continue; }
            let mwin: Map<String, Value> = row.prices.iter().map(|(m, p)| (m.clone(), json!(rnd(rec_grp.get(&p.group).copied().unwrap_or(0.0), 1e6)))).collect();
            keys.insert(cred, json!({"provider": row.provider, "meter": row.name, "reader": "keyspend", "day_start": day, "reset_at": day + DAY,
                "limit_usd": limit, "pace_window_s": win, "usd": rnd(spent, 1e6), "used_pct": limit.map(|l| rnd(100.0 * spent / l, 1e3)),
                "window_usd": rnd(win_usd, 1e6), "model_window_usd": mwin, "burn_pct_h": limit.map(|l| rnd(100.0 * win_usd / l * 3600.0 / win, 1e4)),
                "models": models, "unseen": acc.unseen, "unread": acc.unread, "unpriced": unp.into_iter().collect::<Vec<_>>()}));
        }
    }
    if let Ok(encoded) = fleetd_infra::json::encode(&json!({"v": 1, "at": now, "keys": keys})) {
        let _ = replace_atomic(&root.join(s.text("planner.keyspend_record")), &encoded, ReplaceOptions { mode: 0o644 });
    }
}

/// Binding keyspend allowance rooms for the board (gen3 `capacity.allowance_rooms` + `_allowance_share`).
pub(crate) fn allowance_rooms(cat: &MeterCatalog, record: Option<&Value>, now: f64, max_age_s: f64) -> Vec<Value> {
    let Some(keys) = record.and_then(|d| d["keys"].as_object()) else { return Vec::new() };
    let at = record.and_then(|d| d["at"].as_f64());
    let mut out = Vec::new();
    for row in cat.declared(None, Some("keyspend"), None) {
        let Some(limit) = row.limit_usd.filter(|l| row.note.is_none() && *l > 0.0) else { continue };
        let win = row.pace_window_s.unwrap_or(3600.0);
        for (cred, key) in keys {
            if !key.as_object().is_some_and(|o| row.joins_keyspend_entry(o)) { continue; }
            for (model, price) in &row.prices {
                let family = price.family.as_deref().unwrap_or(model.as_str());
                let mut why = if at.is_none_or(|a| now - a > max_age_s) { Some("the key spend record is stale".into()) }
                    else if key["reset_at"].as_f64().is_none_or(|r| r <= now) { Some("the day reset passed".into()) }
                    else if !key["unread"].as_array().is_none_or(Vec::is_empty) { Some("a source did not read".into()) }
                    else if key["used_pct"].as_f64().is_none() || key["burn_pct_h"].as_f64().is_none() { Some("the key spend record states no percent or pace".into()) }
                    else { None };
                let (mut left, mut burn) = if why.is_none() { (Some(100.0 - key["used_pct"].as_f64().unwrap_or(0.0).clamp(0.0, 100.0)), key["burn_pct_h"].as_f64()) } else { (None, None) };
                if why.is_none() {
                    if let Some(shares) = &row.model_share_pct { (left, burn, why) = share_room(row, shares, limit, key, model, win); }
                }
                let says = why.as_ref().map_or_else(|| format!("window 24h; pace {:.2}%/h", burn.unwrap_or(0.0)), |w| format!("no reading ({w})"));
                out.push(json!({"name": format!("{family} {} (key {cred})", row.name), "family": family, "scope": "shared",
                    "pool_id": format!("keyspend:{cred}:{model}"), "quota_known": left.is_some(),
                    "left_pct": left.map(|v| rnd(v, 1e3)), "burn_pct_h": burn, "says": says}));
            }
        }
    }
    out
}

fn share_room(row: &MeterRow, shares: &BTreeMap<String, i64>, limit: f64, key: &Value, model: &str, win: f64) -> (Option<f64>, Option<f64>, Option<String>) {
    if shares.len() != row.prices.len() || shares.keys().any(|k| !row.prices.contains_key(k))
        || shares.values().any(|&p| !(1..=100).contains(&p)) || shares.values().sum::<i64>() != 100 {
        return (None, None, Some("model shares must name every priced model and sum to 100 percent".into()));
    }
    let incomplete = key["unseen"].as_array().is_some_and(|a| !a.is_empty())
        || key["unpriced"].as_array().is_some_and(|a| !a.is_empty())
        || key["models"].as_object().is_some_and(|ms| ms.values().any(|m| m["unpriced_requests"].as_u64().unwrap_or(0) > 0));
    if incomplete { return (None, None, Some("the model share cannot read all spend: unseen source or unpriced requests".into())); }
    let share_limit = limit * shares[model] as f64 / 100.0;
    let left_usd = (share_limit - key["models"][model]["usd"].as_f64().unwrap_or(0.0)).max(0.0).min((limit - key["usd"].as_f64().unwrap_or(0.0)).max(0.0));
    (Some((100.0 * left_usd / share_limit).clamp(0.0, 100.0)), Some(rnd(100.0 * key["model_window_usd"][model].as_f64().unwrap_or(0.0) / share_limit * 3600.0 / win, 1e4)), None)
}

#[cfg(test)]
mod prod_panic_audit_tests {
    use super::*;

    #[test]
    fn prod_panic_audit_stamp_epoch_rejects_multibyte_utf8() {
        assert_eq!(stamp_epoch("[2026-01-0é00:00:00] keygate: cred:abcd"), None);
    }
}

#[cfg(test)]
mod hardening_w3_tests {
    use super::*;

    #[test]
    fn usage_of_saturates_token_sums_without_overflow_panic() {
        let line = "[2026-01-01 00:00:00] keygate: cred:abcd usage send=s1 input=18446744073709551615 prompt=1 output=18446744073709551615 completion=1 cache_read=18446744073709551615 prompt_cached=0 cache_write=1";
        let u = usage_of(line).expect("usage parsed");
        assert_eq!(u.unc, u64::MAX);
        assert_eq!(u.out, u64::MAX);
        assert_eq!(u.cached, u64::MAX);
    }

    #[cfg(target_os = "linux")]
    fn thread_rchar() -> u64 {
        let raw = std::fs::read_to_string("/proc/thread-self/io").expect("read /proc/thread-self/io");
        raw.lines()
            .find_map(|l| l.strip_prefix("rchar:"))
            .and_then(|v| v.trim().parse::<u64>().ok())
            .expect("rchar line")
    }

    #[test]
    fn read_source_events_follows_offset_incrementally_and_resets_on_truncation() {
        use std::io::Write;
        let dir = std::env::temp_dir().join(format!(
            "g5-keyspend-follow-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("keygate.log");
        let noise = format!("[2026-12-12 10:00:00] proxy noise {}\n", "z".repeat(4000));
        let base_ts = stamp_epoch("[2026-12-12 10:00:00] ").unwrap();
        {
            let mut f = std::fs::File::create(&log).unwrap();
            for _ in 0..160 {
                f.write_all(noise.as_bytes()).unwrap();
            }
            f.write_all(b"[2026-12-12 10:01:00] keygate: cred:k1 usage send=s1 group=g1 uncached=100 output=50\n").unwrap();
        }
        let first = read_source_events(&log, base_ts).expect("first read");
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].1.send, "s1");

        // Warm reads on unchanged >640KB log read 0 log bytes.
        #[cfg(target_os = "linux")]
        {
            let before = thread_rchar();
            for _ in 0..5 {
                let got = read_source_events(&log, base_ts).expect("warm read");
                assert_eq!(got.len(), 1);
            }
            let delta = thread_rchar().saturating_sub(before);
            assert!(
                delta < 4096,
                "5 warm keyspend reads on unchanged >640KB log must read 0 log bytes (rchar={delta})"
            );
        }

        // Appending a line reads only the appended bytes.
        {
            let mut f = std::fs::OpenOptions::new().append(true).open(&log).unwrap();
            f.write_all(b"[2026-12-12 10:02:00] keygate: cred:k1 usage send=s2 group=g1 uncached=200 output=80\n").unwrap();
        }
        #[cfg(target_os = "linux")]
        {
            let before = thread_rchar();
            let got = read_source_events(&log, base_ts).expect("append read");
            let delta = thread_rchar().saturating_sub(before);
            assert_eq!(got.len(), 2);
            assert_eq!(got[1].1.send, "s2");
            assert!(
                delta < 8192,
                "append read on >640KB keyspend log must read only appended bytes (rchar={delta})"
            );
        }

        // Truncation/rotation resets cleanly from byte 0.
        std::fs::write(
            &log,
            "[2026-12-12 10:03:00] keygate: cred:k1 usage send=s3 group=g1 uncached=300 output=90\n",
        )
        .unwrap();
        let after_rot = read_source_events(&log, base_ts).expect("rotated read");
        assert_eq!(after_rot.len(), 1);
        assert_eq!(after_rot[0].1.send, "s3");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
