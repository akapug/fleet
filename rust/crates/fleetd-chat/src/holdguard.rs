//! The review-hold guard on `fleet chat post`/`commit` (gen3 fleetd/chatread/parts/holdguard.py,
//! task/13202), with the verdict-word fix cred-steward-seat-next ordered 11:03am PT 12-06 (row fc1e5535ae45;
//! example-platform-claude's report 9c2caca5d7be): a row whose verdict is a hold — `is="hold"`,
//! `[ACT HOLD]`, or a bare `HOLD` beside a sha — is refused when it names no cure sha and no allowed
//! reason.
//!
//! THE FIX. Gen3 reads the bare HOLD word anywhere in the row's 160-char head, so an [ACT] or [ASK]
//! row that only QUOTES the word — "addressing both your HOLD points", "agreed/HOLD on the exact
//! head" — was refused as if it were a verdict. Here the bare word must LEAD its row: after only the
//! row's lead tokens (@mentions, [tags], a `<...>` wrapper such as `<verdict ...>`) may HOLD stand as
//! the first word. A verdict leads its row; prose quoting one deeper in is a report, not a verdict.
//! `is="hold"` and `[ACT ... HOLD ...]` keep gen3's readings (the marker is specific enough to trust
//! anywhere / inside the tag).
//!
//! THE VERDICT WORDS (12-11). A verdict is HOLD, SPLIT or REFUTE leading the row, after only lead tokens, wrappers and
//! read-mode words (READ-FIRST, READ-AFTER, Exact-tip, MELD OUTCOME:). Gen3 read HOLD alone, and a fix-less SPLIT or
//! REFUTE held a lane for round after round (VERDICTS has the rows). An exact unified diff posted in the row is a
//! cure handed back (MELD-DIFF), as a cure sha is.
//!
//! THE REST IS GEN3'S. A cure sha is named as one (a cure/patch/fix/pushed/AGREE word, then a distinct
//! sha within the same short phrase); a bare second sha is not a cure. An allowed reason is
//! `--hold-why design-fork|owner|large|in-progress` or the row's own words. Each pattern is gen3's
//! regex walked by hand on code points (DECISIONS.md in the plan home: no regex crate), as address.rs does.
//!
//! THE METER. Each refusal lands once on a per-seat counter at `<global dir>/chat-hold-guard.json`
//! under the chat-hold-guard lock, and once as a row on the friction ledger (`<global dir>/.state/
//! friction.jsonl`) under guard `chat-hold`, reason `hold-no-cure`. Gen3 counted a per-FAMILY figure from
//! capboard.seat_family; gen5 binds no such reader here, so the family reads "unknown" — the seat count and
//! total are exact. Counting never fails the refusal.
//!
//! THE ROW IS NOT DECORATION. It is the only reason this guard can be seen at all: `fleet friction`
//! reads the ledger, and its autopilot files a task row for each cause it finds there and bumps it while
//! the refusals continue (friction/autopilot.rs `collect_causes`/`judge_cause`). Gen3 wrote both
//! (`holdguard.counted`); the gen5 port (fe03960d7b) wrote only the meter, so `chat-hold` refusals
//! reached no census (task/13441). The row carries no `kind`: a row with a kind is not a refusal to
//! the census's own classifier (`friction.rs` `category`).

use crate::address::{lead_tokens, py_space, py_word};
use crate::settings::Settings;
use crate::store::ChatStore;
use serde_json::{json, Map, Value};
use std::fs;
use std::os::unix::fs::OpenOptionsExt;
use std::time::{Duration, Instant};

/// The --hold-why words, one per exception the rule names (holdguard.REASONS).
pub const REASONS: [&str; 4] = ["design-fork", "owner", "large", "in-progress"];

const STATE: &str = "chat-hold-guard.json";
const LOCK: &str = "chat-hold-guard.lock";

/// gen3 `holdguard._GUARD` and `_REASON`: the guard and reason the friction row carries. The guard token
/// must read under `friction._token` (`[A-Za-z0-9][A-Za-z0-9._:-]{0,63}`) and the reason must not carry the
/// census's bypass prefix, or the row is not a refusal to its reader (`friction.rs` `category`).
const GUARD: &str = "chat-hold";
const REASON: &str = "hold-no-cure";
const HEAD: usize = 160;

