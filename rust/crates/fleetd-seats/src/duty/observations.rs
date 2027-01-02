use super::*;

/// Default seconds one host pane list answers which panes wrote: the wall turns' 5 s look, so the two passes share one list.
const PANE_LIST_MAX_AGE_S: f64 = 5.0;

pub(super) struct SeatView { pub(super) seat: String, pub(super) record: Map<String, Value>, pub(super) state: &'static str, pub(super) reason: String }

/// Every seat's view: its record and the ONE verdict `fleet seat state` reads (`Facts::classify` over [`facts_of_with_proc`]), through [`SeatsDuty::seat_reads`]: one register read and one /proc census for all of them.
pub(super) fn views(duty: &SeatsDuty) -> Result<Vec<SeatView>, String> {
    duty.seat_views()
}

/// One resolved seat's view: the one verdict every seat surface reads.
fn view_of(seat: String, res: Result<Option<super::BoundRecord>, crate::Error>, census: &crate::census::Census, src: Sources<'_>, pass: &mut FactPass<'_>) -> SeatView {
    match res {
        Ok(Some((bound, record))) => {
            let verdict = shown_verdict(&seat, &bound, &record, census, src, pass);
            SeatView { seat, record, state: verdict.state, reason: verdict.reason }
        }
        Ok(None) => SeatView { seat, record: Map::new(), state: crate::state::UNKNOWN, reason: "no seat record".to_owned() },
        Err(err) => SeatView { seat, record: Map::new(), state: crate::state::UNKNOWN, reason: format!("its record did not read: {err}") },
    }
}

/// One seat's view for `fleet seat status <seat>` without reading the other ~176 seats' files.
pub(super) fn view_one(duty: &SeatsDuty, seat: &str) -> Result<Option<SeatView>, String> {
    let register = duty.register();
    let roster: std::cell::OnceCell<record::RosterView> = std::cell::OnceCell::new();
    let lineage: std::cell::OnceCell<Option<Map<String, Value>>> = std::cell::OnceCell::new();
    match duty.resolve_record_with_lineage(&register, seat, &roster, &lineage) {
        Ok(None) => Ok(None),
        Ok(Some((bound, record))) => {
            let census = duty.walk_census_cached();
            let live = crate::gather::LiveCache::default();
            let mut pass = FactPass::new(&duty.global_dir, &duty.state_root);
            let verdict = shown_verdict(seat, &bound, &record, &census, Sources { live: Some(&live), ..duty.sources() }, &mut pass);
            Ok(Some(SeatView { seat: seat.to_owned(), record, state: verdict.state, reason: verdict.reason }))
        }
        Err(err) => Ok(Some(SeatView {
            seat: seat.to_owned(),
            record: Map::new(),
            state: crate::state::UNKNOWN,
            reason: format!("its record did not read: {err}"),
        })),
    }
}

pub(crate) fn is_remote_node(record: &Map<String, Value>) -> bool {
    record
        .get("node")
        .and_then(Value::as_str)
        .is_some_and(|node| !node.is_empty() && node != "hub" && node != "local")
}

pub fn apply_interrupted_tail(global_dir: &Path, record: &Map<String, Value>, facts: &mut crate::state::Facts, fresh_tail: Option<&str>) {
    if fresh_tail.is_none() || is_remote_node(record) { return; }
    let Some(harness) = record.get("harness").and_then(Value::as_str).filter(|s| !s.is_empty()) else { return; };
    let patterns: Vec<String> = match read_setting(global_dir, crate::state::INTERRUPTED_KEY) {
        Some(Value::Array(items)) => items.into_iter().filter_map(|v| v.as_str().map(str::to_owned)).collect(),
        _ => crate::state::INTERRUPTED_DEFAULT_PATTERNS.iter().map(|s| (*s).to_owned()).collect(),
    };
    let within = match read_setting(global_dir, crate::state::INTERRUPTED_WITHIN_KEY) {
        Some(Value::Number(n)) => n.as_u64().unwrap_or(0) as usize,
        _ => crate::state::INTERRUPTED_DEFAULT_WITHIN,
    };
    let turn_why = facts.details.get("turn").map(String::as_str).unwrap_or("");
    if let Some(detail) = crate::state::interrupted_detail(harness, &facts.turn, turn_why, fresh_tail, &patterns, within) {
        facts.details.insert("interrupted".into(), detail);
    }
}

/// A seat's `program` fact, the one every seat surface reads (`seat state`, `seat where`, `seat list`, `chat seats`): a
/// process its own environ names, else a vendor process holding its session ([`crate::wake::boot::vendor_program`]),
/// else NotRunning. NotRunning is claimed only when the census completed and nothing of the seat is seen live
/// ([`seen_live`]); otherwise the fact is UNKNOWN naming why. Never Gone on a source that did not read.
/// Where one seat's facts are read: this duty's books, its chat store and the /proc its census walked.
/// `fact_settings`: the front's settings fold (None: the settings file alone); `live`: one walk's proxy-watch and
/// stated-usage memory shared by every seat's facts (None: each facts read keeps its own); `pane_tails`: the duty's
/// pane-tail memory (crate::panetail), held across reads and ticks, so a pane that did not write costs no host call.
#[derive(Clone, Copy)]
pub(super) struct Sources<'a> {
    global_dir: &'a Path,
    chat_dir: Option<&'a Path>,
    state_root: &'a Path,
    proc_root: &'a Path,
    fact_settings: Option<&'a (dyn crate::host::Settings + Send + Sync)>,
    live: Option<&'a crate::gather::LiveCache>,
    pane_tails: &'a std::sync::Mutex<crate::panetail::PaneTails>,
    pane_list_max_age_s: f64,
}

/// The seat tree's directory under the fleet global dir where seat launch scripts live.
pub(super) fn launch_tree_root(_global: &Path) -> PathBuf {
    PathBuf::from("seats")
}

fn program_fact(seat: &str, bound: &str, record: &Map<String, Value>, census: &crate::census::Census, src: Sources<'_>, pass: &mut FactPass<'_>, now: f64) -> (crate::Fact, Option<String>) {
    let Sources { chat_dir, proc_root, .. } = src;
    if let Some(n) = census.by_seat.get(bound).map(Vec::len).filter(|n| *n > 0) {
        return (crate::Fact::word(crate::state::RUNNING), Some(format!("{n} process(es) run under its name")));
    }
    let (prog, why) = crate::wake::boot::vendor_program(bound, record, census, proc_root);
    if prog.as_word() != Some(crate::state::NOT_RUNNING) { return (prog, why); }
    // A process under a former name of it may be its own (`Census::names_unproven`): UNKNOWN here as in crate::gather, never gone.
    if let Some(why) = census.names_unproven.get(bound) { return (crate::Fact::Unknown, Some(why.clone())); }
    if !census.complete() { return (crate::Fact::Unknown, Some(census_gap(census))); }
    if let Some(why) = census.unproven(bound) { return (crate::Fact::Unknown, Some(why)); }
    let ended = ended_process(proc_root, record);
    // A seat with no window beats in chat from inside its turn, so after every turn a beat stands that says nothing of
    // the next: its own process proven gone is the end of the turn.
    if crate::recipe::headless(record) && matches!(crate::wake::relaunch::process_gone(bound, record, census, proc_root), crate::wake::relaunch::ProcessGone::Gone) {
        return (prog, ended.map(|e| e.why).or(why));
    }
    match seen_live(seat, bound, census, chat_dir, proc_root, ended.as_ref(), pass, now) {
        None => (prog, ended.map(|e| e.why).or(why)),
        Some(evidence) => (crate::Fact::Unknown, Some(format!("no process runs under its name, but {evidence}, so it is not called dead"))),
    }
}

/// Why an incomplete census proves no absence, naming the first source that did not answer and its pid (`fleet who`'s
/// "SCAN INCOMPLETE" names the same), so a reader can find the process instead of a bare "did not complete".
fn census_gap(census: &crate::census::Census) -> String {
    match census.unreadable().first() {
        Some((source, why)) => format!("the process census did not complete ({source:?}: {why}), so no absence is claimed"),
        None => "the process census did not complete (a read was bounded or a pid unclassified), so no absence is claimed".to_owned(),
    }
}

/// The program fact of a name no register records (`programs`), judged on the canonical census first: a harness main under its name is RUNNING.
fn unrecorded_program(seat: &str, named: &Result<BTreeMap<String, Vec<i32>>, String>, census: &crate::census::Census, src: Sources<'_>, pass: &mut FactPass<'_>, now: f64) -> (crate::Fact, Option<String>) {
    let said = |why: Option<String>| Some(format!("no seat record; {}", why.unwrap_or_else(|| "no process carries its name and no unnamed harness may be it".into())));
    let (prog, why) = program_fact(seat, seat, &Map::new(), census, src, pass, now);
    if prog.as_word() != Some(crate::state::NOT_RUNNING) {
        return (prog, said(why));
    }
    match named {
        Err(e) => return (crate::Fact::Unknown, said(Some(format!("processes' own names would not read ({e})")))),
        Ok(m) => if let Some(pid) = m.get(seat).and_then(|p| p.first()) {
            return (crate::Fact::Unknown, said(Some(format!("process {pid} carries its name, but no harness main of it is proven"))));
        },
    }
    let vendor: Map<String, Value> = [("harness".to_owned(), json!("vendor-cli"))].into_iter().collect();
    let (prog, why) = program_fact(seat, seat, &vendor, census, src, pass, now);
    if prog.as_word() != Some(crate::state::NOT_RUNNING) {
        return (prog, said(why));
    }
    (crate::Fact::word(crate::state::NOT_RUNNING), said(None))
}

/// What contradicts "this seat's program is dead": a waiter of the seat running, a wait it ended inside `seats.rearm_listening_s`, or its chat presence beat inside `chat.roster_quiet_s`.
///
/// WHAT A DEAD SEAT LEAVES BEHIND IS NO SIGN OF LIFE. Once the record's own process is proven gone (`ended`), a
/// waiter whose parents are only shells and the service manager ([`orphaned`]) is what that process left, and a
/// chat beat counts only when it is newer than the look that found the process gone. A waiter below any other
/// program still speaks for the seat, as does a wait ended a moment ago.
#[allow(clippy::too_many_arguments)] // the seat's names, the sources its evidence is read from, its ended process and the clock
fn seen_live(seat: &str, bound: &str, census: &crate::census::Census, chat_dir: Option<&Path>, proc_root: &Path, ended: Option<&Ended>, pass: &mut FactPass<'_>, now: f64) -> Option<String> {
    let names = if bound == seat { &[seat][..] } else { &[seat, bound][..] };
    let left = |pid: i32| ended.is_some() && orphaned(proc_root, pid);
    if let Some(pid) = names.iter().filter_map(|name| census.waiters.get(*name)).flatten().find(|pid| !left(**pid)) {
        return Some(format!("a waiter of this seat is running (pid {pid})"));
    }
    if names.iter().filter_map(|name| census.waiters_unproven.get(*name)).flatten().any(|(pid, _)| !left(*pid)) {
        return unproven_waiter(census, seat, bound);
    }
    for name in names {
        match pass.rearm_gap(name, now) {
            Ok(Some((gap, _))) => return Some(format!("its last wait ended {} s ago", gap as i64)),
            Ok(None) => {}
            Err(e) => return Some(format!("the beacon registry could not be listed ({e})")),
        }
    }
    let dir = chat_dir?;
    let bar = pass.roster_quiet_s();
    // The chat store's presence beats (fleetd-chat `state/seen/.seen.<key>`, then the legacy `.seen.<key>` beside the
    // rooms), a beat that will not stat is not an absence.
    let newest = match newest_beat(dir, names) { Ok(at) => at, Err(why) => return Some(why) };
    newest.filter(|at| ended.is_none_or(|e| e.seen.is_some_and(|seen| *at > seen))).map(|at| now - at).filter(|age| *age <= bar).map(|age| format!("{CHAT_SEEN} {} s ago (chat.roster_quiet_s {})", age.max(0.0) as i64, bar as i64))
}

/// The newest chat presence beat under any of `names`, or why one would not read.
fn newest_beat(dir: &Path, names: &[&str]) -> Result<Option<f64>, String> {
    let mut newest: Option<f64> = None;
    for name in names {
        let key = crate::gather::seat_key(name);
        for beat in [dir.join("state").join("seen").join(format!(".seen.{key}")), dir.join(format!(".seen.{key}"))] {
            match std::fs::symlink_metadata(&beat) {
                Ok(m) if !m.is_file() => return Err(format!("its chat presence beat {} is not a regular file", beat.display())),
                Ok(m) => match m.modified() {
                    Ok(at) => newest = Some(at.duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64()).max(newest.unwrap_or(0.0))),
                    Err(e) => return Err(format!("its chat presence beat {} would not stat ({e})", beat.display())),
                },
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(format!("its chat presence beat {} would not stat ({e})", beat.display())),
            }
        }
    }
    Ok(newest)
}

/// Mark a guest seat's facts (guestdoor::elsewhere), read from the settings and beats this pass already reads.
fn mark_elsewhere(facts: &mut crate::state::Facts, seat: &str, bound: &str, src: Sources<'_>, pass: &mut FactPass<'_>, now: f64) {
    let map = pass.settings_map();
    let file_settings = FileSettings { map: &map, state_root: src.state_root };
    let settings: &dyn crate::host::Settings = match src.fact_settings { Some(s) => s, None => &file_settings };
    let names = [seat, bound];
    super::guestdoor::elsewhere(facts, settings.get(super::guestdoor::SESSIONS_KEY).ok(), &names, src.global_dir, now, || match src.chat_dir {
        Some(dir) => newest_beat(dir, &names),
        None => Err("this reader has no chat store".to_owned()),
    });
}

/// The first waiter of `seat` (or the name it is bound to) the census found but could not prove, as the why a
/// reading names: such a waiter makes the seat's listener UNKNOWN and keeps NotRunning unclaimed, never an absence.
fn unproven_waiter(census: &crate::census::Census, seat: &str, bound: &str) -> Option<String> {
    let names = if bound == seat { &[seat][..] } else { &[seat, bound][..] };
    names.iter().find_map(|name| census.waiters_unproven.get(*name).and_then(|w| w.first())).map(|(pid, why)| format!("a waiter of this seat (pid {pid}) could not be proven to wake it: {why}"))
}

/// The words [`seen_live`] names a chat presence beat with, the one evidence [`recorded_process_gone`] may overrule.
const CHAT_SEEN: &str = "it was seen in chat";

/// THE BOOT PASS JUDGES THE SEAT'S OWN PROCESS, NOT A CHAT BEAT. Some(why) only when `program_why` is that
/// chat-beat evidence (so the census was complete and no waiter or recent wait of the seat was found) AND the
/// record's own process is proven gone: started before this boot, or its pid no longer carries the recorded birth
/// identity. A record with no pid proves nothing.
pub(super) fn recorded_process_gone_for_record(proc_root: &Path, rec: &Map<String, Value>, program_why: &str) -> Option<String> {
    if !program_why.contains(CHAT_SEEN) { return None; }
    recorded_gone(proc_root, rec).map(|why| format!("{why}; {program_why} is no proof of life"))
}

/// A record's own process proven gone: in words, and when a look found it so (None while the record still names its pid:
/// it died at an unknown moment since).
struct Ended { why: String, seen: Option<f64> }

/// The record's own process proven gone by /proc (`wake::rebind::pid_gone`), or by the note the live-set look left when it cleared that
/// pid (`wake::rebind::ENDED`), unless the seat was started again since.
fn ended_process(proc_root: &Path, rec: &Map<String, Value>) -> Option<Ended> {
    if rec.get("session_pid").and_then(Value::as_i64).is_some_and(|p| p > 0) {
        return crate::wake::rebind::pid_gone(proc_root, rec).map(|why| Ended { why, seen: None });
    }
    let note = rec.get(crate::wake::rebind::ENDED)?;
    let (pid, seen) = (note.get("pid")?.as_i64()?, note.get("seen")?.as_f64()?);
    (seen > rec.get("started_at").and_then(Value::as_f64).unwrap_or(0.0)).then(|| Ended { why: format!("its recorded process {pid} is gone"), seen: Some(seen) })
}

