use super::*;

const LIST_USAGE: &str = "usage: fleet seat list [--all] [--json]";

/// The seat states `fleet seat list` leaves out unless `--all` is given (shipped: Gone, Archived).
pub(super) const LIST_HIDDEN_KEY: &str = "seats.list_hidden_states";
const CHAT_SEATS_USAGE: &str = "usage: fleet chat seats [--all] [--room R] [--json]";

const WHERE_USAGE: &str = "usage: fleet seat where <seat> [--json]";

/// `chat.roster_quiet_s`'s shipped default (settings/shipped_fleet.json): a seat whose chat presence beat is younger is
/// seated, `fleet chat seats`'s QUIET_S.
pub(super) const ROSTER_QUIET_DEFAULT_S: f64 = 900.0;

pub(super) fn seat_sessions(duty: &SeatsDuty, rest: &[String]) -> CliAnswer {
    let (mut cv_named, mut limit, mut all_view, mut poll, mut json_out, mut i) = (None::<&str>, None::<usize>, false, false, false, 0);
    while i < rest.len() {
        match rest[i].as_str() {
            "--cv-exe" => { cv_named = rest.get(i + 1).map(String::as_str); i += 2; }
            "--limit" => { limit = rest.get(i + 1).and_then(|s| s.parse().ok()); i += 2; }
            "--all" => { all_view = true; i += 1; }
            "--poll" => { poll = true; i += 1; }
            "--json" => { json_out = true; i += 1; }
            _ => return CliAnswer::refuse(2, "usage: fleet sessions [--limit N] [--all] [--poll] [--json]".into()),
        }
    }
    let settings = match read_settings_map(&duty.global_dir) { Ok(s) => s, Err(e) => return CliAnswer::refuse(1, format!("fleet sessions: {e}")) };
    let sessions_limit = super::settings::fleet_setting(&settings, "sessions.limit", &duty.state_root)
        .ok().and_then(|v| v.as_u64());
    let sessions_all = super::settings::fleet_setting(&settings, "console.sessions_all", &duty.state_root)
        .ok().and_then(|v| v.as_u64());
    let n = limit.unwrap_or(if all_view {
        sessions_all.unwrap_or(20_000)
    } else {
        sessions_limit.unwrap_or(25)
    } as usize);
    let tmpdir = settings.get("sessions.cv_tmpdir").and_then(Value::as_str);
    let set = cv_named.or_else(|| settings.get("sessions.cv_exe").and_then(Value::as_str)).unwrap_or_default();
    let cv_exe = match &crate::sessions::cv_here(set) {
        Ok(Ok(program)) => program.clone(),
        Ok(Err(why)) => return CliAnswer::refuse(1, format!("fleet sessions: {why}")),
        Err(_) => {
            let off = crate::sessions::NO_CV_HERE;
            let doc = if poll { json!({"edges": [], "off": off}) } else { json!({"rows": [], "all": all_view, "off": off}) };
            return CliAnswer::out(0, vec![if json_out { doc.to_string() } else { format!("fleet sessions: {off}") }]);
        }
    };
    let cv_exe = cv_exe.as_str();
    let result = if poll {
        crate::sessions::cv_poll(&duty.state_root.join("cv-sessions-seen.json"), cv_exe, n, tmpdir).map(|edges| json!({"edges": edges}))
    } else {
        crate::sessions::cv_list(cv_exe, n, all_view, tmpdir).map(|rows| json!({"rows": rows, "all": all_view}))
    };
    match result {
        Ok(doc) if json_out => CliAnswer::out(0, vec![doc.to_string()]),
        Ok(doc) => CliAnswer::out(0, pretty_lines(&doc)),
        Err(err) => CliAnswer::refuse(1, format!("fleet sessions: {err}")),
    }
}

/// This boot's live set and the last pre-boot one: the seat names each holds that still count (`sets`), and the members
/// carried past `seats.live_set_carry_s` that no longer do, each with why (`stale`, wake::live_set::carried_past).
#[derive(Debug, Clone, Default)]
pub(super) struct LiveSetNames {
    pub(super) sets: Vec<std::collections::BTreeSet<String>>,
    pub(super) stale: BTreeMap<String, String>,
}

const LIVE_SET_CACHE_CAP: usize = 32;
const LIVE_SET_RACY_COARSE_NS: i64 = 2_000_000_000;
const LIVE_SET_RACY_SUBSEC_NS: i64 = 50_000_000;

#[derive(Clone, PartialEq, Eq)]
struct LiveDirStamp {
    dev: u64,
    ino: u64,
    mtime_ns: i64,
    ctime_ns: i64,
}

#[derive(Clone, PartialEq, Eq)]
struct LiveFileStamp {
    dev: u64,
    ino: u64,
    size: u64,
    mtime_ns: i64,
    ctime_ns: i64,
}

#[derive(Clone)]
struct CachedLiveSets {
    dir_stamp: LiveDirStamp,
    boot: String,
    file_stamps: Vec<(String, LiveFileStamp)>,
    docs: Vec<Value>,
}

static LIVE_SET_CACHE: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<PathBuf, CachedLiveSets>>> =
    std::sync::OnceLock::new();

