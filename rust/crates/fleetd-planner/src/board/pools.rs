use super::board::*;

/// A seat's door as the board prints it: the cap, the family share it binds to, its qualification and width evidence.
pub(super) type Door = (crate::capacity::Cap, Option<Value>, Value, Value);

pub(super) fn door_of(inputs: &Inputs, name: &str) -> Door {
    match inputs.door(name) {
        Ok(door) => {
            let share = inputs.cap_share(name, &door).map(|sh| json!({"source": sh.source, "override": sh.override_by, "binds": sh.binds}));
            (door.cap(), share, door.evidence["qualification"].clone(), door.evidence["width_evidence"].clone())
        }
        Err(raised) => (crate::capacity::Cap { limit: Limit::Unknown, source: raised.text }, None, Value::Null, Value::Null),
    }
}

/// The `(step_from, step_at)` anchor for a follower seat: keep an active step-down hold only while inside one dwell
/// and the last published share is strictly between 0 and `from` (neither wiped by a wall nor risen past `from`).
pub(super) fn step_anchor(had: i64, prev: Option<(i64, f64)>, dwell: f64, now: f64) -> (i64, f64) {
    match prev {
        Some((from, at)) if now - at < dwell && had > 0 && had < from => (from, at),
        _ => (had, now),
    }
}

/// Persist `(step_from, step_at)` onto `seat-facts.json` only when this pass actually cut the seat to a positive share
/// (`0 < cap < from`), clamped to `cap + step` so a budget-bounded drop cannot bounce back up if lanes rise inside the
/// dwell. A wall (`cap == 0`) or a non-cut (`cap >= from`) clears any stale hold.
pub(super) fn persist_step(cap: Option<i64>, anchor: (i64, f64), step: Option<i64>) -> Option<(i64, f64)> {
    let (from, at) = anchor;
    let c = cap.filter(|&c| c > 0 && c < from)?;
    let clamped = step.map_or(from, |s| from.min(c.saturating_add(s)));
    Some((clamped, at))
}

pub(super) fn no_proxy(seat: &crate::capacity::Seat) -> Result<Option<String>, String> {
    let Some(rec) = seat.record.as_ref() else { return Ok(None) };
    let Some(harness) = rec["harness"].as_str().filter(|h| !h.is_empty()) else { return Ok(None) };
    if harness == "claude-proxy" || rec["proxy_dir"].as_str().is_some_and(|d| !d.is_empty()) { return Ok(None); }
    if let Some(dir) = rec["directory"].as_str().filter(|d| !d.is_empty()) {
        let cfg = std::path::Path::new(dir).join("config.yaml");
        match fleetd_infra::fs::open_no_follow(&cfg, std::fs::OpenOptions::new().read(true), true) {
            Ok(file) => match file.metadata() {
                Ok(meta) if meta.is_file() => return Ok(None),
                Ok(_) => return Err(format!("{} is not a regular file", cfg.display())),
                Err(e) => return Err(format!("{} does not read: {e}", cfg.display())),
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("{} does not read: {e}", cfg.display())),
        }
    }
    Ok(Some(format!("seat {} runs harness {harness}: it has no proxy", seat.name)))
}

pub(super) fn family_rows(call: &Verb, inputs: &Inputs, s: &Settings, groups: &Map<String, Value>, rooms: Option<&[crate::pools::Pool]>) -> Vec<Value> {
    use crate::familyboard::{self, SeatFact};
    let fams = inputs.fams();
    let seats: Vec<String> = fams.values().filter(|f| f.state == State::Active).flat_map(|f| f.shares.keys().cloned())
        .collect::<std::collections::BTreeSet<_>>().into_iter().collect();
    let register = inputs.register.as_ref().ok();
    let records: Vec<(String, Option<&Value>)> = seats.iter()
        .map(|seat| (seat.clone(), register.and_then(|r| r.get(seat)).and_then(|x| x.record.as_ref()))).collect();
    let mut last = crate::proxy429::last_answers(call.state_root, s, &records, call.now);
    let mut facts: BTreeMap<String, SeatFact> = groups.values().flat_map(|g| g["seats"].as_array().into_iter().flatten())
        .filter_map(|r| Some((r["seat"].as_str()?.to_owned(), r)))
        .map(|(seat, r)| {
            let fact = SeatFact { project: r["project"].as_str().map(str::to_owned), running: r["running"].as_i64(),
                                  held: r["held_rows"].as_i64(), cap: Some((r["cap"].clone(), r["cap_source"].as_str().map(str::to_owned))),
                                  last: last.remove(&seat), ..SeatFact::default() };
            (seat, fact)
        }).collect();
    for seat in seats {
        facts.entry(seat.clone()).or_insert_with(|| SeatFact { last: last.remove(&seat), ..SeatFact::default() });
    }
    familyboard::rows(&familyboard::Board { inputs, fams: &fams, facts: &facts, rooms, settings: s })
}

