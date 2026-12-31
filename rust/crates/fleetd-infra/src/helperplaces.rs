//! The places a seat's helpers take, and the kind of work a brief states: the laws the spawn door (fleetd-hooks) and the
//! board (fleetd-planner) both judge by, below both so that neither crate waits for the other.

use serde_json::Value;

/// How many times its width a seat's working and parked helpers may reach together; 1 where a
/// parked one holds a lane. Accepts a keyed words list
/// (`["*=2", "qwen4=1", "fleet-demovc-qwen-2=1"]`: `@seat` > `seat` > `family` > `*` > bare number > default 2) or a legacy scalar.
pub fn parked_x(holds_lane: bool, raw: &Value, seat: Option<&str>, family: Option<&str>, family_word: impl Fn(&str) -> String) -> f64 {
    if holds_lane {
        return 1.0;
    }
    if let Some(n) = raw.as_f64().filter(|n| n.is_finite()) {
        return n.max(1.0);
    }
    let Some(items) = raw.as_array() else {
        return crate::scoped_words::DEFAULT_WAITING_CEILING_X;
    };
    let is = |name: Option<&str>, word: &str| name.is_some_and(|n| !n.is_empty() && n == word);
    let raw_fam = family.filter(|f| !f.is_empty());
    let canon_fam = raw_fam.map(&family_word);
    let mut best: Option<(u8, f64)> = None;
    for word in items.iter().filter_map(Value::as_str).map(str::trim) {
        let (rank, val_str) = match word.split_once('=') {
            Some((name, value)) => {
                let name = name.trim();
                let rank = match name.strip_prefix('@') {
                    Some(n) if is(seat, n) => 5,
                    Some(_) => continue,
                    None if name == "*" => 1,
                    None if is(seat, name) => 4,
                    None if is(raw_fam, name) || canon_fam.as_deref().is_some_and(|cf| family_word(name) == cf) => 3,
                    None => continue,
                };
                (rank, value.trim())
            }
            None => (0, word),
        };
        if best.as_ref().is_some_and(|(held, _)| *held > rank) {
            continue;
        }
        if let Some(v) = crate::scoped_words::waiting_ceiling_x(val_str) {
            best = Some((rank, v));
        }
    }
    best.map_or(crate::scoped_words::DEFAULT_WAITING_CEILING_X, |(_, v)| v)
}

/// The most helpers a seat of `effective` lanes may have alive, parked ones with the working (rules/subagent_cap.ts `over`).
pub fn alive_limit(effective: i64, parked_x: f64) -> i64 {
    effective.max((effective as f64 * parked_x) as i64)
}

/// AVAILABLE: the ceiling less the helpers that work, as the spawn door counts them, and never past the limit on all alive. A
/// parked helper, one that only waits for a machine, fills no lane. None when the ceiling or the count did not read.
pub fn free_of(effective: Option<i64>, running: Option<i64>, parked: Option<i64>, parked_x: f64) -> Option<i64> {
    let (effective, running) = (effective?, running?);
    let working = running - parked.unwrap_or(0);
    Some((effective - working).min(alive_limit(effective, parked_x) - running).max(0))
}

/// The places a seat's helpers take of `effective`, the other side of [`free_of`]: every one that works, and the parked ones
/// only as far as the limit on all alive leaves no place. THE judge of a helper's place for whoever counts places taken.
pub fn taken_of(effective: i64, running: i64, parked: Option<i64>, parked_x: f64) -> i64 {
    let running = running.max(0);
    if parked_x <= 1.0 {
        return running;
    }
    let parked = parked.unwrap_or(0).clamp(0, running);
    let free = free_of(Some(effective), Some(running), Some(parked), parked_x).unwrap_or(0);
    (running - parked).max(effective - free).max(0)
}

fn header_value<'a>(brief: &'a str, label: &str) -> Option<&'a str> {
    let blank = |c: char| c == ' ' || c == '\t';
    // One decoration (backtick or `**`) at either end of a run of text, stripped in either order. Each strip is its
    // own step: chaining `.strip_prefix(..).unwrap_or(s).strip_prefix(..).unwrap_or(s)` would fall back to the ORIGINAL
    // `s`, not the first strip's result, and so strip nothing.
    let strip_deco = |s: &'a str| -> &'a str {
        let s = s.strip_prefix("**").unwrap_or(s);
        let s = s.strip_prefix('`').unwrap_or(s);
        let s = s.strip_suffix("**").unwrap_or(s);
        let s = s.strip_suffix('`').unwrap_or(s);
        s
    };
    brief.split('\n').find_map(|line| {
        let line = line.trim_end_matches('\r').trim_start_matches(blank);
        // `**` bold comes off BEFORE the `- `/`* ` bullet, so `**KIND:** cure` does not lose its first `*` to the bullet.
        let line = strip_deco(line);
        let line = line
            .strip_prefix(['-', '*'])
            .filter(|l| l.starts_with(blank))
            .unwrap_or(line)
            .trim_start_matches(blank);
        let line = strip_deco(line);
        let rest = line.strip_prefix(label)?;
        let rest = strip_deco(rest);
        let rest = rest.trim_start_matches(blank);
        let rest = rest.strip_prefix(':')?;
        Some(strip_deco(rest.trim_start_matches(blank)))
    })
}