fn live_set_cache() -> &'static std::sync::Mutex<std::collections::HashMap<PathBuf, CachedLiveSets>> {
    LIVE_SET_CACHE.get_or_init(|| {
        fleetd_infra::heap::register(|| {
            use fleetd_infra::heap::Reading;
            let r = Reading::new(
                "seats.roster.live_set_cache",
                "duty/roster.rs:LIVE_SET_CACHE",
                "stat-stamped .state/resume-live-set cache",
            )
            .bound(LIVE_SET_CACHE_CAP);
            let Some(held) = LIVE_SET_CACHE.get() else {
                return Some(vec![r.entries(0).bytes(0)]);
            };
            Some(vec![r.read(held, |r, c| {
                let bytes: u64 = c.values().map(|v| {
                    v.file_stamps.iter().map(|(_, s)| s.size).sum::<u64>().saturating_add(256)
                }).sum();
                r.entries(c.len()).bytes(bytes).estimate()
            })])
        });
        std::sync::Mutex::new(std::collections::HashMap::new())
    })
}

fn live_stamp_settled(mtime_ns: i64, mtime_nsec: i64, ctime_ns: i64, ctime_nsec: i64, now_ns: i64) -> bool {
    let margin = if mtime_nsec == 0 && ctime_nsec == 0 { LIVE_SET_RACY_COARSE_NS } else { LIVE_SET_RACY_SUBSEC_NS };
    now_ns.saturating_sub(mtime_ns) >= margin && now_ns.saturating_sub(ctime_ns) >= margin
}

fn live_dir_stamp_at(path: &Path, now_ns: i64) -> Option<(LiveDirStamp, bool)> {
    use std::os::unix::fs::MetadataExt as _;
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_dir() {
        return None;
    }
    let mtime_ns = meta.mtime().saturating_mul(1_000_000_000).saturating_add(meta.mtime_nsec());
    let ctime_ns = meta.ctime().saturating_mul(1_000_000_000).saturating_add(meta.ctime_nsec());
    let settled = live_stamp_settled(mtime_ns, meta.mtime_nsec(), ctime_ns, meta.ctime_nsec(), now_ns);
    Some((LiveDirStamp { dev: meta.dev(), ino: meta.ino(), mtime_ns, ctime_ns }, settled))
}

fn live_file_stamp_at(path: &Path, now_ns: i64) -> Option<(LiveFileStamp, bool)> {
    use std::os::unix::fs::MetadataExt as _;
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.file_type().is_file() {
        return None;
    }
    let mtime_ns = meta.mtime().saturating_mul(1_000_000_000).saturating_add(meta.mtime_nsec());
    let ctime_ns = meta.ctime().saturating_mul(1_000_000_000).saturating_add(meta.ctime_nsec());
    let settled = live_stamp_settled(mtime_ns, meta.mtime_nsec(), ctime_ns, meta.ctime_nsec(), now_ns);
    Some((LiveFileStamp { dev: meta.dev(), ino: meta.ino(), size: meta.size(), mtime_ns, ctime_ns }, settled))
}

fn live_sets_from_docs(global_dir: &Path, docs: &[Value]) -> LiveSetNames {
    let bound = crate::wake::live_set::carry_bound(read_setting(global_dir, crate::wake::live_set::CARRY_KEY).as_ref());
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64());
    let mut out = LiveSetNames::default();
    for doc in docs {
        let mut names = std::collections::BTreeSet::new();
        match doc.get("seats").or_else(|| doc.get("live")) {
            Some(Value::Array(items)) => names.extend(items.iter().filter_map(Value::as_str).map(str::to_owned)),
            Some(Value::Object(map)) => {
                for (seat, entry) in map {
                    match crate::wake::live_set::carried_past(entry, now, bound) {
                        Some(why) => { out.stale.entry(seat.clone()).or_insert(why); }
                        None => { names.insert(seat.clone()); }
                    }
                }
            }
            _ => {}
        }
        out.sets.push(names);
    }
    out
}

pub(super) fn live_sets(global_dir: &Path) -> Option<LiveSetNames> {
    let now_ns = fleetd_infra::time::unix_now_ns()
        .map_or(0, |ns| ns.clamp(0, i128::from(i64::MAX)) as i64);
    live_sets_at(global_dir, now_ns)
}

fn live_sets_at(global_dir: &Path, now_ns: i64) -> Option<LiveSetNames> {
    let live = global_dir.join(".state").join("resume-live-set");
    // fail-open-allow: inherited read of the kernel boot label; an unread label does not authorize or perform a write.
    let boot = fleetd_infra::proc::host_boot_id().unwrap_or_default();
    let dir_stamp = live_dir_stamp_at(&live, now_ns);
    if let Some((ref stamp, true)) = dir_stamp {
        let cached = live_set_cache().lock().ok().and_then(|g| g.get(&live).cloned());
        if let Some(entry) = cached.filter(|e| e.dir_stamp == *stamp && e.boot == boot) {
            let files_unchanged = entry.file_stamps.iter().all(|(name, expected)| {
                live_file_stamp_at(&live.join(name), now_ns)
                    .is_some_and(|(cur, settled)| settled && cur == *expected)
            });
            if files_unchanged {
                return Some(live_sets_from_docs(global_dir, &entry.docs));
            }
        }
    }
    let names = match std::fs::read_dir(&live) {
        Ok(entries) => entries.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect::<Vec<_>>(),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(_) => return None,
    };
    let mut records: Vec<(std::time::SystemTime, String)> = Vec::new();
    let mut file_stamps: Vec<(String, LiveFileStamp)> = Vec::new();
    let mut all_settled = matches!(dir_stamp, Some((_, true)));
    for name in names.into_iter().filter(|n| n.ends_with(".json")) {
        let path = live.join(&name);
        records.push((std::fs::metadata(&path).ok()?.modified().ok()?, name.clone()));
        match live_file_stamp_at(&path, now_ns) {
            Some((st, settled)) => {
                if !settled { all_settled = false; }
                file_stamps.push((name, st));
            }
            None => all_settled = false,
        }
    }
    records.sort();
    records.reverse();
    let boot_name = (!boot.is_empty()).then(|| format!("{boot}.json"));
    let before = records.iter().map(|(_, n)| n).find(|n| n.trim_end_matches(".json") != boot).cloned();
    let mut docs = Vec::new();
    for name in boot_name.into_iter().chain(before) {
        let bytes = match fleetd_infra::fs::read_regular(&live.join(&name)) { Ok(b) => b, Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue, Err(_) => return None };
        let doc = serde_json::from_slice::<Value>(&bytes).ok()?;
        docs.push(doc);
    }
    if let (Some((stamp, true)), true) = (dir_stamp, all_settled) {
        if let Ok(mut guard) = live_set_cache().lock() {
            if guard.len() >= LIVE_SET_CACHE_CAP && !guard.contains_key(&live) {
                guard.clear();
            }
            guard.insert(live, CachedLiveSets { dir_stamp: stamp, boot, file_stamps, docs: docs.clone() });
        }
    }
    Some(live_sets_from_docs(global_dir, &docs))
}

