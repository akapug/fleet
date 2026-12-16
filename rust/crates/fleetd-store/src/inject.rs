//! Frontier prose budgeter (`DYNAMIC_PROSE_MAX_TOKENS = 200`) and zero-prose gates:
//!   - `inject.enabled == false` -> 0 bytes
//!   - Local model family `< 32B` -> 0 bytes
//!   - `ArrivalKind::BgResult` (`BG_RESULT`) -> 0 bytes
//!   - `ArrivalKind::PeerWake` -> passes when `inject.enabled` is true and model is not sub-32B local
//!   - `injectbudget` cut stub -> exit code `2`

use crate::settings_ops;
use crate::store_jit;
use crate::store_model::StoreEntry;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::Path;

/// Named default for `inject.frontier_prose_max_tokens`: the dynamic prose budget per frontier turn (AGENTS.md).
pub const DYNAMIC_PROSE_MAX_TOKENS: usize = 200;
/// Default byte ceiling if `inject.max_bytes` is unset.
pub const DEFAULT_INJECT_MAX_BYTES: usize = 1600;
/// Local model parameter threshold in billions: below 32B receives zero dynamic prose.
const LOCAL_MODEL_MIN_PARAMS_B: f64 = 32.0;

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
    pub model_family: &'a str,
    pub model_params_b: Option<f64>,
    pub is_local_model: bool,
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

/// Returns `true` when the seat is a local model strictly below 32B parameters.
pub fn is_sub_32b_local(model_family: &str, model_params_b: Option<f64>, is_local: bool) -> bool {
    if !is_local {
        return false;
    }
    if let Some(params) = model_params_b {
        return params < LOCAL_MODEL_MIN_PARAMS_B;
    }
    // Infer parameter count from model name suffix like `qwen2.5-14b`, `llama3-8b`, `gemma-27b`.
    let low = model_family.to_ascii_lowercase();
    for token in low.split(|c: char| !(c.is_ascii_alphanumeric() || c == '.')) {
        if let Some(num) = token.strip_suffix('b') {
            if let Ok(val) = num.parse::<f64>() {
                if val.is_finite() && val > 0.0 {
                    return val < LOCAL_MODEL_MIN_PARAMS_B;
                }
            }
        }
    }
    false
}

/// Check zero-prose gates and build a budgeted dynamic prose block (`<= 200` tokens, `<= max_bytes`).
pub fn build_inject(req: &InjectRequest<'_>) -> InjectResult {
    // Gate 1: `inject.enabled == false`
    let enabled = settings_ops::raw_setting_bool(req.state_root, "inject.enabled").unwrap_or(true);
    if !enabled {
        return blocked("inject.enabled=false");
    }

    // Gate 2: `BG_RESULT` always receives zero dynamic prose.
    if req.arrival == ArrivalKind::BgResult {
        return blocked("BG_RESULT");
    }

    // Gate 3: Local seats strictly below 32B receive zero dynamic prose.
    if is_sub_32b_local(req.model_family, req.model_params_b, req.is_local_model) {
        return blocked("local<32B");
    }

    let max_tokens =
        settings_ops::raw_setting_usize(req.state_root, "inject.frontier_prose_max_tokens")
            .unwrap_or(DYNAMIC_PROSE_MAX_TOKENS);
    let max_bytes = req
        .max_bytes_override
        .or_else(|| settings_ops::raw_setting_usize(req.state_root, "inject.max_bytes"))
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

/// `fleet injectbudget` cut stub: returns exit code `2` with explanation.
pub fn injectbudget_stub() -> (i32, &'static str) {
    (
        2,
        "fleet injectbudget is retired; use `fleet inject --explain`",
    )
}