/// Whether the process `rec` records for its seat is proven ended on this box; a seat on another node is not judged here.
pub(crate) fn proven_ended(proc_root: &Path, rec: &Map<String, Value>) -> bool {
    !is_remote_node(rec) && ended_process(proc_root, rec).is_some()
}

/// Whether the process `pid` was left behind: every parent it has is a shell or fleet's own command, up to the service
/// manager. A parent that does not read, or that is any other program, proves nothing of the kind.
fn orphaned(proc_root: &Path, pid: i32) -> bool {
    let mut at = pid;
    for _ in 0..32 {
        #[cfg(target_os = "macos")]
        if proc_root == Path::new("/proc") {
            let Ok(at_u32) = u32::try_from(at) else { return false };
            let Some((comm, ppid)) = fleetd_infra::proc::process_comm_and_ppid(at_u32) else { return false };
            if at != pid && matches!(comm.as_str(), "launchd" | "systemd") { return true; }
            if at != pid && !crate::census::SHELL_COMMS.contains(&comm.as_str()) && !FLEET_COMMS.contains(&comm.as_str()) { return false; }
            if ppid > 1 {
                let Ok(next) = i32::try_from(ppid) else { return false };
                at = next;
                continue;
            }
            return true;
        }
        let Some(text) = crate::wake::read::read_regular(&proc_root.join(at.to_string()).join("stat")).ok().flatten().and_then(|b| String::from_utf8(b).ok()) else { return false };
        let Some((head, tail)) = text.rsplit_once(')') else { return false };
        let comm = head.split_once('(').map_or("", |(_, comm)| comm);
        if at != pid && comm == "systemd" { return true; }
        if at != pid && !crate::census::SHELL_COMMS.contains(&comm) && !FLEET_COMMS.contains(&comm) { return false; }
        match tail.split_whitespace().nth(1).and_then(|p| p.parse().ok()) {
            Some(parent) if parent > 1 => at = parent,
            Some(_) => return true,
            None => return false,
        }
    }
    false
}

/// A record's own process proven gone, in words: its recorded start is older than this boot (the clock's inference:
/// after a restart, every record's start is), or its pid no longer carries the recorded birth identity. A live process
/// in its pane may overrule this - see [`hookless_pane_program`], which asks for it.
fn recorded_gone(proc_root: &Path, rec: &Map<String, Value>) -> Option<String> {
    #[cfg(target_os = "macos")]
    let boot = if proc_root == Path::new("/proc") {
        fleetd_infra::proc::host_boot_epoch()
    } else {
        crate::wake::read::read_regular(&proc_root.join("stat")).ok().flatten()
            .and_then(|b| String::from_utf8(b).ok())
            .and_then(|s| s.lines().find_map(|l| l.strip_prefix("btime ").and_then(|t| t.trim().parse::<f64>().ok())))
    };
    #[cfg(not(target_os = "macos"))]
    let boot = crate::wake::read::read_regular(&proc_root.join("stat")).ok().flatten()
        .and_then(|b| String::from_utf8(b).ok())
        .and_then(|s| s.lines().find_map(|l| l.strip_prefix("btime ").and_then(|t| t.trim().parse::<f64>().ok())));
    if let (Some(started), Some(boot)) = (rec.get("started_at").and_then(Value::as_f64), boot) {
        if started < crate::waketick::epoch_of_this_start(boot, proc_root) { return Some("its record's start is before this boot".to_owned()); }
    }
    crate::wake::rebind::pid_gone(proc_root, rec)
}

/// Whether the census holds a live process in `pane` that may be `seat`'s: a row whose environ names the pane's handle,
/// or whose session leader is the pane's leader (the binding `wake::rebind::pane_of` reads). A row that names another
/// seat is no proof for this one; a row that names no seat may be this one (a CLI restarted in the pane has not yet
/// written its environ).
fn live_in_pane(census: &crate::census::Census, pane: &crate::host::Pane, seat: &str) -> bool {
    mains_in(census, pane).any(|row| row.seat.as_deref().is_none_or(|named| named == seat))
}

/// The harness mains the census holds in `pane`.
fn mains_in<'a>(census: &'a crate::census::Census, pane: &'a crate::host::Pane) -> impl Iterator<Item = &'a crate::census::Row> {
    census.rows.iter().filter(|row| !row.child && !row.headless
        && (row.pane.as_deref() == Some(pane.handle.as_str()) || (pane.leader.is_some() && row.leader.map(i64::from) == pane.leader)))
}

/// The pane `record` names among its host's, when it is live, by its handle.
fn live_pane<'a>(panes: &'a [crate::host::Pane], record: &Map<String, Value>) -> Option<&'a crate::host::Pane> {
    let handle = record.get("handle").and_then(Value::as_str).filter(|h| !h.is_empty())?;
    panes.iter().find(|p| p.handle == handle && (p.alive || p.orphaned))
}

/// The agent the host names in the seat's live `pane`, unless the record's own process is proven gone and nothing the
/// census holds runs there: a host may still name the agent of a dead CLI.
fn named_agent<'a>(pane: &'a crate::host::Pane, record: &Map<String, Value>, seat: &str, census: &crate::census::Census, proc_root: &Path) -> Option<&'a str> {
    pane.agent.as_deref().filter(|a| !a.trim().is_empty()).filter(|_| recorded_gone(proc_root, record).is_none() || live_in_pane(census, pane, seat))
}

fn pane_runs(pane: &crate::host::Pane, host: &str, program: &str) -> String {
    format!("its pane {} is live on {host}, running {program}", pane.handle)
}

impl SeatsDuty {
    /// [`crate::wake::relaunch::process_gone`] for a verb about to start `seat`, and why it read UNKNOWN. A program fleet
    /// has no name for is no process of the seat's to the census, so an absence is believed only when the seat's own pane
    /// agrees: while it runs something other than a shell, or did not read, whether that is the seat is UNKNOWN.
    pub(super) fn process_gone(&self, seat: &str, record: &Map<String, Value>, census: &crate::census::Census) -> (crate::wake::relaunch::ProcessGone, String) {
        use crate::wake::relaunch::{process_gone, unknown_why, ProcessGone};
        match process_gone(seat, record, census, &self.proc_root) {
            ProcessGone::Gone => match self.pane_in_use(seat, record, census) {
                Ok(Some(why)) | Err(why) => (ProcessGone::Unknown, why),
                Ok(None) => (ProcessGone::Gone, String::new()),
            },
            ProcessGone::Unknown => (ProcessGone::Unknown, unknown_why(seat, record, census, &self.proc_root)),
            live => (live, String::new()),
        }
    }

    /// Why the seat's recorded pane may still run it: what its terminal has in front, read from /proc, else the agent its
    /// host names. `Ok(None)` for a pane that is gone, one at a shell's prompt, one another seat runs in, and one whose front
    /// is the `fleet` command that asks. `Err` names the read that failed: that is no proof the pane runs nothing.
    fn pane_in_use(&self, seat: &str, record: &Map<String, Value>, census: &crate::census::Census) -> Result<Option<String>, String> {
        let text = |key: &str| record.get(key).and_then(Value::as_str).filter(|s| !s.is_empty());
        let (handle, key) = (text("handle"), text(crate::record::PANE_KEY));
        if is_remote_node(record) || handle.or(key).is_none() { return Ok(None); }
        let host = resolve_host(self, record.get("pane_host").and_then(Value::as_str), "relaunch").map_err(|e| format!("{e}, so its pane did not read (ask again once the host answers)"))?;
        let panes = host.list(None).map_err(|e| format!("its pane host {} did not list its panes ({e}; ask again once it answers)", host.name()))?;
        // A handle is new after every restart of the host; the pane's lasting key is not.
        let by_key = || panes.iter().find(|p| key.is_some() && p.pane_key.as_deref() == key && (p.alive || p.orphaned));
        let Some(pane) = live_pane(&panes, record).or_else(by_key) else { return Ok(None) };
        if mains_in(census, pane).any(|row| row.seat.as_deref().is_some_and(|named| named != seat)) { return Ok(None); }
        let way_out = if handle == Some(pane.handle.as_str()) { format!("`fleet seat stop {seat}` closes the pane") } else { "close that pane".to_owned() };
        let named = || named_agent(pane, record, seat, census, &self.proc_root).map(str::to_owned);
        let unread = |what: &str| format!("its pane {} is live on {}, but {what}, so what it runs is not known (ask again, or {way_out} if it runs nothing you need)", pane.handle, host.name());
        let program = match pane.leader.map(|leader| crate::wake::relaunch::in_front(&self.proc_root, leader)) {
            Some(Ok(None)) => None,
            Some(Ok(Some((comm, leads)))) if crate::census::SHELL_COMMS.contains(&comm.as_str()) => if leads { None } else { named() },
            Some(Ok(Some((comm, _)))) => Some(comm).filter(|c| !FLEET_COMMS.contains(&c.as_str())),
            Some(Err(())) => Some(named().ok_or_else(|| unread("what runs in front of it did not read"))?),
            None => Some(named().ok_or_else(|| unread("its host names no leader process"))?),
        };
        Ok(program.map(|program| format!("{}, and fleet does not know that program as this seat's (quit it there, or {way_out})", pane_runs(pane, host.name(), &program))))
    }
}

/// The process names of fleet's own command: a person asking from the seat's pane is not the seat.
const FLEET_COMMS: [&str; 2] = ["fleet", "fleetc"];

/// The tail lines the trust-dialog check reads (`cliprompt::trust_page` looks at the bottom screen window of them).
const DIALOG_TAIL_LINES: usize = 80;

fn hookless_pane_program(panes: &DutyPanes<'_>, cache: &crate::gather::LiveCache, record: &Map<String, Value>, seat: &str, census: &crate::census::Census, proc_root: &Path, facts: &mut crate::state::Facts) {
    let unknown = facts.program == crate::Fact::Unknown;
    if !unknown && facts.program != crate::Fact::word(crate::state::NOT_RUNNING) { return; }
    let harness = record.get("harness").and_then(Value::as_str).unwrap_or("");
    if !crate::recipe::hookless(harness, Some(record)) || is_remote_node(record) { return; }
    if record.get("handle").and_then(Value::as_str).is_none_or(str::is_empty) { return; }
    let host = record.get("pane_host").and_then(Value::as_str).unwrap_or("orca");
    let Ok(rows) = cache.pane_list(Some(host), || crate::gather::Panes::panes(panes, Some(host))) else { return };
    let Some(pane) = live_pane(&rows, record) else { return };
    let Some(agent) = named_agent(pane, record, seat, census, proc_root) else { return };
    facts.program = crate::Fact::word(crate::state::RUNNING);
    facts.details.insert("program".into(), pane_runs(pane, host, agent));
}

/// The pane host as the seat facts, the seat-health Tick and the trust-dialog check read it (crate::gather::Panes), through
/// the duty's pane-tail memory (crate::panetail): one host list per 5 s (`PANE_LIST_MAX_AGE_S`), and a pane that did not
/// write since its tail was read is answered from that read, with no host call. `covered`: why a wall read is not needed
/// (its hooks saw a call), so a working seat's pane costs no host call.
struct DutyPanes<'a> {
    settings: DutyHostSettings<'a>,
    tails: &'a std::sync::Mutex<crate::panetail::PaneTails>,
    max_age_s: f64,
    fresh: bool,
    now: f64,
    covered: Option<String>,
}

impl<'a> DutyPanes<'a> {
    fn new(src: Sources<'a>, now: f64, covered: Option<String>) -> DutyPanes<'a> {
        Self::with_max_age(src, now, covered, src.pane_list_max_age_s)
    }
    fn with_max_age(src: Sources<'a>, now: f64, covered: Option<String>, max_age_s: f64) -> DutyPanes<'a> {
        let settings = DutyHostSettings { global: src.global_dir, state_root: src.state_root };
        DutyPanes { settings, tails: src.pane_tails, max_age_s, fresh: false, now, covered }
    }
    fn with_covered(&self, covered: Option<String>) -> DutyPanes<'a> {
        DutyPanes { settings: DutyHostSettings { global: self.settings.global, state_root: self.settings.state_root }, covered, ..*self }
    }
}

impl crate::gather::Panes for DutyPanes<'_> {
    fn panes(&self, host: Option<&str>) -> Result<Vec<crate::host::Pane>, String> {
        let name = host.unwrap_or("orca");
        let host = crate::host::host_of(&self.settings, name).map_err(|e| e.to_string())?;
        let mut tails = self.tails.lock().map_err(|_| "the pane tail memory is poisoned".to_owned())?;
        tails.list(name, host.as_ref(), self.now, self.max_age_s)
    }
    fn tail(&self, host: Option<&str>, handle: &str, lines: usize, fresh: bool) -> Result<String, String> {
        if let Some(why) = &self.covered {
            return Err(format!("not read: {why}, which covers its line"));
        }
        let name = host.unwrap_or("orca");
        let host = crate::host::host_of(&self.settings, name).map_err(|e| e.to_string())?;
        let mut tails = self.tails.lock().map_err(|_| "the pane tail memory is poisoned".to_owned())?;
        tails.tail(name, host.as_ref(), handle, lines, self.now, self.max_age_s, fresh || self.fresh)
    }
}

pub(crate) struct FactPass<'a> {
    global_dir: &'a Path,
    state_root: &'a Path,
    live_sets: Option<Option<super::roster::LiveSetNames>>,
    hosts: BTreeMap<String, Option<Box<dyn crate::host::PaneHost>>>,
    settings_map: Option<Result<std::sync::Arc<Map<String, Value>>, String>>,
    rest_dir: Option<PathBuf>,
    fresh_panes: bool,
    roster_quiet_s: Option<f64>,
    beacons: Option<crate::gather::BeaconIndex>,
    /// The relaunch intents under the records folder, listed once a pass.
    intents: Option<Vec<String>>,
    rearm_gaps: std::collections::HashMap<String, Result<Option<(f64, f64)>, String>>,
    owner_names: Option<Vec<String>>,
    /// Several facts of one seat ask where its transcript is: the project folders are looked at once a pass.
    _listed: fleetd_infra::transcript::ListOnce,
}

impl<'a> FactPass<'a> {
    pub(super) fn new(global_dir: &'a Path, state_root: &'a Path) -> Self {
        Self {
            global_dir,
            state_root,
            live_sets: None,
            hosts: BTreeMap::new(),
            settings_map: None,
            rest_dir: None,
            fresh_panes: false,
            roster_quiet_s: None,
            beacons: None,
            intents: None,
            rearm_gaps: std::collections::HashMap::new(),
            owner_names: None,
            _listed: fleetd_infra::transcript::list_once(),
        }
    }

    fn owner_names(&mut self) -> &[String] {
        let global = self.global_dir;
        self.owner_names.get_or_insert_with(|| crate::wake::rest::owner_names(global))
    }

    fn settings_map(&mut self) -> Result<std::sync::Arc<Map<String, Value>>, String> {
        let global = self.global_dir;
        self.settings_map
            .get_or_insert_with(|| read_settings_cached(global))
            .clone()
    }

    fn rest_dir(&mut self) -> PathBuf {
        if let Some(dir) = &self.rest_dir {
            return dir.clone();
        }
        let dir = crate::lifecycle::rest_dir(self.global_dir);
        self.rest_dir = Some(dir.clone());
        dir
    }

    fn roster_quiet_s(&mut self) -> f64 {
        if let Some(v) = self.roster_quiet_s {
            return v;
        }
        let v = ROSTER_QUIET_DEFAULT_S;
        self.roster_quiet_s = Some(v);
        v
    }

    fn rearm_gap(&mut self, seat: &str, now: f64) -> Result<Option<(f64, f64)>, String> {
        let bound = super::lifecycle::REARM_LISTENING_DEFAULT_S;
        if bound <= 0.0 {
            return Ok(None);
        }
        let key = seat.to_lowercase();
        if let Some(cached) = self.rearm_gaps.get(&key) {
            return cached.clone();
        }
        let dir = self.global_dir.join(".state").join("beacons");
        let beacons = self.beacons.get_or_insert_with(|| crate::gather::index_beacons(&dir));
        let res = crate::gather::rearm_gap(beacons, seat, now, bound).map(|gap| gap.map(|g| (g, bound)));
        self.rearm_gaps.insert(key, res.clone());
        res
    }

