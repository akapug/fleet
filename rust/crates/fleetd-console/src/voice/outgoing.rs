//! Orders and asks going out: to whom, in which words, and what he hears of it.

use super::answers::{deliver_room_reply_talk, say_unanswered, LineNotice, ReplyStyle};
use super::briefing::LiveDigest;
use super::call_record::{ItemState, Line, TurnSource};
use super::call_sheet::CallSheetStore;
use super::front::FrontRuntime;
use super::his_words::{
    classify_pass_policy, hands_to_him, hand_on, is_his_subject, is_hold_phrase, is_pure_small_talk, named_in, only_praises, points_back,
    redirects_to, tells_a_fault, wants_it_handed_on, wishes_for_the_voice, HandOn, PassPolicy,
};
use super::line::{line_of, seat_rests};
use super::look_rounds::reaches_him;
use super::lookups::{match_active_agent_name, LookResult};
use super::parser::{AskCmd, PassCmd};
use super::projects::{
    discover_projects, match_project_name, spoken_project_name, spoken_seat_label, suggest_seat_by_sound, ProjectMatch,
};
use super::prompt::talk_prefix;
use super::say::{append_front_reply_or_dm, append_triage_ledger, say_front, say_front_spoken, say_without_model, PLAIN_FAILURE_LINE};
use super::settings::FrontConfig;
use super::text::{clean_spoken, single_line};
use super::told_by_code::asks_for_overall_report;
use fleetd_chat::post::{post as chat_post, reply as chat_reply, PostOptions};
use fleetd_chat::store::{slug, ChatStore};
use std::sync::atomic::Ordering;
use std::sync::Mutex;
use std::time::Instant;

pub(super) const DUPLICATE_ORDER_WINDOW_MS: u64 = 60_000;

/// The addressee of a fault he tells of, until its keeper is known.
pub(super) const FAULT: &str = "fault";

#[derive(Clone, Debug)]
pub(super) struct ResolvedRoute {
    room: String,
    pub(super) target: Option<String>,
    cc: Vec<String>,
    pub(super) lead: Option<String>,
    pub(super) fallback: bool,
    pub(super) clarification: Option<String>,
    pub(super) known_project: Option<String>,
    /// Why the lead was asked in the place of the one he named: "harbor has no lead I can reach".
    pub(super) stand_in: Option<String>,
}

/// What an agent is given of him, word for word: this turn and, when it only points back ("yes, that", "ask him about it"),
/// what he said before it. The voice's own summary never goes with it: it named a subject he had not said.
pub(super) struct HisWords {
    pub(super) now: String,
    /// Oldest first.
    pub(super) before: Vec<String>,
    /// The fault he tells of, in his words: it goes to the keeper of that part.
    pub(super) fault: Option<String>,
    /// The question he hears behind "The lead has it.", when he words what he wants as a wish under the challenging tone.
    pub(super) asked_back: Option<String>,
    /// What the model said itself of the fault he tells: he hears it behind who has it.
    pub(super) beside: Option<String>,
    /// The row this is an addition to: he answers what he was asked back on it.
    pub(super) adds_to: Option<String>,
    /// Which way all of these words came in.
    pub(super) via: TurnSource,
    /// The agent he speaks to on a straight line: these words are for it alone.
    pub(super) line: Option<Line>,
    /// He wants to be told later, which the voice can not do: the lead gets that said beside his words.
    pub(super) back: bool,
    /// Whom he names to get what he said before: it goes to that one, with those words.
    pub(super) to: Option<String>,
}

impl HisWords {
    pub(super) fn of(call: &Mutex<CallSheetStore>, digest: &LiveDigest, now: &str, receivers: &[String]) -> Self {
        let said_before = call.lock().unwrap_or_else(|e| e.into_inner()).he_said_before(&digest.ask_id, digest.via);
        let mut before: Vec<String> = Vec::new();
        let to = redirects_to(now, receivers);
        if to.is_some() || points_back(now, receivers) {
            let norm = format!(" {} ", crate::voice::text::normalize_sentence(now));
            let several = [" both ", " those ", " these ", " issues ", " bugs ", " problems ", " passing them ", " pass them "].iter().any(|w| norm.contains(w));
            before = said_before
                .into_iter()
                .filter(|t| !is_pure_small_talk(t) && !is_hold_phrase(t) && !points_back(t, receivers) && redirects_to(t, receivers).is_none())
                .take(if several { 2 } else { 1 })
                .collect();
            before.reverse();
        }
        let told: Vec<&str> = before.iter().map(String::as_str).filter(|t| tells_a_fault(t)).collect();
        let unnamed = ["right", "appropriate", "proper", "correct"].iter().any(|w| crate::voice::text::normalize_sentence(now).split(' ').any(|said| said == *w));
        let fault = match (hand_on(now, receivers), classify_pass_policy(now, receivers)) {
            _ if to.is_some() => None,
            (HandOn::No, PassPolicy::FrontQuestion) if tells_a_fault(now) => Some(now.to_owned()),
            // "Pass that on to the right person": whoever keeps it.
            (HandOn::Order, PassPolicy::OwnerPass) if !told.is_empty() && unnamed => Some(told.join(" ")),
            (HandOn::No, PassPolicy::FrontQuestion) if !told.is_empty() && wants_it_handed_on(now) => Some(told.join(" ")),
            _ => None,
        };
        Self { now: now.to_owned(), before, fault, asked_back: None, beside: None, adds_to: None, via: digest.via, line: None, back: false, to }
    }

    /// The words that carry the subject.
    pub(super) fn subject(&self) -> &str {
        self.before.last().unwrap_or(&self.now)
    }

    /// `He said: "..." Then: "..."`
    pub(super) fn quoted(&self) -> String {
        if self.adds_to.is_some() {
            let by = if self.via == TurnSource::Phone { " by phone" } else { "" };
            return format!("He was asked back on this and adds{by}: \"{}\"", self.now);
        }
        let turns: Vec<String> = self.before.iter().chain([&self.now]).map(|t| format!("\"{t}\"")).collect();
        format!("{}: {}", self.via.he_said(), turns.join(" Then: "))
    }

    /// The voice's row to an agent about it: in the thread of the row it adds to, else on its own.
    fn post(&self, store: &ChatStore, room: &str, from: &str, text: &str, opts: &PostOptions) -> fleetd_chat::Result<fleetd_chat::types::ChatRow> {
        match &self.adds_to {
            Some(row) => chat_reply(store, room, from, row, text, opts),
            None => chat_post(store, room, from, text, opts),
        }
    }

    /// The voice's one line about it, unless it is about something he did not name.
    fn summary(&self, line: &str) -> String {
        let his: Vec<&str> = self.before.iter().chain([&self.now]).map(String::as_str).collect();
        let line = single_line(&line.replace('@', ""));
        if line.is_empty() || !is_his_subject(&line, &his) { String::new() } else { line }
    }
}

