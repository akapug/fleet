//! The places a seat's helpers take, and the kind of work a brief states: the laws the spawn door (fleetd-hooks) and the
//! board (fleetd-planner) both judge by, below both so that neither crate waits for the other.

use serde_json::Value;

/// How many times its width a seat's working and parked helpers may reach together (`subagent_cap.waiting_ceiling_x`); 1 where a
/// parked one holds a lane (`subagent_cap.waiting_holds_lane`). Accepts the shipped keyed words list
/// (`["*=2", "qwen4=1", "fleet-demohc-qwen-2=1"]`: `@seat` > `seat` > `family` > `*` > bare number > shipped default 2) or a legacy scalar.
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

/// The kind of work a brief states on its own `KIND: <kind>` line, as `seat.helper_kind_models` spells it (`Long build | two
/// days` is `long-build`). The spawn rule reads the same line the same way (rules/fable_spawn.ts `statedKind`); the spawn
/// row guard reads it through this function (fleetd-hooks chains.rs).
pub fn stated_kind(brief: &str) -> Option<String> {
    let blank = |c: char| c == ' ' || c == '\t';
    let value = brief.split('\n').find_map(|line| {
        let line = line.trim_start_matches(blank);
        let line = line.strip_prefix(['-', '*']).filter(|l| l.starts_with(blank)).unwrap_or(line).trim_start_matches(blank);
        let line = line.strip_prefix('`').unwrap_or(line).strip_prefix("KIND")?;
        line.strip_prefix('`').unwrap_or(line).trim_start_matches(blank).strip_prefix(':')
    })?;
    // The word ends where a separator ends it: `|`, `,`, `;` and `(`, and a full stop followed by a blank or the line's end,
    // so `KIND: build. CLASS: x` states build; a full stop inside a word (`v1.2`) is no separator.
    let head = value.split(['|', ',', ';', '(']).next().unwrap_or("");
    let word = head
        .match_indices('.')
        .find(|(i, _)| head[i + 1..].is_empty() || head[i + 1..].starts_with([' ', '\t']))
        .map_or(head, |(i, _)| &head[..i])
        .trim();
    let word = word.trim_start_matches(['`', '\'', '"']).trim_end_matches(['`', '\'', '"', '.']);
    let word = word.to_lowercase().split([' ', '\t', '_']).filter(|p| !p.is_empty()).collect::<Vec<_>>().join("-");
    (!word.is_empty()).then(|| word.chars().take(40).collect())
}
