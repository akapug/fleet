//! Pure per-file structured merge policy for the land door (C3 + Tweak 4).
//!
//! The C3 append-only/keyed-JSONL rules and the Tweak 4 `prior_commit` pin validator live here.
//! Companion modules handle `checks/budgets.json` with its budget admissions (checks/admissions/budget), the shipped
//! settings catalogs (shipped_fleet.json and shipped_fab.json), and `*/src/lib.rs` module-declaration union.

use serde_json::Value;
use std::collections::{HashMap, HashSet};

mod budgets;
mod keyed_json;
mod mod_decls;

pub use budgets::{merge_duty_budgets, parse_budget_admissions, BudgetClause};
use keyed_json::{merge_keyed_json, SHIPPED_CATALOGS};
pub use mod_decls::{merge_mod_decls, mod_decl_ident};

pub(super) const DEFAULT_MANIFEST_PIN_FIELD: &str = "prior_commit";
/// The budget admissions' directory: the companion record of checks/budgets.json (checks/settings.json admissions_dir).
pub const DEFAULT_BUDGET_ADMISSIONS: &str = "checks/admissions/budget";

/// The three sides of one file in a 3-way merge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sides<'a> {
    pub base: &'a str,
    pub ours: &'a str,
    pub theirs: &'a str,
}

/// Structured merge rule assigned to a repository-relative path pattern.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MergeRule {
    /// Strict byte-prefix append-only text (a hand-appended log).
    AppendOnly,
    /// Line-delimited JSON objects keyed by a required non-empty string field.
    KeyedJsonl { key_field: String },
    /// JSON object keyed by member name, optionally with a named map of individually keyed entries.
    KeyedJson { entries_field: Option<String> },
    /// Manifest JSON holding a pinned 40-hex lowercase `prior_commit` SHA.
    ManifestCommitPin { pin_field: String },
    /// `checks/budgets.json`: backed duty-budget raises compose against the companion budget admissions, whose three
    /// sides are read under `admissions_path` (each a JSONL rendering of the side's admission files).
    DutyBudgets { admissions_path: String },
    /// `*/src/lib.rs`: sides that only add one-line module declarations compose.
    ModDeclUnion,
}

/// One path-pattern entry in a [`MergePolicy`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PolicyRule {
    pub pattern: String,
    pub rule: MergeRule,
}

/// Outcome of a structured 3-way merge or pin validation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MergeOutcome {
    /// Structured merge succeeded and produced the merged file contents.
    Merged(String),
    /// Manifest pin validated/merged and resolved to an exact 40-hex lowercase SHA.
    Pinned(String),
    /// Merge refused fail-closed with an exact reason.
    Refused(String),
}

impl MergeOutcome {
    pub fn is_refused(&self) -> bool {
        matches!(self, Self::Refused(_))
    }

    pub fn merged(&self) -> Option<&str> {
        match self {
            Self::Merged(content) => Some(content.as_str()),
            Self::Pinned(_) | Self::Refused(_) => None,
        }
    }

    pub fn pinned(&self) -> Option<&str> {
        match self {
            Self::Pinned(sha) => Some(sha.as_str()),
            Self::Merged(_) | Self::Refused(_) => None,
        }
    }
}

/// Config-driven table mapping repo-relative paths to structured merge rules.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergePolicy {
    pub rules: Vec<PolicyRule>,
}

impl MergePolicy {
    pub fn new(rules: Vec<PolicyRule>) -> Self {
        Self { rules }
    }

