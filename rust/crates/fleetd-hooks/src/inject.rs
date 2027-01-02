//! `relevance.score` TF-IDF/keyword scorer, per-turn budget composer,
//! loud-drop markers, and `SubagentStart` guide rendering.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::pinned::{
    pinned_admission, render_pinned, PinnedConfig, PinnedError, PinnedLane,
};

/// Default relevance score cutoff (`relevance.rs:DEFAULT_THRESHOLD`).
pub const DEFAULT_RELEVANCE_THRESHOLD: f64 = 0.32;
/// Default candidate cap (`relevance.rs:DEFAULT_CANDIDATES`).
pub const DEFAULT_CANDIDATES_CAP: usize = 8;
/// Default max candidates accepted by `relevance.score` (`relevance.rs:MAX_CANDIDATES`).
pub const DEFAULT_MAX_CANDIDATES: usize = 32;
/// Default `label_form` character cap (`relevance.rs:LABEL_CAP`).
pub const DEFAULT_LABEL_CAP: usize = 3000;
/// Default `label_form` head slice length.
pub const DEFAULT_LABEL_HEAD: usize = 2000;
/// Default `label_form` tail slice length.
pub const DEFAULT_LABEL_TAIL: usize = 900;
/// Default per-turn composed entry budget.
pub const DEFAULT_TURN_ENTRY_BUDGET: usize = 6;
/// Default maximum dropped IDs shown in loud-drop markers.
pub const DEFAULT_DROP_NAMES_CAP: usize = 6;
/// Default characters per token for `SubagentStart` token budget fitting.
pub const DEFAULT_CHARS_PER_TOKEN: usize = 4;
/// Default keyword phrase match weight in TF-IDF/keyword scoring.
pub const DEFAULT_KEYWORD_WEIGHT: f64 = 0.55;
/// Default TF-IDF cosine weight in TF-IDF/keyword scoring.
pub const DEFAULT_TFIDF_WEIGHT: f64 = 0.45;
/// Default read-only subagent types (`saguide.py:READ_ONLY_AGENT_TYPES`).
pub const DEFAULT_READ_ONLY_AGENT_TYPES: &[&str] = &[
    "Explore",
    "Plan",
    "claude-code-guide",
    "statusline-setup",
    "fleet-scoped-reader",
    "explorer",
    "scout",
];
/// Default own project names receiving build physics (`saguide.py:_PROJECTS`).
pub const DEFAULT_OWN_PROJECTS: &[&str] = &["dev"];
/// Default re-delivery cadence in turns when `inject.pinned_once_per_context` is on.
const DEFAULT_PINNED_REDELIVER_EVERY_TURNS: usize = 8;
/// Default re-delivery bound in machine notices, which are no turns of that cadence (fleet/299).
const DEFAULT_PINNED_REDELIVER_EVERY_NOTICES: usize = 24;
/// The dotted-quad shape match_ipv4 accepts: four octets of at most three digits each — the IPv4 address format's
/// own bounds (0-255 needs at most three digits), not a tuning dial.
const IPV4_OCTETS: usize = 4;
const IPV4_OCTET_DIGITS_MAX: usize = 3;
/// The shortest `key=value` tail match_kv_secret counts as a secret: under 8 chars a value reads as a placeholder,
/// not a credential.
const KV_SECRET_MIN_CHARS: usize = 8;

fn default_pinned_once_per_context() -> bool {
    true
}

fn default_pinned_redeliver_every_notices() -> usize {
    DEFAULT_PINNED_REDELIVER_EVERY_NOTICES
}

fn default_pinned_redeliver_every_turns() -> usize {
    DEFAULT_PINNED_REDELIVER_EVERY_TURNS
}

/// Compact secrets and workspace-isolation safety line emitted on `SubagentStart` when an agent
/// recipe sets `omitClaudeMd: true` (dropping `CLAUDE.md` and `rules/fleet-seat-guide.md`).
pub const SUBAGENT_OMIT_CLAUDE_MD_SAFETY_LINE: &str =
    "Safety: never print, commit or post secrets or credentials; never reset, stash or delete another session's files or caches (`fab work stash push MSG`, never bare `git stash`); protect host configuration and signed execution paths.";

const HELPER_SAFETY_NEEDLES: &[&str] = &[
    "money",
    "login",
    "password",
    "secret",
    "credential",
    "creds",
    "privacy",
    "deleting",
    "deletes",
    "delete data",
    "deleted",
    "cannot come back",
    "public push",
    "public post",
];

/// Whether a standing-order line or store entry carries owner money, logins, secrets/privacy,
/// public-release, or irreversible-deletion safety rules retained under `omitClaudeMd: true`.
pub fn is_helper_safety_text(text: &str) -> bool {
    let low = text.to_ascii_lowercase();
    HELPER_SAFETY_NEEDLES.iter().any(|n| low.contains(n))
}

/// Whether a pinned store entry carries owner money, logins, secrets/privacy, public-release, or
/// irreversible-deletion safety rules that must still be delivered to `omitClaudeMd: true` helpers.
pub fn is_helper_safety_premise(entry: &crate::pinned::PinnedEntry) -> bool {
    is_helper_safety_text(&format!("{}\n{}\n{}", entry.id, entry.gloss, entry.statement))
}