    fn live_sets(&mut self) -> &Option<super::roster::LiveSetNames> {
        let global = self.global_dir;
        self.live_sets.get_or_insert_with(|| live_sets(global))
    }

    fn host(&mut self, name: &str) -> Option<&dyn crate::host::PaneHost> {
        let (global, state_root) = (self.global_dir, self.state_root);
        self.hosts
            .entry(name.to_owned())
            .or_insert_with(|| crate::host::host_of(&DutyHostSettings { global, state_root }, name).ok())
            .as_deref()
    }
}

pub(super) fn fact_pane(global: &Path, seat: &str, bound: &str, record: &Map<String, Value>, rows: Result<Vec<crate::host::Pane>, String>, census: &crate::census::Census, settings: &dyn crate::host::Settings) -> Option<crate::host::Pane> {
    let handle = record.get("handle").and_then(Value::as_str).filter(|h| !h.is_empty());
    match rows {
        Ok(rows) => {
            let typed = crate::SeatRecord::from_bytes(&serde_json::to_vec(record).unwrap_or_default()).unwrap_or_default();
            let mine = match crate::gather::rows_of(census, seat) { rows if rows.is_empty() => crate::gather::rows_of(census, bound), rows => rows };
            crate::gather::bind_pane(global, seat, Some(record), &typed, || Ok(rows), census.complete(), &mine, settings).0.filter(|p| p.alive || p.orphaned)
        }
        Err(_) => handle.map(|h| crate::host::Pane { handle: h.to_owned(), alive: true, ..Default::default() }),
    }
}

/// One named seat's facts, for the verbs that answer about that seat (`fleet seat state`, `where`, `availability`): [`facts_of_with_proc`], plus whether a hookless seat's input box reads ([`unread_box`]).
pub(super) fn named_seat_facts(duty: &SeatsDuty, seat: &str, bound: &str, record: &Map<String, Value>) -> crate::state::Facts {
    let mut pass = FactPass::new(&duty.global_dir, &duty.state_root);
    let (mut facts, pane) = facts_and_pane(seat, bound, record, &duty.walk_census_cached(), duty.sources(), &mut pass);
    if let Some(why) = pane.and_then(|pane| unread_box(duty, record, &pane, &facts)) {
        facts.details.insert("unreachable".into(), format!("UNREACHABLE: no hook, and {why}, so no pane line reaches it and `fleet seat type` types nothing"));
    }
    let _ = restart_fact(seat, record, &mut pass, &mut facts) || ended_fact(seat, record, &mut pass, &mut facts);
    facts
}

/// Fills [`crate::state::Facts::restart`] for a seat with no process here, or whose program is unresolved while that restart
/// is inside its time, from the queued record or the intent of the restart that ended it, or, once the start removed both,
/// from what that start left on the record: until the new process answers it is still that restart. True where it did. Called for the surfaces a person reads alone ([`named_seat_facts`], the seat
/// views) and for seat-health's look, which the Agents page reads: the waker and the starter keep reading the process. A seat somebody meant down — stopped on
/// purpose or marked down — owes no restart: the stop is the newer word, and a queue or intent left standing is stale
/// (the stop drops the queue; the waker's look drops one that outlives it).
fn restart_fact(seat: &str, record: &Map<String, Value>, pass: &mut FactPass<'_>, facts: &mut crate::state::Facts) -> bool {
    use crate::state::{NOT_RUNNING, RESTART_UNDER_WAY};
    let unresolved = facts.program == crate::Fact::Unknown;
    if !unresolved && facts.program != crate::Fact::word(NOT_RUNNING) { return false; }
    if crate::wake::rest::stop_words(record).is_some() || crate::wake::rest::down_of(record).is_some() { return false; }
    let records_dir = pass.state_root.join("seats");
    let intents = pass.intents.get_or_insert_with(|| crate::wake::relaunch::intents(&records_dir));
    let intent = crate::wake::relaunch::intent_of(&records_dir, intents, seat);
    let queued = crate::relaunchqueue::path(&records_dir, seat).exists();
    let now = UtcTimestamp::now().map(|t| t.as_unix_f64()).unwrap_or(0.0);
    // A start that is made: it explains a program nobody answered from yet, or one the process census had no time to find.
    let made = crate::wake::relaunch::restarted_of(record).filter(|_| intent.is_none() && !queued).filter(|(_, _, started)| {
        let settling = now - started <= super::start::START_CONFIRM_DEFAULT_S + crate::census_cache::CENSUS_CACHE_TTL.as_secs_f64();
        settling || (unresolved && crate::served::answered_since(record, *started).is_none())
    });
    if intent.is_none() && !queued && made.is_none() { return false; }
    let from_start = made.is_some();
    let intent = intent.or_else(|| made.map(|(since, by, _)| (since, by)));
    let bound_s = crate::relaunchqueue::PROMISE_DEFAULT_S;
    let Some((under_way, words)) = crate::relaunchqueue::owed_restart(&records_dir, seat, intent, bound_s, now) else { return false };
    // Past the restart's time, an unresolved program is no proof that nothing came back, and a process that ended after
    // the start was made is its own news.
    if (unresolved || from_start) && !under_way { return false; }
    facts.restart = crate::Fact::word(if under_way { RESTART_UNDER_WAY } else { "not back" });
    facts.details.insert("restart".into(), words);
    true
}

/// Whether `seat`'s program ended and nobody meant it to: the live set dropped it as dead (`waketick::write_live_set`, within `seats.live_set_every_s`) and no stop, down mark or rest of it stands.
fn ended_fact(seat: &str, record: &Map<String, Value>, pass: &mut FactPass<'_>, facts: &mut crate::state::Facts) -> bool {
    if facts.program != crate::Fact::word(crate::state::NOT_RUNNING) || facts.expected != crate::Fact::Bool(false) || !facts.saved.truthy() { return false; }
    if crate::recipe::headless(record) || crate::wake::rest::stop_words(record).is_some() || crate::wake::rest::down_of(record).is_some() { return false; }
    if !pass.live_sets().as_ref().is_some_and(|live| live.ended.contains(seat)) { return false; }
    let now = UtcTimestamp::now().map(|t| t.as_unix_f64()).unwrap_or(0.0);
    let rest = crate::wake::read::rest_record_in(&pass.rest_dir(), seat);
    if crate::wake::policy::rest_facts(&rest, now, pass.owner_names()).0 != crate::Fact::Bool(false) { return false; }
    facts.expected = crate::Fact::Bool(true);
    facts.stopped = crate::Fact::Bool(false);
    true
}

/// [`verdict_facts_with_proc`]'s verdict as a person reads it: with the restart that ended its process ([`restart_fact`]), or
/// its end that nobody meant ([`ended_fact`]).
fn shown_verdict(seat: &str, bound: &str, record: &Map<String, Value>, census: &crate::census::Census, src: Sources<'_>, pass: &mut FactPass<'_>) -> crate::state::Verdict {
    let (verdict, mut facts) = verdict_facts_with_proc(seat, bound, record, census, src, pass, false);
    if restart_fact(seat, record, pass, &mut facts) || ended_fact(seat, record, pass, &mut facts) { facts.classify() } else { verdict }
}

fn unread_box(duty: &SeatsDuty, record: &Map<String, Value>, pane: &crate::host::Pane, facts: &crate::state::Facts) -> Option<&'static str> {
    use crate::state::{LISTENER_NONE, RUNNING, TURN_BETWEEN};
    let is = |fact: &crate::Fact, word: &str| fact.as_word() == Some(word);
    if facts.hookless != crate::Fact::Bool(true) || !is(&facts.program, RUNNING) || !is(&facts.turn, TURN_BETWEEN) || !is(&facts.listener, LISTENER_NONE) {
        return None;
    }
    let text = |key: &str| record.get(key).and_then(Value::as_str);
    let agent = pane.agent.as_deref().filter(|a| !a.trim().is_empty()).or_else(|| if pane.shell { None } else { text("harness") });
    if !crate::host::draft_counts(agent) { return None; }
    match resolve_host(duty, text("pane_host"), "state").ok()?.draft(&pane.handle) {
        None => Some("its input box cannot be read"),
        Some(Ok((_, state))) if !state.is_string() => Some("its input box is unknown"),
        Some(_) => None,
    }
}

/// Whether the seat's single live main harness process has proved its own current-generation hook filing
/// (`harness-sessions/<pid>.json` matching `pid`, `/proc` `starttime`, `session`, and numeric `at`, reusing
/// [`super::pane_typing::generation_of`]). After a PID turnover that reuses the previous process's session,
/// or whenever generation is unknown, this returns `false` so `at_dialog` still checks the pane.
fn has_current_generation_hook_session(
    state_root: &Path,
    census: &crate::census::Census,
    bound: &str,
    hook_session: Option<&str>,
) -> bool {
    let Some(session) = hook_session.filter(|s| !s.is_empty()) else {
        return false;
    };
    let mut mains = census.rows.iter().filter(|r| r.seat.as_deref() == Some(bound) && !r.child);
    let (Some(row), None) = (mains.next(), mains.next()) else {
        return false;
    };
    if row.session.as_deref().is_some_and(|s| s != session) {
        return false;
    }
    if row.session.is_some() {
        return super::pane_typing::generation_of(state_root, row).is_ok();
    }
    let mut check_row = row.clone();
    check_row.session = Some(session.to_owned());
    super::pane_typing::generation_of(state_root, &check_row).is_ok()
}

fn read_saved(global_dir: &Path, bound: &str, record: &Map<String, Value>, live_sess: Option<&str>, facts: &mut crate::state::Facts) -> Option<crate::SeatRecord> {
    if facts.program == crate::Fact::word(crate::state::NOT_RUNNING) && !is_remote_node(record) {
        let folder = record.get("worktree").and_then(Value::as_str).filter(|w| !w.is_empty());
        if let Some(why) = folder.and_then(|w| super::start::folder_gone(bound, Path::new(w))) { facts.details.insert("folder".into(), why); }
    }
    let typed = match crate::SeatRecord::from_bytes(&serde_json::to_vec(record).unwrap_or_default()) {
        Ok(typed) => typed,
        Err(e) => {
            for key in ["saved", "settings"] { facts.details.insert(key.into(), format!("its seat record does not decode ({e})")); }
            return None;
        }
    };
    let inputs = crate::facts::Inputs { seat: bound, record: crate::facts::RecordInput::Read(&typed), row_session: live_sess };
    let ((saved, saved_why), (kept, kept_why)) = crate::facts::saved_settings(&crate::facts::Loadout::new(global_dir), &inputs);
    for (key, why) in [("saved", saved_why), ("settings", kept_why)] {
        match why { Some(why) => { facts.details.insert(key.into(), why); } None => { facts.details.remove(key); } }
    }
    (facts.saved, facts.settings) = (saved, kept);
    Some(typed)
}

pub(super) fn facts_of_with_proc(seat: &str, bound: &str, record: &Map<String, Value>, census: &crate::census::Census, src: Sources<'_>, pass: &mut FactPass<'_>) -> crate::state::Facts {
    facts_and_pane(seat, bound, record, census, src, pass).0
}

/// A yes or no the record holds: absent is no, anything else is unknown with its shape named.
fn read_flag(record: &Map<String, Value>, facts: &mut crate::state::Facts, key: &str) -> crate::Fact {
    match record.get(key) {
        None | Some(Value::Null) => crate::Fact::Bool(false),
        Some(Value::Bool(v)) => crate::Fact::Bool(*v),
        Some(other) => {
            facts.details.insert(key.into(), format!("the record's {key} is not a boolean ({})", shape_of(other)));
            crate::Fact::Unknown
        }
    }
}

fn read_archived(global_dir: &Path, seat: &str, record: &Map<String, Value>, facts: &mut crate::state::Facts) {
    match record::archive_live(global_dir, seat) {
        Ok((Some(rec), _)) => { facts.archived = crate::Fact::Bool(true); facts.details.insert("archived".into(), record::archive_phrase(&rec)); }
        Ok((None, None)) => { facts.archived = read_flag(record, facts, "archived"); }
        Ok((None, Some(err))) | Err(err) => { facts.archived = crate::Fact::Unknown; facts.details.insert("archived".into(), format!("the archive did not read: {err}")); }
    }
}

/// One look at one seat's listener, turn and line, for the whole reader ([`facts_and_pane`]) and the lazy one
/// ([`verdict_facts_with_proc`]) alike.
struct Look<'a> {
    seat: &'a str,
    bound: &'a str,
    record: &'a Map<String, Value>,
    census: &'a crate::census::Census,
    src: Sources<'a>,
    now: f64,
    quiet: &'a DutyPanes<'a>,
    cache: &'a crate::gather::LiveCache,
    live_sess: Option<&'a str>,
}

impl Look<'_> {
    /// Who waits for the seat's rows. A waiter found or a wait just ended answers whatever else the census missed; only
    /// "no waiter" needs it whole.
    fn listener(&self, pass: &mut FactPass<'_>, facts: &mut crate::state::Facts) {
        use crate::state::{LISTENER_ARMED, LISTENER_NONE};
        let Look { seat, bound, census, now, .. } = *self;
        let mut waiter = census.waiters.get(seat).and_then(|p| p.first()).copied();
        if waiter.is_none() && bound != seat {
            waiter = census.waiters.get(bound).and_then(|p| p.first()).copied();
        }
        if let Some(pid) = waiter {
            facts.listener = crate::Fact::word(LISTENER_ARMED);
            facts.details.insert("listener".into(), format!("a waiter of this seat is running (pid {pid})"));
        } else {
            match pass.rearm_gap(seat, now) {
                Ok(Some((gap, bound_s))) => {
                    facts.listener = crate::Fact::word(LISTENER_ARMED);
                    facts.details.insert("listener".into(), format!("re-arms within {} s (its last wait ended {} s ago)", bound_s as i64, gap as i64));
                }
                Ok(None) => match unproven_waiter(census, seat, bound) {
                    // A waiter the census could not prove is UNKNOWN, never an absence (gather's listener reads it so).
                    Some(why) => {
                        facts.details.insert("listener".into(), why);
                    }
                    None if !census.complete() => {
                        facts.details.insert("listener".into(), census_gap(census));
                    }
                    None => {
                        facts.listener = crate::Fact::word(LISTENER_NONE);
                        facts.details.insert("listener".into(), "no live waiter of this seat".to_owned());
                    }
                },
                Err(_e) => {
                    facts.details.insert("listener".into(), "the beacon registry could not be listed, so no absence is claimed".to_owned());
                }
            }
        }
    }

    /// The seat's turn and line, read from its hooks and its pane; hands back the pane on this box they were read from.
    fn line(&self, pass: &mut FactPass<'_>, facts: &mut crate::state::Facts) -> Option<crate::host::Pane> {
        use crate::state::{Facts, RUNNING};
        let Look { seat, bound, record, census, src, now, quiet, cache, live_sess } = *self;
        let Sources { global_dir, chat_dir, state_root, proc_root, fact_settings, .. } = src;
        let remote = is_remote_node(record);
        let running = facts.program == crate::Fact::word(RUNNING);
        let fresh_tail = (running && !remote && record.get("pane_host").and_then(Value::as_str) == Some("headless"))
            .then(|| record.get("handle").and_then(Value::as_str).filter(|h| !h.is_empty()))
            .flatten()
            .and_then(|h| pass.host("headless")?.tail(h, 80).ok());
        let settings_map = pass.settings_map();
        let file_settings = FileSettings { map: &settings_map, state_root };
        let settings: &dyn crate::host::Settings = match fact_settings { Some(s) => s, None => &file_settings };
        let hook_session = live_sess.or_else(|| record.get("session").and_then(Value::as_str));
        let beat_chat = chat_dir.map(|d| crate::working::BeatChat(d.to_path_buf()));
        let chat = beat_chat.as_ref().map(|c| c as &dyn crate::gather::ChatReads);
        let reads = crate::gather::LiveReads { global_dir, proc_root, settings, panes: quiet, now, cache, chat };
        let put = |facts: &mut Facts, key: &str, (value, why): (crate::Fact, Option<String>)| -> crate::Fact {
            match why.filter(|w| !w.is_empty()) { Some(w) => { facts.details.insert(key.into(), w); } None => { facts.details.remove(key); } }
            value
        };
        facts.answered = put(facts, "answered", reads.answered(hook_session));
        let current_gen_answered = facts.answered == crate::Fact::Bool(true)
            && has_current_generation_hook_session(state_root, census, bound, hook_session);
        let at_dialog = running
            && !remote
            && !current_gen_answered
            && {
                let rows = crate::cliprompt::guarding(settings);
                let host = record.get("pane_host").and_then(Value::as_str).unwrap_or("orca");
                if host == "headless" {
                    fresh_tail.as_deref().is_some_and(|t| crate::cliprompt::trust_page(t, &rows))
                } else {
                    record.get("handle").and_then(Value::as_str).filter(|h| !h.is_empty())
                        .and_then(|h| crate::gather::Panes::tail(quiet, Some(host), h, DIALOG_TAIL_LINES, false).ok())
                        .is_some_and(|t| crate::cliprompt::trust_page(&t, &rows))
                }
            };
        // The seat's pane through the walk's one binder ([`fact_pane`]). A node seat's pane is its node's, never read here.
        let pane = if remote || !running { None } else {
            let host = record.get("pane_host").and_then(Value::as_str);
            let rows = cache.pane_list(host, || crate::gather::Panes::panes(quiet, host));
            fact_pane(global_dir, seat, bound, record, rows, census, settings)
        };
        let alive = crate::gather::turn_alive(&crate::lifecycle::RealStat::at(proc_root), Some(record), &facts.program);
        facts.turn = put(facts, "turn", reads.turn(Some(record), pane.as_ref(), hook_session, alive));
        if at_dialog {
            facts.line = crate::Fact::word(crate::state::LINE_REFUSING);
            facts.details.insert("line".into(), "Claude Code folder-trust dialog".to_owned());
        } else if running {
            let covered = (facts.answered == crate::Fact::Bool(true)).then(|| facts.details.get("answered").cloned().unwrap_or_default());
            let panes = quiet.with_covered(covered);
            let reads = crate::gather::LiveReads { global_dir, proc_root, settings, panes: &panes, now, cache, chat };
            let (word, why) = reads.line(bound, Some(record), pane.as_ref(), hook_session);
            facts.line = put(facts, "line", (word, why));
            if facts.line == crate::Fact::Unknown && fresh_tail.is_some() {
                facts.line = crate::Fact::word(crate::state::LINE_CLEAR);
                facts.details.remove("line");
            }
        } else {
            facts.details.insert("line".into(), "its program is not running, so its line is not read".into());
        }
        apply_interrupted_tail(global_dir, record, facts, fresh_tail.as_deref());
        // A turn cut by Esc reads from the conversation, so it is said after the screen's banner is gone.
        if let Some(words) = (running && !remote).then(|| crate::handstop::said(global_dir, record, now)).flatten() {
            facts.details.insert("interrupted".into(), words);
        }
        pane
    }
}