    pub fn default_policy() -> Self {
        Self {
            rules: vec![
                PolicyRule {
                    pattern: "ledger/duty*.jsonl".to_string(),
                    rule: MergeRule::KeyedJsonl {
                        key_field: "id".to_string(),
                    },
                },
                PolicyRule {
                    pattern: "ledger/divergences.jsonl".to_string(),
                    rule: MergeRule::KeyedJsonl {
                        key_field: "id".to_string(),
                    },
                },
                PolicyRule {
                    pattern: "ledger/routes-duty1.jsonl".to_string(),
                    rule: MergeRule::KeyedJsonl {
                        key_field: "op".to_string(),
                    },
                },
                PolicyRule {
                    pattern: "ledger/tests/inventory.jsonl".to_string(),
                    rule: MergeRule::KeyedJsonl {
                        key_field: "module".to_string(),
                    },
                },
                PolicyRule {
                    pattern: "ledger/manifest.json".to_string(),
                    rule: MergeRule::ManifestCommitPin {
                        pin_field: DEFAULT_MANIFEST_PIN_FIELD.to_string(),
                    },
                },
                PolicyRule {
                    pattern: "checks/budgets.json".to_string(),
                    rule: MergeRule::DutyBudgets {
                        admissions_path: DEFAULT_BUDGET_ADMISSIONS.to_string(),
                    },
                },
                PolicyRule {
                    pattern: SHIPPED_CATALOGS.to_string(),
                    rule: MergeRule::KeyedJson {
                        entries_field: Some("keys".to_string()),
                    },
                },
                PolicyRule {
                    pattern: "*/src/lib.rs".to_string(),
                    rule: MergeRule::ModDeclUnion,
                },
                PolicyRule {
                    pattern: "*/tests/suite*.rs".to_string(),
                    rule: MergeRule::ModDeclUnion,
                },
            ],
        }
    }

    /// Parse a policy table from a JSON settings document (`{"rules": [...]}`).
    pub fn from_json(raw: &str) -> Result<Self, String> {
        let doc: Value = serde_json::from_str(raw)
            .map_err(|err| format!("merge_policy: invalid JSON: {err}"))?;
        let obj = doc
            .as_object()
            .ok_or_else(|| "merge_policy: root must be a JSON object".to_string())?;
        let entries = obj
            .get("rules")
            .and_then(Value::as_array)
            .ok_or_else(|| "merge_policy: missing 'rules' array".to_string())?;

        let mut rules = Vec::with_capacity(entries.len());
        for (idx, entry) in entries.iter().enumerate() {
            let map = entry
                .as_object()
                .ok_or_else(|| format!("merge_policy: rule[{idx}] must be an object"))?;
            let pattern = require_non_empty_string(map, "pattern", idx)?;
            let kind = require_non_empty_string(map, "kind", idx)?;
            let rule = match kind.as_str() {
                "append_only" => MergeRule::AppendOnly,
                "keyed_jsonl" => MergeRule::KeyedJsonl {
                    key_field: require_non_empty_string(map, "key_field", idx)?,
                },
                "keyed_json" => MergeRule::KeyedJson {
                    entries_field: map
                        .contains_key("entries_field")
                        .then(|| require_non_empty_string(map, "entries_field", idx))
                        .transpose()?,
                },
                "manifest_prior_pin" => MergeRule::ManifestCommitPin {
                    pin_field: require_non_empty_string(map, "pin_field", idx)?,
                },
                "duty_budgets_json" => MergeRule::DutyBudgets {
                    admissions_path: require_non_empty_string(map, "admissions_path", idx)?,
                },
                "mod_decl_union" => MergeRule::ModDeclUnion,
                other => {
                    return Err(format!(
                        "merge_policy: rule[{idx}] unknown rule kind '{other}'"
                    ));
                }
            };
            rules.push(PolicyRule { pattern, rule });
        }
        Ok(Self { rules })
    }

    /// Look up the first matching rule for a repo-relative path.
    pub fn rule_for(&self, path: &str) -> Option<&MergeRule> {
        if !is_safe_repo_relative_path(path) {
            return None;
        }
        self.rules
            .iter()
            .find(|entry| pattern_matches(&entry.pattern, path))
            .map(|entry| &entry.rule)
    }

    /// Run the configured structured merge rule for one file whose three sides are given alone. A rule that reads
    /// a companion file (budgets) refuses here; the door calls [`Self::merge_in_tree`].
    pub fn merge(&self, path: &str, base: &str, ours: &str, theirs: &str) -> MergeOutcome {
        let sides = Sides { base, ours, theirs };
        self.merge_in_tree(path, |p| (p == path).then_some(sides))
    }

