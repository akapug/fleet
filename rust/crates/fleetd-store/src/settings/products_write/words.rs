//! One words list rewritten whole by a caller that judges the list it read, through the one settings write: its lock, catalog
//! check, ledger row and version, for `fleet seat window` and `fleet capacity set`.

//! And what keeps one writer of a list from losing another's words.

use super::{edit_words, emptied, val, Expected, Product, SetOpts, Value, WordEdit, WordEditMode, WriteErr, WriteResult};
use super::super::{catalog, swings, timed};
use std::collections::BTreeMap;

/// A word edit of a list that a live `--until` write holds: the list until its end and after it. The end stays as it was.
pub(super) struct UnderEnd {
    /// The raw override until the end, and as it stands after it (None: none, the key follows its default).
    pub live: Value,
    pub after: Option<Value>,
    /// The resolved effective list after the end, for diff-only write checks and display.
    pub after_resolved: Option<Value>,
    /// What the key stood to read after the end before this edit, for diff-only write checks on `after`.
    pub prior: Value,
    pub until: String,
}

impl UnderEnd {
    pub fn said(&self) -> String {
        let after = self
            .after_resolved
            .as_ref()
            .or(self.after.as_ref())
            .map_or("the value with no override".to_owned(), val::repr_py);
        format!("  the list keeps its end, {}; from then it reads {after}", self.until)
    }
}

fn strs(v: &Value) -> Vec<String> {
    val::as_list(v).unwrap_or_default().iter().filter_map(Value::as_str).map(str::to_owned).collect()
}

fn name(word: &str) -> Option<&str> {
    word.split_once('=').map(|(n, _)| n.trim())
}

/// `word` as one shell argument.
fn sh(word: &str) -> String {
    if !word.is_empty() && word.bytes().all(|b| b.is_ascii_alphanumeric() || b"@%+=:,./-_".contains(&b)) {
        return word.to_owned();
    }
    format!("'{}'", word.replace('\'', "'\\''"))
}

/// How often a write that met another settings write is judged again on the list as it then stands.
const TRIES: usize = 5;

/// A caller's judgement of the words standing now: the words to write, or why it refuses.
pub type WordsJudge<'a> = dyn FnMut(&[String]) -> Result<Vec<String>, String> + 'a;

impl Product {
    /// Write `key` as `edit` answers it from the words standing now: true once written, false when `edit` answers them
    /// unchanged. An emptied list follows its shipped default. The caller has admitted the act and says its end itself.
    pub fn rewrite_words(
        &self,
        key: &str,
        who: &str,
        because: &str,
        edit: &mut WordsJudge<'_>,
    ) -> Result<bool, String> {
        for _ in 0..TRIES {
            // The version is read before the list, so a write between the two is a conflict and never an unseen word; the list
            // is compared again under the lock, so a writer that raised no version is seen too.
            let version = self.version()?;
            let standing = self.lookup(key, None).map_or(Value::Null, |(value, _)| value);
            let held: Vec<String> =
                val::as_list(&standing).unwrap_or_default().iter().filter_map(Value::as_str).map(str::to_owned).collect();
            let words = edit(&held)?;
            if words == held {
                return Ok(false);
            }
            let value = match self.cat.default_of(key) {
                Some(default) if words.is_empty() => default.clone(),
                _ => Value::Array(words.into_iter().map(Value::Str).collect()),
            };
            let opts = SetOpts { because, follow_default: true, expected_version: Some(version), ends_elsewhere: true, ..SetOpts::default() };
            let wrote = self.set_key_inner(key, value, who, &opts, super::WriteAdmit { key: &|_| Ok(()), value: None }, Some(Expected::Standing(&standing)));
            match wrote.unwrap_or_else(WriteErr::into_result) {
                WriteResult::Wrote { rc: 0, .. } => return Ok(true),
                WriteResult::Unchanged(_) => return Ok(false),
                WriteResult::Wrote { err, .. } => return Err(err.join("; ")),
                WriteResult::Refused(why) | WriteResult::AdmitDenied(why) => return Err(why),
                WriteResult::UnknownKey(key) => return Err(format!("{key} is not a settings key")),
                WriteResult::VersionConflict => {}
            }
        }
        Err("other settings writes kept coming first; nothing was written, run it again".to_owned())
    }