pub(super) fn go_usage(root: &std::path::Path, s: &Settings, now: f64, go_slot: Option<&crate::goallowance::FoldSlot>) -> Value {
    let (rec, _why) = crate::golimits::read(root, s, now);
    let months = crate::golimits::monthly_limits(rec.as_ref(), crate::goallowance::PLAN);
    let mut local = None;
    let fold = |slot: &mut Option<(fleetd_infra::ledger_resume::LedgerCursor, crate::goallowance::AllowanceFold)>| {
        crate::goallowance::read_board(root, s, now, &months, slot)
    };
    let (folded, why, census) = match go_slot {
        Some(held) => fold(&mut held.lock().unwrap_or_else(|e| e.into_inner())),
        None => fold(&mut local),
    };
    go_usage_json(folded, why, &census)
}

/// The board's `go_usage` JSON: `[{key: {model: windows}} | null, why, {seat: [with, without]}]`.
pub(crate) fn go_usage_json(folded: Option<crate::goallowance::Folded>, why: Option<String>, census: &crate::goallowance::Census) -> Value {
    let keys = folded.map(|folded| {
        let mut keys = serde_json::Map::new();
        for (key, models) in folded {
            let mut ms = serde_json::Map::new();
            for (model, wins) in models {
                ms.insert(model, crate::goallowance::windows_json(&wins));
            }
            keys.insert(key, Value::Object(ms));
        }
        Value::Object(keys)
    });
    json!([keys, why, census])
}

pub fn cap_provenance(row: &Value) -> String {
    let (q, width, basis) = (&row["qualification"], &row["width_evidence"], row["qualification"]["basis"].as_str());
    let shared = row["cap_share"].as_object().filter(|s| {
        s.get("binds") == Some(&Value::Bool(true)) || !matches!(basis, Some("plan" | "mode" | "measured reading"))
    });
    let floor = if let Some(s) = shared {
        let mut f = s.get("source").and_then(Value::as_str).unwrap_or_default().to_owned();
        if let Some(who) = s.get("override").and_then(Value::as_str).filter(|w| !w.is_empty()) { f.push_str(&format!(" (override={who})")); }
        if s.get("binds") == Some(&Value::Bool(true)) { f.push_str(", which caps the seat's own word"); }
        f
    } else {
        match basis {
            Some("plan") => format!("declared width {} in settings ({}), set {}", n(&q["count"]), py_or(&q["source"], "no source"), py_or(&q["at"], "UNKNOWN")),
            Some("mode") => format!("family mode {} (pool {})", py_or(&q["mode"], "UNKNOWN"), py_or(&q["pool_id"], "UNKNOWN")),
            Some("measured reading") => format!("measured reading ({}), measured {}", py_or(&q["source"], "no source"), py_or(&q["at"], "UNKNOWN")),
            _ => "default (no declaration, no measured reading)".to_owned(),
        }
    };
    let grew = if shared.is_some() {
        "not grown: the family share sets it, not the seat's own refusals".to_owned()
    } else if width["state"] == "measured" {
        format!("grown to {} from this seat's own refusals: {} 429s / {} requests over {}s, measured {}",
            n(&row["subagent_cap"]), n(&width["errors"]), n(&width["calls"]), n(&width["window_s"]), py_or(&width["measured_at"], "UNKNOWN"))
    } else {
        "not grown (no measured refusal reading)".to_owned()
    };
    format!("from {floor}; {grew}")
}