    /// Run the configured structured merge rule for `path`, reading any file's three sides through `sides`,
    /// failing closed when the path is unconfigured or a side it needs is not supplied.
    pub fn merge_in_tree<'a>(
        &self,
        path: &str,
        sides: impl Fn(&str) -> Option<Sides<'a>>,
    ) -> MergeOutcome {
        let Some(rule) = self.rule_for(path) else {
            return MergeOutcome::Refused(format!("no_merge_rule: {path}"));
        };
        let Some(Sides { base, ours, theirs }) = sides(path) else {
            return MergeOutcome::Refused(format!("no_sides: {path}"));
        };
        match rule {
            MergeRule::AppendOnly => merge_append_only(base, ours, theirs),
            MergeRule::KeyedJsonl { key_field } => merge_keyed_jsonl(key_field, base, ours, theirs),
            MergeRule::KeyedJson { entries_field } => {
                merge_keyed_json(Sides { base, ours, theirs }, entries_field.as_deref())
            }
            MergeRule::ManifestCommitPin { pin_field } => {
                merge_manifest_pin_field(base, ours, theirs, pin_field)
            }
            MergeRule::DutyBudgets { admissions_path } => match sides(admissions_path) {
                Some(admissions) => merge_duty_budgets(Sides { base, ours, theirs }, admissions),
                None => MergeOutcome::Refused(format!(
                    "duty_budgets: {admissions_path} sides not supplied (merge_in_tree reads them)"
                )),
            },
            MergeRule::ModDeclUnion => merge_mod_decls(base, ours, theirs),
        }
    }
}

/// Strict byte-prefix append-only 3-way merge (a hand-appended log, `land-append`).
///
/// `base` must be an exact byte prefix of both `ours` and `theirs`, and all non-empty
/// inputs must end in `\n`. Identical appended lines collapse once; disjoint appended
/// lines concatenate (`ours`, then new lines from `theirs`).
pub fn merge_append_only(base: &str, ours: &str, theirs: &str) -> MergeOutcome {
    if !base.is_empty() && !base.ends_with('\n') {
        return MergeOutcome::Refused("append_only: base missing trailing newline".to_string());
    }
    if !ours.is_empty() && !ours.ends_with('\n') {
        return MergeOutcome::Refused("append_only: ours missing trailing newline".to_string());
    }
    if !theirs.is_empty() && !theirs.ends_with('\n') {
        return MergeOutcome::Refused("append_only: theirs missing trailing newline".to_string());
    }
    let Some(ours_tail) = ours.strip_prefix(base) else {
        return MergeOutcome::Refused(
            "append_only: ours modified or deleted base prefix".to_string(),
        );
    };
    let Some(theirs_tail) = theirs.strip_prefix(base) else {
        return MergeOutcome::Refused(
            "append_only: theirs modified or deleted base prefix".to_string(),
        );
    };

    let ours_seen: HashSet<&str> = ours_tail.split_inclusive('\n').collect();
    let mut out = String::with_capacity(ours.len() + theirs_tail.len());
    out.push_str(base);
    out.push_str(ours_tail);
    for line in theirs_tail.split_inclusive('\n') {
        if !ours_seen.contains(line) {
            out.push_str(line);
        }
    }
    MergeOutcome::Merged(out)
}