/// The rule's one line and the accepted forms. The cure goes where the reviewer may push (owner 12-11: codex never pushes
/// another seat's lane), so a review/<lane> branch or the reviewer's own lane both carry it.
///
/// Every accepted form is a command the reader RUNS, not a flag list to read: a refusal whose cure is prose is the
/// shape this guard exists to stop, and the census that reads it counts a `why` naming no remedy as one
/// (`friction/autopilot.rs` `names_remedy`).
pub const REFUSAL: &str = "fleet chat: this row's verdict is a HOLD, SPLIT or REFUTE with no cure and no allowed reason — a reviewer \
hands back a PATCH, never a findings list: it fixes its own findings in the same pass. Nothing was sent.\n  \
Accepted: commit the tested cure as a child of the exact tip (push it to review/<lane> or your own lane, never the author's) and \
run: fleet chat post 'MELD AGREE <cure-sha>, author: are these changes good enough?' — or paste the exact tested unified diff \
into this row — or add the flag `--hold-why design-fork|owner|large|in-progress` to your post.";

fn word_char(c: char) -> bool {
    py_word(c)
}

/// ASCII letters/digits only (gen3's `[0-9A-Za-z]` classes, not Unicode).
fn ascii_alnum(c: char) -> bool {
    c.is_ascii_alphanumeric()
}

fn hex_char(c: char) -> bool {
    c.is_ascii_hexdigit()
}

/// The `_SHA` boundary blocker: `[0-9A-Za-z_]`.
fn sha_blocker(c: char) -> bool {
    ascii_alnum(c) || c == '_'
}

/// `ci_at`: `word` matches `t[i..]` case-insensitively (ASCII), whole word given.
fn ci_at(t: &[char], i: usize, word: &str) -> bool {
    let w: Vec<char> = word.chars().collect();
    i + w.len() <= t.len()
        && t[i..i + w.len()].iter().zip(w.iter()).all(|(a, b)| a.eq_ignore_ascii_case(b))
}

/// `exact_at`: `word` matches `t[i..]` byte-for-byte.
fn exact_at(t: &[char], i: usize, word: &str) -> bool {
    let w: Vec<char> = word.chars().collect();
    i + w.len() <= t.len() && t[i..i + w.len()] == w[..]
}

/// A word boundary at `i` before `t[i]` (`\b`: one side word char, the other not).
fn boundary_before(t: &[char], i: usize) -> bool {
    let before = i > 0 && word_char(t[i - 1]);
    let at = i < t.len() && word_char(t[i]);
    before != at
}

fn boundary_after(t: &[char], i: usize) -> bool {
    let before = i > 0 && word_char(t[i - 1]);
    let at = i < t.len() && word_char(t[i]);
    before != at
}

/// `\bis\s*=\s*["']hold["']` (ci) anywhere in `text`: the row's own hold marker.
fn is_hold_marker(text: &str) -> bool {
    let t: Vec<char> = text.chars().collect();
    for i in 0..t.len() {
        if (i != 0 && word_char(t[i - 1])) || !word_char(t[i]) {
            continue;
        }
        if !ci_at(&t, i, "is") {
            continue;
        }
        let mut j = i + 2;
        while j < t.len() && py_space(t[j]) {
            j += 1;
        }
        if t.get(j) != Some(&'=') {
            continue;
        }
        j += 1;
        while j < t.len() && py_space(t[j]) {
            j += 1;
        }
        if !matches!(t.get(j), Some('"') | Some('\'')) {
            continue;
        }
        if ci_at(&t, j + 1, "hold") && matches!(t.get(j + 5), Some('"') | Some('\'')) {
            return true;
        }
    }
    false
}

/// `\[ACT[^\]\n]*\bHOLD\b[^\]\n]*\]` (ci) in `head`: HOLD inside the ACT tag itself.
fn act_hold(head: &str) -> bool {
    let t: Vec<char> = head.chars().collect();
    for i in 0..t.len() {
        if t[i] != '[' {
            continue;
        }
        if !ci_at(&t, i + 1, "ACT") {
            continue;
        }
        let mut j = i + 4;
        let mut found = false;
        while j < t.len() && t[j] != ']' && t[j] != '\n' {
            if !found
                && ci_at(&t, j, "HOLD")
                && (j == 0 || !word_char(t[j - 1]))
                && t.get(j + 4).is_none_or(|&c| !word_char(c))
            {
                found = true;
            }
            j += 1;
        }
        if found && t.get(j) == Some(&']') {
            return true;
        }
    }
    false
}

/// The verdict words a reviewer's row may lead with. Gen3 read HOLD alone; on 12-11 codex seats held four lanes over
/// many rounds with SPLIT and REFUTE rows that carried no cure ("SPLIT on <sha>; do not land on my read", "MELD OUTCOME:
/// SPLIT | TIP: <sha> | ... | NEXT: do not land this tip", "REFUTE <sha>: ... Please hold this tip"), and the guard let each
/// through because the word was not HOLD (owner 12-11 17:02Z: "not letting codex (or anyone) create infinite review rounds
/// by forcing them to provide the fixes themselves"). Upper case only, as gen3 b4903309e4 ruled for HOLD: "split the work"
/// is prose.
pub const VERDICTS: [&str; 4] = ["HOLD", "SPLIT", "REFUTED", "REFUTE"];

