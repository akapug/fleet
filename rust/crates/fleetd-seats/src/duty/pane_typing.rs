use super::*;

/// [`type_line`] on the seat's own pane host and the wall clock, inside the door's budget: an exact line (a typed first
/// turn), never marked `[from ...]`. `automatic`: it waits for a box somebody sees ([`crate::host::Gated::automatic`]).
pub(super) fn seat_type_line(duty: &SeatsDuty, seat: &str, line: &str, automatic: bool) -> TypeAs {
    let host_name = duty.register().get_map(seat).ok().flatten().and_then(|r| r.get("pane_host").and_then(Value::as_str).map(str::to_owned));
    let host = match resolve_host(duty, host_name.as_deref(), "type") { Ok(h) => h, Err(e) => return TypeAs::Refused(e) };
    let origin = std::time::Instant::now();
    let mut sleep = |s: f64| { if s > 0.0 { std::thread::sleep(fleetd_infra::time::safe_duration_secs(s)); } };
    let mut now = || origin.elapsed().as_secs_f64();
    let mut clock = crate::host::BoxClock { sleep: &mut sleep, now: &mut now };
    type_line(duty, host.as_ref(), seat, line, automatic, None, TYPE_BUDGET_S, &mut clock)
}

impl SeatsDuty {
    /// Tell `seat` once to carry on when Esc cut its turn and nobody wrote to it since ([`crate::handstop::line`]).
    #[cfg(test)]
    pub(crate) fn carry_on_after_esc(&self, seat: &str, record: &Map<String, Value>, now: f64) -> Option<TypeAs> {
        let line = crate::handstop::line(&self.global_dir, record, now, crate::handstop::WAIT_MIN * 60.0)?;
        Some(seat_type_as(self, seat, "seat-health", &line))
    }

    /// Tell `seat` once to carry on when Esc cut its turn and nobody wrote to it since ([`crate::handstop::line_from_cut`]):
    /// the seat-health tick's look, given a stat-cached cut `(at, path)` from `HealthReadCache::handstop_cut_cached`.
    pub(crate) fn carry_on_after_esc_from_cut(&self, seat: &str, record: &Map<String, Value>, at: f64, path: &Path, now: f64) -> Option<TypeAs> {
        if now - at < crate::handstop::WAIT_MIN * 60.0 {
            return None;
        }
        let line = crate::handstop::line_from_cut(&self.global_dir, record, at, path)?;
        Some(seat_type_as(self, seat, "seat-health", &line))
    }

    pub fn free_hung_turn(&self, seat: &str, bound_s: f64) -> Result<bool, String> {
        let record = self.register().get_map(seat).ok().flatten().ok_or("its seat record does not read")?;
        if !matches!(record.get("harness").and_then(Value::as_str), Some("claude-native" | "claude-proxy")) {
            return Err(format!("{seat} runs {}, whose pane has no interrupt key fleet knows", record.get("harness").and_then(Value::as_str).filter(|h| !h.is_empty()).unwrap_or("no named harness")));
        }
        let named = record.get("pane_host").and_then(Value::as_str).map(str::to_owned);
        let host = resolve_host(self, named.as_deref(), "free")?;
        let settle_s = read_setting(&self.global_dir, "seats.presence_settle_s").and_then(|v| v.as_f64()).unwrap_or_else(|| super::settings::shipped_num("seats.presence_settle_s"));
        // The rest door's own wall clock (`lifecycle.rs at_rest_pressed`): the Door borrows these, so each press owns them.
        let begun = std::time::Instant::now();
        let mut sleep = |s: f64| std::thread::sleep(fleetd_infra::time::safe_duration_secs(s.max(0.0)));
        let mut now = || begun.elapsed().as_secs_f64();
        let mut door = crate::atrest::Door {
            label: "seat-events",
            host: Some(host.as_ref()),
            bound: ("rest_quiet_s", bound_s),
            settle_s,
            clock: crate::host::BoxClock { sleep: &mut sleep, now: &mut now },
        };
        crate::atrest::free_hung_turn(self, &record, &mut door)
    }

    pub fn tell_go_on(&self, seat: &str) -> Result<bool, String> {
        use crate::host::{attended, hold_gate, DraftState, Hold, HostError, Settings};
        let register = self.register();
        let record = register.get_map(seat).ok().flatten().ok_or("its seat record does not read")?;
        let named = record.get("pane_host").and_then(Value::as_str).map(str::to_owned);
        let host = resolve_host(self, named.as_deref(), "go-on")?;
        let handle = record.get("handle").and_then(Value::as_str).filter(|h| !h.is_empty()).ok_or("no live pane is its")?;
        let Some(_turn) = crate::host::pane_turn(handle) else { return Ok(false) };
        let holds = DutyHolds { duty: self, register: &register, now: None, asking: None };
        let held = || !matches!(hold_gate(Some(&holds), seat), Hold::Clear);
        if held() { return Ok(false); }
        let hs = DutyHostSettings { global: &self.global_dir, state_root: &self.state_root };
        let settle_s = hs.number("seats.presence_settle_s").unwrap_or_else(|_| super::settings::shipped_num("seats.presence_settle_s"));
        // Unlike an ordinary wake, never probe with a key. `attended` folds blanks and ignores failed
        // reads, so require literal emptiness throughout its window and again after the last hold check.
        let empty = |draft: &crate::host::Draft| matches!(draft, Ok((raw, DraftState::String)) if raw.is_empty());
        let read = || host.draft(handle).unwrap_or_else(|| Err(HostError::unreadable("no draft slot")));
        let mut clear = true;
        let mut sample = || {
            let draft = read();
            clear &= empty(&draft);
            draft
        };
        let mut sleep = |s| std::thread::sleep(fleetd_infra::time::safe_duration_secs(s));
        if settle_s <= 0.0 { let _ = sample(); }
        if attended(&mut sample, settle_s, &mut sleep).is_some() || !clear || held() || !empty(&read()) {
            return Ok(false);
        }
        let line = crate::foldresume::continue_line(&self.global_dir, Some(&record), seat);
        host.send(handle, &line, true).map(|_| true)
            .map_err(|e| format!("the pane host refused the continue line ({e})"))
    }
}

/// The one gated pane typer's facade for `seat`: the hold gate, the presence windows, judged by the record's harness (`fleet seat type` and the queued relaunch).
pub(super) fn seat_gate<'a>(hs: &DutyHostSettings<'_>, host: &'a dyn crate::host::PaneHost, holds: &'a dyn crate::host::Holds, record: &Map<String, Value>) -> crate::host::Gated<'a> {
    use crate::host::Settings;
    crate::host::Gated::new(host, Some(holds), hs.number("seats.presence_settle_s").unwrap_or_else(|_| super::settings::shipped_num("seats.presence_settle_s")))
        .with_harness(record.get("harness").and_then(Value::as_str))
}

/// Which harness the sensor's keys may go to, by name: Claude Code's No to Claude Code, a row's keys to a vendor CLI.
pub fn may_answer(harness: &str, no: bool) -> Result<(), String> {
    use crate::recipe::{CLAUDE_NATIVE, CLAUDE_PROXY, VENDOR_CLI};
    let may = if no { [CLAUDE_NATIVE, CLAUDE_PROXY] } else { [VENDOR_CLI, "agy"] };
    if may.contains(&harness) { return Ok(()); }
    Err(format!("its harness `{harness}` is not {}", if no { "Claude Code" } else { "a vendor CLI" }))
}