/// The shown pools the board folds into one line (each with why), `capacity.board.fold_unread_s` (0: none): a pool
/// that does not read (no level) and either its newest reading is older than the bound or every seat that draws it
/// is retired, archived or proven gone. THE CLASS: the pools of accounts the owner retired (Morph, Z.ai, OpenCode
/// Go, ocgo-*) printed a pool row and an UNKNOWN mode row each, their stated readings 112 to 504 hours old, eight
/// of the board's fourteen mode lines, drowning the live ones. A homed pool stays a room (its project's UNKNOWN),
/// and a pool that reads is never folded however old.
fn fold_unread<'a>(shown: &[&'a crate::pools::Pool], register: Option<&BTreeMap<String, crate::capacity::Seat>>,
                   gone: &std::collections::BTreeSet<String>, s: &Settings, now: f64) -> Vec<(&'a crate::pools::Pool, String)> {
    let most = 86_400.0_f64;
    shown.iter().copied().filter(|p| !p.homed && (p.remaining_pct.is_none() || !p.quota_known)).filter_map(|p| {
        let age = p.age_s.or_else(|| p.room.get("age_s").and_then(Value::as_f64))
            .or_else(|| p.room.get("read_at").and_then(Value::as_f64).map(|t| now - t));
        if let Some(age) = age.filter(|a| *a > most) {
            return Some((p, format!("unread, newest reading {} old", crate::pools::span(age))));
        }
        let family = family_word(p.provider.as_deref().unwrap_or(&p.family), s);
        let mut seats: Vec<(&str, bool)> = register.into_iter().flat_map(|r| r.values())
            .filter(|x| x.family.as_deref().is_ok_and(|f| family_word(f, s) == family) || x.name == p.family)
            .map(|x| (x.name.as_str(), x.gone.is_some() || gone.contains(&x.name))).collect();
        for d in p.room.get("drawn_by").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str) {
            if !seats.iter().any(|(n, _)| *n == d) {
                let retired = register.and_then(|r| r.get(d)).is_some_and(|x| x.gone.is_some()) || gone.contains(d);
                seats.push((d, retired));
            }
        }
        (!seats.is_empty() && seats.iter().all(|(_, r)| *r)).then(|| {
            let names: Vec<&str> = seats.iter().map(|(n, _)| *n).collect();
            (p, format!("unread, every seat that draws it retired or gone ({})", names.join(", ")))
        })
    }).collect()
}

/// The one line the folded pools print as (none when nothing folds).
fn folded_line(folded: &[(&crate::pools::Pool, String)], modes: usize, _s: &Settings) -> Option<String> {
    if folded.is_empty() {
        return None;
    }
    let most = 86_400.0_f64;
    let said: Vec<String> = folded.iter().map(|(p, why)| format!("{} ({why})", p.name)).collect();
    let modes = if modes == 0 { String::new() } else { format!(", with their {modes} UNKNOWN mode line{}", if modes == 1 { "" } else { "s" }) };
    Some(format!("  retired/stale pools: {} folded{modes} (unread past capacity.board.fold_unread_s {}s or every seat retired; \
--all shows each): {}", folded.len(), most as i64, said.join("; ")))
}

/// What the board keeps of its pools once [`pool_piece`] drew their lines: the pools it shows, the ones it folds (each with
/// why), the UNKNOWN modes that fold with them, and the detail pools that did not read (counted, not shown).
pub(crate) struct PoolPiece<'a> {
    /// The pool lines: each lined pool with the sensors its caller says of it, the antigravity weekly group's OVERSPEND lines,
    /// then the fold's one line.
    pub lines: Vec<String>,
    pub shown: Vec<&'a crate::pools::Pool>,
    pub folded: Vec<(&'a crate::pools::Pool, String)>,
    pub folded_modes: Vec<&'a modes::Mode>,
    pub unread: usize,
}