/// The read-mode words a verdict may stand behind ("READ-FIRST HOLD <sha>", "Exact-tip SPLIT <sha>", "MELD OUTCOME: SPLIT
/// | TIP: <sha>"). Each is words joined by space, '-' or '_', any case; a trailing ':' is skipped.
const MODES: [&[&str]; 4] = [&["read", "first"], &["read", "after"], &["exact", "tip"], &["meld", "outcome"]];

/// The end of one read-mode phrase at `t[i..]`, past its separators and an optional ':', or None.
fn mode_end(t: &[char], i: usize) -> Option<usize> {
    'modes: for words in MODES {
        let mut j = i;
        for (n, w) in words.iter().enumerate() {
            if n > 0 {
                let from = j;
                while j < t.len() && (py_space(t[j]) || t[j] == '-' || t[j] == '_') {
                    j += 1;
                }
                if j == from {
                    continue 'modes;
                }
            }
            if !ci_at(t, j, w) {
                continue 'modes;
            }
            j += w.chars().count();
        }
        if t.get(j).is_some_and(|&c| word_char(c)) {
            continue;
        }
        if t.get(j) == Some(&':') {
            j += 1;
        }
        while j < t.len() && py_space(t[j]) {
            j += 1;
        }
        return Some(j);
    }
    None
}

/// `text` past the row's lead tokens (@mentions, [tags] such as `[MELD e:N]`) and `<...>` wrappers: the row's own words.
/// A meld row's epoch (`[MELD e:1797009260]`) reads as a sha token, so the verdict's sha and the cure's are read here,
/// never in the tag; a "MELD OUTCOME: SPLIT | TIP: design" names no commit and is no code verdict.
fn past_lead(text: &str) -> &str {
    let mut rest = text;
    loop {
        rest = rest.trim_start_matches(|c: char| py_space(c));
        let lead = lead_tokens(rest);
        rest = &rest[lead.len()..];
        if rest.starts_with('<') {
            if let Some(end) = rest[1..].find('>') {
                rest = &rest[1 + end + 1..];
                continue;
            }
        }
        break;
    }
    rest
}

/// Whether a verdict word (`VERDICTS`) LEADS `head`: only the row's lead tokens (@mentions, [tags]), `<...>` wrappers and
/// read-mode words may stand before it. The quote fix: a verdict mid-sentence is prose.
fn verdict_leads(head: &str) -> bool {
    let t: Vec<char> = past_lead(head).chars().collect();
    let mut at = 0;
    for _ in 0..MODES.len() {
        match mode_end(&t, at) {
            Some(next) => at = next,
            None => break,
        }
    }
    let Some(word) = VERDICTS.iter().find(|w| exact_at(&t, at, w)) else {
        return false;
    };
    let end = at + word.chars().count();
    // \b after the word: the next char must not be a word char ("HOLDING", "SPLITS" are prose).
    if t.get(end).is_some_and(|&c| word_char(c)) {
        return false;
    }
    // (?<!\[) cannot fire: a '['-opened tag was consumed by lead_tokens, and "[HOLD" unterminated
    // leaves rest starting with '[', never with HOLD. (?<!\b[Oo][Nn]\s) cannot fire at position 0.
    // (?!\s*(?i:off)\b): "HOLD off" is a status idiom, not a verdict.
    let mut j = end;
    while j < t.len() && py_space(t[j]) {
        j += 1;
    }
    !(*word == "HOLD" && ci_at(&t, j, "off") && t.get(j + 3).is_none_or(|&c| !word_char(c)))
}

/// Whether `text` posts an exact unified diff (MELD-DIFF: "the exact diff in the pair meld" is a cure handed back, not a
/// findings list): a `--- ` line, then a `+++ ` line, then an `@@` hunk header, each at a line's start.
fn diff_posted(text: &str) -> bool {
    let mut want = ["--- ", "+++ ", "@@"].into_iter();
    let mut next = want.next();
    for line in text.lines() {
        let Some(w) = next else { break };
        if line.starts_with(w) {
            next = want.next();
        }
    }
    next.is_none()
}

