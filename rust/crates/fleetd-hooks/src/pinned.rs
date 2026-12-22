//! Pinned always-on rule lane admission and rendering.
//!
//! A delivered rule's text is a compression (gloss, else statement), so the first delivered rule
//! also prints the record's own `--source` quote, shortened, under it: a reader can then tell a
//! paraphrase from the owner's record. Its cost is charged to the same budget; a rule with no
//! recorded source says so instead of staying silent.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;

use fleetd_infra::time::UtcTimestamp;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Default pinned rule budget in code points (`_common.PINNED_BUDGET_DEFAULT`).
pub const DEFAULT_PINNED_BUDGET: usize = 1860;
/// Default separate WHO digest budget in code points (`_common.WHO_CAP`).
pub const DEFAULT_WHO_CAP: usize = 600;
/// Default maximum dropped typed IDs named in `pinned_alarm` (`_common.PINNED_DROP_NAMES`).
pub const DEFAULT_DROP_NAMES_CAP: usize = 6;
/// Default maximum dropped typed IDs named in prompt-budget `pinned_alarm`.
pub const DEFAULT_PROMPT_DROP_NAMES_CAP: usize = 3;
/// Default slug length cap (`pk.slug`).
pub const DEFAULT_SLUG_CAP: usize = 60;
/// Default uncharged lane footer (`_common.FOOTER`).
pub const DEFAULT_FOOTER: &str = "[fleet] full text: fleet store get <type>:<id>";
/// Default reason label for dropped gate riders.
pub const DEFAULT_DROP_WHY: &str = "pinned budget";
/// Default character cap on a rule's printed source quote.
pub const DEFAULT_SOURCE_CAP: usize = 120;
/// Said under the first delivered rule when the record carries no source at all.
pub const NO_OWNER_SOURCE: &str = "no owner source";

/// Canonical store type resolution order (`load._TYPE_ORDER`).
pub const TYPE_ORDER: &[&str] = &["prior", "lexicon", "heuristic", "reference"];

/// Configuration for pinned rule admission and rendering (zero hardcoded caps).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PinnedConfig {
    pub pinned_budget: usize,
    pub who_cap: usize,
    pub drop_names_cap: usize,
    pub prompt_drop_names_cap: usize,
    pub slug_cap: usize,
    pub footer: String,
    pub drop_why: String,
    /// Character cap on the source quote printed under the first delivered rule.
    #[serde(default = "default_source_cap")]
    pub source_cap: usize,
    #[serde(default, flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl Default for PinnedConfig {
    fn default() -> Self {
        Self {
            pinned_budget: DEFAULT_PINNED_BUDGET,
            who_cap: DEFAULT_WHO_CAP,
            drop_names_cap: DEFAULT_DROP_NAMES_CAP,
            prompt_drop_names_cap: DEFAULT_PROMPT_DROP_NAMES_CAP,
            slug_cap: DEFAULT_SLUG_CAP,
            footer: DEFAULT_FOOTER.to_string(),
            drop_why: DEFAULT_DROP_WHY.to_string(),
            source_cap: DEFAULT_SOURCE_CAP,
            extra: BTreeMap::new(),
        }
    }
}

fn default_source_cap() -> usize {
    DEFAULT_SOURCE_CAP
}

/// One store entry participating in the pinned lane or its gate corpus.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PinnedEntry {
    pub id: String,
    #[serde(rename = "type", alias = "etype")]
    pub etype: String,
    #[serde(default)]
    pub statement: String,
    #[serde(default)]
    pub gloss: String,
    /// The record's own `source` (the owner's words, or where the rule was adopted from), never invented.
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub confidence: f64,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub load_class: String,
    #[serde(default)]
    pub stamp: String,
    #[serde(default)]
    pub gates: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub valid_until: Option<String>,
    #[serde(default, flatten)]
    pub extra: BTreeMap<String, Value>,
}

