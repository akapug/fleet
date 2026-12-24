//! Runtime settings readers for `store.*` write, lifecycle, lint, and duplicate-note controls.

use crate::settings_ops::raw_setting_value;
use crate::store_model::StoreEntry;
use fleetd_infra::regex::{python as py_regex, Regex};
use serde_json::Value;
use std::path::Path;

const DEFAULT_SUPERSEDED_STATUSES: &[&str] = &["delete_eligible", "superseded"];
const DEFAULT_ROUTING_SEATS: &[&str] = &[
    "codex", "claude", "opus", "sonnet", "haiku", "fable", "grok", "kimi", "gemini", "devin",
    "qwen", "ds4", "deepseek", "glm", "cursor", "muse", "spark",
];
const DEFAULT_ROUTING_SHAPES: &[&str] = &[
    r"\brout(?:e|es|ed|ing)\b[^.;:\n]{0,40}\b{seat}\w*",
    r"\b{seat}\w*[^.;:\n]{0,25}\brout(?:e|es|ed|ing)\b",
    r"\b{seat}\w*[ -](?:lanes?|subagents?|workforce|workhorse|capacity|headroom)\b",
    r"\blanes per\b",
    r"\bworkforce\b",
    r"(?m)^give {seat}\w*$",
    r"\bgive {seat}\w*\s+(?:the\s+|more\s+|its\s+)?(?:lanes?|rows?|work|builds?|reviews?|reads?)\b",
];

const DEFAULT_ROUTING_CONFIDENCE_CAP: f64 = 0.7;
const MIN_ROUTING_CONFIDENCE_CAP: f64 = 0.05;
const MAX_ROUTING_CONFIDENCE_CAP: f64 = 0.99;

const DEFAULT_DUP_NOTE_MIN_WORDS: usize = 5;
const DEFAULT_DUP_NOTE_MIN_PROBES: usize = 2;
const DEFAULT_DUP_NOTE_TOP_CELLS: usize = 2;

const DEFAULT_PREMISE_PLACEHOLDER_SOURCES: &[&str] = &[
    "human",
    "explicit",
    "agent",
    "agent-inferred",
    "inferred",
    "asked-once",
    "owner",
    "x",
    "-",
    "?",
    "none",
    "unknown",
];

/// Effective mode for `store.premise_warrant` on `fleet store add premise`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PremiseWarrantMode {
    Refuse,
    Report,
}

/// Effective permission mode for `store.retract_permission`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RetractPermission {
    Permissive,
    OwnerForRules,
    ApproveAll,
}

fn read_words_setting(state_root: &Path, key: &str, default: &[&str]) -> Vec<String> {
    match raw_setting_value(state_root, key) {
        Some(Value::Array(items)) => items
            .into_iter()
            .filter_map(|v| v.as_str().map(|s| s.trim().to_string()))
            .filter(|s| !s.is_empty())
            .collect(),
        Some(Value::String(text)) => text
            .split(|c: char| c == ',' || c.is_whitespace())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect(),
        _ => default.iter().map(|s| (*s).to_string()).collect(),
    }
}

fn read_usize_setting(state_root: &Path, key: &str, default: usize, min: usize, max: usize) -> usize {
    let raw = match raw_setting_value(state_root, key) {
        Some(Value::Number(n)) => n.as_u64().map(|v| v as usize),
        Some(Value::String(s)) => s.trim().parse::<usize>().ok(),
        _ => None,
    };
    raw.unwrap_or(default).clamp(min, max)
}