/// A value's shape for a reason line, never its content.
pub(super) fn shape_of(value: &Value) -> &'static str {
    match value { Value::Null => "null", Value::Bool(_) => "a boolean", Value::Number(_) => "a number", Value::String(_) => "a string", Value::Array(_) => "a list", Value::Object(_) => "an object" }
}

pub(super) type ReviewView = Arc<dyn Fn(&SeatsDuty, &Call<'_>, &[String]) -> CliAnswer + Send + Sync>;

impl SeatsDuty {
    /// The chat duty lends its reader, not a second roster or a back-reference to this duty.
    pub fn bind_review_view(&self, view: ReviewView) {
        self.review_view.get_or_init(|| view);
    }

    /// Same option boundary as the client's serveChatSeats. Never fall back to presence for a review.
    pub fn requests_review(args: &[String]) -> bool {
        args.iter().take_while(|w| *w != "--").any(|w| w == "--for" || w.starts_with("--for="))
    }

    pub fn review_view(&self, call: &Call<'_>, args: &[String]) -> CliAnswer {
        match self.review_view.get() {
            Some(view) => view(self, call, args),
            None => CliAnswer::refuse(2, "fleet chat seats: review eligibility UNKNOWN: no review reader bound".into()),
        }
    }
}

pub(super) fn seats_list_op(duty: &SeatsDuty, call: &Call<'_>) -> Result<Value, Refusal> {
    let request = call.request;
    let Some(words) = fleetd_infra::duty::words(request) else {
        return Err(Refusal::with("invalid_request", "seats.list needs its words"));
    };
    if ["cwd", "session", "stdin"].iter().any(|k| !request.get(*k).is_none_or(|v| v.is_null() || v.is_string())) {
        return Err(Refusal::with("invalid_request", "cwd, session and stdin are strings"));
    }
    match (words.first().map(String::as_str), words.get(1).map(String::as_str)) {
        (Some("seat"), Some("list")) => Ok(as_help(&words, seat_list(duty, &words[2..])).to_value()),
        (Some("chat"), Some("seats")) => {
            if SeatsDuty::requests_review(&words[2..]) {
                return Ok(duty.review_view(call, &words[2..]).to_value());
            }
            Ok(as_help(&words, chat_seats(duty, &words[2..])).to_value())
        }
        _ => Err(Refusal::with("invalid_request", "seats.list answers `seat list` and `chat seats` words only")),
    }
}

const STATUS_USAGE: &str = "usage: fleet seat status [<seat>] [--json]";

pub(super) fn seat_status(duty: &SeatsDuty, rest: &[String]) -> CliAnswer {
    let (words, flags) = match parse(rest, &["--json"]) {
        Scan::Words(words, flags) if words.len() <= 1 => (words, flags),
        _ => return CliAnswer::refuse(2, STATUS_USAGE.into()),
    };
    let views = match words.first() {
        Some(want) => match observations::view_one(duty, want) {
            Ok(Some(v)) => vec![v],
            Ok(None) => return CliAnswer::refuse(1, format!("fleet seat status: no seat named {want}")),
            Err(err) => return CliAnswer::refuse(1, format!("fleet seat status: {err}")),
        },
        None => match views(duty) {
            Ok(views) => views,
            Err(err) => return CliAnswer::refuse(1, format!("fleet seat status: {err}")),
        },
    };
    let now = UtcTimestamp::now().map(|t| t.as_unix_f64()).unwrap_or(0.0);
    // The stale-binary bound's last readings (crate::harnessver, one look per `bones.seat_harness.look_s`): a seat
    // behind the installed harness release says so here, and a seat it read current says nothing.
    let harness = crate::harnessver::readings(&duty.global_dir);
    let mut rows: Vec<Value> = Vec::new();
    for v in &views {
        if words.first().is_some_and(|w| *w != v.seat) { continue; }
        let (rested, rest_error) = match crate::wake::read::rest_record(&duty.global_dir, &v.seat) {
            crate::wake::Reader::Read(r) => (Some(r), None),
            crate::wake::Reader::Absent => (None, None),
            crate::wake::Reader::Unknown(why) => (None, Some(why)),
        };
        let live = rested.as_ref().filter(|r| !crate::wake::rest::over(r, now));
        let basis = if rest_error.is_some() { "rest window unknown" } else if live.is_some() { "since rest" } else { "last hour" };
        let why = match &rest_error {
            Some(err) => format!("rest record unreadable ({err}): the rest window is UNKNOWN, not the last hour"),
            None => "fleet 0.1 does not read sidecar proxy logs for this verb yet, so its requests are UNKNOWN, not zero".to_owned(),
        };
        let requests = json!({"seat": v.seat, "state": "NOT MEASURED", "requests": null, "basis": basis, "resting": live.is_some(),
            "why": why, "senders": [], "last_24h": {"state": "NOT MEASURED", "requests": null, "why": "fleet 0.1 does not read sidecar proxy logs for this verb yet, so its requests are UNKNOWN, not zero", "senders": []}});
        rows.push(json!({"seat": v.seat, "harness": v.record.get("harness"), "family": v.record.get("family"), "state": v.state,
            "reason": v.reason, "handle": v.record.get("handle"), "role": v.record.get("role"), "worktree": v.record.get("worktree"),
            "rest": live.map(|r| crate::wake::rest::phrase_named(r, &crate::wake::rest::owner_names(&duty.global_dir))), "requests": requests,
            "stale_binary": harness.get(&v.seat).and_then(crate::harnessver::behind_phrase),
            "maintenance": rested.as_ref().and_then(|r| crate::nodedrain::status_phrase(r, now)),
            "relaunch": crate::relaunchqueue::read(&duty.state_root.join("seats"), &v.seat).map(|q| crate::relaunchqueue::phrase(&q)),
            "pending_move": super::seatset::pending_phrase(&v.record)}));
    }
    if let Some(want) = words.first() {
        if rows.is_empty() { return CliAnswer::refuse(1, format!("fleet seat status: no seat named {want}")); }
    }
    if flags.contains("--json") {
        return CliAnswer::out(0, vec![json!({"seats": rows, "basic": true}).to_string()]);
    }
    if rows.is_empty() {
        return CliAnswer::out(0, vec!["fleet seat status: no seats yet (basic: register, verdict, rest and requests only)".into()]);
    }
    let text = |r: &Value, k: &str| r.get(k).and_then(Value::as_str).map(str::to_owned);
    let wide = rows.iter().filter_map(|r| text(r, "seat")).map(|s| s.chars().count()).max().unwrap_or(0);
    let mut lines = vec!["fleet seat status (basic: register, verdict, rest and requests; no family, proxy or credential table)".to_owned()];
    for r in &rows {
        let req = &r["requests"];
        let clause = |w: &Value, label: &str| format!("{label} NOT MEASURED ({})", w["why"].as_str().unwrap_or(""));
        let phrase = format!("{}; {}", clause(req, req["basis"].as_str().unwrap_or("")), clause(&req["last_24h"], "last 24h"));
        let resting = text(r, "rest").map(|p| format!(" [resting: {p}]")).unwrap_or_default();
        let queued = text(r, "relaunch").map(|p| format!(" [relaunch {p}]")).unwrap_or_default();
        let maintenance = text(r, "maintenance").map(|p| format!(" [{p}]")).unwrap_or_default();
        let stale = text(r, "stale_binary").map(|p| format!(" [{p}]")).unwrap_or_default();
        let moving = text(r, "pending_move").map(|p| format!(" [{p}]")).unwrap_or_default();
        lines.push(format!("{:<wide$}  {:<13} {:<13} {}{maintenance}{resting}{queued}{moving}{stale} | {phrase}", text(r, "seat").unwrap_or_default(),
            text(r, "harness").unwrap_or_else(|| "-".into()), said(duty, r["seat"].as_str().unwrap_or(""), r["state"].as_str().unwrap_or(""), r["reason"].as_str().unwrap_or("")), text(r, "reason").unwrap_or_default(), wide = wide));
    }
    CliAnswer::out(0, lines)
}

/// The words a person reads for `seat`'s state ([`crate::state::shown`]), with "Walled" beside one whose account is out (an open wall door entry) and that takes no turn.
pub(super) fn said(duty: &SeatsDuty, seat: &str, state: &str, reason: &str) -> String {
    said_at(duty, seat, state, reason, UtcTimestamp::now().map_or(0.0, UtcTimestamp::as_unix_f64))
}

pub(super) fn said_at(duty: &SeatsDuty, seat: &str, state: &str, reason: &str, now: f64) -> String {
    if state == crate::state::CUT_OFF {
        if let (Some(until), _) = crate::health::dated_wait(reason, now, None) {
            return format!("Walled until {}", fleetd_infra::time::Zone::local().clock_12h(until as i64));
        }
    }
    let walled = state != crate::state::WORKING
        && crate::walldoor::Door::new(&duty.global_dir).held_shared().is_some_and(|held| crate::walldoor::Door::open_wall_in(&held, seat, now).is_some());
    let word = crate::state::shown(state);
    if walled { format!("{word}, Walled") } else { word.to_owned() }
}

const BOARD_USAGE: &str = "usage: fleet seat board [--json]";

pub(super) fn seat_board(duty: &SeatsDuty, rest: &[String]) -> CliAnswer {
    let flags = match parse(rest, &["--json"]) {
        Scan::Words(words, flags) if words.is_empty() => flags,
        _ => return CliAnswer::refuse(2, BOARD_USAGE.into()),
    };
    let views = match views(duty) {
        Ok(views) => views,
        Err(err) => return CliAnswer::refuse(1, format!("fleet seat board: {err}")),
    };
    let mut counts: BTreeMap<String, u64> = BTreeMap::new();
    for v in &views { *counts.entry(v.state.to_string()).or_default() += 1; }
    const MCP_UNREAD: &str = "MCP: not read by this board in fleet 0.1 yet";
    if flags.contains("--json") {
        let seats: Vec<Value> = views.iter().map(|v| json!({"seat": v.seat, "harness": v.record.get("harness"), "state": v.state,
            "reason": v.reason, "mcp": null})).collect();
        return CliAnswer::out(0, vec![json!({"counts": counts, "seats": seats, "basic": true, "mcp_unread": MCP_UNREAD}).to_string()]);
    }
    let mut lines = vec!["fleet seat board (basic: seats by state; no scorecard, load or lane math)".to_owned()];
    let mut words: BTreeMap<String, u64> = BTreeMap::new();
    for v in &views { *words.entry(said(duty, &v.seat, v.state, &v.reason)).or_default() += 1; }
    lines.extend(words.iter().map(|(word, n)| format!("  {word}: {n}")));
    lines.extend(views.iter().map(|v| format!("  {} {}", v.seat, said(duty, &v.seat, v.state, &v.reason))));
    lines.push(format!("  {MCP_UNREAD}"));
    CliAnswer::out(0, lines)
}

/// A seat of no recorded family answers `unknown` here and on the Seats page alike, never a family cut out of its
/// name. What its true family IS is the register's to know: `fleet seat set <seat> --family WORD` is the verb that
/// records it (seats.manage; the word grammar is `family_word`), and nothing here reads a family out of a name to
/// spare anyone the write.
///
/// A retired record is not a seat to act on: the states [`LIST_HIDDEN_KEY`] names are left out of both forms unless
/// `--all` is given, and what was left out is counted (the plain form's last line, the JSON's `hidden`), so nothing
/// leaves the view unsaid. A seat nobody has started yet is no retired record ([`never_started`]): it is listed with the
/// command that starts it. A settings file that does not read hides nothing and says so.
pub(super) fn seat_list(duty: &SeatsDuty, rest: &[String]) -> CliAnswer {
    let (words, flags) = match parse(rest, &["--json", "--all"]) {
        Scan::Help => return CliAnswer::refuse(2, LIST_USAGE.into()),
        Scan::Unknown(flag) => return CliAnswer::refuse(2, format!("fleet seat list: {flag} is not a flag it takes")),
        Scan::Words(words, flags) => (words, flags),
    };
    if !words.is_empty() {
        return CliAnswer::refuse(2, LIST_USAGE.into());
    }
    let views = match views(duty) {
        Ok(views) => views,
        Err(err) => return CliAnswer::refuse(1, format!("fleet seat list: {err}")),
    };
    let (hide, unread) = if flags.contains("--all") { (Vec::new(), None) } else {
        match list_hidden_states(duty) { Ok(states) => (states, None), Err(why) => (Vec::new(), Some(why)) }
    };
    let total = views.len();
    let views: Vec<SeatView> = views.into_iter().filter(|v| never_started(v) || !hide.iter().any(|s| s.trim().eq_ignore_ascii_case(v.state))).collect();
    let hidden = total - views.len();
    if flags.contains("--json") {
        let rows: Vec<Value> = views.iter().map(|v| {
            let mut row = crate::seatwords::five_words(&v.seat, &v.record);
            for key in ["harness", "pane_host", "handle", "role", "worktree"] {
                row.insert(key.into(), v.record.get(key).cloned().unwrap_or(Value::Null));
            }
            row.insert("realm".into(), v.record.get("area").cloned().unwrap_or(Value::Null));
            row.insert("state".into(), json!(v.state));
            row.insert("reason".into(), json!(v.reason));
            row.insert("family_unset".into(), json!(family_unset(v)));
            row.insert("never_started".into(), json!(never_started(v)));
            row.insert("home".into(), crate::seathome::home_of(Some(&duty.global_dir), &v.seat, &v.record).json());
            Value::Object(row)
        }).collect();
        let mut doc = json!({"seats": rows, "hidden": hidden, "hidden_states": hide});
        if let Some(why) = &unread { doc["hidden_unread"] = json!(why); }
        return CliAnswer::out(0, vec![doc.to_string()]);
    }
    if total == 0 { return CliAnswer::out(0, vec!["fleet seat: no seats yet".into()]); }
    let wide = views.iter().map(|v| v.seat.chars().count()).max().unwrap_or(0).max(4);
    let head = format!("{:<wide$}  {:<13} {:<13} {:<12} {:<18} {:<10} {}", "SEAT", "FAMILY", "MODEL", "PROGRAM", "WINDOW", "STATE", "HOME", wide = wide);
    let mut lines = vec![head];
    for v in &views {
        let w = crate::seatwords::five_words(&v.seat, &v.record);
        let new = never_started(v);
        let flag = if family_unset(v) { format!("  FAMILY UNSET: `fleet seat set {} --family WORD` records it", v.seat) } else { String::new() };
        let realm = match crate::keycheck::area_word(&v.record) {
            Some(realm) => format!("  REALM: {realm:?}"),
            None => String::new(),
        };
        lines.push(format!("{:<wide$}  {:<13} {:<13} {:<12} {:<18} {:<10} {}; {}{realm}{flag}",
            v.seat,
            w["family"].as_str().unwrap_or("-"),
            w["model"].as_str().unwrap_or("-"),
            w["program"].as_str().unwrap_or("-"),
            w["window"].as_str().unwrap_or("-"),
            if new { "Not started".to_owned() } else { said(duty, &v.seat, v.state, &v.reason) },
            crate::seathome::home_of(Some(&duty.global_dir), &v.seat, &v.record).words(),
            if new { format!("`fleet seat spawn {}` starts it", v.seat) } else { v.reason.clone() },
            wide = wide));
    }
    if hidden > 0 {
        let noun = if hidden == 1 { "seat" } else { "seats" };
        lines.push(format!("{hidden} retired {noun} hidden ({}); --all shows them; setting {LIST_HIDDEN_KEY}", hide.join(", ")));
    }
    if let Some(why) = unread {
        lines.push(format!("which states are hidden is UNKNOWN ({why}), so every seat is shown; setting {LIST_HIDDEN_KEY}"));
    }
    CliAnswer::out(0, lines)
}

/// [`LIST_HIDDEN_KEY`]'s words: the settings file's, else the shipped catalog's. An empty list hides nothing.
fn list_hidden_states(duty: &SeatsDuty) -> Result<Vec<String>, String> {
    let file = read_settings_map(&duty.global_dir)?;
    let value = super::settings::fleet_setting(&file, LIST_HIDDEN_KEY, &duty.state_root)?;
    let words = value.as_array().ok_or_else(|| format!("{LIST_HIDDEN_KEY} is {}, not a list of words", shape_of(&value)))?;
    Ok(words.iter().filter_map(Value::as_str).filter(|w| !w.trim().is_empty()).map(str::to_owned).collect())
}

/// A seat `fleet seat add` recorded (it stamps `ts`) that nobody has started: Gone, yet a seat to act on, so it is listed.
/// Whatever a start leaves in the record ([`crate::record::never_started`]), its pane or pid, and a mark that keeps the seat
/// down, says otherwise.
fn never_started(v: &SeatView) -> bool {
    v.state == crate::state::GONE && v.record.contains_key("ts") && crate::record::never_started(&v.record)
        && ["handle", "pid", "desired_down"].iter().all(|k| v.record.get(*k).is_none_or(Value::is_null))
}

/// A seat in play whose readable record names no family (`registered_family` reads none). A record that did not read
/// is not flagged: its family is unread, not unset, and its state already names the read.
fn family_unset(v: &SeatView) -> bool {
    !v.record.is_empty() && !crate::home::SET_ASIDE.contains(&v.state) && crate::seatwords::registered_family(&v.seat, &v.record).is_none()
}

fn chat_seats(duty: &SeatsDuty, rest: &[String]) -> CliAnswer {
    if asks_help(rest) {
        return CliAnswer::refuse(2, CHAT_SEATS_USAGE.into());
    }
    let (mut show_all, mut as_json, mut room_filter, mut i) = (false, false, None::<String>, 0usize);
    while i < rest.len() {
        match rest[i].as_str() {
            "--all" => { show_all = true; i += 1; }
            "--json" => { as_json = true; i += 1; }
            "--room" => {
                let Some(r) = rest.get(i + 1) else { return CliAnswer::refuse(2, format!("{CHAT_SEATS_USAGE}\n--room requires a value")); };
                room_filter = Some(r.clone());
                i += 2;
            }
            flag if flag.starts_with("--") => return CliAnswer::refuse(2, format!("fleet chat seats: {flag} is not a flag it takes")),
            _ => return CliAnswer::refuse(2, CHAT_SEATS_USAGE.into()),
        }
    }
    let Some(chat_dir) = duty.chat_dir.as_deref() else {
        return CliAnswer::refuse(1, "fleet chat seats: no chat dir bound on this front".into());
    };
    // Stat-keyed (filecache): an unchanged roster's repeat `fleet chat seats` reads move 0 bytes;
    // the bound matches the record reader's, far past any real roster.
    let roster_bytes = fleetd_infra::filecache::read_bounded(&chat_dir.join(".roster.json"), 16 << 20);
    let roster_map = match roster_bytes {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return CliAnswer::out(0, vec!["fleet chat: no seats yet — sessions join on their next start".into()]),
        Ok(bytes) => match fleetd_infra::json::decode::<Value>(&bytes).ok().and_then(|v| v.as_object().cloned()) {
            Some(map) => map,
            None => return CliAnswer::out(0, vec!["fleet chat: THE SEAT LIST IS UNKNOWN, not empty — the roster did not validate".into()]),
        },
        Err(_) => return CliAnswer::out(0, vec!["fleet chat: THE SEAT LIST IS UNKNOWN, not empty — the roster did not validate".into()]),
    };
    if roster_map.is_empty() {
        return CliAnswer::out(0, vec!["fleet chat: no seats yet — sessions join on their next start".into()]);
    }
    let by_seat: BTreeMap<String, SeatView> = match views(duty) {
        Ok(v) => v.into_iter().map(|sv| (sv.seat.clone(), sv)).collect(),
        Err(err) => return CliAnswer::refuse(1, format!("fleet chat seats: {err}")),
    };
    let mut rows = Vec::new();
    for (seat, meta) in &roster_map {
        let view = by_seat.get(seat);
        let room = meta.get("room").and_then(Value::as_str)
            .or_else(|| view.and_then(|v| v.record.get("room").and_then(Value::as_str)))
            .unwrap_or("");
        if let Some(want) = room_filter.as_deref() {
            if room != want { continue; }
        }
        let (state, reason) = match view {
            Some(v) => (v.state, v.reason.as_str()),
            None => (crate::state::GONE, "no seat record"),
        };
        if !show_all && matches!(state, crate::state::GONE | crate::state::RETIRED | crate::state::ARCHIVED) {
            continue;
        }
        let family = view.and_then(|v| v.record.get("family").and_then(Value::as_str))
            .or_else(|| meta.get("family").and_then(Value::as_str))
            .unwrap_or("-");
        rows.push((seat.as_str(), family, room, state, reason));
    }
    if as_json {
        let items: Vec<Value> = rows.iter().map(|(s, f, r, st, why)| json!({"seat": s, "family": f, "room": r, "state": st, "reason": why})).collect();
        return CliAnswer::out(0, vec![json!({"seats": items}).to_string()]);
    }
    if rows.is_empty() {
        return CliAnswer::out(0, vec!["fleet chat: no live seats (use --all to include absent)".into()]);
    }
    let mut lines = Vec::with_capacity(rows.len() * 2);
    for (seat, family, room, state, reason) in rows {
        let rm = if room.is_empty() { String::new() } else { format!(" [{room}]") };
        lines.push(format!("  {seat} {family}{rm}"));
        lines.push(format!("  state: {} ({reason})", said(duty, seat, state, reason)));
    }
    CliAnswer::out(0, lines)
}

pub(super) fn seat_where(duty: &SeatsDuty, rest: &[String]) -> CliAnswer {
    let register = duty.register();
    let (words, flags) = match parse(rest, &["--json", "--owner"]) {
        Scan::Help => return CliAnswer::refuse(2, WHERE_USAGE.into()),
        Scan::Unknown(flag) => return CliAnswer::refuse(2, format!("fleet seat where: {flag} is not a flag it takes")),
        Scan::Words(words, flags) => (words, flags),
    };
    if words.len() != 1 { return CliAnswer::refuse(2, WHERE_USAGE.into()); }
    let asked = words[0].as_str();
    if flags.contains("--owner") {
        let holder = match record::resolve_owner(&duty.global_dir, asked, &duty.roster_view()) {
            Ok(h) => h,
            Err(err) => return CliAnswer::refuse(1, format!("fleet seat where --owner: {err}")),
        };
        let orphaned = !holder.known;
        if flags.contains("--json") {
            return CliAnswer::out(0, vec![json!({"owner": asked, "holder": holder.current, "renamed": holder.renamed, "known": holder.known, "orphaned": orphaned}).to_string()]);
        }
        return CliAnswer::out(0, vec![format!("{asked} -> {} (known={}, orphaned={orphaned})", holder.current, holder.known)]);
    }
    let mut renamed: Option<String> = None;
    let (bound, record) = match duty.resolve_record(&register, asked) {
        Ok(Some(found)) => found,
        Ok(None) => {
            let roster = duty.seams.chat.as_ref().and_then(|chat| chat.roster().ok());
            let moved = match roster {
                Some(view) => record::renamed_to(&duty.global_dir, asked, &view).ok().flatten(),
                None => record::lineage_name(&duty.global_dir, asked),
            };
            match moved.and_then(|m| register.get_map(&m).ok().flatten().map(|r| (m, r))) {
                Some((m, r)) => { renamed = Some(asked.to_owned()); (m, r) }
                None => return CliAnswer::refuse(1, format!("fleet seat: unknown seat '{asked}': no record and no live process or pane under that name")),
            }
        }
        Err(err) => return CliAnswer::refuse(1, format!("fleet seat where: the register did not read: {err}")),
    };
    let facts = named_seat_facts(duty, asked, &bound, &record);
    let crate::state::Verdict { state, reason, .. } = facts.classify();
    // A seat on another computer is neither alive nor dead by this box's processes.
    let away = state == crate::state::ELSEWHERE;
    let alive = match facts.program.as_word() { Some(crate::state::RUNNING) => Some(true), Some(crate::state::NOT_RUNNING) if !away => Some(false), _ => None };
    if flags.contains("--json") {
        let mut doc = record.clone();
        doc.insert("alive".into(), alive.map(Value::Bool).unwrap_or(Value::Null));
        doc.insert("state".into(), Value::from(state));
        doc.insert("state_reason".into(), Value::from(reason));
        let settings_map = read_settings_map(&duty.global_dir).unwrap_or_default();
        let tail = settings_map.get("seats.transcript_tail_bytes").and_then(Value::as_u64).filter(|&n| n > 0).unwrap_or_else(|| super::settings::shipped_num("seats.transcript_tail_bytes") as u64);
        doc.insert("helpers".into(), crate::helperdoor::read(&duty.state_root.join("seats"), &bound).and_then(|d| serde_json::to_value(d).ok()).unwrap_or(Value::Null));
        doc.insert("session_model".into(), crate::facts::session_model(&record, tail).map(Value::String).unwrap_or(Value::Null));
        doc.insert("does".into(), does(duty, &bound, &record).into_iter().map(|(name, said)| (name.to_owned(), json!({"value": said.value, "why": said.why}))).collect::<Map<_, _>>().into());
        return CliAnswer::out(0, vec![Value::Object(doc).to_string()]);
    }
    let role = record.get("role").and_then(Value::as_str).unwrap_or("UNKNOWN");
    // A seat on another computer says which one, and what wakes it there: the verdict's own reason (guestdoor reads the
    // guest's gate file for the name), which no other state carries.
    let live = match alive {
        Some(true) => "LIVE".to_owned(),
        Some(false) => "not running".to_owned(),
        None if away => reason.clone(),
        None => "liveness UNKNOWN".to_owned(),
    };
    let head = match record.get("handle").and_then(Value::as_str) {
        Some(h) => format!("orca handle {h}"), None => "no pane handle on its record".into(),
    };
    let prefix = match &renamed { Some(f) => format!("{f} was renamed {bound}"), None => asked.to_owned() };
    let mut line = format!("{prefix}: {head} — {live}; role {role}; state {}", said(duty, &bound, state, &reason));
    if facts.details.contains_key("restart") { line.push_str(&format!(" ({reason})")); }
    for k in ["harness", "worktree", "room"] {
        if let Some(v) = record.get(k).and_then(Value::as_str) { line.push_str(&format!("; {k} {v}")); }
    }
    let does = does(duty, &bound, &record).into_iter().map(|(name, said)| format!("{name} {} ({})", said.value, said.why)).collect::<Vec<_>>().join("; ");
    let helpers = crate::helperdoor::read(&duty.state_root.join("seats"), &bound).filter(crate::helperdoor::Door::speaks).map(|d| format!("  helpers: {}", crate::helperdoor::tally(&d)));
    CliAnswer::out(0, [line, format!("  does: {does}")].into_iter().chain(helpers).collect())
}

fn does(duty: &SeatsDuty, seat: &str, record: &Map<String, Value>) -> Vec<(&'static str, fleetd_infra::role_traits::Said)> {
    use fleetd_infra::role_traits::{Traits, EFFORT, KEY, TRAITS};
    let settings_map = start_settings_map(&duty.global_dir).unwrap_or_else(|_| super::settings::shipped_defaults().clone());
    let rows = setting_words(&settings_map, KEY);
    let traits = Traits::new(&rows, seat, record.get("role").and_then(Value::as_str));
    TRAITS.iter().map(|(name, ..)| {
        let said = if *name == EFFORT {
            super::start::seat_effort(duty, seat, record, &settings_map).said
        } else {
            traits.get(name)
        };
        (*name, said)
    }).collect()
}

pub(super) fn catalog(register: &Register, rest: &[String]) -> CliAnswer {
    let (words, flags) = match parse(rest, &["--json"]) {
        Scan::Help => return CliAnswer::refuse(2, CATALOG_USAGE.into()),
        Scan::Unknown(flag) => return CliAnswer::refuse(2, format!("fleet seat catalog: {flag} is not a flag it takes")),
        Scan::Words(words, flags) => (words, flags),
    };
    if !words.is_empty() { return CliAnswer::refuse(2, CATALOG_USAGE.into()); }
    let names = match register.names() {
        Ok(names) => names,
        Err(err) => return CliAnswer::refuse(1, format!("fleet seat catalog: the register did not read: {err}")),
    };
    let mut groups: BTreeMap<String, (BTreeSet<String>, Vec<String>)> = BTreeMap::new();
    for seat in names {
        let record = register.get_map(&seat).ok().flatten().unwrap_or_default();
        let (family, harness) = (str_field(&record, "family"), str_field(&record, "harness"));
        let key = family.clone().or_else(|| harness.clone()).unwrap_or_else(|| "unknown".to_owned());
        let entry = groups.entry(key).or_default();
        entry.0.insert(harness.unwrap_or_else(|| "unknown".to_owned()));
        entry.1.push(seat);
    }
    let rows: Vec<Value> = groups.into_iter().map(|(family, (harnesses, mut seats))| {
        seats.sort();
        json!({"family": family, "harnesses": harnesses.into_iter().collect::<Vec<_>>(), "seats": seats})
    }).collect();
    if flags.contains("--json") { return CliAnswer::out(0, pretty_lines(&json!({"families": rows, "basic": true}))); }
    if rows.is_empty() { return CliAnswer::out(0, vec!["fleet seat catalog: no seats yet (basic: register families only; no model registry)".into()]); }
    let mut lines = vec!["fleet seat catalog (basic: register families only; no model registry, cost or window table)".to_owned()];
    for row in &rows {
        lines.push(format!("  {}: {} ({})", row["family"].as_str().unwrap_or(""), join_strings(&row["seats"]), join_strings(&row["harnesses"])));
    }
    CliAnswer::out(0, lines)
}

pub(super) fn seat_names(global_dir: &Path, register: &Register, rest: &[String]) -> CliAnswer {
    let (words, flags) = match parse(rest, &["--check", "--json"]) {
        Scan::Help => return CliAnswer::refuse(2, NAMES_USAGE.into()),
        Scan::Unknown(flag) => return CliAnswer::refuse(2, format!("fleet seat names: {flag} is not a flag it takes")),
        Scan::Words(words, flags) => (words, flags),
    };
    if !words.is_empty() { return CliAnswer::refuse(2, NAMES_USAGE.into()); }
    let rows = match record::name_rows(global_dir, register) {
        Ok(rows) => rows,
        Err(err) => return CliAnswer::refuse(1, format!("fleet seat names: {err}")),
    };
    let drift: Vec<&record::NameRow> = rows.iter().filter(|r| r.class != record::CANONICAL && r.class != record::KEPT).collect();
    let kept: Vec<&record::NameRow> = rows.iter().filter(|r| r.class == record::KEPT).collect();
    let check = flags.contains("--check");
    if flags.contains("--json") {
        let to_val = |r: &record::NameRow| json!({"seat": r.seat, "family": r.family, "proposed": r.proposed, "detail": r.detail, "class": r.class, "why": r.why, "former": r.former});
        let doc = json!({"rows": rows.iter().map(to_val).collect::<Vec<_>>(), "drift": drift.iter().copied().map(to_val).collect::<Vec<_>>()});
        return CliAnswer::out(if check && !drift.is_empty() { 1 } else { 0 }, pretty_lines(&doc));
    }
    if check {
        if drift.is_empty() && kept.is_empty() { return CliAnswer::out(0, vec!["fleet seat names: every seat reads CANONICAL".into()]); }
        // Nothing renames a seat at relaunch, so a name off the pattern is reported and kept, never promised a rename.
        let lines = rows.iter().filter(|r| r.class != record::CANONICAL)
            .map(|r| format!("{}{}{}", r.seat, if r.class == record::UNKNOWN { " -> " } else { ": " }, r.said())).collect();
        return CliAnswer::out(if drift.is_empty() { 0 } else { 1 }, lines);
    }
    let lines = rows.iter().map(|r| {
        let family = r.family.as_deref().filter(|s| !s.is_empty()).unwrap_or("?");
        format!("{:<9} {:<28} {:<12} {:<28} {}", r.class, r.seat, family, r.proposed.as_deref().unwrap_or("?"), r.detail.as_deref().unwrap_or(""))
    }).collect();
    CliAnswer::out(0, lines)
}