/// The seat-health pane sensor's answer to a `seats.blocking_prompts` row that carries KEYS: a RUNNING vendor-cli/agy seat whose pane shows the question gets the bytes through the same gated facade `fleet seat type`/`fleet seat key` use — hold, presence and the empty composer all gate it.
pub fn seat_prompt_answer(duty: &SeatsDuty, seat: &str, prompt: &crate::cliprompt::Prompt) -> Result<String, String> {
    if prompt.answer.is_none() { return Err("the row carries no answer".to_owned()); }
    let record = duty.register().get_map(seat).map_err(|e| format!("the register did not read: {e}"))?
        .ok_or_else(|| format!("unknown seat '{seat}'"))?;
    let harness = record.get("harness").and_then(Value::as_str).unwrap_or("");
    // Claude Code's No (crate::cliprompt `dismiss_row`) is the one answer a Claude seat gets; a row's keys are a vendor CLI's.
    let no = *prompt == crate::cliprompt::dismiss_row();
    may_answer(harness, no)?;
    if !no {
        match duty.programs_now(&[seat.to_owned()]).remove(seat) {
            Some(Ok(word)) if word == crate::state::RUNNING => {}
            Some(Ok(word)) => return Err(format!("its program reads {word}, not running")),
            _ => return Err("its program did not read running".to_owned()),
        }
    }
    let Some(handle) = record.get("handle").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
        return Err(format!("{seat} has no live pane to answer in"));
    };
    let host_name = record.get("pane_host").and_then(Value::as_str).map(str::to_owned);
    let host = resolve_host(duty, host_name.as_deref(), "prompt answer")?;
    let hs = DutyHostSettings { global: &duty.global_dir, state_root: &duty.state_root };
    let register = duty.register();
    let holds = DutyHolds { duty, register: &register, now: None, asking: None };
    let gated = seat_gate(&hs, host.as_ref(), &holds, &record);
    let mut sleep = |s: f64| { if s > 0.0 { std::thread::sleep(fleetd_infra::time::safe_duration_secs(s)); } };
    let step_s = duty.timings.pane_busy_s.unwrap_or(crate::gather::PANE_BUSY_DEFAULT_S);
    match gated.answer_into(seat, handle, prompt, step_s, &mut sleep) {
        crate::host::Typed::Sent => Ok(format!("its answer `{}` was typed", prompt.spelled)),
        crate::host::Typed::Held { why, .. } => Err(format!("it is held ({why})")),
        crate::host::Typed::Refused(why) | crate::host::Typed::Present(why) => Err(why),
    }
}

const TYPE_USAGE: &str = "usage: fleet seat type <seat> --text LINE\n  Types one line into <seat>'s pane as `[from <you>] LINE` and submits it.";
pub const TYPE_BUDGET_S: f64 = 100.0;
pub const HOLDS_TEXT: &str = "its input box holds text";

pub fn caller_seat(name: &str) -> &str { name.strip_suffix(".keeper").unwrap_or(name) }
pub fn controls(text: &str) -> Option<String> { text.chars().find(|&c| !matches!(c, '\t' | '\n' | '\r') && c.is_control()).map(|c| format!("U+{:04X}", c as u32)) }

pub fn type_line_for(sender: &str, text: &str) -> Result<Option<String>, String> {
    if let Some(bad) = controls(text) { return Err(format!("the text holds a control character ({bad}); a typed line is text only, and `fleet seat key <seat> <name>` sends a named key")); }
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let own = format!("[from {sender}]");
    let body = flat.strip_prefix(&own).map(str::trim).unwrap_or(flat.as_str());
    Ok((!body.is_empty()).then(|| format!("[from {sender}] {body}")))
}

pub fn holds_text_fallback(host: &dyn crate::host::PaneHost, handle: &str) -> String {
    let base = "; wait for the composer to clear and retry `fleet seat type`";
    host.queued_send_hint(handle).map_or_else(|| base.to_owned(), |q| format!("{base}, or queue it behind the draft with `{q}`"))
}

pub(super) fn pane_freeze_hold(global: &Path, _settings: &Map<String, Value>, seat: &str, record: &Map<String, Value>, now: f64) -> Option<String> {
    if record.get("frozen").is_some_and(|v| !v.is_null() && v != &json!(false)) {
        return Some("a freeze record stands on this seat".into());
    }
    let loadout = crate::facts::Loadout::new(global);
    let (frozen, why) = crate::facts::frozen(&loadout, seat, now);
    (frozen != crate::Fact::Bool(false)).then(|| why.unwrap_or_else(|| "its freeze state is unknown".into()))
}

/// The pane lines the typed-line wall gate reads: the wall region's window and the wrap under it fit well inside.
const PANE_WALL_HOLD_LINES: usize = 60;

pub(super) struct DutyHolds<'a> {
    pub(super) duty: &'a SeatsDuty,
    pub(super) register: &'a Register,
    /// Explicit clock for callers running on a tick clock (`DutyWaker`); None reads `UtcTimestamp::now()`.
    pub(super) now: Option<f64>,
    /// The start of the one derived rest this line goes through: the wall door's own ([`crate::walldoor::Waker::ask`]) or the
    /// pace's ([`seat_type_past_rest`]). Every other rest and hold still refuses it.
    pub(super) asking: Option<f64>,
}
impl DutyHolds<'_> {
    pub(super) fn pane_wall_hold(&self, seat: &str, record: &Map<String, Value>, now: f64) -> Option<(String, String)> {
        if record.get("harness").and_then(Value::as_str) != Some(crate::recipe::VENDOR_CLI) {
            return None;
        }
        let settings = DutyRecipeSettings { global: &self.duty.global_dir };
        if !matches!(crate::recipe::wall_regex(record, &settings), Ok(Some(_))) {
            return None;
        }
        if let Some(wall) = self.duty.own_wall(seat, record, &settings, now) {
            return crate::health::own_wall_holds(&wall);
        }
        let tail = self.duty.pane_tail(record, PANE_WALL_HOLD_LINES, now, false).0?;
        let told = self.duty.walls.lock().ok().and_then(|w| w.notified.get(seat).cloned());
        let meter = |window: &str| self.duty.meter_reset(seat, record, window, now);
        crate::health::wall_holds_typing(record, &settings, &tail, now, Some(&meter), told.as_deref())
    }
}

/// Identity of a node drain's own maintenance rest (`node`, `gen`, `rest_at`) so the drain's
/// `stop_at_turn_end` can type `/exit` through the maintenance rest it just wrote while still
/// refusing any other hold (freeze, desired-down, wall park, owner rest, or another drain's rest).
#[derive(Clone, Copy)]
pub(super) struct DrainRest<'a> {
    pub(super) node: &'a str,
    pub(super) gen: &'a str,
    pub(super) rest_at: Option<f64>,
}

pub(super) struct DrainHolds<'a> {
    pub(super) inner: DutyHolds<'a>,
    pub(super) drain_rest: DrainRest<'a>,
}

impl crate::host::Holds for DrainHolds<'_> {
    fn hold_episode(&self, seat: &str) -> Result<(Option<String>, Option<String>), crate::host::HostError> {
        self.inner.hold_episode_with(seat, Some(&self.drain_rest))
    }
}

impl crate::host::Holds for DutyHolds<'_> {
    fn hold_episode(&self, seat: &str) -> Result<(Option<String>, Option<String>), crate::host::HostError> {
        self.hold_episode_with(seat, None)
    }
}