fn apply_beaconless_detail(seat: &str, record: &Map<String, Value>, facts: &mut crate::state::Facts, _pass: &mut FactPass<'_>, now: f64) {
    use crate::state::{LISTENER_NONE, RUNNING, TURN_BETWEEN};
    if facts.program == crate::Fact::word(RUNNING) && facts.listener == crate::Fact::word(LISTENER_NONE)
        && facts.turn == crate::Fact::word(TURN_BETWEEN) {
        let grace = BEACONLESS_GRACE_DEFAULT_S;
        let started = record.get("started_at").and_then(Value::as_f64)
            .or_else(|| record.get("ts").and_then(Value::as_str).and_then(crate::fold::parse_iso8601));
        if let Some(st) = started.filter(|&st| now - st >= grace) {
            facts.details.insert("beaconless".into(), format!(
                "BROKEN: no live waiter {} s after its launch (grace {} s), so a DM wakes nothing. Type its first turn into its pane: fleet seat type {seat} --text \"<spawn first turn>\"",
                (now - st) as i64, grace as i64));
        }
    }
}

/// [`facts_of_with_proc`], with the pane on this box its turn and line were read from.
fn facts_and_pane(seat: &str, bound: &str, record: &Map<String, Value>, census: &crate::census::Census, src: Sources<'_>, pass: &mut FactPass<'_>) -> (crate::state::Facts, Option<crate::host::Pane>) {
    let Sources { global_dir, proc_root, live, .. } = src;
    use crate::state::Facts;
    let mut facts = Facts::default();
    let now = UtcTimestamp::now().map(|t| t.as_unix_f64()).unwrap_or(0.0);
    let (prog, why) = program_fact(seat, bound, record, census, src, pass, now);
    facts.program = prog;
    if let Some(why) = why { facts.details.insert("program".into(), why); }
    let live_sess = census.rows.iter().find(|r| r.seat.as_deref() == Some(bound) && !r.child).and_then(|r| r.session.as_deref());
    let own_cache = crate::gather::LiveCache::default();
    let cache = live.unwrap_or(&own_cache);
    let mut quiet = DutyPanes::new(src, now, None);
    if pass.fresh_panes {
        quiet.max_age_s = 0.0;
        quiet.fresh = true;
    }
    hookless_pane_program(&quiet, cache, record, bound, census, proc_root, &mut facts);
    mark_elsewhere(&mut facts, seat, bound, src, pass, now);
    let look = Look { seat, bound, record, census, src, now, quiet: &quiet, cache, live_sess };
    look.listener(pass, &mut facts);
    match read_saved(global_dir, bound, record, live_sess, &mut facts) {
        Some(typed) => {
            let (hookless, why) = crate::facts::hookless(Some(&typed));
            facts.hookless = hookless;
            if let Some(why) = why { facts.details.insert("hookless".into(), why); }
        }
        None => facts.hookless = crate::Fact::Unknown,
    }
    match pass.live_sets() {
        Some(live) => {
            facts.expected = crate::Fact::Bool(live.sets.iter().any(|n| n.contains(seat)));
            if facts.expected.truthy() { facts.details.insert("expected".into(), "this boot or the last pre-boot live set names it".into()); }
            else if let Some(why) = live.stale.get(seat) { facts.details.insert("expected".into(), why.clone()); }
        }
        None => { facts.details.insert("expected".into(), "the live-set directory did not read".into()); }
    }
    facts.retired = read_flag(record, &mut facts, "retired");
    if let Some(why) = record.get("retired_reason").and_then(Value::as_str) { facts.details.insert("retired".into(), why.to_owned()); }
    read_archived(global_dir, seat, record, &mut facts);
    facts.park = read_flag(record, &mut facts, "park");
    facts.frozen = read_flag(record, &mut facts, "frozen");
    let rest_dir = pass.rest_dir();
    let (rest_fact, rest_why) = crate::wake::policy::rest_facts(&crate::wake::read::rest_record_in(&rest_dir, seat), now, &crate::wake::rest::owner_names(pass.global_dir));
    facts.paused = rest_fact.clone();
    if let Some(w) = &rest_why { facts.details.insert("paused".into(), w.clone()); }
    if let Some(down) = crate::wake::rest::down_of(record) {
        facts.stopped = crate::Fact::Bool(true);
        facts.details.insert("stopped".into(), crate::wake::rest::describe_down(&down));
    } else if let Some(stop) = crate::wake::rest::stop_words(record) {
        facts.stopped = crate::Fact::Bool(true);
        facts.details.insert("stop".into(), stop);
    } else {
        facts.stopped = rest_fact;
        if let Some(w) = rest_why { facts.details.insert("stopped".into(), w); }
    }
    let pane = look.line(pass, &mut facts);
    apply_beaconless_detail(seat, record, &mut facts, pass, now);
    (facts, pane)
}

/// Fast state-only classifier following `Facts::classify()`'s exact top-down short-circuit order:
/// evaluates each fact lazily and stops as soon as `classify().state` is decided, skipping beacon,
/// transcript, hook-record, saved-settings, and pane I/O for archived, retired, parked, and stopped
/// seats whose verdict does not depend on them.
fn verdict_only_with_proc(
    seat: &str,
    bound: &str,
    record: &Map<String, Value>,
    census: &crate::census::Census,
    src: Sources<'_>,
    pass: &mut FactPass<'_>,
) -> &'static str {
    verdict_facts_with_proc(seat, bound, record, census, src, pass, false).0.state
}

/// Populate the non-running facts (`expected`, `stopped`, and optionally `saved`/`settings`)
/// consulted by `Facts::classify()` once `program == NOT_RUNNING` is established. Shared by
/// [`verdict_facts_with_proc`] and [`SeatsDuty::boot_eval_with_record`] (when `recorded_process_gone`
/// overrides `Unknown` chat-beat evidence to `NOT_RUNNING`).
#[allow(clippy::too_many_arguments)]
fn fill_not_running_facts(
    seat: &str,
    bound: &str,
    record: &Map<String, Value>,
    live_sess: Option<&str>,
    global_dir: &Path,
    pass: &mut FactPass<'_>,
    now: f64,
    skip_unreported_saved: bool,
    facts: &mut crate::state::Facts,
) {
    // Said of a seat no live set names too: it reads stopped, not merely saved.
    if let Some(stop) = crate::wake::rest::stop_words(record) {
        facts.details.insert("stop".into(), stop);
    }
    match pass.live_sets() {
        Some(live_sets) => {
            facts.expected = crate::Fact::Bool(live_sets.sets.iter().any(|n| n.contains(seat)));
            if facts.expected.truthy() {
                facts.details.insert("expected".into(), "this boot or the last pre-boot live set names it".into());
            } else if let Some(why) = live_sets.stale.get(seat) {
                facts.details.insert("expected".into(), why.clone());
            }
        }
        None => {
            facts.details.insert("expected".into(), "the live-set directory did not read".into());
        }
    }
    if facts.expected == crate::Fact::Unknown {
        return;
    }
    if facts.expected.truthy() {
        if let Some(down) = crate::wake::rest::down_of(record) {
            facts.stopped = crate::Fact::Bool(true);
            facts.details.insert("stopped".into(), crate::wake::rest::describe_down(&down));
        } else if facts.details.contains_key("stop") {
            facts.stopped = crate::Fact::Bool(true);
        } else {
            let rest_dir = pass.rest_dir();
            let rest_rec = crate::wake::read::rest_record_in(&rest_dir, seat);
            let (rest_fact, rest_why) =
                crate::wake::policy::rest_facts(&rest_rec, now, pass.owner_names());
            facts.stopped = rest_fact;
            if let Some(w) = rest_why {
                facts.details.insert("stopped".into(), w);
            }
        }
        if facts.stopped == crate::Fact::Unknown {
            return;
        }
        if !facts.stopped.truthy() {
            if !skip_unreported_saved {
                read_saved(global_dir, bound, record, live_sess, facts);
            }
            return;
        }
    }
    if !skip_unreported_saved {
        read_saved(global_dir, bound, record, live_sess, facts);
    }
}

/// Shared lazy classifier behind [`verdict_only_with_proc`] and [`SeatsDuty::seat_event_reads`].
/// When `skip_unreported_saved` is true, non-running seats that cannot classify as `Crashed`
/// (`expected == false` or `stopped == true`) return before running `saved_settings` directory walks.
/// Evaluate steps 1-4 of the seat classifier (`retired`, `archived`, `park`, `program`, `hookless_pane_program`,
/// `elsewhere`) without reading transcripts, hook edges, rest records, or beacons. Returns `(facts, decided_early)`.
#[allow(clippy::too_many_arguments)]
fn liveness_facts_with_proc(
    seat: &str,
    bound: &str,
    record: &Map<String, Value>,
    census: &crate::census::Census,
    src: Sources<'_>,
    pass: &mut FactPass<'_>,
    now: f64,
    quiet: &DutyPanes<'_>,
    cache: &crate::gather::LiveCache,
) -> (crate::state::Facts, bool) {
    let Sources { global_dir, proc_root, .. } = src;
    use crate::state::{Facts, RUNNING};
    let mut facts = Facts::default();
    // 1. retired
    facts.retired = read_flag(record, &mut facts, "retired");
    if let Some(why) = record.get("retired_reason").and_then(Value::as_str) {
        facts.details.insert("retired".into(), why.to_owned());
    }
    if !matches!(facts.retired, crate::Fact::Bool(false)) {
        return (facts, true);
    }
    // 2. archived
    read_archived(global_dir, seat, record, &mut facts);
    if !matches!(facts.archived, crate::Fact::Bool(false)) {
        return (facts, true);
    }
    // 3. park
    facts.park = read_flag(record, &mut facts, "park");
    if !matches!(facts.park, crate::Fact::Bool(false)) {
        return (facts, true);
    }
    // 4. program
    let (prog, why) = program_fact(seat, bound, record, census, src, pass, now);
    facts.program = prog;
    if let Some(why) = why {
        facts.details.insert("program".into(), why);
    }
    hookless_pane_program(quiet, cache, record, bound, census, proc_root, &mut facts);
    mark_elsewhere(&mut facts, seat, bound, src, pass, now);
    let decided = facts.program == crate::Fact::Unknown || (facts.elsewhere.truthy() && facts.program != crate::Fact::word(RUNNING));
    (facts, decided)
}

/// Evaluate only the liveness-deciding facts (`retired`, `archived`, `park`, `program`, `elsewhere`) for
/// `holder_liveness` / `holder_liveness_board` without reading transcripts, hook edges, rest records, or beacons.
pub(super) fn holder_liveness_facts_with_proc(
    seat: &str,
    bound: &str,
    record: &Map<String, Value>,
    census: &crate::census::Census,
    src: Sources<'_>,
    pass: &mut FactPass<'_>,
) -> crate::state::Facts {
    let now = UtcTimestamp::now().map(|t| t.as_unix_f64()).unwrap_or(0.0);
    let own_cache = crate::gather::LiveCache::default();
    let cache = src.live.unwrap_or(&own_cache);
    let mut quiet = DutyPanes::new(src, now, None);
    if pass.fresh_panes {
        quiet.max_age_s = 0.0;
        quiet.fresh = true;
    }
    liveness_facts_with_proc(seat, bound, record, census, src, pass, now, &quiet, cache).0
}

fn verdict_facts_with_proc(
    seat: &str,
    bound: &str,
    record: &Map<String, Value>,
    census: &crate::census::Census,
    src: Sources<'_>,
    pass: &mut FactPass<'_>,
    skip_unreported_saved: bool,
) -> (crate::state::Verdict, crate::state::Facts) {
    let Sources { global_dir, live, proc_root, .. } = src;
    use crate::state::NOT_RUNNING;
    let now = UtcTimestamp::now().map(|t| t.as_unix_f64()).unwrap_or(0.0);
    let own_cache = crate::gather::LiveCache::default();
    let cache = live.unwrap_or(&own_cache);
    let mut quiet = DutyPanes::new(src, now, None);
    if pass.fresh_panes {
        quiet.max_age_s = 0.0;
        quiet.fresh = true;
    }
    let (mut facts, decided) = liveness_facts_with_proc(seat, bound, record, census, src, pass, now, &quiet, cache);
    if decided {
        return (facts.classify(), facts);
    }
    let live_sess = census
        .rows
        .iter()
        .find(|r| r.seat.as_deref() == Some(bound) && !r.child)
        .and_then(|r| r.session.as_deref());
    // 4b. NOT_RUNNING: only expected, stopped (when expected), saved, and settings are consulted.
    if facts.program == crate::Fact::word(NOT_RUNNING) {
        fill_not_running_facts(seat, bound, record, live_sess, global_dir, pass, now, skip_unreported_saved, &mut facts);
        crate::facts::between_turns(Some(record), crate::recipe::headless(record).then(|| crate::gather::Boot::read(proc_root).epoch.ok()).flatten(), &mut facts);
        return (facts.classify(), facts);
    }

    // 5. RUNNING: paused and frozen decide before any hook/pane/transcript reads.
    let rest_dir = pass.rest_dir();
    let rest_rec = crate::wake::read::rest_record_in(&rest_dir, seat);
    let (rest_fact, rest_why) =
        crate::wake::policy::rest_facts(&rest_rec, now, pass.owner_names());
    facts.paused = rest_fact;
    if let Some(w) = rest_why {
        facts.details.insert("paused".into(), w);
    }
    if !matches!(facts.paused, crate::Fact::Bool(false)) {
        return (facts.classify(), facts);
    }
    facts.frozen = read_flag(record, &mut facts, "frozen");
    if facts.frozen.truthy() {
        return (facts.classify(), facts);
    }

    // 6. Remaining running facts: listener, hookless, line, answered, turn, interrupted.
    let look = Look { seat, bound, record, census, src, now, quiet: &quiet, cache, live_sess };
    look.listener(pass, &mut facts);
    match crate::SeatRecord::from_bytes(&serde_json::to_vec(record).unwrap_or_default()) {
        Ok(typed) => {
            let (hookless, why) = crate::facts::hookless(Some(&typed));
            facts.hookless = hookless;
            if let Some(why) = why {
                facts.details.insert("hookless".into(), why);
            }
        }
        Err(_) => {
            facts.hookless = crate::Fact::Unknown;
        }
    }
    look.line(pass, &mut facts);
    apply_beaconless_detail(seat, record, &mut facts, pass, now);
    (facts.classify(), facts)
}

