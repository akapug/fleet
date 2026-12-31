//! Off on all nodes by default (`node.hot_quota_modes` empty). Enabled per-node via
//! `node.hot_quota_modes` (`["node-a=observe"]` for Day 1 counting without stopping, then
//! `["node-a=enforce"]` for kernel `EDQUOT`). The enforced/observed limit is always
//! `claim + node.hot_quota_headroom_gb` (default 16 GiB headroom, so only runaways hit it).

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashSet};

/// Per-node mode list: `<host>=<off|observe|enforce>` (default empty: off on every node).
pub(crate) const MODES_SETTING: &str = "node.hot_quota_modes";
/// GiB added above a job's hot-disk claim for its quota limit (default 16 GiB).
pub(crate) const HEADROOM_GB_SETTING: &str = "node.hot_quota_headroom_gb";
/// Default headroom above claim in GiB: stops runaways while zero jobs of the past week exceed it.
pub(crate) const DEFAULT_HEADROOM_GB: u64 = 16;
/// Hub-only env word handed to `REMOTE_RUN_SH` via `FAB_WORDS` (`<mode> <gid> <limit_bytes> <claim_bytes>`).
pub(crate) const ENV: &str = "FAB_HOT_QUOTA";
/// Default GID range matching `/etc/fab-quota.json`.
pub(crate) const GID_MIN: u32 = 610_000;
pub(crate) const GID_MAX: u32 = 619_999;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum QuotaMode {
    Off,
    Observe,
    Enforce,
}

impl QuotaMode {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Observe => "observe",
            Self::Enforce => "enforce",
        }
    }

    pub(crate) fn parse(s: &str) -> Result<Self, String> {
        match s {
            "off" => Ok(Self::Off),
            "observe" => Ok(Self::Observe),
            "enforce" => Ok(Self::Enforce),
            _ => Err(format!("must be off, observe, or enforce (got {s:?})")),
        }
    }
}

/// Terminal quota reading reported by `REMOTE_RUN_SH` (`.quota`) and parsed by `LOOKUP_SH` (`quota-v1`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuotaReading {
    pub(crate) mode: String,
    pub(crate) gid: u32,
    pub(crate) claim_bytes: u64,
    pub(crate) limit_bytes: u64,
    pub(crate) used_bytes: u64,
    pub(crate) over_limit: bool,
    pub(crate) edquot: bool,
}

/// Parse `node.hot_quota_modes` (`["<host>=<off|observe|enforce>", ...]`). Wildcard `*` is refused so no node is
/// enabled accidentally.
pub(crate) fn parse_modes(v: &Value) -> Result<BTreeMap<String, QuotaMode>, String> {
    let arr = v
        .as_array()
        .ok_or_else(|| format!("policy.{MODES_SETTING} must be a list of '<host>=<off|observe|enforce>' strings"))?;
    let mut out = BTreeMap::new();
    for item in arr {
        let s = item
            .as_str()
            .ok_or_else(|| format!("policy.{MODES_SETTING} entries must be strings"))?;
        let (host, mode_s) = s
            .split_once('=')
            .ok_or_else(|| format!("policy.{MODES_SETTING}: entry {s:?} must be '<host>=<off|observe|enforce>'"))?;
        let host = host.trim();
        if host.is_empty() || host == crate::LAND_RESERVE_WILDCARD_HOST {
            return Err(format!("policy.{MODES_SETTING}: must name an explicit host, not {host:?}"));
        }
        let mode = QuotaMode::parse(mode_s.trim())
            .map_err(|e| format!("policy.{MODES_SETTING}: {host}: {e}"))?;
        out.insert(host.to_owned(), mode);
    }
    Ok(out)
}

/// Report any host in `node.hot_quota_modes` that this fabd does not know.
pub(crate) fn stray_hosts<N>(v: &Value, nodes: &BTreeMap<String, N>) -> Option<String> {
    let strays: Vec<String> = parse_modes(v)
        .ok()?
        .into_keys()
        .filter(|h| !nodes.contains_key(h))
        .collect();
    (!strays.is_empty()).then(|| {
        format!(
            "policy.{MODES_SETTING}: no node is named {} (nodes: {})",
            strays.join(", "),
            nodes.keys().cloned().collect::<Vec<_>>().join(", ")
        )
    })
}

/// Effective mode for `host` (always `Off` when unset or host not listed).
pub(crate) fn mode_for_host(modes: Option<&Value>, host: &str) -> QuotaMode {
    modes
        .and_then(|v| parse_modes(v).ok())
        .and_then(|m| m.get(host).copied())
        .unwrap_or(QuotaMode::Off)
}

/// Effective headroom in GiB (defaults to `DEFAULT_HEADROOM_GB`, 16 GiB).
pub(crate) fn headroom_gb(v: Option<&Value>) -> u64 {
    v.and_then(Value::as_u64).unwrap_or(DEFAULT_HEADROOM_GB)
}

/// Quota limit in bytes: `claim_bytes + headroom_gb * 1 GiB` (at least 1 byte so `fab-quota set` always gets a
/// positive limit even if both inputs were 0).
pub(crate) fn limit_bytes(claim_bytes: u64, headroom_gb: u64) -> u64 {
    claim_bytes
        .saturating_add(headroom_gb.saturating_mul(crate::BYTES_PER_GIB))
        .max(1)
}

