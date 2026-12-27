//! Content-surviving recovery for dead `path:line` citations, read-time only.
//!
//! derived from sig-v2 `sig-vcs/src/anchor.rs` stages 3 (`Edited`, :565-632) and 5 (`Fuzzy`,
//! :711-835), plus the shared helpers they lean on (`normalize_anchor_text` from
//! `sig-proto/src/discussion.rs:10-34`, `anchor/trigrams.rs` whole, `has_min_fuzzy_entropy`
//! :21-33, `looks_binary` :228-230, `LineIndex` :81-149, `neighborhood_matches` :374-409,
//! `normalized_line_digests` :366-372), dual-licensed under MIT OR Apache-2.0:
//!   Copyright (c) 2026 Ember Arlynx, Alif Jakir, and Contributors (MIT / Apache-2.0).
//!
//! Fleet cites are single lines, so `map_overlapping_hunk_hull` (:266-364) is specialized to a
//! point span and the `Symbol` stage (:634-709, tree-sitter) is dropped: `symbol_path` stays
//! `None`, which makes `symbol_swapped`/`symbol_moved_away`/`relocated_sym_elsewhere` constant
//! false and reduces `accepts_edited` to its symbol-free arms. Exact/Shifted stay in
//! `lineremap.rs`; this module only answers "where did the cited content go" for cites the hunk
//! algebra marked `modified`/`deleted`. Blake3 content/line digests become the normalized strings
//! themselves — set membership is all the port needs, so no hash dependency is added.
//!
//! Behavior is tested at the real boundary in `citenote.rs`'s real-checkout fixtures (edited,
//! far-moved fuzzy, deleted-then-moved, and the stays-dead orphan case), not duplicated here.

use crate::lineremap::DiffHunkWire;
use std::collections::BTreeSet;

const FUZZY_THRESHOLD: f64 = 0.80;
const MIN_FUZZY_NON_TRIVIAL_CHARS: usize = 8;
const MIN_FUZZY_DISTINCT_CHARS: usize = 4;
const MIN_FUZZY_SECOND_BEST_MARGIN_BPS: u16 = 800;
const EDITED_SHARED_LINE_SIM: f64 = 0.35;
const EDITED_NEIGHBOR_SIM: f64 = 0.45;
const FUZZY_CANDIDATE_FLOOR: f64 = 0.70;

/// A recovered citation target: the 1-based line on the tip side and how sure the port is.
pub(crate) struct RecoveredLine {
    pub(crate) line: u32,
    /// `"edited"` (hull digest/neighborhood match) or `"fuzzy"` (sliding-window trigram scan).
    pub(crate) kind: &'static str,
    /// Similarity in basis points (`10_000` == exact normalized-content match).
    pub(crate) bps: u16,
}

/// `sig-proto/src/discussion.rs:10-34` `normalize_anchor_text`: drop blank lines, trim, collapse
/// whitespace runs to one space, join with `\n`.
fn normalize_anchor_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if !out.is_empty() {
            out.push('\n');
        }
        let mut prev_ws = false;
        for ch in trimmed.chars() {
            if ch.is_whitespace() {
                if !prev_ws {
                    out.push(' ');
                    prev_ws = true;
                }
            } else {
                out.push(ch);
                prev_ws = false;
            }
        }
    }
    out
}

/// `anchor.rs:21-33` `has_min_fuzzy_entropy`: enough non-whitespace mass and alphabet to be
/// recognizable content rather than a brace or keyword.
fn has_min_fuzzy_entropy(text: &str) -> bool {
    let mut non_ws = 0usize;
    let mut distinct = BTreeSet::new();
    for ch in text.chars() {
        if !ch.is_whitespace() {
            non_ws += 1;
            if distinct.len() < MIN_FUZZY_DISTINCT_CHARS {
                distinct.insert(ch);
            }
        }
    }
    non_ws >= MIN_FUZZY_NON_TRIVIAL_CHARS && distinct.len() >= MIN_FUZZY_DISTINCT_CHARS
}

/// `anchor.rs:228-230` `looks_binary`.
fn looks_binary(bytes: &[u8]) -> bool {
    bytes.iter().take(8192).any(|&b| b == 0)
}

/// `anchor.rs:81-149` `LineIndex`, reduced to what the two stages read: lines, count, span join.
struct LineIndex<'a> {
    lines: Vec<&'a str>,
}

impl<'a> LineIndex<'a> {
    fn new(source: &'a str) -> Self {
        Self { lines: source.lines().collect() }
    }

    fn line_count(&self) -> u32 {
        self.lines.len() as u32
    }