/// The prepared pinned lane: sorted always-on entries and the corpus their gates resolve in.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PinnedLane {
    pub always: Vec<PinnedEntry>,
    pub corpus: Vec<PinnedEntry>,
}

/// Why pinned lane admission could not complete.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PinnedError {
    GateUnresolved { rule: String, gate: String },
}

impl fmt::Display for PinnedError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::GateUnresolved { rule, gate } => {
                write!(f, "pinned rule {rule:?} gate {gate:?} did not resolve in corpus")
            }
        }
    }
}

impl std::error::Error for PinnedError {}

/// One rendered or omitted item in the pinned admission plan.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum PlanKind {
    Entry,
    GateEarned,
    Gate,
    GateDropped,
    Cycle,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanItem {
    pub kind: PlanKind,
    pub id: Option<String>,
    pub typed_id: Option<String>,
    pub line: String,
    pub delivered: bool,
}

/// Result of the single rules-first pinned-lane budget walk (`_entries.py:pinned_admission`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PinnedAdmission {
    pub plan: Vec<PlanItem>,
    pub lines: Vec<String>,
    pub ids: Vec<String>,
    /// Typed IDs (`type:slug`) of whole rules omitted due to budget.
    pub dropped: Vec<String>,
    /// Bare IDs of omitted rules for ledger joins.
    pub dropped_ids: Vec<String>,
    /// Total code points charged by delivered rule and gate lines.
    pub used: usize,
    pub budget: usize,
    /// Uncharged lane footer, present when a delivered line used a gloss shorter than its statement.
    pub footer: Option<String>,
    /// WHO digest lines if they fit within `who_cap` (never charged against `budget`).
    pub who: Vec<String>,
    pub who_bytes: usize,
    pub who_fits: bool,
    pub who_cap: usize,
    #[serde(default)]
    pub by_prompt: bool,
    #[serde(default, flatten)]
    pub extra: BTreeMap<String, Value>,
}

/// Build the sorted pinned lane (`load_class == "always"`, confidence desc, recency desc, id asc).
pub fn pinned_lane(candidates: &[PinnedEntry], corpus: Vec<PinnedEntry>) -> PinnedLane {
    let mut always: Vec<(f64, PinnedEntry)> = candidates
        .iter()
        .filter(|e| e.load_class == "always")
        .map(|e| (recency_epoch(&e.stamp), e.clone()))
        .collect();
    always.sort_by(|(ra, a), (rb, b)| {
        b.confidence
            .total_cmp(&a.confidence)
            .then_with(|| rb.total_cmp(ra))
            .then_with(|| a.id.cmp(&b.id))
    });
    PinnedLane {
        always: always.into_iter().map(|(_, e)| e).collect(),
        corpus,
    }
}

/// Whether any always-on entry references a gate.
pub fn needs_corpus(always: &[PinnedEntry]) -> bool {
    always.iter().any(|e| !gate_ids(&e.gates).is_empty())
}

fn relevance_words(text: &str) -> BTreeSet<String> {
    let mut words = BTreeSet::new();
    let mut cur = String::new();
    for ch in text.chars() {
        let low = ch.to_ascii_lowercase();
        let ok = if cur.is_empty() {
            low.is_ascii_alphanumeric()
        } else {
            low.is_ascii_alphanumeric() || matches!(low, '_' | '.' | '/' | '-')
        };
        if ok {
            cur.push(low);
        } else {
            if cur.len() >= 3 {
                words.insert(std::mem::take(&mut cur));
            } else {
                cur.clear();
            }
        }
    }
    if cur.len() >= 3 {
        words.insert(cur);
    }
    words
}

