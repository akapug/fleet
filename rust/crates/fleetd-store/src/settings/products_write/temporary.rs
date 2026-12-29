
use std::path::Path;

use fleetd_infra::time::UtcTimestamp;

use super::super::timed;
use super::super::val::{self, Value};
use super::{condition_word_values, phrase_at, temporary_phrase, SetOpts, WriteResult, TEMPORARY_WORDS};
use crate::settings::products::Product;

/// The hours a temporary reason that names no time lasts.
const TEMPORARY_HOURS: f64 = 24.0;

/// Key areas, beside every `authority.act=owner` key, whose writes are never ended by a guess.
const NEVER_GUESSED: [&str; 3] = ["judge.", "custody.", "hub_load_guard."];

/// What the answer says of a write that puts back what stood.
pub(super) const PUT_BACK: &str = "  no end: this is the value from before";

/// What the reason of a write with no `--until` asks of it.
pub(super) enum Reason {
    /// End at `iso`; `why` says where that time is from.
    Ends { iso: String, why: String },
    /// A condition with no time: written with no end, and the answer says so.
    Open { phrase: String },
}

impl Product {
    /// None where no end is asked: no words, an end kept elsewhere or named by `--until`, or `--pin`. Err is the
    /// refusal, for a key that is never ended by a guess and for a `programmatic` write (a compare-and-set or one
    /// word through [`Product::apply_word_op`]), which holds no answer a person reads.
    pub(super) fn reason_end(
        &self,
        opts: &SetOpts<'_>,
        canon: &str,
        entry: &Value,
        programmatic: bool,
        now: f64,
    ) -> Result<Option<Reason>, String> {
        if opts.ends_elsewhere || opts.until.is_some_and(|u| !u.trim().is_empty()) {
            return Ok(None);
        }
        let because = without_options(opts.because);
        let phrase_of = |key: &str| {
            self.lookup(key, None)
                .map(|(v, _)| v)
                .as_ref()
                .and_then(val::as_list)
                .and_then(|w| temporary_phrase(&because, w).map(str::to_string))
        };
        let (temporary, phrase, key) = match phrase_of(TEMPORARY_WORDS) {
            Some(phrase) => (true, phrase, TEMPORARY_WORDS),
            None => match temporary_phrase(&because, &condition_word_values()) {
                Some(phrase) => (false, phrase.to_string(), "settings.condition_words"),
                None => return Ok(None),
            },
        };
        let owners = entry
            .get("authority")
            .and_then(|a| a.get("act"))
            .and_then(Value::as_str)
            == Some("owner")
            || NEVER_GUESSED.iter().any(|area| canon.starts_with(area));
        if owners || programmatic {
            return Err(format!(
                "the reason reads as temporary or conditional ({phrase:?}, one of {key}) and {canon} is not ended by a \
                 guess: name the end with --until TIME (30m, 2h, 1d or an ISO UTC instant), or, if the change is meant to \
                 stand or ends by hand, say so in --because without those words"
            ));
        }
        if opts.pin {
            return Ok(None);
        }
        let kind = if temporary {
            "temporary"
        } else {
            "conditional"
        };
        let spanned = || {
            let words = self.lookup(TEMPORARY_WORDS, None).map(|(v, _)| v);
            let words = words.as_ref().and_then(val::as_list).unwrap_or(&[]);
            let span = named_span(&because, words)?;
            timed::parse_until(&format!("{span}s"), now)
                .ok()
                .map(|(_, iso)| iso)
        };
        if let Some(iso) = named_time(&because, now).or_else(spanned) {
            return Ok(Some(Reason::Ends {
                iso,
                why: format!("the reason reads as {kind} ({phrase:?}) and names that time"),
            }));
        }
        if !temporary {
            return Ok(Some(Reason::Open { phrase }));
        }
        let hours = TEMPORARY_HOURS;
        let iso = timed::format_iso((now + hours * 3600.0).floor()).ok_or_else(|| {
            format!("temporary_hours = {hours} is out of range; name the end with --until TIME")
        })?;
        Ok(Some(Reason::Ends {
            iso,
            why: format!("the reason reads as temporary ({phrase:?}) and names no time, so default {hours} h"),
        }))
    }