/// Who keeps the part a fault is about ([`fleetd_seats::realms`], what `fleet expert who` answers), and why; None when nobody
/// claims it, two do, or the keeper can not answer now: then it is the lead's.
fn keeper_of_fault(store: &ChatStore, fault: &str) -> Option<(String, String)> {
    // What he hears is the sound of the voice; the page and its call button are the console's.
    const HEARD: &[&str] = &[
        " sound ", " sounds ", " hear ", " ear ", " ears ", " earbud ", " earbuds ", " headphones ", " speaker ", " audio ", " loud ", " quiet ", " volume ", " microphone ", " echo ",
        " your voice ",
    ];
    const SHOWN: &[&str] = &[" button ", " buttons ", " page ", " window ", " screen ", " start call ", " end call "];
    let norm = format!(" {} ", crate::voice::text::normalize_sentence(fault));
    let says = |any: &[&str]| any.iter().any(|w| norm.contains(w));
    // A sound fault asks for that alone: another word of the sentence does not pull it to the call's page.
    let heard = says(HEARD);
    // Beside another part's word they name the part's page ("the kettle page"); alone, another's claim on them is no hit.
    let ask = if heard {
        "sound voice speech".to_owned()
    } else if says(SHOWN) {
        norm.split(' ').filter(|w| !SHOWN.iter().any(|s| s.trim() == *w)).collect::<Vec<_>>().join(" ")
    } else {
        format!("{fault} ")
    };
    let now = fleetd_infra::time::now_epoch();
    let realms = fleetd_seats::realms::Realms {
        global: store.fleet_global(), state_root: &store.global_dir, chat_dir: Some(&store.chat_dir), setting: &|_| None, now,
    };
    let claims = realms.claims();
    let mut kept = realms.keeper(&claims, &ask, None);
    // Its own words find a part of another first: "the kettle page" is the kettle's.
    if !heard && says(SHOWN) && !matches!(kept, fleetd_seats::realms::Keeper::One { .. }) {
        kept = realms.keeper(&claims, "console page", None);
    }
    match kept {
        fleetd_seats::realms::Keeper::One { seat, why } => {
            let rests = fleetd_seats::wake::policy::rests(&fleetd_seats::wake::read::rest_record(store.fleet_global(), &seat), now);
            if rests { return None; }
            fleetd_seats::lead::reached(store.fleet_global(), Some(&store.chat_dir), &seat, now).map(|live| (live, why))
        }
        _ => None,
    }
}

/// Whom "him" means: whoever his last words named, else her last answer, else his words before. One word of a name ("land") counts
/// only where he hands something on. The inner None: nobody. None: he says no "him".
pub(super) fn whom_he_means(rt: &FrontRuntime, cfg: &FrontConfig, digest: &LiveDigest, words: &str, receivers: &[String]) -> Option<Option<String>> {
    if !hands_to_him(words, receivers) {
        return None;
    }
    let others: Vec<String> = receivers.iter().filter(|r| !r.eq_ignore_ascii_case(&cfg.seat)).cloned().collect();
    let call = rt.call.lock().unwrap_or_else(|e| e.into_inner());
    let mut said = call.he_said_before(&digest.ask_id, digest.via);
    said.insert(said.len().min(1), call.last_spoken().unwrap_or_default());
    let whole = |name: &str| name == "lead" || name.contains(' ') || others.iter().any(|r| r.eq_ignore_ascii_case(name));
    Some(said.iter().find_map(|t| named_in(t, &others).filter(|name| whole(name) || hand_on(t, &others) != HandOn::No)))
}

/// Resolve `@pass` (Contract §5):
/// - Strictly matches active non-resting seats in the routing table / roster (including phonetic
///   mishearings like `"arbor neon"` -> `"harbor-neon"`, `"LeadClaud"` -> `"lead-claude-next"`),
///   never nonexistent names like `"fleet-demogc-expert"`.
/// - ONE agent; NO `cc` unless the owner explicitly named a second active non-resting agent in
///   his own utterance! Never cc a resting seat or another project's seat without his naming it.
pub(super) fn resolve_talk_pass(
    store: &ChatStore,
    cfg: &FrontConfig,
    digest: &LiveDigest,
    utterance: &str,
    requested: &str,
) -> Result<ResolvedRoute, String> {
    let room = require_forward_room(store, &cfg.room)?;
    let (roster, _) = fleetd_chat::roster::roster_checked(store);
    let lead = resolve_lead(store, cfg, &room);
    let active_not_resting = |seat: &str| !seat_rests(store, seat);

    // Valid seats are ALL active rostered seats (plus routing-table seats and configured lead) so
    // an agent's own name is always checked FIRST before falling back to projects.
    let mut valid_seats: Vec<String> = digest
        .routing_seat_names()
        .into_iter()
        .filter(|s| {
            roster.keys().any(|k| k.eq_ignore_ascii_case(s))
                || lead.as_deref().is_some_and(|l| l.eq_ignore_ascii_case(s))
        })
        .collect();
    for seat in roster.keys() {
        if !seat.eq_ignore_ascii_case(&cfg.seat)
            && !valid_seats.iter().any(|v| v.eq_ignore_ascii_case(seat))
        {
            valid_seats.push(seat.clone());
        }
    }

    let req_trim = requested.trim().trim_start_matches('@');
    let req_lower = req_trim.to_ascii_lowercase();
    let wants_lead = req_trim.is_empty()
        || matches!(req_lower.as_str(), "lead" | "the lead" | "fleet lead" | "the fleet lead")
        || lead.as_deref().is_some_and(|l| l.eq_ignore_ascii_case(req_trim));

    let mut clarification: Option<String> = None;
    let mut known_project: Option<String> = None;
    let mut stand_in: Option<String> = None;
    let matched = if wants_lead {
        lead.clone()
    } else if let Some(seat) = match_active_agent_name(store, req_trim, Some(&valid_seats))
        .filter(|s| valid_seats.iter().any(|v| v.eq_ignore_ascii_case(s)))
    {
        if active_not_resting(&seat) {
            Some(seat)
        } else {
            // Who rests is our own business: he hears who has it.
            stand_in = Some(format!("{} can not answer now", spoken_seat_label(store, &cfg.lead, &seat)));
            None
        }
    } else {
        // Also allow a project name in target slot (Contract §0d #1, Fault A & H), resolving to its non-resting lead.
        // If a registered active project has no separate rostered lead seat, route through the fleet lead
        // without falsely claiming the project is unknown!
        let projects = discover_projects(store, &cfg.lead);
        match match_project_name(&projects, req_trim) {
            ProjectMatch::Found(proj) => {
                let spoken = spoken_project_name(&proj);
                let own = projects.get(&proj).and_then(|p| {
                    p.leads.iter().find(|s| valid_seats.iter().any(|v| v.eq_ignore_ascii_case(s)) && active_not_resting(s)).cloned()
                });
                if own.is_none() && !spoken.eq_ignore_ascii_case("fleet") {
                    stand_in = Some(format!("{spoken} has no lead I can reach"));
                }
                known_project = Some(spoken);
                own.or_else(|| lead.clone())
            }
            m @ (ProjectMatch::Ambiguous(_) | ProjectMatch::Maybe(_)) => {
                clarification = m.clarification();
                None
            }
            ProjectMatch::All | ProjectMatch::Unknown(_) => {
                clarification = suggest_seat_by_sound(req_trim, &valid_seats);
                None
            }
        }
    };

    let fallback = matched.is_none();
    let target = if fallback { lead.clone() } else { matched };

    // CC ONLY if the owner explicitly named a second active, non-resting seat in his own utterance!
    let mut cc = Vec::new();
    let utt_lower = utterance.to_ascii_lowercase();
    for seat in &valid_seats {
        if target.as_deref().is_some_and(|t| t.eq_ignore_ascii_case(seat)) {
            continue;
        }
        if !active_not_resting(seat) {
            continue;
        }
        if utt_lower.contains(&seat.to_ascii_lowercase()) {
            cc.push(seat.clone());
            if cc.len() >= 2 {
                break;
            }
        }
    }

    Ok(ResolvedRoute { room, target, cc, lead, fallback, clarification, known_project, stand_in })
}