impl DutyHolds<'_> {
    fn hold_episode_with(&self, seat: &str, drain_rest: Option<&DrainRest<'_>>) -> Result<(Option<String>, Option<String>), crate::host::HostError> {
        use crate::host::HostError;
        let held = |why: String, token: String| Ok((Some(why), Some(token)));
        let record = self.register.get_map(seat).map_err(|e| HostError::unreadable(e.to_string()))?
            .ok_or_else(|| HostError::unreadable("the seat record disappeared"))?;
        let now = self.now.unwrap_or_else(|| UtcTimestamp::now().map(|t| t.as_unix_f64()).unwrap_or(0.0));
        // The one freeze read: an empty or non-string seats.freeze_dir is UNKNOWN (held),
        // never the default directory, so a freeze recorded elsewhere cannot read as no freeze.
        let settings = read_settings_map(&self.duty.global_dir).map_err(HostError::unreadable)?;
        if let Some(why) = pane_freeze_hold(&self.duty.global_dir, &settings, seat, &record, now) {
            return held(why, "frozen".into());
        }
        if record.get("desired_down").is_some_and(|v| !v.is_null()) {
            return held("desired-down holds this seat".into(), "desired-down".into());
        }
        // The rest is read through the one wall reader (`crate::walldoor::wall_state`); freeze stays
        // `pane_freeze_hold` above, the stricter read the wake path takes too.
        use crate::walldoor::{wall_state, Hold, Records, WallState};
        let own_drain = |r: &crate::wake::rest::RestRecord| drain_rest.is_some_and(|d| {
            Some(r.at) == d.rest_at && crate::nodedrain::maintenance_of(r).is_some_and(|(n, g)| n == d.node && g == d.gen)
        });
        let own_ask = |r: &crate::wake::rest::RestRecord| self.asking == Some(r.at) && r.role.as_deref() == Some(crate::walldoor::ROLE);
        let passed = |r: &crate::wake::rest::RestRecord| own_drain(r) || own_ask(r);
        let records = Records { freeze_dir: None, passes: Some(&passed), ..Records::global(&self.duty.global_dir) };
        match wall_state(&records, seat, now).map_err(HostError::unreadable)? {
            WallState::Open { hold: Hold::Rest(r), .. } => return held(crate::wake::rest::phrase_named(&r, &crate::wake::rest::owner_names(&self.duty.global_dir)), "rest".into()),
            WallState::Open { hold: Hold::Freeze(_), .. } | WallState::Due { .. } | WallState::Closed => {}
        }
        if let Some((why, token)) = self.pane_wall_hold(seat, &record, now) {
            return held(why, token);
        }
        Ok((None, None))
    }
}

pub fn seat_type_on(duty: &SeatsDuty, host: &dyn crate::host::PaneHost, call: &Call<'_>, rest: &[String], budget_s: f64, clock: &mut crate::host::BoxClock<'_>) -> CliAnswer {
    if asks_help(rest) { return CliAnswer::refuse(2, TYPE_USAGE.into()); }
    let (mut words, mut text, mut i) = (Vec::new(), None::<&str>, 0);
    while i < rest.len() {
        match rest[i].as_str() {
            "--text" => { let Some(v) = rest.get(i + 1) else { return CliAnswer::refuse(2, TYPE_USAGE.into()); }; text = Some(v.as_str()); i += 2; }
            o if o.starts_with("--") => return CliAnswer::refuse(2, TYPE_USAGE.into()),
            o => { words.push(o); i += 1; }
        }
    }
    if words.len() != 1 { return CliAnswer::refuse(2, TYPE_USAGE.into()); }
    let (seat, sender) = (words[0], caller_seat(call.caller_text("name").unwrap_or("")));
    if sender.is_empty() { return CliAnswer::refuse(1, "fleet seat type: this caller has no seat name, so the line cannot say who it is from".into()); }
    match type_as(duty, host, seat, sender, text.unwrap_or(""), budget_s, clock) {
        TypeAs::Sent(said) => CliAnswer::out(0, vec![said]),
        TypeAs::Usage => CliAnswer::refuse(2, TYPE_USAGE.into()),
        TypeAs::Held(why) => CliAnswer::refuse(1, format!("fleet seat type: {seat} is held, so nothing was typed: {why}")),
        TypeAs::Refused(why) => CliAnswer::refuse(1, format!("fleet seat type: {why}")),
    }
}

/// THE ONE TYPER BEHIND `fleet seat type`: the line marked `[from <sender>]`, the hold gate, the empty-box proof and
/// the presence check (a person's text in the box, and nothing is typed), inside `budget_s`. The CLI door and the
/// beacon pass both send through it, so a pass never types by another path.
pub fn type_as(duty: &SeatsDuty, host: &dyn crate::host::PaneHost, seat: &str, sender: &str, text: &str, budget_s: f64, clock: &mut crate::host::BoxClock<'_>) -> TypeAs {
    type_marked(duty, host, seat, sender, text, false, None, budget_s, clock)
}

/// [`type_as`] for a line one of fleet's own passes types: it waits at a page fleet does not know ([`crate::host::Gated::automatic`]).
fn type_automatic(duty: &SeatsDuty, host: &dyn crate::host::PaneHost, seat: &str, sender: &str, text: &str, budget_s: f64, clock: &mut crate::host::BoxClock<'_>) -> TypeAs {
    type_marked(duty, host, seat, sender, text, true, None, budget_s, clock)
}

#[allow(clippy::too_many_arguments)]
fn type_marked(duty: &SeatsDuty, host: &dyn crate::host::PaneHost, seat: &str, sender: &str, text: &str, automatic: bool, asking: Option<f64>, budget_s: f64, clock: &mut crate::host::BoxClock<'_>) -> TypeAs {
    let line = match type_line_for(sender, text) {
        Ok(Some(l)) => l, Ok(None) => return TypeAs::Usage, Err(w) => return TypeAs::Refused(w),
    };
    match type_line(duty, host, seat, &line, automatic, asking, budget_s, clock) {
        TypeAs::Sent(handle) => TypeAs::Sent(format!("typed one line into {seat}'s pane {handle} as [from {sender}]")),
        other => other,
    }
}

/// The gated typer itself, for an exact line (the marked `fleet seat type` line, or a fold switch's `/resume`): the hold
/// gate, the empty-box proof and the presence check, inside `budget_s`. `Sent` carries the pane typed into. `asking`: the one rest
/// the line goes through ([`DutyHolds::asking`]).
#[allow(clippy::too_many_arguments)]
pub(super) fn type_line(duty: &SeatsDuty, host: &dyn crate::host::PaneHost, seat: &str, line: &str, automatic: bool, asking: Option<f64>, budget_s: f64, clock: &mut crate::host::BoxClock<'_>) -> TypeAs {
    let began = (clock.now)();
    let mut ready = |now: f64| if now - began <= budget_s { Ok(()) } else { Err(format!("past its own {}s deadline, so nothing was typed", budget_s as i64)) };
    type_gated(duty, host, seat, automatic, asking, &mut |gated, handle| gated.type_into_bounded(seat, handle, line, clock, Some(&mut ready)))
}