/// The distinct sha tokens in `text`, casefolded, in order (`shas`): 7-64 hex chars with at least
/// one ASCII digit, never inside a `word_` token (job_/rcpt_ ids are not shas).
fn shas(text: &str) -> Vec<String> {
    let t: Vec<char> = text.chars().collect();
    let mut out: Vec<String> = Vec::new();
    let mut i = 0;
    while i < t.len() {
        if !hex_char(t[i]) {
            i += 1;
            continue;
        }
        let start = i;
        while i < t.len() && hex_char(t[i]) {
            i += 1;
        }
        let len = i - start;
        if !(7..=64).contains(&len) {
            continue;
        }
        if start > 0 && sha_blocker(t[start - 1]) {
            continue;
        }
        if i < t.len() && sha_blocker(t[i]) {
            continue;
        }
        let tok: String = t[start..i].iter().collect();
        if tok.bytes().any(|b| b.is_ascii_digit()) {
            let folded = tok.to_lowercase();
            if !out.contains(&folded) {
                out.push(folded);
            }
        }
    }
    out
}

/// The `_SHA` token at `t[start..]` when a maximal hex run of 7-64 bounded chars begins there.
fn sha_run_at(t: &[char], start: usize) -> Option<usize> {
    if start >= t.len() || !hex_char(t[start]) {
        return None;
    }
    if start > 0 && sha_blocker(t[start - 1]) {
        return None;
    }
    let mut end = start;
    while end < t.len() && hex_char(t[end]) {
        end += 1;
    }
    let len = end - start;
    if !(7..=64).contains(&len) || (end < t.len() && sha_blocker(t[end])) {
        return None;
    }
    Some(end)
}

/// One `_CURE` word ending at `end`, or None: `cure[ds]?|patch(ed|es)?|fix(ed|es)?|pushed|AGREE[DS]?`
/// (ci) with `\b` both sides. Tries the longest spelling first, as the greedy regex does.
fn cure_word_end(t: &[char], i: usize) -> Option<usize> {
    if i > 0 && word_char(t[i - 1]) {
        return None;
    }
    const LONG: [&str; 8] = ["cured", "cures", "patches", "patched", "fixed", "fixes", "agreed", "agrees"];
    for w in LONG {
        let n = w.chars().count();
        if ci_at(t, i, w) && t.get(i + n).is_none_or(|&c| !word_char(c)) {
            return Some(i + n);
        }
    }
    const SHORT: [&str; 4] = ["cure", "patch", "fix", "pushed"];
    for w in SHORT {
        let n = w.chars().count();
        if ci_at(t, i, w) && t.get(i + n).is_none_or(|&c| !word_char(c)) {
            return Some(i + n);
        }
    }
    if ci_at(t, i, "agree") && t.get(i + 5).is_none_or(|&c| !word_char(c)) {
        return Some(i + 5);
    }
    None
}

/// Whether `text` names a cure sha as one (a cure word before it), distinct from the first sha the
/// row holds (`cure_named`). The gap is "any char but newline, 0 to 40" (gen3's lazy `[^\\n]{0,40}?`):
/// the first sha token within 40 chars, never crossing a newline; the next cure word is read after
/// that sha, as `finditer` resumes.
fn cure_named(text: &str) -> bool {
    let text = past_lead(text);
    let t: Vec<char> = text.chars().collect();
    let held = shas(text).into_iter().next();
    let mut i = 0;
    while i < t.len() {
        let Some(end) = cure_word_end(&t, i) else {
            i += 1;
            continue;
        };
        // First sha token starting within `end..=end+40` chars, no '\n' in the gap.
        let mut sha_end = None;
        let mut s = end;
        let limit = (end + 40).min(t.len());
        while s <= limit && s < t.len() {
            if t[s] == '\n' {
                break;
            }
            if let Some(e) = sha_run_at(&t, s) {
                sha_end = Some((s, e));
                break;
            }
            s += 1;
        }
        match sha_end {
            Some((s, e)) => {
                let tok: String = t[s..e].iter().collect::<String>().to_lowercase();
                if tok.bytes().any(|b| b.is_ascii_digit()) && Some(tok.as_str()) != held.as_deref() {
                    return true;
                }
                i = e;
            }
            None => i = end,
        }
    }
    false
}

/// `design[\s_-]*fork` (ci), no word boundaries in gen3's pattern.
fn design_fork(t: &[char]) -> bool {
    for i in 0..t.len() {
        if !ci_at(t, i, "design") {
            continue;
        }
        let mut j = i + 6;
        while j < t.len() && (py_space(t[j]) || t[j] == '_' || t[j] == '-') {
            j += 1;
        }
        if ci_at(t, j, "fork") {
            return true;
        }
    }
    false
}