    /// 1-based inclusive `[start..=end]` joined with `\n` (sig-v2 `slice_span` minus byte offsets).
    fn slice_span(&self, start: u32, end: u32) -> Option<String> {
        if start == 0 || end < start {
            return None;
        }
        self.lines.get((start - 1) as usize..end as usize).map(|ls| ls.join("\n"))
    }

    fn line_text(&self, line_1based: u32) -> Option<&'a str> {
        line_1based.checked_sub(1).and_then(|i| self.lines.get(i as usize)).copied()
    }
}

/// `anchor/trigrams.rs` `build_char_trigrams_vec`: sorted multiset of char 3-grams with counts.
fn build_char_trigrams(norm: &str, out: &mut Vec<([char; 3], u32)>) {
    out.clear();
    let chars: Vec<char> = norm.chars().collect();
    if chars.is_empty() {
        return;
    }
    if chars.len() < 3 {
        let mut padded = ['\0'; 3];
        for (i, &c) in chars.iter().enumerate() {
            padded[i] = c;
        }
        out.push((padded, 1));
        return;
    }
    out.reserve(chars.len() - 2);
    for win in chars.windows(3) {
        out.push(([win[0], win[1], win[2]], 1));
    }
    out.sort_unstable_by_key(|(g, _)| *g);
    let mut write = 0usize;
    for read in 1..out.len() {
        if out[write].0 == out[read].0 {
            out[write].1 += out[read].1;
        } else {
            write += 1;
            out[write] = out[read];
        }
    }
    out.truncate(write + 1);
}

/// `anchor/trigrams.rs` `sorted_trigram_metrics`: `(jaccard, cosine)` over sorted gram multisets.
fn sorted_trigram_metrics(a: &[([char; 3], u32)], b: &[([char; 3], u32)]) -> (f64, f64) {
    if a.is_empty() && b.is_empty() {
        return (1.0, 1.0);
    }
    if a.is_empty() || b.is_empty() {
        return (0.0, 0.0);
    }
    let (mut i, mut j, mut inter, mut union) = (0usize, 0usize, 0u64, 0u64);
    let (mut dot, mut norm_a, mut norm_b) = (0f64, 0f64, 0f64);
    while i < a.len() && j < b.len() {
        let (ka, ca) = a[i];
        let (kb, cb) = b[j];
        match ka.cmp(&kb) {
            std::cmp::Ordering::Equal => {
                inter += u64::from(ca.min(cb));
                union += u64::from(ca.max(cb));
                let (fa, fb) = (f64::from(ca), f64::from(cb));
                dot += fa * fb;
                norm_a += fa * fa;
                norm_b += fb * fb;
                i += 1;
                j += 1;
            }
            std::cmp::Ordering::Less => {
                union += u64::from(ca);
                let fa = f64::from(ca);
                norm_a += fa * fa;
                i += 1;
            }
            std::cmp::Ordering::Greater => {
                union += u64::from(cb);
                let fb = f64::from(cb);
                norm_b += fb * fb;
                j += 1;
            }
        }
    }
    while i < a.len() {
        union += u64::from(a[i].1);
        let fa = f64::from(a[i].1);
        norm_a += fa * fa;
        i += 1;
    }
    while j < b.len() {
        union += u64::from(b[j].1);
        let fb = f64::from(b[j].1);
        norm_b += fb * fb;
        j += 1;
    }
    let jaccard = if union == 0 { 0.0 } else { inter as f64 / union as f64 };
    let denom = norm_a.sqrt() * norm_b.sqrt();
    let cosine = if denom <= f64::EPSILON { 0.0 } else { (dot / denom).clamp(0.0, 1.0) };
    (jaccard, cosine)
}

/// `anchor/trigrams.rs` `similarity_to_bps`.
fn similarity_to_bps(sim: f64) -> u16 {
    (sim.clamp(0.0, 1.0) * 10_000.0).round() as u16
}

/// `trigram_jaccard_similarity`/`trigram_cosine_similarity` max, for the one-shot Edited check.
fn trigram_sim(a: &str, b: &str) -> f64 {
    let (mut ga, mut gb) = (Vec::new(), Vec::new());
    build_char_trigrams(&normalize_anchor_text(a), &mut ga);
    build_char_trigrams(&normalize_anchor_text(b), &mut gb);
    let (jac, cos) = sorted_trigram_metrics(&ga, &gb);
    cos.max(jac)
}