/// `seat`'s record, its pane and its gate, handed to `send`; the gate's answer in the door's words.
fn type_gated(duty: &SeatsDuty, host: &dyn crate::host::PaneHost, seat: &str, automatic: bool, asking: Option<f64>, send: &mut dyn FnMut(&crate::host::Gated<'_>, &str) -> crate::host::Typed) -> TypeAs {
    let register = duty.register();
    let record = match register.get_map(seat) {
        Ok(Some(r)) => r, Ok(None) => return TypeAs::Refused(format!("unknown seat '{seat}': `fleet seat list` names the seats")), Err(e) => return TypeAs::Refused(format!("the register did not read: {e}")),
    };
    let Some(handle) = record.get("handle").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
        return TypeAs::Refused(format!("{seat} has no live pane to type into (none is bound)"));
    };
    let hs = DutyHostSettings { global: &duty.global_dir, state_root: &duty.state_root };
    let holds = DutyHolds { duty, register: &register, now: None, asking };
    let gated = seat_gate(&hs, host, &holds, &record).automatic(automatic).lifting(left_words(duty, &hs, seat, &record));
    match send(&gated, handle) {
        crate::host::Typed::Sent => {
            went_in(duty, seat, &record);
            TypeAs::Sent(handle.to_owned())
        }
        crate::host::Typed::Held { why, .. } => TypeAs::Held(why),
        crate::host::Typed::Present(why) => TypeAs::Refused(format!("nothing was sent to {seat}: a person is present in its pane ({why}); ask again once the box is empty")),
        crate::host::Typed::Refused(err) => {
            let extra = if err.contains(HOLDS_TEXT) { holds_text_fallback(host, handle) } else { String::new() };
            TypeAs::Refused(format!("nothing was sent to {seat}: {err}{extra}"))
        }
    }
}

/// A line is in: a seat just moved has heard from us.
fn went_in(duty: &SeatsDuty, seat: &str, record: &Map<String, Value>) {
    if record.get(super::seatset::MOVED_AT).is_some_and(|m| m.get("typed_at").is_none()) {
        super::seatset::note_move_typed(duty, seat, record::now_epoch());
    }
}

/// The marked line of `sender`, brought by the wait Fleet's own hook holds for `seat` ([`WaitDoor`]): nothing is typed, so no
/// person's words stand in its way. None, and the line is typed: there is no such wait or it did not show the line, or a hold
/// stands, which the typed road says in its own words.
fn by_inbox(duty: &SeatsDuty, seat: &str, sender: &str, text: &str, asking: Option<f64>) -> Option<TypeAs> {
    let (door, line) = (duty.wait_door.get()?, type_line_for(sender, text).ok()??);
    let register = duty.register();
    let record = register.get_map(seat).ok()??;
    let holds = DutyHolds { duty, register: &register, now: None, asking };
    if crate::host::hold_gate(Some(&holds), seat) != crate::host::Hold::Clear { return None; }
    match door(seat, &line) {
        Handed::Shown => {
            went_in(duty, seat, &record);
            let sent = TypeAs::Sent(format!("handed one line to {seat}'s inbox wait as [from {sender}]"));
            note_page(duty, seat, &sent, record::now_epoch());
            Some(sent)
        }
        Handed::Behind(why) => Some(TypeAs::Held(why)),
        Handed::NoWait => None,
    }
}

/// How words a person left in `seat`'s input line and forgot are lifted for a line ([`crate::host::leftwords`]). Words that could not
/// be put back go into its project's room and its log: they are the only copy of something a person wrote.
fn left_words<'a>(duty: &'a SeatsDuty, hs: &DutyHostSettings<'_>, seat: &'a str, record: &'a Map<String, Value>) -> crate::host::leftwords::Lift<'a> {
    use crate::host::Settings;
    let minutes = hs.number("seats.left_words_min").unwrap_or_else(|_| super::settings::shipped_num("seats.left_words_min"));
    let tell = move |words: &str| {
        let said = format!("Fleet took words somebody left in {seat}'s input line out of it, to let a message in, and could not put them back. They were not sent. They are: {words}");
        let room = record.get("project").and_then(Value::as_str).map(str::trim).filter(|room| !room.is_empty());
        let (Some(post), Some(room)) = (&duty.room_post, room) else { return false };
        if let Err(why) = post(room, &said, &format!("left-words/{seat}/{}", record::now_epoch())) {
            eprintln!("fleet: words out of {seat}'s input line wait in {}: the room did not take them ({why})", duty.state_root.join(LEFT_WORDS).display());
            return false;
        }
        crate::wake::relaunch::append_log(&duty.state_root.join("seats"), seat, &said);
        true
    };
    crate::host::leftwords::Lift { after_s: minutes * 60.0, keep: duty.state_root.join(LEFT_WORDS).join(seat), tell: Box::new(tell) }
}

/// The folder under the state root that keeps them while they are out of the box.
const LEFT_WORDS: &str = "left-words";

/// How long fleet's own lines wait for an agent's first turn to go in before them.
const FIRST_TURN_BEFORE_WAKES_S: u64 = 300;

/// THE ONE DOOR OF FLEET'S OWN LINES, the call a resident pass makes. An agent with an inbox gets the line through
/// it ([`by_inbox`]); into the window of any other it is typed, as `type_as` on the seat's own pane host and the
/// wall clock, with the door's own budget. THE FIRST TURN GOES BEFORE EVERY WAKE: it says who the agent is and how
/// it answers. An agent woken before it put its question to a window nobody watches and stood there.
pub fn seat_type_as(duty: &SeatsDuty, seat: &str, sender: &str, text: &str) -> TypeAs {
    if duty.watches().first_turn_owed(seat, std::time::Duration::from_secs(FIRST_TURN_BEFORE_WAKES_S)) {
        return TypeAs::Held(format!("{seat}'s first turn is not typed yet, and it goes first"));
    }
    by_inbox(duty, seat, sender, text, None).unwrap_or_else(|| seat_type_first(duty, seat, sender, text))
}

/// Whether a line with anybody's words in it reaches the agent of `seat` as a message whatever stands in it
/// ([`crate::host::PaneHost::pastes`]). What does not read is no.
pub fn seat_pastes(duty: &SeatsDuty, seat: &str) -> bool {
    let Some(record) = duty.register().get_map(seat).ok().flatten() else { return false };
    let Some(handle) = record.get("handle").and_then(Value::as_str) else { return false };
    resolve_host(duty, record.get("pane_host").and_then(Value::as_str), "type").is_ok_and(|host| host.pastes(handle).unwrap_or(false))
}

/// The typed road of [`seat_type_as`], and the boot watch's own: its line is that first turn.
pub fn seat_type_first(duty: &SeatsDuty, seat: &str, sender: &str, text: &str) -> TypeAs {
    seat_type_by(duty, seat, sender, text, &type_automatic)
}

/// [`seat_type_as`] through the rest `sender` itself wrote for the seat at `rest_at`: the pace's rest leaves its seat open for the
/// asks put to it. Every other hold (another rest, a wall, a freeze, desired-down) stands as at that door.
pub fn seat_type_past_rest(duty: &SeatsDuty, seat: &str, sender: &str, text: &str, rest_at: f64) -> TypeAs {
    let own = matches!(crate::wake::read::rest_record(&duty.global_dir, seat), crate::wake::Reader::Read(r) if r.at == rest_at && r.by == sender);
    let asking = own.then_some(rest_at);
    by_inbox(duty, seat, sender, text, asking).unwrap_or_else(|| seat_type_by(duty, seat, sender, text, &|duty, host, seat, sender, text, budget_s, clock| type_marked(duty, host, seat, sender, text, true, asking, budget_s, clock)))
}

/// A page fleet does not know that keeps fleet's own lines waiting in one seat's pane.
struct Standing { since: f64, last: f64, why: String }

/// The pages now standing, by fleet and seat. Every pass that types runs in the one resident, which a restart starts anew:
/// the clock of a standing page then runs once more.
fn standing() -> std::sync::MutexGuard<'static, std::collections::BTreeMap<(PathBuf, String), Standing>> {
    static PAGES: std::sync::Mutex<std::collections::BTreeMap<(PathBuf, String), Standing>> = std::sync::Mutex::new(std::collections::BTreeMap::new());
    PAGES.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Note what an automatic line met in `seat`'s pane at `now`: a page starts or goes on standing, any other answer ends it.