pub(crate) fn order_by_prompt(entries: &mut [PinnedEntry], prompt: &str) {
    let low = prompt.to_ascii_lowercase();
    let prompt_words = relevance_words(&low);
    if prompt_words.is_empty() {
        return;
    }
    let score = |e: &PinnedEntry| -> usize {
        let phrases: Vec<String> = match e.extra.get("keywords") {
            Some(Value::String(s)) => s
                .split(',')
                .map(|k| k.trim().to_ascii_lowercase())
                .filter(|k| !k.is_empty())
                .collect(),
            Some(Value::Array(arr)) => arr
                .iter()
                .filter_map(Value::as_str)
                .map(|k| k.trim().to_ascii_lowercase())
                .filter(|k| !k.is_empty())
                .collect(),
            _ => Vec::new(),
        };
        let phrase_hits = phrases
            .iter()
            .filter(|p| p.len() > 3 && low.contains(p.as_str()))
            .count()
            * 3;
        let combined = format!("{} {} {}", e.id.replace('-', " "), e.gloss, phrases.join(" "));
        let own = relevance_words(&combined);
        phrase_hits + own.intersection(&prompt_words).count()
    };
    let scores: Vec<usize> = entries.iter().map(score).collect();
    let mut indices: Vec<usize> = (0..entries.len()).collect();
    indices.sort_by(|&a, &b| scores[b].cmp(&scores[a]).then_with(|| a.cmp(&b)));
    let ordered: Vec<PinnedEntry> = indices.into_iter().map(|i| entries[i].clone()).collect();
    entries.clone_from_slice(&ordered);
}

/// Compute `type:slug` for a store entry (`pinnedlane.rs:typed_id`).
pub fn typed_id(entry: &PinnedEntry, slug_cap: usize) -> String {
    typed_id_of(&entry.etype, &entry.id, slug_cap)
}

/// [`typed_id`] of a store row's type and id, the key the whisper fire log names a delivered entry by.
pub(crate) fn typed_id_of(etype: &str, raw: &str, slug_cap: usize) -> String {
    let mut key = slug_cap_str(raw, slug_cap);
    if key.ends_with('-') {
        let full: Vec<char> = slug_cap_str(raw, clen(raw)).chars().collect();
        let mut n = clen(&key) + 1;
        while n < full.len() && full[n - 1] == '-' {
            n += 1;
        }
        key = full[..n.min(full.len())].iter().collect();
    }
    format!("{etype}:{key}")
}

fn format_entry_text(entry: &PinnedEntry, text: &str) -> String {
    format_store_line(&entry.etype, entry.confidence, &entry.status, &entry.id, text)
}

pub fn entry_line_whole(entry: &PinnedEntry) -> String {
    let g = py_strip(&entry.gloss);
    let text = if !g.is_empty() { g } else { entry.statement.as_str() };
    format_entry_text(entry, text)
}

/// Render the full unglossed statement line (used to decide whether the uncharged footer is owed).
pub fn entry_line_statement(entry: &PinnedEntry) -> String {
    format_entry_text(entry, &entry.statement)
}

fn gate_line_whole(rule_id: &str, gate: &PinnedEntry) -> String {
    format!("GATE of {rule_id}: {}", entry_line_whole(gate))
}

/// The record's own source, shortened to `cap` characters on a word boundary: the owner's words
/// travel with the rule they compress, so a reader can tell a paraphrase from his record.
pub fn source_line(entry: &PinnedEntry, cap: usize) -> String {
    let src = entry.source.split_whitespace().collect::<Vec<_>>().join(" ");
    // No recorded source, or only one placeholder word ("human", "agent-inferred"): no owner record.
    if src.is_empty()
        || (!src.contains(' ')
            && matches!(
                src.to_ascii_lowercase().as_str(),
                "human" | "agent-inferred" | "agent" | "inferred" | "define" | "harvest"
            ))
    {
        return format!("  ({NO_OWNER_SOURCE})");
    }
    // Shortening drops the quote's tail on a word boundary, never its start.
    let cap = cap.max(8);
    let cut: String = if src.chars().count() <= cap {
        src
    } else {
        let head: String = src.chars().take(cap).collect();
        let at = head.rfind(' ').filter(|i| *i > cap / 2).unwrap_or(head.len());
        format!("{}…", head[..at].trim_end_matches([' ', ',', ';', ':', '-']))
    };
    format!("  (owner source, fleet store get {}: {cut})", entry.id)
}