/// Whether a line of `brief` begins with `<LABEL>:`, in any of the forms [`header_value`] reads; one inside a line does not.
pub fn states_line(brief: &str, label: &str) -> bool {
    header_value(brief, label).is_some()
}

/// The kind of work a brief states on its own `KIND: <kind>` line, as `seat.helper_kind_models` spells it (`Long build | two
/// days` is `long-build`). The spawn rule reads the same line the same way (rules/fable_spawn.ts `statedKind`); the spawn
/// row guard reads it through this function (fleetd-hooks chains.rs).
pub fn stated_kind(brief: &str) -> Option<String> {
    let value = header_value(brief, "KIND")?;
    // The word ends where a separator ends it: `|`, `,`, `;` and `(`, and a full stop followed by a blank or the line's end,
    // so `KIND: build. CLASS: x` states build; a full stop inside a word (`v1.2`) is no separator.
    let head = value.split(['|', ',', ';', '(']).next().unwrap_or("");
    let word = head
        .match_indices('.')
        .find(|(i, _)| head[i + 1..].is_empty() || head[i + 1..].starts_with([' ', '\t']))
        .map_or(head, |(i, _)| &head[..i])
        .trim();
    let word = word.trim_start_matches(['`', '\'', '"', '*']).trim_end_matches(['`', '\'', '"', '.', '*']);
    let word = word.to_lowercase().split([' ', '\t', '_']).filter(|p| !p.is_empty()).collect::<Vec<_>>().join("-");
    (!word.is_empty()).then(|| word.chars().take(40).collect())
}

/// The command forms helpers were most often refused for, each said as the way that passes: the fleet physics block of an in-agent helper and the first words of a started one both carry it.
pub const HELPER_PASSING_FORMS: &str = "Search with `git grep`, never a recursive find or grep over ~/.fleet or home; never `cd $(...)`; edit in a claimed lane (`fab work claim LANE`), commit with plain `git commit`, never make up a `user.email`.";

pub fn helper_lessons(dir: Option<&std::path::Path>) -> String {
    let rust = dir.and_then(|d| d.ancestors().find(|a| a.join(".git").exists()))
        .is_some_and(|top| top.join("Cargo.toml").is_file() || top.join("rust/Cargo.toml").is_file());
    let mut said = "Grep all callers, tests too, before changing a signature. Red without the cure, then green, by job number.".to_string();
    if rust {
        said.push_str(" Rust: a log not naming your test ran nothing; inline: `cargo test -p CRATE --lib`.");
    }
    said
}

/// The value of a `PART:` that follows its row in one line (`task/N. PART: <word>`); `PART:` anywhere else in a line is prose.
fn part_after_row(brief: &str) -> Option<&str> {
    brief.match_indices("PART:").find_map(|(at, label)| {
        let before = brief[..at].rsplit('\n').next().unwrap_or("").trim_end();
        let word = before.trim_end_matches(['.', ',', ';', '*', '`']).rsplit([' ', '\t']).next().unwrap_or("");
        let row = word.trim_start_matches(['*', '`', '(']).strip_prefix("task/")?;
        let rest = brief[at + label.len()..].split('\n').next().unwrap_or("");
        (!row.is_empty() && row.bytes().all(|b| b.is_ascii_digit())).then(|| rest.trim_start_matches([' ', '\t', '*', '`']))
    })
}

pub fn stated_part(brief: &str) -> Option<String> {
    let value = header_value(brief, "PART").or_else(|| part_after_row(brief))?;
    let head = value.split(['|', ',', ';', '(', ')']).next().unwrap_or("").trim();
    let tok = head.split_whitespace().next().unwrap_or("");
    let tok = tok
        .trim_start_matches(['`', '\'', '"', '*'])
        .trim_end_matches(['`', '\'', '"', '.', ':', ',', ';', '*']);
    if tok.is_empty() || tok.starts_with('<') {
        return None;
    }
    let slug: String = tok
        .to_lowercase()
        .chars()
        .map(|c| if c == '_' || c == '#' { '-' } else { c })
        .collect();
    let slug = slug.trim_matches('-');
    (!slug.is_empty()).then(|| slug.chars().take(40).collect())
}

