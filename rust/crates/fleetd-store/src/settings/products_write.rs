
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use fleetd_infra::fs::{replace_atomic, LockGuard, ReplaceOptions};

use super::catalog;
use super::products::{self, Product};
use super::scoped::{self, Scope};
use super::timed;
use super::val::{self, Value};
use super::wordgrammar;

mod back;
mod lead_handoff;
mod rename;
mod temporary;
mod words;
use back::Back;
use temporary::{put_back_said, Reason};
pub use lead_handoff::{LeadHandoffEntry, LeadHandoffOpts, LeadHandoffReport, KEYS_SETTING as LEAD_HANDOFF_KEYS_SETTING};
pub use rename::{Grant, GrantAnswer, RenamePlan, SeatSetting};

pub(crate) type ValueAdmitFn<'a> = &'a dyn Fn(&str, &Value, &Value) -> Result<(), String>;

#[derive(Clone, Copy)]
struct WriteAdmit<'a> {
    key: &'a dyn Fn(&str) -> Result<(), String>,
    value: Option<ValueAdmitFn<'a>>,
}

enum Expected<'a> {
    ScopedWords(&'a Value),
    RawOverride(&'a Value),
    /// A seat rename's write under a timed one: the raw value, the end and what stands after it are still as planned;
    /// the value and what stands after take `after`, the end stays.
    Timed { before: &'a Value, record: &'a Value, after: Option<&'a Value> },
    /// The value the caller judged still reads under the lock; else a conflict, whoever wrote it and however.
    Standing(&'a Value),
    /// `revert` putting an earlier value back: as `Standing`; the row is a `revert`'s, and a dose that comes back
    /// ends to `under`.
    Back { before: &'a Value, under: Option<&'a Value> },
}

/// Options for one `set_key` call.
#[derive(Clone, Debug, Default)]
pub struct SetOpts<'a> {
    pub project: Option<&'a str>,
    pub because: &'a str,
    pub until: Option<&'a str>,
    pub pin: bool,
    pub follow_default: bool,
    /// Refuse an empty value over a held non-empty list or text: the writer did not say `--empty`.
    pub refuse_clear: bool,
    pub expected_version: Option<i64>,
    pub held_by: Option<&'a str>,
    pub accept_loss: Option<&'a str>,
    pub other_side: Option<&'a str>,
    pub watches: Option<&'a str>,
    pub scope: Option<&'a Scope>,
    /// Targeted `--drop NAME` for `subagent_cap.by_family`, executed under the file lock.
    pub drop_name: Option<&'a str>,
    /// `--add WORD` / `--drop WORD` on a words key: the list the key reads live, read under the file lock, with these
    /// words added and dropped; the write's `value` is not read.
    pub word_edit: Option<WordEdit<'a>>,
    /// `--replace`: a whole-list write that takes out words another writer put there. Without it a person's one is refused.
    pub replace: bool,
    /// The write's end is kept somewhere other than `--until` (a ship-mode word's own expiry, a calibrate record's
    /// undo), so its reason is not held to `settings.temporary_words`.
    pub ends_elsewhere: bool,
}

/// Words to add to and drop from a words key's live list (`settings set KEY --add WORD --drop WORD`).
#[derive(Clone, Copy, Debug, Default)]
pub struct WordEdit<'a> {
    pub add: &'a [String],
    pub drop: &'a [String],
}

/// How `edit_words` writes the updated override for a `words` key.
pub(super) enum WordEditMode<'a> {
    /// Keyed list (`keyed: true`): override holds `<word>=<value>` / `<word>=` rows over `beneath`.
    Keyed { beneath: &'a Value, raw: &'a Value },
    /// Plain list (`keyed: false`) with no override or an existing delta override: writes `{"add": [...], "drop": [...]}`.
    Delta { beneath: &'a Value, raw: Option<&'a Value> },
    /// Plain list (`keyed: false`) with an existing whole-list array override: stays a whole-list array.
    Whole,
}

/// The words override `canon` writes for `edit`: `standing`, the list it reads live, with `edit.drop` taken out and
/// then `edit.add` appended, each word matched whole. A word to add that the list already holds, or one to drop
/// that it does not hold, refuses by name: a write that changes nothing for a word it names is a mistake to show,
/// never a quiet success. On a keyed list a word the override stores but the list does not read (the `<word>=` that
/// hides a shipped one) may be dropped as it is stored: that row alone leaves the override.
fn edit_words(canon: &str, standing: &Value, mode: WordEditMode<'_>, edit: &WordEdit<'_>) -> Result<Value, String> {
    let Some(had) = val::as_list(standing) else {
        return Err(format!("{canon} reads {}, not a list of words: write it whole", val::repr_py(standing)));
    };
    let mut words = had.to_vec();
    // On subagent_cap.by_family a bare (no '=') --drop NAME takes out NAME's word(s) whatever their count, beside
    // --add or other drops too. Same name matcher as scoped::drop_word (word_name, casefolded); a name matching no
    // word keeps itself, so it refuses.
    let mut expanded: Vec<String> = Vec::new();
    for w in edit.drop {
        let mut hit = false;
        if canon == scoped::BY_FAMILY && !w.contains('=') {
            let want = fleetd_infra::attribution::py_casefold(w);
            for v in &words {
                let text = val::str_py(v);
                if scoped::word_name(&text).is_some_and(|h| fleetd_infra::attribution::py_casefold(h) == want) {
                    expanded.push(text);
                    hit = true;
                }
            }
        }
        if !hit {
            expanded.push(w.clone());
        }
    }
    let mut idle = Vec::new();
    let mut hidden = Vec::new();
    for w in &expanded {
        let before = words.len();
        words.retain(|v| v.as_str() != Some(w.as_str()));
        if words.len() == before {
            if matches!(&mode, WordEditMode::Keyed { raw, .. } if holds_word(raw, w)) {
                hidden.push(w);
                continue;
            }
            idle.push(format!("{w} is not in {canon}"));
        }
    }
    for w in edit.add {
        if words.iter().any(|v| v.as_str() == Some(w.as_str())) {
            idle.push(format!("{w} is already in {canon}"));
        } else {
            words.push(Value::Str(w.clone()));
        }
    }
    if !idle.is_empty() {
        return Err(format!("nothing to change: {}", idle.join("; ")));
    }
    let strs = |v: &Value| -> Vec<String> {
        val::as_list(v).unwrap_or_default().iter().filter_map(Value::as_str).map(str::to_owned).collect()
    };
    match mode {
        WordEditMode::Whole => Ok(Value::Array(words)),
        WordEditMode::Delta { beneath, raw } => {
            let base = strs(beneath);
            let (mut add, mut drop) = raw.and_then(catalog::delta_parts).unwrap_or_default();
            for w in &expanded {
                add.retain(|x| x != w);
                if base.contains(w) && !drop.contains(w) {
                    drop.push(w.clone());
                }
            }
            for w in edit.add {
                drop.retain(|x| x != w);
                if !base.contains(w) && !add.contains(w) {
                    add.push(w.clone());
                }
            }
            Ok(catalog::make_delta(add, drop))
        }
        WordEditMode::Keyed { beneath, raw } => {
            let name = |w: &str| w.split_once('=').map(|(n, _)| n.trim().to_owned());
            let is_role_traits = canon == fleetd_infra::role_traits::KEY;
            let same_who = |a: &str, b: &str| if is_role_traits { a.eq_ignore_ascii_case(b) } else { a == b };
            let merge = |base: &[String], rows: &[String]| {
                if is_role_traits {
                    fleetd_infra::role_traits::merge_rows(base, rows)
                } else {
                    catalog::keyed_merge_words(base, rows)
                }
            };
            let base = strs(beneath);
            let mut rows = strs(raw);
            for (w, add) in expanded.iter().map(|w| (w, false)).chain(edit.add.iter().map(|w| (w, true))) {
                if !add && hidden.contains(&w) {
                    rows.retain(|r| r != w);
                    continue;
                }
                let n = name(w);
                let mut prior_for_who = Vec::new();
                rows.retain(|r| {
                    let hit = match &n {
                        Some(n) => name(r).as_deref().is_some_and(|rn| same_who(rn, n)),
                        None => r == w,
                    };
                    if hit {
                        prior_for_who.push(r.clone());
                    }
                    !hit
                });
                let reads = merge(&base, &rows);
                if add {
                    if is_role_traits {
                        if let Some((who, does)) = w.split_once('=').map(|(a, b)| (a.trim(), b.trim())).filter(|(a, _)| !a.is_empty()) {
                            if let Some(why) = fleetd_infra::role_traits::row_error(w) {
                                return Err(why);
                            }
                            if does.is_empty() {
                                if reads.iter().any(|r| name(r).as_deref().is_some_and(|rn| same_who(rn, who))) {
                                    rows.push(w.clone());
                                }
                            } else if prior_for_who.is_empty() {
                                if !reads.contains(w) {
                                    rows.push(w.clone());
                                }
                            } else {
                                let merged = fleetd_infra::role_traits::merge_rows(&prior_for_who, std::slice::from_ref(w));
                                let mut candidate = rows.clone();
                                candidate.extend(merged);
                                if merge(&base, &candidate) != reads {
                                    rows = candidate;
                                }
                            }
                        } else if !reads.contains(w) {
                            rows.push(w.clone());
                        }
                    } else if !reads.contains(w) {
                        rows.push(w.clone());
                    }
                } else if let Some(n) = n {
                    if reads.iter().any(|r| name(r).as_deref().is_some_and(|rn| same_who(rn, &n))) {
                        rows.push(format!("{n}="));
                    }
                } else if reads.contains(w) {
                    return Err(format!("{w} is in the list beneath this override, and a keyed list takes out only a <word>=<value> row"));
                }
            }
            Ok(Value::Array(rows.into_iter().map(Value::Str).collect()))
        }
    }
}

fn holds_word(list: &Value, word: &str) -> bool {
    val::as_list(list).is_some_and(|words| words.iter().any(|v| v.as_str() == Some(word)))
}

/// Phrases that mark a write's reason as temporary for a span of time: such a write without `--until` gets an end.
pub const TEMPORARY_WORDS: &[&str] = &[
    "trial",
    "temporary",
    "temporarily",
    "for now",
    "for a day",
    "for the day",
    "for an hour",
    "for tonight",
    "for # h",
    "for # hours",
    "for # days",
    "for # min",
    "# h from",
    "# hours from",
    "meld-# item",
    "meld item",
];

pub fn temporary_word_values() -> Vec<Value> {
    TEMPORARY_WORDS.iter().map(|w| Value::str(w)).collect()
}

/// Phrases that mark a write's reason as ending on a condition rather than a time: such a write
/// is asked for its end the same way (stale.rs reads the same words to list the overrides already written).
pub const CONDITION_WORDS: &[&str] = &["until", "stopgap", "bridge", "situational"];

pub fn condition_word_values() -> Vec<Value> {
    CONDITION_WORDS.iter().map(|w| Value::str(w)).collect()
}

/// The first of `phrases` that `because` holds, matched without case at word boundaries (a letter, digit or `_`
/// on neither side), a space in a phrase matching any run of whitespace and a `#` any run of digits: `for # h`
/// holds in "for 24 h", `meld-# item` in "meld-1795885591 item 4"; `until` does not hold in "valid_until" (stale.rs
/// matches settings.condition_words the same way).
pub fn temporary_phrase<'p>(because: &str, phrases: &'p [Value]) -> Option<&'p str> {
    let text: Vec<char> = because.to_lowercase().chars().collect();
    let word = |c: char| c.is_alphanumeric() || c == '_';
    phrases.iter().filter_map(Value::as_str).find(|phrase| {
        let pat: Vec<char> = phrase.trim().to_lowercase().chars().collect();
        !pat.is_empty()
            && (0..text.len()).any(|start| {
                (start == 0 || !word(text[start - 1]) || !word(pat[0]))
                    && phrase_at(&text, start, &pat).is_some_and(|end| {
                        end >= text.len() || !word(text[end]) || !word(pat[pat.len() - 1])
                    })
            })
    })
}