/// `anchor.rs:266-364` `map_overlapping_hunk_hull`, specialized to the point span a fleet cite is:
/// a cited line inside a changed hunk maps to the hunk's corresponding new line; inside a pure
/// deletion (`new_lines == 0`) there is no candidate and `None` keeps the cite honestly dead.
/// A pure-insertion hunk (`old_lines == 0`) can never overlap a point (`old_start < end` fails
/// when `start == end`), matching `hunk_overlaps_span`/the hull's own guard.
fn edited_candidate(line: u32, hunks: &[DiffHunkWire], max_target_lines: u32) -> Option<(u32, u32)> {
    if max_target_lines == 0 {
        return None;
    }
    let mut min_new: Option<u32> = None;
    let mut max_new: Option<u32> = None;
    for h in hunks {
        if h.old_lines == 0 {
            continue;
        }
        let old_end = h.old_start.saturating_add(h.old_lines - 1);
        if old_end < line {
            continue;
        }
        if h.old_start > line {
            break;
        }
        if h.new_lines == 0 {
            return None;
        }
        let rel = line.saturating_sub(h.old_start).min(h.new_lines - 1);
        let cand = h.new_start.saturating_add(rel);
        min_new = Some(min_new.map_or(cand, |m: u32| m.min(cand)));
        max_new = Some(max_new.map_or(cand, |m: u32| m.max(cand)));
    }
    let start = min_new?.clamp(1, max_target_lines);
    let end = max_new.unwrap_or(start).clamp(start, max_target_lines);
    Some((start, end))
}

/// `anchor.rs:366-372` `normalized_line_digests` with the normalized line itself as the digest —
/// set intersection is the only use, so equality semantics are unchanged and no hash is needed.
fn normalized_line_set(text: &str) -> BTreeSet<String> {
    text.lines()
        .map(normalize_anchor_text)
        .filter(|l| l.chars().filter(|c| !c.is_whitespace()).count() >= 4)
        .collect()
}

/// `anchor.rs:374-409` `neighborhood_matches`: the ±1/±2 border lines around a span must share at
/// least one entropy-qualified normalized line, so a lone low-content token cannot drift.
fn neighborhood_matches(
    orig: &LineIndex<'_>,
    orig_start: u32,
    orig_end: u32,
    target: &LineIndex<'_>,
    cand_start: u32,
    cand_end: u32,
) -> bool {
    fn border(idx: &LineIndex<'_>, start: u32, end: u32) -> BTreeSet<String> {
        let mut set = BTreeSet::new();
        for line_no in [
            start.saturating_sub(2),
            start.saturating_sub(1),
            end.saturating_add(1),
            end.saturating_add(2),
        ] {
            if line_no == 0 || (line_no >= start && line_no <= end) {
                continue;
            }
            if let Some(raw) = idx.line_text(line_no) {
                let norm = normalize_anchor_text(raw);
                if has_min_fuzzy_entropy(&norm) {
                    set.insert(norm);
                }
            }
        }
        set
    }
    let orig_border = border(orig, orig_start, orig_end);
    let cand_border = border(target, cand_start, cand_end);
    if orig_border.is_empty() || cand_border.is_empty() {
        return false;
    }
    !orig_border.is_disjoint(&cand_border)
}