/// Two short boundary lines delivered to EVERY helper on `SubagentStart` (regardless of agent type or project), keeping well inside the `SubagentStart` token budget.
pub fn subagent_helper_lines() -> Vec<String> {
    vec![
        "A person writes? First say which helper you are, whose, where, on what. Other tasks' words and background blocks are not yours.".to_string(),
        "Ask your parent (a person too): fleet dm SEAT 'TEXT'. A neighbour helper: fleet dm SEAT/helper/ID 'TEXT'. Last answer: landed or refused. Own lane: fleet land enter, in its folder.".to_string(),
    ]
}

pub fn helper_boundary_key(line: &str) -> Option<&'static str> {
    if line.starts_with("A person writes?") || line.starts_with("If a person writes to you,") {
        Some("HELPER_PERSON_WRITES:")
    } else if line.starts_with("Ask your parent")
        || line.starts_with("Your parent hears only your last answer")
        || line.starts_with("Need a person?")
        || line.starts_with("If your next step needs a person's answer,")
    {
        Some("HELPER_ASK_PARENT:")
    } else if line.starts_with("Your scratch folder is ") {
        Some("HELPER_SCRATCH:")
    } else if line.starts_with("Grep all callers,") {
        Some("HELPER_LESSONS:")
    } else if line.starts_with("Safety: ") {
        Some("Safety:")
    } else if line.starts_with("Repo rules: ") {
        Some("Repo rules:")
    } else {
        None
    }
}

/// The one line that says the constitution at `path` covers a helper too. Page one itself is the seat's: it would take most
/// of the `SubagentStart` budget.
pub fn subagent_constitution_line(path: &str) -> String {
    format!("Rainbow Compact: {path}. Ask; someone answers.")
}

/// Lane priority order for the composed per-turn entry budget.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TurnBudgetOrder {
    ReflexFirst,
    JitFirst,
}

/// Configuration for relevance scoring, turn budget, and `SubagentStart` rendering.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct InjectConfig {
    pub relevance_threshold: f64,
    pub default_candidates: usize,
    pub max_candidates: usize,
    pub label_cap: usize,
    pub label_head: usize,
    pub label_tail: usize,
    pub turn_entry_budget: usize,
    pub turn_budget_order: TurnBudgetOrder,
    pub drop_names_cap: usize,
    pub subagent_token_budget: Option<usize>,
    pub chars_per_token: usize,
    pub subagents_count_mode: bool,
    pub subagents_count_mode_text: Option<String>,
    #[serde(default)]
    pub subagent_helper_lines: Vec<String>,
    pub subagents_pinned_rules: bool,
    pub keyword_weight: f64,
    pub tfidf_weight: f64,
    pub read_only_agent_types: Vec<String>,
    pub own_projects: Vec<String>,
    pub pinned: PinnedConfig,
    #[serde(default = "default_pinned_once_per_context")]
    pub pinned_once_per_context: bool,
    #[serde(default = "default_pinned_redeliver_every_turns")]
    pub pinned_redeliver_every_turns: usize,
    /// A machine notice is no turn of that cadence; unchanged pinned advice still
    /// goes out with the first one that can carry it after this many.
    #[serde(default = "default_pinned_redeliver_every_notices")]
    pub pinned_redeliver_every_notices: usize,
    #[serde(default, flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl Default for InjectConfig {
    fn default() -> Self {
        Self {
            relevance_threshold: DEFAULT_RELEVANCE_THRESHOLD,
            default_candidates: DEFAULT_CANDIDATES_CAP,
            max_candidates: DEFAULT_MAX_CANDIDATES,
            label_cap: DEFAULT_LABEL_CAP,
            label_head: DEFAULT_LABEL_HEAD,
            label_tail: DEFAULT_LABEL_TAIL,
            turn_entry_budget: DEFAULT_TURN_ENTRY_BUDGET,
            turn_budget_order: TurnBudgetOrder::ReflexFirst,
            drop_names_cap: DEFAULT_DROP_NAMES_CAP,
            subagent_token_budget: None,
            chars_per_token: DEFAULT_CHARS_PER_TOKEN,
            subagents_count_mode: true,
            subagents_count_mode_text: None,
            subagent_helper_lines: Vec::new(),
            subagents_pinned_rules: true,
            keyword_weight: DEFAULT_KEYWORD_WEIGHT,
            tfidf_weight: DEFAULT_TFIDF_WEIGHT,
            read_only_agent_types: DEFAULT_READ_ONLY_AGENT_TYPES
                .iter()
                .map(|s| (*s).to_string())
                .collect(),
            own_projects: DEFAULT_OWN_PROJECTS
                .iter()
                .map(|s| (*s).to_string())
                .collect(),
            pinned: PinnedConfig::default(),
            pinned_once_per_context: true,
            pinned_redeliver_every_turns: DEFAULT_PINNED_REDELIVER_EVERY_TURNS,
            pinned_redeliver_every_notices: DEFAULT_PINNED_REDELIVER_EVERY_NOTICES,
            extra: BTreeMap::new(),
        }
    }
}