/// Canonical row-guard take key: `row` for a whole-row helper, or `row#part` when a brief states `PART: <word>`.
pub fn row_take_key(row: &str, part: Option<&str>) -> String {
    match part.map(str::trim).filter(|p| !p.is_empty()) {
        Some(p) => format!("{row}#{p}"),
        None => row.to_owned(),
    }
}

/// Split a row-guard take key (`task/N` or `task/N#part`) into `(base_row, optional_part)`.
pub fn split_row_key(key: &str) -> (&str, Option<&str>) {
    match key.split_once('#') {
        Some((row, part)) if !part.is_empty() => (row, Some(part)),
        _ => (key, None),
    }
}

/// The part of a helper whose brief did not read: no named part passes beside it. [`stated_part`] never gives this word
/// for a brief.
pub const UNREAD_PART: &str = "?";

pub fn row_keys_conflict(held: &str, asked: &str) -> bool {
    let (row_a, part_a) = split_row_key(held);
    let (row_b, part_b) = split_row_key(asked);
    if row_a != row_b {
        return false;
    }
    match (part_a, part_b) {
        (Some(pa), Some(pb)) => pa == pb || pa == UNREAD_PART,
        (None, Some(_)) => false,
        _ => true,
    }
}

/// The one rule, here below both its callers (fleetd-chat `render::helper_short_id`, fleetd-bones `stack_pass::look`),
/// so a seat's two helpers read apart in the parent's page and no second copy drifts (the brief names render.rs:339).
pub fn helper_short_id(seat: &str, helper_id: &str) -> String {
    let trimmed = helper_id.trim();
    let seat_trim = seat.trim();
    let prefix = format!("helper-{}-", seat_trim.to_lowercase());
    let lowered = trimmed.to_lowercase();
    let stripped = if !seat_trim.is_empty() && lowered.starts_with(&prefix) && trimmed.len() > prefix.len() {
        &trimmed[prefix.len()..]
    } else {
        trimmed
    };
    let is_uuid = stripped.len() == 36
        && stripped.as_bytes()[8] == b'-'
        && stripped.as_bytes()[13] == b'-'
        && stripped.as_bytes()[18] == b'-'
        && stripped.as_bytes()[23] == b'-'
        && stripped
            .bytes()
            .enumerate()
            .all(|(i, b)| matches!(i, 8 | 13 | 18 | 23) || b.is_ascii_hexdigit());
    let cap = if is_uuid {
        8
    } else if stripped.len() != trimmed.len() {
        24
    } else {
        12
    };
    let clean: String = crate::text::launder(stripped)
        .chars()
        .filter(|c| !c.is_whitespace() && *c != ':')
        .take(cap)
        .collect();
    if clean.is_empty() { "?".to_owned() } else { clean }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bold_label_and_value_read() {
        assert_eq!(stated_kind("**KIND:** cure"), Some("cure".into()));
        assert_eq!(stated_kind("**KIND:** long-build"), Some("long-build".into()));
        assert_eq!(stated_kind("KIND: **cure**"), Some("cure".into()));
        assert_eq!(stated_kind("**KIND: cure**"), Some("cure".into()));
        assert_eq!(stated_part("**PART:** rules"), Some("rules".into()));
        assert_eq!(stated_part("**PART:** words"), Some("words".into()));
        assert_eq!(stated_part("PART: **rules**"), Some("rules".into()));
        assert_eq!(stated_part("**PART: rules**"), Some("rules".into()));
        // The plain form and a bullet still read, and PART in running text stays prose.
        assert_eq!(stated_kind("KIND: cure"), Some("cure".into()));
        assert_eq!(stated_part("- PART: rules"), Some("rules".into()));
        assert_eq!(stated_part("The PART: rules of this row"), None);
        // A brief that names its part right after its row, in one line.
        assert_eq!(stated_part("KIND: cure. TASK: task/25790. PART: revert-one-step"), Some("revert-one-step".into()));
        assert_eq!(stated_part("work task/25486, PART: health-deadline"), Some("health-deadline".into()));
        assert_eq!(stated_part("its row is task/25281, not 15463; put PART: rails70-leg in the brief."), None);
    }
}