/// One seat name paired with its resolved record lookup result (`walk_all_records`).
type ResolvedSeat = (String, Result<Option<BoundRecord>, crate::Error>);

/// One registered seat's record paired with its state verdict (`SeatsDuty::records_and_verdicts`).
pub type SeatRecordVerdict = (Map<String, Value>, Result<String, String>);

/// One registered seat's record paired with its `seatevents` read (`SeatsDuty::seat_event_reads`).
pub type SeatEventReading = (String, Map<String, Value>, crate::seatevents::SeatRead);

impl SeatsDuty {
    pub(crate) fn pane_of(&self, seat: &str, record: Option<&Map<String, Value>>, census: &crate::census::Census) -> (Option<crate::host::Pane>, Option<String>) {
        struct NoChat;
        impl crate::gather::ChatReads for NoChat {
            fn roster(&self) -> Result<Map<String, Value>, String> { Err("the chat roster is not read by this verb".into()) }
            fn last_seen(&self, _seat: &str, _row: &Map<String, Value>) -> Result<Option<f64>, String> { Ok(None) }
        }
        let src = self.sources();
        let now = UtcTimestamp::now().map(|t| t.as_unix_f64()).unwrap_or(0.0);
        /// A test's runtime panes when bound (`with_runtime`), else the duty's pane host.
        struct Bound<'a> { duty: &'a SeatsDuty, host: DutyPanes<'a> }
        impl crate::gather::Panes for Bound<'_> {
            fn panes(&self, host: Option<&str>) -> Result<Vec<crate::host::Pane>, String> {
                let Some(bound) = &self.duty.panes_fn else { return self.host.panes(host) };
                Ok(bound()?.into_iter().map(|p| crate::host::Pane { handle: p.handle, title: p.title, alive: p.alive, leader: p.leader.map(i64::from), ..Default::default() }).collect())
            }
            fn tail(&self, host: Option<&str>, handle: &str, lines: usize, fresh: bool) -> Result<String, String> { self.host.tail(host, handle, lines, fresh) }
        }
        let panes = Bound { duty: self, host: DutyPanes::new(src, now, None) };
        let (stat, boot) = (crate::lifecycle::RealStat::at(&self.proc_root), crate::gather::Boot::read(&self.proc_root));
        let gatherer = crate::gather::Gatherer::new(crate::gather::Instruments {
            global_dir: &self.global_dir, settings: &panes.host.settings, chat: &NoChat, census: Ok(census), panes: &panes, stat: &stat, boot: &boot, now,
        });
        gatherer.pane_of(seat, record)
    }

    pub(super) fn sources(&self) -> Sources<'_> {
        Sources { global_dir: &self.global_dir, chat_dir: self.chat_dir.as_deref(), state_root: &self.state_root, proc_root: &self.proc_root, fact_settings: self.fact_settings.as_deref(), live: None, pane_tails: &self.pane_tails, pane_list_max_age_s: self.pane_list_max_age_s() }
    }

    pub(crate) fn pane_tail(&self, record: &Map<String, Value>, lines: usize, now: f64, fresh: bool) -> (Option<String>, Option<String>) {
        let Some(handle) = record.get("handle").and_then(Value::as_str).filter(|h| !h.is_empty()) else {
            return (None, Some("no pane binds this seat".to_owned()));
        };
        let panes = DutyPanes::new(self.sources(), now, None);
        match crate::gather::Panes::tail(&panes, record.get("pane_host").and_then(Value::as_str), handle, lines, fresh) {
            Ok(tail) => (Some(tail), None),
            Err(e) => (None, Some(e)),
        }
    }

    /// Whether the host of `record`'s pane ANSWERED with a list that holds no window by its handle. No answer, or a
    /// record that binds no pane, is no.
    pub(crate) fn pane_window_absent(&self, record: &Map<String, Value>, now: f64) -> bool {
        let Some(handle) = record.get("handle").and_then(Value::as_str).filter(|h| !h.is_empty()) else { return false };
        let panes = DutyPanes::new(self.sources(), now, None);
        crate::gather::Panes::panes(&panes, record.get("pane_host").and_then(Value::as_str)).is_ok_and(|list| list.iter().all(|p| p.handle != handle))
    }

    /// How long one host pane list answers which panes wrote (crate::panetail): 5 s by default, overridable by
    /// [`DutyTimings::pane_list_max_age_s`] in tests.
    pub fn pane_list_max_age_s(&self) -> f64 {
        self.timings.pane_list_max_age_s.filter(|s| s.is_finite() && *s >= 0.0).unwrap_or(PANE_LIST_MAX_AGE_S)
    }

    /// The account each named seat's running process is proven to spend, and how; `Err` says why it is UNKNOWN
    /// ([`crate::served::running_login`], the wall door's own proof). A process from before its home moved is proven too when
    /// a model answered it after the move while the account it was refused on is still at its limit. Only a Claude seat of
    /// this host has a login this reads.
    pub fn running_accounts(&self, seats: &[String]) -> std::collections::BTreeMap<String, Result<(String, String), String>> {
        if seats.is_empty() { return std::collections::BTreeMap::new(); }
        let (register, census, now) = (self.register(), self.walk_census_cached(), UtcTimestamp::now().map_or(0.0, UtcTimestamp::as_unix_f64));
        let held = crate::walldoor::Door::new(&self.global_dir).held().unwrap_or_default();
        seats.iter().map(|seat| {
            let read = || {
                let record = register.get_map(seat).ok().flatten().ok_or("its record does not read")?;
                if !matches!(record.get("harness").and_then(Value::as_str), None | Some("claude" | crate::recipe::CLAUDE_NATIVE)) {
                    return Err("its harness is no Claude login fleet reads".to_owned());
                }
                if crate::census::remote_node(&Value::Object(record.clone())).is_some() { return Err("it runs on another node".into()); }
                crate::served::running_login(&record, &self.main_starts(seat, &census)).or_else(|why| {
                    let home = Path::new(record.get("config_home").and_then(Value::as_str).unwrap_or("").trim());
                    let number = |key: &str| held.get(seat).and_then(|entry| entry.get(key)).and_then(Value::as_f64);
                    let moved = crate::served::home_moved(home).filter(|moved| number("since").is_some_and(|since| since < *moved) && number("until").is_some_and(|until| until > now));
                    moved.filter(|moved| crate::served::answered_since(&record, *moved).is_some()).and_then(|_| crate::rehome::account_of(home))
                        .map(|account| (account, "a model answered it after the switch, while its account before it was at its limit".to_owned()))
                        .ok_or(why)
                })
            };
            (seat.clone(), read())
        }).collect()
    }

    /// Each named seat's verdict over one census walk. No seat named walks nothing: the walk reads every process on the
    /// node, which is the node's size, not a seat's, and with no seat to read its answer is dropped. The walk may be up
    /// to `CENSUS_CACHE_TTL` old: a page or a list reads this. A caller that ACTS on the word reads
    /// [`SeatsDuty::verdicts_now`].
    pub fn verdicts(&self, seats: &[String]) -> std::collections::BTreeMap<String, Result<String, String>> {
        if seats.is_empty() {
            return std::collections::BTreeMap::new();
        }
        if self.census_fn.is_some() {
            return self.verdicts_over(seats, || self.walk_census_cached());
        }
        let ttl = self.census_ttl();
        if ttl.is_zero() {
            return self.verdicts_over(seats, || self.walk_census_cached());
        }
        let now = std::time::Instant::now();
        let mut out = std::collections::BTreeMap::new();
        let mut missing = Vec::new();
        if let Ok(cache) = self.verdict_cache.lock() {
            for seat in seats {
                if let Some((at, verdict)) = cache.entries.get(seat) {
                    if now.saturating_duration_since(*at) < ttl {
                        out.insert(seat.clone(), verdict.clone());
                        continue;
                    }
                }
                missing.push(seat.clone());
            }
        } else {
            missing.extend(seats.iter().cloned());
        }
        if missing.is_empty() {
            return out;
        }
        let fresh = self.verdicts_over(&missing, || self.walk_census_cached());
        let done_at = std::time::Instant::now();
        if let Ok(mut cache) = self.verdict_cache.lock() {
            cache.entries.retain(|_, (at, _)| done_at.saturating_duration_since(*at) < ttl);
            for (seat, verdict) in &fresh {
                if !cache.entries.contains_key(seat) && cache.entries.len() >= super::VERDICT_CACHE_CAP {
                    if let Some(oldest) = cache.entries.iter().min_by_key(|(_, (at, _))| *at).map(|(k, _)| k.clone()) {
                        cache.entries.remove(&oldest);
                    }
                }
                cache.entries.insert(seat.clone(), (done_at, verdict.clone()));
            }
        }
        out.extend(fresh);
        out
    }

    /// [`SeatsDuty::verdicts`] for a reader that prints the word or hands out work by it: a seat Fleet types its
    /// messages into reads `Listening`, as `fleet seat state` and the Agents page say it
    /// ([`crate::state::shown_with_reason`]). The bare word lost the reason, so the capacity board called an idle Devin
    /// deaf and gave it no lanes.
    pub fn verdicts_by_reason(&self, seats: &[String]) -> std::collections::BTreeMap<String, Result<String, String>> {
        use crate::state::{LISTENING, NOT_LISTENING, TYPED_TO};
        let mut out = self.verdicts(seats);
        let unheard: Vec<String> = out.iter().filter(|(_, word)| matches!(word, Ok(w) if w == NOT_LISTENING)).map(|(seat, _)| seat.clone()).collect();
        if unheard.is_empty() {
            return out;
        }
        let (census, mut pass) = (self.walk_census_cached(), self.verdict_lazy_pass());
        for seat in unheard {
            let read = self.verdict_lazy_with_pass(&seat, &census, &self.proc_root, &mut pass);
            if matches!(&read, Ok((v, _)) if v.state == NOT_LISTENING && v.reason == TYPED_TO) {
                out.insert(seat, Ok(LISTENING.to_owned()));
            }
        }
        out
    }

    /// [`SeatsDuty::verdicts`] over a walk made by this call, for a caller that moves work on the answer (the handoff
    /// door, the daily dead-seat sweep, a review reroute): a seat started by hand inside the cache's ten seconds would
    /// read Gone there, and its rows would leave a live seat.
    pub fn verdicts_now(&self, seats: &[String]) -> std::collections::BTreeMap<String, Result<String, String>> {
        self.verdicts_over(seats, || self.walk_census())
    }

    /// Evaluate state verdicts for `seats` against a caller-supplied `census` and `proc_root` over ONE
    /// register read, ONE `LiveCache`, and ONE `FactPass`, using the lazy classifier.
    pub fn verdicts_with_census(
        &self,
        seats: &[String],
        census: &crate::census::Census,
        proc_root: &Path,
    ) -> std::collections::BTreeMap<String, Result<String, String>> {
        if seats.is_empty() {
            return std::collections::BTreeMap::new();
        }
        let (register, live) = (self.register(), crate::gather::LiveCache::default());
        let roster: std::cell::OnceCell<record::RosterView> = std::cell::OnceCell::new();
        let lineage: std::cell::OnceCell<Option<Map<String, Value>>> = std::cell::OnceCell::new();
        let mut pass = FactPass::new(&self.global_dir, &self.state_root);
        let src = Sources { proc_root, live: Some(&live), ..self.sources() };
        seats.iter().map(|seat| {
            let word = match self.resolve_record_with_lineage(&register, seat, &roster, &lineage) {
                Ok(Some((bound, record))) => Ok(verdict_only_with_proc(seat, &bound, &record, census, src, &mut pass).to_owned()),
                Ok(None) => Err("no seat record".to_owned()),
                Err(err) => Err(format!("the register did not read: {err}")),
            };
            (seat.clone(), word)
        }).collect()
    }

    fn verdicts_over(&self, seats: &[String], walk: impl FnOnce() -> crate::census::Census) -> std::collections::BTreeMap<String, Result<String, String>> {
        if seats.is_empty() {
            return std::collections::BTreeMap::new();
        }
        let (register, census, live) = (self.register(), walk(), crate::gather::LiveCache::default());
        let roster: std::cell::OnceCell<record::RosterView> = std::cell::OnceCell::new();
        let lineage: std::cell::OnceCell<Option<Map<String, Value>>> = std::cell::OnceCell::new();
        let mut pass = FactPass::new(&self.global_dir, &self.state_root);
        let src = Sources { live: Some(&live), ..self.sources() };
        seats.iter().map(|seat| {
            let word = match self.resolve_record_with_lineage(&register, seat, &roster, &lineage) {
                Ok(Some((bound, record))) => Ok(verdict_only_with_proc(seat, &bound, &record, &census, src, &mut pass).to_owned()),
                Ok(None) => Err("no seat record".to_owned()),
                Err(err) => Err(format!("the register did not read: {err}")),
            };
            (seat.clone(), word)
        }).collect()
    }

    /// Every registered seat's record and its state verdict over ONE register read, ONE census walk,
    /// and ONE `FactPass` (so callers like `timer:kernel:tick:idle-seat` never read all seat records twice).
    pub fn records_and_verdicts(&self) -> Result<BTreeMap<String, SeatRecordVerdict>, String> {
        fleetd_bones::clock::note_spent("seat_verdicts", || self.records_and_verdicts_read())
    }

    fn records_and_verdicts_read(&self) -> Result<BTreeMap<String, SeatRecordVerdict>, String> {
        let register = self.register();
        let names = register.names().map_err(|e| format!("the register did not read: {e}"))?;
        if let Ok(mut cache) = self.seat_records.lock() {
            cache.retain_names(&register, &names);
        }
        if names.is_empty() {
            return Ok(std::collections::BTreeMap::new());
        }
        let records: Vec<(String, Map<String, Value>)> = names
            .into_iter()
            .filter_map(|seat| self.cached_seat_record(&register, &seat).ok().flatten().map(|m| (seat, (*m).clone())))
            .collect();
        if records.is_empty() {
            return Ok(std::collections::BTreeMap::new());
        }
        let opts = self.walk_options_from_records(records.iter().map(|(_, rec)| rec));
        let (census, live) = (self.walk_census_cached_with_options(&opts), crate::gather::LiveCache::default());
        let mut pass = FactPass::new(&self.global_dir, &self.state_root);
        let src = Sources { live: Some(&live), ..self.sources() };
        Ok(records
            .into_iter()
            .map(|(seat, record)| {
                let state = verdict_only_with_proc(&seat, &seat, &record, &census, src, &mut pass).to_owned();
                (seat, (record, Ok(state)))
            })
            .collect())
    }

    /// Lazy seat-events snapshot over ONE register read, ONE census walk, and ONE `FactPass`:
    /// short-circuits archived/retired/parked/paused/frozen/non-crashed-stopped seats without running
    /// `saved_settings` or `relaunch_at_once` for them, computing `saved_false` only for `Crashed` or
    /// deaf `Working` seats and `at_once` only for `Stuck` seats (exact parity with `seatevents::Owner::scan`).
    pub fn seat_event_reads(&self) -> Result<Vec<SeatEventReading>, String> {
        let register = self.register();
        let names = register.names().map_err(|e| format!("the register did not read: {e}"))?;
        if let Ok(mut cache) = self.seat_records.lock() {
            cache.retain_names(&register, &names);
        }
        if names.is_empty() {
            return Ok(Vec::new());
        }
        let roster: std::cell::OnceCell<record::RosterView> = std::cell::OnceCell::new();
        let lineage: std::cell::OnceCell<Option<Map<String, Value>>> = std::cell::OnceCell::new();
        let resolved: Vec<(String, BoundRecord)> = names
            .into_iter()
            .filter_map(|seat| {
                self.resolve_record_with_lineage(&register, &seat, &roster, &lineage)
                    .ok()
                    .flatten()
                    .map(|bound| (seat, bound))
            })
            .collect();
        if resolved.is_empty() {
            return Ok(Vec::new());
        }
        let opts = self.walk_options_from_records(resolved.iter().map(|(_, (_, rec))| rec));
        let census = self.walk_census_cached_with_options(&opts);
        let live = crate::gather::LiveCache::default();
        let mut pass = FactPass::new(&self.global_dir, &self.state_root);
        let src = Sources { live: Some(&live), ..self.sources() };
        Ok(resolved
            .into_iter()
            .map(|(seat, (bound, record))| {
                let (mut verdict, mut facts) = verdict_facts_with_proc(&seat, &bound, &record, &census, src, &mut pass, true);
                let no_listener = facts.listener.as_word() == Some(crate::state::LISTENER_NONE);
                let hookless = facts.hookless == crate::Fact::Bool(true);
                let needs_saved = verdict.state == crate::state::CRASHED
                    || (verdict.state == crate::state::WORKING && no_listener && !hookless);
                let saved_false = if !needs_saved {
                    false
                } else {
                    let live_sess = census
                        .rows
                        .iter()
                        .find(|r| r.seat.as_deref() == Some(bound.as_str()) && !r.child)
                        .and_then(|r| r.session.as_deref());
                    if read_saved(&self.global_dir, &bound, &record, live_sess, &mut facts).is_some() && verdict.state == crate::state::CRASHED {
                        verdict = facts.classify();
                    }
                    facts.saved == crate::Fact::Bool(false)
                };
                let at_once = if verdict.state == crate::state::STUCK {
                    self.relaunch_at_once(&seat, Some(&record))
                } else {
                    String::new()
                };
                let helpers = if verdict.state == crate::state::STUCK || (verdict.state == crate::state::WORKING && no_listener) {
                    self.helpers_running_with_census(&record, &census)
                } else {
                    Some(0)
                };
                let read = crate::seatevents::SeatRead {
                    state: verdict.state.to_owned(),
                    reason: verdict.reason,
                    saved_false,
                    no_listener,
                    hookless,
                    at_once,
                    helpers,
                };
                (seat, record, read)
            })
            .collect())
    }

    /// Resolve every registered seat's record once, sharing the roster and lineage reads, and walk the process census once.
    fn walk_all_records(&self) -> Result<(Vec<ResolvedSeat>, crate::census::Census), String> {
        let register = self.register();
        let names = register.names().map_err(|e| format!("the register did not read: {e}"))?;
        if let Ok(mut cache) = self.seat_records.lock() {
            cache.retain_names(&register, &names);
        }
        if names.is_empty() {
            return Ok((Vec::new(), crate::census::Census::default()));
        }
        let roster: std::cell::OnceCell<record::RosterView> = std::cell::OnceCell::new();
        let lineage: std::cell::OnceCell<Option<Map<String, Value>>> = std::cell::OnceCell::new();
        let resolved: Vec<ResolvedSeat> = names
            .into_iter()
            .map(|seat| {
                let res = self.resolve_record_with_lineage(&register, &seat, &roster, &lineage);
                (seat, res)
            })
            .collect();
        let opts = self.walk_options_from_records(
            resolved.iter().filter_map(|(_, res)| res.as_ref().ok().and_then(|o| o.as_ref()).map(|(_, rec)| rec)),
        );
        let census = self.walk_census_cached_with_options(&opts);
        Ok((resolved, census))
    }

    /// Lazy verdict views for `fleet seat list`, `seat status`, and `seat board`: shares ONE register read,
    /// ONE census walk, ONE `LiveCache`, and ONE `FactPass`, short-circuiting retired/archived/parked/stopped
    /// seats via `verdict_facts_with_proc` so non-running seats never trigger transcript tail reads.
    pub(super) fn seat_views(&self) -> Result<Vec<SeatView>, String> {
        let (resolved, census) = self.walk_all_records()?;
        if resolved.is_empty() {
            return Ok(Vec::new());
        }
        let live = crate::gather::LiveCache::default();
        let mut pass = FactPass::new(&self.global_dir, &self.state_root);
        let src = Sources { live: Some(&live), ..self.sources() };
        Ok(resolved.into_iter().map(|(seat, res)| view_of(seat, res, &census, src, &mut pass)).collect())
    }

    /// [`Self::seat_views`]' state and reason for records the caller already read (the console's seat pages), over this
    /// duty's census of `proc_root`, which is handed back for the caller's other readings. THE CLASS: the Agents page
    /// stated seats by a second rule and read 26 Asleep and 21 Gone seats of `fleet seat list` as Unknown. A name the
    /// register does not hold is judged by the record handed in.
    pub fn record_states(&self, proc_root: &Path, records: &[(String, Map<String, Value>)]) -> (Vec<(&'static str, String)>, crate::census::Census) {
        let census = self.walk_census_cached_at(proc_root, &self.walk_options_from_records(records.iter().map(|(_, rec)| rec)));
        let register = self.register();
        let (roster, lineage) = (std::cell::OnceCell::new(), std::cell::OnceCell::new());
        let live = crate::gather::LiveCache::default();
        let mut pass = FactPass::new(&self.global_dir, &self.state_root);
        let src = Sources { live: Some(&live), proc_root, ..self.sources() };
        let states = records.iter().map(|(seat, record)| {
            let res = match self.resolve_record_with_lineage(&register, seat, &roster, &lineage) {
                Ok(None) => Ok(Some((seat.clone(), record.clone()))),
                read => read,
            };
            let view = view_of(seat.clone(), res, &census, src, &mut pass);
            (view.state, view.reason)
        }).collect();
        (states, census)
    }

    pub fn seat_reads(&self) -> Result<Vec<SeatReading>, String> {
        let (resolved, census) = self.walk_all_records()?;
        if resolved.is_empty() {
            return Ok(Vec::new()); // no seat: no census walk, as `verdicts`
        }
        let live = crate::gather::LiveCache::default();
        let mut pass = FactPass::new(&self.global_dir, &self.state_root);
        Ok(resolved.into_iter().map(|(seat, res)| {
            let read = match res {
                Ok(Some((bound, record))) => {
                    let facts = facts_of_with_proc(&seat, &bound, &record, &census, Sources { live: Some(&live), ..self.sources() }, &mut pass);
                    Ok((record, facts.classify(), facts))
                }
                Ok(None) => Err("no seat record".to_owned()),
                Err(err) => Err(format!("its record did not read: {err}")),
            };
            SeatReading { seat, read }
        }).collect())
    }

    /// Each seat's program fact. A name no register records has no harness, comm, session or home to judge it by, so it
    /// is held to every absence rule a recorded seat could face (`unrecorded_program`): it proves itself running by a
    /// process carrying its name, and it reads gone only when nothing carries its name, no unnamed harness main of any
    /// recorded kind may be it, and nothing of it was seen live. THE CLASS: two record-less names in the capacity
    /// roster (a legacy register file, a month-old slots memo) answered "no seat record", so nothing proved them gone,
    /// and a spent agy account no live seat drew (acct2, 0% left) bound the antigravity family EMPTY while its one
    /// working seat drew acct1 at 94%.
    pub fn programs(&self, seats: &[String]) -> std::collections::BTreeMap<String, Result<String, String>> {
        let walk_opts = self.walk_options();
        let census = self.walk_census_cached_with_options(&walk_opts);
        self.programs_over(seats, &walk_opts, census)
    }

    /// [`SeatsDuty::programs`] over a walk made by this call, for a caller about to type into the seat's pane.
    pub fn programs_now(&self, seats: &[String]) -> std::collections::BTreeMap<String, Result<String, String>> {
        self.programs_over(seats, &self.walk_options(), self.walk_census())
    }

    /// Each seat's program fact against a caller-supplied `census` and `proc_root`, over ONE
    /// `FactPass`, ONE `LiveCache`, ONE `RosterView`, and ONE lineage read — skipping transcript,
    /// saved/settings, live-set, archive, listener, turn, and line reads that only full verdicts need.
    pub fn programs_with_census(
        &self,
        seats: &[String],
        census: &crate::census::Census,
        proc_root: &Path,
    ) -> std::collections::BTreeMap<String, Result<String, String>> {
        let walk_opts = crate::census::WalkOptions { state_dir: Some(self.state_root.clone()), ..Default::default() };
        self.programs_over_with_proc(seats, &walk_opts, census, proc_root)
    }

    fn programs_over(&self, seats: &[String], walk_opts: &crate::census::WalkOptions, census: crate::census::Census) -> std::collections::BTreeMap<String, Result<String, String>> {
        self.programs_over_with_proc(seats, walk_opts, &census, &self.proc_root)
    }

    fn programs_over_with_proc(&self, seats: &[String], walk_opts: &crate::census::WalkOptions, census: &crate::census::Census, proc_root: &Path) -> std::collections::BTreeMap<String, Result<String, String>> {
        let register = self.register();
        let now = UtcTimestamp::now().map_or(0.0, UtcTimestamp::as_unix_f64);
        let src = Sources { proc_root, ..self.sources() };
        let mut pass = FactPass::new(&self.global_dir, &self.state_root);
        // Lazy: non-hookless or running seats never read pane_list_max_age_s or touch a pane host.
        let quiet: std::cell::OnceCell<DutyPanes<'_>> = std::cell::OnceCell::new();
        // Read once across all unrecorded seats in this call instead of re-reading `.roster.json` / `actors.json` per seat.
        let roster: std::cell::OnceCell<record::RosterView> = std::cell::OnceCell::new();
        let lineage: std::cell::OnceCell<Option<Map<String, Value>>> = std::cell::OnceCell::new();
        let pane_cache = crate::gather::LiveCache::default();
        // Read once, and only when a name with no record is asked: the pids whose own environ names an asked seat.
        let named: std::cell::OnceCell<Result<BTreeMap<String, Vec<i32>>, String>> = std::cell::OnceCell::new();
        seats.iter().map(|seat| {
            let word = match self.resolve_record_with_lineage(&register, seat, &roster, &lineage) {
                Ok(Some((bound, record))) => {
                    let mut facts = crate::state::Facts::default();
                    let (prog, why) = program_fact(seat, &bound, &record, census, src, &mut pass, now);
                    facts.program = prog;
                    if let Some(why) = why { facts.details.insert("program".into(), why); }
                    if facts.program != crate::Fact::word(crate::state::RUNNING)
                        && record.get("harness").and_then(Value::as_str).is_some_and(|h| crate::recipe::hookless(h, Some(&record)))
                    {
                        hookless_pane_program(quiet.get_or_init(|| DutyPanes::new(src, now, None)), &pane_cache, &record, &bound, census, src.proc_root, &mut facts);
                    }
                    match facts.program {
                        crate::Fact::Word(word) => Ok(word),
                        _ => Err(facts.details.remove("program").unwrap_or_else(|| "the program fact did not read".to_owned())),
                    }
                }
                Ok(None) => {
                    let named = named.get_or_init(|| {
                        let names = seats.iter().cloned().collect();
                        let proc = crate::census::RealProc { root: proc_root.to_path_buf() };
                        if proc_root == self.proc_root {
                            match self.named_env.lock() {
                                Ok(guard) => {
                                    let mut snap = guard.clone();
                                    drop(guard);
                                    let res = crate::census::named_processes_cached(&proc, &names, walk_opts, &mut snap);
                                    if res.is_ok() {
                                        if let Ok(mut g) = self.named_env.lock() {
                                            *g = snap;
                                        }
                                    }
                                    res
                                }
                                Err(_) => crate::census::named_processes(&proc, &names, walk_opts),
                            }
                        } else {
                            crate::census::named_processes(&proc, &names, walk_opts)
                        }
                    });
                    let (prog, why) = unrecorded_program(seat, named, census, src, &mut pass, now);
                    match prog {
                        crate::Fact::Word(word) => Ok(word),
                        _ => Err(why.unwrap_or_else(|| "the program fact did not read".to_owned())),
                    }
                }
                Err(err) => Err(format!("the register did not read: {err}")),
            };
            (seat.clone(), word)
        }).collect()
    }

    pub(super) fn roster_view(&self) -> record::RosterView {
        let now = UtcTimestamp::now().map(|t| t.unix_parts().0).unwrap_or(0);
        self.chat_dir.as_deref().and_then(|d| record::read_roster_view(d, now).ok()).unwrap_or_default()
    }

    pub(super) fn resolve_record(&self, register: &Register, seat: &str) -> Result<Option<BoundRecord>, crate::Error> {
        if let Some(rec) = self.cached_seat_record(register, seat)? {
            return Ok(Some((seat.to_owned(), (*rec).clone())));
        }
        let view = self.roster_view();
        for old in record::former_names(&self.global_dir, seat, &view) {
            if let Ok(Some(rec)) = self.cached_seat_record(register, &old) {
                return Ok(Some((old, (*rec).clone())));
            }
        }
        Ok(None)
    }

    /// [`Self::resolve_record`] for a read: a former name reads the seat it is now, so a claim it holds is a live seat's
    /// and a question about it is answered. Never for a start: that name has no program of its own.
    pub(super) fn resolve_now(&self, register: &Register, seat: &str) -> Result<Option<BoundRecord>, crate::Error> {
        if let Some(found) = self.resolve_record(register, seat)? { return Ok(Some(found)); }
        let Some(Ok(now)) = self.current_name_of()(seat) else { return Ok(None) };
        Ok(self.cached_seat_record(register, &now)?.map(|rec| (now, (*rec).clone())))
    }

    pub(super) fn resolve_record_with_lineage(
        &self,
        register: &Register,
        seat: &str,
        roster: &std::cell::OnceCell<record::RosterView>,
        lineage: &std::cell::OnceCell<Option<Map<String, Value>>>,
    ) -> Result<Option<BoundRecord>, crate::Error> {
        if let Some(rec) = self.cached_seat_record(register, seat)? {
            return Ok(Some((seat.to_owned(), (*rec).clone())));
        }
        let view = roster.get_or_init(|| self.roster_view());
        let doc = lineage.get_or_init(|| record::read_lineage_opt(&self.global_dir));
        for old in record::former_names_with_lineage(seat, view, doc.as_ref()) {
            if let Ok(Some(rec)) = self.cached_seat_record(register, &old) {
                return Ok(Some((old, (*rec).clone())));
            }
        }
        Ok(None)
    }

    pub fn verdict(&self, seat: &str) -> Result<(crate::state::Verdict, crate::state::Facts), String> {
        self.verdict_with(seat, &self.walk_census(), &self.proc_root)
    }

    pub fn verdict_with(&self, seat: &str, census: &crate::census::Census, proc_root: &Path) -> Result<(crate::state::Verdict, crate::state::Facts), String> {
        self.verdict_with_panes(seat, census, proc_root, false)
    }

    /// Pass-scoped scratch state for [`Self::verdict_lazy_with_pass`]: shares register, roster view, rename lineage,
    /// settings, pane list (`LiveCache`), live-set and archive caches across every seat in a read-only sweep
    /// (`gc_loop::seat_archive`, `fleet chat seats`), dropped when the pass ends.
    pub fn verdict_lazy_pass(&self) -> VerdictPass<'_> {
        VerdictPass {
            pass: FactPass::new(&self.global_dir, &self.state_root),
            live: crate::gather::LiveCache::default(),
            register: self.register(),
            roster: std::cell::OnceCell::new(),
            lineage: std::cell::OnceCell::new(),
        }
    }

    /// Pass-shared lazy verdict classifier matching [`Self::verdict_lazy_with`], reusing `pass` across seats in one
    /// sweep so register, roster, lineage, settings, panes, live sets and archive books are read once per pass instead
    /// of once per seat.
    pub fn verdict_lazy_with_pass(
        &self,
        seat: &str,
        census: &crate::census::Census,
        proc_root: &Path,
        pass: &mut VerdictPass<'_>,
    ) -> Result<(crate::state::Verdict, crate::state::Facts), String> {
        let (bound, record) = self
            .resolve_record_with_lineage(&pass.register, seat, &pass.roster, &pass.lineage)
            .map_err(|e| format!("the register did not read: {e}"))?
            .ok_or_else(|| "no seat record".to_owned())?;
        Ok(verdict_facts_with_proc(
            seat,
            &bound,
            &record,
            census,
            Sources { proc_root, live: Some(&pass.live), ..self.sources() },
            &mut pass.pass,
            false,
        ))
    }

    /// Lazy verdict classifier matching [`Self::verdict_with`]'s `(Verdict, Facts)` on every fact consulted by
    /// `Facts::classify()` (including `facts.saved` on non-running states and `facts.details["listener"]` on running
    /// states), skipping transcript/hook/pane reads on non-running, parked, archived, and retired seats. Callers that
    /// also read `facts.saved`/`facts.settings` on running seats (e.g. `wall.rs`) must keep calling `verdict_with`.
    pub fn verdict_lazy_with(&self, seat: &str, census: &crate::census::Census, proc_root: &Path) -> Result<(crate::state::Verdict, crate::state::Facts), String> {
        let mut pass = self.verdict_lazy_pass();
        self.verdict_lazy_with_pass(seat, census, proc_root, &mut pass)
    }

    /// [`Self::verdict_lazy_with`] over this duty's own `proc_root`, reusing a caller-provided `census`.
    pub fn verdict_lazy_in(&self, seat: &str, census: &crate::census::Census) -> Result<(crate::state::Verdict, crate::state::Facts), String> {
        self.verdict_lazy_with(seat, census, &self.proc_root)
    }

    pub(crate) fn fact_pass(&self) -> FactPass<'_> {
        FactPass::new(&self.global_dir, &self.state_root)
    }

    pub(crate) fn boot_eval_with_record(
        &self,
        seat: &str,
        bound: &str,
        record: &Map<String, Value>,
        census: &crate::census::Census,
        pass: &mut FactPass<'_>,
    ) -> (String, String) {
        self.boot_eval_with_record_mode(seat, bound, record, census, pass, false)
    }

    /// Crash-only variant of [`Self::boot_eval_with_record`] for `seat-health`: skips `saved_and_settings`
    /// directory walks for non-running seats that cannot classify as `CRASHED` (`expected == false` or `stopped == true`).
    pub(crate) fn boot_eval_crash_with_record(
        &self,
        seat: &str,
        bound: &str,
        record: &Map<String, Value>,
        census: &crate::census::Census,
        pass: &mut FactPass<'_>,
    ) -> (String, String) {
        self.boot_eval_with_record_mode(seat, bound, record, census, pass, true)
    }

    fn boot_eval_with_record_mode(
        &self,
        seat: &str,
        bound: &str,
        record: &Map<String, Value>,
        census: &crate::census::Census,
        pass: &mut FactPass<'_>,
        skip_unreported_saved: bool,
    ) -> (String, String) {
        let (v, mut f) = verdict_facts_with_proc(seat, bound, record, census, self.sources(), pass, skip_unreported_saved);
        let why = f.details.get("program").cloned().unwrap_or(v.reason);
        let (state, why) = match recorded_process_gone_for_record(&self.proc_root, record, &why) {
            Some(gone) => {
                f.program = crate::Fact::word(crate::state::NOT_RUNNING);
                f.details.insert("program".into(), gone.clone());
                let now = UtcTimestamp::now().map(|t| t.as_unix_f64()).unwrap_or(0.0);
                let live_sess = census
                    .rows
                    .iter()
                    .find(|r| r.seat.as_deref() == Some(bound) && !r.child)
                    .and_then(|r| r.session.as_deref());
                fill_not_running_facts(seat, bound, record, live_sess, &self.global_dir, pass, now, skip_unreported_saved, &mut f);
                (f.classify().state.to_owned(), gone)
            }
            None => (v.state.to_owned(), why),
        };
        if state == crate::state::CRASHED && restart_fact(seat, record, pass, &mut f) {
            let v = f.classify();
            return (v.state.to_owned(), v.reason);
        }
        let why = match f.details.get("expected") {
            Some(stale) if state != crate::state::CRASHED && stale.starts_with(crate::wake::live_set::CARRIED_PAST) => stale.clone(),
            _ => why,
        };
        (state, why)
    }

    /// The last read before a stop cannot reuse a pane list or screen from before a new turn started.
    pub(crate) fn verdict_with_fresh_panes(&self, seat: &str) -> Result<(crate::state::Verdict, crate::state::Facts), String> {
        self.verdict_with_panes(seat, &self.walk_census(), &self.proc_root, true)
    }

    fn verdict_with_panes(&self, seat: &str, census: &crate::census::Census, proc_root: &Path, fresh_panes: bool) -> Result<(crate::state::Verdict, crate::state::Facts), String> {
        let (bound, record) = self.resolve_record(&self.register(), seat).map_err(|e| format!("the register did not read: {e}"))?.ok_or_else(|| "no seat record".to_owned())?;
        let mut pass = FactPass::new(&self.global_dir, &self.state_root);
        pass.fresh_panes = fresh_panes;
        let facts = facts_of_with_proc(seat, &bound, &record, census, Sources { proc_root, ..self.sources() }, &mut pass);
        Ok((facts.classify(), facts))
    }

    /// Pass-scoped scratch state for [`Self::beacon_facts_with`]: shares the settings snapshot, pane-list cache and
    /// fallback roster view across every seat of one beacon census pass, and is dropped when the pass ends (zero
    /// resident memory).
    pub fn beacon_facts_pass(&self) -> BeaconFactsPass {
        BeaconFactsPass {
            settings_map: read_settings_cached(&self.global_dir),
            max_age_s: self.pane_list_max_age_s(),
            cache: crate::gather::LiveCache::default(),
            roster_view: None,
            lineage: None,
        }
    }

    /// The three facts the beacon census and the queued relaunch actually read (`program`, `turn`, and their details),
    /// through the exact same `program_fact`, `hookless_pane_program`, `fact_pane` and `LiveReads::turn` readers as
    /// [`Self::verdict_with`], without computing `saved`/`settings`, `live_sets`, `archive_live`, `at_dialog` or
    /// `reads.line` that neither caller reads.
    pub fn beacon_facts_with(&self, seat: &str, census: &crate::census::Census, proc_root: &Path, pass: &mut BeaconFactsPass) -> Result<BeaconFacts, String> {
        let register = self.register();
        let bound_rec = match self.cached_seat_record(&register, seat).map_err(|e| format!("the register did not read: {e}"))? {
            Some(rec) => Some((seat.to_owned(), (*rec).clone())),
            None => {
                let rv = pass.roster_view.get_or_insert_with(|| self.roster_view());
                let lin = pass.lineage.get_or_insert_with(|| record::read_lineage_opt(&self.global_dir));
                let mut found = None;
                for old in record::former_names_with_lineage(seat, rv, lin.as_ref()) {
                    if let Ok(Some(rec)) = self.cached_seat_record(&register, &old) {
                        found = Some((old, (*rec).clone()));
                        break;
                    }
                }
                found
            }
        };
        let (bound, record) = bound_rec.ok_or_else(|| "no seat record".to_owned())?;
        // The clock is read per seat, as verdict_with's facts_of_with_proc reads it: one pass-start clock would hand a seat
        // read late in a long pass a stale now, which pane_progress persists as the pane's last-change time.
        let now = UtcTimestamp::now().map(|t| t.as_unix_f64()).unwrap_or(0.0);
        let src = Sources { proc_root, ..self.sources() };
        let Sources { global_dir, chat_dir, state_root, proc_root, fact_settings, .. } = src;
        let mut facts = crate::state::Facts::default();
        let mut fact_pass = FactPass::new(global_dir, state_root);
        fact_pass.settings_map = Some(pass.settings_map.clone());
        let (prog, prog_why) = program_fact(seat, &bound, &record, census, src, &mut fact_pass, now);
        facts.program = prog;
        if let Some(why) = prog_why {
            facts.details.insert("program".into(), why);
        }
        let quiet = DutyPanes {
            settings: DutyHostSettings { global: global_dir, state_root },
            tails: src.pane_tails,
            max_age_s: pass.max_age_s,
            fresh: false,
            now,
            covered: None,
        };
        hookless_pane_program(&quiet, &pass.cache, &record, &bound, census, proc_root, &mut facts);
        let live_sess = census.rows.iter().find(|r| r.seat.as_deref() == Some(bound.as_str()) && !r.child).and_then(|r| r.session.as_deref());
        let session = record.get("session").and_then(Value::as_str).or(live_sess);
        let hook_session = live_sess.or(session);
        let remote = crate::census::remote_node(&Value::Object(record.clone())).is_some();
        let running = facts.program == crate::Fact::word(crate::state::RUNNING);
        let file_settings = FileSettings { map: &pass.settings_map, state_root };
        let settings: &dyn crate::host::Settings = match fact_settings { Some(s) => s, None => &file_settings };
        let beat_chat = chat_dir.map(|d| crate::working::BeatChat(d.to_path_buf()));
        let chat = beat_chat.as_ref().map(|c| c as &dyn crate::gather::ChatReads);
        let reads = crate::gather::LiveReads { global_dir, proc_root, settings, panes: &quiet, now, cache: &pass.cache, chat };
        let pane = if remote || !running {
            None
        } else {
            let host = record.get("pane_host").and_then(Value::as_str);
            let rows = pass.cache.pane_list(host, || crate::gather::Panes::panes(&quiet, host));
            fact_pane(global_dir, seat, &bound, &record, rows, census, settings)
        };
        let alive = crate::gather::turn_alive(&crate::lifecycle::RealStat::at(proc_root), Some(&record), &facts.program);
        let (turn, turn_why) = reads.turn(Some(&record), pane.as_ref(), hook_session, alive);
        Ok(BeaconFacts {
            program: facts.program,
            program_detail: facts.details.remove("program"),
            turn,
            turn_detail: turn_why.filter(|w| !w.is_empty()),
            pane_quiet_s: pane.and_then(|p| p.last_output_s),
        })
    }

    /// Why no agent of `seat` runs, or None, reusing an already-walked `census` instead of walking `/proc` again
    /// (`BeaconPaneSeams::no_agent` on the beacon pass, right after `census.walk`).
    pub fn no_agent_with(&self, seat: &str, census: &crate::census::Census) -> Option<String> {
        let mut pass = self.beacon_facts_pass();
        match self.beacon_facts_with(seat, census, &self.proc_root, &mut pass) {
            Err(e) => Some(format!("its program did not read ({e})")),
            Ok(facts) if facts.program.as_word() != Some(crate::state::RUNNING) => {
                Some(facts.program_detail.filter(|w| !w.is_empty()).unwrap_or_else(|| "no live agent of this seat".to_owned()))
            }
            Ok(_) => None,
        }
    }

    /// A claim holder's word for a page, over a walk made by this call. `fab work release --stale` frees the lease on
    /// this word, so it never reads the cached walk.
    pub fn holder_liveness_now(&self, holder: &str, session: Option<&str>) -> Option<&'static str> {
        self.holder_liveness_over(holder, session, self.walk_census())
    }

    /// Pass-scoped holder liveness lookup (`"live"`, `"stale"`, `"unknown"`) for `fleet chat claims`: shares one
    /// `Register`, `FactPass`, roster/lineage view, and per-holder cache across all claim rows in one pass, and
    /// evaluates only `retired`/`archived`/`park`/`program`/`elsewhere` without reading transcripts or hook edges.
    #[allow(clippy::type_complexity)]
    pub fn holder_liveness_fn<'a>(
        &'a self,
        proc_root: &'a Path,
    ) -> Box<dyn FnMut(&str, &crate::census::Census) -> Result<&'static str, String> + 'a> {
        let register = self.register();
        let mut pass = FactPass::new(&self.global_dir, &self.state_root);
        let roster = std::cell::OnceCell::new();
        let lineage = std::cell::OnceCell::new();
        let mut seen: std::collections::HashMap<String, Result<&'static str, String>> = std::collections::HashMap::new();
        Box::new(move |seat: &str, census: &crate::census::Census| {
            if let Some(hit) = seen.get(seat) {
                return hit.clone();
            }
            let res = (|| -> Result<&'static str, String> {
                let (bound, record) = self
                    .resolve_record_with_lineage(&register, seat, &roster, &lineage)
                    .map_err(|e| format!("the register did not read: {e}"))?
                    .ok_or_else(|| "no seat record".to_owned())?;
                let facts = holder_liveness_facts_with_proc(
                    seat,
                    &bound,
                    &record,
                    census,
                    Sources { proc_root, ..self.sources() },
                    &mut pass,
                );
                let state = if facts.retired.truthy() || facts.archived.truthy() {
                    if census.complete() { "stale" } else { "unknown" }
                } else if !matches!(facts.retired, crate::Fact::Bool(false))
                    || !matches!(facts.archived, crate::Fact::Bool(false))
                    || !matches!(facts.park, crate::Fact::Bool(false))
                    || (facts.elsewhere.truthy() && facts.program != crate::Fact::word(crate::state::RUNNING))
                {
                    "unknown"
                } else if facts.program == crate::Fact::word(crate::state::RUNNING) {
                    "live"
                } else if facts.program == crate::Fact::word(crate::state::NOT_RUNNING) {
                    if census.complete() { "stale" } else { "unknown" }
                } else {
                    "unknown"
                };
                Ok(state)
            })();
            seen.insert(seat.to_owned(), res.clone());
            res
        })
    }

    fn holder_liveness_over(&self, holder: &str, session: Option<&str>, census: crate::census::Census) -> Option<&'static str> {
        let mut pass = FactPass::new(&self.global_dir, &self.state_root);
        crate::census::holder_liveness(&census, holder, session, &mut |holder| match self.resolve_now(&self.register(), holder) {
            Ok(None) => Ok(None),
            Ok(Some((bound, rec))) => Ok(Some(holder_liveness_facts_with_proc(holder, &bound, &rec, &census, self.sources(), &mut pass))),
            Err(err) => Err(err.to_string()),
        })
        .ok()
    }

    pub(crate) fn session_turn(&self, session: &str, now: f64, record: &Map<String, Value>) -> (Option<&'static str>, String) {
        let settings = read_settings_cached(&self.global_dir).ok();
        let setting = |key: &str| settings.as_ref().and_then(|map| map.get(key).cloned());
        let hook_recent_s = crate::gather::HOOK_RECENT_DEFAULT_S;
        let working_write_s = crate::working::WORKING_WRITE_DEFAULT_S;
        let turn_stall_s = setting("seats.turn_stall_s").and_then(|v| v.as_f64()).filter(|s| s.is_finite()).unwrap_or_else(|| super::settings::shipped_num("seats.turn_stall_s"));
        crate::gather::session_hook_turn(&self.global_dir, session, now, record, hook_recent_s, turn_stall_s, working_write_s)
    }

    /// Every registered seat's process fields read again from `census` ([`crate::wake::rebind::refresh_process`]), on the seat waker's live-set pass, and THE PANE FOLLOWS THE PROCESS too: a seat whose recorded pane the host no longer lists alive (orphaned and disconnected, or gone) is rebound ([`crate::wake::rebind::rebind_seat`], `fleet seat rebind --apply`'s own path) to the one live pane its process runs in.
    pub fn refresh_processes(&self, census: &crate::census::Census, held: &BTreeSet<String>) -> String {
        let now = fleetd_infra::time::unix_now_ns().map_or(0.0, |ns| ns as f64 * 1e-9);
        self.refresh_processes_at(census, held, now)
    }

    pub(super) fn refresh_processes_at(&self, census: &crate::census::Census, held: &BTreeSet<String>, now: f64) -> String {
        use crate::wake::rebind::{note_pane_key, refresh_process, refresh_process_with_record, RebindOutcome, Refreshed};
        let register = self.register();
        let Ok((records, seats)) = self.records_and_names_shared_at(now) else { return "process refresh: the register did not read".to_owned() };
        let panes = self.read_keyed_panes();
        // Whatever MOVES looks for itself: this census is a saved walk (the caller's live-set pass may answer from
        // the ten-second cache), so a row in it may name a process that has ended or a pid since reused. The rebind
        // below moves a seat's record onto a pane, so a seat whose rows /proc no longer proves by pid and starttime is
        // left for a later pass; the live set the caller writes keeps the whole saved walk.
        let rows_proven = |seat: &str| census.rows.iter().filter(|r| r.seat.as_deref() == Some(seat) && !r.child && !r.headless)
            .all(|r| crate::wake::rebind::proc_birth_identity(&self.proc_root, r.pid).is_some_and(|id| id == format!("proc:{}", r.starttime)));
        let (mut bound, mut cleared, mut failed, mut kept, mut placed, mut rebound) = (0, 0, 0, 0, 0, Vec::new());
        let mut runs = Vec::new();
        for seat in &seats {
            if held.contains(seat) && !census.rows.iter().any(|r| r.seat.as_deref() == Some(seat.as_str()) && !r.child && !r.headless) {
                kept += 1;
                continue;
            }
            let cached = records.get(seat);
            let res = match cached {
                Some(rec) => refresh_process_with_record(&register, seat, rec.as_ref(), census, &self.proc_root),
                None => refresh_process(&register, seat, census, &self.proc_root),
            };
            let mut changed = false;
            match res {
                Ok(Refreshed::Bound(_)) => { bound += 1; changed = true; }
                Ok(Refreshed::Cleared(_)) => { cleared += 1; changed = true; }
                Ok(_) => {}
                Err(_) => failed += 1,
            }
            let Ok((panes, keys)) = panes.as_ref() else { continue };
            let fresh;
            let record: &Map<String, Value> = match cached {
                Some(rec) if !changed => rec.as_ref(),
                _ => match register.get_map(seat) {
                    Ok(Some(rec)) => { fresh = rec; &fresh }
                    _ => continue,
                },
            };
            let gone = ["retired", "archived"].iter().any(|k| record.get(*k).is_some_and(|v| !v.is_null() && v != &json!(false)));
            let lost = record.get("handle").and_then(Value::as_str).filter(|h| !h.is_empty()).is_some_and(|h| !panes.iter().any(|p| p.alive && p.handle == h));
            if !gone && !lost {
                match note_pane_key(&register, seat, record, keys) {
                    Ok(wrote) => placed += usize::from(wrote),
                    Err(_) => failed += 1,
                }
                let pane = record.get("handle").and_then(Value::as_str).and_then(|h| panes.iter().find(|p| p.alive && p.handle == h));
                if let Some((pane, key)) = pane.and_then(|p| Some((p, keys.get(&p.handle)?))) {
                    let in_it = |r: &crate::census::Row| r.pane.as_deref() == Some(pane.handle.as_str()) || (pane.leader.is_some() && r.leader == pane.leader);
                    if census.rows.iter().any(|r| r.seat.as_deref() == Some(seat.as_str()) && !r.child && !r.headless && in_it(r)) && rows_proven(seat) {
                        runs.push((seat.as_str(), pane.handle.as_str(), key.as_str()));
                    }
                }
            }
            if gone || !lost || !rows_proven(seat) || !census.rows.iter().any(|r| r.seat.as_deref() == Some(seat.as_str()) && !r.child && !r.headless) {
                continue;
            }
            if let RebindOutcome::Rebound(line) | RebindOutcome::Adopted(line) = self.rebind_seat(seat, census, panes, &self.proc_root, true, || {}) {
                rebound.push(line);
                if let Ok(Some(record)) = register.get_map(seat) {
                    placed += usize::from(note_pane_key(&register, seat, &record, keys).unwrap_or(false));
                }
            }
        }
        if bound > 0 || cleared > 0 || !rebound.is_empty() {
            self.invalidate_census_cache();
        }
        let mut tidied = panes.as_ref().map_or_else(|_| Vec::new(), |(panes, _)| self.close_dead_tabs(panes, &runs));
        if panes.is_ok() {
            tidied.extend(self.fit_panes(&runs));
        }
        let panes_said = match &panes {
            Ok(_) if rebound.is_empty() => String::new(),
            Ok(_) => format!("; panes: {}", rebound.join(", ")),
            Err(why) => format!("; panes unread ({why}), no lost pane rebound"),
        };
        let panes_said = format!("{panes_said}{}{}", if placed > 0 { format!("; {placed} pane places noted") } else { String::new() },
            if tidied.is_empty() { String::new() } else { format!("; {}", tidied.join("; ")) });
        format!("processes: {bound} bound, {cleared} cleared{}{}{panes_said}", if kept > 0 { format!(", {kept} kept for the mass-crash pass") } else { String::new() },
            if failed > 0 { format!(", {failed} unread") } else { String::new() })
    }

    pub fn agy_live(&self, seat: &str, record: &Map<String, Value>) -> Result<Option<(String, String)>, String> {
        self.agy_live_with(seat, record, &self.walk_census())
    }

    /// [`Self::agy_live`] against a caller-supplied fresh process `census` (e.g. one pass-scoped walk in autoswitch).
    pub fn agy_live_with(&self, seat: &str, record: &Map<String, Value>, census: &crate::census::Census) -> Result<Option<(String, String)>, String> {
        let text = |k: &str| record.get(k).and_then(Value::as_str).filter(|s| !s.is_empty());
        let recorded = record.get("session_pid").and_then(Value::as_i64);
        let pids: BTreeSet<i32> = census.rows.iter().filter(|r| !r.child && !r.headless && !census.stranger(r.pid))
            .filter(|r| r.seat.as_deref() == Some(seat) || (text("handle").is_some() && r.pane.as_deref() == text("handle")) || recorded == Some(i64::from(r.pid)))
            .map(|r| r.pid).collect();
        match pids.len() {
            0 => census.absence(seat).map(|()| None).map_err(|why| format!("{why}, so it cannot prove absence")),
            1 => crate::census::agy_presence(&self.proc_root, *pids.iter().next().unwrap_or(&0)).map(Some),
            n => Err(format!("the seat has {n} possible processes")),
        }
    }

    /// The seat's newest proof of progress after `since` ([`crate::wallpark::Seams::progress`]): an agy seat's live
    /// conversation (its `brain/<id>` transcript or its `conversations/<id>.db`, by the presence lock its one process
    /// holds, [`Self::agy_live`]) written after it; any other seat's newest served turn after it in its own transcript
    /// ([`crate::served::served_turn`]). None when nothing reads after `since`.
    pub fn seat_progress(&self, seat: &str, record: &Map<String, Value>, since: f64) -> Option<(f64, String)> {
        let mtime = |p: &Path| p.metadata().ok()?.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok().map(|d| d.as_secs_f64());
        if crate::recipe::program_row(record).and_then(|f| f.cli) == Some("agy") || record.get("cli").and_then(Value::as_str) == Some("agy") {
            let (root, id) = self.agy_live(seat, record).ok()??;
            let root = Path::new(&root);
            let written = [root.join("brain").join(&id).join(".system_generated/logs/transcript.jsonl"), root.join("conversations").join(format!("{id}.db")), root.join("conversations").join(format!("{id}.db-wal"))]
                .iter().filter_map(|p| mtime(p)).reduce(f64::max)?;
            return (written > since).then(|| (written, format!("its agy conversation {id} was written at {}", crate::pytext::epoch_ts(written))));
        }
        crate::served::served_turn(record, since).ok().flatten()
    }
}