impl InjectConfig {
    /// Overlay effective settings (`subagents.*`, `inject.*`, `fleetd.hook_token_*`) onto `self`.
    pub fn with_settings(mut self, lookup: &dyn Fn(&str) -> Option<Value>) -> Self {
        let pos = |k| lookup(k).and_then(|v| v.as_u64()).and_then(|n| usize::try_from(n).ok()).filter(|&n| n > 0);
        // Relevance threshold and candidates cap stay at shipped defaults (0.32 / 8);
        // max_candidates is independent (DEFAULT_MAX_CANDIDATES=32) and not read here.
        if let Some(s) = lookup("subagents.count_mode_text").and_then(|v| v.as_str().map(str::to_owned)) { self.subagents_count_mode_text = Some(s); }
        if let Some(n) = crate::duty::token_budget("SubagentStart").and_then(|n| usize::try_from(n).ok()).filter(|&n| n > 0) { self.subagent_token_budget = Some(n); }
        if let Some(n) = pos("inject.pinned_budget") { self.pinned.pinned_budget = n; }
        if let Some(b) = lookup("inject.pinned_once_per_context").and_then(|v| v.as_bool()) { self.pinned_once_per_context = b; }
        self
    }
}

// ---------------------------------------------------------------------------
// `relevance.score` TF-IDF / keyword scorer, `label_form`, `scrub_hits`, `rerank`
// ---------------------------------------------------------------------------

/// One candidate passed to `relevance.score`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Candidate {
    pub id: String,
    pub note: String,
    #[serde(default)]
    pub keywords: Vec<String>,
}

/// Result of `relevance.score` TF-IDF/keyword scoring.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ScoreResult {
    pub scores: BTreeMap<String, f64>,
    pub model: String,
    pub threshold: f64,
    #[serde(default, flatten)]
    pub extra: BTreeMap<String, Value>,
}

/// Normalize a prompt into label form (`relevance.rs:label_form`).
pub fn label_form(prompt: &str, config: &InjectConfig) -> String {
    let mut s = py_strip(prompt).to_string();
    if s.starts_with("<task-notification>") {
        let mut parts = Vec::new();
        if let Some(sum) = extract_tag(&s, "summary") {
            if !sum.is_empty() && !sum.starts_with("Monitor event:") {
                parts.push(py_strip(sum).to_string());
            }
        }
        for tag in ["event", "result"] {
            if let Some(val) = extract_tag(&s, tag) {
                if !val.is_empty() {
                    parts.push(py_strip(val).to_string());
                }
            }
        }
        s = parts.join("\n");
    } else if s.starts_with("<agent-message") {
        let unwrapped = strip_agent_message_tags(&s);
        s = strip_handback_frame(&unwrapped);
    }
    s = strip_harness_lines(&s);
    s = strip_chat_headers(&s);
    s = py_strip(&strip_more_pending_lines(&s)).to_string();
    cut_head_tail(&s, config.label_cap, config.label_head, config.label_tail)
}

