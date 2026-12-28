
use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::path::Path;
use std::time::{Duration, Instant};

use fleetd_infra::fs::{read_regular, replace_unsynced, LockGuard, ReplaceOptions};
use fleetd_infra::time::UtcTimestamp;
use serde::{Deserialize, Serialize};

use crate::host::{Descriptor, RuleAnswer, RuleVerdict};

const LIFE_FILE: &str = "guard-life.json";
const LOCK_FILE: &str = "guard-life.json.lock";
const LOCK_WAIT: Duration = Duration::from_secs(2);
const LOCK_STEP: Duration = Duration::from_millis(10);

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct GuardLifeRow {
    #[serde(default)]
    noted: u64,
    #[serde(default)]
    refused: u64,
    #[serde(default)]
    ended_said: bool,
}

type GuardLifeMap = BTreeMap<String, GuardLifeRow>;

fn load_map(path: &Path) -> Result<GuardLifeMap, String> {
    match read_regular(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| format!("parse {}: {e}", path.display())),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(GuardLifeMap::new()),
        Err(e) => Err(format!("read {}: {e}", path.display())),
    }
}

fn save_map(path: &Path, map: &GuardLifeMap) -> Result<(), String> {
    let body = serde_json::to_vec_pretty(map).map_err(|e| format!("encode {}: {e}", path.display()))?;
    replace_unsynced(path, &body, ReplaceOptions { mode: 0o600 })
        .map_err(|e| format!("write {}: {e}", path.display()))
}

fn refusal_reason(verdict: &RuleVerdict) -> String {
    match verdict {
        RuleVerdict::Refuse { reason, .. } => reason.clone(),
        RuleVerdict::Missing { lines, .. } => {
            let checks: Vec<&str> = lines.iter().map(|l| l.check.as_str()).collect();
            format!("missing required line(s): {}", checks.join(", "))
        }
        _ => String::new(),
    }
}

fn mutate_row<T>(
    state_root: &Path,
    rule_id: &str,
    f: impl FnOnce(&mut GuardLifeRow) -> (bool, T),
) -> Result<T, String> {
    std::fs::create_dir_all(state_root).map_err(|e| format!("mkdir {}: {e}", state_root.display()))?;
    let lock_path = state_root.join(LOCK_FILE);
    let _lock = LockGuard::exclusive_until(&lock_path, Instant::now() + LOCK_WAIT, LOCK_STEP)
        .map_err(|e| format!("lock {}: {e}", lock_path.display()))?;
    let path = state_root.join(LIFE_FILE);
    let mut map = load_map(&path)?;
    let entry = map.entry(rule_id.to_owned()).or_default();
    let (dirty, out) = f(entry);
    if dirty {
        save_map(&path, &map)?;
    }
    Ok(out)
}

/// Apply guard lifecycle rules to one rule's answer. Returns immediately for any rule without `ends`.
pub(crate) fn apply(state_root: &Path, desc: &Descriptor, row: &mut RuleAnswer, now: UtcTimestamp) {
    let Some(ends_raw) = desc.ends.as_deref() else { return };
    let Some(ends_ts) = UtcTimestamp::parse_iso_utc(ends_raw) else { return };
    let expired = now >= ends_ts;
    let refuses = row.verdict.refuses();

    if expired {
        let Ok(said) = mutate_row(state_root, &desc.id, |entry| {
            if !entry.ended_said {
                entry.ended_said = true;
                return (true, Some((entry.noted, entry.refused)));
            }
            (false, None)
        }) else {
            row.verdict = RuleVerdict::Abstain;
            row.effects.clear();
            return;
        };
        if let Some((noted, refused)) = said {
            let case_part = desc.case.as_deref().map(|c| format!(" (case: {c})")).unwrap_or_default();
            let text = format!(
                "[fleet {}] ended on {}{}: counted {} note(s), {} refusal(s); refusing no more.",
                desc.id, ends_raw, case_part, noted, refused,
            );
            row.verdict = RuleVerdict::Note { text };
        } else {
            row.verdict = RuleVerdict::Abstain;
        }
        row.effects.clear();
        return;
    }

    if !refuses {
        return;
    }

    let reason = refusal_reason(&row.verdict);
    let mode_refuse = desc.mode.as_deref() == Some("refuse");
    let Ok(noted_count) = mutate_row(state_root, &desc.id, |entry| {
        if mode_refuse {
            entry.refused = entry.refused.saturating_add(1);
            (true, None)
        } else {
            entry.noted = entry.noted.saturating_add(1);
            (true, Some(entry.noted))
        }
    }) else {
        if !mode_refuse {
            row.verdict = RuleVerdict::Note {
                text: format!("[fleet {}] NOTE (ends {}): {}", desc.id, ends_raw, reason),
            };
            row.effects.clear();
        }
        return;
    };
    if let Some(count) = noted_count {
        row.verdict = RuleVerdict::Note {
            text: format!(
                "[fleet {}] NOTE (ends {}, count {}): {}",
                desc.id, ends_raw, count, reason,
            ),
        };
        row.effects.clear();
    }
}