/// Keyed JSONL 3-way merge (`ledger/*.jsonl`).
///
/// Parses every non-empty line as a JSON object with a non-empty string at `key_field`.
/// Rejects malformed JSON, non-object rows, missing/invalid keys, and duplicate keys
/// within any single side. Preserves `base` key order, then new `ours` keys in order,
/// then new `theirs` keys in order.
pub fn merge_keyed_jsonl(key_field: &str, base: &str, ours: &str, theirs: &str) -> MergeOutcome {
    if key_field.trim().is_empty() {
        return MergeOutcome::Refused("keyed_jsonl: key_field must be non-empty".to_string());
    }
    let base_doc = match parse_keyed_jsonl("base", key_field, base) {
        Ok(doc) => doc,
        Err(reason) => return MergeOutcome::Refused(reason),
    };
    let ours_doc = match parse_keyed_jsonl("ours", key_field, ours) {
        Ok(doc) => doc,
        Err(reason) => return MergeOutcome::Refused(reason),
    };
    let theirs_doc = match parse_keyed_jsonl("theirs", key_field, theirs) {
        Ok(doc) => doc,
        Err(reason) => return MergeOutcome::Refused(reason),
    };

    let mut lines: Vec<&str> = Vec::new();

    for key in &base_doc.order {
        let Some(base_row) = base_doc.rows.get(key) else {
            continue;
        };
        match (ours_doc.rows.get(key), theirs_doc.rows.get(key)) {
            (Some(ours_row), Some(theirs_row)) => {
                let ours_unchanged = ours_row.value == base_row.value;
                let theirs_unchanged = theirs_row.value == base_row.value;
                if ours_unchanged && theirs_unchanged {
                    if ours_row.raw != base_row.raw && theirs_row.raw == base_row.raw {
                        lines.push(&ours_row.raw);
                    } else if theirs_row.raw != base_row.raw && ours_row.raw == base_row.raw {
                        lines.push(&theirs_row.raw);
                    } else {
                        lines.push(&ours_row.raw);
                    }
                } else if !ours_unchanged && theirs_unchanged {
                    lines.push(&ours_row.raw);
                } else if ours_unchanged && !theirs_unchanged {
                    lines.push(&theirs_row.raw);
                } else if ours_row.value == theirs_row.value {
                    lines.push(&ours_row.raw);
                } else {
                    return MergeOutcome::Refused(format!(
                        "keyed_jsonl: conflicting edits on key '{key}'"
                    ));
                }
            }
            (Some(ours_row), None) => {
                if ours_row.value != base_row.value {
                    return MergeOutcome::Refused(format!(
                        "keyed_jsonl: edit/delete conflict on key '{key}' (edited in ours, deleted in theirs)"
                    ));
                }
            }
            (None, Some(theirs_row)) => {
                if theirs_row.value != base_row.value {
                    return MergeOutcome::Refused(format!(
                        "keyed_jsonl: edit/delete conflict on key '{key}' (deleted in ours, edited in theirs)"
                    ));
                }
            }
            (None, None) => {}
        }
    }

    for key in &ours_doc.order {
        if base_doc.rows.contains_key(key) {
            continue;
        }
        let Some(ours_row) = ours_doc.rows.get(key) else {
            continue;
        };
        match theirs_doc.rows.get(key) {
            None => lines.push(&ours_row.raw),
            Some(theirs_row) if ours_row.value == theirs_row.value => lines.push(&ours_row.raw),
            Some(_) => {
                return MergeOutcome::Refused(format!(
                    "keyed_jsonl: conflicting additions on key '{key}'"
                ));
            }
        }
    }

    for key in &theirs_doc.order {
        if base_doc.rows.contains_key(key) || ours_doc.rows.contains_key(key) {
            continue;
        }
        if let Some(theirs_row) = theirs_doc.rows.get(key) {
            lines.push(&theirs_row.raw);
        }
    }

    let mut out = String::new();
    for line in lines {
        out.push_str(line);
        out.push('\n');
    }
    MergeOutcome::Merged(out)
}

/// Validate `prior_commit` in a manifest JSON document is an exact 40-hex lowercase SHA.
pub fn validate_prior_commit_pin(manifest_json: &str) -> Result<String, String> {
    validate_manifest_pin_field(manifest_json, DEFAULT_MANIFEST_PIN_FIELD)
}

/// Validate and 3-way merge `prior_commit` across `base`, `ours`, and `theirs` manifests.
pub fn merge_manifest_prior_pin(base: &str, ours: &str, theirs: &str) -> MergeOutcome {
    merge_manifest_pin_field(base, ours, theirs, DEFAULT_MANIFEST_PIN_FIELD)
}