type ScrubRule = (&'static str, fn(&str) -> bool);

/// Detect secret/PII patterns across input texts (`relevance.rs:scrub_hits`).
pub fn scrub_hits(texts: &[&str]) -> Vec<String> {
    let patterns: &[ScrubRule] = &[
        (r"\bsk-[A-Za-z0-9_-]{8,}", match_sk_token),
        (r"\bvck_[A-Za-z0-9]", match_vck_token),
        (r"\bgh[opsu]_[A-Za-z0-9]{8", match_gh_token),
        (r"\bxox[abprs]-", match_xox_token),
        (r"(?i)\bbearer\s+[A-Za-z0-", match_bearer),
        (r"\b[0-9a-fA-F]{32,}\b", match_hex32),
        (r"(?=[A-Za-z0-9+/]{40,})(?", match_base64_40),
        (r"[A-Za-z0-9._%+-]+@[A-Za-", match_email),
        (r"\b\d{1,3}\.\d{1,3}\.\d{1", match_ipv4),
        (r"(?i)\b(api[_-]?key|secre", match_kv_secret),
    ];
    let mut hits = BTreeSet::new();
    for text in texts {
        for (head, matcher) in patterns {
            if matcher(text) {
                hits.insert((*head).to_string());
            }
        }
    }
    hits.into_iter().collect()
}

/// Score candidates against `prompt` using TF-IDF cosine + keyword-phrase overlap.
pub fn score_candidates(
    prompt: &str,
    candidates: &[Candidate],
    corpus_idf: Option<&BTreeMap<String, f64>>,
    config: &InjectConfig,
) -> ScoreResult {
    let cleaned = label_form(prompt, config);
    let cleaned_low = cleaned.to_lowercase();
    let prompt_tokens = tokenize(&cleaned_low);
    let local_idf = if corpus_idf.is_none() {
        Some(build_idf_from_candidates(candidates))
    } else {
        None
    };
    let idf = corpus_idf.unwrap_or_else(|| local_idf.as_ref().expect("local_idf built"));
    let prompt_vec = tfidf_vector(&prompt_tokens, idf);

    let kw_w = config.keyword_weight.max(0.0);
    let tf_w = config.tfidf_weight.max(0.0);
    let total_w = if kw_w + tf_w > 0.0 { kw_w + tf_w } else { 1.0 };

    let mut scores = BTreeMap::new();
    for cand in candidates.iter().take(config.max_candidates) {
        let doc_text = if cand.keywords.is_empty() {
            cand.note.to_lowercase()
        } else {
            format!("{} {}", cand.note, cand.keywords.join(" ")).to_lowercase()
        };
        let doc_tokens = tokenize(&doc_text);
        let doc_vec = tfidf_vector(&doc_tokens, idf);
        let cosine = cosine_similarity(&prompt_vec, &doc_vec);
        let kw_score = keyword_overlap(&cleaned_low, &prompt_tokens, &cand.keywords);
        let combined = if cand.keywords.is_empty() {
            cosine
        } else {
            (kw_w * kw_score + tf_w * cosine) / total_w
        };
        scores.insert(cand.id.clone(), round4(combined.clamp(0.0, 1.0)));
    }

    ScoreResult {
        scores,
        model: "tfidf-keyword-v1".to_string(),
        threshold: config.relevance_threshold,
        extra: BTreeMap::new(),
    }
}

/// Keep candidate IDs with `score >= threshold`, sorted descending (input order on ties).
pub fn rerank(
    candidate_ids: &[String],
    scores: &BTreeMap<String, f64>,
    threshold: f64,
    cap: usize,
) -> Vec<String> {
    let mut kept: Vec<(f64, usize, String)> = Vec::new();
    for (idx, id) in candidate_ids.iter().enumerate() {
        if let Some(&score) = scores.get(id) {
            if score >= threshold {
                kept.push((score, idx, id.clone()));
            }
        }
    }
    kept.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    kept.into_iter().take(cap).map(|(_, _, id)| id).collect()
}

/// Round to 4 decimal places (`relevance.rs:round4`).
pub fn round4(v: f64) -> f64 {
    if !v.is_finite() {
        return v;
    }
    format!("{v:.4}").parse().unwrap_or(v)
}

fn build_idf_from_candidates(candidates: &[Candidate]) -> BTreeMap<String, f64> {
    let n = candidates.len().max(1) as f64;
    let mut df: BTreeMap<String, usize> = BTreeMap::new();
    for cand in candidates {
        let combined = format!("{} {}", cand.note, cand.keywords.join(" ")).to_lowercase();
        let uniq: BTreeSet<String> = tokenize(&combined).into_iter().collect();
        for tok in uniq {
            *df.entry(tok).or_insert(0) += 1;
        }
    }
    df.into_iter()
        .map(|(tok, count)| (tok, ((n + 1.0) / (count as f64 + 1.0)).ln() + 1.0))
        .collect()
}

fn tokenize(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    for c in text.chars() {
        if c.is_alphanumeric() || c == '_' || c == '-' {
            cur.push(c);
        } else if !cur.is_empty() {
            if cur.chars().count() >= 2 {
                out.push(std::mem::take(&mut cur));
            } else {
                cur.clear();
            }
        }
    }
    if cur.chars().count() >= 2 {
        out.push(cur);
    }
    out
}

fn tfidf_vector(tokens: &[String], idf: &BTreeMap<String, f64>) -> BTreeMap<String, f64> {
    let mut tf: BTreeMap<String, usize> = BTreeMap::new();
    for tok in tokens {
        *tf.entry(tok.clone()).or_insert(0) += 1;
    }
    let total = tokens.len().max(1) as f64;
    tf.into_iter()
        .map(|(tok, count)| {
            let weight = idf.get(&tok).copied().unwrap_or(1.0);
            (tok, (count as f64 / total) * weight)
        })
        .collect()
}

fn cosine_similarity(a: &BTreeMap<String, f64>, b: &BTreeMap<String, f64>) -> f64 {
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    let mut dot = 0.0;
    let mut norm_a = 0.0;
    let mut norm_b = 0.0;
    for (k, &va) in a {
        norm_a += va * va;
        if let Some(&vb) = b.get(k) {
            dot += va * vb;
        }
    }
    for &vb in b.values() {
        norm_b += vb * vb;
    }
    let denom = norm_a.sqrt() * norm_b.sqrt();
    if denom == 0.0 {
        0.0
    } else {
        dot / denom
    }
}

fn keyword_overlap(prompt_low: &str, prompt_tokens: &[String], keywords: &[String]) -> f64 {
    if keywords.is_empty() {
        return 0.0;
    }
    let prompt_set: BTreeSet<&str> = prompt_tokens.iter().map(String::as_str).collect();
    let mut best = 0.0_f64;
    for kw in keywords {
        let phrase = kw.trim().to_lowercase();
        if phrase.is_empty() {
            continue;
        }
        if prompt_low.contains(&phrase) {
            return 1.0;
        }
        let kw_toks = tokenize(&phrase);
        if kw_toks.is_empty() {
            continue;
        }
        let matched = kw_toks
            .iter()
            .filter(|t| prompt_set.contains(t.as_str()))
            .count();
        let frac = matched as f64 / kw_toks.len() as f64;
        if frac > best {
            best = frac;
        }
    }
    best
}


/// Which firing lane an entry came from in the per-turn budget walk.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BudgetLane {
    Reflex,
    Jit,
}