/// The subset of seat facts the beacon census and mid-turn gate read (`program`, `turn`, and their detail strings).
#[derive(Debug, Clone, PartialEq)]
pub struct BeaconFacts {
    pub program: crate::Fact,
    pub program_detail: Option<String>,
    pub turn: crate::Fact,
    pub turn_detail: Option<String>,
    /// How long the pane the turn was read from has written nothing.
    pub pane_quiet_s: Option<f64>,
}

/// Pass-scoped scratch state shared across every seat of one lazy verdict sweep (`gc_loop::seat_archive`, `chat seats`).
pub struct VerdictPass<'a> {
    pass: FactPass<'a>,
    live: crate::gather::LiveCache,
    register: record::Register,
    roster: std::cell::OnceCell<record::RosterView>,
    lineage: std::cell::OnceCell<Option<Map<String, Value>>>,
}

/// Pass-scoped scratch state shared across every seat of one beacon census pass (dropped when the pass ends).
pub struct BeaconFactsPass {
    settings_map: Result<std::sync::Arc<Map<String, Value>>, String>,
    max_age_s: f64,
    cache: crate::gather::LiveCache,
    roster_view: Option<record::RosterView>,
    lineage: Option<Option<Map<String, Value>>>,
}

/// A read that moves work or types walks the processes itself; only a page may answer from the ten-second cache.
#[cfg(test)]
mod acting_reads_walk_now_tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn claude(proc_root: &Path, pid: i32, seat: &str) {
        let dir = proc_root.join(pid.to_string());
        std::fs::create_dir_all(dir.join("fd")).unwrap();
        let tail = "0 ".repeat(30);
        std::fs::write(dir.join("stat"), format!("{pid} (claude) S 1 {pid} {pid} 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 {} {}\n", 1000 + pid, tail.trim_end())).unwrap();
        std::fs::write(dir.join("cmdline"), "claude\0").unwrap();
        std::fs::write(dir.join("environ"), format!("HOME=/tmp/census-home\0FLEET_CHAT_NAME={seat}\0")).unwrap();
        symlink("/usr/local/bin/claude", dir.join("exe")).unwrap();
        symlink("/tmp", dir.join("cwd")).unwrap();
        symlink("/dev/pts/9", dir.join("fd/0")).unwrap();
    }

    #[test]
    fn a_seat_started_inside_the_cache_window_is_live_to_every_acting_read() {
        let root = std::env::temp_dir().join(format!("g5-acting-reads-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let proc_root = root.join("proc");
        std::fs::create_dir_all(&proc_root).unwrap();
        let mut duty = SeatsDuty::new(&root, &root, None);
        duty.proc_root = proc_root.clone();
        let Value::Object(mut rec) = json!({"seat": "late-seat", "harness": "claude-native"}) else { unreachable!() };
        record::put_map(&duty.register(), "late-seat", &mut rec).unwrap();
        let names = vec!["late-seat".to_owned()];
        let running = Some(Ok(crate::state::RUNNING.to_owned()));

        // The page reads first, so its walk (no such process yet) is what the cache holds.
        let before = duty.verdicts(&names);
        assert_ne!(duty.programs(&names).remove("late-seat"), running);

        claude(&proc_root, 4242, "late-seat");
        // Control: the page still answers from the cache, so the reads below are the ones that walked.
        assert_eq!(duty.verdicts(&names), before);

        assert_eq!(duty.holder_liveness_now("late-seat", None), Some("live"), "a lease would be freed under a live holder");
        assert_eq!(duty.programs_now(&names).remove("late-seat"), running);
        assert_ne!(duty.verdicts_now(&names), before, "the sweep would move a live seat's rows");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// danger: reached-people: repeat verdicts() calls inside `CENSUS_CACHE_TTL` (30 s) re-read rest/record/hook files for every seat
    #[cfg(target_os = "linux")]
    #[test]
    fn verdicts_caches_per_seat_results_within_census_ttl_and_invalidates() {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!("g5-verdicts-ttl-cache-{}-{nanos}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let proc_root = root.join("proc");
        std::fs::create_dir_all(&proc_root).unwrap();
        let rest_dir = root.join(".state/rest");
        std::fs::create_dir_all(&rest_dir).unwrap();
        let mut duty = SeatsDuty::new(&root, &root, None);
        duty.proc_root = proc_root.clone();
        let mut names = Vec::new();
        let pad = "r".repeat(1500);
        for i in 0..25u32 {
            let seat = format!("seat-{i:02}");
            if i > 0 {
                claude(&proc_root, 5000 + i as i32, &seat);
            }
            let Value::Object(mut rec) = json!({"seat": seat, "harness": "claude-native"}) else { unreachable!() };
            record::put_map(&duty.register(), &seat, &mut rec).unwrap();
            std::fs::write(
                rest_dir.join(format!("{seat}.json")),
                json!({"seat": seat, "at": 1_700_000_000.0, "until": 2_000_000_000.0, "because": pad}).to_string(),
            )
            .unwrap();
            names.push(seat);
        }

        let first = duty.verdicts(&names);
        assert_eq!(first.len(), 25);

        let b = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        for _ in 0..10 {
            let got = duty.verdicts(&names);
            assert_eq!(got, first);
        }
        let d = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(b);
        assert!(
            d < 16 * 1024,
            "10 repeat verdicts() calls within census_ttl_s must hit verdict cache (< 16 KiB, got {d} B)"
        );

        // Starting seat-00 and invalidating cache must immediately yield fresh verdicts.
        claude(&proc_root, 5000, "seat-00");
        duty.invalidate_census_cache();
        let after = duty.verdicts(&names);
        assert_ne!(after.get("seat-00"), first.get("seat-00"), "invalidate_census_cache must clear verdict cache");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// danger: revert: live_set refresh_processes re-reads every seat record twice uncached from disk on every 5m tick
    #[cfg(target_os = "linux")]
    #[test]
    fn refresh_processes_reuses_cached_seat_records_with_bounded_warm_rchar() {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!("g5-refresh-procs-rchar-{}-{nanos}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let proc_root = root.join("proc");
        std::fs::create_dir_all(&proc_root).unwrap();
        let mut duty = SeatsDuty::new(&root, &root, None);
        duty.proc_root = proc_root.clone();
        duty.panes_fn = Some(std::sync::Arc::new(|| Ok(Vec::new())));
        let pad = "p".repeat(1800);
        for i in 0..40u32 {
            let seat = format!("seat-{i:02}");
            let Value::Object(mut rec) = json!({"seat": seat, "harness": "claude-native", "note": pad}) else { unreachable!() };
            record::put_map(&duty.register(), &seat, &mut rec).unwrap();
        }
        let settled_now = fleetd_infra::time::unix_now_ns().map_or(0.0, |ns| ns as f64 * 1e-9) + 10.0;
        let census = duty.walk_census();
        let held = BTreeSet::new();
        let first = duty.refresh_processes_at(&census, &held, settled_now);
        assert!(first.contains("0 bound, 0 cleared"), "{first}");

        let before = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        for _ in 0..5 {
            let line = duty.refresh_processes_at(&census, &held, settled_now);
            assert!(line.contains("0 bound, 0 cleared"), "{line}");
        }
        let warm_rchar = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(before);
        assert!(
            warm_rchar < 16 * 1024,
            "5 warm refresh_processes passes over 40 settled seat records (~80 KiB) must read < 16 KiB, got {warm_rchar} B"
        );

        // When a seat process appears, refresh_processes must still bind it cleanly.
        claude(&proc_root, 5100, "seat-00");
        let census2 = duty.walk_census();
        let bound = duty.refresh_processes_at(&census2, &held, settled_now);
        assert!(bound.contains("1 bound, 0 cleared"), "{bound}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn verdict_lazy_with_pass_shares_roster_view_and_lineage_across_seats() {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!("g5-verdict-pass-rchar-{}-{nanos}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (chat, proc_root) = (root.join("chat"), root.join("proc"));
        for d in [root.join("seats"), chat.clone(), proc_root.clone()] {
            std::fs::create_dir_all(&d).unwrap();
        }
        let pad = "r".repeat(5_000);
        let mut roster = Map::new();
        for i in 0..45u32 {
            roster.insert(format!("ghost-seat-{i:02}"), json!({"session": format!("s-{i:02}"), "note": pad}));
        }
        std::fs::write(chat.join(".roster.json"), serde_json::to_vec(&Value::Object(roster)).unwrap()).unwrap();

        let mut duty = SeatsDuty::new(&root, &root, Some(chat));
        duty.proc_root = proc_root.clone();
        duty.panes_fn = Some(std::sync::Arc::new(|| Ok(Vec::new())));
        let census = duty.walk_census();

        let before = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        let mut pass = duty.verdict_lazy_pass();
        for i in 0..45u32 {
            let res = duty.verdict_lazy_with_pass(&format!("ghost-seat-{i:02}"), &census, &proc_root, &mut pass);
            assert!(res.is_err());
        }
        let delta = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(before);
        let _ = std::fs::remove_dir_all(&root);
        assert!(
            delta < 1024 * 1024,
            "verdict_lazy_with_pass over 45 unrecorded roster seats (~230 KiB .roster.json) must read .roster.json once (< 1 MiB, got {delta} B)"
        );
    }
}