fn note_page(duty: &SeatsDuty, seat: &str, answer: &TypeAs, now: f64) {
    let key = (duty.global_dir.clone(), seat.to_owned());
    match answer {
        TypeAs::Held(why) if why.contains(crate::host::UNKNOWN_PAGE) => {
            let mut pages = standing();
            let page = pages.entry(key).or_insert_with(|| Standing { since: now, last: now, why: why.clone() });
            if page.why != *why || now - page.last > PAGE_UNSEEN_S { *page = Standing { since: now, last: now, why: why.clone() }; }
            page.last = now;
        }
        _ => { standing().remove(&key); }
    }
}

/// The rows of a page a lead is shown.
const PAGE_ROWS: usize = 16;
/// A page no line has met for this long is news no more: nobody looked since, and a later one begins anew.
const PAGE_UNSEEN_S: f64 = 1200.0;
/// The passes that type run some seconds early or late.
const PASS_SLACK_S: f64 = 30.0;

impl SeatsDuty {
    /// Each page that has kept fleet's own lines waiting `after_s` or longer, as (seat, since, what the lead is told of it): the
    /// first and the newest try both met it.
    pub fn standing_pages(&self, now: f64, after_s: f64) -> Vec<(String, f64, String)> {
        let due: Vec<(String, f64, String)> = {
            let mut pages = standing();
            pages.retain(|(global, _), page| *global != self.global_dir || now - page.last <= PAGE_UNSEEN_S);
            pages.iter().filter(|((global, _), page)| *global == self.global_dir && page.last - page.since + PASS_SLACK_S >= after_s)
                .map(|((_, seat), page)| (seat.clone(), page.since, page.why.clone())).collect()
        };
        if due.is_empty() { return due; }
        // An agent that is over has no page to answer. A program that did not read is not one that ended: it stays.
        let programs = self.programs_now(&due.iter().map(|(seat, ..)| seat.clone()).collect::<Vec<_>>());
        let over = |seat: &str| {
            matches!(programs.get(seat), Some(Ok(word)) if word != crate::state::RUNNING)
                || matches!(crate::record::archive_live(&self.global_dir, seat), Ok((Some(_), _)))
                || matches!(crate::wake::read::rest_record(&self.global_dir, seat), crate::wake::Reader::Read(r)
                    if !crate::wake::rest::over(&r, now) && r.rest.contains_key(crate::wake::rest::CLOSED))
        };
        due.into_iter().filter_map(|(seat, since, why)| {
            if over(&seat) {
                standing().remove(&(self.global_dir.clone(), seat));
                return None;
            }
            let record = self.register().get_map(&seat).ok().flatten().unwrap_or_default();
            if crate::wake::rest::sleeping_expert(&record, now).is_some() { return None; }
            let host = resolve_host(self, record.get("pane_host").and_then(Value::as_str), "type");
            let handle = record.get("handle").and_then(Value::as_str).unwrap_or("");
            let screen = match host.and_then(|host| host.tail(handle, self.pane_tail_lines()).map_err(|e| e.to_string())) {
                Ok(tail) => {
                    let rows: Vec<&str> = tail.lines().map(str::trim_end).filter(|row| !row.is_empty()).collect();
                    rows[rows.len().saturating_sub(PAGE_ROWS)..].join("\n")
                }
                Err(e) => format!("(its screen did not read: {e})"),
            };
            let said = format!("{why}. Fleet's own lines wait and go in by themselves once the input box is back. Answer the page: `fleet seat key {seat} up|down|enter`, `fleet seat type {seat} --text LINE`, or in the pane (`fleet seat where {seat}`). Its screen now:\n{screen}");
            Some((seat, since, said))
        }).collect()
    }
}

/// The typer [`seat_type_by`] runs: [`type_automatic`], or [`type_marked`] through one named rest.
type Typer<'t> = dyn Fn(&SeatsDuty, &dyn crate::host::PaneHost, &str, &str, &str, f64, &mut crate::host::BoxClock<'_>) -> TypeAs + 't;

fn seat_type_by(duty: &SeatsDuty, seat: &str, sender: &str, text: &str, typer: &Typer<'_>) -> TypeAs {
    let once = || {
        let host_name = duty.register().get_map(seat).ok().flatten().and_then(|r| r.get("pane_host").and_then(Value::as_str).map(str::to_owned));
        let host = match resolve_host(duty, host_name.as_deref(), "type") { Ok(h) => h, Err(e) => return TypeAs::Refused(e) };
        let origin = std::time::Instant::now();
        let mut sleep = |s: f64| { if s > 0.0 { std::thread::sleep(fleetd_infra::time::safe_duration_secs(s)); } };
        let mut now = || origin.elapsed().as_secs_f64();
        let mut clock = crate::host::BoxClock { sleep: &mut sleep, now: &mut now };
        typer(duty, host.as_ref(), seat, sender, text, TYPE_BUDGET_S, &mut clock)
    };
    let first = once();
    note_page(duty, seat, &first, crate::record::now_epoch());
    // A STALE HANDLE IS REBOUND ONCE, THEN TYPED ONCE MORE. The rebind is `fleet seat rebind <seat> --apply`'s own
    // path; only a rebind that moved the record to another pane is typed again, so a refusal the rebind cannot cure is
    // answered as it was.
    let TypeAs::Refused(why) = &first else { return first };
    if !why.contains("terminal_handle_stale") { return first; }
    let Ok(panes) = duty.read_panes() else { return first };
    let seat_handle = || {
        duty.register()
            .get_map(seat)
            .ok()
            .flatten()
            .and_then(|r| r.get("handle").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned))
    };
    let before_handle = seat_handle();
    use crate::wake::rebind::RebindOutcome as R;
    match duty.rebind_seat(seat, &duty.walk_census(), &panes, &duty.proc_root, true, || {}) {
        R::Rebound(line) | R::Adopted(line)
            if seat_handle().is_some_and(|after| before_handle.as_deref().is_some_and(|before| after.as_str() != before)) =>
        {
            match once() {
                TypeAs::Sent(said) => TypeAs::Sent(format!("{said} (after {line}: its recorded pane was stale)")),
                other => other,
            }
        }
        R::Rebound(line) | R::Adopted(line) | R::Current(line) | R::Withheld(line) | R::Refused(line) => {
            TypeAs::Refused(format!("{why}; a rebind did not move it ({line})"))
        }
    }
}

pub(super) fn seat_type(duty: &SeatsDuty, call: &Call<'_>, rest: &[String]) -> CliAnswer {
    if asks_help(rest) { return CliAnswer::refuse(2, TYPE_USAGE.into()); }
    let host_name = rest.first().filter(|s| !s.starts_with('-')).and_then(|s| duty.register().get_map(s).ok().flatten()).and_then(|r| r.get("pane_host").and_then(Value::as_str).map(str::to_owned));
    let host = match resolve_host(duty, host_name.as_deref(), "type") { Ok(h) => h, Err(e) => return CliAnswer::refuse(1, e) };
    let origin = std::time::Instant::now();
    let mut sleep = |s: f64| { if s > 0.0 { std::thread::sleep(fleetd_infra::time::safe_duration_secs(s)); } };
    let mut now = || origin.elapsed().as_secs_f64();
    let mut clock = crate::host::BoxClock { sleep: &mut sleep, now: &mut now };
    seat_type_on(duty, host.as_ref(), call, rest, TYPE_BUDGET_S, &mut clock)
}