/// `owner'?s?[\s-]+(decision|call|ruling|word)` (ci): "owner", an optional apostrophe, an optional
/// "s", one or more space/hyphen chars (never '_'), then the reason word.
fn owner_decision(t: &[char]) -> bool {
    const WHY: [&str; 4] = ["decision", "call", "ruling", "word"];
    for i in 0..t.len() {
        if !ci_at(t, i, "owner") {
            continue;
        }
        let mut j = i + 5;
        if t.get(j) == Some(&'\'') {
            j += 1;
        }
        if ci_at(t, j, "s") && t.get(j + 1).is_some_and(|&c| py_space(c) || c == '-') {
            j += 1;
        }
        let mut k = j;
        while k < t.len() && (py_space(t[k]) || t[k] == '-') {
            k += 1;
        }
        if k == j {
            continue;
        }
        if WHY.iter().any(|w| ci_at(t, k, w)) {
            return true;
        }
    }
    false
}

/// `(?:over|more than|>)\s*15\s*min` or `15\s*\+\s*min` (ci): a cure over 15 minutes.
fn large_enough(t: &[char]) -> bool {
    for i in 0..t.len() {
        let mut j = None;
        if ci_at(t, i, "over") {
            j = Some(i + 4);
        } else if ci_at(t, i, "more than") {
            j = Some(i + 9);
        } else if t[i] == '>' {
            j = Some(i + 1);
        }
        if let Some(mut k) = j {
            while k < t.len() && py_space(t[k]) {
                k += 1;
            }
            if exact_at(t, k, "15") {
                let mut m = k + 2;
                while m < t.len() && py_space(t[m]) {
                    m += 1;
                }
                if ci_at(t, m, "min") {
                    return true;
                }
            }
        }
        // Second alternative, anywhere: `15\s*\+\s*min`.
        if exact_at(t, i, "15") {
            let mut k = i + 2;
            while k < t.len() && py_space(t[k]) {
                k += 1;
            }
            if t.get(k) == Some(&'+') {
                k += 1;
                while k < t.len() && py_space(t[k]) {
                    k += 1;
                }
                if ci_at(t, k, "min") {
                    return true;
                }
            }
        }
    }
    false
}

/// One `\b`-bounded phrase of literal words joined by `[\s_-]+` (ci on the words).
fn progress_phrase(t: &[char], words: &[&str]) -> bool {
    'outer: for i in 0..t.len() {
        if !boundary_before(t, i) || !word_char(t[i]) {
            continue;
        }
        let mut j = i;
        for (n, w) in words.iter().enumerate() {
            if n > 0 {
                if j >= t.len() || !(py_space(t[j]) || t[j] == '_' || t[j] == '-') {
                    continue 'outer;
                }
                while j < t.len() && (py_space(t[j]) || t[j] == '_' || t[j] == '-') {
                    j += 1;
                }
            }
            let len = w.chars().count();
            if !ci_at(t, j, w) {
                continue 'outer;
            }
            j += len;
        }
        if boundary_after(t, j) {
            return true;
        }
    }
    false
}

/// `\bwork[\s_-]+in[\s_-]+progress\b|\bin[\s_-]+progress\b|\bin[\s_-]+flight\b|\brunning[\s_-]+work\b|\bactive[\s_-]+run\b`.
fn in_progress(t: &[char]) -> bool {
    progress_phrase(t, &["work", "in", "progress"])
        || progress_phrase(t, &["in", "progress"])
        || progress_phrase(t, &["in", "flight"])
        || progress_phrase(t, &["running", "work"])
        || progress_phrase(t, &["active", "run"])
}

/// Whether `text` carries a review-hold verdict: is="hold", [ACT HOLD], or HOLD leading its row
/// beside a sha. The HOLD word and the ACT tag are read in the row's head only.
pub fn is_hold(text: &str) -> bool {
    if is_hold_marker(text) {
        return true;
    }
    let head: String = text.chars().take(HEAD).collect();
    if act_hold(&head) {
        return true;
    }
    verdict_leads(&head) && !shas(past_lead(text)).is_empty()
}

/// Whether `text` names one of the rule's allowed hold reasons in its own words.
fn reason_named(text: &str) -> bool {
    let t: Vec<char> = text.chars().collect();
    design_fork(&t) || owner_decision(&t) || large_enough(&t) || in_progress(&t)
}

/// The refusal sentence when `text` is a bare review HOLD, else None. `hold_why` is the
/// --hold-why value (already validated to REASONS by the parser).
pub fn refusal(text: &str, hold_why: Option<&str>) -> Option<&'static str> {
    if !is_hold(text) {
        return None;
    }
    if hold_why.is_some_and(|h| REASONS.contains(&h)) || reason_named(text) || cure_named(text) || diff_posted(text) {
        return None;
    }
    Some(REFUSAL)
}