fn escape_regex_literal(text: &str) -> String {
    const REGEX_META: &str = r"\.+*?()|[]{}^$";
    let mut out = String::with_capacity(text.len() + 4);
    for ch in text.chars() {
        if REGEX_META.contains(ch) {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

/// Casefolded status names treated as the superseded stage (`store.superseded_statuses`).
pub(crate) fn superseded_statuses(state_root: &Path) -> Vec<String> {
    read_words_setting(
        state_root,
        "store.superseded_statuses",
        DEFAULT_SUPERSEDED_STATUSES,
    )
    .into_iter()
    .map(|s| s.to_ascii_lowercase())
    .collect()
}

/// Seat/family words substituted for `{seat}` in `store.routing_shapes` (`store.routing_seats`).
pub(crate) fn routing_seats(state_root: &Path) -> Vec<String> {
    read_words_setting(state_root, "store.routing_seats", DEFAULT_ROUTING_SEATS)
        .into_iter()
        .map(|s| s.to_ascii_lowercase())
        .collect()
}

/// Compiled case-insensitive routing/capacity shape matchers (`store.routing_shapes`).
pub(crate) fn routing_shape_regexes(state_root: &Path) -> Vec<Regex> {
    let seats = routing_seats(state_root);
    let seat_alt = if seats.is_empty() {
        None
    } else {
        let escaped: Vec<String> = seats.iter().map(|s| escape_regex_literal(s)).collect();
        Some(format!("(?:{})", escaped.join("|")))
    };
    let templates = read_words_setting(state_root, "store.routing_shapes", DEFAULT_ROUTING_SHAPES);
    let mut compiled = Vec::new();
    for raw in templates {
        let expanded = if raw.contains("{seat}") {
            let Some(ref alt) = seat_alt else {
                continue;
            };
            raw.replace("{seat}", alt)
        } else {
            raw
        };
        let pattern = format!("(?i){expanded}");
        if let Ok(re) = py_regex(&pattern) {
            compiled.push(re);
        }
    }
    compiled
}

/// Highest confidence a routing or capacity prior may hold (`store.routing_confidence_cap`).
pub(crate) fn routing_confidence_cap(state_root: &Path) -> f64 {
    let raw = match raw_setting_value(state_root, "store.routing_confidence_cap") {
        Some(Value::Number(n)) => n.as_f64(),
        Some(Value::String(s)) => s.trim().parse::<f64>().ok(),
        _ => None,
    };
    match raw {
        Some(v) if v.is_finite() => v.clamp(MIN_ROUTING_CONFIDENCE_CAP, MAX_ROUTING_CONFIDENCE_CAP),
        _ => DEFAULT_ROUTING_CONFIDENCE_CAP,
    }
}

/// Whether `statement` or any comma-separated keyword cell matches a configured routing/capacity shape.
pub(crate) fn is_routing_prior(state_root: &Path, statement: &str, keywords: &str) -> bool {
    let matchers = routing_shape_regexes(state_root);
    if matchers.is_empty() {
        return false;
    }
    let stmt_low = statement.to_ascii_lowercase();
    if matchers.iter().any(|re| re.is_match(&stmt_low)) {
        return true;
    }
    for cell in keywords.split(',').map(str::trim).filter(|c| !c.is_empty()) {
        let cell_low = cell.to_ascii_lowercase();
        if matchers.iter().any(|re| re.is_match(&cell_low)) {
            return true;
        }
    }
    false
}

/// Extra casefolded owner names accepted in `--owner-said` besides `"owner"` (`store.owner_names`).
pub(crate) fn owner_names(state_root: &Path) -> Vec<String> {
    read_words_setting(state_root, "store.owner_names", &[])
        .into_iter()
        .map(|s| s.to_ascii_lowercase())
        .collect()
}

/// Whether a retraction's `--owner-said` names the owner as a whole word (casefolded).
pub(crate) fn warrant_names_owner(state_root: &Path, text: &str) -> bool {
    let extra = owner_names(state_root);
    let lower = text.to_ascii_lowercase();
    for word in lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| !w.is_empty())
    {
        if word == "owner" || extra.iter().any(|name| name == word) {
            return true;
        }
    }
    false
}

/// Effective permission mode for `fleet store retract` / `retire` (`store.retract_permission`).
/// Absent/null defaults to `Permissive`; unknown or non-string values fail closed as `ApproveAll`.
pub(crate) fn retract_permission(state_root: &Path) -> RetractPermission {
    match raw_setting_value(state_root, "store.retract_permission") {
        None | Some(Value::Null) => RetractPermission::Permissive,
        Some(Value::String(s)) => match s.trim().to_ascii_lowercase().as_str() {
            "permissive" => RetractPermission::Permissive,
            "owner_for_rules" => RetractPermission::OwnerForRules,
            "approve_all" => RetractPermission::ApproveAll,
            _ => RetractPermission::ApproveAll,
        },
        _ => RetractPermission::ApproveAll,
    }
}

/// Whether `entry` is a rule (certain prior / premise) or pinned entry for `owner_for_rules`.
pub(crate) fn is_protected_rule(entry: &StoreEntry) -> bool {
    (entry.entry_type == "prior" && entry.confidence >= 1.0 - 1e-9)
        || entry.pin
        || entry.load_class == "always"
}

/// Thresholds `(min_words, min_probes, top_cells)` for near-duplicate notes on `fleet store add`.
pub(crate) fn dup_note_thresholds(state_root: &Path) -> (usize, usize, usize) {
    let min_words = read_usize_setting(
        state_root,
        "store.dup_note_min_words",
        DEFAULT_DUP_NOTE_MIN_WORDS,
        1,
        100,
    );
    let min_probes = read_usize_setting(
        state_root,
        "store.dup_note_min_probes",
        DEFAULT_DUP_NOTE_MIN_PROBES,
        1,
        100,
    );
    let top_cells = read_usize_setting(
        state_root,
        "store.dup_note_top_cells",
        DEFAULT_DUP_NOTE_TOP_CELLS,
        1,
        100,
    );
    (min_words, min_probes, top_cells)
}

/// Casefolded placeholder source words that carry no premise warrant (`store.premise_placeholder_sources`).
pub(crate) fn premise_placeholder_sources(state_root: &Path) -> Vec<String> {
    read_words_setting(
        state_root,
        "store.premise_placeholder_sources",
        DEFAULT_PREMISE_PLACEHOLDER_SOURCES,
    )
    .into_iter()
    .map(|s| s.to_ascii_lowercase())
    .collect()
}

/// Whether `source` carries a premise warrant: non-empty, not an unfilled `<template>` slot,
/// and not one of `store.premise_placeholder_sources` (casefolded).
pub(crate) fn has_premise_warrant(state_root: &Path, source: &str) -> bool {
    let trimmed = source.trim();
    if trimmed.is_empty() {
        return false;
    }
    if trimmed.len() >= 2
        && trimmed.starts_with('<')
        && trimmed.ends_with('>')
        && !trimmed[1..trimmed.len() - 1].contains('<')
        && !trimmed[1..trimmed.len() - 1].contains('>')
    {
        return false;
    }
    let low = trimmed.to_ascii_lowercase();
    let placeholders = premise_placeholder_sources(state_root);
    !placeholders.iter().any(|p| p == &low)
}

/// Effective mode for `fleet store add premise` when a new premise carries no warrant (`store.premise_warrant`).
/// Defaults to `Refuse`; `"report"` lets it mint with a note; unknown values fail closed as `Refuse`.
pub(crate) fn premise_warrant_mode(state_root: &Path) -> PremiseWarrantMode {
    match raw_setting_value(state_root, "store.premise_warrant") {
        Some(Value::String(s)) if s.trim().eq_ignore_ascii_case("report") => {
            PremiseWarrantMode::Report
        }
        _ => PremiseWarrantMode::Refuse,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store_cmd_argv::parse_argv;
    use crate::store_cmd_write::{cmd_add, cmd_lifecycle};
    use crate::store_model::{
        load_all_rows, split_gate, write_entry_cas, StoreEntry, STATUS_LIVE,
    };
    use crate::store_verbs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static SEQ: AtomicUsize = AtomicUsize::new(0);

    /// Resolve one entry by `id` or `type:id`, the way `store get` does: exact slug, typed head honoured.
    fn get_row(root: &Path, query: &str, project: Option<&str>, now: f64) -> Option<StoreEntry> {
        let (want_type, want_slug) = split_gate(query);
        load_all_rows(root, project, now)
            .into_iter()
            .filter(|e| e.slug == want_slug && want_type.is_none_or(|t| e.entry_type == t))
            .min_by_key(|e| {
                crate::store_model::TYPE_ORDER
                    .iter()
                    .position(|t| *t == e.entry_type)
                    .unwrap_or(crate::store_model::TYPE_ORDER.len())
            })
    }

    /// The global store of a fleet home of its own: a project's store is its sibling, so a root right under the temp dir
    /// left `<temp>/alpha/premises/prior-cap-ok.md` behind and every later run found it live.
    fn temp_root(tag: &str) -> PathBuf {
        let n = SEQ.fetch_add(1, Ordering::SeqCst);
        let home = std::env::temp_dir().join(format!(
            "fleetd-store-wire-{tag}-{}-{n}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&home);
        let dir = home.join("_global");
        std::fs::create_dir_all(dir.join("premises")).unwrap();
        dir
    }

    fn drop_root(root: &Path) {
        let _ = std::fs::remove_dir_all(root.parent().unwrap());
    }

    fn write_settings(root: &Path, body: &str) {
        std::fs::write(root.join("settings.json"), body).unwrap();
    }

    fn seed_prior(root: &Path, id: &str, status: &str, statement: &str, keywords: &str, conf: f64, pin: bool) {
        let mut entry = StoreEntry {
            entry_type: "prior".into(),
            id: id.into(),
            slug: id.into(),
            legacy: false,
            term_scope: "global".into(),
            status: status.into(),
            statement: statement.into(),
            moves: String::new(),
            gloss: String::new(),
            keywords: keywords.into(),
            alias_triggers: String::new(),
            canonical: String::new(),
            gates: String::new(),
            gate_probes: String::new(),
            confidence: conf,
            load_class: if pin { "always".into() } else { "jit".into() },
            pin,
            project: String::new(),
            scope: "global".into(),
            source_root: "fleet-global".into(),
            path: root.join("premises").join(format!("prior-{id}.md")),
            valid_until: String::new(),
            stated_ts: "2026-12-18T00:00:00Z".into(),
            last_updated: "2026-12-18T00:00:00Z".into(),
            evidence: Vec::new(),
            superseded_by: String::new(),
            retracted_reason: String::new(),
            owner_said: String::new(),
            body: String::new(),
            display: Default::default(),
        };
        entry.display.source = "owner 2026-12-18: test seed".into();
        write_entry_cas(root, &entry, None).unwrap();
    }

    #[test]
    fn superseded_statuses_override_controls_lint_successor_check() {
        let root = temp_root("sup-status");
        seed_prior(&root, "legacy-row", "archived_old", "Old rule", "alpha", 0.8, false);
        let now = 1_765_000_000.0;

        let default_issues = store_verbs::lint(&root, None, now);
        assert!(
            !default_issues.iter().any(|i| i.code == "superseded_missing_successor"),
            "default should not treat archived_old as superseded: {default_issues:?}"
        );

        write_settings(&root, r#"{"store.superseded_statuses": ["archived_old"]}"#);
        let custom_issues = store_verbs::lint(&root, None, now);
        assert!(
            custom_issues
                .iter()
                .any(|i| i.id == "legacy-row" && i.code == "superseded_missing_successor"),
            "override should flag archived_old without successor: {custom_issues:?}"
        );
        drop_root(&root);
    }

    #[test]
    fn routing_seats_shapes_and_cap_overrides_enforce_add_evidence_and_lint() {
        let root = temp_root("routing-cap");
        let now = 1_765_000_000.0;

        // Custom seat word + custom shape + custom cap 0.55.
        write_settings(
            &root,
            r#"{
                "store.routing_seats": ["zirconbot"],
                "store.routing_shapes": ["\\bassign\\s+{seat}\\b"],
                "store.routing_confidence_cap": 0.55
            }"#,
        );
        assert!(is_routing_prior(&root, "Always assign zirconbot first", ""));
        assert!(!is_routing_prior(&root, "Always assign codex first", ""));

        // cmd_add refuses above custom cap 0.55 even when dated and scoped.
        let (_out, err, rc) = cmd_add(
            &root,
            &[
                "prior",
                "cap-high | Always assign zirconbot first | 0.65 | zirconkw",
                "--until",
                "2027-01-01T00:00:00Z",
            ],
            Some("alpha"),
            "seat-a",
            now,
        );
        assert_eq!(rc, 1, "should refuse routing prior over 0.55 cap");
        assert!(err.contains("0.55"), "err={err}");

        // cmd_add allows at 0.50 when dated and project-scoped.
        let (_out, err, rc) = cmd_add(
            &root,
            &[
                "prior",
                "cap-ok | Always assign zirconbot first | 0.50 | zirconkw",
                "--until",
                "2027-01-01T00:00:00Z",
            ],
            Some("alpha"),
            "seat-a",
            now,
        );
        assert_eq!(rc, 0, "dated scoped routing prior under cap should succeed: {err}");

        // Each evidence nudge honors the custom cap: 0.50 + 0.30 would be 0.80, but the cap holds it at 0.55.
        for (ts, reason) in [
            ("2026-12-18T00:00:00Z", "confirmed in replay"),
            ("2026-12-18T00:01:00Z", "second replay"),
        ] {
            let ns = parse_argv("evidence", &[ts, "cap-ok", "0.30", reason]).unwrap();
            let (_out, err, rc) = cmd_lifecycle(&root, "evidence", &ns, Some("alpha"), "seat-a", false, now);
            assert_eq!(rc, 0, "err={err}");
            let loaded = get_row(&root, "cap-ok", Some("alpha"), now).unwrap();
            assert!((loaded.confidence - 0.55).abs() < 1e-6, "got {}", loaded.confidence);
        }

        // Lowering cap to 0.40 causes lint to flag cap-ok.
        write_settings(
            &root,
            r#"{
                "store.routing_seats": ["zirconbot"],
                "store.routing_shapes": ["\\bassign\\s+{seat}\\b"],
                "store.routing_confidence_cap": 0.40
            }"#,
        );
        let issues = store_verbs::lint(&root, Some("alpha"), now);
        assert!(
            issues
                .iter()
                .any(|i| i.id == "cap-ok" && i.code == "routing_confidence_over_cap"),
            "lint should flag routing prior over custom 0.40 cap: {issues:?}"
        );
        drop_root(&root);
    }

    #[test]
    fn owner_names_override_admits_custom_owner_word_in_retract() {
        let root = temp_root("owner-names");
        let now = 1_765_000_000.0;
        seed_prior(&root, "owner-rule", STATUS_LIVE, "Keep latch shut", "latchkw", 1.0, false);

        let ns = parse_argv(
            "retract",
            &[
                "2026-12-18T00:00:00Z",
                "owner-rule",
                "--owner-said",
                "alice 2026-12-18: open the latch now",
            ],
        )
        .unwrap();
        let (_out, err, rc) = cmd_lifecycle(&root, "retract", &ns, None, "seat-a", false, now);
        assert_ne!(rc, 0, "default should refuse non-owner warrant word");
        assert!(err.contains("store.owner_names"), "err={err}");

        write_settings(&root, r#"{"store.owner_names": ["alice"]}"#);
        let (out, err, rc) = cmd_lifecycle(&root, "retract", &ns, None, "seat-a", false, now);
        assert_eq!(rc, 0, "custom owner name should be accepted: err={err}");
        assert!(out.contains("RETRACTED 'owner-rule'"), "out={out}");
        drop_root(&root);
    }

    #[test]
    fn retract_permission_override_gates_retire_and_retract_by_authority() {
        let root = temp_root("retract-perm");
        let now = 1_765_000_000.0;
        seed_prior(&root, "pinned-rule", STATUS_LIVE, "Base rule", "basekw", 1.0, true);
        seed_prior(&root, "soft-belief", STATUS_LIVE, "Soft belief", "softkw", 0.6, false);

        // owner_for_rules blocks non-owner on pinned/certain rule, allows non-rule, allows owner.
        write_settings(&root, r#"{"store.retract_permission": "owner_for_rules"}"#);
        let ns_rule = parse_argv("retire", &["2026-12-18T00:00:00Z", "pinned-rule", "done"]).unwrap();
        let (_out, err, rc) = cmd_lifecycle(&root, "retire", &ns_rule, None, "seat-a", false, now);
        assert_ne!(rc, 0, "owner_for_rules must refuse non-owner on certain/pinned rule");
        assert!(err.contains("store.retract_permission"), "err={err}");

        let ns_soft = parse_argv("retire", &["2026-12-18T00:00:00Z", "soft-belief", "done"]).unwrap();
        let (_out, err, rc) = cmd_lifecycle(&root, "retire", &ns_soft, None, "seat-a", false, now);
        assert_eq!(rc, 0, "owner_for_rules must allow non-owner on soft belief: {err}");

        let (_out, err, rc) = cmd_lifecycle(&root, "retire", &ns_rule, None, "", true, now);
        assert_eq!(rc, 0, "owner_for_rules must allow verified owner on rule: {err}");

        // Unknown value fails closed as approve_all even on a soft belief.
        seed_prior(&root, "soft-two", STATUS_LIVE, "Second soft belief", "soft2kw", 0.6, false);
        write_settings(&root, r#"{"store.retract_permission": "bogus_mode"}"#);
        let ns_soft2 = parse_argv("retire", &["2026-12-18T00:00:00Z", "soft-two", "done"]).unwrap();
        let (_out, _err, rc) = cmd_lifecycle(&root, "retire", &ns_soft2, None, "seat-a", false, now);
        assert_ne!(rc, 0, "unknown retract_permission must fail closed as approve_all");
        let (_out, err, rc) = cmd_lifecycle(&root, "retire", &ns_soft2, None, "", true, now);
        assert_eq!(rc, 0, "verified owner succeeds under fail-closed approve_all: {err}");
        drop_root(&root);
    }

    #[test]
    fn dup_note_thresholds_overrides_control_near_duplicate_note_on_add() {
        let root = temp_root("dup-note");
        let now = 1_765_000_000.0;
        let (_out_seed, err_seed, rc_seed) = cmd_add(
            &root,
            &["prior", "orig-thermal | Check thermal valve gauge | 0.7 | thermal valve, coolant manifold"],
            None,
            "seat-a",
            now,
        );
        assert_eq!(rc_seed, 0, "seed add failed: {err_seed}");

        // With default min_words=5, 4 shared words ("thermal valve" + "coolant manifold") prints no note.
        let (out_def, err_def, rc_def) = cmd_add(
            &root,
            &["prior", "dup-a | Inspect thermal valve | 0.6 | thermal valve, coolant manifold"],
            None,
            "seat-a",
            now + 1.0,
        );
        assert_eq!(rc_def, 0, "err={err_def}");
        assert!(!out_def.contains("near-duplicate"), "default min_words=5 should not trigger on 4 words: {out_def}");

        // Lowering min_words=4, min_probes=2, top_cells=3 triggers overlap leg on 4 shared words & 2 shared probes.
        write_settings(
            &root,
            r#"{
                "store.dup_note_min_words": 4,
                "store.dup_note_min_probes": 2,
                "store.dup_note_top_cells": 3
            }"#,
        );
        let (out_ov, err_ov, rc_ov) = cmd_add(
            &root,
            &["prior", "dup-b | Inspect thermal valve again | 0.6 | thermal valve, coolant manifold"],
            None,
            "seat-a",
            now + 2.0,
        );
        assert_eq!(rc_ov, 0, "err={err_ov}");
        assert!(
            out_ov.contains("near-duplicate of 'orig-thermal'"),
            "override min_words=4, min_probes=2 should emit near-duplicate note: {out_ov}"
        );

        // Raising min_probes=5 and lowering top_cells=1 triggers via the top_cells leg instead.
        write_settings(
            &root,
            r#"{
                "store.dup_note_min_words": 2,
                "store.dup_note_min_probes": 5,
                "store.dup_note_top_cells": 1
            }"#,
        );
        let (out_top, err_top, rc_top) = cmd_add(
            &root,
            &["prior", "dup-c | Third thermal valve check | 0.6 | thermal valve"],
            None,
            "seat-a",
            now + 3.0,
        );
        assert_eq!(rc_top, 0, "err={err_top}");
        assert!(
            out_top.contains("near-duplicate of 'orig-thermal'"),
            "override top_cells=1 should emit near-duplicate note via rank leg: {out_top}"
        );
        drop_root(&root);
    }

    #[test]
    fn premise_placeholder_sources_and_warrant_mode_defaults_match_shipped_catalog() {
        let root = temp_root("warrant-defaults");
        assert_eq!(premise_warrant_mode(&root), PremiseWarrantMode::Refuse);
        let placeholders = premise_placeholder_sources(&root);
        assert_eq!(
            placeholders,
            vec![
                "human",
                "explicit",
                "agent",
                "agent-inferred",
                "inferred",
                "asked-once",
                "owner",
                "x",
                "-",
                "?",
                "none",
                "unknown",
            ]
        );
        for bad in ["", "   ", "human", "HUMAN", "inferred", "<who, when: their words>"] {
            assert!(
                !has_premise_warrant(&root, bad),
                "default should reject placeholder/template {bad:?}"
            );
        }
        assert!(has_premise_warrant(&root, "owner 2026-12-18: keep the latch shut"));
        drop_root(&root);
    }

    #[test]
    fn premise_warrant_and_placeholder_overrides_control_add_warrant_and_confirm() {
        let root = temp_root("warrant-behavior");
        let now = 1_765_000_000.0;

        // 1. Default store.premise_warrant=refuse blocks unwarranted add premise (default source="human").
        let (_out, err, rc) = cmd_add(
            &root,
            &["premise", "w-refused | Never bypass latch | latchkw"],
            None,
            "seat-a",
            now,
        );
        assert_eq!(rc, 1, "default refuse must reject placeholder source");
        assert!(err.contains("--source"), "refusal must name --source cure: {err}");
        assert!(get_row(&root, "w-refused", None, now).is_none());

        // Template slot is also refused; real warrant succeeds.
        let (_out, _err, rc_tpl) = cmd_add(
            &root,
            &[
                "premise",
                "w-tpl | Never bypass latch | latchkw",
                "--source",
                "<who, when: their words>",
            ],
            None,
            "seat-a",
            now,
        );
        assert_eq!(rc_tpl, 1, "unfilled <template> slot must be refused");

        let (_out, err_ok, rc_ok) = cmd_add(
            &root,
            &[
                "premise",
                "w-valid | Keep latch shut | latchkw",
                "--source",
                "owner 2026-12-18: keep latch shut",
            ],
            None,
            "seat-a",
            now,
        );
        assert_eq!(rc_ok, 0, "warranted premise must succeed: {err_ok}");

        // 2. Rewrite of a non-LIVE premise already on disk is never refused by store.premise_warrant.
        seed_prior(&root, "w-existing", "retired", "Old retired premise", "oldkw", 1.0, false);
        let (_out, err_rw, rc_rw) = cmd_add(
            &root,
            &["premise", "w-existing | Rewritten premise | oldkw"],
            None,
            "seat-a",
            now + 1.0,
        );
        assert_eq!(rc_rw, 0, "rewrite of existing premise must not be refused: {err_rw}");

        // 3. store.premise_warrant=report lets an unwarranted premise mint with a note.
        write_settings(&root, r#"{"store.premise_warrant": "report"}"#);
        assert_eq!(premise_warrant_mode(&root), PremiseWarrantMode::Report);
        let (out_rep, err_rep, rc_rep) = cmd_add(
            &root,
            &["premise", "w-reported | Minted under report mode | repkw"],
            None,
            "seat-a",
            now + 2.0,
        );
        assert_eq!(rc_rep, 0, "report mode must allow mint: {err_rep}");
        assert!(out_rep.contains("store.premise_warrant=report"), "out={out_rep}");

        // 4. Custom store.premise_placeholder_sources overrides which words are rejected on add & warrant.
        write_settings(
            &root,
            r#"{
                "store.premise_warrant": "refuse",
                "store.premise_placeholder_sources": ["bot-stub"]
            }"#,
        );
        let (_out, _err, rc_stub) = cmd_add(
            &root,
            &[
                "premise",
                "w-stub | Blocked by custom placeholder | stubkw",
                "--source",
                "BOT-STUB",
            ],
            None,
            "seat-a",
            now + 3.0,
        );
        assert_eq!(rc_stub, 1, "custom placeholder word must be refused casefolded");

        let (_out, err_hum, rc_hum) = cmd_add(
            &root,
            &["premise", "w-hum | Allowed once human removed from placeholders | humkw"],
            None,
            "seat-a",
            now + 3.0,
        );
        assert_eq!(rc_hum, 0, "removed placeholder 'human' must be accepted: {err_hum}");

        // fleet store warrant refuses custom placeholder and accepts real warrant; print branch uses same check.
        let ns_bad = parse_argv("warrant", &["w-valid", "bot-stub"]).unwrap();
        let (_out, err_wb, rc_wb) = cmd_lifecycle(&root, "warrant", &ns_bad, None, "seat-a", false, now + 4.0);
        assert_ne!(rc_wb, 0, "warrant must refuse custom placeholder: {err_wb}");

        let ns_good = parse_argv("warrant", &["w-valid", "owner 2026-12-18: updated quote"]).unwrap();
        let (_out, err_wg, rc_wg) = cmd_lifecycle(&root, "warrant", &ns_good, None, "seat-a", false, now + 4.0);
        assert_eq!(rc_wg, 0, "warrant must accept real source: {err_wg}");

        // 5. fleet store confirm keeps an existing warrant instead of overwriting with "explicit",
        //    and writes "explicit" when the source is a placeholder.
        let (_out, err_c1, rc_c1) = cmd_add(
            &root,
            &[
                "prior",
                "c-warranted | Candidate with real warrant | 0.8 | cwkw",
                "--candidate",
                "--source",
                "owner 2026-12-18: keep this warrant",
            ],
            None,
            "seat-a",
            now + 5.0,
        );
        assert_eq!(rc_c1, 0, "err={err_c1}");
        let ns_c1 = parse_argv("confirm", &["c-warranted"]).unwrap();
        let (_out, err_cf1, rc_cf1) = cmd_lifecycle(&root, "confirm", &ns_c1, None, "seat-a", false, now + 6.0);
        assert_eq!(rc_cf1, 0, "err={err_cf1}");
        let e1 = get_row(&root, "c-warranted", None, now + 6.0).unwrap();
        assert_eq!(e1.display.source, "owner 2026-12-18: keep this warrant");

        let (_out, err_c2, rc_c2) = cmd_add(
            &root,
            &[
                "prior",
                "c-stub | Candidate with placeholder warrant | 0.8 | cskw",
                "--candidate",
                "--source",
                "bot-stub",
            ],
            None,
            "seat-a",
            now + 5.0,
        );
        assert_eq!(rc_c2, 0, "err={err_c2}");
        let ns_c2 = parse_argv("confirm", &["c-stub"]).unwrap();
        let (_out, err_cf2, rc_cf2) = cmd_lifecycle(&root, "confirm", &ns_c2, None, "seat-a", false, now + 6.0);
        assert_eq!(rc_cf2, 0, "err={err_cf2}");
        let e2 = get_row(&root, "c-stub", None, now + 6.0).unwrap();
        assert_eq!(e2.display.source, "explicit");

        drop_root(&root);
    }
}