/// Where `pat` ends when it matches `text` from `start` (see `temporary_phrase`), else None.
fn phrase_at(text: &[char], start: usize, pat: &[char]) -> Option<usize> {
    let mut i = start;
    for &p in pat {
        let n = match p {
            '#' => text[i..].iter().take_while(|c| c.is_ascii_digit()).count(),
            ' ' => text[i..].iter().take_while(|c| c.is_whitespace()).count(),
            _ => usize::from(text.get(i) == Some(&p)),
        };
        if n == 0 {
            return None;
        }
        i += n;
    }
    Some(i)
}

/// Options for one `revert_keys` call.
#[derive(Clone, Debug, Default)]
pub struct RevertOpts<'a> {
    pub project: Option<&'a str>,
    pub because: &'a str,
    pub expected_version: Option<i64>,
    pub held_by: Option<&'a str>,
    pub accept_loss: Option<&'a str>,
    pub other_side: Option<&'a str>,
    pub watches: Option<&'a str>,
    /// Drop a live `--until` dose with the key, never back to the value it replaced: the next layer's value is what was asked.
    pub drop_dose: bool,
    /// `--default`: the shipped default, never the value set before.
    pub to_default: bool,
    /// A `set` at the default drops the override through here: its row says so, and `revert` can undo it.
    pub followed: bool,
    /// What the caller may `set` with, or why it may not, when putting an earlier value back; None: as `scope`.
    pub set_as: Option<Result<Option<&'a Scope>, &'a str>>,
    /// As [`SetOpts::refuse_clear`], judged on the file this revert drops from.
    pub refuse_clear: bool,
    pub scope: Option<&'a Scope>,
}

/// Result of a write operation.
#[derive(Clone, Debug)]
pub enum WriteResult {
    Wrote {
        rc: i64,
        out: Vec<String>,
        err: Vec<String>,
        version: i64,
        old_value: Value,
        new_value: Value,
        until: Option<String>,
    },
    Unchanged(String),
    Refused(String),
    VersionConflict,
    AdmitDenied(String),
    UnknownKey(String),
}

/// Single-word mutation on a `words`-typed setting, executed atomically under `<override>.lock`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WordOp {
    Add,
    Remove,
}

/// Resulting list from [`Product::apply_word_op`], whether the override changed or was already idempotent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WordApply {
    pub changed: bool,
    pub old_words: Vec<String>,
    pub new_words: Vec<String>,
}

enum WriteErr {
    Refused(String),
    VersionConflict,
    AdmitDenied(String),
    UnknownKey(String),
}

impl WriteErr {
    fn into_result(self) -> WriteResult {
        match self {
            Self::Refused(why) => WriteResult::Refused(why),
            Self::VersionConflict => WriteResult::VersionConflict,
            Self::AdmitDenied(why) => WriteResult::AdmitDenied(why),
            Self::UnknownKey(k) => WriteResult::UnknownKey(k),
        }
    }
}

impl super::SettingsDuty {
    /// `capacity set` changes one word, not the whole roster that a scoped settings set replaces.
    /// Narrow the proved caller's live scope to that word before both preflight and the locked merge.
    /// Returns false for an authorized repeat. A missing scope must never mean an unrestricted write.
    pub fn set_scoped_cap(
        &self,
        call: &fleetd_infra::duty::Call<'_>,
        name: &str,
        word: Option<String>,
        because: &str,
        before: &serde_json::Value,
    ) -> Result<bool, String> {
        use super::ops::WriteGate;
        use scoped::BY_FAMILY;

        let caller = call.caller.filter(|_| call.seat().is_some()).ok_or("an enrolled seat is required")?;
        let gate = super::CallerGate::from_caller(caller, &self.fold);
        let mut scope = gate.scope().ok_or("no scoped settings grant")?;
        let target = fleetd_infra::attribution::py_casefold(name);
        scope.allowed_names.retain(|n| n == &target);
        let product = self.fold.get("fleet").ok_or("fleet settings unavailable")?;
        let opts = SetOpts {
            because,
            scope: Some(&scope),
            drop_name: word.is_none().then_some(name),
            ends_elsewhere: word.as_deref().is_some_and(|w| w.contains(":valid_until=")),
            ..SetOpts::default()
        };
        let requested = Value::Array(word.into_iter().map(Value::Str).collect());
        let admit = |k: &str| gate.admit_key(product, k);
        match product.set_key_inner(BY_FAMILY, requested, &gate.seat, &opts, WriteAdmit { key: &admit, value: None }, Some(Expected::ScopedWords(&val::from_serde(before)))) {
            Ok(WriteResult::Wrote { .. }) => Ok(true),
            Ok(WriteResult::Unchanged(_)) => Ok(false),
            Err(WriteErr::Refused(why) | WriteErr::AdmitDenied(why)) => Err(why),
            _ => Err(format!("could not set {BY_FAMILY}")),
        }
    }
}

impl Product {
    fn where_label(&self, project: Option<&str>) -> String {
        match project {
            Some(p) => format!("project {p}'s override"),
            None => format!("{}'s host override", self.name),
        }
    }

    fn target_override_path(&self, project: Option<&str>) -> PathBuf {
        project
            .and_then(|p| self.project_override_path(p))
            .unwrap_or_else(|| self.own_path.clone())
    }

    fn lock_override(
        &self,
        project: Option<&str>,
        expected_version: Option<i64>,
    ) -> Result<(PathBuf, LockGuard), WriteErr> {
        let target = self.target_override_path(project);
        if let Some(parent) = target.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let lock_path = PathBuf::from(format!("{}.lock", target.display()));
        let guard = LockGuard::exclusive_until(
            &lock_path,
            Instant::now() + Duration::from_secs(10),
            Duration::from_millis(10),
        )
        .map_err(|e| WriteErr::Refused(format!("lock failed: {e}")))?;
        let current = self
            .version()
            .map_err(|e| WriteErr::Refused(format!("cannot read settings version: {e}")))?;
        if expected_version.is_some_and(|exp_v| current != exp_v) {
            return Err(WriteErr::VersionConflict);
        }
        Ok((target, guard))
    }

    fn record_ledger_row(
        &self,
        op: &str,
        key: &str,
        change: [Value; 2],
        who_why_proj: (&str, &str, Option<&str>),
        until: Option<Option<&str>>,
    ) -> Result<(), WriteErr> {
        self.ledger_row_marked(op, key, change, who_why_proj, until, Vec::new())
    }