#[allow(clippy::too_many_arguments)]
pub(super) fn execute_talk_asks(
    store: &ChatStore,
    owner_name: &str,
    his: &HisWords,
    digest: &LiveDigest,
    cfg: &FrontConfig,
    rt: &FrontRuntime,
    my_seq: u64,
    started: Instant,
    row1_ms: &mut Option<u64>,
    held_ask_sentences: &[String],
    system_prefix: &str,
    briefing_block: &str,
    asks: &[AskCmd],
    look_records: &[LookResult],
    spoken_log: &mut Vec<String>,
    cut_log: &[String],
) {
    digest.said_to_her();
    let utterance = his.now.as_str();
    let mut posted: Vec<(String, String, String, String, usize)> = Vec::new();
    let mut failed_any = false;
    let mut fallback_targets: Vec<String> = Vec::new();
    for cmd in asks {
        let resolved = match resolve_talk_pass(store, cfg, digest, utterance, &cmd.target) {
            Ok(dest) => dest,
            Err(why) => {
                failed_any = true;
                let msg = format!("I could not ask {}: {why}.", cmd.target);
                say_front_spoken(store, cfg, digest, rt, started, row1_ms, spoken_log, &msg);
                continue;
            }
        };
        if let Some(why) = &resolved.stand_in {
            fallback_targets.push(why.clone());
        } else if resolved.fallback {
            if let Some(clarify) = resolved.clarification.as_deref() {
                failed_any = true;
                spoken_log.push(clarify.to_owned());
                if say_front(store, cfg, digest, rt, clarify) && row1_ms.is_none() {
                    *row1_ms = Some(started.elapsed().as_millis() as u64);
                }
                continue;
            }
            let req = cmd.target.trim().trim_start_matches('@');
            if !req.is_empty() && !req.eq_ignore_ascii_case("lead") {
                fallback_targets.push(format!("I do not know {req}"));
            }
        }
        let target_seat = resolved.target.as_deref().unwrap_or("lead");
        // Item (11): strip '@' from the model's own question words so an "@seat" inside it never wakes another seat.
        let summary = his.summary(&cmd.question);
        let clean_q = if summary.is_empty() { his.subject().to_owned() } else { summary.clone() };
        let proj_note = resolved
            .known_project
            .as_deref()
            .map(|p| format!(" about {p}"))
            .unwrap_or_default();
        let text = quoted_row(target_seat, his, "question only, not an order of his");
        let opts = PostOptions { origin: Some("voice-front".into()), ..Default::default() };
        match his.post(store, &resolved.room, &cfg.seat, &text, &opts) {
            Ok(row) => {
                let sheet_about = if let Some(ref p) = resolved.known_project {
                    format!("{p}: {clean_q}")
                } else {
                    clean_q.clone()
                };
                let item_num = rt.call.lock().unwrap_or_else(|e| e.into_inner()).add_item(
                    &sheet_about,
                    &format!("asked {target_seat}{proj_note}: {clean_q}"),
                    "",
                    &digest.ask_id,
                    row.id.clone(),
                );
                if let Some(fid) = row.id.filter(|s| !s.is_empty()) {
                    posted.push((resolved.room, fid, target_seat.to_owned(), sheet_about, item_num));
                }
            }
            Err(e) => {
                failed_any = true;
                let msg = format!("I could not ask {target_seat} in #{}: {e}.", resolved.room);
                say_front_spoken(store, cfg, digest, rt, started, row1_ms, spoken_log, &msg);
            }
        }
    }

    // Contract §0e #2 & Item (2): flush held "I asked..." sentences ONLY if rows posted AND the
    // requested addressee matched (on fallback to lead, tell him truthfully who was asked).
    if !posted.is_empty() {
        if !fallback_targets.is_empty() {
            let others = if posted.len() > fallback_targets.len() { " The other question is out." } else { "" };
            let msg = format!("{}, so I asked the lead.{others}", fallback_targets.join(", and "));
            say_front_spoken(store, cfg, digest, rt, started, row1_ms, spoken_log, &msg);
        } else if !held_ask_sentences.is_empty() {
            let spoken = held_ask_sentences.join(" ");
            say_front_spoken(store, cfg, digest, rt, started, row1_ms, spoken_log, &spoken);
        }
    } else if !failed_any && row1_ms.is_none() {
        let msg = "I could not post that question just now.";
        spoken_log.push(msg.to_owned());
        if append_front_reply_or_dm(store, &cfg.seat, &digest.ask_id, msg).is_ok() {
            *row1_ms = Some(started.elapsed().as_millis() as u64);
        }
    }

    let elapsed_ms = started.elapsed().as_millis() as u64;
    append_triage_ledger(
        store,
        &digest.ask_id,
        posted.first().map(|(_, fid, ..)| fid.as_str()),
        utterance,
        posted.first().map(|(_, _, t, ..)| t.as_str()).unwrap_or(""),
        &[],
        Some(0.9),
        false,
        "talk @ask question",
        elapsed_ms,
        row1_ms.unwrap_or(elapsed_ms),
        look_records,
        &spoken_log.join(" "),
        &cut_log.join(" "),
    );

    if posted.is_empty() {
        return;
    }
    watch_all(store, owner_name, posted, my_seq, system_prefix, briefing_block, cfg, rt, asks_for_overall_report(utterance));
}

/// Watches the rows that are out, side by side: (room, row, seat, what it is about, item). Each reply goes back to the model, which
/// gives nothing on (no @pass, no @ask).
#[allow(clippy::too_many_arguments)]
fn watch_all(store: &ChatStore, owner_name: &str, posted: Vec<(String, String, String, String, usize)>, my_seq: u64, system_prefix: &str, briefing_block: &str, cfg: &FrontConfig, rt: &FrontRuntime, report: bool) {
    let silent = std::thread::scope(|scope| {
        let watches: Vec<_> = posted
            .into_iter()
            .map(|(room, fid, _, about, item)| {
                scope.spawn(move || deliver_room_reply_talk(store, &room, &fid, owner_name, &about, item, my_seq, system_prefix, briefing_block, cfg, rt, ReplyStyle::Ordinary { report }))
            })
            .collect();
        watches.into_iter().filter_map(|watch| watch.join().ok().flatten()).collect()
    });
    say_unanswered(store, cfg, rt, silent);
}

