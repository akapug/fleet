//! Gen3 66bd6c3d8e26: one dispatch escalation per reserve batch and refusal.

use super::{format_unplaced_escalation, grant_release, JobEngine, JobRecord};
use fleetd_infra::fs::{read_regular, replace_atomic, ReplaceOptions};
use fleetd_infra::regex::Regex;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

// Keep gen3's unplaced-escalations.json tuples: [project, job] and
// ["batch", class, project, key through the commit, normalized first clause].
type Key = Vec<String>;

fn page_key(job: &JobRecord, class: &str, reason: &str) -> Key {
    static COMMIT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[0-9a-f]{12,}").unwrap());
    static HEX: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\b[0-9a-f]{12,}\b").unwrap());
    static NUMBER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\d+(\.\d+)?").unwrap());
    let key = job.extra.get("idempotency_key").and_then(Value::as_str).unwrap_or_default();
    let Some(commit) = COMMIT.find(key) else { return vec![job.project.clone(), job.job_id.clone()] };
    let clause = reason.trim().split(';').next().unwrap_or_default();
    let shape = NUMBER.replace_all(&HEX.replace_all(clause, "#"), "#").into_owned();
    vec!["batch".into(), class.into(), job.project.clone(), key[..commit.end()].into(), shape]
}

#[derive(Default)]
pub(super) struct Book {
    posted: Option<BTreeSet<Key>>,
    tried: BTreeMap<Key, u64>,
    dirty: bool,
}

struct Waiting {
    id: Key,
    class: &'static str,
    queued_ms: u64,
    cores: f64,
    reason: String,
}

impl JobEngine {
    pub(super) fn escalate_unplaced<'a>(&self, jobs: impl Iterator<Item = &'a JobRecord>, now: u64) {
        let policy = &self.config.extra;
        let bound = policy.get("dispatch.reserve_unplaced_escalate_s").and_then(Value::as_u64).unwrap_or(600);
        // The store lock serializes rounds. Only the delivery thread holds a second reference;
        // never wait for a provider (possibly a minute of ssh) on the placement path.
        if bound == 0 || Arc::strong_count(&self.unplaced) > 1 { return; }
        let Ok(book) = self.unplaced.try_lock() else { return };
        let mut batches = BTreeMap::<Key, Vec<Waiting>>::new();
        for job in jobs {
            if job.queued_ms == 0 || now.saturating_sub(job.queued_ms) / 1000 < bound { continue; }
            let class = self.job_class(job);
            if !grant_release::RESERVE_CLASSES.contains(&class) { continue; }
            let id = vec![job.project.clone(), job.job_id.clone()];
            if book.posted.as_ref().is_some_and(|p| p.contains(&id)) { continue; }
            let reason = job.extra.get("last_reason").and_then(Value::as_str).unwrap_or_default();
            let key = page_key(job, class, reason);
            if book.tried.get(&key).is_some_and(|t| now.saturating_sub(*t) / 1000 < bound) { continue; }
            let cores = job.extra.get("cpu_millicores_asked").and_then(Value::as_u64)
                .map_or(f64::from(job.min_cores), |m| m as f64 / 1000.0);
            batches.entry(key).or_default().push(Waiting {
                id, class, queued_ms: job.queued_ms, cores, reason: reason.into(),
            });
        }
        if batches.is_empty() && !book.dirty { return; }
        drop(book);
        let state = Arc::clone(&self.unplaced);
        let path = self.config.data_dir.join("unplaced-escalations.json");
        let mode = self.config.state_file_mode;
        let cap = self.config.unplaced_reason_chars;
        let seat = policy.get("dispatch.unplaced_escalation_seat").and_then(Value::as_str).unwrap_or_default().to_owned();
        let argv: Vec<String> = policy.get("node.reboot_page_argv")
            .and_then(|v| serde_json::from_value(v.clone()).ok()).unwrap_or_default();
        let start = std::thread::Builder::new().name("fabd-unplaced".into()).spawn(move || {
            let Ok(mut book) = state.lock() else { return };
            if let Err(err) = book.load(&path) {
                eprintln!("fabd: cannot read {}: {err}", path.display());
                return;
            }
            let Book { posted, tried, dirty } = &mut *book;
            // A failed page needs a retry delay, not a permanent record of every vanished job.
            tried.retain(|_, t| now.saturating_sub(*t) / 1000 < bound);
            let posted = posted.as_mut().expect("loaded unplaced book");
            for (key, mut rows) in batches {
                // The first pass after restart only just loaded the durable job and batch ids.
                rows.retain(|r| !posted.contains(&r.id));
                let Some(first) = rows.iter().min_by_key(|r| (r.queued_ms, &r.id)) else { continue };
                if !posted.contains(&key) {
                    let text = format_unplaced_escalation(&seat, first.class, &first.id[0], &first.id[1],
                        rows.len() - 1, key.get(3).map_or("", String::as_str), first.cores,
                        now.saturating_sub(first.queued_ms) / 1000, bound, &first.reason, cap);
                    if let Err(err) = provider(&argv, &text, Duration::from_secs(60)) {
                        eprintln!("fabd: UNDELIVERED unplaced escalation through node.reboot_page_argv ({err}); asked again in {bound}s: {text}");
                        tried.insert(key, now);
                        continue;
                    }
                    tried.remove(&key);
                } else {
                    eprintln!("fabd: unplaced {} {}/{} booked under its batch's page", first.class, first.id[0], first.id[1]);
                }
                posted.insert(key);
                posted.extend(rows.into_iter().map(|r| r.id));
                *dirty = true;
            }
            if *dirty {
                let bytes = serde_json::to_vec(posted).expect("string tuples");
                match replace_atomic(&path, &bytes, ReplaceOptions { mode }) {
                    Ok(()) => *dirty = false,
                    Err(err) => eprintln!("fabd: cannot save {}: {err}", path.display()),
                }
            }
        });
        if let Err(err) = start { eprintln!("fabd: cannot start unplaced escalation: {err}"); }
    }
}

impl Book {
    fn load(&mut self, path: &Path) -> std::io::Result<()> {
        if self.posted.is_none() {
            self.posted = Some(match read_regular(path) {
                Ok(raw) => serde_json::from_slice(&raw)?,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => BTreeSet::new(),
                Err(err) => return Err(err),
            });
        }
        Ok(())
    }
}

/// Both unplaced pages and booking-end providers accept one message on stdin.
pub(super) fn provider(argv: &[String], text: &str, timeout: Duration) -> Result<(), String> {
    let (program, rest) = argv.split_first().ok_or("not configured")?;
    let mut cmd = Command::new(program);
    cmd.args(rest).env_clear().env("PATH", "/bin:/usr/bin:/usr/local/bin").env("LANG", "C");
    if let Some(home) = std::env::var_os("HOME") { cmd.env("HOME", home); }
    let result = fleetd_infra::child::capped(&mut cmd, Some(format!("{text}\n").as_bytes()), timeout, 4096)
        .map_err(|e| e.to_string())?;
    if result.ok() { Ok(()) } else { Err(format!("provider status {:?}", result.status)) }
}