pub(super) fn validate_manifest_pin_field(manifest_json: &str, pin_field: &str) -> Result<String, String> {
    let doc = fleetd_infra::json::decode_strict(manifest_json.as_bytes())
        .map_err(|err| format!("manifest_prior_pin: invalid JSON: {err}"))?;
    let obj = doc
        .as_object()
        .ok_or_else(|| "manifest_prior_pin: manifest must be a JSON object".to_string())?;
    let val = obj
        .get(pin_field)
        .ok_or_else(|| format!("manifest_prior_pin: missing '{pin_field}' field"))?;
    let sha = val
        .as_str()
        .ok_or_else(|| format!("manifest_prior_pin: '{pin_field}' must be a string"))?;
    if !is_exact_40_hex_lower(sha) {
        return Err(format!(
            "manifest_prior_pin: '{pin_field}' must be an exact 40-hex lowercase SHA, got '{sha}'"
        ));
    }
    Ok(sha.to_string())
}

fn merge_manifest_pin_field(
    base: &str,
    ours: &str,
    theirs: &str,
    pin_field: &str,
) -> MergeOutcome {
    let ours_pin = match validate_manifest_pin_field(ours, pin_field) {
        Ok(sha) => sha,
        Err(reason) => return MergeOutcome::Refused(format!("ours: {reason}")),
    };
    let theirs_pin = match validate_manifest_pin_field(theirs, pin_field) {
        Ok(sha) => sha,
        Err(reason) => return MergeOutcome::Refused(format!("theirs: {reason}")),
    };

    if base.trim().is_empty() {
        return if ours_pin == theirs_pin {
            MergeOutcome::Pinned(ours_pin)
        } else {
            MergeOutcome::Refused(format!(
                "manifest_prior_pin: conflicting {pin_field} additions (ours={ours_pin}, theirs={theirs_pin})"
            ))
        };
    }

    let base_pin = match validate_manifest_pin_field(base, pin_field) {
        Ok(sha) => sha,
        Err(reason) => return MergeOutcome::Refused(format!("base: {reason}")),
    };

    if ours_pin == theirs_pin {
        MergeOutcome::Pinned(ours_pin)
    } else if ours_pin == base_pin {
        MergeOutcome::Pinned(theirs_pin)
    } else if theirs_pin == base_pin {
        MergeOutcome::Pinned(ours_pin)
    } else {
        MergeOutcome::Refused(format!(
            "manifest_prior_pin: conflicting {pin_field} moves (base={base_pin}, ours={ours_pin}, theirs={theirs_pin})"
        ))
    }
}

struct KeyedRow {
    raw: String,
    value: Value,
}

struct KeyedDoc {
    order: Vec<String>,
    rows: HashMap<String, KeyedRow>,
}

fn parse_keyed_jsonl(side: &str, key_field: &str, input: &str) -> Result<KeyedDoc, String> {
    let mut order = Vec::new();
    let mut rows = HashMap::new();

    for (idx, raw_line) in input.split('\n').enumerate() {
        let line_no = idx + 1;
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if line.trim().is_empty() {
            continue;
        }
        let value = fleetd_infra::json::decode_strict(line.as_bytes()).map_err(|err| {
            format!("keyed_jsonl: {side} line {line_no} malformed JSON: {err}")
        })?;
        let obj = value.as_object().ok_or_else(|| {
            format!("keyed_jsonl: {side} line {line_no} is not a JSON object")
        })?;
        let key_val = obj.get(key_field).ok_or_else(|| {
            format!("keyed_jsonl: {side} line {line_no} missing key field '{key_field}'")
        })?;
        let key = key_val.as_str().ok_or_else(|| {
            format!("keyed_jsonl: {side} line {line_no} key field '{key_field}' must be a string")
        })?;
        if key.trim().is_empty() {
            return Err(format!(
                "keyed_jsonl: {side} line {line_no} key field '{key_field}' must be non-empty"
            ));
        }
        if rows.contains_key(key) {
            return Err(format!(
                "keyed_jsonl: duplicate key '{key}' in {side} at line {line_no}"
            ));
        }
        let key_owned = key.to_string();
        order.push(key_owned.clone());
        rows.insert(
            key_owned,
            KeyedRow {
                raw: line.to_string(),
                value,
            },
        );
    }

    Ok(KeyedDoc { order, rows })
}