/// The voice's own row to an agent: his words quoted, and what they are.
fn quoted_row(seat: &str, his: &HisWords, what: &str) -> String {
    let mention = if seat.is_empty() { String::new() } else { format!("@{seat} ") };
    format!("{mention}[ACT] voice-front, on the line with the owner. {} ({what}).", his.quoted())
}

/// His order, word for word; what he pointed back to stands behind it.
fn order_row(seat: Option<&str>, cc: &[String], his: &HisWords) -> String {
    let before = if his.before.is_empty() { String::new() } else { format!(" (he had just said: \"{}\")", his.before.join("\" \"")) };
    format!("{}{before}{}", format_verbatim_forward(seat, cc, &his.now), if his.back { TELL_HIM_LATER } else { "" })
}

/// What a turn of the one loop may send of his: his words, never hers.
pub(super) struct Giving<'a> {
    pub(super) his: &'a HisWords,
    /// He orders it: the row stands in his name, word for word. Else it is hers and quotes him.
    pub(super) order: bool,
    pub(super) question: bool,
    /// He orders it or wants somebody asked: it goes out though she sends nothing.
    pub(super) must: bool,
    /// Whom his words name, for an order that she gives to nobody.
    pub(super) to: Option<String>,
    /// Why nothing goes out in this turn.
    pub(super) no: Option<&'static str>,
    /// Whether he only talks and wants nobody told: the small model's word, asked when she wants to send what he did not ask for.
    pub(super) only_talk: &'a dyn Fn() -> bool,
}

/// A row of his that is out, with the name he hears for who has it.
pub(super) struct Given {
    room: String,
    pub(super) row: String,
    pub(super) seat: String,
    pub(super) label: String,
    about: String,
    item: usize,
}

/// `fleet dm` of the one loop: his words of this turn go to `to` by the way of [`execute_talk_pass`] and [`execute_talk_asks`], with
/// their check of the room and of who can answer, their guard against the same order twice and their line on the sheet. What she
/// wrote herself is at most that line. -> what she reads of it.
#[allow(clippy::too_many_arguments)]
pub(super) fn give(store: &ChatStore, owner_name: &str, giving: &Giving, digest: &LiveDigest, cfg: &FrontConfig, rt: &FrontRuntime, to: &str, hers: &str, given: &mut Vec<Given>) -> Result<String, String> {
    if let Some(no) = giving.no {
        return Err(format!("not sent, and he need not hear that: {no}"));
    }
    let his = giving.his;
    if giving.to.is_none() && (giving.only_talk)() {
        return Err("not sent yet: he has not asked for it. Answer him, and ask him in the same breath whether the fleet lead should hear of it.".to_owned());
    }
    let route = resolve_talk_pass(store, cfg, digest, &his.now, his.to.as_deref().unwrap_or(to)).map_err(|why| format!("not sent: {why}."))?;
    let instead = match (route.stand_in, route.clarification) {
        (Some(why), _) => format!("{why}, so it went to the lead. "),
        (None, Some(which)) => return Err(format!("not sent: {which} Ask him that.")),
        (None, None) if route.fallback => return Err(format!("not sent: no agent is called {to}. Take a name from the list above, or lead for the fleet lead.")),
        (None, None) => String::new(),
    };
    let Some(seat) = route.target.filter(|seat| !seat.is_empty()) else { return Err("not sent: there is no lead.".to_owned()) };
    let label = spoken_seat_label(store, &cfg.lead, &seat);
    if given.iter().any(|one| one.seat == seat) {
        return Err(format!("{label} has it already."));
    }
    let call = || rt.call.lock().unwrap_or_else(|e| e.into_inner());
    // The same words to another agent are another order.
    let key = Some(crate::voice::call_record::order_key(&his.now, digest.via)).filter(|key| giving.order && !key.is_empty()).map(|key| format!("{seat}|{key}")).unwrap_or_default();
    if !call().reserve_order(&key, DUPLICATE_ORDER_WINDOW_MS) {
        return Err(format!("{label} has it already, since a moment ago."));
    }
    // She writes one row for each agent, so nobody is named beside it.
    let (from, text, origin) = if giving.order {
        (owner_name, order_row(Some(&seat), &[], his), digest.via.origin())
    } else {
        let what = if giving.question { "question only, not an order of his" } else { "passed on by the voice; what he wants stands in his words" };
        (cfg.seat.as_str(), quoted_row(&seat, his, what), digest.via.seat_origin())
    };
    let row = his.post(store, &route.room, from, &text, &PostOptions { origin: Some(origin.into()), ..Default::default() }).map_err(|e| {
        call().release_order(&key);
        format!("not sent: {e}.")
    })?;
    let row = row.id.unwrap_or_default();
    call().confirm_order(&key, &row);
    digest.said_to_her();
    let about = Some(his.summary(hers)).filter(|line| !line.is_empty()).unwrap_or_else(|| his.subject().to_owned());
    let item = call().add_item(&about, &format!("{} {seat}", if giving.order { "passed to" } else { "asked" }), "", &digest.ask_id, Some(row.clone()));
    // She sometimes reads it out as it stands, so it is said to him.
    let read = format!("sent: {label} has it, in your own words. {instead}You hear the answer when it comes.");
    given.push(Given { room: route.room, row, seat, label, about, item });
    Ok(read)
}

/// What the code gave on by itself stands in the talk of the one loop as her own command does. Without it she sent
/// the same once more when he said "go on".
fn stands_as_sent(rt: &FrontRuntime, cfg: &FrontConfig, digest: &LiveDigest, seat: &str, about: &str) {
    if cfg.one_loop {
        let line = format!("fleet dm {seat} '{}'", super::text::clip_chars(about, 60));
        rt.call.lock().unwrap_or_else(|e| e.into_inner()).note_runs(&digest.ask_id, vec![(line, format!("sent: {seat} has it, in your own words."))]);
    }
}

/// Waits for the answers to what [`give`] sent and reads them to him.
#[allow(clippy::too_many_arguments)]
pub(super) fn watch_given(store: &ChatStore, owner_name: &str, utterance: &str, given: Vec<Given>, spoken_names: &[String], digest: &LiveDigest, cfg: &FrontConfig, rt: &FrontRuntime, my_seq: u64) {
    let posted: Vec<_> = given.into_iter().filter(|one| !one.row.is_empty()).map(|one| (one.room, one.row, one.seat, one.about, one.item)).collect();
    if posted.is_empty() {
        return;
    }
    let (prefix, block) = {
        let call = rt.call.lock().unwrap_or_else(|e| e.into_inner());
        (talk_prefix(digest, &call, spoken_names, cfg.tone), call.status_now(digest))
    };
    watch_all(store, owner_name, posted, my_seq, &prefix, &block, cfg, rt, asks_for_overall_report(utterance));
}

const TELL_HIM_LATER: &str = " (voice-front: he wants to be told at that time or when that happens; reach him with a message to his phone, fleet notify push, or in his DM.)";