/// One ranked candidate in the per-turn composed budget walk.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RankedItem {
    pub lane: BudgetLane,
    pub id: String,
    pub typed_id: String,
    pub bytes: usize,
}

/// One withheld entry named by the per-turn budget walk.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CutItem {
    pub lane: BudgetLane,
    pub id: String,
    pub typed_id: String,
    pub bytes: usize,
    pub why: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rank: Option<usize>,
}

/// Result of spending the per-turn composed entry budget across reflex + JIT lanes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnBudgetResult {
    pub kept: Vec<RankedItem>,
    pub cut: Vec<CutItem>,
}

/// Deduplicate across lanes and spend `config.turn_entry_budget`, keeping `protected_ids` always.
pub fn compose_turn_budget(
    reflex_items: &[RankedItem],
    jit_items: &[RankedItem],
    protected_ids: &BTreeSet<String>,
    config: &InjectConfig,
) -> TurnBudgetResult {
    let mut ranked = Vec::with_capacity(reflex_items.len() + jit_items.len());
    match config.turn_budget_order {
        TurnBudgetOrder::ReflexFirst => {
            ranked.extend(reflex_items.iter().cloned());
            ranked.extend(jit_items.iter().cloned());
        }
        TurnBudgetOrder::JitFirst => {
            ranked.extend(jit_items.iter().cloned());
            ranked.extend(reflex_items.iter().cloned());
        }
    }

    let mut kept = Vec::new();
    let mut cut = Vec::new();
    let mut seen = BTreeSet::new();
    for (idx, item) in ranked.into_iter().enumerate() {
        let rank = idx + 1;
        if !seen.insert(item.id.clone()) {
            cut.push(CutItem {
                lane: item.lane,
                id: item.id,
                typed_id: item.typed_id,
                bytes: item.bytes,
                why: "duplicate".to_string(),
                rank: None,
            });
            continue;
        }
        if protected_ids.contains(&item.id) || kept.len() < config.turn_entry_budget {
            kept.push(item);
        } else {
            cut.push(CutItem {
                lane: item.lane,
                id: item.id,
                typed_id: item.typed_id,
                bytes: item.bytes,
                why: "over budget".to_string(),
                rank: Some(rank),
            });
        }
    }
    TurnBudgetResult { kept, cut }
}

pub fn budget_marker(cut: &[CutItem], config: &InjectConfig) -> Option<String> {
    if cut.is_empty() {
        return None;
    }
    let cap = config.drop_names_cap.max(1);
    let shown: Vec<&str> = cut.iter().take(cap).map(|c| c.typed_id.as_str()).collect();
    let tail = if cut.len() > shown.len() {
        format!(" (+{} more)", cut.len() - shown.len())
    } else {
        String::new()
    };
    let has_jit = cut.iter().any(|c| c.lane == BudgetLane::Jit);
    let has_reflex = cut.iter().any(|c| c.lane == BudgetLane::Reflex);
    let mut routes = Vec::new();
    if has_jit {
        routes.push("fleet store get <type>:<id>");
    }
    if has_reflex {
        routes.push("fleet reflex list --all");
    }
    Some(format!(
        "[fleet budget] {} not delivered (turn budget {}): {}{} — {}",
        cut.len(),
        config.turn_entry_budget,
        shown.join(", "),
        tail,
        routes.join(" / ")
    ))
}

pub fn jit_alarm(dropped: &[String], budget: usize, config: &InjectConfig) -> Option<String> {
    if dropped.is_empty() {
        return None;
    }
    let cap = config.drop_names_cap.max(1);
    let shown: Vec<&str> = dropped.iter().take(cap).map(String::as_str).collect();
    let tail = if dropped.len() > shown.len() {
        format!(" (+{} more)", dropped.len() - shown.len())
    } else {
        String::new()
    };
    Some(format!(
        "[fleet jit] {} hit(s) did not fit the {}B turn budget: {}{} — read one with fleet store get <id>",
        dropped.len(),
        budget,
        shown.join(", "),
        tail
    ))
}

// ---------------------------------------------------------------------------
// `SubagentStart` guide rendering (`saguide.py`)
// ---------------------------------------------------------------------------

/// Input to `SubagentStart` guide rendering.
#[derive(Clone, Debug, Default)]
pub struct SubagentStartRequest {
    pub project: Option<String>,
    pub agent_type: Option<String>,
    pub guidance: Option<String>,
    pub spawn_steers: Vec<String>,
    pub pinned_lane: Option<PinnedLane>,
}

/// Rendered `SubagentStart` guide and hook envelope.
#[derive(Clone, Debug, PartialEq)]
pub struct SubagentGuide {
    pub lines: Vec<String>,
    pub additional_context: String,
    pub envelope: Value,
    /// Rendered pinned always-on rule lines (when delivered), for once-per-context seen-state stamping.
    pub pinned_text: Option<String>,
}