fn require_non_empty_string(
    map: &serde_json::Map<String, Value>,
    field: &str,
    idx: usize,
) -> Result<String, String> {
    let value = map
        .get(field)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("merge_policy: rule[{idx}] missing string field '{field}'"))?;
    if value.trim().is_empty() {
        return Err(format!(
            "merge_policy: rule[{idx}] field '{field}' must be non-empty"
        ));
    }
    Ok(value.to_string())
}

fn is_exact_40_hex_lower(value: &str) -> bool {
    value.len() == 40
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        && !value.bytes().all(|byte| byte == b'0')
}

fn is_safe_repo_relative_path(path: &str) -> bool {
    if path.is_empty()
        || path.starts_with('/')
        || path.ends_with('/')
        || path.bytes().any(|b| b < 0x20 || b == 0x7f || b == b'\\')
    {
        return false;
    }
    path.split('/')
        .all(|segment| !segment.is_empty() && segment != "." && segment != "..")
}

fn pattern_matches(pattern: &str, path: &str) -> bool {
    if let Some(suffix) = pattern.strip_prefix("*/") {
        for (idx, byte) in path.bytes().enumerate() {
            if byte == b'/' && idx > 0 && wildcard_match_segment(suffix, &path[idx + 1..]) {
                return true;
            }
        }
        return false;
    }
    wildcard_match_segment(pattern, path)
}

/// Segment-local wildcard match: `*` matches zero or more non-`/` bytes.
fn wildcard_match_segment(pattern: &str, text: &str) -> bool {
    let pat = pattern.as_bytes();
    let txt = text.as_bytes();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ti: usize = 0;

    while ti < txt.len() {
        if pi < pat.len() && pat[pi] == b'*' {
            star_pi = Some(pi);
            star_ti = ti;
            pi += 1;
        } else if pi < pat.len() && pat[pi] == txt[ti] {
            pi += 1;
            ti += 1;
        } else if let Some(sp) = star_pi {
            if txt[star_ti] == b'/' {
                return false;
            }
            star_ti += 1;
            ti = star_ti;
            pi = sp + 1;
        } else {
            return false;
        }
    }

    while pi < pat.len() && pat[pi] == b'*' {
        pi += 1;
    }
    pi == pat.len()
}

#[cfg(test)]
mod hardening_w4_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn safe_path_rejects_backslash_nul_and_control_chars() {
        let policy = MergePolicy::default_policy();
        for bad in [
            "foo\\..\\src/lib.rs",
            "ledger/duty\0.jsonl",
            "ledger/duty\n.jsonl",
            "ledger/duty\r.jsonl",
        ] {
            assert!(
                !is_safe_repo_relative_path(bad),
                "expected unsafe path {bad:?} to be rejected"
            );
            assert_eq!(policy.rule_for(bad), None, "policy must refuse {bad:?}");
        }
    }

    #[test]
    fn keyed_jsonl_and_manifest_pin_reject_duplicate_json_keys_and_zero_sha() {
        let dup_row = format!(
            "{},\"id\":\"b\"}}\n",
            json!({"id": "a"}).to_string().trim_end_matches('}')
        );
        let outcome = merge_keyed_jsonl("id", "", &dup_row, "");
        assert!(
            outcome.is_refused(),
            "keyed_jsonl must refuse duplicate object keys, got {outcome:?}"
        );

        let valid_sha = "b0f0e5a84707898a87b882ee447718ba296e6ab9";
        let dup_manifest = format!(
            "{},\"{}\":\"{valid_sha}\"}}",
            json!({DEFAULT_MANIFEST_PIN_FIELD: "invalid"})
                .to_string()
                .trim_end_matches('}'),
            DEFAULT_MANIFEST_PIN_FIELD
        );
        assert!(
            validate_manifest_pin_field(&dup_manifest, DEFAULT_MANIFEST_PIN_FIELD).is_err(),
            "manifest pin validator must refuse duplicate pin keys"
        );

        let zero_manifest = json!({DEFAULT_MANIFEST_PIN_FIELD: "0".repeat(40)}).to_string();
        assert!(
            validate_manifest_pin_field(&zero_manifest, DEFAULT_MANIFEST_PIN_FIELD).is_err(),
            "manifest pin validator must refuse all-zero SHA"
        );
    }
}