#[allow(clippy::too_many_arguments)]
pub(super) fn execute_talk_pass(
    store: &ChatStore,
    owner_name: &str,
    his: &HisWords,
    digest: &LiveDigest,
    cfg: &FrontConfig,
    rt: &FrontRuntime,
    my_seq: u64,
    started: Instant,
    row1_ms: &mut Option<u64>,
    held_ask_sentences: &[String],
    system_prefix: &str,
    briefing_block: &str,
    cmd: &PassCmd,
    look_records: &[LookResult],
    downgrade_to_front_question: bool,
    spoken_log: &mut Vec<String>,
    cut_log: &[String],
) {
    digest.said_to_her();
    let utterance = his.now.as_str();
    let summary = his.summary(&cmd.reason);
    let of_voice = his.line.is_none() && his.fault.is_none() && wishes_for_the_voice(utterance);
    let keeper = his.fault.as_deref().or(of_voice.then_some("your voice")).and_then(|part| keeper_of_fault(store, part));
    // The name he said holds over the model's.
    let wanted = his.to.as_deref().unwrap_or(if cmd.target == FAULT { "lead" } else { &cmd.target });
    // Said when what he wants to be told later could not be written down for anybody.
    let nobody = if his.back { " Nobody has it." } else { "" };
    let route = resolve_talk_pass(store, cfg, digest, utterance, wanted)
        .and_then(|route| if his.back && route.lead.is_none() { Err("there is no lead".to_owned()) } else { Ok(route) });
    let mut resolved = match route {
        Ok(dest) => dest,
        Err(why) => {
            let msg = format!("I could not forward that just now: {why}.{nobody}");
            say_front_spoken(store, cfg, digest, rt, started, row1_ms, spoken_log, &msg);
            let elapsed_ms = started.elapsed().as_millis() as u64;
            append_triage_ledger(
                store,
                &digest.ask_id,
                None,
                utterance,
                "",
                &[],
                None,
                true,
                &format!("route error: {why}"),
                elapsed_ms,
                row1_ms.unwrap_or(elapsed_ms),
                look_records,
                &spoken_log.join(" "),
                &cut_log.join(" "),
            );
            return;
        }
    };
    if let Some(line) = &his.line {
        // Nobody else gets what he says to this one, and a second name in it wakes nobody.
        resolved.cc.clear();
        if resolved.target.as_deref() != Some(line.seat.as_str()) || resolved.stand_in.is_some() || seat_rests(store, &line.seat) {
            let mut said = format!("{} can not answer now, and nothing was sent.", line.label);
            if line_of(rt, digest).as_ref() == Some(line) {
                rt.call.lock().unwrap_or_else(|e| e.into_inner()).set_line(None);
                said += " You are back with me.";
            }
            say_without_model(store, cfg, rt, digest, started, utterance, &said, "the agent on the line can not answer");
            return;
        }
    }
    if resolved.fallback {
        if let Some(clarify) = resolved.clarification.as_deref() {
            let clarify = format!("{clarify} Nothing is sent yet.");
            let clarify = clarify.as_str();
            spoken_log.push(clarify.to_owned());
            if say_front(store, cfg, digest, rt, clarify) && row1_ms.is_none() {
                *row1_ms = Some(started.elapsed().as_millis() as u64);
            }
            let elapsed_ms = started.elapsed().as_millis() as u64;
            append_triage_ledger(
                store,
                &digest.ask_id,
                None,
                utterance,
                "",
                &[],
                Some(0.5),
                true,
                "clarification needed",
                elapsed_ms,
                row1_ms.unwrap_or(elapsed_ms),
                look_records,
                &spoken_log.join(" "),
                &cut_log.join(" "),
            );
            return;
        }
    }
    let actual_target: Option<String> = if let Some((seat, _)) = &keeper {
        Some(seat.clone())
    } else if downgrade_to_front_question && his.to.is_none() {
        resolved.lead.clone().or_else(|| resolved.target.clone())
    } else {
        resolved.target.clone()
    };
    let norm_order = if downgrade_to_front_question {
        String::new()
    } else {
        // The same words to another agent are another order.
        let key = crate::voice::call_record::order_key(utterance, digest.via);
        his.line.as_ref().filter(|_| !key.is_empty()).map(|line| format!("{}|{key}", line.seat)).unwrap_or(key)
    };
    if !downgrade_to_front_question
        && !rt
            .call
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .reserve_order(&norm_order, DUPLICATE_ORDER_WINDOW_MS)
    {
        let msg = "That is already on its way.";
        say_front_spoken(store, cfg, digest, rt, started, row1_ms, spoken_log, msg);
        let elapsed_ms = started.elapsed().as_millis() as u64;
        append_triage_ledger(
            store,
            &digest.ask_id,
            None,
            utterance,
            actual_target.as_deref().unwrap_or(""),
            &[],
            Some(1.0),
            false,
            "duplicate order suppressed",
            elapsed_ms,
            row1_ms.unwrap_or(elapsed_ms),
            look_records,
            &spoken_log.join(" "),
            &cut_log.join(" "),
        );
        return;
    }
    let (sender, forwarded_text) = if downgrade_to_front_question {
        // Contract §0f + Item (11): downgraded non-order questions go to the lead in voice-front's
        // own name with the owner's sentence quoted, "not an order of his", and '@' stripped from
        // the model's reason so it cannot wake unintended seats.
        let what = match (&his.fault, &keeper) {
            (Some(_), Some((_, why))) => format!("a fault he tells, given to you as its keeper: {why}; "),
            (Some(_), None) => "a fault he tells; nobody who keeps that part was found, so hand it on; ".to_owned(),
            _ => String::new(),
        };
        (
            cfg.seat.as_str(),
            quoted_row(actual_target.as_deref().unwrap_or(""), his, &format!("{what}not an order of his")),
        )
    } else {
        (owner_name, order_row(actual_target.as_deref(), &resolved.cc, his))
    };
    let origin = if downgrade_to_front_question { digest.via.seat_origin() } else { digest.via.origin() };
    let opts = PostOptions { origin: Some(origin.into()), ..Default::default() };
    let row = match his.post(store, &resolved.room, sender, &forwarded_text, &opts) {
        Ok(row) => row,
        Err(e) => {
            if !downgrade_to_front_question {
                rt.call.lock().unwrap_or_else(|e| e.into_inner()).release_order(&norm_order);
            }
            // Contract §0e #2: posting failed -> say we could not send it, NEVER claim "I asked"!
            let msg = format!("I could not post that to #{}: {e}.{nobody}", resolved.room);
            say_front_spoken(store, cfg, digest, rt, started, row1_ms, spoken_log, &msg);
            let elapsed_ms = started.elapsed().as_millis() as u64;
            append_triage_ledger(
                store,
                &digest.ask_id,
                None,
                utterance,
                actual_target.as_deref().unwrap_or(""),
                &resolved.cc,
                None,
                true,
                &format!("post failed: {e}"),
                elapsed_ms,
                row1_ms.unwrap_or(elapsed_ms),
                look_records,
                &spoken_log.join(" "),
                &cut_log.join(" "),
            );
            return;
        }
    };
    rt.call.lock().unwrap_or_else(|e| e.into_inner()).confirm_order(&norm_order, row.id.as_deref().unwrap_or(""));

    // Item (2): addressee in the call sheet, spoken ack, and ledger MUST match the actual seat in the row!
    let actual_name = actual_target.as_deref().unwrap_or("lead");
    let req_clean = cmd.target.trim().trim_start_matches('@');
    let diverted_to_lead = resolved.fallback
        || resolved.stand_in.is_some()
        || (downgrade_to_front_question
            && resolved.target.as_deref() != actual_target.as_deref()
            && !req_clean.is_empty()
            && !req_clean.eq_ignore_ascii_case("lead"));
    let about = if summary.is_empty() { his.subject() } else { &summary };
    let item_num = rt.call.lock().unwrap_or_else(|e| e.into_inner()).add_item(
        about,
        &format!(
            "{} {actual_name}",
            if his.line.is_some() { "on the line with" } else if downgrade_to_front_question { "asked" } else { "passed to" }
        ),
        "",
        &digest.ask_id,
        row.id.clone(),
    );
    stands_as_sent(rt, cfg, digest, actual_name, about);
    // What he wants to be told later is given away, not out for an answer: no notice that none came. A reply is still read.
    if his.back {
        rt.call.lock().unwrap_or_else(|e| e.into_inner()).finish_item(item_num, ItemState::Told, None, "");
    }

    let mut notice = None;
    if his.fault.is_some() || his.asked_back.is_some() || of_voice {
        // One short sentence: who has it. Of a wish the question to him stands behind it, of a fault what she says of it herself.
        let msg = format!("{} has it. {}", spoken_seat_label(store, &cfg.lead, actual_name), his.asked_back.as_deref().unwrap_or(""));
        let msg = msg.trim_end().to_owned();
        say_front_spoken(store, cfg, digest, rt, started, row1_ms, spoken_log, &msg);
        let still_his_turn = || rt.turn_seq.load(Ordering::SeqCst) == my_seq && reaches_him(store, rt, digest)() && !rt.held_for_owner.0.lock().unwrap_or_else(|e| e.into_inner()).0;
        if let Some(hers) = his.beside.as_ref().filter(|_| still_his_turn()) {
            say_front_spoken(store, cfg, digest, rt, started, row1_ms, spoken_log, hers);
        }
    } else if diverted_to_lead && !req_clean.is_empty() && !req_clean.eq_ignore_ascii_case("lead") {
        let gave = if downgrade_to_front_question { "asked" } else { "passed it to" };
        let msg = if let Some(why) = &resolved.stand_in {
            format!("{why}, so I {gave} the lead.")
        } else if resolved.fallback {
            format!("I do not know {req_clean}, so I {gave} the lead.")
        } else {
            "I asked the lead.".to_owned()
        };
        say_front_spoken(store, cfg, digest, rt, started, row1_ms, spoken_log, &msg);
    } else if !held_ask_sentences.is_empty() {
        let spoken = held_ask_sentences.join(" ");
        let epoch = his.line.as_ref().map(|_| rt.call.lock().unwrap_or_else(|e| e.into_inner()).line_epoch);
        say_front_spoken(store, cfg, digest, rt, started, row1_ms, spoken_log, &spoken);
        if row1_ms.is_some() {
            notice = epoch.map(|epoch| LineNotice { sent: Instant::now(), epoch, turn: digest.ask_id.clone(), via: digest.via });
        }
    } else if row1_ms.is_none() {
        let ack_route = ResolvedRoute { target: actual_target.clone(), ..resolved.clone() };
        let ack = format_destination_ack(&ack_route, &summary, &format!("Asking {actual_name}."));
        say_front_spoken(store, cfg, digest, rt, started, row1_ms, spoken_log, &ack);
    }

    let elapsed_ms = started.elapsed().as_millis() as u64;
    append_triage_ledger(
        store,
        &digest.ask_id,
        row.id.as_deref(),
        utterance,
        actual_target.as_deref().unwrap_or(""),
        &resolved.cc,
        Some(if resolved.fallback { 0.5 } else { 0.9 }),
        resolved.fallback,
        &cmd.reason,
        elapsed_ms,
        row1_ms.unwrap_or(elapsed_ms),
        look_records,
        &spoken_log.join(" "),
        &cut_log.join(" "),
    );

    let Some(forwarded_id) = row.id.as_deref().filter(|s| !s.is_empty()) else {
        return;
    };
    let silent = deliver_room_reply_talk(
        store,
        &resolved.room,
        forwarded_id,
        owner_name,
        about,
        item_num,
        my_seq,
        system_prefix,
        briefing_block,
        cfg,
        rt,
        match &his.line {
            Some(line) => ReplyStyle::Line { seat: line.seat.clone(), notice },
            None => ReplyStyle::Ordinary { report: asks_for_overall_report(utterance) },
        },
    );
    say_unanswered(store, cfg, rt, silent.into_iter().collect());
}