/// One refusal on the meter: `<global dir>/chat-hold-guard.json` under the chat-hold-guard lock,
/// counting seats and the total (families read "unknown": gen5 binds no seat-family reader here),
/// plus one row on the friction ledger. Never raises — evidence never fails the refusal it reports.
pub fn counted(store: &ChatStore, settings: &Settings, seat: &str) {
    let _ = counted_inner(store, settings, seat);
}

fn counted_inner(store: &ChatStore, settings: &Settings, seat: &str) -> std::io::Result<()> {
    let path = store.global_dir.join(STATE);
    let lock = store.chat_dir.join("state").join("lock").join(LOCK);
    if let Some(parent) = lock.parent() {
        fs::create_dir_all(parent)?;
    }
    let wait = fleetd_infra::time::safe_duration_secs(settings.number("chat.shared_lock_wait_s"));
    let poll = Duration::from_millis(settings.int("chat.lock_poll_ms").max(1) as u64);
    let _guard = fleetd_infra::fs::LockGuard::exclusive_until(&lock, Instant::now() + wait, poll)?;
    let mut doc = match fleetd_infra::fs::read_regular(&path) {
        Ok(raw) => serde_json::from_slice::<Value>(&raw).ok().and_then(|v| v.as_object().cloned()).unwrap_or_default(),
        Err(_) => Map::new(),
    };
    let mut families = doc.remove("families").and_then(|v| v.as_object().cloned()).unwrap_or_default();
    let mut seats = doc.remove("seats").and_then(|v| v.as_object().cloned()).unwrap_or_default();
    let bump = |m: &mut Map<String, Value>, k: &str| {
        let n = m.get(k).and_then(Value::as_u64).unwrap_or(0) + 1;
        m.insert(k.to_string(), json!(n));
    };
    bump(&mut families, "unknown");
    bump(&mut seats, seat);
    let total = doc.get("total").and_then(Value::as_u64).unwrap_or(0) + 1;
    let mut out = Map::new();
    out.insert("families".into(), Value::Object(families));
    out.insert("seats".into(), Value::Object(seats));
    out.insert("total".into(), json!(total));
    out.insert(
        "last".into(),
        json!({"seat": seat, "family": "unknown", "at": crate::readop::now_epoch()}),
    );
    let raw = serde_json::to_vec(&Value::Object(out)).map_err(std::io::Error::other)?;
    fleetd_infra::fs::replace_atomic(&path, &raw, fleetd_infra::fs::ReplaceOptions { mode: 0o600 })
        .map_err(std::io::Error::other)?;
    record_row(store, seat)
}

/// Gen3's `friction.record(_GUARD, _REASON, session=seat, facts={"family": fam}, why=...)`: one row on the
/// friction ledger, one line in one append, 0600 (gen3 `_record`'s `os.write` of one line, and the ledger's
/// own writer in `fleetd-hooks`). The caller holds the chat-hold-guard lock over the pair.
///
/// Gen3's `session` was the seat name here (`session=seat`), and gen3's `_seat(session)` resolved the row's
/// seat from it; the same token answers both columns. The `why` names the remedy in the words the census
/// reads as one (`names_remedy`), so a refusal this guard keeps firing on is raised, not merely counted.
fn record_row(store: &ChatStore, seat: &str) -> std::io::Result<()> {
    let dest = store.global_dir.join(".state").join("friction.jsonl");
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)?;
    }
    let id = fleetd_infra::crypto::random_bytes::<8>()?;
    let row = json!({
        "id": fleetd_infra::crypto::hex_encode(&id),
        "ts": fleetd_infra::time::epoch_ts(crate::readop::now_epoch()),
        "guard": GUARD,
        "seat": seat,
        "session": seat,
        "reason": REASON,
        "facts": {"family": "unknown"},
        "why": WHY,
    });
    let mut file = fleetd_infra::fs::open_no_follow(
        &dest,
        std::fs::OpenOptions::new().append(true).create(true).mode(0o600),
        false,
    )?;
    use std::io::Write as _;
    file.write_all(format!("{}\n", serde_json::to_string(&row).unwrap_or_default()).as_bytes())
        .map_err(std::io::Error::other)?;
    Ok(())
}

/// The row's `why`, gen3's: what was refused and the cure the reader runs.
const WHY: &str = "review HOLD/SPLIT/REFUTE with no cure sha and no allowed reason; cure: commit the tested cure as a child of the exact tip, run: fleet chat post 'MELD AGREE <cure-sha>', or add --hold-why design-fork|owner|large|in-progress";