// A post-switch limit dialog is answered by an Enter on option 1 and then one resume line (autoswitch's `dialogs`,
// fleetd-planner). Between the look that decided to answer and the keystroke, the pane can change hands (a relaunch
// reuses the handle, a /clear or /resume replaces the conversation, a person moves the dialog cursor or types into the
// box, a freeze or a wall park lands). [`SeatsDuty::pane_sight`] is the one observation and [`SeatsDuty::type_if`] the
// one write that re-proves it.
//
// Its --retry-request is bound to "the prompt payload and exact terminal process incarnation", which fences a
// REISSUE, not a first send, and --wait-submit only observes after the write. So the last read (the screen for an
// Enter; for a line, the composer read inside the host's own conditional send) and the keys are two CLI calls:
// each Orca CLI call measured 203-250 ms (list) and 209-224 ms (read --screen), of which ~150 ms is CLI start
// alone (send --help 147-168 ms). The read-to-write window is therefore about one CLI call, ~0.2-0.3 s, in which a
// change to the screen, the box or the process is not seen. The identity reads (census, hook word) sit before the
// pane list, composer and screen reads, so their window is that plus those reads (~0.5-0.8 s). tmux's conditional
// send closes the process half of it on tmux's own queue (an if-shell guard on the pane's generation); Orca's does
// not.

/// Who held a seat's pane at one observation: the pane handle, the conversation its harness filed, and the generation of
/// that conversation in that process. The generation is the harness process's birth (pid, /proc starttime) and the
/// time its own SessionStart hook filed the session (`harness-sessions/<pid>.json` `at`), so a relaunch into the same
/// handle (new process) and a /clear or /resume inside one process (a new hook word, even under a reused session name)
/// both change it. A compaction re-files the hook word too: it reads as a new generation, which refuses, never types.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PaneBinding {
    pub pane: String,
    pub session: String,
    pub generation: String,
}

/// One observation of a seat's pane: its screen, bracketed by two identity reads. `binding` is None (with `why`) when
/// either read failed or the two differ, so a screen is never credited to an owner that did not hold it throughout.
#[derive(Clone, Debug)]
pub struct PaneSight {
    pub screen: String,
    pub binding: Option<PaneBinding>,
    pub why: Option<String>,
}

/// What a fenced write types: the Enter key alone (a dialog's selected option), one line with its Enter into an empty
/// composer, or one key of a menu's answer.
#[derive(Clone, Copy, Debug)]
pub enum FenceWrite<'a> {
    Enter,
    Line(&'a str),
    /// One key into the CLI's own question, where the host refuses every other write (`seats.blocking_prompts`): the
    /// caller's `expect` names the very page and the row its cursor is on. `attempt` names the step of the answer, so a
    /// step is claimed once whichever key it was.
    Answer(AnswerKey),
}

/// A menu's answer, key by key: its cursor one row up or down, or Enter on the row it is on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AnswerKey { Up, Down, Enter }

/// A fenced write's answer. `Refused`: nothing was typed (a later pass may ask again; a refusal naming [`FENCE_SPENT`]
/// never will). `Unknown`: the host was asked and did not confirm; the keys may have gone, so this attempt is spent and
/// is never typed again. Every answer that asked the host carries the measured [`FenceWindow`].
#[derive(Clone, Debug, PartialEq)]
pub enum Fenced {
    Sent(FenceWindow),
    Refused(String),
    Unknown(String, FenceWindow),
}

/// The words every refusal of an already-attempted write carries: that write is spent for this binding and attempt.
pub const FENCE_SPENT: &str = "it is never typed twice";

/// The words a refusal carries when a person is attending the pane (the presence gate): nothing typed, nothing claimed.
pub const FENCE_PRESENT: &str = "a person is attending its pane";

/// The read-to-write window one real send measured, in epoch seconds: when the last owner read (census and hook word)
/// returned, when the last screen read returned, and when the host's send returned.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FenceWindow {
    pub owner_read: f64,
    pub screen_read: f64,
    pub send_return: f64,
}

impl FenceWindow {
    /// One log phrase: the three stamps and the two spans the window is judged by.
    pub fn say(&self) -> String {
        let ms = |from: f64| ((self.send_return - from) * 1000.0).round() as i64;
        format!("window: owner read {:.3}, screen read {:.3}, send returned {:.3} (screen to send {} ms, owner to send {} ms)",
            self.owner_read, self.screen_read, self.send_return, ms(self.screen_read), ms(self.owner_read))
    }
}

/// The folder under the state root that keeps one claim per fenced write (`<state>/pane-fence/<digest>.json`).
pub const FENCE_DIR: &str = "pane-fence";

impl PaneBinding {
    fn known(&self) -> bool {
        [&self.pane, &self.session, &self.generation].iter().all(|s| !s.trim().is_empty())
    }
}

impl FenceWrite<'_> {
    fn kind(&self) -> &'static str {
        match self { FenceWrite::Enter => "enter", FenceWrite::Line(_) => "line", FenceWrite::Answer(_) => "answer key" }
    }
}

/// The generation of `row`'s conversation: its process birth and its hook word's filing time, or why it is UNKNOWN.
pub(super) fn generation_of(state_root: &Path, row: &crate::census::Row) -> Result<String, String> {
    let config = crate::sessions::SessionConfig::default();
    let path = state_root.join(&config.hook_sessions_dir).join(format!("{}{}", row.pid, config.session_ext));
    let (bytes, cut) = fleetd_infra::fs::read_no_follow(&path, config.max_session_file_bytes, false)
        .map_err(|e| format!("its harness session word did not read ({e})"))?;
    if cut { return Err("its harness session word is past its read bound".into()); }
    let doc: Value = serde_json::from_slice(&bytes).map_err(|e| format!("its harness session word is not JSON ({e})"))?;
    let same = |key: &str, want: &str| doc.get(key).is_some_and(|v| v.as_str().map_or_else(|| v.to_string(), str::to_owned) == want);
    if !same("pid", &row.pid.to_string()) || !same("start", &row.starttime.to_string()) {
        return Err("its harness session word names another process".into());
    }
    if row.session.as_deref().is_none_or(|s| !same("session", s)) {
        return Err("its harness session word names another conversation than the census read".into());
    }
    let at = doc.get("at").filter(|v| v.is_number()).ok_or("its harness session word carries no filing time")?;
    Ok(format!("proc:{}:{}/filed:{at}", row.pid, row.starttime))
}

/// The process a [`generation_of`] names (`proc:PID:STARTTIME`), whatever conversation it holds now; None for one that names none.
pub fn process_of(generation: &str) -> Option<&str> {
    generation.split_once("/filed:").map(|(process, _)| process).filter(|process| process.starts_with("proc:"))
}

type PaneHostHandle = (String, Box<dyn crate::host::PaneHost>);

impl SeatsDuty {
    /// The pane a seat's record binds and the one live main harness process inside it, read fresh: the binding and that
    /// process's session leader, or why no single owner is proved.
    fn pane_owner(&self, seat: &str) -> Result<(PaneBinding, Option<i32>), String> {
        let record = self.register().get_map(seat).map_err(|e| format!("the register did not read: {e}"))?
            .ok_or_else(|| format!("unknown seat '{seat}'"))?;
        let handle = record.get("handle").and_then(Value::as_str).filter(|s| !s.is_empty())
            .ok_or("its record binds no pane")?.to_owned();
        let census = self.walk_census();
        if let crate::census::Seats::Unknown(why) = census.seats() { return Err(format!("the census is UNKNOWN ({why})")); }
        let mut rows = census.rows.iter()
            .filter(|r| r.seat.as_deref() == Some(seat) && !r.child && !r.headless && r.pane.as_deref() == Some(handle.as_str()));
        let (Some(row), None) = (rows.next(), rows.next()) else {
            return Err(format!("no single live harness process of {seat} runs in pane {handle}"));
        };
        let session = row.session.clone().filter(|s| !s.is_empty()).ok_or("its process names no conversation")?;
        let generation = generation_of(&self.state_root, row)?;
        Ok((PaneBinding { pane: handle, session, generation }, row.leader))
    }