/// Deterministically pick a GID in `GID_MIN..=GID_MAX` for `attempt_id`, probing linearly past `used_gids`.
pub(crate) fn pick_gid(attempt_id: &str, used_gids: &HashSet<u32>) -> u32 {
    let span = (GID_MAX - GID_MIN + 1) as u64;
    let mut hash: u64 = 0xcbf29ce484222325;
    for &b in attempt_id.as_bytes() {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    let start = (hash % span) as u32;
    for offset in 0..=(GID_MAX - GID_MIN) {
        let cand = GID_MIN + ((start + offset) % (GID_MAX - GID_MIN + 1));
        if !used_gids.contains(&cand) {
            return cand;
        }
    }
    GID_MIN + start
}

/// Build the `FAB_HOT_QUOTA` env word (`<mode> <gid> <limit_bytes> <claim_bytes>`), or `None` when `Off`.
pub(crate) fn hub_word(mode: QuotaMode, gid: u32, limit_bytes: u64, claim_bytes: u64) -> Option<String> {
    match mode {
        QuotaMode::Off => None,
        QuotaMode::Observe | QuotaMode::Enforce => {
            Some(format!("{} {gid} {limit_bytes} {claim_bytes}", mode.as_str()))
        }
    }
}

impl QuotaReading {
    /// The node reports the mode actually applied. Log text alone cannot veto a retry.
    pub(crate) fn edquot_reason(&self, host: &str) -> Option<String> {
        if self.mode != "enforce" || !self.edquot { return None; }
        let used_mb = self.used_bytes >> 20;
        let limit_mb = self.limit_bytes >> 20;
        let claim_mb = self.claim_bytes >> 20;
        let headroom_mb = self.limit_bytes.saturating_sub(self.claim_bytes) >> 20;
        Some(format!(
            "disk_quota (EDQUOT): this job exceeded its hot-volume disk quota on {host} ({used_mb} MiB used of {limit_mb} MiB limit; claim {claim_mb} MiB + {headroom_mb} MiB headroom). Ask for more with --scratch-gb G"
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn default_off_and_per_node_mode_parsing() {
        assert_eq!(mode_for_host(None, "node-a"), QuotaMode::Off);
        assert_eq!(mode_for_host(Some(&json!([])), "node-a"), QuotaMode::Off);

        let v = json!(["node-a=observe", "node-b=enforce", "node-c=off"]);
        assert_eq!(mode_for_host(Some(&v), "node-a"), QuotaMode::Observe);
        assert_eq!(mode_for_host(Some(&v), "node-b"), QuotaMode::Enforce);
        assert_eq!(mode_for_host(Some(&v), "node-c"), QuotaMode::Off);
        assert_eq!(mode_for_host(Some(&v), "node-d"), QuotaMode::Off);

        assert!(parse_modes(&json!(["*=observe"])).is_err());
        assert!(parse_modes(&json!(["node-a=bogus"])).is_err());
        assert!(parse_modes(&json!(["node-a"])).is_err());
    }

    #[test]
    fn limit_adds_16_gib_default_headroom_and_is_configurable() {
        assert_eq!(headroom_gb(None), 16);
        // Worst job of the past 7 days: 10.47 GiB written on a 0.96 GiB claim -> claim + 16 GiB = 16.96 GiB > 10.47 GiB.
        let claim = (0.96 * crate::BYTES_PER_GIB as f64) as u64;
        let worst_written = (10.47 * crate::BYTES_PER_GIB as f64) as u64;
        let lim = limit_bytes(claim, headroom_gb(None));
        assert_eq!(lim, claim + 16 * crate::BYTES_PER_GIB);
        assert!(lim > worst_written, "claim + 16 GiB ({lim}) must exceed 10.47 GiB ({worst_written})");

        // Configurable headroom
        assert_eq!(headroom_gb(Some(&json!(24))), 24);
        assert_eq!(limit_bytes(2 * crate::BYTES_PER_GIB, 24), 26 * crate::BYTES_PER_GIB);
        assert_eq!(limit_bytes(2 * crate::BYTES_PER_GIB, 0), 2 * crate::BYTES_PER_GIB);
    }

    #[test]
    fn pick_gid_in_range_and_avoids_collisions() {
        let empty = HashSet::new();
        let g1 = pick_gid("att_abc", &empty);
        assert!((GID_MIN..=GID_MAX).contains(&g1));
        assert_eq!(g1, pick_gid("att_abc", &empty));

        let mut used = HashSet::new();
        used.insert(g1);
        let g2 = pick_gid("att_abc", &used);
        assert!((GID_MIN..=GID_MAX).contains(&g2));
        assert_ne!(g1, g2);
    }

    #[test]
    fn edquot_line_and_reason_formatting() {
        let r = QuotaReading {
            mode: "enforce".to_owned(),
            gid: 610_001,
            claim_bytes: 1 << 30,
            limit_bytes: 17 << 30,
            used_bytes: 17 << 30,
            over_limit: false,
            edquot: true,
        };
        let why = r.edquot_reason("node-a").unwrap();
        assert!(why.contains("disk_quota (EDQUOT)"));
        assert!(why.contains("node-a"));
        assert!(why.contains("claim 1024 MiB + 16384 MiB headroom"));
        assert!(why.contains("--scratch-gb"));

        let observe = QuotaReading { mode: "observe".to_owned(), ..r.clone() };
        assert!(observe.edquot_reason("node-a").is_none());
        let no_hit = QuotaReading { edquot: false, ..r };
        assert!(no_hit.edquot_reason("node-a").is_none());
    }
}