/// Render `SubagentStart` additionalContext envelope (`saguide.py:payload` + `pinned_lines`).
pub fn render_subagent_start(
    req: &SubagentStartRequest,
    config: &InjectConfig,
) -> Result<Option<SubagentGuide>, PinnedError> {
    let mut head: Vec<String> = Vec::new();
    if config.subagents_count_mode {
        if let Some(text) = &config.subagents_count_mode_text {
            let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
            if !collapsed.is_empty() {
                head.push(collapsed);
            }
        }
    }
    for line in &config.subagent_helper_lines {
        let trimmed = line.trim();
        if !trimmed.is_empty() {
            head.push(trimmed.to_string());
        }
    }

    let is_read_only = req
        .agent_type
        .as_deref()
        .is_some_and(|t| config.read_only_agent_types.iter().any(|ro| ro == t));

    if req.agent_type.as_deref() == Some("explorer") {
        head.push("The one file your task names for the answer, you do write.".to_string());
    }

    let mut steers: Vec<String> = Vec::new();
    if !is_read_only {
        let in_own = req
            .project
            .as_deref()
            .is_some_and(|p| config.own_projects.iter().any(|own| own == p));
        if in_own {
            if let Some(g) = req.guidance.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                head.push(g.to_string());
            }
        }
        steers.extend(
            req.spawn_steers
                .iter()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty()),
        );
    }

    // Charge the helper's own path before admitting rules, but emit it after the shared prefix.
    let scratch = head.iter().position(|line| helper_boundary_key(line) == Some("HELPER_SCRATCH:"));
    let mut lines = head;
    lines.extend(steers);
    let mut pinned_text = None;

    if config.subagents_pinned_rules {
        if let Some(lane) = &req.pinned_lane {
            let mut pin_cfg = config.pinned.clone();
            pin_cfg.drop_why = "subagent brief budget".to_string();
            if let Some(tok_budget) = config.subagent_token_budget {
                let char_allowance = tok_budget.saturating_mul(config.chars_per_token.max(1));
                let already: usize = lines.iter().map(|l| l.chars().count() + 1).sum();
                pin_cfg.pinned_budget = pin_cfg
                    .pinned_budget
                    .min(char_allowance.saturating_sub(already));
            }
            let admitted = pinned_admission(lane, &[], &pin_cfg)?;
            let rendered = render_pinned(&admitted, &pin_cfg);
            if !rendered.is_empty() {
                pinned_text = Some(rendered.join("\n"));
                lines.extend(rendered);
            }
        }
    }

    if lines.is_empty() {
        return Ok(None);
    }
    if let Some(i) = scratch {
        lines[i..].rotate_left(1);
    }
    let additional_context = lines.join("\n");
    let mut specific = Map::new();
    specific.insert(
        "hookEventName".into(),
        Value::String("SubagentStart".to_string()),
    );
    specific.insert(
        "additionalContext".into(),
        Value::String(additional_context.clone()),
    );
    let mut root = Map::new();
    root.insert("hookSpecificOutput".into(), Value::Object(specific));

    Ok(Some(SubagentGuide {
        lines,
        additional_context,
        envelope: Value::Object(root),
        pinned_text,
    }))
}


use fleetd_infra::shell::is_py_space as py_space;

fn py_strip(s: &str) -> &str {
    s.trim_matches(py_space)
}

fn py_lstrip(s: &str) -> &str {
    s.trim_start_matches(py_space)
}

fn py_rstrip(s: &str) -> &str {
    s.trim_end_matches(py_space)
}

fn py_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn cut_head_tail(text: &str, cap: usize, head: usize, tail: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= cap {
        return text.to_string();
    }
    let h: String = chars[..head.min(chars.len())].iter().collect();
    let t_start = chars.len().saturating_sub(tail);
    let t: String = chars[t_start..].iter().collect();
    format!("{h}\n[...]\n{t}")
}

fn extract_tag<'a>(s: &'a str, tag: &str) -> Option<&'a str> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = s.find(&open)? + open.len();
    let rest = &s[start..];
    let end = rest.find(&close)?;
    Some(&rest[..end])
}

fn strip_agent_message_tags(s: &str) -> String {
    let mut cur = s;
    if cur.starts_with("<agent-message") {
        if let Some(gt) = cur.find('>') {
            cur = py_lstrip(&cur[gt + 1..]);
        }
    }
    if let Some(pos) = cur.rfind("</agent-message>") {
        let after = &cur[pos + "</agent-message>".len()..];
        if after.chars().all(py_space) {
            cur = py_rstrip(&cur[..pos]);
        }
    }
    cur.to_string()
}

fn strip_handback_frame(s: &str) -> String {
    const TAG: &str = "[Subagent hand-back]";
    const MARKER: &str = "The report follows:";
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(start) = rest.find(TAG) {
        let Some(rel_end) = rest[start..].find(MARKER) else {
            break;
        };
        out.push_str(&rest[..start]);
        rest = py_lstrip(&rest[start + rel_end + MARKER.len()..]);
    }
    out.push_str(rest);
    out
}