#[allow(clippy::too_many_arguments)]
pub(super) fn talk_fallback_to_lead(
    store: &ChatStore,
    owner_name: &str,
    utterance: &str,
    digest: &LiveDigest,
    cfg: &FrontConfig,
    rt: &FrontRuntime,
    started: Instant,
    row1_ms: Option<u64>,
    reason: &str,
    already_spoke: bool,
) {
    digest.said_to_her();
    if rt.closing.load(Ordering::SeqCst) {
        return;
    }
    // Item (1): obey classify_pass_policy even when the model is late, busy, or cut!
    let mut receivers = digest.routing_seat_names();
    receivers.extend_from_slice(&rt.names.get(store, &cfg.lead).receivers);
    let his = HisWords::of(&rt.call, digest, utterance, &receivers);
    let policy = classify_pass_policy(utterance, &receivers);
    if policy == PassPolicy::Drop || policy == PassPolicy::FrontQuestion && only_praises(utterance) {
        let elapsed_ms = started.elapsed().as_millis() as u64;
        if is_hold_phrase(utterance) {
            let mut state = rt.held_for_owner.0.lock().unwrap_or_else(|e| e.into_inner());
            state.0 = true;
            rt.call.lock().unwrap_or_else(|e| e.into_inner()).mark_turn_quiet(&digest.ask_id);
            append_triage_ledger(
                store,
                &digest.ask_id,
                None,
                utterance,
                &cfg.seat,
                &[],
                None,
                true,
                "fallback hold phrase",
                elapsed_ms,
                row1_ms.unwrap_or(elapsed_ms),
                &[],
                "",
                "",
            );
            return;
        }
        let msg = PLAIN_FAILURE_LINE;
        say_front(store, cfg, digest, rt, msg);
        append_triage_ledger(
            store,
            &digest.ask_id,
            None,
            utterance,
            &cfg.seat,
            &[],
            None,
            true,
            &format!("fallback drop: {reason}"),
            elapsed_ms,
            row1_ms.unwrap_or(elapsed_ms),
            &[],
            msg,
            "",
        );
        return;
    }

    let him = his.to.clone().or_else(|| whom_he_means(rt, cfg, digest, utterance, &receivers).flatten().filter(|_| policy == PassPolicy::OwnerPass));
    let route = him.map_or_else(|| route_to_lead(store, cfg), |him| resolve_talk_pass(store, cfg, digest, utterance, &him));
    let resolved = match route {
        Ok(dest) => dest,
        Err(why) => {
            // Item (4): ALWAYS tell him when forwarding failed (even after "One moment.").
            let msg = format!("Could not forward your request: {why}.");
            say_front(store, cfg, digest, rt, &msg);
            let elapsed_ms = started.elapsed().as_millis() as u64;
            append_triage_ledger(
                store,
                &digest.ask_id,
                None,
                utterance,
                "",
                &[],
                None,
                true,
                &format!("fallback route error: {why}"),
                elapsed_ms,
                row1_ms.unwrap_or(elapsed_ms),
                &[],
                &msg,
                "",
            );
            return;
        }
    };
    let norm_order = if policy == PassPolicy::OwnerPass {
        crate::voice::call_record::order_key(utterance, digest.via)
    } else {
        String::new()
    };
    if policy == PassPolicy::OwnerPass
        && !rt
            .call
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .reserve_order(&norm_order, DUPLICATE_ORDER_WINDOW_MS)
    {
        let msg = "That is already on its way.";
        say_front(store, cfg, digest, rt, msg);
        let elapsed_ms = started.elapsed().as_millis() as u64;
        append_triage_ledger(
            store,
            &digest.ask_id,
            None,
            utterance,
            resolved.target.as_deref().unwrap_or(""),
            &[],
            Some(1.0),
            false,
            "duplicate order suppressed",
            elapsed_ms,
            row1_ms.unwrap_or(elapsed_ms),
            &[],
            msg,
            "",
        );
        return;
    }
    // `reason` may be a machine's error text: it goes to the ledger, never to him or to the lead.
    let no_answer = matches!(reason, "empty model reply" | "dropped json model output");
    let why = if no_answer { "my quick model gave no usable answer" } else { "my quick model did not answer in time" };
    let (sender, forwarded_text) = if policy == PassPolicy::OwnerPass {
        (
            owner_name,
            format_verbatim_forward(resolved.target.as_deref(), &resolved.cc, utterance),
        )
    } else {
        (cfg.seat.as_str(), quoted_row(resolved.target.as_deref().unwrap_or(""), &his, &format!("{why}; not an order of his")))
    };
    let origin = if policy == PassPolicy::OwnerPass { digest.via.origin() } else { digest.via.seat_origin() };
    let opts = PostOptions { origin: Some(origin.into()), ..Default::default() };
    let row = match chat_post(store, &resolved.room, sender, &forwarded_text, &opts) {
        Ok(row) => row,
        Err(e) => {
            if policy == PassPolicy::OwnerPass {
                rt.call.lock().unwrap_or_else(|e| e.into_inner()).release_order(&norm_order);
            }
            let msg = format!("Could not post to #{}: {e}.", resolved.room);
            say_front(store, cfg, digest, rt, &msg);
            let elapsed_ms = started.elapsed().as_millis() as u64;
            append_triage_ledger(
                store,
                &digest.ask_id,
                None,
                utterance,
                resolved.target.as_deref().unwrap_or(""),
                &resolved.cc,
                None,
                true,
                &format!("fallback post error: {e}"),
                elapsed_ms,
                row1_ms.unwrap_or(elapsed_ms),
                &[],
                &msg,
                "",
            );
            return;
        }
    };
    rt.call.lock().unwrap_or_else(|e| e.into_inner()).confirm_order(&norm_order, row.id.as_deref().unwrap_or(""));
    let ack = match resolved.target.as_deref().filter(|t| !t.is_empty()) {
        Some(target) => {
            let label = spoken_seat_label(store, &cfg.lead, target).replacen("The ", "the ", 1);
            if already_spoke || policy == PassPolicy::OwnerPass {
                format!("I passed that on to {label}.")
            } else if no_answer {
                format!("I have no answer to that, so I passed it on to {label}.")
            } else {
                format!("I could not answer that in time, so I passed it on to {label}.")
            }
        }
        None => format_destination_ack(&resolved, "", "Asking the lead."),
    };
    let elapsed_ms = started.elapsed().as_millis() as u64;
    append_triage_ledger(
        store,
        &digest.ask_id,
        row.id.as_deref(),
        utterance,
        resolved.target.as_deref().unwrap_or(""),
        &resolved.cc,
        None,
        true,
        reason,
        elapsed_ms,
        row1_ms.unwrap_or(elapsed_ms),
        &[],
        &ack,
        "",
    );
    say_front(store, cfg, digest, rt, &ack);
    let item_num = rt.call.lock().unwrap_or_else(|e| e.into_inner()).add_item(
        utterance,
        &format!(
            "{} {}",
            if policy == PassPolicy::OwnerPass { "passed to" } else { "asked" },
            resolved.target.as_deref().unwrap_or("lead")
        ),
        "",
        &digest.ask_id,
        row.id.clone(),
    );
    stands_as_sent(rt, cfg, digest, resolved.target.as_deref().unwrap_or("lead"), utterance);
    let Some(forwarded_id) = row.id.as_deref().filter(|s| !s.is_empty()) else {
        return;
    };
    let my_seq = rt.turn_seq.load(Ordering::SeqCst);
    let projects = rt.names.get(store, &cfg.lead);
    let (system_prefix, briefing_block) = {
        let call = rt.call.lock().unwrap_or_else(|e| e.into_inner());
        (talk_prefix(digest, &call, &projects.spoken, cfg.tone), call.status_now(digest))
    };
    let silent = deliver_room_reply_talk(
        store,
        &resolved.room,
        forwarded_id,
        owner_name,
        utterance,
        item_num,
        my_seq,
        &system_prefix,
        &briefing_block,
        cfg,
        rt,
        ReplyStyle::Ordinary { report: asks_for_overall_report(utterance) },
    );
    say_unanswered(store, cfg, rt, silent.into_iter().collect());
}