/// Rules-first whole-or-nothing pinned lane admission (`_entries.py:pinned_admission` + 3:15am ruling).
pub fn pinned_admission<'a>(
    lane: &'a PinnedLane,
    who: &[String],
    config: &PinnedConfig,
) -> Result<PinnedAdmission, PinnedError> {
    let who_bytes: usize = who.iter().map(|l| clen(l)).sum();
    let who_fits = !who.is_empty() && who_bytes <= config.who_cap;
    let selected = &lane.always;
    if selected.is_empty() {
        return Ok(PinnedAdmission {
            plan: Vec::new(),
            lines: Vec::new(),
            ids: Vec::new(),
            dropped: Vec::new(),
            dropped_ids: Vec::new(),
            used: 0,
            budget: config.pinned_budget,
            footer: None,
            who: if who_fits { who.to_vec() } else { Vec::new() },
            who_bytes,
            who_fits,
            who_cap: config.who_cap,
            by_prompt: false,
            extra: BTreeMap::new(),
        });
    }

    let mut by_slug: HashMap<String, Vec<&PinnedEntry>> = HashMap::new();
    for entry in &lane.corpus {
        by_slug
            .entry(slug_cap_str(&entry.id, config.slug_cap))
            .or_default()
            .push(entry);
    }

    let mut sel_gates: Vec<Vec<&PinnedEntry>> = Vec::with_capacity(selected.len());
    for entry in selected {
        let mut resolved = Vec::new();
        for gid in gate_ids(&entry.gates) {
            let hit = resolve_gate(gid, &by_slug, config.slug_cap).ok_or_else(|| {
                PinnedError::GateUnresolved {
                    rule: entry.id.clone(),
                    gate: gid.to_string(),
                }
            })?;
            resolved.push(hit);
        }
        sel_gates.push(resolved);
    }

    let keys: Vec<(String, String)> = selected
        .iter()
        .map(|e| gate_key(e, config.slug_cap))
        .collect();
    let earned: BTreeSet<(String, String)> = keys.iter().cloned().collect();
    let mut as_entry: BTreeMap<(String, String), i64> = BTreeMap::new();
    for key in &keys {
        *as_entry.entry(key.clone()).or_insert(0) += 1;
    }
    let mut namers: HashMap<(String, String), Vec<usize>> = HashMap::new();
    for (j, gates) in sel_gates.iter().enumerate() {
        for gate in gates {
            let gkey = gate_key(gate, config.slug_cap);
            let held = namers.entry(gkey).or_default();
            if held.last() != Some(&j) {
                held.push(j);
            }
        }
    }

    let names = |entry: &PinnedEntry, key: &(String, String)| -> bool {
        gate_ids(&entry.gates)
            .into_iter()
            .filter_map(|g| resolve_gate(g, &by_slug, config.slug_cap))
            .any(|g| gate_key(g, config.slug_cap) == *key)
    };

    let mut changed = true;
    while changed {
        changed = false;
        for (i, key) in keys.iter().enumerate() {
            if as_entry.get(key).copied().unwrap_or(0) == 0 {
                continue;
            }
            for &j in namers.get(key).map(Vec::as_slice).unwrap_or(&[]) {
                let rkey = &keys[j];
                if rkey == key || as_entry.get(rkey).copied().unwrap_or(0) == 0 {
                    continue;
                }
                if names(&selected[i], rkey) && i < j {
                    continue;
                }
                *as_entry.entry(key.clone()).or_insert(0) -= 1;
                changed = true;
                break;
            }
            if changed {
                break;
            }
        }
    }

    // Build base order: each standalone entry followed by its earned gates.
    let mut base: Vec<(PlanKind, &'a PinnedEntry, Option<String>)> = Vec::new();
    let mut placed: BTreeSet<(String, String)> = BTreeSet::new();
    let place = |idx: usize,
                 base: &mut Vec<(PlanKind, &'a PinnedEntry, Option<String>)>,
                 placed: &mut BTreeSet<(String, String)>| {
        let entry = &selected[idx];
        base.push((PlanKind::Entry, entry, None));
        placed.insert(keys[idx].clone());
        for gate in &sel_gates[idx] {
            let gkey = gate_key(gate, config.slug_cap);
            if earned.contains(&gkey) && !placed.contains(&gkey) {
                base.push((PlanKind::GateEarned, *gate, Some(entry.id.clone())));
                placed.insert(gkey);
            }
        }
    };
    for (idx, key) in keys.iter().enumerate() {
        if as_entry.get(key).copied().unwrap_or(0) > 0 && !placed.contains(key) {
            place(idx, &mut base, &mut placed);
        }
    }
    for (idx, key) in keys.iter().enumerate() {
        if !placed.contains(key) {
            place(idx, &mut base, &mut placed);
        }
    }

    let mut plan: Vec<PlanItem> = Vec::new();
    let mut delivered_rows: Vec<(PlanKind, &PinnedEntry, String)> = Vec::new();
    let mut used: usize = 0;
    let mut rendered_keys: BTreeSet<(String, String)> = BTreeSet::new();
    let mut dropped: Vec<String> = Vec::new();
    let mut dropped_ids: Vec<String> = Vec::new();
    let mut lines: Vec<String> = Vec::new();
    let mut ids: Vec<String> = Vec::new();
    // The first delivered rule carries one source line (its record's own quote, shortened) under it,
    // charged to the same budget so the lane stays whole-or-nothing.
    let mut source_owed = true;

    for (kind, entry, rule_id) in &base {
        let line = match kind {
            PlanKind::Entry => entry_line_whole(entry),
            _ => gate_line_whole(rule_id.as_deref().unwrap_or(""), entry),
        };
        let with_source = if *kind == PlanKind::Entry && source_owed {
            Some(source_line(entry, config.source_cap))
        } else {
            None
        };
        let source_len = with_source.as_ref().map_or(0, |s| clen(s) + 1);
        let line_len = clen(&line) + source_len;
        let tid = typed_id(entry, config.slug_cap);
        let delivered = used.saturating_add(line_len) <= config.pinned_budget;
        if delivered {
            used += line_len;
            rendered_keys.insert(gate_key(entry, config.slug_cap));
            lines.push(line.clone());
            if let Some(src) = with_source {
                source_owed = false;
                lines.push(src);
            }
            ids.push(entry.id.clone());
            delivered_rows.push((*kind, *entry, line.clone()));
        } else {
            dropped.push(tid.clone());
            dropped_ids.push(entry.id.clone());
        }
        plan.push(PlanItem {
            kind: *kind,
            id: Some(entry.id.clone()),
            typed_id: Some(tid),
            line,
            delivered,
        });
    }

    // Rider gates for delivered entries, spending remaining budget.
    let allowance = config.pinned_budget.saturating_sub(used);
    let mut spent: usize = 0;
    let delivered_entries: Vec<&PinnedEntry> = delivered_rows
        .iter()
        .filter(|(kind, _, _)| *kind == PlanKind::Entry)
        .map(|(_, entry, _)| *entry)
        .collect();

    for entry in delivered_entries {
        let rkey = gate_key(entry, config.slug_cap);
        let rule_tid = typed_id(entry, config.slug_cap);
        let idx = selected
            .iter()
            .position(|s| std::ptr::eq(s, entry))
            .unwrap_or(0);
        for gate in &sel_gates[idx] {
            let gkey = gate_key(gate, config.slug_cap);
            if rendered_keys.contains(&gkey) {
                continue;
            }
            let gate_tid = typed_id(gate, config.slug_cap);
            if names(gate, &rkey) {
                let line = format!(
                    "GATE of {rule_tid} CYCLE: {gate_tid} names {rule_tid} as its own gate — fleet store gates {gate_tid} --remove {rule_tid}"
                );
                used += clen(&line);
                lines.push(line.clone());
                ids.push(gate.id.clone());
                plan.push(PlanItem {
                    kind: PlanKind::Cycle,
                    id: None,
                    typed_id: Some(gate_tid),
                    line,
                    delivered: true,
                });
                rendered_keys.insert(gkey);
                continue;
            }
            let line = gate_line_whole(&entry.id, gate);
            let line_len = clen(&line);
            if spent.saturating_add(line_len) > allowance {
                let drop_line = format!(
                    "GATE of {rule_tid} DROPPED ({}): {gate_tid} — fleet store get {gate_tid}",
                    config.drop_why
                );
                used += clen(&drop_line);
                lines.push(drop_line.clone());
                ids.push(gate.id.clone());
                plan.push(PlanItem {
                    kind: PlanKind::GateDropped,
                    id: Some(gate.id.clone()),
                    typed_id: Some(gate_tid),
                    line: drop_line,
                    delivered: true,
                });
            } else {
                spent += line_len;
                used += line_len;
                lines.push(line.clone());
                ids.push(gate.id.clone());
                delivered_rows.push((PlanKind::Gate, *gate, line.clone()));
                plan.push(PlanItem {
                    kind: PlanKind::Gate,
                    id: Some(gate.id.clone()),
                    typed_id: Some(gate_tid),
                    line,
                    delivered: true,
                });
            }
            rendered_keys.insert(gkey);
        }
    }

    // Uncharged footer is owed whenever a delivered entry/gate rendered a gloss shorter than its
    // full statement line.
    let footer_owed = delivered_rows
        .iter()
        .any(|(_, entry, line)| !line.ends_with(&entry_line_statement(entry)));
    let footer = footer_owed.then(|| config.footer.clone());

    Ok(PinnedAdmission {
        plan,
        lines,
        ids,
        dropped,
        dropped_ids,
        used,
        budget: config.pinned_budget,
        footer,
        who: if who_fits { who.to_vec() } else { Vec::new() },
        who_bytes,
        who_fits,
        who_cap: config.who_cap,
        by_prompt: false,
        extra: BTreeMap::new(),
    })
}

pub fn pinned_alarm(admitted: &PinnedAdmission, config: &PinnedConfig) -> Option<String> {
    if admitted.dropped.is_empty() {
        return None;
    }
    let cap = if admitted.by_prompt {
        config.prompt_drop_names_cap
    } else {
        config.drop_names_cap
    }
    .max(1);
    let shown: Vec<&str> = admitted.dropped.iter().take(cap).map(String::as_str).collect();
    let tail = if admitted.dropped.len() > shown.len() {
        format!(" (+{} more)", admitted.dropped.len() - shown.len())
    } else {
        String::new()
    };
    if admitted.by_prompt {
        return Some(format!(
            "[fleet pinned] {} more rule(s) this prompt's words did not reach (inject.prompt_budget): {}{}",
            admitted.dropped.len(),
            shown.join(", "),
            tail
        ));
    }
    Some(format!(
        "[fleet pinned] {} always-on rule(s) did NOT fit the {}B rule budget ({}B charged by {} delivered) and were NOT delivered: {}{} — gloss them shorter (fleet store gloss <id> --set TEXT) or they stay dark",
        admitted.dropped.len(),
        admitted.budget,
        admitted.used,
        admitted.ids.len(),
        shown.join(", "),
        tail
    ))
}

/// Render admitted pinned lines + WHO (if fitting) + uncharged footer + uncharged omitted-rules alarm.
pub fn render_pinned(admitted: &PinnedAdmission, config: &PinnedConfig) -> Vec<String> {
    let mut out = admitted.lines.clone();
    if admitted.who_fits {
        out.extend(admitted.who.iter().cloned());
    }
    if let Some(footer) = &admitted.footer {
        out.push(footer.clone());
    }
    if let Some(alarm) = pinned_alarm(admitted, config) {
        out.push(alarm);
    }
    out
}

fn gate_key(entry: &PinnedEntry, slug_cap: usize) -> (String, String) {
    (entry.etype.clone(), slug_cap_str(&entry.id, slug_cap))
}

fn gate_ids(gates: &[String]) -> Vec<&str> {
    gates
        .iter()
        .map(|g| py_strip(g))
        .filter(|g| !g.is_empty())
        .collect()
}

fn split_gate(gid: &str, slug_cap: usize) -> (Option<&str>, String) {
    if let Some((etype, rest)) = gid.split_once(':') {
        let etype = py_strip(etype);
        let rest = py_strip(rest);
        if !etype.is_empty() && !rest.is_empty() {
            return (Some(etype), slug_cap_str(rest, slug_cap));
        }
    }
    (None, slug_cap_str(gid, slug_cap))
}

fn resolve_gate<'a>(
    gid: &str,
    by_slug: &HashMap<String, Vec<&'a PinnedEntry>>,
    slug_cap: usize,
) -> Option<&'a PinnedEntry> {
    let (want, slug) = split_gate(gid, slug_cap);
    let mut hits: Vec<&PinnedEntry> = by_slug
        .get(&slug)
        .map(|rows| {
            rows.iter()
                .copied()
                .filter(|r| want.is_none_or(|t| r.etype == t))
                .collect()
        })
        .unwrap_or_default();
    hits.sort_by_key(|r| {
        TYPE_ORDER
            .iter()
            .position(|t| *t == r.etype)
            .unwrap_or(TYPE_ORDER.len())
    });
    hits.first().copied()
}

