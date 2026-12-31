use super::planlead::*;

#[allow(clippy::too_many_arguments)] // the seats, the two reads, the settings, the judge, the clock, the recent set, the lineage and the carried read: one argument each
pub fn match_pairs(seats: &[SeatRoom], held: Option<&[Value]>, queued: Option<&[Value]>, s: &Settings, clear: &crate::rowmove::Clear, n: usize, now: f64,
                   recent: &BTreeSet<String>, seat_aliases: &BTreeMap<String, String>, carried: &CarriedMap) -> Match {
    match_pairs_with_looks(seats, held, queued, &[], s, clear, n, now, recent, seat_aliases, carried)
}

#[allow(clippy::too_many_arguments)]
pub fn match_pairs_with_looks(
    seats: &[SeatRoom],
    held: Option<&[Value]>,
    queued: Option<&[Value]>,
    look_owed: &[Value],
    s: &Settings,
    clear: &crate::rowmove::Clear,
    n: usize,
    now: f64,
    recent: &BTreeSet<String>,
    seat_aliases: &BTreeMap<String, String>,
    carried: &CarriedMap,
) -> Match {
    match_pairs_with_looks_and_tries(seats, held, queued, look_owed, s, clear, n, now, recent, recent, &BTreeMap::new(), None, seat_aliases, carried, None)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum LookTier {
    FirstRank,
    CommandOnly,
    None,
}

pub(super) fn is_codex_or_astra(seat: &SeatRoom) -> bool {
    if seat.name.to_ascii_lowercase().contains("astra") {
        return true;
    }
    let Some(fam) = seat.family.as_deref().map(str::trim).filter(|f| !f.is_empty()) else {
        return false;
    };
    let low = fam.to_ascii_lowercase();
    fleetd_infra::seatfamily::same_eyes(fam, "codex")
        || low.contains("codex")
        || low.contains("astra")
        || low == "gpt"
        || low.starts_with("gpt-")
}

pub(super) fn look_tier(seat: &SeatRoom, tier_words: &[String]) -> LookTier {
    if is_codex_or_astra(seat) {
        return LookTier::None;
    }
    let Some(fam) = seat.family.as_deref().map(str::trim).filter(|f| !f.is_empty()) else {
        return LookTier::None;
    };
    if fam.eq_ignore_ascii_case(fleetd_infra::seatfamily::UNKNOWN_WORD) || fam == "?" {
        return LookTier::None;
    }
    let low = fam.to_ascii_lowercase();
    if low == "qwen" || low.starts_with("qwen") || low == "devin" || low.starts_with("devin") {
        return LookTier::CommandOnly;
    }
    if matches!(
        fleetd_tasks::brief::policy_for_family(Some(fam), tier_words),
        fleetd_tasks::brief::Policy::None | fleetd_tasks::brief::Policy::Say
    ) {
        return LookTier::FirstRank;
    }
    if tier_words.is_empty()
        && (fleetd_infra::seatfamily::same_eyes(fam, "claude")
            || fleetd_infra::seatfamily::same_eyes(fam, "gemini")
            || low.starts_with("opus")
            || low.starts_with("antigravity"))
    {
        return LookTier::FirstRank;
    }
    LookTier::None
}

pub(super) struct LookInfo {
    pub(super) claimed_seen: String,
    pub(super) command: Option<String>,
    pub(super) qwen_devin_runnable: bool,
}

pub(super) fn compact_text(raw: &str, max_chars: usize) -> String {
    let mut out = String::new();
    let mut count = 0usize;
    for word in raw.split_whitespace() {
        let add = usize::from(!out.is_empty()) + word.chars().count();
        if count + add > max_chars {
            if !out.is_empty() {
                out.push('…');
            }
            break;
        }
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
        count += add;
    }
    out
}

/// Explicit row-stated look reading (`closed.look.look` or `look`), validated through `lookrun::check_at_write`
/// so only checked read-only readings are shown and prose/comments/close reasons are never turned into commands.
/// Returns `(display_text, qwen_devin_runnable_cli)`.
pub(super) fn explicit_row_look(row: &Value) -> Option<(String, bool)> {
    let raw = row
        .get("closed")
        .and_then(|c| c.get("look"))
        .and_then(|l| l.get("look"))
        .and_then(Value::as_str)
        .or_else(|| row.get("look").and_then(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    let must = row
        .get("closed")
        .and_then(|c| c.get("look"))
        .and_then(|l| l.get("look_must"))
        .and_then(Value::as_str)
        .or_else(|| row.get("look_must").and_then(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if fleetd_tasks::resident::lookrun::check_at_write_row(raw, must.unwrap_or("")).is_err() {
        return None;
    }
    let mut parts = raw.split_whitespace();
    let kind = parts.next()?;
    let (base, runnable_cli) = match (kind, parts.next()) {
        ("setting", Some(key)) => (format!("`fleet settings get {key}`"), true),
        ("question", Some(name)) => (format!("`fleet q {name}`"), true),
        _ => (compact_text(raw, 140), false),
    };
    let display = match must {
        Some(m) => format!("{base} (must hold \"{}\")", compact_text(m, 60)),
        None => base,
    };
    Some((display, runnable_cli))
}

pub(super) fn extract_look_info(row: &Value) -> LookInfo {
    const MARKUP: [char; 5] = ['*', '_', '`', '#', '>'];
    let starts_with_ci = |text: &str, prefix: &str| {
        let stripped = text.trim_start_matches(|c: char| c.is_whitespace() || MARKUP.contains(&c));
        stripped.get(..prefix.len()).is_some_and(|p| p.eq_ignore_ascii_case(prefix))
    };
    let seen_at = row.get("closed").and_then(|c| c.get("self_close")).and_then(|sc| sc.get("seen_at")).and_then(Value::as_f64);
    let close_at = row.as_object().map_or(0.0, fleetd_tasks::close_proposal::look_owed_at);
    let comments = row.get("comments").and_then(Value::as_array);
    let seen_comment = comments.and_then(|arr| {
        // Post-close SEEN/EVENT CAME unlocks an event-waiting look: prefer it when newer than close_at.
        arr.iter().rev().find_map(|c| {
            let at = c.get("at").and_then(Value::as_f64).unwrap_or(0.0);
            let txt = c.get("text").and_then(Value::as_str).map(str::trim).filter(|t| !t.is_empty())?;
            (at > close_at && (starts_with_ci(txt, "seen") || starts_with_ci(txt, "event came:"))).then_some(txt)
        })
        .or_else(|| {
            seen_at.and_then(|sat| {
                arr.iter().rev().find_map(|c| {
                    let at = c.get("at").and_then(Value::as_f64)?;
                    let txt = c.get("text").and_then(Value::as_str).map(str::trim).filter(|t| !t.is_empty())?;
                    ((at - sat).abs() <= 1.0 && !starts_with_ci(txt, "not seen")).then_some(txt)
                })
            })
        })
        .or_else(|| {
            arr.iter().rev().find_map(|c| {
                let txt = c.get("text").and_then(Value::as_str).map(str::trim).filter(|t| !t.is_empty())?;
                (starts_with_ci(txt, "seen") && !starts_with_ci(txt, "not seen")).then_some(txt)
            })
        })
    });
    let close_why = row.get("closed").and_then(|c| c.get("why")).and_then(Value::as_str).map(str::trim).filter(|t| !t.is_empty());
    let raw_seen = seen_comment
        .or(close_why)
        .or_else(|| row.as_object().and_then(fleetd_tasks::close_proposal::look_event))
        .or_else(|| row.get("title").and_then(Value::as_str).map(str::trim).filter(|t| !t.is_empty()))
        .unwrap_or("no SEEN recorded on row");
    let claimed_seen = compact_text(raw_seen, 220);

    let (command, runnable_cli) = match explicit_row_look(row) {
        Some((display, runnable)) => (Some(display), runnable),
        None => (None, false),
    };

    let seen_low = raw_seen.to_ascii_lowercase();
    let gui_only = ["chromium", "playwright", "buttons of the page", "in the browser"]
        .iter()
        .any(|w| seen_low.contains(w));
    let qwen_devin_runnable = !gui_only && runnable_cli;
    LookInfo { claimed_seen, command, qwen_devin_runnable }
}

/// Provisional-look settings: `(looks_per_seat, look_repeat_s, look_max_tries)` (`3`, `10800.0`, `2`).
pub(super) fn look_knobs(_s: &Settings) -> (usize, f64, usize) {
    (3, 10_800.0, 2)
}

pub(super) fn look_waits(t: &LookTry, seats: &[SeatRoom], clear: Option<&crate::rowmove::Clear>, now: f64, repeat_s: f64, aliases: &BTreeMap<String, String>) -> bool {
    let Some(holder) = t.seats.last() else { return false };
    let recent = now - t.last_at < repeat_s;
    let Some(seat) = seats.iter().find(|seat| fleetd_bones::seat_passes::lifecycle::same_seat(holder, &seat.name, aliases)) else {
        return recent;
    };
    if seat.live == Some(false) || seat.cap.is_some_and(|cap| cap <= 0) {
        return false;
    }
    use fleetd_tasks::resident::offer::SeatHold;
    match clear.and_then(|c| c.seat_hold(&seat.name, now)) {
        Some((SeatHold::Drain | SeatHold::Restart, _)) => true,
        Some((SeatHold::Test | SeatHold::Expert, _)) => false,
        None => recent,
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn match_pairs_with_looks_and_tries(
    seats: &[SeatRoom],
    held: Option<&[Value]>,
    queued: Option<&[Value]>,
    look_owed: &[Value],
    s: &Settings,
    clear: &crate::rowmove::Clear,
    n: usize,
    now: f64,
    recent: &BTreeSet<String>,
    look_recent: &BTreeSet<String>,
    look_tries: &BTreeMap<String, LookTry>,
    register: Option<&BTreeMap<String, crate::capacity::Seat>>,
    seat_aliases: &BTreeMap<String, String>,
    carried: &CarriedMap,
    may_pair: Option<&BTreeSet<String>>,
) -> Match {
    let th = crate::board::thresholds(s);
    let work_default = s.text("tasks.work_default");
    let cite_suffixes: Vec<String> = fleetd_tasks::commitproof::STALE_TARGET_SUFFIXES.iter().map(|w| (*w).to_owned()).collect();
    const STALE_TARGET_MAX_PATHS: usize = 8;
    let cite_max = STALE_TARGET_MAX_PATHS;
    let offerable = |row: &Value| !row_id(row).is_empty()
        && !recent.contains(row_id(row))
        && !row.as_object().is_some_and(|m| no_work_now(m, now))
        && clear.why_not_offer(row, now).is_none();
    let carried_of = |seat: &str| -> Option<&BTreeSet<String>> {
        match carried.get(seat) {
            Some(CarriedRead::Rows(rows)) => Some(rows),
            _ => None,
        }
    };
    // Unread only when the seat's carried read answered Err: an absent seat means the read is unbound (the map is
    // empty), which offers rows as before — never treat "no entry" as "unread" and close the seat off.
    let seat_unread = |seat: &str| carried.get(seat).is_some_and(|r| matches!(r, CarriedRead::Unread(_)));
    let seat_names: BTreeSet<&str> = seats.iter().map(|s| s.name.as_str()).collect();
    let seat_projects: BTreeSet<&str> = seats.iter().filter_map(|s| s.project.as_deref()).collect();
    let mut held_count: BTreeMap<&str, i64> = BTreeMap::new();
    let mut owned_ids = BTreeSet::new();
    let mut waiting = Vec::new();
    for row in held.unwrap_or_default() {
        let Some(who) = owner(row) else { continue };
        *held_count.entry(who).or_default() += 1;
        owned_ids.insert(row_id(row));
        if seat_names.contains(who)
            && offerable(row)
            && !fleetd_tasks::resident::idleassigned::answered(row, &who.to_lowercase(), seat_aliases)
            && !live_freed_look(row, who, seat_aliases)
            && !carried_of(who).is_some_and(|rows| rows.contains(row_id(row))) {
            waiting.push(row);
        }
    }
    waiting.sort_by_cached_key(|r| offer_key(r));
    // A pull and the held fold are separate reads. Never re-offer a held id as unclaimed.
    const TASK_STATUSES: &[&str] = &["open"];
    let projects = s.words("runnext.projects");
    let in_scope = |row: &Value| work_status(row).is_some_and(|st| TASK_STATUSES.contains(&st))
        && (projects.is_empty() || row["project"].as_str().is_some_and(|p| projects.iter().any(|w| w == p)));
    let mut offers: Vec<&Value> = queued.unwrap_or_default().iter().filter(|r| {
        owner(r).is_none()
            && r["project"].as_str().is_some_and(|p| seat_projects.contains(p))
            && !owned_ids.contains(row_id(r))
            && in_scope(r)
            && offerable(r)
            && !carried.values().any(|read| match read {
                CarriedRead::Rows(rows) => rows.contains(row_id(r)),
                CarriedRead::Unread(_) => true,
            })
    }).collect();
    offers.sort_by_cached_key(|r| offer_key(r));
    // The board can say both "start" and "hand off". Its headline alone loses the latter.
    const PER_SEAT: usize = 2;
    let mut out = Match::default();
    let mut donors = BTreeMap::new();
    let mut could_start = BTreeSet::new();
    let mut pass: Option<crate::board::StartablePass<'_>> = None;
    let mut spare = BTreeMap::new();
    let mut free = Vec::new();
    for seat in seats {
        let places = if seat.live == Some(true) && !seat.no_offers && !seat_unread(&seat.name)
            && clear.seat_held_why(&seat.name, now).is_none() {
            seat.room.unwrap_or_default().clamp(0, PER_SEAT as i64)
        } else { 0 };
        if places > 0 && may_pair.is_none_or(|due| due.contains(&seat.name)) { free.push(seat); }
        let held_n = held.map(|_| held_count.get(seat.name.as_str()).copied().unwrap_or(0));
        // Raw custody first: the startable rows are some of the held ones, so a seat with no raw excess has none.
        let mut excess = crate::board::handoff_rows(seat.running, seat.room, held_n, None, &th, seat.cap.is_none(), seat.posture);
        let mut could = 0i64;
        if let (true, Some(project)) = (excess > 0, seat.project.as_deref()) {
            let pass = pass.get_or_insert_with(|| {
                let rows = held.unwrap_or_default().iter().filter_map(|row| row.as_object());
                crate::board::StartablePass::new(clear.root(), fleetd_tasks::finished::Finished::of(
                    clear.root(), rows, now, std::time::Duration::from_secs(30), None))
            });
            let project = pass.canonical(project);
            for row in held.unwrap_or_default() {
                let Some(map) = row.as_object().filter(|_| owner(row) == Some(seat.name.as_str())) else { continue };
                if carried_of(&seat.name).is_some_and(|rows| rows.contains(row_id(row))) { continue }
                if pass.may_begin(map, &seat.name, &project, seat.family.as_deref(), s, now) == crate::board::Begin::Free {
                    could_start.insert(row_id(row));
                    could += 1;
                }
            }
            excess = crate::board::handoff_rows(seat.running, seat.room, held_n, Some(could), &th, seat.cap.is_none(), seat.posture);
        }
        if excess > 0 {
            donors.insert(seat.name.as_str(), (seat, places, excess, could));
        } else if let (_, _, Some(room)) = crate::board::load_verdict(seat.running, seat.room, held_n, &th, seat.cap.is_none(), seat.cap, seat.posture) {
            spare.insert(seat.name.as_str(), room);
        }
    }
    // Reserve each donor's own ranked picks before a wider peer gets first choice. Offer no
    // more than the excess, even if several peers have room. Only same-project rows can move.
    let transfers: Vec<_> = waiting.iter().copied().filter(|row| {
        let Some((seat, keep, left, _)) = owner(row).and_then(|who| donors.get_mut(who)) else { return false };
        let Some(project) = seat.project.as_deref() else { return false };
        if crate::rowmove::row_project(row) != Some(project) || !could_start.contains(row_id(row)) { return false; }
        if *keep > 0 { *keep -= 1; return false; }
        if *left == 0 || !in_scope(row) || clear.why_not(row, now, None).is_some() || clear.ran(seats, row_id(row)).is_some() { return false; }
        *left -= 1;
        true
    }).collect();
    // Work moves down the tier list: a free always-on seat is paired before a frontier seat, whatever their rooms.
    let tier = teammate_families();
    let tier_first = |seat: &SeatRoom| always_on(&tier, seat);
    free.sort_by(|a, b| tier_first(b).cmp(&tier_first(a)).then_with(|| b.room.cmp(&a.room)).then_with(|| a.name.cmp(&b.name)));
    let mut left = n;
    let mut used_rows: BTreeSet<String> = BTreeSet::new();
    let mut per_seat: BTreeMap<&str, usize> = BTreeMap::new();
    let mut named = BTreeSet::new();
    let finished = std::cell::OnceCell::new();
    while left > 0 {
        let mut any = false;
        for seat in &free {
            if left == 0 {
                break;
            }
            let got = per_seat.entry(seat.name.as_str()).or_default();
            if *got >= PER_SEAT || *got as i64 >= seat.room.unwrap_or(0).max(0) {
                continue;
            }
            let h = held_count.get(seat.name.as_str()).copied().unwrap_or(0);
            let places = seat.room.unwrap_or_default();
            let fits = |row: &&Value| crate::rowmove::row_project(row) == seat.project.as_deref() && !used_rows.contains(row_id(row));
            let own = waiting.iter().copied().filter(fits).find(|r| {
                owner(r) == Some(seat.name.as_str())
                    && clear
                        .tier_brief_stop_own(
                            r,
                            seat.family.as_deref(),
                            now,
                            finished.get_or_init(|| {
                                fleetd_tasks::finished::Finished::of(
                                    clear.root(),
                                    waiting.iter().filter_map(|row| row.as_object()),
                                    now,
                                    std::time::Duration::from_secs(30),
                                    None,
                                )
                            }),
                        )
                        .is_none()
            });
            let (row, why) = if let Some(row) = own {
                (row, format!("its held row ({h} held, {} running, {places} helpers free)", num(seat.running)))
            } else if let Some(project) = seat.project.as_deref() {
                let room = spare.entry(seat.name.as_str()).or_default();
                if let Some(row) = offers.iter().copied().filter(fits).find(|r| clear.tier_brief_stop_move(r, seat.family.as_deref()).is_none()) {
                    *room -= 1;
                    (row, format!("unclaimed {project} row, ready ({places} helpers free)"))
                } else if *room > 0 {
                    let Some(row) = transfers.iter().copied().filter(fits).find(|r| clear.tier_brief_stop_move(r, seat.family.as_deref()).is_none()) else { continue };
                    let Some(from) = owner(row) else { continue };
                    let (donor, _, _, could) = donors[from];
                    if named.insert(from) {
                        out.handoffs.push((donor.project.clone(), format!("{from} holds {} rows ({} running, {} free, {could} could start now)",
                            held_count[from], num(donor.running), num(donor.room))));
                    }
                    *room -= 1;
                    (row, format!("handoff from {from}; {} has {places} helper {} free", seat.name, if places == 1 { "place" } else { "places" }))
                } else {
                    continue;
                }
            } else {
                continue;
            };
            let id = row_id(row).to_owned();
            used_rows.insert(id.clone());
            let cites = cited_paths(row, &cite_suffixes, cite_max);
            out.pairs.push(Pair { seat: seat.name.clone(), project: seat.project.clone(), id, title: row_title(row, &work_default), why, cites });
            *got += 1;
            left -= 1;
            any = true;
        }
        if !any {
            break;
        }
    }

    let (looks_per_seat, look_repeat_s, look_max_tries) = look_knobs(s);
    if look_owed.is_empty() || looks_per_seat == 0 {
        return out;
    }
    let Ok(paused) = fleetd_tasks::health::paused_projects(clear.root()) else {
        return out;
    };
    let tier_words = s.words(fleetd_tasks::brief::TIER_BRIEFS_KEY);
    let owners = clear.owner_names();
    let mut seat_fams: BTreeMap<String, String> = seats.iter()
        .filter_map(|seat| Some((seat.name.to_ascii_lowercase(), seat.family.as_deref()?.to_owned())))
        .collect();
    let mut expert_areas: BTreeMap<String, Option<fleetd_seats::realms::Claim>> = BTreeMap::new();
    if let Some(reg) = register {
        for (name, seat) in reg {
            if let Ok(fam) = seat.family.as_deref() {
                seat_fams.entry(name.to_ascii_lowercase()).or_insert_with(|| fam.to_owned());
            }
            if let Some(obj) = seat.record.as_ref().and_then(Value::as_object) {
                if obj.get("role").and_then(Value::as_str).is_some_and(|r| r.eq_ignore_ascii_case("expert")) {
                    let claim = fleetd_seats::keycheck::area_word(obj).map(|a| fleetd_seats::realms::Claim::of(name, a));
                    expert_areas.insert(name.to_ascii_lowercase(), claim);
                }
            }
        }
    }
    let plan_name = s.text("runnext.plan_project");
    let plan_pkey = if plan_name.trim().is_empty() {
        String::new()
    } else {
        fleetd_tasks::health::known(clear.root(), plan_name.trim())
    };
    let mut responders: BTreeMap<String, Vec<String>> = BTreeMap::new();
    if !plan_pkey.is_empty() {
        let team = fleetd_seats::team::home_policy(clear.root()).ok()
            .and_then(|policy| fleetd_seats::team::team_of(clear.root(), &plan_pkey, &policy).ok().flatten());
        if let Some(team) = team {
            let names = team.members.iter().filter(|m| m["role"] == "reviewer").filter_map(|m| m["seat"].as_str().map(str::to_owned)).collect();
            responders.insert(plan_pkey, names);
        }
    }
    let look_free: Vec<(&SeatRoom, String, LookTier, Option<&Option<fleetd_seats::realms::Claim>>)> = seats.iter().filter_map(|seat| {
        if seat.live != Some(true) || seat_unread(&seat.name) || clear.seat_held_why(&seat.name, now).is_some() {
            return None;
        }
        let proj = seat.project.as_deref()?;
        let pkey = fleetd_tasks::health::known(clear.root(), proj);
        if pkey.is_empty() || paused.contains(&pkey) {
            return None;
        }
        let lt = if !seat.no_offers && seat.room.unwrap_or_default() > 0 { look_tier(seat, &tier_words) } else { LookTier::None };
        let exp = expert_areas.get(&seat.name.to_ascii_lowercase()).filter(|_| seat.room != Some(0) && seat.family.as_deref().is_some_and(|f| !f.trim().is_empty()));
        (lt != LookTier::None || exp.is_some()).then_some((seat, pkey, lt, exp))
    }).collect();
    let mut look_queue: Vec<(&Value, String, bool, bool, f64, LookInfo)> = look_owed
        .iter()
        .filter_map(|r| {
            let id = row_id(r);
            if id.is_empty() || look_recent.contains(id) {
                return None;
            }
            let map = r.as_object()?;
            let is_proposal = !fleetd_tasks::record::closed(map) && map.get("close_proposal").is_some_and(Value::is_object);
            if is_proposal
                && fleetd_tasks::resident::after::waiting(map)
                && map.get("after").and_then(Value::as_array).is_some_and(|items| {
                    items.iter().filter_map(Value::as_str).any(|item| item.starts_with("live:"))
                })
            {
                return None;
            }
            let ready_at = if is_proposal {
                r["close_proposal"]["at"].as_f64().filter(|t| t.is_finite()).unwrap_or(0.0)
            } else {
                if !fleetd_tasks::close_proposal::provisional_look_owed_at(map, now)
                    || !fleetd_tasks::close_proposal::look_event_ready_with_aliases(map, Some(seat_aliases))
                {
                    return None;
                }
                fleetd_tasks::close_proposal::look_ready_at(map)
            };
            if carried.values().any(|read| matches!(read, CarriedRead::Rows(rows) if rows.contains(id))) {
                return None;
            }
            if let Some(t) = look_tries.get(id) {
                if t.escalated || t.seats.len() >= look_max_tries {
                    return None;
                }
                if look_waits(t, seats, Some(clear), now, look_repeat_s, seat_aliases) {
                    return None;
                }
            }
            let proj = crate::rowmove::row_project(r)?;
            let pkey = fleetd_tasks::health::known(clear.root(), proj);
            if pkey.is_empty() || paused.contains(&pkey) {
                return None;
            }
            let restricted = is_proposal || fleetd_tasks::close_proposal::is_restricted_look(map, owners);
            let info = extract_look_info(r);
            Some((r, pkey, restricted, is_proposal, ready_at, info))
        })
        .collect();
    look_queue.sort_by(|a, b| a.4.total_cmp(&b.4).then_with(|| row_id(a.0).cmp(row_id(b.0))));
    let mut used_looks: BTreeSet<String> = BTreeSet::new();
    let mut held_by_seat: BTreeMap<&str, usize> = BTreeMap::new();
    for t in look_tries.values() {
        // An agent's places are the looks it was just asked (or keeps through a hold): an older unanswered one holds none.
        if t.escalated || !look_waits(t, seats, Some(clear), now, look_repeat_s, seat_aliases) {
            continue;
        }
        let Some(holder) = t.seats.last() else { continue };
        for (seat, _, _, _) in &look_free {
            if fleetd_bones::seat_passes::lifecycle::same_seat(holder, &seat.name, seat_aliases) {
                *held_by_seat.entry(seat.name.as_str()).or_default() += 1;
            }
        }
    }
    let mut sent_this_pass: BTreeMap<&str, usize> = BTreeMap::new();
    let area_matches = |exp: Option<&Option<fleetd_seats::realms::Claim>>, row: &Value| -> bool {
        exp.and_then(Option::as_ref).is_some_and(|claim| fleetd_tasks::handoff::lies_in(row, claim))
    };
    let base_eligible = |seat: &SeatRoom, seat_pkey: &str, seat_tier: LookTier, exp: Option<&Option<fleetd_seats::realms::Claim>>, item: &(&Value, String, bool, bool, f64, LookInfo)| -> bool {
        let (r, row_pkey, restricted, is_proposal, _, info) = item;
        if row_pkey != seat_pkey {
            return false;
        }
        let Some(sf) = seat.family.as_deref() else { return false };
        if *is_proposal {
            if exp.is_none() && !matches!(seat_tier, LookTier::FirstRank) {
                return false;
            }
            let proposer = r["close_proposal"]["by"].as_str().unwrap_or("");
            if !proposer.is_empty() {
                if fleetd_bones::seat_passes::lifecycle::same_seat(proposer, &seat.name, seat_aliases) {
                    return false;
                }
                let Some(pf) = seat_fams.get(&proposer.to_ascii_lowercase()) else { return false };
                if fleetd_infra::seatfamily::same_eyes(sf, pf) {
                    return false;
                }
            }
        } else {
            if seat_tier == LookTier::None || (matches!(seat_tier, LookTier::CommandOnly) && (*restricted || !info.qwen_devin_runnable)) {
                return false;
            }
            let look = r.get("closed").and_then(|c| c.get("look"));
            let closer = look
                .and_then(|l| l.get("by"))
                .and_then(Value::as_str)
                .or_else(|| r.get("closed").and_then(|c| c.get("by")).and_then(Value::as_str))
                .unwrap_or("");
            let closer_fam = look.and_then(|l| l.get("family")).and_then(Value::as_str).unwrap_or("");
            if closer_fam.is_empty() || fleetd_infra::seatfamily::same_eyes(sf, closer_fam) {
                return false;
            }
            if !closer.is_empty()
                && fleetd_bones::seat_passes::lifecycle::same_seat(closer, &seat.name, seat_aliases)
            {
                return false;
            }
        }
        if let Some(row_owner) = owner(r) {
            if fleetd_bones::seat_passes::lifecycle::same_seat(row_owner, &seat.name, seat_aliases) {
                return false;
            }
            if let Some(owner_fam) = seat_fams.get(&row_owner.to_ascii_lowercase()) {
                if fleetd_infra::seatfamily::same_eyes(sf, owner_fam) {
                    return false;
                }
            }
        }
        true
    };
    let already_tried = |seat_name: &str, id: &str| -> bool {
        look_tries.get(id).is_some_and(|t| {
            t.seats.iter().any(|prev| fleetd_bones::seat_passes::lifecycle::same_seat(prev, seat_name, seat_aliases))
        })
    };
    loop {
        let mut any = false;
        for (seat, seat_pkey, seat_tier, exp) in &look_free {
            let pass_got = sent_this_pass.get(seat.name.as_str()).copied().unwrap_or(0);
            if pass_got >= looks_per_seat {
                continue;
            }
            let seat_held = held_by_seat.get(seat.name.as_str()).copied().unwrap_or(0);
            let can_take = |item: &&(&Value, String, bool, bool, f64, LookInfo)| -> bool {
                let id = row_id(item.0);
                if used_looks.contains(id) || !base_eligible(seat, seat_pkey, *seat_tier, *exp, item) {
                    return false;
                }
                if item.3 && item.0.as_object().is_some_and(|map| !fleetd_tasks::close_proposal::is_restricted_look(map, owners)) {
                    let first = responders.get(item.1.as_str()).into_iter().flatten().find(|name| {
                        look_free.iter().any(|(other, opkey, otier, oexp)| {
                            fleetd_bones::seat_passes::lifecycle::same_seat(&other.name, name, seat_aliases)
                                && other.family.as_deref().is_some_and(|f| !f.trim().eq_ignore_ascii_case(fleetd_infra::seatfamily::UNKNOWN_WORD) && f.trim() != "?")
                                && sent_this_pass.get(other.name.as_str()).copied().unwrap_or(0) < looks_per_seat
                                && held_by_seat.get(other.name.as_str()).copied().unwrap_or(0) < looks_per_seat
                                && !already_tried(&other.name, id)
                                && base_eligible(other, opkey, *otier, *oexp, item)
                        })
                    });
                    if let Some(name) = first {
                        return fleetd_bones::seat_passes::lifecycle::same_seat(&seat.name, name, seat_aliases)
                            && seat_held < looks_per_seat && !already_tried(&seat.name, id);
                    }
                }
                if item.3 {
                    let wants_expert = exp.is_none();
                    let wants_area = exp.is_some() && !area_matches(*exp, item.0);
                    if wants_expert || wants_area {
                        let better_peer = look_free.iter().any(|(other, opkey, otier, oexp)| {
                            !fleetd_bones::seat_passes::lifecycle::same_seat(&other.name, &seat.name, seat_aliases)
                                && sent_this_pass.get(other.name.as_str()).copied().unwrap_or(0) < looks_per_seat
                                && held_by_seat.get(other.name.as_str()).copied().unwrap_or(0) < looks_per_seat
                                && !already_tried(&other.name, id)
                                && if wants_expert { oexp.is_some() } else { area_matches(*oexp, item.0) }
                                && base_eligible(other, opkey, *otier, *oexp, item)
                        });
                        if better_peer {
                            return false;
                        }
                    }
                }
                seat_held < looks_per_seat && (!already_tried(&seat.name, id) || !item.2 && !look_free.iter().any(|(other, opkey, otier, oexp)| {
                    !already_tried(&other.name, id)
                        && sent_this_pass.get(other.name.as_str()).copied().unwrap_or(0) < looks_per_seat
                        && held_by_seat.get(other.name.as_str()).copied().unwrap_or(0) < looks_per_seat
                        && base_eligible(other, opkey, *otier, *oexp, item)
                }))
            };
            let peer_cmd_open = matches!(seat_tier, LookTier::FirstRank)
                && look_free.iter().any(|(other, opkey, otier, _)| {
                    matches!(otier, LookTier::CommandOnly)
                        && opkey == seat_pkey
                        && sent_this_pass.get(other.name.as_str()).copied().unwrap_or(0) < looks_per_seat
                        && held_by_seat.get(other.name.as_str()).copied().unwrap_or(0) < looks_per_seat
                });
            let pick = if peer_cmd_open {
                look_queue
                    .iter()
                    .find(|item| (item.2 || !item.5.qwen_devin_runnable) && can_take(item))
                    .or_else(|| look_queue.iter().find(|item| can_take(item)))
            } else {
                look_queue.iter().find(|item| can_take(item))
            };
            let Some((row, _, _, is_proposal, _, info)) = pick else { continue };
            let id = row_id(row).to_owned();
            let (closer, claimed_seen, event) = if *is_proposal {
                let by = row["close_proposal"]["by"].as_str().unwrap_or("another seat").to_owned();
                let seen = row["close_proposal"]["reason"].as_str().map(|r| compact_text(r, 220)).unwrap_or_else(|| info.claimed_seen.clone());
                let why = row["close_proposal"]["wait_reason"].as_str().map(str::to_owned);
                (by, seen, why)
            } else {
                let by = row
                    .get("closed")
                    .and_then(|c| c.get("look"))
                    .and_then(|l| l.get("by"))
                    .and_then(Value::as_str)
                    .or_else(|| row.get("closed").and_then(|c| c.get("by")).and_then(Value::as_str))
                    .unwrap_or("another seat")
                    .to_owned();
                let ev = row.as_object().and_then(fleetd_tasks::close_proposal::look_event).map(str::to_owned);
                (by, info.claimed_seen.clone(), ev)
            };
            used_looks.insert(id.clone());
            out.look_pairs.push(LookPair {
                seat: seat.name.clone(),
                project: seat.project.clone(),
                id,
                closer: now_named(seat_aliases, &closer),
                claimed_seen,
                command: info.command.clone(),
                event,
                proposal: *is_proposal,
            });
            *sent_this_pass.entry(seat.name.as_str()).or_default() += 1;
            *held_by_seat.entry(seat.name.as_str()).or_default() += 1;
            any = true;
        }
        if !any {
            break;
        }
    }
    out.nobody_free = look_queue.iter().filter_map(|item| {
        let id = row_id(item.0);
        (!used_looks.contains(id) && (look_tries.contains_key(id) || item.3)).then(|| id.to_owned())
    }).collect();
    out
}

/// A name a row or a look try holds, as its agent is called today (the rename lineage, `record::current_names`).
pub(super) fn now_named(renamed: &BTreeMap<String, String>, name: &str) -> String {
    renamed.get(&name.to_lowercase()).map_or_else(|| name.to_owned(), Clone::clone)
}