    /// The list `canon` reads with no override in the file this write changes (the host's for a project).
    pub(super) fn words_beneath(&self, canon: &str, entry: &Value, project: Option<&str>, now: f64) -> Value {
        let reads = if project.is_some() { self.lookup_at(canon, None, now).map(|(v, _)| v) } else { self.shipped(canon, entry, now) };
        reads.unwrap_or(Value::Array(vec![]))
    }

    /// `--add` and `--drop` on a list a live `--until` write holds. With no end of their own the words change now and after
    /// that end; one list holds one end, so another `--until` is refused. None where no such end stands, or the edit changes
    /// neither list: the plain write answers those.
    pub(super) fn edit_under_end(&self, canon: &str, entry: &Value, opts: &SetOpts<'_>, until: Option<&str>, now: f64) -> Result<Option<UnderEnd>, WriteErr> {
        let Some(edit) = opts.word_edit else { return Ok(None) };
        let doc = Value::Object(super::read_override_pairs(&self.target_override_path(opts.project))?);
        let (Some((prior, _)), Some(end)) = (timed::live_restore(&doc, canon, now), timed::view(&doc, canon, now).until) else {
            return Ok(None);
        };
        if let Some(asked) = until {
            let zone = self.owner_zone(opts.project);
            let at = |iso: &str| timed::parse_until(iso, now, &zone).map(|(at, _)| at);
            if at(asked) == at(&end) {
                return Ok(None);
            }
            return Err(WriteErr::Refused(format!(
                "{canon} holds words until {end}, and one list holds one end: --until {asked} would move theirs. Add yours with \
                 --until {end}, or without --until and drop them yourself"
            )));
        }
        let beneath = self.words_beneath(canon, entry, opts.project, now);
        let keyed = entry.get("keyed") == Some(&Value::Bool(true));
        let resolve = |raw: &Value| catalog::resolve_words_override(entry, &beneath, raw).map_or_else(|| raw.clone(), |(v, _)| v);
        // Each word where it changes something: one the list holds already, or does not hold, leaves that list as it is.
        let each = |raw: Option<&Value>| -> Option<Value> {
            let none = Value::Array(vec![]);
            let mut held = raw.cloned();
            let mut changed = false;
            for (add, word) in edit.drop.iter().map(|w| (false, w)).chain(edit.add.iter().map(|w| (true, w))) {
                let one = std::slice::from_ref(word);
                let one = if add { WordEdit { add: one, drop: &[] } } else { WordEdit { add: &[], drop: one } };
                let reads = held.as_ref().map_or_else(|| beneath.clone(), &resolve);
                let mode = if keyed {
                    WordEditMode::Keyed { beneath: &beneath, raw: held.as_ref().unwrap_or(&none) }
                } else if held.as_ref().is_some_and(|r| catalog::delta_parts(r).is_none()) {
                    WordEditMode::Whole
                } else {
                    WordEditMode::Delta { beneath: &beneath, raw: held.as_ref() }
                };
                if let Ok(next) = edit_words(canon, &reads, mode, &one) {
                    held = Some(next);
                    changed = true;
                }
            }
            held.filter(|_| changed)
        };
        let raw = doc.get(canon);
        let (live, after) = (each(raw), each(prior.as_ref()));
        if live.is_none() && after.is_none() {
            return Ok(None);
        }
        let prior_effective = prior.as_ref().map_or_else(|| beneath.clone(), &resolve);
        let after = after.or(prior).filter(|v| {
            !catalog::delta_parts(v).is_some_and(|(a, d)| a.is_empty() && d.is_empty())
        });
        let after_resolved = after.as_ref().map(&resolve);
        let live = live.or_else(|| raw.cloned()).unwrap_or(beneath);
        Ok(Some(UnderEnd { live, after, after_resolved, prior: prior_effective, until: end }))
    }

