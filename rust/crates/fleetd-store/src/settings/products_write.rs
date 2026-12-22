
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

mod lead_handoff;
mod rename;
pub use lead_handoff::{LeadHandoffEntry, LeadHandoffOpts, LeadHandoffReport, KEYS_SETTING as LEAD_HANDOFF_KEYS_SETTING};
pub use rename::{Grant, GrantAnswer, SeatSetting};

enum Expected<'a> {
    ScopedWords(&'a Value),
    RawOverride(&'a Value),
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
    pub scope: Option<&'a Scope>,
    /// Targeted `--drop NAME` for `subagent_cap.by_family`, executed under the file lock.
    pub drop_name: Option<&'a str>,
    /// `--add WORD` / `--drop WORD` on a words key: the list the key reads live, read under the file lock, with these
    /// words added and dropped; the write's `value` is not read.
    pub word_edit: Option<WordEdit<'a>>,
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

/// The words list `canon` writes for `edit`: `standing`, the list it reads live, with `edit.drop` taken out and
/// then `edit.add` appended, each word matched whole. A word to add that the list already holds, or one to drop
/// that it does not hold, refuses by name: a write that changes nothing for a word it names is a mistake to show,
/// never a quiet success.
///
/// A keyed list's override is merged over the list beneath it by word (`fleetd_infra::settings_keyed`), so `keyed`
/// carries that list and the override's own rows: the edit changes those rows only, a dropped word the list beneath
/// still names is taken out by `<word>=`, and a word that list already reads leaves no row of its own.
fn edit_words(canon: &str, standing: &Value, keyed: Option<(&Value, &Value)>, edit: &WordEdit<'_>) -> Result<Value, String> {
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
    for w in &expanded {
        let before = words.len();
        words.retain(|v| v.as_str() != Some(w.as_str()));
        if words.len() == before {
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
    let Some((beneath, raw)) = keyed else {
        return Ok(Value::Array(words));
    };
    let strs = |v: &Value| -> Vec<String> {
        val::as_list(v).unwrap_or_default().iter().filter_map(Value::as_str).map(str::to_owned).collect()
    };
    let name = |w: &str| w.split_once('=').map(|(n, _)| n.trim().to_owned());
    let base = strs(beneath);
    let mut rows = strs(raw);
    for (w, add) in expanded.iter().map(|w| (w, false)).chain(edit.add.iter().map(|w| (w, true))) {
        let n = name(w);
        rows.retain(|r| match &n {
            Some(n) => name(r).as_ref() != Some(n),
            None => r != w,
        });
        let reads = catalog::keyed_merge_words(&base, &rows);
        if add {
            if !reads.contains(w) {
                rows.push(w.clone());
            }
        } else if let Some(n) = n {
            if reads.iter().any(|r| name(r).as_ref() == Some(&n)) {
                rows.push(format!("{n}="));
            }
        } else if reads.contains(w) {
            return Err(format!("{w} is in the list beneath this override, and a keyed list takes out only a <word>=<value> row"));
        }
    }
    Ok(Value::Array(rows.into_iter().map(Value::Str).collect()))
}

/// The catalog key whose phrases mark a write's reason as temporary: such a write without `--until` is refused.
pub const TEMPORARY_WORDS: &str = "settings.temporary_words";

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
    /// Drop a live `--until` dose with the key, never back to the value it replaced: the next layer's value is what was asked.
    pub drop_dose: bool,
    /// As [`SetOpts::refuse_clear`], judged on the file this revert drops from.
    pub refuse_clear: bool,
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
        match product.set_key_inner(BY_FAMILY, requested, &gate.seat, &opts, &admit, Some(Expected::ScopedWords(&val::from_serde(before)))) {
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
        self.set_key_inner(key, value, who, opts, admit, None)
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
        if !opts.ends_elsewhere && opts.until.is_none_or(|u| u.trim().is_empty()) {
            let words = self.lookup(TEMPORARY_WORDS, None).map(|(v, _)| v);
            if let Some(phrase) = words.as_ref().and_then(val::as_list).and_then(|w| temporary_phrase(opts.because, w)) {
                return Err(WriteErr::Refused(format!(
                    "the reason reads as temporary ({phrase:?}, one of {TEMPORARY_WORDS}), so the write names its end: \
                     add --until TIME (30m, 2h, 1d or an ISO UTC instant) and the clock reverts it then; if the change is \
                     meant to stand, say so in --because without those words"
                )));
            }
        }
        if let Some(proj) = opts.project {
            if let Some(why) = products::check_project_name(proj) {
                return Err(WriteErr::Refused(why));
            }
            if !self.cat.is_project_scoped(canon) {
                return Err(WriteErr::Refused(format!("{canon} is host-scoped, not a project setting")));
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
            .or_else(|| catalog::write_error(canon, &new_val, entry))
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
        admit: &dyn Fn(&str) -> Result<(), String>,
        expected: Option<Expected<'_>>,
    ) -> Result<WriteResult, WriteErr> {
        let canon = self.cat.resolve_key(key).ok_or_else(|| WriteErr::UnknownKey(key.to_string()))?;
        let entry = self.cat.entry(canon).ok_or_else(|| WriteErr::UnknownKey(key.to_string()))?;
        if opts.because.trim().is_empty() {
            return Err(WriteErr::Refused("settings writes need --because".to_string()));
        }
        // A reason that reads temporary for a span ("trial", "24 h", "for a day", a meld item) names its end with --until,
        // so the clock ends it. Its words are a setting; an emptied list asks nothing.
        if !opts.ends_elsewhere && opts.until.is_none_or(|u| u.trim().is_empty()) {
            let words = self.lookup(TEMPORARY_WORDS, None).map(|(v, _)| v);
            if let Some(phrase) = words.as_ref().and_then(val::as_list).and_then(|w| temporary_phrase(opts.because, w)) {
                return Err(WriteErr::Refused(format!(
                    "the reason reads as temporary ({phrase:?}, one of {TEMPORARY_WORDS}), so the write names its end: \
                     add --until TIME (30m, 2h, 1d or an ISO UTC instant) and the clock reverts it then; if the change is \
                     meant to stand, say so in --because without those words"
                )));
            }
        }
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
            if opts.scope.is_some() {
                return Err(WriteErr::AdmitDenied(format!(
                    "--add and --drop on {canon} take the settings.set grant; a scoped writer names its own words with \
                     `{} settings set {canon} VALUE --because TEXT`",
                    self.name
                )));
            }
        }
        if let Some(scope) = opts.scope {
            scope
                .preflight(
                    self.name,
                    opts.project,
                    canon,
                    self.cat.is_project_scoped(canon),
                    &value,
                    opts.drop_name,
                )
                .map_err(WriteErr::AdmitDenied)?;
        }
        if opts.project.is_some() && !self.cat.is_project_scoped(canon) {
            return Err(WriteErr::Refused(format!("{canon} is host-scoped, not a project setting")));
        }
        admit(canon).map_err(WriteErr::AdmitDenied)?;

        let at_default = expected.is_none() && self.at_default(canon, entry, &value, opts);
        if at_default && opts.follow_default && !opts.pin {
            return self.follow_default(canon, value, who, opts, admit);
        }

        let (target, guard) = self.lock_override(opts.project, opts.expected_version)?;
        let now = Self::now_secs();
        let until_iso = match opts.until {
            Some(raw) if !raw.trim().is_empty() => Some(timed::parse_until(raw, now).map_err(WriteErr::Refused)?.1),
            _ => None,
        };
        let (old_val, _) = self
            .lookup_at(canon, opts.project, now)
            .unwrap_or_else(|| (Value::Null, "default".to_string()));

        // A keyed list's edit changes the override's own rows, over the list it reads with none (the host's for a project).
        let keyed_base = (opts.word_edit.is_some() && entry.get("keyed") == Some(&Value::Bool(true)))
            .then(|| if opts.project.is_some() { self.lookup_at(canon, None, now).map(|(v, _)| v) } else { self.shipped(canon, entry, now) })
            .flatten();
        let raw_edit = match &keyed_base {
            Some(_) => read_override_pairs(&target)?.into_iter().find(|(k, _)| k == canon).map(|(_, v)| v),
            None => None,
        };
        // Apply targeted `--drop` or `settings.scoped_set` merge against the lock-read `old_val`.
        let default_words = entry
            .get("default")
            .and_then(val::as_list)
            .unwrap_or(&[]);
        let new_val = match (opts.word_edit, opts.drop_name, opts.scope) {
            (Some(edit), _, _) => {
                let none = Value::Array(vec![]);
                let keyed = keyed_base.as_ref().map(|base| (base, raw_edit.as_ref().unwrap_or(&none)));
                edit_words(canon, &old_val, keyed, &edit).map_err(WriteErr::Refused)?
            }
            (None, Some(drop_name), Some(scope)) => scope
                .drop_word_for(self.name, opts.project, canon, drop_name, &old_val, default_words)
                .map_err(WriteErr::AdmitDenied)?,
            (None, Some(drop_name), None) => scoped::drop_word(&old_val, drop_name, default_words),
            (None, None, Some(scope)) => scope
                .merge_write_for(
                    self.name,
                    opts.project,
                    canon,
                    self.cat.is_project_scoped(canon),
                    &old_val,
                    &value,
                )
                .map_err(WriteErr::AdmitDenied)?,
            (None, None, None) => value,
        };

        if let Some(why) = catalog::value_error(canon, &new_val, entry, Some(&self.state_root))
            .or_else(|| catalog::write_error(canon, &new_val, entry))
            .or_else(|| wordgrammar::refusal(canon, Some(entry), &old_val, &new_val))
        {
            return Err(WriteErr::Refused(why));
        }
        // An edit that leaves the list where it reads with no override (a dropped word added back) follows the default,
        // as a whole-list write at that value does.
        if opts.word_edit.is_some() && opts.follow_default && !opts.pin && until_iso.is_none() {
            let whole = SetOpts { word_edit: None, ..opts.clone() };
            let reads = match &keyed_base {
                Some(base) => val::as_list(&new_val).is_some_and(<[Value]>::is_empty).then(|| base.clone()),
                None => self.at_default(canon, entry, &new_val, &whole).then(|| new_val.clone()),
            };
            if let Some(reads) = reads {
                drop(guard);
                return self.follow_default(canon, reads, who, &whole, admit);
            }
        }

        let mut pairs = read_override_pairs(&target)?;
        let already_in_file = pairs.iter().any(|(k, _)| k == canon);
        if let Some(Expected::RawOverride(before)) = expected {
            let raw = pairs.iter().find(|(k, _)| k == canon).map(|(_, v)| v);
            if raw != Some(before) || pairs.iter().any(|(k, v)| k == timed::RECORDS && v.get(canon).is_some()) {
                return Err(WriteErr::Refused(format!("{canon} changed or is timed; nothing written")));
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
        if !opts.pin && until_iso.is_none() && (already_in_file || expected.is_some()) && val::py_eq(&old_val, &new_val) {
            return Ok(WriteResult::Unchanged(format!(
                "{} settings set: {canon} is already {} in {}",
                self.name,
                val::repr_py(&new_val),
                self.where_label(opts.project)
            )));
        }

        // Remove legacy `was` aliases when writing canonical key
        strip_legacy_aliases(&mut pairs, entry);

        // Capture the old raw override for expiry; for readback-tracked dials, `--until` restores
        // the last CREDITED value rather than an uncredited intermediate or stale chained prior.
        let credited_prior = if until_iso.is_some() && opts.project.is_none() {
            self.credited_prior_for_until(canon, entry, &pairs, now)?
        } else {
            None
        };
        let previous_raw = val::map_remove(&mut pairs, canon);
        pairs.push((canon.to_string(), new_val.clone()));
        timed::record_with_prior(
            &mut pairs,
            canon,
            &new_val,
            previous_raw.as_ref(),
            until_iso.as_deref(),
            credited_prior,
        );

        // Step 1: Append intent row to `settings-changes.jsonl` BEFORE atomic rename
        self.record_ledger_row("set", canon, [old_val.clone(), new_val.clone()], (who, opts.because, opts.project), Some(until_iso.as_deref()))?;
        // Step 2: Atomic publish of `settings.json`
        write_override_pairs(&target, pairs)?;

        let version = self.bump_version().map_err(WriteErr::Refused)?;
        let where_s = self.where_label(opts.project);
        let until_tail = until_iso.as_deref().map(|iso| format!(" until {iso}")).unwrap_or_default();
        let mut out = vec![
            format!("{} settings set: {canon} = {} (was {}){until_tail} in {where_s}", self.name, val::repr_py(&new_val), val::repr_py(&old_val)),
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
        if until_iso.is_none() {
            out.extend(self.exemption_note(canon, &old_val, &new_val));
        }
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
                    super::cli::parse_cli_value(kind, trimmed, false)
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
        let timed = opts.until.is_some_and(|u| !u.trim().is_empty());
        if timed || opts.scope.is_some() || opts.drop_name.is_some() || opts.word_edit.is_some() || self.cat.is_cross_read(canon) {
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
        admit: &dyn Fn(&str) -> Result<(), String>,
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
            drop_dose: true,
            refuse_clear: opts.refuse_clear && emptied(&value),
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

    /// The review rule's one-line note when a write to a seat-keyed setting (`*_seats`, `*_seat_words`) brings in an
    /// off-word (`<seat>=off`, fleetd_infra::seat_exemption) that carries no end of its own: not a refusal, the rule
    /// the seat doctor will hold it to.
    fn exemption_note(&self, key: &str, old: &Value, new: &Value) -> Option<String> {
        use fleetd_infra::seat_exemption::{off_word, review_note, seat_keyed, DEFAULT_REVIEW_DAYS, REVIEW_DAYS_KEY};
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
        let days = self.lookup(REVIEW_DAYS_KEY, None).and_then(|(v, _)| val::as_f64(&v)).unwrap_or(DEFAULT_REVIEW_DAYS);
        Some(review_note(key, &fresh, days))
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
        self.revert_keys_inner(keys, all, who, opts, admit)
            .unwrap_or_else(WriteErr::into_result)
    }

    fn revert_keys_inner(
        &self,
        keys: Option<&[String]>,
        all: bool,
        who: &str,
        opts: &RevertOpts<'_>,
        admit: &dyn Fn(&str) -> Result<(), String>,
    ) -> Result<WriteResult, WriteErr> {
        if opts.because.trim().is_empty() {
            return Err(WriteErr::Refused("settings writes need --because".to_string()));
        }
        if let Some(why) = opts.project.and_then(products::check_project_name) {
            return Err(WriteErr::Refused(why));
        }
        let (target, _guard) = self.lock_override(opts.project, opts.expected_version)?;
        let mut pairs = read_override_pairs(&target)?;

        let to_revert: Vec<String> = if all {
            pairs.iter().map(|(k, _)| k.clone()).filter(|k| k != timed::RECORDS).collect()
        } else {
            keys.unwrap_or(&[])
                .iter()
                .map(|raw_k| {
                    if let Some(canon) = self.cat.resolve_key(raw_k) {
                        Ok(canon.to_string())
                    } else if self.cat.retired_why(raw_k).is_some() {
                        Ok(raw_k.clone())
                    } else {
                        Err(WriteErr::UnknownKey(raw_k.clone()))
                    }
                })
                .collect::<Result<_, _>>()?
        };

        for k in &to_revert {
            admit(k).map_err(WriteErr::AdmitDenied)?;
        }

        let now = Self::now_secs();
        let where_s = self.where_label(opts.project);
        let mut removed = Vec::new();
        let mut ended = Vec::new();
        let (mut last_old, mut last_new) = (Value::Null, Value::Null);

        for k in &to_revert {
            if opts.refuse_clear {
                if let Some(why) = pairs.iter().find(|(held, _)| held == k).and_then(|(_, held)| clear_why(k, held)) {
                    return Err(WriteErr::Refused(why));
                }
            }
            let restore = if all || opts.drop_dose { None } else { timed::live_restore(&Value::Object(pairs.clone()), k, now) };
            let removed_val = val::map_remove(&mut pairs, k);
            let old_val = self
                .lookup_at(k, opts.project, now)
                .map(|(v, _)| v)
                .or_else(|| removed_val.clone())
                .unwrap_or(Value::Null);
            // An override still under a key's old name is this key's override: lifting it out is the revert.
            let removed_val = removed_val.or(self.cat.entry(k).and_then(|entry| strip_legacy_aliases(&mut pairs, entry)));
            timed::record(&mut pairs, k, &Value::Null, None, None);
            let (restored, ended_until) = match restore {
                Some((prior, until)) => (prior, Some(until)),
                None => (None, None),
            };
            if let Some(prior) = &restored {
                pairs.push((k.clone(), prior.clone()));
            }
            if removed_val.is_some() {
                let def = self.cat.default_of(k).cloned().unwrap_or(Value::Null);
                let after = restored.clone().unwrap_or(def);
                let mark = ended_until.iter().map(|u| ("ended_until", u.clone())).collect();
                self.ledger_row_marked("revert", k, [old_val.clone(), after.clone()], (who, opts.because, opts.project), None, mark)?;
                last_old = old_val;
                last_new = after;
                if restored.is_some() {
                    ended.push(k.clone());
                }
                removed.push(k.clone());
            }
        }

        if removed.is_empty() {
            let label = if all { "no overrides".to_string() } else { to_revert.join(", ") };
            return Ok(WriteResult::Unchanged(format!("{} settings revert: {label} already at default in {where_s}", self.name)));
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
            } else {
                format!("{} settings revert: removed retired {} from {where_s}", self.name, removed[0])
            };
            vec![headline, format!("  ledger: one intent row in {} beside {where_s}", products::CHANGES)]
        } else {
            vec![
                if ended.is_empty() {
                    format!("{} settings revert: {} keys back to default in {where_s}", self.name, removed.len())
                } else {
                    format!(
                        "{} settings revert: {} keys reverted in {where_s}; {} ended a live --until dose, back to the value it replaced: {}",
                        self.name,
                        removed.len(),
                        ended.len(),
                        ended.join(", ")
                    )
                },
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

fn read_readback_rows(path: &Path, key: &str, own_ledger: bool) -> Result<Vec<ReadbackRow>, WriteErr> {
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
        let overlap_empty = match obj.get("overlap") {
            None | Some(Value::Null) => true,
            Some(Value::Array(items)) => items.is_empty(),
            _ => false,
        };
        let in_force_ok = matches!(
            obj.get("in_force"),
            None | Some(Value::Null) | Some(Value::Bool(true))
        );
        let credited = phase == "after" && overlap_empty && in_force_ok;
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
    replace_atomic(target, pretty.as_bytes(), ReplaceOptions { mode: 0o600 })
        .map_err(|e| WriteErr::Refused(format!("override write failed: {e}")))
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
 "console.refresh_s": 300,
 "land.meter.seat": "lead-2",
 "gcloop.enabled": true,
 "_settings_until": {
  "seats.integrator_seat": {"value": "demo-codex", "until": "2026-11-29T17:00:00Z", "prior": "cred-steward-seat-next", "prior_present": true},
  "console.refresh_s": {"value": 300, "until": 1795000000.0, "prior": null, "prior_present": false},
  "land.meter.seat": {"value": "lead-2", "until": 1900000000.0, "prior": "lead-1", "prior_present": true}
 }
}
"#).unwrap();
        let product = Product::fleet(&global, None, catalog::Catalog::shipped_fleet());
        let read_before = product.lookup_at("seats.integrator_seat", None, NOW).map(|(v, _)| v);

        let would = product.lapse_expired(NOW, false).unwrap();
        let mut keys: Vec<&str> = would.iter().map(|l| l.key.as_str()).collect();
        keys.sort_unstable();
        assert_eq!(keys, ["console.refresh_s", "seats.integrator_seat"]);
        assert!(fs::read_to_string(&file).unwrap().contains("demo-codex"), "a report-only lapse writes nothing");

        let done = product.lapse_expired(NOW, true).unwrap();
        assert_eq!(done.len(), 2);
        let (doc, why) = products::read_file_fresh(&file);
        assert!(why.is_none());
        let doc = doc.unwrap();
        assert_eq!(doc.get("seats.integrator_seat"), Some(&Value::Str("cred-steward-seat-next".into())));
        assert!(doc.get("console.refresh_s").is_none(), "a dose that replaced nothing leaves the file");
        assert_eq!(doc.get("land.meter.seat"), Some(&Value::Str("lead-2".into())), "a live dose stands");
        assert_eq!(doc.get("gcloop.enabled"), Some(&Value::Bool(true)));
        let records = doc.get(timed::RECORDS).unwrap();
        assert!(records.get("land.meter.seat").is_some() && records.get("seats.integrator_seat").is_none()
            && records.get("console.refresh_s").is_none());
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
