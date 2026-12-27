//! Frontier prose budgeter (`DYNAMIC_PROSE_MAX_TOKENS = 200`) and zero-prose gates:
//!   - `inject.enabled == false` -> 0 bytes
//!   - `ArrivalKind::BgResult` (`BG_RESULT`) -> 0 bytes
//!   - `ArrivalKind::PeerWake` -> passes when `inject.enabled` is true

use crate::store_jit;
use crate::store_model::StoreEntry;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::Path;

/// Named default for `inject.frontier_prose_max_tokens`: the dynamic prose budget per frontier turn (AGENTS.md).
pub const DYNAMIC_PROSE_MAX_TOKENS: usize = 200;
/// Default byte ceiling if `inject.max_bytes` is unset.
pub const DEFAULT_INJECT_MAX_BYTES: usize = 1600;

/// Arrival class of the current turn.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ArrivalKind {
    UserPrompt,
    PeerWake,
    BgResult,
    CompactResume,
}

/// Inputs to the prose budgeter.
#[derive(Clone, Debug)]
pub struct InjectRequest<'a> {
    pub state_root: &'a Path,
    pub project: Option<&'a str>,
    pub prompt: &'a str,
    pub arrival: ArrivalKind,
    pub max_bytes_override: Option<usize>,
    pub now: f64,
}

/// Result of running the inject/whisper budgeter.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct InjectResult {
    pub prose: String,
    pub tokens: usize,
    pub bytes: usize,
    pub admitted_ids: Vec<String>,
    pub dropped_ids: Vec<String>,
    pub gate_blocked: Option<String>,
}

impl InjectResult {
    /// `--hook-json` envelope for Claude/agent hook consumers.
    pub fn hook_json(&self) -> Value {
        if self.prose.is_empty() {
            json!({
                "additionalContext": "",
                "tokens": 0,
                "bytes": 0,
                "gate_blocked": self.gate_blocked,
            })
        } else {
            json!({
                "additionalContext": self.prose,
                "tokens": self.tokens,
                "bytes": self.bytes,
                "admitted_ids": self.admitted_ids,
                "dropped_ids": self.dropped_ids,
            })
        }
    }
}

/// Conservative token estimator: `max(word_count, ceil(char_count / 4))`.
pub fn estimate_tokens(text: &str) -> usize {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return 0;
    }
    let words = trimmed.split_whitespace().count();
    let chars = trimmed.chars().count();
    let by_chars = chars.div_ceil(4);
    words.max(by_chars)
}

/// Check zero-prose gates and build a budgeted dynamic prose block (`<= 200` tokens, `<= max_bytes`).
pub fn build_inject(req: &InjectRequest<'_>) -> InjectResult {
    // Gate 1: `inject.enabled == false`.
    // Deliberate divergence from shipped plain-culture `false`: `fleet inject` / `build_inject` is an explicit
    // opt-out prose budgeter (pinned by integration/owed_d11/review/supersession tests) that runs unless the host
    // sets `inject.enabled: false`; the live hook pipeline in `fleetd-hooks` obeys the shipped `false` default.
    let enabled = crate::settings::products::host_setting_bool(req.state_root, "inject.enabled").unwrap_or(true);
    if !enabled {
        return blocked("inject.enabled=false");
    }

    // Gate 2: `BG_RESULT` always receives zero dynamic prose.
    if req.arrival == ArrivalKind::BgResult {
        return blocked("BG_RESULT");
    }

    let max_tokens =
        crate::settings::products::host_setting_usize(req.state_root, "inject.frontier_prose_max_tokens")
            .unwrap_or(DYNAMIC_PROSE_MAX_TOKENS);
    // Deliberate divergence from shipped plain-culture `200`: `DEFAULT_INJECT_MAX_BYTES` (1600) is the CLI/library
    // 200-token byte ceiling when `inject.max_bytes` is not overridden in host `settings.json`.
    let max_bytes = req
        .max_bytes_override
        .or_else(|| crate::settings::products::host_setting_usize(req.state_root, "inject.max_bytes"))
        .unwrap_or(DEFAULT_INJECT_MAX_BYTES);

    let hits: Vec<StoreEntry> =
        store_jit::resolve_prompt_at(req.state_root, req.prompt, req.project, req.now);
    let mut lines: Vec<String> = Vec::new();
    let mut admitted_ids: Vec<String> = Vec::new();
    let mut dropped_ids: Vec<String> = Vec::new();

    for entry in hits {
        let candidate_line = entry.whisper_line();
        let mut trial = lines.clone();
        trial.push(candidate_line.clone());
        let joined = trial.join("\n");
        let tok = estimate_tokens(&joined);
        if tok <= max_tokens && joined.len() <= max_bytes {
            lines.push(candidate_line);
            admitted_ids.push(entry.id);
        } else {
            dropped_ids.push(entry.id);
        }
    }

    let prose = lines.join("\n");
    let tokens = estimate_tokens(&prose);
    let bytes = prose.len();

    InjectResult {
        prose,
        tokens,
        bytes,
        admitted_ids,
        dropped_ids,
        gate_blocked: None,
    }
}

fn blocked(reason: &str) -> InjectResult {
    InjectResult {
        prose: String::new(),
        tokens: 0,
        bytes: 0,
        admitted_ids: Vec::new(),
        dropped_ids: Vec::new(),
        gate_blocked: Some(reason.to_string()),
    }
}