/// Recover the tip-side line that still carries the content cited at `line` (1-based) in the
/// `base` blob, or `None` when the content is gone or ambiguous. `hunks` are the same
/// `base..tip` `--unified=0` headers `lineremap` already parsed; sig-v2 diffs the two blobs
/// directly, which for endpoint blobs is the same hunk algebra.
pub(crate) fn recover_line(
    base: &str,
    tip: &str,
    line: u32,
    hunks: &[DiffHunkWire],
) -> Option<RecoveredLine> {
    if looks_binary(base.as_bytes()) || looks_binary(tip.as_bytes()) {
        return None;
    }
    let orig_idx = LineIndex::new(base);
    let target_idx = LineIndex::new(tip);
    if line == 0 || target_idx.line_count() == 0 {
        return None;
    }
    let orig_slice = orig_idx.slice_span(line, line)?;

    // Stage 3 `Edited` — the hunk-mapped candidate survives on content digest, shared line
    // digests, or neighborhood match. `symbol_swapped`/`symbol_moved_away` are constant false
    // without a symbol path, leaving the three symbol-free acceptance arms.
    if let Some((cand_start, cand_end)) = edited_candidate(line, hunks, target_idx.line_count()) {
        if let Some(cand_slice) = target_idx.slice_span(cand_start, cand_end) {
            let orig_norm = normalize_anchor_text(&orig_slice);
            let cand_norm = normalize_anchor_text(&cand_slice);
            let enough_entropy = has_min_fuzzy_entropy(&orig_slice);
            let neighbor_ok =
                neighborhood_matches(&orig_idx, line, line, &target_idx, cand_start, cand_end);
            // sig-v2 compares blake3 digests of `anchor.content_blake3`/`orig_digest`; the fleet
            // "anchor" is the base line itself, so normalized-string equality is the same test.
            let exact_norm =
                !cand_norm.is_empty() && cand_norm == orig_norm && (enough_entropy || neighbor_ok);
            let sim = trigram_sim(&orig_slice, &cand_slice);
            let orig_lines = normalized_line_set(&orig_slice);
            let cand_lines = normalized_line_set(&cand_slice);
            let shared_line = !orig_lines.is_empty() && !orig_lines.is_disjoint(&cand_lines);
            let accepts = exact_norm
                || (enough_entropy && shared_line && sim >= EDITED_SHARED_LINE_SIM)
                || (enough_entropy && neighbor_ok && sim >= EDITED_NEIGHBOR_SIM);
            if accepts {
                return Some(RecoveredLine {
                    line: cand_start,
                    kind: "edited",
                    bps: if exact_norm { 10_000 } else { similarity_to_bps(sim) },
                });
            }
        }
    }

    // Stage 5 `Fuzzy` — best 1..=2-line sliding window over the whole tip file at
    // `max(jaccard, cosine) >= 0.80`, gated by the entropy floor and a strict best-vs-second-best
    // disjoint margin so repeated boilerplate cannot re-anchor ambiguously.
    let orig_norm_str = normalize_anchor_text(&orig_slice);
    if !has_min_fuzzy_entropy(&orig_norm_str) {
        return None;
    }
    let total_lines = target_idx.line_count();
    let min_win = 1u32.min(total_lines);
    let max_win = 2u32.min(total_lines);
    let mut best_window: Option<(u32, u32, f64)> = None;
    let mut candidate_windows: Vec<(u32, u32, f64)> = Vec::new();
    let orig_char_len = orig_norm_str.chars().count();
    let mut orig_grams = Vec::new();
    build_char_trigrams(&orig_norm_str, &mut orig_grams);
    let mut cand_grams = Vec::with_capacity(orig_grams.len() + 16);
    let orig_blank = orig_idx.line_text(line).is_some_and(|l| l.trim().is_empty());
    for win_len in min_win..=max_win {
        let last_start = total_lines.saturating_sub(win_len - 1);
        for ws in 1..=last_start {
            let we = ws + win_len - 1;
            if !orig_blank && target_idx.line_text(ws).is_some_and(|l| l.trim().is_empty()) {
                continue;
            }
            if !orig_blank && target_idx.line_text(we).is_some_and(|l| l.trim().is_empty()) {
                continue;
            }
            let Some(cand_txt) = target_idx.slice_span(ws, we) else { continue };
            let cand_norm = normalize_anchor_text(&cand_txt);
            if cand_norm.is_empty() {
                continue;
            }
            let cand_char_len = cand_norm.len();
            // Fast conservative length-ratio prefilter: past 3x (or 2.5x at >=8 chars) neither
            // 3-gram measure can reach 0.80.
            if cand_char_len.saturating_mul(3) < orig_norm_str.len()
                || orig_norm_str.len().saturating_mul(3) < cand_char_len
                || (orig_char_len >= 8
                    && (cand_norm.chars().count().saturating_mul(5) < orig_char_len * 2
                        || orig_char_len.saturating_mul(5) < cand_norm.chars().count() * 2))
            {
                continue;
            }
            build_char_trigrams(&cand_norm, &mut cand_grams);
            let (jac, cos) = sorted_trigram_metrics(&orig_grams, &cand_grams);
            let score = cos.max(jac);
            if score >= FUZZY_THRESHOLD {
                let replace = match best_window {
                    None => true,
                    Some((prev_s, prev_e, prev_score)) => {
                        if (score - prev_score).abs() > 1e-6 {
                            score > prev_score
                        } else {
                            let cur_len_diff = (we - ws + 1).abs_diff(1);
                            let prev_len_diff = (prev_e - prev_s + 1).abs_diff(1);
                            if cur_len_diff != prev_len_diff {
                                cur_len_diff < prev_len_diff
                            } else {
                                ws.abs_diff(line) < prev_s.abs_diff(line)
                            }
                        }
                    }
                };
                if replace {
                    best_window = Some((ws, we, score));
                }
            }
            if score >= FUZZY_CANDIDATE_FLOOR {
                candidate_windows.push((ws, we, score));
            }
        }
    }
    let (ws, we, score) = best_window?;
    let best_bps = similarity_to_bps(score);
    let second_best_disjoint_bps = candidate_windows
        .iter()
        .filter(|(c_ws, c_we, _)| *c_we < ws || *c_ws > we)
        .map(|(_, _, s)| similarity_to_bps(*s))
        .max()
        .unwrap_or(0);
    if best_bps.saturating_sub(second_best_disjoint_bps) >= MIN_FUZZY_SECOND_BEST_MARGIN_BPS {
        return Some(RecoveredLine { line: ws, kind: "fuzzy", bps: best_bps });
    }
    None
}