    /// Whether a write that would be ended by its reason gets no end after all: None where it does. Some(None) where
    /// it changes nothing, or edits words of a list that already has an end. Some(line) where it puts back what stood
    /// (the value beneath, the one before a live dose, or the one before the present override by the ledger), which
    /// the clock must not take away again, or where the ledger did not read; the line is for the answer.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn no_guessed_end(
        &self,
        opts: &SetOpts<'_>,
        canon: &str,
        entry: &Value,
        pairs: &[(String, Value)],
        old: &Value,
        new: &Value,
        now: f64,
    ) -> Option<Option<String>> {
        let doc = Value::Object(pairs.to_vec());
        let live = timed::live_restore(&doc, canon, now);
        match live {
            Some(_) if opts.word_edit.is_some() => return Some(None),
            None if opts.word_edit.is_none()
                && opts.drop_name.is_none()
                && val::py_eq(old, new) =>
            {
                return Some(None)
            }
            _ => {}
        }
        let beneath = self.words_beneath(canon, entry, opts.project, now);
        let dose_prior = live.and_then(|(prior, _)| prior).map(|raw| {
            super::catalog::resolve_words_override(entry, &beneath, &raw).map_or(raw, |(v, _)| v)
        });
        if val::py_eq(new, &beneath) || dose_prior.is_some_and(|prior| val::py_eq(new, &prior)) {
            return Some(Some(PUT_BACK.to_string()));
        }
        if !pairs.iter().any(|(k, _)| k == canon) {
            return None;
        }
        match stood_before(&self.changes_path(), canon, opts.project, old) {
            Ok(before) => before.is_some_and(|b| val::py_eq(new, &b)).then(|| Some(PUT_BACK.to_string())),
            Err(why) => Some(Some(format!(
                "  no end: the ledger did not read ({why}), so this may be the value from before; name an end with --until TIME"
            ))),
        }
    }
}

/// The reason without the options of a command it quotes: in "way back: ... --until DATE" both words are text about another
/// write, neither a condition nor this write's end.
fn without_options(reason: &str) -> String {
    let mut value = false;
    let words = reason.split_whitespace().filter(|word| {
        let bare = word.trim_start_matches(['`', '\'', '"', '(']);
        let option = std::mem::take(&mut value) || bare.starts_with("--");
        value = bare == "--until";
        !option
    });
    words.collect::<Vec<_>>().join(" ")
}