/// From the room's pools: the shown ones ([`shown`]) fold unless `all` ([`fold_unread`], over the register's retired seats and
/// the census's `gone`), the rest are lined, and the UNKNOWN modes whose every pool folds fold with them; the lines are each
/// lined pool with the sensors `sense` says of it (crate::rooms `pool_lines`, then how many detail pools did not read), the
/// antigravity weekly group's OVERSPEND events, and the fold's one line ([`folded_line`]) naming the folded mode lines.
/// The board hands what it judged at that point: its register, its census's gone, its modes and its sensors, and keeps `shown`,
/// `folded`, `folded_modes` and `unread` for its JSON. `fleet burn` hands the same register and gone, an empty mode set and no
/// sensors (burn `board_pool_lines`): the same pools in the same order, the same fold, its line without the mode clause.
#[allow(clippy::too_many_arguments)]
pub(crate) fn pool_piece<'a>(pools: &'a [crate::pools::Pool], modes: &'a BTreeMap<String, modes::Mode>,
                             register: Option<&BTreeMap<String, crate::capacity::Seat>>, gone: &std::collections::BTreeSet<String>,
                             all: bool, s: &Settings, now: f64,
                             sense: impl Fn(&crate::pools::Pool) -> Vec<(String, String)>) -> PoolPiece<'a> {
    let shown: Vec<&crate::pools::Pool> = pools.iter().filter(|p| shown(p)).collect();
    let folded = if all { Vec::new() } else { fold_unread(&shown, register, gone, s, now) };
    let lined: Vec<&crate::pools::Pool> = shown.iter().copied().filter(|p| !folded.iter().any(|(f, _)| f.name == p.name)).collect();
    let folded_modes: Vec<&modes::Mode> = modes.values().filter(|m| m.mode == "UNKNOWN" && !m.pools.is_empty()
        && m.pools.iter().all(|n| folded.iter().any(|(f, _)| f.name == *n))).collect();
    let unread = pools.len() - shown.len();
    // Keep account-local events, but use the mode's judgement exactly once for the joint week. Neither the pane's 24h burn
    // nor the burst view gets another vote.
    let week = modes.get("antigravity").filter(|m| m.weekly_group.is_some());
    let mut lines = rooms::pool_lines(&lined, unread, s, now, sense);
    if let Some(m) = week {
        lines.extend(m.events.iter().filter(|(kind, _)| kind == "overspend").map(|(_, why)| format!("    OVERSPEND: {why}")));
    }
    lines.extend(folded_line(&folded, folded_modes.len(), s));
    PoolPiece { lines, shown, folded, folded_modes, unread }
}

pub(crate) fn proven_gone_of(program: Option<&LiveReader>, inputs: &Inputs, room: &Room, rostered: impl Iterator<Item = String>,
                             s: &Settings) -> Option<std::collections::BTreeSet<String>> {
    let program = program?;
    let mut asks = reading::roster_asks(inputs, room, s);
    asks.extend(inputs.uncounted());
    if crate::doorb::Mode::Shadow.anywhere(s) || crate::doorb::Mode::On.anywhere(s) {
        asks.extend(rostered);
    }
    let ask_vec: Vec<String> = asks.into_iter().collect();
    (!ask_vec.is_empty()).then(|| reading::proven_gone(program(&ask_vec)))
}

pub(crate) fn shown(p: &crate::pools::Pool) -> bool {
    p.scope.as_deref() == Some(SHARED) || p.state != "UNKNOWN" || p.homed || p.room.get("quota_group").is_some_and(|g| !g.is_null())
}

/// A row's project label: its own `project` field, else `UNPLACED` when it names none.
pub(super) fn project_label(row: &Map<String, Value>) -> &str {
    row.get("project")
        .and_then(Value::as_str)
        .filter(|p| !p.is_empty())
        .unwrap_or(UNPLACED)
}