    fn ledger_row_marked(
        &self,
        op: &str,
        key: &str,
        change: [Value; 2],
        who_why_proj: (&str, &str, Option<&str>),
        until: Option<Option<&str>>,
        extra: Vec<(&'static str, Value)>,
    ) -> Result<(), WriteErr> {
        let (who, why, project) = who_why_proj;
        let opt_val = |s: Option<&str>| s.map_or(Value::Null, |v| Value::Str(v.to_string()));
        let mut fields = vec![
            ("ts", Value::Str(Self::now_iso())),
            ("product", Value::Str(self.name.to_string())),
            ("op", Value::Str(op.to_string())),
            ("key", Value::Str(key.to_string())),
            ("change", Value::Array(Vec::from(change))),
            ("who", Value::Str(who.to_string())),
            ("why", Value::Str(why.to_string())),
        ];
        if let Some(u) = until {
            fields.push(("until", opt_val(u)));
        }
        fields.push(("project", opt_val(project)));
        fields.extend(extra);
        self.append_change(&val::map(fields))
            .map_err(|e| WriteErr::Refused(format!("ledger write failed: {e}")))
    }

    /// Set a single key on host or project override, holding `<override>.lock`.
    pub fn set_key(
        &self,
        key: &str,
        value: Value,
        who: &str,
        opts: &SetOpts<'_>,
        admit: &dyn Fn(&str) -> Result<(), String>,
    ) -> WriteResult {
        self.set_key_inner(key, value, who, opts, WriteAdmit { key: admit, value: None }, None)
            .unwrap_or_else(WriteErr::into_result)
    }

    /// Set a single key with an additional value-level caller admission check (`admit_value`).
    pub(crate) fn set_key_gated(
        &self,
        key: &str,
        value: Value,
        who: &str,
        opts: &SetOpts<'_>,
        admit: &dyn Fn(&str) -> Result<(), String>,
        admit_value: ValueAdmitFn<'_>,
    ) -> WriteResult {
        self.set_key_inner(key, value, who, opts, WriteAdmit { key: admit, value: Some(admit_value) }, None)
            .unwrap_or_else(WriteErr::into_result)
    }

    /// Atomically add or remove a single word on a `words`-typed setting under `<override>.lock`.
    /// Preserves all concurrent words already present, validates `word_grammar` and catalog laws fail-closed,
    /// and is idempotent when the word is already present (`Add`) or absent (`Remove`).
    pub fn apply_word_op(
        &self,
        key: &str,
        op: WordOp,
        word: &str,
        who: &str,
        opts: &SetOpts<'_>,
        admit: &dyn Fn(&str) -> Result<(), String>,
    ) -> Result<WordApply, String> {
        self.apply_word_op_inner(key, op, word, who, opts, admit).map_err(|e| match e {
            WriteErr::Refused(why) | WriteErr::AdmitDenied(why) => why,
            WriteErr::UnknownKey(k) => format!("{k} is not a settings key"),
            WriteErr::VersionConflict => "version conflict".to_string(),
        })
    }

    fn apply_word_op_inner(
        &self,
        key: &str,
        op: WordOp,
        word: &str,
        who: &str,
        opts: &SetOpts<'_>,
        admit: &dyn Fn(&str) -> Result<(), String>,
    ) -> Result<WordApply, WriteErr> {
        let canon = self.cat.resolve_key(key).ok_or_else(|| WriteErr::UnknownKey(key.to_string()))?;
        let entry = self.cat.entry(canon).ok_or_else(|| WriteErr::UnknownKey(key.to_string()))?;
        if let Some(why) = catalog::entry_error(canon, entry) {
            return Err(WriteErr::Refused(format!("catalog entry malformed: {why}")));
        }
        if opts.because.trim().is_empty() {
            return Err(WriteErr::Refused("settings writes need --because".to_string()));
        }
        let kind = entry.get("type").and_then(Value::as_str).unwrap_or("");
        if kind != "words" {
            return Err(WriteErr::Refused(format!(
                "{canon} is type {}, not a words list — add/remove only applies to words settings",
                val::repr_py(&Value::Str(kind.to_string()))
            )));
        }
        if word.trim().is_empty() {
            return Err(WriteErr::Refused(format!("{canon} word must be non-empty")));
        }
        if op == WordOp::Add {
            if let Some(grammar) = entry.get("word_grammar").and_then(Value::as_str) {
                let is_sentinel = entry
                    .get("default")
                    .and_then(val::as_list)
                    .is_some_and(|xs| xs.iter().any(|w| w.as_str() == Some(word)));
                if !is_sentinel {
                    if let Some(why) = wordgrammar::refused_word(grammar, word) {
                        return Err(WriteErr::Refused(format!(
                            "{canon}'s reader would read this word malformed: {why}"
                        )));
                    }
                }
            }
        }
        self.reason_end(opts, canon, entry, true, Self::now_secs()).map_err(WriteErr::Refused)?;
        if let Some(proj) = opts.project {
            if let Some(why) = products::check_project_name(proj) {
                return Err(WriteErr::Refused(why));
            }
            if !self.cat.is_project_scoped(canon) {
                return Err(WriteErr::Refused(format!("{canon} is host-scoped, not a project setting: write it without --project")));
            }
        }
        admit(canon).map_err(WriteErr::AdmitDenied)?;

        let (target, _guard) = self.lock_override(opts.project, opts.expected_version)?;
        if fs::symlink_metadata(&target).is_ok_and(|m| m.file_type().is_symlink() || !m.is_file()) {
            return Err(WriteErr::Refused(format!(
                "override file {} is a symlink or not a regular file",
                target.display()
            )));
        }
        let mut pairs = read_override_pairs(&target)?;
        // A list written with --until ends by its record; rewriting it with no record would keep it for good.
        if pairs.iter().any(|(k, v)| k == timed::RECORDS && v.get(canon).is_some()) {
            return Err(WriteErr::Refused(format!(
                "{canon} holds a timed write (--until): a one-word edit would end its timer and keep the list for good; \
                 nothing written: let it end or revert it, then press again"
            )));
        }
        let now = Self::now_secs();
        let (old_val, _) = self
            .lookup_at(canon, opts.project, now)
            .unwrap_or_else(|| (Value::Null, "default".to_string()));
        let Value::Array(ref old_items) = old_val else {
            return Err(WriteErr::Refused(format!(
                "{canon} live value is not a words list ({}); refusing to mutate",
                val::repr_py(&old_val)
            )));
        };
        let mut old_words = Vec::with_capacity(old_items.len());
        for item in old_items {
            let Some(s) = item.as_str() else {
                return Err(WriteErr::Refused(format!(
                    "{canon} live value contains a non-string entry ({}); refusing to mutate",
                    val::repr_py(item)
                )));
            };
            old_words.push(s.to_string());
        }

        let mut new_words = old_words.clone();
        match op {
            WordOp::Add => {
                if !new_words.iter().any(|w| w == word) {
                    new_words.push(word.to_string());
                }
            }
            WordOp::Remove => {
                new_words.retain(|w| w != word);
            }
        }
        let new_val = Value::Array(new_words.iter().cloned().map(Value::Str).collect());

        if let Some(why) = catalog::value_error(canon, &new_val, entry, Some(&self.state_root))
            .or_else(|| catalog::write_error_against(canon, Some(&old_val), &new_val, entry))
            .or_else(|| wordgrammar::refusal(canon, Some(entry), &old_val, &new_val))
        {
            return Err(WriteErr::Refused(why));
        }

        if old_words == new_words {
            return Ok(WordApply { changed: false, old_words, new_words });
        }

        strip_legacy_aliases(&mut pairs, entry);
        let previous_raw = val::map_remove(&mut pairs, canon);
        pairs.push((canon.to_string(), new_val.clone()));
        timed::record(&mut pairs, canon, &new_val, previous_raw.as_ref(), None);

        self.record_ledger_row("set", canon, [old_val, new_val], (who, opts.because, opts.project), Some(None))?;
        write_override_pairs(&target, pairs)?;
        let _ = self.bump_version().map_err(WriteErr::Refused)?;
        Ok(WordApply { changed: true, old_words, new_words })
    }

    fn set_key_inner(
        &self,
        key: &str,
        value: Value,
        who: &str,
        opts: &SetOpts<'_>,
        admit: WriteAdmit<'_>,
        expected: Option<Expected<'_>>,
    ) -> Result<WriteResult, WriteErr> {
        let canon = self.cat.resolve_key(key).ok_or_else(|| WriteErr::UnknownKey(key.to_string()))?;
        let entry = self.cat.entry(canon).ok_or_else(|| WriteErr::UnknownKey(key.to_string()))?;
        if let Some(why) = catalog::entry_error(canon, entry) {
            return Err(WriteErr::Refused(format!("catalog entry malformed: {why}")));
        }
        if opts.because.trim().is_empty() {
            return Err(WriteErr::Refused("settings writes need --because".to_string()));
        }
        // An override of a key only fabd reads would say it is set and change nothing, so no writer puts one in the file.
        if self.cat.fabd_reads(canon).is_some() {
            return Err(WriteErr::Refused(super::cli::fabd_only(self.name, canon)));
        }
        // A reason that reads as meant for a while ends by the clock (products_write/temporary.rs).
        let reason = self
            .reason_end(opts, canon, entry, expected.is_some(), Self::now_secs())
            .map_err(WriteErr::Refused)?;
        if let Some(proj) = opts.project {
            if let Some(why) = products::check_project_name(proj) {
                return Err(WriteErr::Refused(why));
            }
        }
        if opts.word_edit.is_some() {
            let kind = entry.get("type").and_then(Value::as_str).unwrap_or("text");
            if kind != "words" {
                return Err(WriteErr::Refused(format!(
                    "{canon} is type {kind}, not words: --add and --drop edit a words list; write this key whole with \
                     `{} settings set {canon} VALUE --because TEXT`",
                    self.name
                )));
            }
        }
        let kept_area = match opts.scope {
            // A word edit bypasses the roster merge. Only a keeper with authority over the whole key may use it.
            Some(scope) if opts.word_edit.is_some() => Some(
                scope.check_area_key(self.name, opts.project, canon, entry).map_err(WriteErr::AdmitDenied)?,
            ),
            Some(scope) => scope
                .preflight_entry(
                    (self.name, opts.project, canon, entry, self.cat.is_project_scoped(canon)),
                    &value,
                    opts.drop_name,
                )
                .map_err(WriteErr::AdmitDenied)?,
            None => None,
        };
        if opts.project.is_some() && !self.cat.is_project_scoped(canon) {
            return Err(WriteErr::Refused(format!("{canon} is host-scoped, not a project setting: write it without --project")));
        }
        (admit.key)(canon).map_err(WriteErr::AdmitDenied)?;

        let at_default = matches!(expected, None | Some(Expected::Standing(_)))
            && self.at_default_with_area(canon, entry, &value, opts, kept_area.is_some());
        if at_default && opts.follow_default && !opts.pin {
            self.refuse_lost_words(canon, entry, &value, who, opts, Self::now_secs())?;
            return self.follow_default(canon, value, who, opts, admit).map(|r| put_back_said(r, &reason));
        }

        let (target, guard) = self.lock_override(opts.project, opts.expected_version)?;
        // Like merge_write_entry, recheck the keeper after waiting for the lock.
        if let (Some(scope), Some(_)) = (opts.scope, opts.word_edit) {
            scope.check_area_key(self.name, opts.project, canon, entry).map_err(WriteErr::AdmitDenied)?;
        }
        let now = Self::now_secs();
        let asked_until = match opts.until {
            Some(raw) if !raw.trim().is_empty() => {
                Some(timed::parse_until(raw, now, &self.owner_zone(opts.project)).map_err(WriteErr::Refused)?.1)
            }
            _ => None,
        };
        let (old_val, _) = self
            .lookup_at(canon, opts.project, now)
            .unwrap_or_else(|| (Value::Null, "default".to_string()));
        if matches!(expected, Some(Expected::Standing(before) | Expected::Back { before, .. }) if before != &old_val) {
            return Err(WriteErr::VersionConflict);
        }
        if expected.is_none() {
            self.refuse_lost_words(canon, entry, &value, who, opts, now)?;
        }
        // Words added to or dropped from a list that has an end leave that end to the other words.
        let under_end = self.edit_under_end(canon, entry, opts, asked_until.as_deref(), now)?;
        let until_iso = match &expected {
            Some(Expected::Timed { record, .. }) => record.get("until").map(|end| match end {
                Value::Str(iso) => iso.clone(),
                _ => timed::view(&Value::Object(vec![(canon.to_string(), old_val.clone()), (timed::RECORDS.to_string(), Value::Object(vec![(canon.to_string(), (*record).clone())]))]), canon, now).until.unwrap_or_default(),
            }),
            _ => under_end.as_ref().map_or_else(|| asked_until.clone(), |held| Some(held.until.clone())),
        };

        // A person naming what the override already holds, with another reason than its newest write's, renews the reason:
        // one row, the file untouched. The same reason again stays the no-op below, so a loop cannot fill the ledger. A
        // whole value under a live dose ends its clock further down instead; an `--add` of words already there keeps the
        // whole list and any clock.
        let holds_it = opts.follow_default && !opts.pin && until_iso.is_none() && expected.is_none()
            && opts.scope.is_none() && opts.drop_name.is_none()
            && match opts.word_edit {
                Some(edit) => edit.drop.is_empty() && !edit.add.is_empty()
                    && val::as_list(&old_val).is_some_and(|had| edit.add.iter().all(|w| had.iter().any(|v| v.as_str() == Some(w.as_str())))),
                None => val::py_eq(&old_val, &value),
            };
        if holds_it {
            let pairs = read_override_pairs(&target)?;
            let existing = pairs.iter().find(|(k, _)| k == canon).map(|(_, v)| v);
            let held = existing.is_some();
            // Explicit `--replace` on a `{add, drop}` delta override converts it on disk to a plain whole-list
            // array instead of short-circuiting as unchanged even when the resolved list already matches.
            let replacing_delta = opts.replace
                && opts.word_edit.is_none()
                && existing.is_some_and(|v| catalog::delta_parts(v).is_some());
            let ending = opts.word_edit.is_none() && timed::live_restore(&Value::Object(pairs), canon, now).is_some();
            let (newest_by, newest) = self.last_set(canon, opts.project);
            if held && !ending && !replacing_delta && !newest_by.is_empty() && newest.trim() != opts.because.trim() {
                self.ledger_row_marked(
                    "set",
                    canon,
                    [old_val.clone(), old_val.clone()],
                    (who, opts.because, opts.project),
                    Some(None),
                    ask_fields(opts),
                )?;
                let said = format!(
                    "{} settings set: {canon} value unchanged, reason renewed (still {}) in {}",
                    self.name,
                    val::repr_py(&old_val),
                    self.where_label(opts.project)
                );
                let version = self.version().map_err(WriteErr::Refused)?;
                return Ok(WriteResult::Wrote { rc: 0, out: vec![said], err: vec![], version, old_value: old_val.clone(), new_value: old_val, until: None });
            }
        }

        // For `--add`/`--drop`, read what the key reads with no override in the target file (the host's for a project)
        // and any existing raw override, so keyed lists edit their own rows and plain lists edit a `{add, drop}` delta
        // unless an explicit whole-list array override already stands.
        let is_keyed = entry.get("keyed") == Some(&Value::Bool(true));
        let word_beneath = opts.word_edit.is_some().then(|| self.words_beneath(canon, entry, opts.project, now));
        let raw_edit = match &word_beneath {
            Some(_) => read_override_pairs(&target)?.into_iter().find(|(k, _)| k == canon).map(|(_, v)| v),
            None => None,
        };
        // Apply targeted `--drop` or `settings.scoped_set` merge against the lock-read `old_val`.
        let default_words = entry
            .get("default")
            .and_then(val::as_list)
            .unwrap_or(&[]);
        let (raw_val, kept_area) = match (opts.word_edit, opts.drop_name, opts.scope) {
            (Some(edit), _, _) => match &under_end {
                Some(held) => (held.live.clone(), kept_area),
                None => {
                    let none = Value::Array(vec![]);
                    let beneath = word_beneath.as_ref().unwrap_or(&none);
                    let mode = if is_keyed {
                        WordEditMode::Keyed { beneath, raw: raw_edit.as_ref().unwrap_or(&none) }
                    } else if raw_edit.as_ref().is_some_and(|r| catalog::delta_parts(r).is_none()) {
                        WordEditMode::Whole
                    } else {
                        WordEditMode::Delta { beneath, raw: raw_edit.as_ref() }
                    };
                    (edit_words(canon, &old_val, mode, &edit).map_err(WriteErr::Refused)?, kept_area)
                }
            },
            (None, Some(drop_name), Some(scope)) => (
                scope
                    .drop_word_for(self.name, opts.project, canon, drop_name, &old_val, default_words)
                    .map_err(WriteErr::AdmitDenied)?,
                None,
            ),
            (None, Some(drop_name), None) => (scoped::drop_word(&old_val, drop_name, default_words), None),
            (None, None, Some(scope)) => scope
                .merge_write_entry(
                    (self.name, opts.project, canon, entry, self.cat.is_project_scoped(canon)),
                    &old_val,
                    &value,
                )
                .map_err(WriteErr::AdmitDenied)?,
            (None, None, None) => (value, None),
        };
        // A `{add, drop}` delta, or a keyed list's edited rows: validate, log and report the list the key reads, while
        // `settings.json` (and `_settings_until[canon].value`) stores what was edited.
        let is_delta_write = catalog::delta_parts(&raw_val).is_some();
        let new_val = if is_delta_write || (is_keyed && opts.word_edit.is_some()) {
            let beneath = word_beneath.clone().unwrap_or_else(|| self.words_beneath(canon, entry, opts.project, now));
            catalog::resolve_words_override(entry, &beneath, &raw_val)
                .map_or_else(|| raw_val.clone(), |(resolved, _)| resolved)
        } else {
            raw_val.clone()
        };

        if let Some(why) = catalog::value_error(canon, &new_val, entry, Some(&self.state_root))
            .or_else(|| catalog::write_error_against(canon, Some(&old_val), &new_val, entry))
            .or_else(|| {
                under_end.as_ref().and_then(|held| {
                    held.after_resolved
                        .as_ref()
                        .and_then(|after| catalog::write_error_against(canon, Some(&held.prior), after, entry))
                })
            })
            .or_else(|| wordgrammar::refusal(canon, Some(entry), &old_val, &new_val))
        {
            return Err(WriteErr::Refused(why));
        }
        if let Some(check) = admit.value {
            check(canon, &old_val, &new_val).map_err(WriteErr::AdmitDenied)?;
            if let Some(held) = &under_end {
                let after = held
                    .after_resolved
                    .clone()
                    .unwrap_or_else(|| word_beneath.clone().unwrap_or_else(|| self.words_beneath(canon, entry, opts.project, now)));
                check(canon, &held.prior, &after).map_err(WriteErr::AdmitDenied)?;
            }
        }
        // An edit that leaves the list where it reads with no override (a dropped word added back) follows the default,
        // as a whole-list write at that value does.
        if opts.word_edit.is_some() && opts.follow_default && !opts.pin && asked_until.is_none() && under_end.is_none() {
            let whole = SetOpts { word_edit: None, ..opts.clone() };
            let reads = if is_keyed {
                val::as_list(&raw_val).is_some_and(<[Value]>::is_empty).then(|| word_beneath.clone().unwrap_or_else(|| Value::Array(vec![])))
            } else if is_delta_write {
                catalog::delta_parts(&raw_val)
                    .is_some_and(|(add, drop)| add.is_empty() && drop.is_empty())
                    .then(|| new_val.clone())
            } else {
                self.at_default(canon, entry, &new_val, &whole).then(|| new_val.clone())
            };
            if let Some(reads) = reads {
                // Reverting reacquires the lock. Never discard a word added between the edit and that revert.
                let whole = SetOpts { expected_version: Some(self.version().map_err(WriteErr::Refused)?), ..whole };
                drop(guard);
                return self.follow_default(canon, reads, who, &whole, admit).map(|r| put_back_said(r, &reason));
            }
        }

        let mut pairs = read_override_pairs(&target)?;
        // The live end a plain write over a value that has one takes off without saying; the answer names it below. Read
        // before the pairs change; an ended or unreadable record reads None here, and no line is said.
        let had_end = expected
            .is_none()
            .then(|| timed::live_restore(&Value::Object(pairs.clone()), canon, now))
            .flatten()
            .map(|(prior, until)| (
                prior,
                match &until {
                    Value::Str(s) => s.clone(),
                    other => timed::format_iso(val::as_f64(other).unwrap_or_default())
                        .unwrap_or_else(|| val::repr_py(other)),
                },
            ));
        let (guessed, no_end) = match &reason {
            Some(Reason::Ends { iso, .. }) => match self.no_guessed_end(opts, canon, entry, &pairs, &old_val, &new_val, now) {
                None => (Some(iso.clone()), None),
                Some(line) => (None, line),
            },
            _ => (None, None),
        };
        let ends_by_reason = guessed.is_some();
        let until_iso = until_iso.or(guessed);
        let already_in_file = pairs.iter().any(|(k, _)| k == canon);
        if let Some(Expected::RawOverride(before)) = expected {
            let raw = pairs.iter().find(|(k, _)| k == canon).map(|(_, v)| v);
            if raw != Some(before) || pairs.iter().any(|(k, v)| k == timed::RECORDS && v.get(canon).is_some()) {
                return Err(WriteErr::Refused(format!("{canon} changed or is timed; nothing written")));
            }
        }
        if let Some(Expected::Timed { before, record, .. }) = expected {
            let raw = pairs.iter().find(|(k, _)| k == canon).map(|(_, v)| v);
            let held = pairs.iter().find(|(k, _)| k == timed::RECORDS).and_then(|(_, v)| v.get(canon));
            if raw != Some(before) || held != Some(record) {
                return Err(WriteErr::Refused(format!("{canon} or its end changed; nothing written")));
            }
        }
        if let Some(Expected::ScopedWords(before)) = expected {
            // Keep capacity's compare-under-lock guard. Never publish a fallback over a refused
            // override, erase another word's timer, or lose a non-word through the scoped merge.
            let raw = pairs.iter().find(|(k, _)| k == canon).map(|(_, v)| v);
            let timed = pairs.iter().any(|(k, v)| k == timed::RECORDS && v.get(canon).is_some());
            if before != &old_val || raw.is_some_and(|v| v != before) || timed
                || val::as_list(before).is_none_or(|words| words.iter().any(|w| {
                    !default_words.contains(w) && w.as_str().and_then(scoped::word_name).is_none()
                }))
            {
                return Err(WriteErr::Refused(format!("{canon} moved, is timed or did not read cleanly; nothing written")));
            }
        }
        if opts.refuse_clear && emptied(&new_val) {
            if let Some(why) = pairs.iter().find(|(k, _)| k == canon).and_then(|(_, held)| clear_why(canon, held)) {
                return Err(WriteErr::Refused(why));
            }
        }
        // A person naming the value a live --until dose holds, with no --until, makes it lasting: the end time goes and
        // the value stays. Only a whole value a writer named (`follow_default`): a program repeating itself, a scoped
        // merge or a word edit never ends somebody's trial.
        let named = opts.follow_default && expected.is_none() && opts.scope.is_none() && opts.drop_name.is_none()
            && opts.word_edit.is_none();
        let ends = (named && until_iso.is_none() && val::py_eq(&old_val, &new_val))
            .then(|| timed::live_restore(&Value::Object(pairs.clone()), canon, now))
            .flatten()
            .map(|(_, until)| until);
        let replacing_delta = opts.replace
            && opts.word_edit.is_none()
            && !is_delta_write
            && pairs.iter().find(|(k, _)| k == canon).is_some_and(|(_, v)| catalog::delta_parts(v).is_some());
        // A stored row the list does not read may leave the file while the list reads the same: still a write.
        let unstored = is_keyed && opts.word_edit.is_some_and(|edit| {
            raw_edit.as_ref().is_some_and(|raw| edit.drop.iter().any(|w| holds_word(raw, w) && !holds_word(&old_val, w)))
        });
        if ends.is_none() && !opts.pin && !replacing_delta && !unstored && until_iso.is_none() && (already_in_file || expected.is_some()) && val::py_eq(&old_val, &new_val) {
            return Ok(WriteResult::Unchanged(format!(
                "{} settings set: {canon} is already {} in {}",
                self.name,
                val::repr_py(&new_val),
                self.where_label(opts.project)
            )));
        }

        let ended = ends.is_some().then(|| timed::view(&Value::Object(pairs.clone()), canon, now).until).flatten();
        // Remove legacy `was` aliases when writing canonical key
        strip_legacy_aliases(&mut pairs, entry);

        // Capture the old raw override for expiry; for readback-tracked dials, `--until` restores
        // the last CREDITED value rather than an uncredited intermediate or stale chained prior.
        let credited_prior = if let Some(Expected::Back { under, .. }) = expected {
            until_iso.is_some().then(|| under.cloned())
        } else if until_iso.is_some() && opts.project.is_none() && !matches!(expected, Some(Expected::Timed { .. })) {
            self.credited_prior_for_until(canon, entry, &pairs, now)?
        } else {
            None
        };
        if let Some(Expected::Timed { after, .. }) = expected {
            timed::edit_live(&mut pairs, canon, &raw_val, after);
        } else if let Some(held) = &under_end {
            timed::edit_live(&mut pairs, canon, &raw_val, held.after.as_ref());
        } else {
            let previous_raw = val::map_remove(&mut pairs, canon);
            pairs.push((canon.to_string(), raw_val.clone()));
            timed::record_with_prior(
                &mut pairs,
                canon,
                &raw_val,
                previous_raw.as_ref(),
                until_iso.as_deref(),
                credited_prior,
            );
        }

        // Step 1: Append intent row to `settings-changes.jsonl` BEFORE atomic rename
        let mut extra: Vec<(&'static str, Value)> = ends
            .into_iter()
            .map(|u| ("ended_until", u))
            .chain(ask_fields(opts))
            .collect();
        if let Some(area) = kept_area.as_deref() {
            extra.extend(area_ledger_fields(who, area, opts.because));
        }
        let back_row = matches!(expected, Some(Expected::Back { .. }));
        if back_row {
            extra.push(("back", Value::Bool(true)));
        }
        self.ledger_row_marked(
            if back_row { "revert" } else { "set" },
            canon,
            [old_val.clone(), new_val.clone()],
            (who, opts.because, opts.project),
            Some(until_iso.as_deref()),
            extra,
        )?;
        // What a guessed end goes back to, read from the record just made. It gates the one line below (a word-end is
        // said only when the record it wrote is live); the line itself names the reason word, not the value.
        let back = ends_by_reason
            .then(|| timed::live_restore(&Value::Object(pairs.clone()), canon, now))
            .flatten()
            .map(|(prior, _)| {
                let beneath = self.words_beneath(canon, entry, opts.project, now);
                match prior {
                    Some(raw) => {
                        let reads = catalog::resolve_words_override(entry, &beneath, &raw).map_or(raw, |(v, _)| v);
                        val::repr_py(&reads)
                    }
                    None => format!("the default {}", val::repr_py(&beneath)),
                }
            });
        // Step 2: Atomic publish of `settings.json`
        write_override_pairs(&target, pairs)?;

        let version = self.bump_version().map_err(WriteErr::Refused)?;
        let where_s = self.where_label(opts.project);
        let until_tail = until_iso.as_deref().map(|iso| format!(" until {iso}")).unwrap_or_default();
        let headline = match &ended {
            Some(when) => format!("{} settings set: {canon} stays {}, its end time ({when}) is gone, in {where_s}", self.name, val::repr_py(&new_val)),
            None => format!("{} settings set: {canon} = {} (was {}){until_tail} in {where_s}", self.name, val::repr_py(&new_val), val::repr_py(&old_val)),
        };
        let mut out = vec![
            headline,
            format!("  ledger: one intent row in {} beside {where_s}", products::CHANGES),
        ];
        if opts.pin && at_default {
            out.insert(1, "  pinned at the shipped default: it will not follow a later change of the default".to_string());
        } else if opts.follow_default && opts.project.is_some() && self.at_default(canon, entry, &new_val, &SetOpts { project: None, ..opts.clone() }) {
            let host = self.lookup_at(canon, None, now).map_or(Value::Null, |(v, _)| v);
            out.insert(1, format!(
                "  {canon} is the shipped default, but {where_s} inherits the host's {} without an override of its own: \
                 this one is written, and it will not follow a later change of the default",
                val::repr_py(&host)
            ));
        }
        if let Some(held) = &under_end {
            out.insert(1, held.said());
        }
        match (&reason, &back) {
            (Some(Reason::Ends { phrase, .. }), Some(_)) => {
                let iso = until_iso.as_deref().unwrap_or_default();
                let keep = if opts.word_edit.is_some() {
                    format!("`{} settings revert {canon}`, then the same words with --pin", self.name)
                } else {
                    "the same line with another reason".to_string()
                };
                out.insert(1, format!(
                    "  ends {iso} because the reason says {phrase:?}; to keep it: {keep}"
                ));
            }
            (Some(Reason::Open { phrase }), _) if until_iso.is_none() => out.insert(1, format!(
                "  no end: the reason ends on a condition ({phrase:?}), which no clock reads; it stands until `{} settings \
                 revert {canon} --because TEXT`. to give it an end, revert it and set it again with --until TIME",
                self.name
            )),
            _ => {}
        }
        if let Some(line) = no_end {
            out.insert(1, line);
        }
        // A write that took a live end off says so, and names the two steps that keep it: a --until written over the
        // value that stands now records that value as its own prior (the reader's job_c80c04072c288e3c0f07375a), so
        // the end only comes back to what the dose stood for if that stands first. The same-value headline already
        // says its end time is gone, and a write with an --until of its own keeps one.
        if ended.is_none() && until_iso.is_none() {
            if let Some((prior, when)) = &had_end {
                // A value as it reads when typed back: JSON in single quotes for a list or an object (cli.rs reads a
                // `[`-initial words value as JSON and splits anything else on commas and spaces, so repr_py's
                // `['devin=1']` is refused as typed words), repr_py for the rest.
                let typed = |v: &Value| match v {
                    Value::Array(_) | Value::Object(_) => format!("'{}'", val::dumps_compact(v)),
                    other => val::repr_py(other),
                };
                let steps = |p: &Value| -> Option<String> {
                    let (add, drop) = catalog::delta_parts(p)?;
                    let words = add.iter().map(|w| format!(" --add {w}")).chain(drop.iter().map(|w| format!(" --drop {w}")))
                        .collect::<Vec<_>>()
                        .join("");
                    (!words.is_empty()).then(|| format!("revert {canon} --default, then set {canon}{words}"))
                };
                let (back, keep) = match prior {
                    Some(p) => match steps(p) {
                        Some(steps) => (format!(", then back to {steps}"), format!("{steps}, then {} with --until {when}", typed(&new_val))),
                        None => (format!(", then back to {}", typed(p)), format!("set {} first, then {} with --until {when}", typed(p), typed(&new_val))),
                    },
                    None => (String::new(), format!("unset {canon} first, then set {} with --until {when}", typed(&new_val))),
                };
                out.insert(1, format!(
                    "  {canon} had an end ({when}{back}): this write took it off and the value stands with no end. \
                     To keep that end, {keep}"
                ));
            }
        }
        if until_iso.is_none() {
            out.extend(self.exemption_note(canon, &old_val, &new_val));
        }
        out.extend(self.local_readers_note(canon, &new_val));
        Ok(WriteResult::Wrote { rc: 0, out, err: vec![], version, old_value: old_val, new_value: new_val, until: until_iso })
    }

    /// Resolve the `--until` restore baseline for `canon` from dial `readback` rows in the
    /// settings ledger(s). Returns `Ok(None)` when `canon` has no `readback` history (so callers
    /// keep `timed::record`'s existing carry-forward behavior), `Ok(Some(None))` when the last
    /// credited value is the shipped default, and `Ok(Some(Some(v)))` for a credited override `v`.
    fn credited_prior_for_until(
        &self,
        canon: &str,
        entry: &Value,
        pairs: &[(String, Value)],
        now: f64,
    ) -> Result<Option<Option<Value>>, WriteErr> {
        let mut rows = read_readback_rows(&self.changes_path(), canon, true)?;
        if let Some(other) = self.other_changes_path() {
            rows.extend(read_readback_rows(&other, canon, false)?);
        }
        if rows.is_empty() {
            return Ok(None);
        }
        rows.sort_by(|a, b| a.ts.cmp(&b.ts));
        let shipped = self.shipped(canon, entry, now);
        let matches_shipped = |v: &Value| shipped.as_ref().is_some_and(|s| val::py_eq(s, v));
        if let Some(credited) = rows
            .iter()
            .rev()
            .filter(|r| r.credited)
            .find_map(|r| self.parse_readback_value(canon, entry, &r.new))
        {
            let restored = match credited {
                ParsedReadback::Default => None,
                ParsedReadback::Value(v) => (!matches_shipped(&v)).then_some(v),
            };
            return Ok(Some(restored));
        }
        let previous_raw = pairs.iter().find(|(k, _)| k == canon).map(|(_, v)| v);
        let previous_record = pairs
            .iter()
            .find(|(k, _)| k == timed::RECORDS)
            .and_then(|(_, v)| v.get(canon));
        let mut cursor = timed::standing_prior(previous_raw, previous_record).or_else(|| shipped.clone());
        let as_effective = |p: &ParsedReadback| -> Option<Value> {
            match p {
                ParsedReadback::Default => shipped.clone(),
                ParsedReadback::Value(v) => Some(v.clone()),
            }
        };
        for row in rows.iter().rev() {
            if !matches!(row.phase.as_str(), "before" | "superseded" | "after") {
                continue;
            }
            let (Some(was), Some(new)) = (
                self.parse_readback_value(canon, entry, &row.was),
                self.parse_readback_value(canon, entry, &row.new),
            ) else {
                continue;
            };
            let new_eff = as_effective(&new);
            let same = match (&cursor, &new_eff) {
                (Some(c), Some(n)) => val::py_eq(c, n),
                (None, None) => true,
                _ => false,
            };
            if same {
                // A trial read back (`after`, credited or not) whose value still stands is settled: the walk unwinds only trials
                // cut short or still open, never past a read-back value, so a week of overlapped readbacks cannot unwind a
                // standing dial to whatever stood before they began.
                if row.phase == "after" {
                    break;
                }
                cursor = as_effective(&was);
            }
        }
        Ok(Some(cursor.filter(|v| !matches_shipped(v))))
    }

    fn parse_readback_value(&self, canon: &str, entry: &Value, raw: &Value) -> Option<ParsedReadback> {
        let kind = entry.get("type").and_then(Value::as_str).unwrap_or("text");
        let root = Some(self.state_root.as_path());
        match raw {
            Value::Null => None,
            Value::Str(s) => {
                let trimmed = s.trim();
                if matches!(trimmed, "default" | "unset")
                    && catalog::value_error(canon, raw, entry, root).is_some()
                {
                    return Some(ParsedReadback::Default);
                }
                let parsed = if matches!(kind, "text" | "choice") {
                    Value::Str(trimmed.to_string())
                } else {
                    super::cli::parse_cli_value_marked(kind, trimmed, false, matches!(entry.get("spaced"), Some(Value::Bool(true))))
                };
                catalog::value_error(canon, &parsed, entry, root)
                    .is_none()
                    .then_some(ParsedReadback::Value(parsed))
            }
            other => catalog::value_error(canon, other, entry, root)
                .is_none()
                .then(|| ParsedReadback::Value(other.clone())),
        }
    }

    fn at_default(&self, canon: &str, entry: &Value, value: &Value, opts: &SetOpts<'_>) -> bool {
        self.at_default_with_area(canon, entry, value, opts, false)
    }

    fn at_default_with_area(&self, canon: &str, entry: &Value, value: &Value, opts: &SetOpts<'_>, area_keeper_write: bool) -> bool {
        let timed = opts.until.is_some_and(|u| !u.trim().is_empty());
        let fab_project_write = self.name == "fab" && opts.project.is_some();
        if timed || (opts.scope.is_some() && !area_keeper_write && !fab_project_write) || opts.drop_name.is_some() || opts.word_edit.is_some() || self.cat.is_cross_read(canon) {
            return false;
        }
        let now = Self::now_secs();
        let base = if opts.project.is_some() {
            self.lookup_at(canon, None, now).map(|(value, _)| value)
        } else {
            self.shipped(canon, entry, now)
        };
        base.is_some_and(|base| std::mem::discriminant(&base) == std::mem::discriminant(value) && val::py_eq(&base, value))
    }

    fn follow_default(
        &self,
        canon: &str,
        value: Value,
        who: &str,
        opts: &SetOpts<'_>,
        admit: WriteAdmit<'_>,
    ) -> Result<WriteResult, WriteErr> {
        let said = |did: &str| {
            format!(
                "{} settings set: {canon} = {} is the shipped default, so the key follows it: {did} (--pin holds this value \
                 against a later change of the default)",
                self.name,
                val::repr_py(&value)
            )
        };
        let revert = RevertOpts {
            project: opts.project,
            because: opts.because,
            expected_version: opts.expected_version,
            held_by: opts.held_by,
            accept_loss: opts.accept_loss,
            other_side: opts.other_side,
            watches: opts.watches,
            drop_dose: true,
            followed: true,
            refuse_clear: opts.refuse_clear && emptied(&value),
            scope: opts.scope,
            ..RevertOpts::default()
        };
        Ok(match self.revert_keys_inner(Some(&[canon.to_string()]), false, who, &revert, admit)? {
            WriteResult::Wrote { rc, mut out, err, version, old_value, .. } => {
                out.insert(0, said("the override that held it is dropped"));
                WriteResult::Wrote { rc, out, err, version, old_value, new_value: value, until: None }
            }
            WriteResult::Unchanged(_) => WriteResult::Unchanged(said("no override is written")),
            other => other,
        })
    }

    /// One line when a write of the reader routes, or of the seats only a local model may read, leaves a route those seats
    /// will skip (fleetd_infra::localread). Never a refusal: other seats may use the route.
    fn local_readers_note(&self, key: &str, new: &Value) -> Option<String> {
        use fleetd_infra::localread::{route_seat, shown_local, skip_line, KEY, ROUTES_KEY, SERVED_KEY};
        if key != KEY && key != ROUTES_KEY { return None; }
        let words = |k: &str| -> Vec<String> {
            let held = if k == key { Some(new.clone()) } else { self.lookup(k, None).map(|(v, _)| v) };
            held.as_ref().and_then(val::as_list).unwrap_or_default().iter().filter_map(Value::as_str).map(str::to_owned).collect()
        };
        let served = words(SERVED_KEY);
        let record = |seat: &str| {
            let path = self.state_root.join("fleetd-front/seats").join(format!("{seat}.json"));
            serde_json::from_slice(&fleetd_infra::fs::read_regular(&path).ok()?).ok()
        };
        skip_line(&words(KEY), &words(ROUTES_KEY), |route| {
            let seat = route_seat(route).filter(|s| !s.contains('/') && !s.contains(".."));
            shown_local(route, &served, seat.and_then(record).as_ref())
        })
    }

    /// The review rule's one-line note when a write to a seat-keyed setting (`*_seats`, `*_seat_words`) brings in an
    /// off-word (`<seat>=off`, fleetd_infra::seat_exemption) that carries no end of its own: not a refusal, the rule
    /// the seat doctor will hold it to.
    fn exemption_note(&self, key: &str, old: &Value, new: &Value) -> Option<String> {
        use fleetd_infra::seat_exemption::{off_word, review_note, seat_keyed, DEFAULT_REVIEW_DAYS};
        if !seat_keyed(key) {
            return None;
        }
        let had: Vec<&str> = val::as_list(old).unwrap_or_default().iter().filter_map(Value::as_str).collect();
        let fresh: Vec<String> = val::as_list(new)
            .unwrap_or_default()
            .iter()
            .filter_map(Value::as_str)
            .filter(|w| !had.contains(w) && off_word(w).is_some_and(|o| o.until.is_none()))
            .map(str::to_owned)
            .collect();
        if fresh.is_empty() {
            return None;
        }
        Some(review_note(key, &fresh, DEFAULT_REVIEW_DAYS))
    }

    /// Revert one key, multiple keys, or all overrides on host or project override.
    pub fn revert_keys(
        &self,
        keys: Option<&[String]>,
        all: bool,
        who: &str,
        opts: &RevertOpts<'_>,
        admit: &dyn Fn(&str) -> Result<(), String>,
    ) -> WriteResult {
        self.revert_or_step_back(keys, all, who, opts, WriteAdmit { key: admit, value: None })
            .unwrap_or_else(WriteErr::into_result)
    }

    /// Revert one key, multiple keys, or all overrides with value-level caller admission (`admit_value`).
    pub(crate) fn revert_keys_gated(
        &self,
        keys: Option<&[String]>,
        all: bool,
        who: &str,
        opts: &RevertOpts<'_>,
        admit: &dyn Fn(&str) -> Result<(), String>,
        admit_value: ValueAdmitFn<'_>,
    ) -> WriteResult {
        self.revert_or_step_back(keys, all, who, opts, WriteAdmit { key: admit, value: Some(admit_value) })
            .unwrap_or_else(WriteErr::into_result)
    }

    fn revert_or_step_back(
        &self,
        keys: Option<&[String]>,
        all: bool,
        who: &str,
        opts: &RevertOpts<'_>,
        admit: WriteAdmit<'_>,
    ) -> Result<WriteResult, WriteErr> {
        let mut note = None;
        if let Some(keys) = keys.filter(|_| !all && !opts.drop_dose && !opts.to_default) {
            match self.step_back(keys, who, opts, admit)? {
                Back::Stepped(wrote) => return Ok(wrote),
                Back::No(passed_over) => note = passed_over,
            }
        }
        let mut done = self.revert_keys_inner(keys, all, who, opts, admit)?;
        if let WriteResult::Wrote { out, .. } = &mut done {
            out.extend(note);
        }
        Ok(done)
    }

    fn revert_keys_inner(
        &self,
        keys: Option<&[String]>,
        all: bool,
        who: &str,
        opts: &RevertOpts<'_>,
        admit: WriteAdmit<'_>,
    ) -> Result<WriteResult, WriteErr> {
        if opts.because.trim().is_empty() {
            return Err(WriteErr::Refused("settings writes need --because".to_string()));
        }
        if let Some(why) = opts.project.and_then(products::check_project_name) {
            return Err(WriteErr::Refused(why));
        }
        if all && opts.scope.is_some() {
            return Err(WriteErr::AdmitDenied(format!(
                "{} may not revert --all: name a key of an area this seat keeps",
                scoped::SCOPED_CAP
            )));
        }
        let (target, _guard) = self.lock_override(opts.project, opts.expected_version)?;
        let mut pairs = read_override_pairs(&target)?;

        let to_revert: Vec<String> = if all {
            pairs.iter().map(|(k, _)| k.clone()).filter(|k| k != timed::RECORDS).collect()
        } else {
            keys.unwrap_or(&[])
                .iter()
                .map(|raw_k| {
                    let holds = |name: &str| pairs.iter().any(|(k, _)| k == name);
                    if let Some(canon) = self.cat.resolve_key(raw_k) {
                        // An old name beside the key that replaced it decides nothing: it leaves alone.
                        if canon != raw_k.as_str() && holds(raw_k) && holds(canon) {
                            return Ok(raw_k.clone());
                        }
                        Ok(canon.to_string())
                    } else if self.cat.retired_why(raw_k).is_some() {
                        Ok(raw_k.clone())
                    } else if raw_k.as_str() != timed::RECORDS && holds(raw_k) {
                        // A dead key: the file holds it and no catalog of this release knows it. Nothing reads it, so revert ends it by
                        // removal — there is no shipped default to restore.
                        Ok(raw_k.clone())
                    } else {
                        Err(WriteErr::UnknownKey(raw_k.clone()))
                    }
                })
                .collect::<Result<_, _>>()?
        };

        let revert_areas = match opts.scope {
            Some(scope) => scope
                .check_revert(self.name, opts.project, all, &to_revert, |k| {
                    self.cat
                        .resolve_key(k)
                        .and_then(|c| self.cat.keys.get_key_value(c).map(|(ck, e)| (ck.as_str(), e)))
                })
                .map_err(WriteErr::AdmitDenied)?,
            None => std::collections::HashMap::new(),
        };

        for k in &to_revert {
            (admit.key)(self.cat.resolve_key(k).unwrap_or(k)).map_err(WriteErr::AdmitDenied)?;
        }

        let now = Self::now_secs();
        let where_s = self.where_label(opts.project);
        struct PlannedRevert {
            key: String,
            old_val: Value,
            after: Value,
            mark: Vec<(&'static str, Value)>,
            restored: bool,
        }
        let mut planned: Vec<PlannedRevert> = Vec::new();

        // Phase 1: compute and validate EVERY key in memory under the lock before writing any ledger row.
        for k in &to_revert {
            if opts.refuse_clear {
                if let Some(why) = pairs.iter().find(|(held, _)| held == k).and_then(|(_, held)| clear_why(k, held)) {
                    return Err(WriteErr::Refused(why));
                }
            }
            let restore = if all || opts.drop_dose || opts.to_default { None } else { timed::live_restore(&Value::Object(pairs.clone()), k, now) };
            // A dead key — the file holds it and no catalog of this release knows it, or it is an old name beside the
            // key that replaced it — ends absent: no shipped default stands under it, and a live dose's prior is just
            // as unread, so neither is written back.
            let old_name = self.cat.resolve_key(k).is_some_and(|canon| canon != k.as_str());
            let dead = old_name || self.cat.resolve_key(k).is_none() && self.cat.retired_why(k).is_none();
            let removed_val = val::map_remove(&mut pairs, k);
            let old_val = (!old_name)
                .then(|| self.lookup_at(k, opts.project, now).map(|(v, _)| v))
                .flatten()
                .or_else(|| removed_val.clone())
                .unwrap_or(Value::Null);
            // An override still under a key's old name is this key's override: lifting it out is the revert.
            let removed_val = removed_val.or(self.cat.entry(k).and_then(|entry| strip_legacy_aliases(&mut pairs, entry)));
            timed::record(&mut pairs, k, &Value::Null, None, None);
            let (restored, ended_until) = match restore {
                Some((prior, until)) => (if dead { None } else { prior }, Some(until)),
                None => (None, None),
            };
            if let Some(prior) = &restored {
                pairs.push((k.clone(), prior.clone()));
            }
            if removed_val.is_some() {
                let canon = self.cat.resolve_key(k).unwrap_or(k);
                let def = self.cat.default_of(k).cloned().unwrap_or(Value::Null);
                let after = match &restored {
                    Some(prior) => {
                        if let Some(entry) = self.cat.entry(canon).filter(|_| !dead) {
                            let beneath = self.words_beneath(canon, entry, opts.project, now);
                            catalog::resolve_words_override(entry, &beneath, prior)
                                .map_or_else(|| prior.clone(), |(resolved, _)| resolved)
                        } else {
                            prior.clone()
                        }
                    }
                    None if !dead => self.without_layer_at(canon, opts.project, now).unwrap_or(def),
                    None => def,
                };
                if !dead {
                    if let Some(entry) = self.cat.entry(canon) {
                        if restored.is_some() {
                            if let Some(why) = catalog::value_error(canon, &after, entry, Some(&self.state_root))
                                .or_else(|| catalog::write_error_against(canon, Some(&old_val), &after, entry))
                            {
                                return Err(WriteErr::Refused(why));
                            }
                        }
                        if let Some(check) = admit.value {
                            check(canon, &old_val, &after).map_err(WriteErr::AdmitDenied)?;
                        }
                    }
                }
                let mut mark: Vec<(&'static str, Value)> = ended_until.iter().map(|u| ("ended_until", u.clone())).collect();
                if opts.followed {
                    mark.push(("followed", Value::Bool(true)));
                }
                mark.extend(ask_fields_for(opts.other_side, opts.watches));
                if let Some(area) = revert_areas.get(k) {
                    mark.extend(area_ledger_fields(who, area, opts.because));
                }
                planned.push(PlannedRevert {
                    key: k.clone(),
                    old_val,
                    after,
                    mark,
                    restored: restored.is_some(),
                });
            }
        }

        if planned.is_empty() {
            let label = if all { "no overrides".to_string() } else { to_revert.join(", ") };
            return Ok(WriteResult::Unchanged(format!("{} settings revert: {label} already at default in {where_s}", self.name)));
        }

        // Phase 2: every key passed validation; append ledger rows, then atomically replace settings.json.
        let mut removed = Vec::with_capacity(planned.len());
        let mut ended = Vec::new();
        let (mut last_old, mut last_new) = (Value::Null, Value::Null);
        for item in planned {
            self.ledger_row_marked("revert", &item.key, [item.old_val.clone(), item.after.clone()], (who, opts.because, opts.project), None, item.mark)?;
            last_old = item.old_val;
            last_new = item.after;
            if item.restored {
                ended.push(item.key.clone());
            }
            removed.push(item.key);
        }

        write_override_pairs(&target, pairs)?;
        let version = self.bump_version().map_err(WriteErr::Refused)?;
        let out = if removed.len() == 1 {
            let headline = if !ended.is_empty() {
                format!(
                    "{} settings revert: {} back to {}, the value its --until dose replaced, in {where_s}: the dose is ended",
                    self.name,
                    removed[0],
                    val::repr_py(&last_new)
                )
            } else if self.cat.has(&removed[0]) {
                format!("{} settings revert: {} back to its default in {where_s}", self.name, removed[0])
            } else if let Some(canon) = self.cat.resolve_key(&removed[0]) {
                format!("{} settings revert: removed {}, the old name of {canon}, from {where_s}: {canon} is set by its own name and stays", self.name, removed[0])
            } else if self.cat.retired_why(&removed[0]).is_some() {
                format!("{} settings revert: removed retired {} from {where_s}", self.name, removed[0])
            } else {
                format!(
                    "{} settings revert: removed {} from {where_s}: the file held it and no catalog of this release knows it, so it read nothing",
                    self.name, removed[0]
                )
            };
            vec![headline, format!("  ledger: one intent row in {} beside {where_s}", products::CHANGES)]
        } else {
            // Keys no catalog of this release knows (dead) or that retired had no default to go back to: they left
            // the file, and the headline says so rather than claiming every key went back to a default.
            let homeless = removed.iter().filter(|k| !self.cat.has(k)).count();
            let mut headline = if ended.is_empty() {
                if homeless == 0 {
                    format!("{} settings revert: {} keys back to default in {where_s}", self.name, removed.len())
                } else if homeless == removed.len() {
                    format!("{} settings revert: {} keys removed in {where_s}: dead or retired, with no shipped default to restore", self.name, removed.len())
                } else {
                    format!(
                        "{} settings revert: {} keys in {where_s}: {} back to default, {} removed with no shipped default (dead or retired)",
                        self.name,
                        removed.len(),
                        removed.len() - homeless,
                        homeless
                    )
                }
            } else {
                format!("{} settings revert: {} keys reverted in {where_s}", self.name, removed.len())
            };
            if !ended.is_empty() {
                headline.push_str(&format!(
                    "; {} ended a live --until dose, back to the value it replaced: {}",
                    ended.len(),
                    ended.join(", ")
                ));
            }
            if homeless > 0 && !ended.is_empty() {
                headline.push_str(&format!("; {homeless} removed with no shipped default (dead or retired)"));
            }
            vec![
                headline,
                format!("  ledger: {} intent rows in {} beside {where_s}", removed.len(), products::CHANGES),
            ]
        };
        Ok(WriteResult::Wrote { rc: 0, out, err: vec![], version, old_value: last_old, new_value: last_new, until: None })
    }

    fn append_change(&self, row: &Value) -> Result<(), std::io::Error> {
        let path = self.changes_path();
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut line = val::dumps_compact(row);
        line.push('\n');
        let mut opts = OpenOptions::new();
        opts.create(true).append(true);
        let mut f = fleetd_infra::fs::open_no_follow(&path, &mut opts, true)?;
        if !f.metadata()?.is_file() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "settings changes ledger is not a regular file",
            ));
        }
        f.write_all(line.as_bytes())?;
        f.sync_all()?;
        Ok(())
    }
}

/// One `--until` dose the clock ended, as the gc loop's settings-lapse step writes (or would write) it into the file.
#[derive(Clone, Debug)]
pub struct Lapse {
    pub key: String,
    /// The value the timed write set, still in the file.
    pub dose: Value,
    /// What the file holds once the dose lapses: the standing value, or None (the key leaves the file).
    pub restored: Option<Value>,
    /// The deadline that passed.
    pub until: String,
}

impl Lapse {
    pub fn said(&self) -> String {
        let now = self.restored.as_ref().map_or_else(|| "absent (the default reads)".to_string(), val::dumps_compact);
        format!("{} = {} until {}, now {}", self.key, val::dumps_compact(&self.dose), self.until, now)
    }
}

impl Product {
    /// The clock's end of every lapsed `--until` dose in the host override, written into the file itself: each key
    /// whose timed write's deadline passed takes back its standing value (or leaves the file) and loses its record,
    /// with one `lapse` row each in the settings-changes ledger before the file is replaced, all under the override's
    /// lock. A read already answers so (`timed::view`); this makes the raw file say it too, for every reader that
    /// parses the file instead of asking the store. `apply` false reads and reports only.
    pub fn lapse_expired(&self, now: f64, apply: bool) -> Result<Vec<Lapse>, String> {
        let said = |e: WriteErr| match e {
            WriteErr::Refused(why) | WriteErr::AdmitDenied(why) | WriteErr::UnknownKey(why) => why,
            WriteErr::VersionConflict => "version conflict".to_string(),
        };
        if !apply {
            return read_override_pairs(&self.own_path).map(|pairs| lapses(&pairs, now)).map_err(said);
        }
        let (target, _guard) = self.lock_override(None, None).map_err(said)?;
        let mut pairs = read_override_pairs(&target).map_err(said)?;
        let found = lapses(&pairs, now);
        if found.is_empty() {
            return Ok(found);
        }
        let why = "its --until deadline passed: the gc loop's settings-lapse step wrote the clock's revert into the file";
        for lapse in &found {
            match &lapse.restored {
                Some(prior) => {
                    if let Some(slot) = pairs.iter_mut().find(|(k, _)| *k == lapse.key) {
                        slot.1 = prior.clone();
                    }
                }
                None => {
                    val::map_remove(&mut pairs, &lapse.key);
                }
            }
            timed::record(&mut pairs, &lapse.key, &Value::Null, None, None);
            let reads = lapse.restored.clone().or_else(|| self.cat.default_of(&lapse.key).cloned()).unwrap_or(Value::Null);
            self.record_ledger_row("lapse", &lapse.key, [lapse.dose.clone(), reads], ("gcloop", why, None), Some(Some(&lapse.until)))
                .map_err(said)?;
        }
        write_override_pairs(&target, pairs).map_err(said)?;
        self.bump_version()?;
        Ok(found)
    }
}

/// One live `--until` dose whose end is near and changes what the key reads: the value now, the value it falls back to,
/// and who set it and why (the ledger's last `set` row for the key).
#[derive(Clone, Debug)]
pub struct Ending {
    pub product: &'static str,
    pub project: Option<String>,
    pub key: String,
    pub value: Value,
    pub falls_to: Value,
    pub until: String,
    pub who: String,
    pub why: String,
}

impl Ending {
    /// The dose's identity: the same key dosed to another end is told again.
    pub fn id(&self) -> String {
        format!("{}/{}/{}@{}", self.product, self.project.as_deref().unwrap_or(""), self.key, self.until)
    }
}

impl Product {
    /// Every dose in the host override and, for a product with project overrides, in each project's, that ends within
    /// `within_s` of `now` AND changes what the key reads then. The fallback is what the store itself answers just past
    /// the end.
    pub fn ending(&self, now: f64, within_s: f64) -> Result<Vec<Ending>, String> {
        let mut files = vec![(None, self.own_path.clone())];
        if let Some(root) = &self.projects_root {
            let entries = match fs::read_dir(root) {
                Ok(entries) => entries,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
                Err(e) => return Err(format!("{}: {e}", root.display())),
            };
            for entry in entries {
                let entry = entry.map_err(|e| format!("{}: {e}", root.display()))?;
                let Ok(project) = entry.file_name().into_string() else { continue };
                if project == "_global" {
                    continue;
                }
                if let Some(path) = self.project_override_path(&project).filter(|p| p.is_file()) {
                    files.push((Some(project), path));
                }
            }
        }
        let mut out = Vec::new();
        for (project, path) in files {
            let Ok(pairs) = read_override_pairs(&path) else {
                return Err(format!("{} did not read", path.display()));
            };
            let doc = Value::Object(pairs);
            let Some(Value::Object(records)) = doc.get(timed::RECORDS) else { continue };
            for (key, _) in records {
                let Some(until) = timed::view(&doc, key, now).until else { continue };
                let Some(at) = fleetd_infra::settings_until::parse_until_str(&until) else { continue };
                if at - now > within_s {
                    continue;
                }
                let read = |when: f64| self.lookup_at(key, project.as_deref(), when).map_or(Value::Null, |(v, _)| v);
                let (value, falls_to) = (read(now), read(at + 1.0));
                if val::py_eq(&value, &falls_to) {
                    continue;
                }
                let (who, why) = self.last_set(key, project.as_deref());
                out.push(Ending { product: self.name, project: project.clone(), key: key.clone(), value, falls_to, until, who, why });
            }
        }
        out.sort_by(|a, b| a.until.cmp(&b.until).then_with(|| a.key.cmp(&b.key)));
        Ok(out)
    }