fn strip_harness_lines(s: &str) -> String {
    let mut kept = Vec::new();
    for line in s.split('\n') {
        if line.starts_with("[harness: ") {
            if let Some(close) = line.rfind(']') {
                if line[close + 1..].chars().all(py_space) {
                    kept.push("");
                    continue;
                }
            }
        }
        kept.push(line);
    }
    kept.join("\n")
}

fn strip_chat_headers(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    let bytes = s.as_bytes();
    while i < bytes.len() {
        let rest = &s[i..];
        if rest.starts_with("[fleet chat ") || rest.starts_with("[fab chat ") {
            if let Some(close) = rest.find(']') {
                if !rest[..close].contains('\n') {
                    i += close + 1;
                    while let Some(c) = s[i..].chars().next().filter(|c| py_space(*c)) {
                        i += c.len_utf8();
                    }
                    continue;
                }
            }
        }
        let ch = rest.chars().next().expect("non-empty rest");
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn strip_more_pending_lines(s: &str) -> String {
    s.split('\n')
        .map(|line| {
            if line.starts_with("[fleet chat] more pending — ")
                || line.starts_with("[fab chat] more pending — ")
            {
                ""
            } else {
                line
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn at_word_boundary_before(s: &str, idx: usize) -> bool {
    !s.get(..idx)
        .and_then(|h| h.chars().next_back())
        .is_some_and(py_word)
}

fn at_word_boundary_after(s: &str, idx: usize) -> bool {
    !s.get(idx..).and_then(|t| t.chars().next()).is_some_and(py_word)
}

fn skip_py_space(s: &str, mut j: usize) -> usize {
    while let Some(c) = s[j..].chars().next().filter(|c| py_space(*c)) {
        j += c.len_utf8();
    }
    j
}

fn match_sk_token(s: &str) -> bool {
    let b = s.as_bytes();
    let mut i = 0;
    while i + 11 <= b.len() {
        if &b[i..i + 3] == b"sk-" && at_word_boundary_before(s, i) {
            let mut j = i + 3;
            while j < b.len() && (b[j].is_ascii_alphanumeric() || b[j] == b'_' || b[j] == b'-') {
                j += 1;
            }
            if j - (i + 3) >= 8 {
                return true;
            }
        }
        i += 1;
    }
    false
}

fn match_vck_token(s: &str) -> bool {
    let b = s.as_bytes();
    for i in 0..b.len().saturating_sub(4) {
        if &b[i..i + 4] == b"vck_" && b[i + 4].is_ascii_alphanumeric() && at_word_boundary_before(s, i) {
            return true;
        }
    }
    false
}

fn match_gh_token(s: &str) -> bool {
    let b = s.as_bytes();
    for i in 0..b.len().saturating_sub(11) {
        if b[i] == b'g'
            && b[i + 1] == b'h'
            && matches!(b[i + 2], b'o' | b'p' | b's' | b'u')
            && b[i + 3] == b'_'
            && at_word_boundary_before(s, i)
        {
            let mut j = i + 4;
            while j < b.len() && b[j].is_ascii_alphanumeric() {
                j += 1;
            }
            if j - (i + 4) >= 8 {
                return true;
            }
        }
    }
    false
}

fn match_xox_token(s: &str) -> bool {
    let b = s.as_bytes();
    for i in 0..b.len().saturating_sub(4) {
        if &b[i..i + 3] == b"xox"
            && matches!(b[i + 3], b'a' | b'b' | b'p' | b'r' | b's')
            && b[i + 4] == b'-'
            && at_word_boundary_before(s, i)
        {
            return true;
        }
    }
    false
}

fn match_bearer(s: &str) -> bool {
    let low = s.to_ascii_lowercase();
    let b = low.as_bytes();
    let mut i = 0;
    while i + 6 <= b.len() {
        if &b[i..i + 6] == b"bearer" && at_word_boundary_before(&low, i) {
            let ws_start = i + 6;
            let mut j = skip_py_space(&low, ws_start);
            if j > ws_start {
                let tok_start = j;
                while j < b.len()
                    && (b[j].is_ascii_alphanumeric()
                        || matches!(b[j], b'.' | b'_' | b'~' | b'+' | b'/' | b'=' | b'-'))
                {
                    j += 1;
                }
                if j - tok_start >= 12 {
                    return true;
                }
            }
        }
        i += 1;
    }
    false
}

fn match_hex32(s: &str) -> bool {
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i].is_ascii_hexdigit() && at_word_boundary_before(s, i) {
            let start = i;
            while i < b.len() && b[i].is_ascii_hexdigit() {
                i += 1;
            }
            if i - start >= 32 && at_word_boundary_after(s, i) {
                return true;
            }
        } else {
            i += 1;
        }
    }
    false
}

fn match_base64_40(s: &str) -> bool {
    let b = s.as_bytes();
    let in_run = |c: u8| c.is_ascii_alphanumeric() || c == b'+' || c == b'/';
    let mut i = 0;
    while i < b.len() {
        if !in_run(b[i]) {
            i += 1;
            continue;
        }
        let start = i;
        while i < b.len() && in_run(b[i]) {
            i += 1;
        }
        if i - start >= 40 {
            let (mut digit, mut upper, mut lower) = (false, false, false);
            for c in s[start..].chars() {
                if py_space(c) {
                    break;
                }
                digit |= c.is_ascii_digit();
                upper |= c.is_ascii_uppercase();
                lower |= c.is_ascii_lowercase();
            }
            if digit && upper && lower {
                return true;
            }
        }
    }
    false
}

fn match_email(s: &str) -> bool {
    let b = s.as_bytes();
    let local = |c: u8| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'%' | b'+' | b'-');
    for (idx, &ch) in b.iter().enumerate() {
        if ch != b'@' || idx == 0 || !local(b[idx - 1]) {
            continue;
        }
        let mut right = idx + 1;
        while right < b.len()
            && (b[right].is_ascii_alphanumeric() || matches!(b[right], b'-' | b'.'))
        {
            right += 1;
        }
        let domain = &b[idx + 1..right];
        let Some(dot) = domain.iter().position(|&c| c == b'.') else {
            continue;
        };
        if dot == 0 {
            continue;
        }
        if domain[dot + 1..]
            .windows(2)
            .any(|w| w[0].is_ascii_alphabetic() && w[1].is_ascii_alphabetic())
        {
            return true;
        }
    }
    false
}

fn match_ipv4(s: &str) -> bool {
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i].is_ascii_digit() && at_word_boundary_before(s, i) {
            let mut j = i;
            let mut octets = 0;
            let mut ok = true;
            while octets < IPV4_OCTETS {
                let dstart = j;
                while j < b.len() && b[j].is_ascii_digit() {
                    j += 1;
                }
                let dlen = j - dstart;
                if dlen == 0 || dlen > IPV4_OCTET_DIGITS_MAX {
                    ok = false;
                    break;
                }
                octets += 1;
                if octets < IPV4_OCTETS {
                    if j < b.len() && b[j] == b'.' {
                        j += 1;
                    } else {
                        ok = false;
                        break;
                    }
                }
            }
            if ok && octets == IPV4_OCTETS && at_word_boundary_after(s, j) {
                return true;
            }
        }
        i += 1;
    }
    false
}

fn match_kv_secret(s: &str) -> bool {
    let low = s.to_ascii_lowercase();
    let b = low.as_bytes();
    let keys: &[&[u8]] = &[
        b"api_key",
        b"api-key",
        b"apikey",
        b"secret",
        b"password",
        b"passwd",
        b"token",
    ];
    for i in 0..b.len() {
        for key in keys {
            if !b[i..].starts_with(key) || !at_word_boundary_before(&low, i) {
                continue;
            }
            let j = skip_py_space(&low, i + key.len());
            if j < b.len() && matches!(b[j], b'=' | b':') {
                let j = skip_py_space(&low, j + 1);
                if low[j..]
                    .chars()
                    .take_while(|c| !py_space(*c))
                    .take(KV_SECRET_MIN_CHARS)
                    .count()
                    >= KV_SECRET_MIN_CHARS
                {
                    return true;
                }
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_pinned_hold_reads_its_switch_and_its_cadence() {
        let def = InjectConfig::default();
        assert!(def.pinned_once_per_context);
        assert_eq!((def.pinned_redeliver_every_turns, def.pinned_redeliver_every_notices), (8, 24));
        let off = InjectConfig::default().with_settings(&|k: &str| match k {
            "inject.pinned_once_per_context" => Some(json!(false)),
            _ => None,
        });
        assert!(!off.pinned_once_per_context);
    }

    // danger: refusal: without the explorer start line an explorer helper told to write its one answer file
    // refuses the write and the row's answer never lands.
    #[test]
    fn explorer_start_lines_name_the_one_file_and_others_do_not() {
        let mut cfg = InjectConfig::default();
        cfg.subagent_helper_lines = subagent_helper_lines();
        let explorer = render_subagent_start(
            &SubagentStartRequest {
                agent_type: Some("explorer".into()),
                ..Default::default()
            },
            &cfg,
        )
        .expect("explorer start guide")
        .expect("explorer start guide delivered");
        let ctx = explorer.additional_context;
        assert!(ctx.contains("The one file your task names for the answer, you do write."));

        let builder = render_subagent_start(
            &SubagentStartRequest {
                agent_type: Some("builder".into()),
                ..Default::default()
            },
            &cfg,
        )
        .expect("builder start guide")
        .expect("builder start guide delivered");
        assert!(!builder.additional_context.contains("The one file your task names for the answer, you do write."));
    }

    // danger: lost-data: rewording a fixed helper standing-order line without updating helper_boundary_key breaks
    // helper-orders matching across deploys.
    #[test]
    fn helper_boundary_key_covers_every_shipped_helper_line() {
        let mut keys = BTreeSet::new();
        for line in subagent_helper_lines()
            .into_iter()
            .chain([fleetd_infra::helperplaces::helper_lessons(None), SUBAGENT_OMIT_CLAUDE_MD_SAFETY_LINE.to_owned()])
        {
            let key = helper_boundary_key(&line).unwrap_or_else(|| panic!("unclassified helper line: {line}"));
            assert!(keys.insert(key), "duplicate helper boundary key {key} for {line}");
        }
    }
}