    /// Refuse a person's whole-list write that would take out words another writer put on `canon`, or their end. The
    /// refusal names the line that changes the writer's own words; `--replace` writes the list whole on purpose. Words the
    /// ledger names no writer for, and a new value for a name the list holds, are not asked about.
    pub(super) fn refuse_lost_words(&self, canon: &str, entry: &Value, value: &Value, who: &str, opts: &SetOpts<'_>, now: f64) -> Result<(), WriteErr> {
        let person = opts.follow_default && opts.refuse_clear && !opts.replace;
        if !person || opts.word_edit.is_some() || opts.drop_name.is_some() || opts.scope.is_some()
            || entry.get("type").and_then(Value::as_str) != Some("words") || val::as_list(value).is_none() || emptied(value)
        {
            return Ok(());
        }
        let Some((old, _)) = self.lookup_at(canon, opts.project, now) else { return Ok(()) };
        let beneath = self.words_beneath(canon, entry, opts.project, now);
        let reads = |raw: &Value| strs(&catalog::resolve_words_override(entry, &beneath, raw).map_or_else(|| raw.clone(), |(v, _)| v));
        let (had, has, said) = (strs(&old), reads(value), strs(value));
        if had == has {
            return Ok(());
        }
        let is_role_traits = canon == fleetd_infra::role_traits::KEY;
        let same_name = |w: &str| name(w).is_some_and(|n| said.iter().any(|v| {
            name(v).is_some_and(|vn| if is_role_traits { vn.eq_ignore_ascii_case(n) } else { vn == n })
        }));
        let mut lost: Vec<&String> = had.iter().filter(|w| !has.contains(w) && !same_name(w)).collect();
        let doc = Value::Object(super::read_override_pairs(&self.target_override_path(opts.project))?);
        let until = opts.until.filter(|u| !u.trim().is_empty());
        let end = timed::view(&doc, canon, now).until;
        let mut endless: Vec<&String> = Vec::new();
        let mut moved_end: Vec<&String> = Vec::new();
        if let Some((prior, _)) = timed::live_restore(&doc, canon, now) {
            let after = prior.as_ref().map_or_else(|| strs(&beneath), &reads);
            let timed_kept = had.iter().filter(|w| has.contains(w) && !after.contains(w));
            match until {
                None => endless.extend(timed_kept),
                Some(asked) if end.as_deref().is_some_and(|e| {
                    let zone = self.owner_zone(opts.project);
                    matches!((timed::parse_until(asked, now, &zone), timed::parse_until(e, now, &zone)), (Ok((a, _)), Ok((b, _))) if a != b)
                }) => moved_end.extend(timed_kept),
                Some(_) => {}
            }
        }
        if lost.is_empty() && endless.is_empty() && moved_end.is_empty() {
            return Ok(());
        }
        let by = self.word_writers(canon, opts.project);
        let others = |w: &&String| by.get(*w).is_some_and(|a| a != who);
        lost.retain(others);
        endless.retain(others);
        moved_end.retain(others);
        if lost.is_empty() && endless.is_empty() && moved_end.is_empty() {
            return Ok(());
        }
        let named = |words: &[&String]| words.iter().map(|w| format!("{w} (set by {})", by.get(*w).map_or("", String::as_str))).collect::<Vec<_>>().join(", ");
        let mut harm = Vec::new();
        if !lost.is_empty() {
            harm.push(format!("take out {}", named(&lost)));
        }
        if !endless.is_empty() {
            harm.push(format!("take the end off {}", named(&endless)));
        }
        if !moved_end.is_empty() {
            harm.push(format!("move the end of {}", named(&moved_end)));
        }
        let fresh: Vec<&String> = has.iter().filter(|w| !had.contains(w)).collect();
        let (flag, words) = if fresh.is_empty() { ("--drop", &lost) } else { ("--add", &fresh) };
        let mut line = String::new();
        if !words.is_empty() {
            line = format!("{} settings set {canon}", self.name);
            line.extend(words.iter().map(|w| format!(" {flag} {}", sh(w))));
            line.push_str(&format!(" --because {}", sh(opts.because)));
            if let Some(until) = until {
                line.push_str(&format!(" --until {}", sh(end.as_deref().unwrap_or(until))));
            }
            line.extend(opts.project.map(|p| format!(" --project {}", sh(p))));
            line = format!(" To change only these words: `{line}`.");
        }
        Err(WriteErr::Refused(format!("this value would {}.{line} To write the whole list on purpose, add --replace", harm.join(" and "))))
    }

    /// Who last put each word on `canon`, by the ledger.
    fn word_writers(&self, canon: &str, project: Option<&str>) -> BTreeMap<String, String> {
        let mut by = BTreeMap::new();
        for row in swings::read_rows(&self.changes_path(), canon) {
            if row.project.as_deref() != project {
                continue;
            }
            let Some(who) = row.who else { continue };
            by.extend(row.words_added.into_iter().map(|w| (w, who.clone())));
        }
        by
    }
}