    /// Why `seat` is held from typing now (the one hold gate every typer shares), or None. A hold record that does not
    /// read is a hold.
    pub fn seat_held(&self, seat: &str) -> Option<String> {
        let register = self.register();
        let holds = DutyHolds { duty: self, register: &register, now: None, asking: None };
        match crate::host::hold_gate(Some(&holds), seat) {
            crate::host::Hold::Clear => None,
            crate::host::Hold::Held { why, .. } => Some(why),
        }
    }

    /// How many trailing pane lines a look for a seat's limit message reads (`PANE_TAIL_LINES_DEFAULT`, 40).
    pub fn pane_tail_lines(&self) -> usize {
        crate::gather::PANE_TAIL_LINES_DEFAULT
    }

    fn pane_host(&self, seat: &str) -> Result<Option<PaneHostHandle>, String> {
        let record = self.register().get_map(seat).map_err(|e| format!("the register did not read: {e}"))?
            .ok_or_else(|| format!("unknown seat '{seat}'"))?;
        let Some(handle) = record.get("handle").and_then(Value::as_str).filter(|s| !s.is_empty()) else { return Ok(None) };
        let host = resolve_host(self, record.get("pane_host").and_then(Value::as_str), "pane")?;
        Ok(Some((handle.to_owned(), host)))
    }

    /// Read-only tail of a seat's pane screen (`lines` trailing lines) without taking a census walk or owner binding.
    /// `Ok(None)`: the seat's record binds no pane. Callers that need a proven owner or plan to write MUST call
    /// [`Self::pane_sight`].
    pub fn pane_screen(&self, seat: &str, lines: usize) -> Result<Option<String>, String> {
        let Some((handle, host)) = self.pane_host(seat)? else { return Ok(None) };
        let screen = host.tail(&handle, lines).map_err(|e| format!("its pane {handle} did not read: {e}"))?;
        Ok(Some(screen))
    }

    pub fn window_screen(&self, seat: &str) -> Result<String, String> {
        let record = self.register().get_map(seat).map_err(|e| format!("the register did not read: {e}"))?;
        if record.is_some_and(|r| crate::census::remote_node(&Value::Object(r)).is_some()) {
            return Err("It runs on another computer, so its window cannot be shown here.".to_owned());
        }
        self.pane_screen(seat, crate::host::SUBMIT_TAIL_LINES)?.ok_or_else(|| "No window is recorded for it.".to_owned())
    }

    /// ONE OBSERVATION of a seat's pane for a fenced write: its last `lines` screen lines read now, between two reads of
    /// who owns the pane. `Ok(None)`: the seat's record binds no pane. The binding stands only when both identity reads
    /// agree; the caller decides on `screen` and hands `binding` back to [`Self::type_if`].
    pub fn pane_sight(&self, seat: &str, lines: usize) -> Result<Option<PaneSight>, String> {
        let Some((handle, host)) = self.pane_host(seat)? else { return Ok(None) };
        let before = self.pane_owner(seat);
        let screen = host.tail(&handle, lines).map_err(|e| format!("its pane {handle} did not read: {e}"))?;
        let after = self.pane_owner(seat);
        let (binding, why) = match (before, after) {
            (Ok((a, _)), Ok((b, _))) if a == b => (Some(a), None),
            (Ok(_), Ok(_)) => (None, Some("its pane changed owner while it was read".to_owned())),
            (Err(why), _) | (_, Err(why)) => (None, Some(why)),
        };
        Ok(Some(PaneSight { screen, binding, why }))
    }

    /// `/rename` and the title a start gives `seat`'s session, typed through [`Self::type_if`] once per conversation, and only
    /// while a fresh read of its turn says it has ended. `Ok(None)`: the seat has no title to give
    /// ([`start::session_title`]). `Err`: its turn runs or did not read, so nothing was typed.
    pub fn rename_session(&self, seat: &str, binding: &PaneBinding, lines: usize, expect: &dyn Fn(&str) -> bool) -> Result<Option<Fenced>, String> {
        let record = self.register().get_map(seat).map_err(|e| format!("the register did not read: {e}"))?.ok_or_else(|| format!("unknown seat '{seat}'"))?;
        let Some(title) = start::session_title(&self.global_dir, seat, &record)? else { return Ok(None) };
        let host = resolve_host(self, record.get("pane_host").and_then(Value::as_str), "type")?;
        super::model::turn_ended(self, host.as_ref(), &record)?;
        Ok(Some(self.type_if(seat, binding, "session-name", FenceWrite::Line(&format!("/rename {title}")), lines, expect)))
    }