pub(super) fn resolve_lead(store: &ChatStore, cfg: &FrontConfig, room: &str) -> Option<String> {
    if !cfg.lead.is_empty() {
        return Some(cfg.lead.clone());
    }
    let now_s = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64());
    fleetd_seats::lead::room_lead(store.fleet_global(), Some(&store.chat_dir), room, now_s)
}

/// To the lead: nobody else was found for it.
fn route_to_lead(store: &ChatStore, cfg: &FrontConfig) -> Result<ResolvedRoute, String> {
    let room = require_forward_room(store, &cfg.room)?;
    let lead = resolve_lead(store, cfg, &room);
    Ok(ResolvedRoute { room, target: lead.clone(), cc: Vec::new(), lead, fallback: true, clarification: None, known_project: None, stand_in: None })
}

/// Fail closed when the configured forward room is empty, a DM lane, or does not exist — never
/// leak owner words into an unrelated room.
pub(super) fn require_forward_room(store: &ChatStore, configured: &str) -> Result<String, String> {
    let room_slug = slug(configured);
    if room_slug.is_empty() || room_slug.starts_with("dm-") {
        return Err(format!("console.voice_front_room '{}' is not a regular room", configured));
    }
    if !store.room_path(&room_slug).exists() {
        return Err(format!("room '#{room_slug}' does not exist"));
    }
    Ok(room_slug)
}