#[cfg(test)]
mod tests {
    use super::*;

    const TIP: &str = "d09183cf9de8";
    const CURE: &str = "10c1b2968a66";

    fn refused(text: &str) -> bool {
        refusal(text, None).is_some()
    }

    #[test]
    fn gen3s_hold_arms_hold() {
        // tests/fleetd/test_holdguard_post_refusal.py arms, fixture shas.
        assert!(refused(&format!("HOLD {TIP}: findings for the author to cure")));
        assert!(refused("review row is=\"hold\" on the tip above"));
        assert!(refused("[ACT HOLD] the tip needs another pass"));
        assert!(refused(&format!("HOLD {TIP}: on cached main {CURE} the writer stamps the wrong bytes")));
        assert!(refused(&format!("HOLD: {TIP} needs fix")));
        assert!(refused(&format!("@seat-a HOLD {TIP}: findings")));
        assert!(refused(&format!("<verdict re=\"x\">HOLD {TIP}: findings</verdict>")));
        assert!(refused(&format!("[ACT] HOLD {TIP}: findings")));
        assert!(refused(&format!("[ACTION HOLD] {TIP}")));
    }

    #[test]
    fn gen3s_passing_arms_pass() {
        assert!(!refused(&format!("HOLD {TIP} cured -> exact tip {CURE}")));
        assert!(!refused(&format!("HOLD {TIP}: work in progress, not a verdict yet")));
        assert!(!refused(&format!("HOLD {TIP}: the run is in progress")));
        assert!(!refused(&format!("HOLD {TIP}: this is a design fork, not a cure")));
        assert!(!refused(&format!("HOLD {TIP}: the owner decision stands")));
        assert!(!refused(&format!("HOLD {TIP}: the cure runs over 15 min")));
        assert!(!refused("please hold the merge until the scan lands"));
        assert!(!refused(&format!("status: candidate {TIP} is on HOLD while smoke runs")));
        assert!(!refused(&format!("HOLD off promoting {TIP} until trace lands")));
        assert!(!refused(&format!("box-booking: I'll hold card b70-1 for {TIP} until 14:30Z")));
        assert!(!refused(&format!(
            "{}Earlier fleet-codex wrote HOLD {TIP}: findings; this row reports on it.",
            "context. ".repeat(30)
        )));
        assert!(refusal(&format!("HOLD {TIP}: findings"), Some("owner")).is_none());
        assert!(refusal(&format!("HOLD {TIP}: findings"), Some("in-progress")).is_none());
    }

    #[test]
    fn the_quote_fix_arms() {
        // cred-steward-seat-next 11:03am PT 12-06 / GT 9c2caca5d7be: quoting the word or asking for a
        // verdict posts; the reviewer's own hold beside the same sha still refuses.
        for body in [
            format!("[ACT] @alice re {TIP}: addressing both your HOLD points; agreed/HOLD on the exact head?"),
            format!("[ACT] @alice please reply AGREED/HOLD on {TIP}"),
            format!("[ASK] does the HOLD {TIP} verdict stand?"),
            format!("please reply AGREED or HOLD on {TIP}"),
            format!("[FYI] the HOLD {TIP} row from codex was a quote"),
        ] {
            assert!(!refused(&body), "{body:?} refused");
        }
        assert!(refused(&format!("HOLD {TIP}: findings for the author")));
    }