/// Per-board project-id canonicalizer: maps aliases, retired successors, checkout paths/worktrees, and unique
/// checkout directory basenames to canonical registry project id via `registry.json`, falling back to the raw label
/// when no registry entry claims it. Also caches the seat rename lineage once per pass.
pub(super) struct ProjectResolver<'a> {
    pub(super) root: &'a std::path::Path,
    cache: BTreeMap<String, Option<String>>,
    seat_aliases: Option<Arc<BTreeMap<String, String>>>,
    pub(super) brief_cache: fleetd_tasks::brief::PassCache,
    /// Live lane claims and exact helper assignments across all seats, once per pass.
    carried_rows: Option<std::collections::BTreeSet<String>>,
}

impl<'a> ProjectResolver<'a> {
    pub(super) fn new(root: &'a std::path::Path) -> Self {
        Self { root, cache: BTreeMap::new(), seat_aliases: None, brief_cache: fleetd_tasks::brief::PassCache::default(),
               carried_rows: None }
    }

    /// Whether a live lane claim or a living helper of any seat is on `row`.
    pub(super) fn carried(&mut self, row: &Map<String, Value>, now: f64) -> bool {
        let Some(id) = row.get("id").and_then(Value::as_str) else { return false };
        let id = fleetd_tasks::record::normalize_id(id).unwrap_or_else(|| id.to_owned());
        let root = self.root;
        self.carried_rows.get_or_insert_with(|| {
            let mut rows = crate::width::lane_claims(root, now);
            // The launcher puts the assigned row after `<seat> helper `, not the brief. Match the whole field:
            // a mention of a second row is not an assignment. An unread host adds nothing to the claims book.
            if let Ok(helpers) = fleetd_seats::duty::headless_helpers(root, &root.join("fleetd-front"), None) {
                rows.extend(helpers.into_iter().filter_map(|h| fleetd_tasks::record::normalize_id(&h.row)));
            }
            rows
        }).contains(&id)
    }

    pub(super) fn seat_aliases(&mut self) -> Arc<BTreeMap<String, String>> {
        Arc::clone(self.seat_aliases.get_or_insert_with(|| fleetd_seats::record::current_names(self.root)))
    }

    pub(super) fn resolve(&mut self, label: &str) -> Option<String> {
        if let Some(found) = self.cache.get(label) {
            return found.clone();
        }
        let found = fleetd_tasks::custodyserve::project_key(self.root, Some(label));
        self.cache.insert(label.to_owned(), found.clone());
        found
    }

    pub(super) fn canonical(&mut self, label: &str) -> String {
        self.resolve(label).unwrap_or_else(|| label.to_owned())
    }

    pub(super) fn place(&mut self, seat: &crate::capacity::Seat, memos: &[&reading::Memo]) -> String {
        let memo_proj = memos.iter().find(|m| m.name.eq_ignore_ascii_case(&seat.name)).and_then(|m| m.project.as_deref());
        let worktree = seat.record.as_ref().and_then(|r| r.get("worktree").and_then(Value::as_str)).filter(|w| !w.is_empty());
        if let Some(raw) = memo_proj {
            return self.resolve(raw).or_else(|| worktree.and_then(|w| self.resolve(w))).unwrap_or_else(|| raw.to_owned());
        }
        if let Some(raw) = seat.project.as_deref() {
            return self.resolve(raw).or_else(|| worktree.and_then(|w| self.resolve(w))).unwrap_or_else(|| raw.to_owned());
        }
        worktree.and_then(|w| self.resolve(w)).unwrap_or_else(|| UNPLACED.into())
    }
}

pub(super) fn klass(family: Option<&str>, lanes: Option<u64>, unread: bool, inputs: &Inputs, modes: &BTreeMap<String, modes::Mode>,
         s: &Settings) -> Value {
    if unread {
        return Value::Null;
    }
    let family = family.map(|f| family_word(f, s));
    let budgeted = family.as_ref().is_some_and(|f| inputs.budgets.values().any(|b| family_word(&b.family, s) == *f));
    let pool = if budgeted || family.as_ref().is_some_and(|f| modes.contains_key(f)) { "variable" } else { "fixed 24/7" };
    match lanes {
        Some(n) if n <= 1 => json!("1-lane"),
        None if !budgeted => Value::Null,
        _ => json!(pool),
    }
}