fn format_store_line(
    etype: &str,
    confidence: f64,
    status: &str,
    id: &str,
    body: &str,
) -> String {
    let tag = line_tag(etype, confidence);
    let sep = if tag.is_empty() { "" } else { " " };
    let prov = if status == "provisional" {
        "[provisional] "
    } else {
        ""
    };
    format!("{prov}{tag}{sep}{id}: {body}")
}

pub(crate) fn line_tag(etype: &str, confidence: f64) -> String {
    match etype {
        "prior" => {
            if confidence >= 1.0 {
                "PREMISE".to_string()
            } else {
                format!("PRIOR {}", py_fixed2(confidence))
            }
        }
        "lexicon" => "TERM".to_string(),
        "heuristic" => "MOVE".to_string(),
        "reference" => "REF".to_string(),
        _ => String::new(),
    }
}

fn py_fixed2(x: f64) -> String {
    match x {
        0.125 => "0.12".to_string(),
        0.375 => "0.38".to_string(),
        0.625 => "0.62".to_string(),
        0.875 => "0.88".to_string(),
        _ => format!("{x:.2}"),
    }
}

fn recency_epoch(stamp: &str) -> f64 {
    let trimmed = py_strip(stamp);
    if trimmed.is_empty() {
        return 0.0;
    }
    UtcTimestamp::parse_iso_utc(trimmed)
        .map(UtcTimestamp::as_unix_f64)
        .unwrap_or(0.0)
}

fn slug_cap_str(s: &str, cap: usize) -> String {
    let replaced: String = s
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let low = replaced.trim_matches('-').to_lowercase();
    let cut: String = low.chars().take(cap).collect();
    if cut.is_empty() {
        "default".to_string()
    } else {
        cut
    }
}

fn clen(s: &str) -> usize {
    s.chars().count()
}

use fleetd_infra::shell::is_py_space as py_space;

fn py_strip(s: &str) -> &str {
    s.trim_matches(py_space)
}

fleetd_infra::heap_size!(PinnedEntry; id, etype, statement, gloss, source, status, load_class, stamp, gates, valid_until, extra);