/// The value `key` read right before the newest write that brought it to `standing`, by the ledger at `path`.
fn stood_before(
    path: &Path,
    key: &str,
    project: Option<&str>,
    standing: &Value,
) -> std::io::Result<Option<Value>> {
    let mut read = std::fs::OpenOptions::new();
    read.read(true);
    let file = match fleetd_infra::fs::open_no_follow(path, &mut read, true) {
        Ok(file) if file.metadata()?.is_file() => file,
        Ok(_) => return Err(std::io::Error::other("not a regular file")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let mut before = None;
    for line in fleetd_infra::lines::Lines::new(file, 0).text() {
        let line = line?;
        if !line.contains(key) {
            continue;
        }
        let Ok(row) = val::loads_strict(line.trim()) else {
            continue;
        };
        let field = |k: &str| row.get(k).and_then(Value::as_str);
        let op = field("op").or_else(|| field("action"));
        if field("key") != Some(key)
            || field("project") != project
            || !matches!(op, Some("set" | "revert"))
        {
            continue;
        }
        if let Some([was, new]) = row.get("change").and_then(val::as_list) {
            if val::py_eq(new, standing) && !val::py_eq(was, new) {
                before = Some(was.clone());
            }
        }
    }
    Ok(before)
}

/// The one span `text` names, in seconds: `for N min|h|hours|days` (also `for an hour`), or the number and unit
/// inside a matched `#` phrase of `words` (`# h from`). None where it names none or two different ones.
fn named_span(text: &str, words: &[Value]) -> Option<u64> {
    let chars: Vec<char> = text.to_lowercase().chars().collect();
    let joined = |c: char| c.is_alphanumeric() || c == '_';
    let patterns: Vec<Vec<char>> = ["for #", "for an hour"]
        .into_iter()
        .chain(
            words
                .iter()
                .filter_map(Value::as_str)
                .filter(|w| w.contains('#')),
        )
        .map(|w| w.trim().to_lowercase().chars().collect())
        .collect();
    let mut found = None;
    for start in (0..chars.len()).filter(|&at| at == 0 || !joined(chars[at - 1])) {
        for pat in &patterns {
            let Some(mut end) = phrase_at(&chars, start, pat) else {
                continue;
            };
            // `for #` stops at the number: the unit follows it, with or without a space.
            if pat.ends_with(&['#']) {
                while chars.get(end).is_some_and(|c| c.is_whitespace()) {
                    end += 1;
                }
                while chars.get(end).is_some_and(|c| c.is_alphabetic()) {
                    end += 1;
                }
            }
            if chars.get(end).is_some_and(|&c| joined(c)) {
                continue;
            }
            let matched: String = chars[start..end].iter().collect();
            let Some(span) = span_seconds(&matched) else {
                continue;
            };
            if found.is_some_and(|had| had != span) {
                return None;
            }
            found = Some(span);
        }
    }
    found
}

/// The first number of `matched` with the unit that follows it, in seconds; `an hour` is one.
fn span_seconds(matched: &str) -> Option<u64> {
    if matched.ends_with("an hour") {
        return Some(3600);
    }
    let from = &matched[matched.find(|c: char| c.is_ascii_digit())?..];
    let digits = from
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(from.len());
    let unit: String = from[digits..]
        .trim_start()
        .chars()
        .take_while(|c| c.is_alphabetic())
        .collect();
    let each = match unit.as_str() {
        "min" | "mins" | "minutes" => 60,
        "h" | "hour" | "hours" => 3600,
        "day" | "days" => 86400,
        _ => return None,
    };
    from[..digits].parse::<u64>().ok()?.checked_mul(each)
}

/// A write back to the default under a temporary reason is a revert, which has no end: its answer says why.
pub(super) fn put_back_said(mut result: WriteResult, reason: &Option<Reason>) -> WriteResult {
    if let (WriteResult::Wrote { out, .. }, Some(Reason::Ends { .. })) = (&mut result, reason) {
        out.insert(1.min(out.len()), PUT_BACK.to_string());
    }
    result
}

/// The one future instant `text` names as `YYYY-MM-DD`, with or without an hour. None where it names none, two
/// different ones, or one in another zone by name. A date inside a path, a file name or a longer word is not a
/// time, and a past one is history.
fn named_time(text: &str, now: f64) -> Option<String> {
    let b = text.as_bytes();
    let digits = |at: usize, n: usize| {
        b.get(at..at + n)
            .is_some_and(|d| d.iter().all(u8::is_ascii_digit))
    };
    let is = |at: usize, c: u8| b.get(at) == Some(&c);
    let joined = |c: u8| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b'/');
    let mut found: Option<String> = None;
    for start in 0..b.len() {
        let date = digits(start, 4)
            && is(start + 4, b'-')
            && digits(start + 5, 2)
            && is(start + 7, b'-')
            && digits(start + 8, 2);
        if !date || (start > 0 && joined(b[start - 1])) {
            continue;
        }
        let mut end = start + 10;
        let mut clock = String::from("23:59:59");
        let hour_at = end + 1;
        let t = is(end, b'T') && digits(hour_at, 2);
        let spaced =
            is(end, b' ') && digits(hour_at, 2) && is(hour_at + 2, b':') && digits(hour_at + 3, 2);
        let mut zone = String::from("Z");
        if t || spaced {
            end = hour_at + 2;
            let mut parts = vec![&text[hour_at..end]];
            while parts.len() < 3 && is(end, b':') && digits(end + 1, 2) {
                parts.push(&text[end + 1..end + 3]);
                end += 3;
            }
            parts.resize(3, "00");
            clock = parts.join(":");
            if is(end, b'Z') {
                end += 1;
            } else if (is(end, b'+') || is(end, b'-'))
                && digits(end + 1, 2)
                && is(end + 3, b':')
                && digits(end + 4, 2)
            {
                zone = text[end..end + 6].to_string();
                end += 6;
            } else {
                let next: String = text[end..]
                    .trim_start()
                    .chars()
                    .take_while(char::is_ascii_alphabetic)
                    .collect();
                if matches!(
                    next.as_str(),
                    "PT" | "PDT"
                        | "PST"
                        | "ET"
                        | "EDT"
                        | "EST"
                        | "CET"
                        | "CEST"
                        | "am"
                        | "pm"
                        | "AM"
                        | "PM"
                ) {
                    return None;
                }
            }
        }
        if b.get(end).is_some_and(|&c| joined(c))
            || (is(end, b'.') && b.get(end + 1).is_some_and(u8::is_ascii_alphanumeric))
        {
            continue;
        }
        let Some(at) =
            UtcTimestamp::parse_rfc3339(&format!("{}T{clock}{zone}", &text[start..start + 10]))
        else {
            continue;
        };
        let at = at.as_unix_f64();
        if at <= now {
            continue;
        }
        let iso = timed::format_iso(at)?;
        if found.as_ref().is_some_and(|had| had != &iso) {
            return None;
        }
        found = Some(iso);
    }
    found
}