    /// Who last set `key` on this layer, and why; both empty when the ledger holds no row for it.
    fn last_set(&self, key: &str, project: Option<&str>) -> (String, String) {
        super::swings::read_rows(&self.changes_path(), key)
            .into_iter()
            .filter(|row| row.op == "set" && row.project.as_deref() == project)
            .max_by(|a, b| a.ts.cmp(&b.ts))
            .map_or_else(Default::default, |row| (row.who.unwrap_or_default(), row.why))
    }
}

/// The lapsed doses in one override's pairs at `now`: each `_settings_until` record `timed::view` reads as expired.
fn lapses(pairs: &[(String, Value)], now: f64) -> Vec<Lapse> {
    let doc = Value::Object(pairs.to_vec());
    let Some(Value::Object(records)) = doc.get(timed::RECORDS) else { return Vec::new() };
    records
        .iter()
        .filter_map(|(key, _)| {
            let view = timed::view(&doc, key, now);
            view.expired.then(|| Lapse {
                key: key.clone(),
                dose: doc.get(key).cloned().unwrap_or(Value::Null),
                restored: view.value,
                until: view.ended.unwrap_or_default(),
            })
        })
        .collect()
}

#[derive(Clone, Debug)]
enum ParsedReadback {
    Default,
    Value(Value),
}

struct ReadbackRow {
    ts: String,
    phase: String,
    was: Value,
    new: Value,
    credited: bool,
}

fn ask_fields(opts: &SetOpts<'_>) -> Vec<(&'static str, Value)> {
    ask_fields_for(opts.other_side, opts.watches)
}

fn area_ledger_fields(who: &str, area: &str, because: &str) -> [(&'static str, Value); 3] {
    [
        ("seat", Value::Str(who.to_string())),
        ("area", Value::Str(area.to_string())),
        ("because", Value::Str(because.to_string())),
    ]
}

fn ask_fields_for(other_side: Option<&str>, watches: Option<&str>) -> Vec<(&'static str, Value)> {
    let answer = |s: Option<&str>| {
        s.filter(|s| !s.trim().is_empty()).map(|s| Value::Str(s.to_string()))
    };
    let mut out = Vec::new();
    for (field, value) in [("other_side", answer(other_side)), ("watches", answer(watches))] {
        if let Some(v) = value {
            out.push((field, v));
        }
    }
    out
}

fn read_readback_rows(path: &Path, key: &str, own_ledger: bool) -> Result<Vec<ReadbackRow>, WriteErr> {
    match super::changes_cache::load(path) {
        Ok(super::changes_cache::LedgerRead::Absent) => return Ok(Vec::new()),
        Ok(super::changes_cache::LedgerRead::Cached(cached)) => {
            let rows = cached
                .readbacks_by_key
                .get(key)
                .map(|items| {
                    items
                        .iter()
                        .map(|r| ReadbackRow {
                            ts: r.ts.clone(),
                            phase: r.phase.clone(),
                            was: r.was.clone(),
                            new: r.new.clone(),
                            credited: r.credited,
                        })
                        .collect()
                })
                .unwrap_or_default();
            return Ok(rows);
        }
        Err(super::changes_cache::LedgerErr::NotRegular) if own_ledger => {
            return Err(WriteErr::Refused("settings changes ledger is not a regular file".to_string()));
        }
        Err(super::changes_cache::LedgerErr::NotRegular) => return Ok(Vec::new()),
        Err(super::changes_cache::LedgerErr::Io(e)) if own_ledger => {
            return Err(WriteErr::Refused(format!("settings changes ledger did not read: {e}")));
        }
        Err(super::changes_cache::LedgerErr::Io(_)) => return Ok(Vec::new()),
        Ok(super::changes_cache::LedgerRead::TooLarge) => {}
    }
    let mut opts = OpenOptions::new();
    opts.read(true);
    let file = match fleetd_infra::fs::open_no_follow(path, &mut opts, true) {
        Ok(f) if f.metadata().is_ok_and(|m| m.is_file()) => f,
        Ok(_) if own_ledger => {
            return Err(WriteErr::Refused("settings changes ledger is not a regular file".to_string()));
        }
        Ok(_) => return Ok(Vec::new()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) if own_ledger => {
            return Err(WriteErr::Refused(format!("settings changes ledger did not read: {e}")));
        }
        Err(_) => return Ok(Vec::new()),
    };
    let mut out = Vec::new();
    for line in fleetd_infra::lines::Lines::new(file, 0).text() {
        let Ok(line) = line else {
            if own_ledger {
                return Err(WriteErr::Refused("settings changes ledger did not read".to_string()));
            }
            return Ok(Vec::new());
        };
        let trimmed = line.trim();
        if trimmed.is_empty() || !trimmed.contains(key) || !trimmed.contains("readback") {
            continue;
        }
        let Ok(obj) = val::loads_strict(trimmed) else {
            continue;
        };
        if obj.get("key").and_then(Value::as_str) != Some(key) {
            continue;
        }
        let op = obj
            .get("op")
            .or_else(|| obj.get("action"))
            .and_then(Value::as_str);
        if op != Some("readback") {
            continue;
        }
        let Some(phase) = obj.get("phase").and_then(Value::as_str) else {
            continue;
        };
        let Some([was, new]) = obj.get("change").and_then(val::as_list) else {
            continue;
        };
        let credited = super::changes_cache::readback_credited(phase, &obj);
        let ts = obj.get("ts").and_then(Value::as_str).unwrap_or("").to_string();
        out.push(ReadbackRow {
            ts,
            phase: phase.to_string(),
            was: was.clone(),
            new: new.clone(),
            credited,
        });
    }
    Ok(out)
}

fn read_override_pairs(target: &Path) -> Result<Vec<(String, Value)>, WriteErr> {
    let (existing_doc, read_why) = products::read_file_fresh(target);
    if let Some(w) = read_why {
        return Err(WriteErr::Refused(format!("override file {w}")));
    }
    Ok(match existing_doc {
        Some(Value::Object(p)) => p,
        _ => Vec::new(),
    })
}

fn write_override_pairs(target: &Path, pairs: Vec<(String, Value)>) -> Result<(), WriteErr> {
    let mut pretty = val::dumps_pretty(&Value::Object(pairs));
    pretty.push('\n');
    let len = pretty.len() as u64;
    replace_atomic(target, pretty.as_bytes(), ReplaceOptions { mode: 0o600 })
        .map_err(|e| WriteErr::Refused(format!("override write failed: {e}")))?;
    match val::loads_strict(&pretty) {
        Ok(doc @ Value::Object(_)) => products::seed_own_write(target, doc, len),
        _ => products::invalidate_memo(target),
    }
    Ok(())
}

/// An empty list, map or text: what a write blanks a key with.
fn emptied(value: &Value) -> bool {
    match value {
        Value::Str(s) => s.is_empty(),
        Value::Array(items) => items.is_empty(),
        Value::Object(pairs) => pairs.is_empty(),
        _ => false,
    }
}

fn clear_why(key: &str, held: &Value) -> Option<String> {
    let (n, what) = match held {
        Value::Str(s) => (s.chars().count(), "characters"),
        Value::Array(items) => (items.len(), "entries"),
        Value::Object(pairs) => (pairs.len(), "entries"),
        _ => return None,
    };
    (n > 0).then(|| format!("{key} override holds {n} {what}; clearing it needs explicit --empty"))
}

/// Take a key's old names (its `was`) out of the file; the first value one of them held, in the order a read asks them.
fn strip_legacy_aliases(pairs: &mut Vec<(String, Value)>, entry: &Value) -> Option<Value> {
    let names: Vec<&str> = match entry.get("was") {
        Some(Value::Str(old)) => vec![old],
        Some(Value::Array(items)) => items.iter().filter_map(Value::as_str).collect(),
        _ => Vec::new(),
    };
    names.into_iter().fold(None, |held, old| {
        let gone = val::map_remove(pairs, old);
        held.or(gone)
    })
}

#[cfg(test)]
mod audit16_tests {
    use super::*;

    #[test]
    fn audit16_append_change_refuses_symlink() {
        let d = std::env::temp_dir().join(format!("g5prodwrite-sym-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        let global = d.join("_global");
        fs::create_dir_all(&global).unwrap();
        let victim = d.join("victim.txt");
        fs::write(&victim, "keep\n").unwrap();
        std::os::unix::fs::symlink(&victim, global.join(products::CHANGES)).unwrap();

        let product = Product::fleet(&global, None, catalog::Catalog::shipped_fleet());
        let row = val::map(vec![("key", Value::Str("demo".into()))]);
        let res = product.append_change(&row);
        let after = fs::read_to_string(&victim).unwrap();
        let _ = fs::remove_dir_all(&d);

        assert!(res.is_err(), "append_change must refuse symlink at settings-changes.jsonl");
        assert_eq!(after, "keep\n", "append_change must never append through symlink");
    }
}

#[cfg(test)]
mod lapse_tests {
    use super::*;

    const NOW: f64 = 1_800_000_000.0;

    /// `settings get` read its prior; the raw file still said demo-codex. The lapse writes the clock's revert into the
    /// file, one ledger row a key, and leaves a live dose and every plain key as they were.
    #[test]
    fn lapse_writes_each_expired_dose_back_to_its_prior_and_keeps_live_ones() {
        let d = std::env::temp_dir().join(format!("g5prodwrite-lapse-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        let global = d.join("_global");
        fs::create_dir_all(&global).unwrap();
        let file = global.join(products::CONFIG);
        fs::write(&file, r#"{
 "seats.integrator_seat": "demo-codex",
 "console.port": 8181,
 "land.meter.seat": "lead-2",
 "gcloop.enabled": true,
 "_settings_until": {
  "seats.integrator_seat": {"value": "demo-codex", "until": "2026-11-29T17:00:00Z", "prior": "cred-steward-seat-next", "prior_present": true},
  "console.port": {"value": 8181, "until": 1795000000.0, "prior": null, "prior_present": false},
  "land.meter.seat": {"value": "lead-2", "until": 1900000000.0, "prior": "lead-1", "prior_present": true}
 }
}
"#).unwrap();
        let product = Product::fleet(&global, None, catalog::Catalog::shipped_fleet());
        let read_before = product.lookup_at("seats.integrator_seat", None, NOW).map(|(v, _)| v);

        let would = product.lapse_expired(NOW, false).unwrap();
        let mut keys: Vec<&str> = would.iter().map(|l| l.key.as_str()).collect();
        keys.sort_unstable();
        assert_eq!(keys, ["console.port", "seats.integrator_seat"]);
        assert!(fs::read_to_string(&file).unwrap().contains("demo-codex"), "a report-only lapse writes nothing");

        let done = product.lapse_expired(NOW, true).unwrap();
        assert_eq!(done.len(), 2);
        let (doc, why) = products::read_file_fresh(&file);
        assert!(why.is_none());
        let doc = doc.unwrap();
        assert_eq!(doc.get("seats.integrator_seat"), Some(&Value::Str("cred-steward-seat-next".into())));
        assert!(doc.get("console.port").is_none(), "a dose that replaced nothing leaves the file");
        assert_eq!(doc.get("land.meter.seat"), Some(&Value::Str("lead-2".into())), "a live dose stands");
        assert_eq!(doc.get("gcloop.enabled"), Some(&Value::Bool(true)));
        let records = doc.get(timed::RECORDS).unwrap();
        assert!(records.get("land.meter.seat").is_some() && records.get("seats.integrator_seat").is_none()
            && records.get("console.port").is_none());
        assert_eq!(product.lookup_at("seats.integrator_seat", None, NOW).map(|(v, _)| v), read_before,
            "the lapse changes no value the store's read answers");

        let ledger = fs::read_to_string(product.changes_path()).unwrap();
        let rows: Vec<&str> = ledger.lines().filter(|l| l.contains("\"lapse\"")).collect();
        assert_eq!(rows.len(), 2, "{ledger}");
        assert!(rows.iter().any(|r| r.contains("seats.integrator_seat") && r.contains("demo-codex") && r.contains("cred-steward-seat-next")));

        assert!(product.lapse_expired(NOW, true).unwrap().is_empty(), "a second pass finds nothing");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn hub_dead_trigger_ignore_is_settable_through_shipped_catalog() {
        let d = std::env::temp_dir().join(format!("g5prodwrite-deadtrig-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        let global = d.join("_global");
        fs::create_dir_all(&global).unwrap();
        let product = Product::fleet(&global, None, catalog::Catalog::shipped_fleet());
        let opts = SetOpts { because: "known retired trigger", ..Default::default() };
        let res = product.set_key(
            "hub.dead_trigger_ignore",
            Value::Array(vec![Value::Str("known-dead.path".into())]),
            "test-op",
            &opts,
            &|_| Ok(()),
        );
        let _ = fs::remove_dir_all(&d);
        assert!(matches!(res, WriteResult::Wrote { .. }), "hub.dead_trigger_ignore must be settable via fleet settings set, got: {res:?}");
    }

    #[test]
    fn apply_word_op_appends_removes_dedups_and_enforces_word_grammar_fail_closed() {
        let d = std::env::temp_dir().join(format!("g5prodwrite-wordop-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        let global = d.join("_global");
        fs::create_dir_all(&global).unwrap();
        let product = Product::fleet(&global, None, catalog::Catalog::shipped_fleet());
        let opts = SetOpts { because: "owner decision card decide:deadbeef", ends_elsewhere: true, ..Default::default() };

        let word_b = "push:akapug/repo-b@2026-12-30T13:00:00Z";
        let word_a = "push:akapug/repo-a@2026-12-30T13:00:00Z";

        // Malformed outward word -> refused fail-closed before any write.
        let err_outward = product.apply_word_op("judge.outward_allowed", WordOp::Add, "wordB", "owner", &opts, &|_| Ok(())).unwrap_err();
        assert!(err_outward.contains("malformed"), "{err_outward}");

        // Seed wordB first, then add wordA -> both preserved in order.
        let r1 = product.apply_word_op("judge.outward_allowed", WordOp::Add, word_b, "owner", &opts, &|_| Ok(())).unwrap();
        assert_eq!(r1, WordApply { changed: true, old_words: vec![], new_words: vec![word_b.into()] });
        let r2 = product.apply_word_op("judge.outward_allowed", WordOp::Add, word_a, "owner", &opts, &|_| Ok(())).unwrap();
        assert_eq!(r2, WordApply { changed: true, old_words: vec![word_b.into()], new_words: vec![word_b.into(), word_a.into()] });

        // Duplicate word -> idempotent and writes no extra ledger row.
        let ledger_before = fs::read_to_string(product.changes_path()).unwrap().lines().count();
        let r3 = product.apply_word_op("judge.outward_allowed", WordOp::Add, word_a, "owner", &opts, &|_| Ok(())).unwrap();
        assert_eq!(r3, WordApply { changed: false, old_words: vec![word_b.into(), word_a.into()], new_words: vec![word_b.into(), word_a.into()] });
        assert_eq!(fs::read_to_string(product.changes_path()).unwrap().lines().count(), ledger_before);

        // Remove wordB -> preserves wordA; removing absent word -> idempotent.
        let r4 = product.apply_word_op("judge.outward_allowed", WordOp::Remove, word_b, "owner", &opts, &|_| Ok(())).unwrap();
        assert_eq!(r4, WordApply { changed: true, old_words: vec![word_b.into(), word_a.into()], new_words: vec![word_a.into()] });
        let r5 = product.apply_word_op("judge.outward_allowed", WordOp::Remove, word_b, "owner", &opts, &|_| Ok(())).unwrap();
        assert_eq!(r5, WordApply { changed: false, old_words: vec![word_a.into()], new_words: vec![word_a.into()] });

        // Non-list setting -> refused fail-closed.
        let err_non_list = product.apply_word_op("console.host_name", WordOp::Add, "alpha", "owner", &opts, &|_| Ok(())).unwrap_err();
        assert!(err_non_list.contains("not a words list"), "{err_non_list}");

        // word_grammar enforcement -> invalid capword refused fail-closed, valid capword accepted.
        let err_wg = product.apply_word_op("subagent_cap.by_family", WordOp::Add, "not-a-capword", "owner", &opts, &|_| Ok(())).unwrap_err();
        assert!(err_wg.contains("malformed"), "{err_wg}");
        let ok_wg = product.apply_word_op("subagent_cap.by_family", WordOp::Add, "seat-a=2", "owner", &opts, &|_| Ok(())).unwrap();
        assert!(ok_wg.new_words.contains(&"seat-a=2".to_string()));

        let _ = fs::remove_dir_all(&d);
    }
}