    /// THE FENCED WRITE: type `write` into `seat`'s pane only while `binding` (from [`Self::pane_sight`]) still owns
    /// it, no hold or relaunch stands, the screen read now still passes `expect` (an Enter: the dialog with option 1
    /// selected; a line: the dialog gone; an answer key: that page with its cursor on the row the key was chosen for), and,
    /// for a line, the composer still reads empty. `attempt` names the episode
    /// (the switch being answered): each (seat, binding, write kind, attempt) is claimed on disk before its keys go, so it
    /// is typed at most once, and a send whose outcome is unknown is never replayed. A host that proves it sent nothing
    /// (its conditional send's own refusal) releases the claim; every other refusal comes before the claim.
    ///
    /// Check order, farthest from the write first: claim free, fast-fail relaunch and identity, presence (a person at
    /// the pane refuses with [`FENCE_PRESENT`] across its settle wait), then re-checked relaunch, identity (census +
    /// hook word), pane row and leader, composer (a line), hold, claim, screen, keys. What remains open is the
    /// read-to-write window the comment above [`PaneBinding`] measures.
    pub fn type_if(&self, seat: &str, binding: &PaneBinding, attempt: &str, write: FenceWrite<'_>, lines: usize, expect: &dyn Fn(&str) -> bool) -> Fenced {
        let refused = |why: String| Fenced::Refused(format!("nothing was typed into {seat}: {why}"));
        if !binding.known() || attempt.trim().is_empty() {
            return refused("its binding or attempt is UNKNOWN".into());
        }
        if let FenceWrite::Line(line) = write {
            if line.trim().is_empty() { return refused("the line is empty".into()); }
            if let Some(bad) = controls(line) { return refused(format!("the line holds a control character ({bad})")); }
        }
        let claim = Claim::at(&self.state_root, seat, binding, write.kind(), attempt);
        if let Some(outcome) = claim.held() {
            return refused(format!("this {} was already attempted under this binding and attempt ({outcome}); {FENCE_SPENT}", write.kind()));
        }
        let is_relaunching = || self.relaunching.lock().unwrap_or_else(std::sync::PoisonError::into_inner).contains_key(seat);
        if is_relaunching() {
            return refused("a relaunch of it is underway".into());
        }
        match self.pane_owner(seat) {
            Ok((now, _)) if now == *binding => {}
            Ok(_) => return refused("its pane, conversation or generation changed since the look".into()),
            Err(why) => return refused(why),
        }
        let record = match self.register().get_map(seat) {
            Ok(Some(r)) => r,
            _ => return refused("its record did not read".into()),
        };
        let host = match resolve_host(self, record.get("pane_host").and_then(Value::as_str), "type") {
            Ok(h) => h,
            Err(e) => return refused(e),
        };
        let pane = &binding.pane;
        {
            use crate::host::Settings as _;
            let hs = DutyHostSettings { global: &self.global_dir, state_root: &self.state_root };
            let settle_s = hs.number("seats.presence_settle_s").unwrap_or_else(|_| super::settings::shipped_num("seats.presence_settle_s"));
            let mut read = || host.draft(pane).unwrap_or(Err(crate::host::HostError::unreadable("no draft slot")));
            let mut sleep = |s: f64| {
                if !s.is_finite() || s <= 0.0 { return; }
                if let Ok(d) = std::time::Duration::try_from_secs_f64(s) { std::thread::sleep(d); }
            };
            if let Some(why) = crate::host::attended(&mut read, settle_s, &mut sleep) {
                return refused(format!("{FENCE_PRESENT}: {why}"));
            }
        }
        if is_relaunching() {
            return refused("a relaunch of it is underway".into());
        }
        let owned = self.pane_owner(seat);
        let owner_read = crate::record::now_epoch();
        let leader = match owned {
            Ok((now, leader)) if now == *binding => leader,
            Ok(_) => return refused("its pane, conversation or generation changed since the look".into()),
            Err(why) => return refused(why),
        };
        match host.list(None) {
            Ok(rows) => {
                let found: Vec<_> = rows.iter().filter(|r| &r.handle == pane && (r.alive || r.orphaned)).collect();
                let [row] = found.as_slice() else { return refused(format!("its pane {pane} is not one live pane on the host")) };
                if row.leader.zip(leader).is_some_and(|(a, b)| a != i64::from(b)) {
                    return refused(format!("its pane {pane} is led by another process than the census read"));
                }
            }
            Err(e) => return refused(format!("the pane list did not read ({e})")),
        }
        if let FenceWrite::Line(_) = write {
            if !host.conditional_send() { return refused(format!("the {} host has no conditional send", host.name())); }
            match host.draft(pane) {
                Some(Ok((text, crate::host::DraftState::String))) if text.is_empty() => {}
                Some(Ok((_, crate::host::DraftState::String))) => return refused(HOLDS_TEXT.into()),
                _ => return refused("its input box is not proved empty".into()),
            }
        }
        let register = self.register();
        let holds = DutyHolds { duty: self, register: &register, now: None, asking: None };
        if let crate::host::Hold::Held { why, .. } = crate::host::hold_gate(Some(&holds), seat) {
            return refused(format!("it is held ({why})"));
        }
        if let Err(why) = claim.take() { return refused(why); }
        // THE LAST READ: the screen, after the hold and the claim, so no other call stands between it and the key (the
        // narrowing codex asked for at the old screen read). A screen that no longer passes gives the claim back.
        let screen = host.tail(pane, lines);
        let screen_read = crate::record::now_epoch();
        match screen {
            Ok(screen) if expect(&screen) => {}
            Ok(_) => { claim.release(); return refused("its screen no longer shows what this write expects".into()) }
            Err(e) => { claim.release(); return refused(format!("its screen did not read ({e})")) }
        }
        let sent = match write {
            FenceWrite::Enter => crate::host::keys::type_key(host.as_ref(), pane, b"\r").map(|()| true),
            FenceWrite::Line(line) => host.send_fold_input(pane, leader.map_or(0, i64::from), "", line, true),
            FenceWrite::Answer(key) => {
                use crate::cliprompt::{DOWN, ENTER, UP};
                host.answer(pane, match key { AnswerKey::Up => UP, AnswerKey::Down => DOWN, AnswerKey::Enter => ENTER }).map(|()| true)
            }
        };
        let window = FenceWindow { owner_read, screen_read, send_return: crate::record::now_epoch() };
        match sent {
            Ok(true) => { claim.settle("sent"); Fenced::Sent(window) }
            Ok(false) => { claim.release(); refused("the host's own last check found the pane or its box moved".into()) }
            Err(e) if e.code() == Some(crate::cliprompt::ASKING) => { claim.release(); refused(e.to_string()) }
            Err(e) => {
                claim.settle("unknown");
                Fenced::Unknown(format!("the host did not confirm the {} into {seat} ({e}); it may have been typed and is never typed again under this attempt", write.kind()), window)
            }
        }
    }
}

/// One fenced write's claim on disk: created exclusively before the keys, kept with its outcome after.
struct Claim { dir: PathBuf, path: PathBuf, doc: Value }

impl Claim {
    fn at(state_root: &Path, seat: &str, binding: &PaneBinding, kind: &str, attempt: &str) -> Claim {
        let key = [seat, &binding.pane, &binding.session, &binding.generation, kind, attempt].join("\u{0}");
        let digest = fleetd_infra::crypto::sha256_hex(key.as_bytes());
        let dir = state_root.join(FENCE_DIR);
        let path = dir.join(format!("{}.json", &digest[..32]));
        let doc = json!({"seat": seat, "pane": binding.pane, "session": binding.session, "generation": binding.generation,
            "write": kind, "attempt": attempt});
        Claim { dir, path, doc }
    }

    /// The recorded outcome when this write was already claimed (a claim that does not read still counts as claimed).
    fn held(&self) -> Option<String> {
        match std::fs::symlink_metadata(&self.path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => Some(format!("its claim did not read: {e}")),
            Ok(_) => Some(fleetd_infra::fs::read_no_follow(&self.path, 64 << 10, false).ok()
                .and_then(|(b, _)| serde_json::from_slice::<Value>(&b).ok())
                .and_then(|v| v.get("outcome").and_then(Value::as_str).map(str::to_owned))
                .unwrap_or_else(|| "claimed, outcome unrecorded".into())),
        }
    }

    /// Claim exclusively. Claims this seat holds under any other binding are dropped first: no later write can match a
    /// generation the pane no longer holds, so the folder keeps only the current owner's claims (its bound).
    fn take(&self) -> Result<(), String> {
        fleetd_infra::fs::create_private_dirs(&self.dir).map_err(|e| format!("its claim folder did not open ({e})"))?;
        if let Ok(entries) = std::fs::read_dir(&self.dir) {
            for path in entries.flatten().map(|e| e.path()).filter(|p| p != &self.path) {
                let Ok((bytes, _)) = fleetd_infra::fs::read_no_follow(&path, 64 << 10, false) else { continue };
                let Ok(old) = serde_json::from_slice::<Value>(&bytes) else { continue };
                let other = ["pane", "session", "generation"].iter().any(|k| old.get(*k) != self.doc.get(*k));
                if old.get("seat") == self.doc.get("seat") && other {
                    let _ = std::fs::remove_file(&path);
                }
            }
        }
        let mut doc = self.doc.clone();
        doc["outcome"] = json!("claimed");
        use std::os::unix::fs::OpenOptionsExt as _;
        let mut file = fleetd_infra::fs::open_no_follow(&self.path, std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600), false).map_err(|e| match e.kind() {
            std::io::ErrorKind::AlreadyExists => "another write claimed it first".to_owned(),
            _ => format!("its claim did not write ({e})"),
        })?;
        use std::io::Write as _;
        file.write_all(doc.to_string().as_bytes()).and_then(|()| file.sync_all()).map_err(|e| format!("its claim did not write ({e})"))
    }

    /// Record the outcome; a claim whose outcome does not write still stands (claimed), so it is never typed again.
    fn settle(&self, outcome: &str) {
        let mut doc = self.doc.clone();
        doc["outcome"] = json!(outcome);
        let _ = fleetd_infra::fs::replace_atomic(&self.path, doc.to_string().as_bytes(), fleetd_infra::fs::ReplaceOptions { mode: 0o600 });
    }

    /// The host proved nothing went out: the write may be asked again.
    fn release(&self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

#[cfg(test)]
#[path = "pane_fence_tests.rs"]
mod pane_fence_tests;