/// Format the forwarded room row so the primary seat + mandatory lead + valid `cc` seats wake
/// with `[ACT]` AND the owner's exact words are preserved verbatim.
fn format_verbatim_forward(target: Option<&str>, cc: &[String], utterance: &str) -> String {
    let cc_clause = if cc.is_empty() {
        String::new()
    } else {
        let mentions = cc.iter().map(|s| format!("@{s}")).collect::<Vec<_>>().join(", ");
        format!(" (cc {mentions})")
    };
    match target {
        Some(seat) if !seat.is_empty() => format!("@{seat} [ACT]{cc_clause} [voice] {utterance}"),
        _ => format!("[ACT]{cc_clause} [voice] {utterance}"),
    }
}

fn format_destination_ack(route: &ResolvedRoute, reason: &str, model_say: &str) -> String {
    let clean_reason = single_line(reason);
    let reason_suffix = if clean_reason.is_empty() {
        ".".to_owned()
    } else {
        format!(": {}.", clean_reason.trim_end_matches('.'))
    };
    let Some(target) = route.target.as_deref().filter(|s| !s.is_empty()) else {
        return format!("Posted to #{}. No lead was resolved.", route.room);
    };
    if route.fallback {
        // The model's acknowledgement may name the rejected destination.
        return clean_spoken(&format!("Asking {target} (fallback){reason_suffix}"), "Asking the lead.");
    }
    let is_lead = route.lead.as_deref().is_some_and(|l| l.eq_ignore_ascii_case(target));
    if is_lead && route.cc.is_empty() && clean_reason.is_empty() {
        return clean_spoken(model_say, "Asking the lead.");
    }
    let cc_part = if route.cc.is_empty() {
        String::new()
    } else {
        format!(" (cc {})", route.cc.join(", "))
    };
    clean_spoken(&format!("Sent to {target}{cc_part}{reason_suffix}"), &format!("Sent to {target}."))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::voice::tone::Tone;
    use fleetd_chat::settings::Settings as ChatSettings;
    use serde_json::json;

    // danger: reached-people: spoken name matches project instead of an agent's own name (e.g. gpu-ai-claude under cellar)
    #[test]
    fn spoken_agent_name_matches_before_project() {
        let root = std::env::temp_dir().join(format!("voice-agent-first-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let global = root.join("_global");
        let chat_dir = global.join("chat");
        std::fs::create_dir_all(global.join("seats")).unwrap();
        std::fs::create_dir_all(&chat_dir).unwrap();
        std::fs::write(chat_dir.join("alpha.jsonl"), "").unwrap();
        std::fs::write(
            chat_dir.join(".roster.json"),
            json!({
                "lead-seat": {"session": null, "sessions": [], "aliases": []},
                "cellar-claude": {"session": null, "sessions": [], "aliases": []},
                "gpu-ai-claude": {"session": null, "sessions": [], "aliases": []}
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            global.join("seats/cellar-claude.json"),
            json!({"seat": "cellar-claude", "project": "cellar", "role": "lead"}).to_string(),
        )
        .unwrap();
        std::fs::write(
            global.join("seats/gpu-ai-claude.json"),
            json!({"seat": "gpu-ai-claude", "project": "cellar", "role": "lead"}).to_string(),
        )
        .unwrap();
        std::fs::write(
            global.join("registry.json"),
            json!({"projects": {"cellar": {"name": "cellar", "status": "active", "team": {"members": [{"seat": "cellar-claude", "role": "lead"}]}}}}).to_string(),
        )
        .unwrap();
        let store = ChatStore::new(&chat_dir, &global);
        let cfg = FrontConfig {
            url: "http://127.0.0.1:9".into(),
            model: "qwenlocal".into(),
            seat: "voice-front".into(),
            room: "alpha".into(),
            lead: "lead-seat".into(),
            loop_md: String::new(),
            node_seat: String::new(),
            assistant_name: String::new(),
            timeout_s: 2.0,
            wait_s: 15.0,
            one_loop: false,
            tone: Tone::Plain,
        };
        let digest = LiveDigest {
            routing_table: vec![
                "lead-seat [lead]: fleet lead".into(),
                "cellar-claude [project-lead]: cellar".into(),
                "gpu-ai-claude [worker]: gpu inference".into(),
            ],
            ..Default::default()
        };
        for spoken in ["gpu ai", "gpu-ai", "the gpu AI lead"] {
            let route = resolve_talk_pass(&store, &cfg, &digest, "Ask the gpu AI lead.", spoken).unwrap();
            assert_eq!(route.target.as_deref(), Some("gpu-ai-claude"), "spoken={spoken} route={route:?}");
            assert!(!route.fallback, "spoken={spoken} route={route:?}");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    // danger: lost-data: his order goes to nobody, for an old record of an agent that is gone has the better name
    #[test]
    fn a_record_of_an_agent_that_is_gone_takes_no_order_from_the_one_on_the_roster() {
        let root = std::env::temp_dir().join(format!("voice-stale-record-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let global = root.join("_global");
        let chat_dir = global.join("chat");
        std::fs::create_dir_all(global.join("seats")).unwrap();
        std::fs::create_dir_all(&chat_dir).unwrap();
        std::fs::write(chat_dir.join("alpha.jsonl"), "").unwrap();
        let seat = json!({"session": null, "sessions": [], "aliases": []});
        std::fs::write(chat_dir.join(".roster.json"), json!({"lead-seat": seat, "orchard-claude-next": seat}).to_string()).unwrap();
        std::fs::write(global.join("seats/orchard-claude.json"), json!({"seat": "orchard-claude", "role": "lead"}).to_string()).unwrap();
        let store = ChatStore::new(&chat_dir, &global);
        std::fs::write(
            global.join("settings.json"),
            json!({"console.voice_front_url": "http://127.0.0.1:9", "console.voice_front_room": "alpha", "console.voice_front_lead": "lead-seat"}).to_string(),
        )
        .unwrap();
        let cfg = FrontConfig::read(&ChatSettings::new(&global));
        let route = resolve_talk_pass(&store, &cfg, &LiveDigest::default(), "Tell Orchard Claude to stop.", "Orchard Claude").unwrap();
        assert_eq!(route.target.as_deref(), Some("orchard-claude-next"), "{route:?}");
        // "The front" is no agent's name, and only a part of one.
        let agents = ["front-porch-qwen".to_owned(), "harbor-neon".to_owned()];
        assert_eq!(match_active_agent_name(&store, "the front", Some(&agents)), None);
        assert_eq!(match_active_agent_name(&store, "neon", Some(&agents)).as_deref(), Some("harbor-neon"));
        let _ = std::fs::remove_dir_all(&root);
    }
}