    /// The 12-11 rows that held lanes without a cure, verbatim heads (fleet-codex, example-project-codex), and the forms that pass.
    #[test]
    fn split_refute_and_read_mode_verdicts_need_their_cure() {
        let held = [
            "@cred-steward-seat-next [STANDING] READ-FIRST HOLD 01ce16ff257df9005dcccfa33dd8f896e786cf40. The original wire-size defect is closed in source. Separate correctness blocker: PostToolUse output is evidence. No agreement on this tip.",
            "@cred-steward-seat-next [STANDING] REFUTE 7898a29b246fbe69fdba29a45e79c80a8578da16: workclone.patch:567-578 recursively cleans a destination without proving this invocation owns it. Please hold this tip.",
            "@operator-seat [STANDING] SPLIT on 097e603ce82bfcf646d86dc65f5005ab52961ad1; do not land on my read. (1) Gen3 rollback still counts refunded Gen5 rows as spent tries. [HOLD]",
            "@operator-seat [STANDING] MELD OUTCOME: SPLIT | TIP: 4736a0b0f02439bbd8d806ced030d15f74c390f6 | BAR: no stale attempt | FINDINGS: claim-release=cured-in-patch; mixed-history-delete=inside-bar | NEXT: do not land this tip. [DONE]",
            "@cred-steward-seat-next [STANDING] HOLD 477b0efe081eb76971fe53706c174d51c9c1a8a3 (READ-FIRST). Input selection is improved, but the size check is not on the bytes actually sent. Cure: size with the same encoder as the write.",
            "Exact-tip SPLIT 84fd81a2900b4492a8a6403060a207487ca1f79d: mixed-history fence remains a BLOCK.",
            "READ-AFTER REFUTED 251f1059d849b3818ce52daf20f3a81c7e53d3ab: the waiter retires early.",
        ];
        for body in held {
            assert!(refused(body), "{body:?} posted with no cure");
        }
        assert!(refused(&format!("@bob [MELD e:1797009260] SPLIT {TIP}: findings [DONE]")), "a meld row's verdict on a sha needs its cure");
        let cured = [
            // The cure on a review branch the reviewer may push, named as one.
            format!("SPLIT {TIP}: cure pushed to review/gen5-reviewer-fixes-1211 as {CURE}"),
            format!("@a [STANDING] MELD OUTCOME: SPLIT | TIP: {TIP} | FINDINGS: f1=cured | NEXT: MELD AGREE {CURE}, author: are these changes good enough?"),
            // MELD-DIFF: the exact diff in the row.
            format!("REFUTE {TIP}: the guard trusts ambient selectors.\n```diff\n--- a/guard.go\n+++ b/guard.go\n@@ -1 +1 @@\n-old\n+new\n```"),
            // An allowed reason, in words or as the flag.
            format!("MELD OUTCOME: SPLIT | TIP: {TIP} | NEXT: this is a design fork, both options named"),
            format!("READ-FIRST HOLD {TIP}: the owner decision on namespace fences stands"),
        ];
        for body in &cured {
            assert!(!refused(body), "{body:?} refused although it carries its cure or reason");
        }
        assert!(refusal(&format!("SPLIT {TIP}: findings"), Some("large")).is_none());
        // Prose and the meld's own words stay prose.
        for body in [
            format!("@example-project-codex [STANDING] Taking SPLIT finding (1) myself on the lane now at {TIP}"),
            format!("Clockdag/145: SPLIT {TIP}, on what the member sees"),
            "MELD OUTCOME: SPLIT | BAR: keep main green | FINDINGS: none | TIP: design | NEXT: follow up".to_string(),
            // owed_d9_kinds' close: the epoch in the meld tag is no sha the verdict is on.
            "@bob [MELD e:1797009260] MELD OUTCOME: SPLIT | BAR: keep main green | FINDINGS: none | TIP: design | NEXT: follow up [DONE]".to_string(),
            format!("Split the work on {TIP} into two lanes"),
            format!("SPLITS on {TIP} are rare"),
            format!("[HOLD] status: SPLIT the queue at {TIP}"),
        ] {
            assert!(!refused(&body), "{body:?} refused although no verdict leads it");
        }
        assert!(REFUSAL.contains("PATCH, never a findings list") && REFUSAL.contains("review/<lane>"));
    }

    #[test]
    fn the_scanners_read_gen3s_patterns() {
        assert_eq!(shas("job_abcdef1 and d09183cf9de8 and ABCDEF12"), vec!["d09183cf9de8".to_string(), "abcdef12".to_string()]);
        assert!(shas("job_1234567").is_empty(), "a job_ id is not a sha");
        assert!(shas(&"a".repeat(70)).is_empty(), "a 70-hex run is not a sha");
        assert!(is_hold_marker("x is=\"hold\" y") && is_hold_marker("IS='Hold' z"));
        assert!(!is_hold_marker("this\"s=\"hold\" nope"));
        assert!(act_hold("[ACT re: hold] x") && act_hold("[ACTION HOLD] x"));
        assert!(!act_hold("[ACT] HOLD x"), "HOLD outside the tag is the word path's");
        assert!(verdict_leads("@a [ACT] HOLD x") && verdict_leads("<verdict> HOLD x"));
        assert!(!verdict_leads("[HOLD] release-lag a709f479: x"), "the meld marker is not a verdict");
        assert!(reason_named("a designfork counts") && reason_named("owner's ruling stands"));
        assert!(reason_named("over 15 min") && reason_named("15+ min") && !reason_named("over 150 min"));
        assert!(!in_progress(&"x".chars().collect::<Vec<_>>()));
        assert!(progress_phrase(&"work-in-progress".chars().collect::<Vec<_>>(), &["work", "in", "progress"]));
    }
}
