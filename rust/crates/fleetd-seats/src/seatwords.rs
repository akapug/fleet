//! The rest of `fleet seat` (gen3 `fleetd/seats/seatwords.py`): every sub-verb that is not its own handler, served here so
//! no spelling falls through to `not_implemented` when gen3 answers it.
//!
//! - **MOVED** (gen3 `seatwords.py:62-98` `MOVED`, `_moved`): a gen 1 word whose job a 0.1 verb does now answers with that
//!   verb's name, exit 2, and runs nothing. `fleet seat show <seat>` is the logged one (hooks-unanswered, 12-07): gen3
//!   answers it with exit 2: "fleet seat show: not in 0.1 as its own verb; `fleet seat where <seat>` and `fleet seat state <seat>`".
//!   `seat wake` and `seat handoff` are among them, as gen3 answers them (seatwords.py MOVED since c37f73d3fb).
//! - **boot-brief** (gen3 `seatwords.py:389-489` `boot_brief`): the calling seat's onboarding brief, or with `--rearm` its
//!   restart brief, one instruction a line. Every sentence is a setting (`seats.brief_*`), read through the settings fold the
//!   front binds (duty 11's fold, `SeatsDuty::with_fact_settings`); unbound, the verb refuses rather than print shipped
//!   words a team re-worded.
//! - **not a seat verb** (gen3 `seatwords.py` `SeatWords.serve`, cli_seat.rs `words_table`): a word neither [`MOVED`] nor
//!   gen3's table ([`GEN3_VERBS`]) names is refused with the usage, exit 2, as gen3 refuses it; a gen3 table word gen5
//!   does not serve yet stays the router's `not_implemented`, never a false "not a verb".

use fleetd_infra::duty::{Call, CliAnswer};
use serde_json::{Map, Value};
use std::path::Path;

/// gen3 `seatwords.py:62` `MOVED`, verbatim but for `remint`: each gen 1 word and the 0.1 verb that does its job now. gen3's
/// `remint` named `scripts/seat_launchers.py`, which gen5 does not ship; it names `fleet seat relaunch` (ledger/divergences.jsonl
/// `seat-remint-names-gen5-verb`).
pub const MOVED: [(&str, &str); 35] = [
    ("remint", "a seat's start line is rendered from its record at every start, so there is no launch.sh to re-mint: `fleet seat recipe <seat>` prints the line it starts with, `fleet seat model <seat> <model>` records a model, and `fleet seat relaunch <seat>` starts the seat from its current record"),
    ("smoke", "`fleet seat spawn <seat> --print` checks a seat's start without starting it, and `fleet seat recipe <seat>` prints it"),
    ("shout", "`fleet chat post --room seats \"...\"` speaks in #seats, and `fleet notify push --title T --kind K` pages the owner's phone (body on stdin; K: decision, release, login, storm or milestone, which notify.phone_kinds lets through)"),
    ("idle-dispatch", "the idle-seat wake is the seat's beacon: a row addressed to an idle seat wakes it (`fab dispatch send`), and `fleet capacity board` shows each seat's free lanes"),
    ("identity-enroll", "`fleetd tick seat_keys --enrol-missing --apply` enrols catalog seats missing a key (or `fleetc identity-add --name <seat> --public-key <hex> --role <role>` for a specific key), and `fleet identity reconcile` repairs a missing grant"),
    ("identity-revoke", "`fleetc identity-revoke --name <seat> --dry-run` names the key it would revoke and writes nothing; `--confirm` is the act (one way: a revoked key never comes back)"),
    ("identity-enforce", "`fleet settings set fleetd.identity_enforcement off|report|on --because TEXT`"),
    ("families", "`fleet seat catalog` lists the families the register holds, and `fleet accounts` the accounts behind them"),
    ("fleet-home", "`fleet fixedtext` and `fleet settings` read this fleet home; FLEETD_SOCK and FLEET_HOME name it"),
    ("handoff", "`fleet handoff` (write, check, recover)"),
    ("help", "`fleet seat --help`"),
    ("info", "`fleet seat where <seat>` and `fleet seat state <seat>`"),
    ("show", "`fleet seat where <seat>` and `fleet seat state <seat>`"),
    ("pane", "`fleet seat where <seat>` names the seat's pane and handle, and `fleet seat type <seat> --text LINE` types a line into it (a person at the pane gets the 60 s notice, their draft is set aside and comes back)"),
    ("panes", "`fleet seat list` names each seat's pane state, and `fleet seat where <seat>` its handle"),
    ("runtime", "`fleet seat recipe <seat>` prints the harness, cwd and line a seat runs with"),
    ("usage", "`fleet capacity board` reads each seat's lanes and pool, and `fleet burn` the spend"),
    ("wake", "a row addressed to the seat wakes it through its beacon (`fab dispatch send` or `fleet chat post @<seat>`); a dead pane comes back with `fleet seat relaunch <seat>`"),
    ("cred-follow", "a seat starts on the credential home its record names: `fleet seat recipe <seat>` prints it"),
    ("lifecycle", "`fleet seat state <seat>` reads the verdict and its facts, and the event log keeps each start and stop"),
    ("rotate-check", "the harness compacts itself at the window its family's `seat.env` word CLAUDE_CODE_AUTO_COMPACT_WINDOW sets at launch"),
    ("hold", "`fleet seat rest <seat> --because TEXT [--until T]` holds a seat, and `--end` lifts it"),
    ("drydock", "`fleet seat rest <seat> --because TEXT` stands a seat down, and `fleet seat stop <seat>` closes its pane"),
    ("screen", "`fleet seat rest <seat> --end --because TEXT` lifts a rest"),
    ("reassign", "`fab dispatch` moves a row to another seat, and `fab task` its ownership"),
    ("unblock", "a permission prompt is answered in the seat's own pane; `fleet harness detect` names the pane"),
    ("inspect", "`fleet transcript <session>` reads a seat's pending calls, and `fleet harness detect` its pane"),
    ("retire-deny", "a 0.1 seat's start line names no deny list of its own: `fleet seat recipe <seat>` prints what it starts with"),
    ("place", "`fleet seat add <seat> --cwd DIR` records where a seat starts"),
    ("migrate", "`fleet seat add <seat> --cwd DIR` records where a seat starts; `fleet projects move` moves a project folder"),
    ("reseed", "instruction files change only through a reviewed lane; `fleet configs edit` writes one config file"),
    ("retitle", "a seat's pane title comes from its record at start (`fleet seat recipe <seat>` shows it)"),
    ("cubicles", "`fleet seat list` reads every seat's pane and state"),
    ("orca-launch", "the pane host is started by its own app; `fleet seat spawn <seat>` opens a seat's pane on it"),
    ("adopt", "`fleet seat add <seat> --adopt-pid PID` or `--adopt-launch PATH` takes a running seat into its record"),
];

/// gen3 `_moved(word, text)`: the refusal a MOVED word answers with, exit 2, or None for a word the table does not hold.
pub fn moved(word: &str) -> Option<CliAnswer> {
    MOVED.iter().find(|(w, _)| *w == word).map(|(w, text)| CliAnswer::refuse(2, format!("fleet seat {w}: not in 0.1 as its own verb; {text}")))
}

/// gen3 cli_seat.rs `VERBS` (fleetd/seats/ops.py `seat_verbs`, seatwords.py `SERVED`, `toggle`/`learn`): every
/// `fleet seat` word some gen3 table serves, except the one owner 12-08 said not to port. That move is
/// `fleet seat fold --switch`. A word outside it and outside [`MOVED`] is not a seat verb.
pub const GEN3_VERBS: [&str; 56] = [
    "add", "archive", "autocompact", "availability", "board", "boot-brief", "catalog", "check", "composers", "doctor",
    "down", "face", "faces", "fold", "freeze", "grant", "helper", "identity-status", "key", "launch", "learn",
    "list", "model", "molt", "mood", "names", "park", "rebind", "recipe", "recut", "rehome", "relaunch", "rename", "rerender",
    "rest", "restore-launch", "resume", "resume-turn", "role", "scrub-env", "set", "silent-drop", "spawn", "state",
    "status", "stop", "succeed", "supervise", "thaw", "toggle", "type", "unpark", "up", "where", "who", "window",
];

/// gen3 cli_seat.rs `words_table`'s last answer: a word no gen3 table names is refused with `usage`, exit 2. None for a
/// word gen3's table does name (MOVED or [`GEN3_VERBS`]).
pub fn not_a_verb(word: &str, usage: &str) -> Option<CliAnswer> {
    (!GEN3_VERBS.contains(&word) && moved(word).is_none())
        .then(|| CliAnswer::refuse(2, format!("fleet seat: {} is not a fleet seat verb\n{usage}", crate::pytext::py_repr(word))))
}

/// gen3 `seatwords.py:410` boot-brief's usage.
pub const BOOT_BRIEF_USAGE: &str = "usage: fleet seat boot-brief [--rearm]";

/// The caller-environment names `boot-brief` reads (gen3 `ctx.peer_env`): the launch role and the room the seat was started
/// for. The front reads only these from the kernel's peer, as it does for duty 14 (fleetd-front server.rs).
pub const CALLER_ENV: [&str; 2] = ["FLEET_SEAT_ROLE", "FLEET_CHAT_ROOM"];

/// The caller-environment name `fleet seat scrub-env` reads (`LD_LIBRARY_PATH`): gen3 ops.py `scrub_env` reads the CALLER's
/// environ (`ctx.peer_env`) and drops the pane host's own bundled library dirs (hl/424; hosts/orca.py `scrub_library_path`).
pub const SCRUB_ENV: [&str; 1] = ["LD_LIBRARY_PATH"];

/// The caller-environment names a `cli.run` request reads: `fleet seat boot-brief` ([`CALLER_ENV`]) and `fleet seat
/// scrub-env` ([`SCRUB_ENV`]); None for every other request.
pub fn caller_env_names(request: &Map<String, Value>) -> Option<&'static [&'static str]> {
    let words = fleetd_infra::duty::words(request).unwrap_or_default();
    match (words.first().map(String::as_str), words.get(1).map(String::as_str)) {
        (Some("seat"), Some("boot-brief")) => Some(&CALLER_ENV),
        (Some("seat"), Some("scrub-env")) => Some(&SCRUB_ENV),
        _ => None,
    }
}

/// Whether a `cli.run` request is one that reads the caller's environment ([`CALLER_ENV`], [`SCRUB_ENV`]).
pub fn reads_caller_env(request: &Map<String, Value>) -> bool {
    caller_env_names(request).is_some()
}

/// gen3 `ops.py:351` `SCRUB_ENV_USAGE`.
pub const SCRUB_ENV_USAGE: &str = "usage: fleet seat scrub-env";

/// gen3 `hosts/orca.py:199 scrub_library_path` (hl/424): drop an AppImage's own bundled library dirs from
/// `LD_LIBRARY_PATH`: entries under `/tmp/.mount_orca-`, `$HOME/Applications/orca-` or `$HOME/.local/share/orca-` go;
/// every other entry stays, in order. Returns the value left (None when the variable is now unset).
pub fn scrub_library_path(environ: &mut Map<String, Value>) -> Option<String> {
    let value = environ.get("LD_LIBRARY_PATH").and_then(Value::as_str).unwrap_or("").to_owned();
    if value.is_empty() {
        return None;
    }
    let home = environ.get("HOME").and_then(Value::as_str).unwrap_or("").to_owned();
    let keep: Vec<&str> = value.split(':').filter(|entry| {
        if entry.is_empty() { return false; }
        if entry.starts_with("/tmp/.mount_orca-") { return false; }
        if !home.is_empty()
            && (entry.starts_with(&format!("{home}/Applications/orca-"))
                || entry.starts_with(&format!("{home}/.local/share/orca-")))
        {
            return false;
        }
        true
    }).collect();
    if keep.is_empty() {
        environ.remove("LD_LIBRARY_PATH");
        None
    } else {
        let left = keep.join(":");
        environ.insert("LD_LIBRARY_PATH".into(), Value::String(left.clone()));
        Some(left)
    }
}

/// `fleet seat scrub-env` (gen3 `ops.py:354 scrub_env`): the CALLER's `LD_LIBRARY_PATH` from `call.request["env"]` with the
/// pane host's bundled library dirs dropped; one line, or no line when nothing is left. It never reads this process's
/// own environment. Without a caller env (the front could not read it, or the caller is another uid) it refuses, never
/// answers an empty line.
pub(super) fn seat_scrub_env(call: &Call<'_>, rest: &[String]) -> CliAnswer {
    if fleetd_infra::argv::asks_help(rest) {
        return crate::duty::as_help(rest, CliAnswer::refuse(2, SCRUB_ENV_USAGE.to_owned()));
    }
    if !rest.is_empty() {
        return CliAnswer::refuse(2, "scrub-env takes no arguments".to_owned());
    }
    let Some(env) = call.request.get("env").and_then(Value::as_object) else {
        return CliAnswer::refuse(1, "fleet seat scrub-env: the caller's environment could not be read; nothing was scrubbed".to_owned());
    };
    let mut environ = env.clone();
    match scrub_library_path(&mut environ) {
        Some(left) => CliAnswer::out(0, vec![left]),
        None => CliAnswer::out(0, Vec::new()),
    }
}


const PANE_WOKEN_ARM: &str = "arm no `fleet chat wait` (pane-woken: fleet reaches you through your pane)";
const PANE_WOKEN_EXPIRY: &str = "pane-woken: read `fleet chat read --dm` and your room at the start of each turn and before you stop";

/// Python `str.format(**fields)` for the named fields a brief line uses: `{{`/`}}` are literal braces, a known `{name}` is
/// its value, and any other `{...}` stays as written (gen3 would raise on it; a brief never fails on one line).
pub fn pyfmt(template: &str, fields: &[(&str, &str)]) -> String {
    let (mut out, mut rest) = (String::with_capacity(template.len()), template);
    while let Some(i) = rest.find(['{', '}']) {
        out.push_str(&rest[..i]);
        let tail = &rest[i..];
        // A doubled brace is one literal brace (the first of the pair, as written).
        if tail.len() > 1 && tail.as_bytes()[1] == tail.as_bytes()[0] { out.push_str(&tail[..1]); rest = &tail[2..]; continue; }
        if tail.starts_with('{') {
            if let Some(end) = tail.find('}') {
                let name = &tail[1..end];
                if let Some((_, v)) = fields.iter().find(|(k, _)| *k == name) {
                    out.push_str(v);
                    rest = &tail[end + 1..];
                    continue;
                }
            }
        }
        out.push_str(&tail[..1]);
        rest = &tail[1..];
    }
    out.push_str(rest);
    out
}

fn text_of(v: Option<Value>) -> Option<String> { v.and_then(|v| v.as_str().map(str::to_owned)) }
fn list_of(v: Option<Value>) -> Vec<String> {
    v.and_then(|v| v.as_array().map(|a| a.iter().map(|x| x.as_str().map_or_else(|| x.to_string(), str::to_owned)).collect())).unwrap_or_default()
}

/// gen3 `fleetd/recut.py:528` `brief_line(seat)` with its `WORDS` (`recut.py:26-34`): a recut exists and is preferred.
pub fn recut_line(seat: &str) -> String {
    format!("When your context nears its limit, fleet prefers a recut to a compaction: `fleet seat fold {seat} --switch` starts the fold of \
your session (every human message and reply word for word, the newest work whole) in a new pane as this seat, the lead; work \
still running stays with the keeper, the old process (`{seat}.keeper`), which takes no rows and is closed by fleet when its work \
is in. Any seat may have the keeper beside it: rows to a seat reach its lead.")
}

/// gen3 `fleetd/seats/mcp.py:138-195` `connector_line`: the claude.ai connector line a seat granted one in
/// `mcp.connector_seats` is told at its start, else None. A refusal is the line, never a raise.
pub fn connector_line(seat: &str, record: &Map<String, Value>, setting: &dyn Fn(&str) -> Option<Value>) -> Option<String> {
    let harness = record.get("harness").and_then(Value::as_str);
    if !matches!(harness, Some(crate::recipe::CLAUDE_NATIVE | crate::recipe::CLAUDE_PROXY)) { return None; }
    let home = record.get("config_home").and_then(Value::as_str).filter(|s| !s.is_empty())?;
    let limit = setting("mcp.document_bytes").and_then(|v| v.as_u64())? as usize;
    let words = setting("mcp.connector_seats").map(|v| list_of(Some(v))).unwrap_or_default();
    let mut wanted = None;
    for word in &words {
        let (owner, account) = word.split_once('=').unwrap_or_default();
        if owner.is_empty() || !crate::record::valid_name(owner) || !account.contains('@') {
            return Some("claude.ai connectors UNKNOWN: MCP connector grant must be seat=<account email> words (mcp.connector_seats)".to_owned());
        }
        if owner == seat { wanted = Some(account.trim().to_lowercase()); }
    }
    let wanted = wanted?;
    // gen3 home_account: the resolved home's `.claude.json` `oauthAccount.emailAddress`, a missing file reading none.
    let path = std::fs::canonicalize(home).unwrap_or_else(|_| Path::new(home).to_path_buf()).join(".claude.json");
    let actual: Result<Option<String>, String> = match crate::wake::read::read_regular(&path) {
        Ok(None) => Ok(None),
        Err(e) => Err(e),
        Ok(Some(b)) if b.len() > limit => Err(format!("{} is over {limit} bytes", path.display())),
        Ok(Some(b)) => fleetd_infra::json::decode::<Value>(&b).map_err(|e| format!("{}: {e}", path.display())).map(|doc| {
            doc.get("oauthAccount").and_then(|a| a.get("emailAddress")).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_lowercase)
        }),
    };
    Some(match actual {
        Err(why) => format!("claude.ai connectors (Gmail) unavailable: the account its config home is on does not read ({why}), so this start stays strict"),
        Ok(Some(a)) if a == wanted => format!("claude.ai connectors load (Gmail): baseload is {wanted}, as mcp.connector_seats grants this seat"),
        Ok(a) => format!("Gmail unavailable: baseload is not {wanted} (the config home is on {}), so this start stays strict and loads no claude.ai connector", a.as_deref().unwrap_or("no readable account")),
    })
}

/// gen3 `learn_actuator.Actuators.candidates` over `<global>/.state/owner-actuators.sqlite`, read only: each candidate ruling's
/// text, by key. A store that will not read is the one omitted line gen3 prints (`seatwords.py:460-470`).
pub fn candidates(global: &Path) -> Vec<String> {
    let db = global.join(".state").join("owner-actuators.sqlite");
    match std::fs::symlink_metadata(&db) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(e) => return vec![format!("candidates omitted: the local store did not read ({e})")],
        Ok(m) if !m.file_type().is_file() => return vec!["candidates omitted: the local store did not read (not a regular file)".to_owned()],
        Ok(_) => {}
    }
    let read = || -> Result<Vec<String>, String> {
        let conn = rusqlite::Connection::open_with_flags(&db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX).map_err(|e| e.to_string())?;
        let mut stmt = conn.prepare("SELECT value FROM nouns WHERE key LIKE 'candidate:%' AND value IS NOT NULL ORDER BY key").map_err(|e| e.to_string())?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0)).map_err(|e| e.to_string())?;
        let mut out = Vec::new();
        for row in rows {
            let raw = row.map_err(|e| e.to_string())?;
            let doc: Value = fleetd_infra::json::decode(raw.as_bytes()).map_err(|e| e.to_string())?;
            out.push(doc.get("text").and_then(Value::as_str).unwrap_or("").to_owned());
        }
        Ok(out)
    };
    read().unwrap_or_else(|why| vec![format!("candidates omitted: the local store did not read ({why})")])
}

/// What `boot_brief` reads about its caller and its home: the seam the duty hands it, so the renderer is pure over its inputs.
pub struct BriefInputs<'a> {
    pub seat: &'a str,
    pub record: &'a Map<String, Value>,
    /// The caller's environment as the front read it ([`CALLER_ENV`]); empty when it read none.
    pub env: &'a Map<String, Value>,
    pub key_hex: Option<&'a str>,
    pub global: &'a Path,
    pub setting: &'a dyn Fn(&str) -> Option<Value>,
    pub now: f64,
    /// `--rearm`'s proof that a waiter is live for this seat: the census row's `live` count and `verdict`, when the
    /// caller read it. `None` (a caller that read no census) is UNKNOWN, never "no waiter": the brief then says so
    /// instead of claiming a re-arm it cannot see.
    pub waiter: Option<WaiterProof>,
}

/// A seat's live-waiter proof for `--rearm` ([`crate::wake`], the beacon census): how many waits are live, and the
/// census verdict word (LIVE, DEAF, UNPROVEN, PANE, ...).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WaiterProof {
    pub live: usize,
    pub verdict: String,
}

/// gen3 `SeatWords.boot_brief` (`seatwords.py:389-489`): the lines and notes, or a refusal. `rearm` is `--rearm`.
///
/// gen3's `brief_budget.check` (the brief plus AGENTS.md and the plain culture files under 12,000 bytes) is not applied: a gen5
/// release root carries none of the files it counts (measured 12-07 on release 7a96e9e4: only the plain-probe skill), so the
/// check would refuse every brief. The budget's own CLI (`fleetd brief-budget`, fleetd-front brief.rs) checks the shipped
/// default brief against a tree that carries them.
pub fn boot_brief(inp: &BriefInputs<'_>, rearm: bool) -> CliAnswer {
    let setting = |k: &str| (inp.setting)(k);
    let (seat, record) = (inp.seat, inp.record);
    let env_text = |k: &str| inp.env.get(k).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned);
    let rec_text = |k: &str| record.get(k).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned);
    // _role: the launch role picks only which roles arm the goal-refresh step; the brief is seat_role.brief_role's, "lead".
    let launch = if env_text("FLEET_SEAT_ROLE").or_else(|| rec_text("role")).unwrap_or_else(|| "lead".into()) == "worker" { "worker" } else { "lead" };
    let room = env_text("FLEET_CHAT_ROOM").or_else(|| rec_text("room"));
    let role = "lead";
    let pane_woken = crate::recipe::hookless(record.get("harness").and_then(Value::as_str).unwrap_or(""), Some(record));
    let names = crate::recipe::arm_names(record);
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    let (arm, expiry) = if pane_woken {
        (PANE_WOKEN_ARM.to_owned(), PANE_WOKEN_EXPIRY)
    } else {
        let beacon = crate::wake::waiters::beacon_arm(&names, seat, &setting);
        (beacon.call, beacon.expiry)
    };
    let room_shown = room.clone().unwrap_or_else(|| "derived at join (`fleet chat seats` shows it)".into());
    let room_flag = match room.as_deref() { None | Some("main") => String::new(), Some(r) => format!(" --room {r}") };
    let fields: [(&str, &str); 6] = [("seat", seat), ("role", role), ("room", &room_shown), ("room_flag", &room_flag), ("arm", &arm), ("expiry", expiry)];
    let team_template = text_of(setting("seats.brief_team_line")).unwrap_or_default();
    // The `{lanes}` field is retired with the lane-plan memo (meta 12-15): an override that still names it renders the
    // placeholder as written, never a stale file's line.
    let mut posture = vec![text_of(setting("seats.brief_pm_line")).unwrap_or_default(), team_template];
    posture.extend(list_of(setting("seats.brief_pm_lines")));
    let steps = list_of(setting(if rearm { "seats.brief_rearm_steps" } else { "seats.brief_steps" }));
    let mut lines: Vec<String> = steps.iter().map(|l| pyfmt(l, &fields)).collect();
    if rearm {
        lines.push(text_of(setting("seats.brief_rearm_resume")).unwrap_or_default());
        lines.extend(posture);
    } else {
        let at = lines.len().min(1);
        lines.splice(at..at, posture);
    }
    let claude = matches!(record.get("harness").and_then(Value::as_str), Some(crate::recipe::CLAUDE_NATIVE | crate::recipe::CLAUDE_PROXY));
    if claude && list_of(setting("goals.refresh_roles")).iter().any(|r| r == launch) {
        let mut periods: std::collections::BTreeMap<String, String> = std::collections::BTreeMap::new();
        for word in list_of(setting("goals.refresh_period_seats")) {
            let (name, value) = word.split_once('=').unwrap_or((word.as_str(), ""));
            if !name.trim().is_empty() && !value.trim().is_empty() { periods.insert(name.trim().to_owned(), value.trim().to_owned()); }
        }
        let base = setting("goals.refresh_period").map(|v| v.as_str().map_or_else(|| v.to_string(), str::to_owned)).unwrap_or_default();
        let period = periods.get(seat).or_else(|| periods.get("*")).cloned().unwrap_or(base);
        let prompt = text_of(setting("goals.refresh_prompt")).unwrap_or_default().replace("<room>", room.as_deref().unwrap_or("main")).replace("<seat>", seat);
        lines.push(pyfmt(&text_of(setting("seats.brief_goal_refresh_step")).unwrap_or_default(), &[("goal_period", &period), ("goal_prompt", &prompt)]));
    }
    if claude {
        lines.push(recut_line(seat));
        if let Some(said) = connector_line(seat, record, &setting) { lines.push(said); }
    }
    // The one-time face ask (owner 11-22): only while the seat wears no face, by its enrolled key, else by name.
    let ask = setting("face.ask_boot").is_none_or(|v| v.as_bool().unwrap_or(true) && !v.is_null());
    if ask {
        let worn = match crate::identity::faces_read(&crate::identity::path_for(&inp.global.join(".state"))) {
            crate::identity::FacesRead::Read(rows) => crate::identity::has(&rows, inp.key_hex, Some(seat)),
            _ => false,
        };
        if !worn {
            let template = text_of(setting("seats.brief_face_line")).unwrap_or_default();
            lines.push(if template.contains("{seat}") { pyfmt(&template, &[("seat", seat)]) } else { template });
        }
    }
    let candidates = candidates(inp.global);
    // gen3 beacons.startup_lines(record, seat): the native wait warmed in the main conversation.
    if pane_woken {
        lines.push("This seat is pane-woken: arm no `fleet chat wait`; your CLI starts no turn when a background command ends. Fleet reaches you through your pane; read `fleet chat read --dm` and your room at the start of each turn and before you stop. Keep peer-wake arrival framing intact.".to_owned());
    } else {
        let beacon = crate::wake::waiters::beacon_arm(&names, &shell_quote(seat), &setting);
        lines.push(if beacon.warm {
            format!("At session start, arm `{}` with your native streaming monitor in this main conversation; each row arrives as its event, so re-arm only when it reports its timeout. Keep peer-wake arrival framing intact.", beacon.command)
        } else {
            format!("At session start, arm `{}` with your native background tool in this main conversation; re-arm after it exits. Keep peer-wake arrival framing intact.", beacon.command)
        });
    }
    let mut notes = Vec::new();
    if rearm && record.get("harness").and_then(Value::as_str) == Some(crate::recipe::VENDOR_CLI) {
        // gen3 panewake.observe_boot: no first-turn acknowledgement reader is ported, so delivery is UNKNOWN, as gen3 says
        // when it reads none.
        notes.push("fleet seat boot-brief: its brief rendered, but no matching current first-turn intent was acknowledged; delivery remains UNKNOWN".to_owned());
    }
    let mut out = CliAnswer::out(0, lines.into_iter().chain(candidates).collect());
    // `--rearm` SAYS SO ONLY WHEN IT IS TRUE (task/13753): a re-arm that prints and exits 0 while no waiter exists leaves
    // the seat deaf and the caller certain it is not. On a Claude seat the waiter is its own Monitor, which a CLI cannot
    // start, so the honest answer is the exact arm and a non-zero exit; a vendor seat can be spawned, so there it is the
    // arm too. No census read (None) is UNKNOWN, and UNKNOWN refuses just as loudly rather than claim a waiter it cannot see.
    if rearm && !pane_woken {
        match inp.waiter.as_ref() {
            Some(w) if w.live > 0 => notes.push(format!(
                "re-armed: {} live waiter(s) for {seat} (census verdict {})",
                w.live, w.verdict
            )),
            Some(w) => {
                out.rc = 1;
                out.notes.push(format!(
                    "NOT re-armed: no live waiter for {seat} (census verdict {}); run: {arm}",
                    w.verdict
                ));
            }
            None => {
                out.rc = 1;
                out.notes.push(format!(
                    "NOT re-armed, UNKNOWN: no beacon census was read for {seat}, so no waiter is proved; run: {arm}"
                ));
            }
        }
    }
    out.notes.extend(notes);
    out
}

/// Python `shlex.quote`.
fn shell_quote(s: &str) -> String {
    if !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || "@%+=:,./-_".contains(c)) { return s.to_owned(); }
    format!("'{}'", s.replace('\'', "'\"'\"'"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pyfmt_fills_known_fields_and_keeps_braces() {
        assert_eq!(pyfmt("a {seat} {{x}} {other}", &[("seat", "s")]), "a s {x} {other}");
    }

    #[test]
    fn show_is_moved_with_gen3_words() {
        let a = moved("show").expect("show is MOVED");
        assert_eq!(a.rc, 2);
        assert_eq!(a.notes, vec!["fleet seat show: not in 0.1 as its own verb; `fleet seat where <seat>` and `fleet seat state <seat>`".to_owned()]);
        assert!(moved("list").is_none());
    }

    fn boot_lines_at_with_settings(record: Value, label: &str, seat: &str, rearm: bool, setting: &dyn Fn(&str) -> Option<Value>) -> Vec<String> {
        let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let global = std::env::temp_dir().join(format!("fleetd-seats-boot-brief-{label}-{}-{stamp}", std::process::id()));
        std::fs::create_dir_all(global.join(".state")).unwrap();
        let record = record.as_object().unwrap().clone();
        let env = Map::new();
        let inputs = BriefInputs { seat, record: &record, env: &env, key_hex: None, global: &global, setting, now: 0.0, waiter: None };
        let answer = boot_brief(&inputs, rearm);
        let _ = std::fs::remove_dir_all(&global);
        answer.lines
    }

    fn boot_lines_with_settings(record: Value, label: &str, rearm: bool, setting: &dyn Fn(&str) -> Option<Value>) -> Vec<String> {
        boot_lines_at_with_settings(record, label, "seat-a", rearm, setting)
    }

    fn boot_lines_at(record: Value, label: &str, seat: &str) -> Vec<String> {
        boot_lines_at_with_settings(record, label, seat, true, &|_| None)
    }

    fn boot_lines(record: Value, label: &str) -> Vec<String> {
        boot_lines_at(record, label, "seat-a")
    }

    #[test]
    fn boot_brief_tells_a_pane_woken_vendor_seat_to_arm_no_waiter() {
        let lines = boot_lines(serde_json::json!({"harness": crate::recipe::VENDOR_CLI, "cli": "devin"}), "pane");
        assert!(lines.iter().any(|line| line.contains("arm no `fleet chat wait`") && line.contains("through your pane")), "pane-woken brief lines: {lines:?}");
        assert!(!lines.iter().any(|line| line.contains("arm `fleet chat wait --seat")), "pane-woken brief must not arm a waiter: {lines:?}");
    }

    #[test]
    fn boot_brief_keeps_the_waiter_arm_for_a_hooked_claude_seat() {
        let lines = boot_lines(serde_json::json!({"harness": crate::recipe::CLAUDE_NATIVE}), "hooked");
        assert!(lines.iter().any(|line| line.contains("arm `fleet chat wait --seat seat-a`") && line.contains("re-arm after it exits")), "hooked brief lines: {lines:?}");
    }

    #[test]
    fn boot_brief_keeps_the_waiter_arm_for_a_self_waking_vendor_family() {
        let lines = boot_lines(serde_json::json!({"harness": crate::recipe::VENDOR_CLI, "cli": "agy"}), "self-waking");
        assert!(lines.iter().any(|line| line.contains("arm `fleet chat wait --seat seat-a`") && line.contains("re-arm after it exits")), "self-waking vendor brief lines: {lines:?}");
    }

    /// The warm beacon (meta 01daa4b4): a Claude Code seat, whose Monitor streams a follower, is taught the follower its
    /// `beacons.arm_recipes` entry names, re-armed only at the Monitor's timeout; a hooked vendor seat keeps the one-shot.
    #[test]
    fn boot_brief_arms_a_claude_seat_warm_and_a_vendor_seat_one_shot() {
        let setting = |key: &str| -> Option<Value> {
            match key {
                "seats.brief_steps" => Some(serde_json::json!(["Start {seat}: {arm}", "Expiry: {expiry}"])),
                "beacons.arm_recipes" => Some(serde_json::json!(["*=fleet chat wait --seat {seat}", "claude-native=fleet chat wait --seat {seat} --replace --follow"])),
                "beacons.lease_s" => Some(serde_json::json!(600)),
                _ => None,
            }
        };
        let claude = boot_lines_with_settings(serde_json::json!({"harness": crate::recipe::CLAUDE_NATIVE}), "warm-claude", false, &setting);
        assert_eq!(claude[0], "Start seat-a: Monitor(command: \"fleet chat wait --seat seat-a --replace --follow\", description: \"inbox beacon\", timeout_ms: 600000)", "{claude:?}");
        assert!(claude.iter().any(|l| l == &format!("Expiry: {}", crate::wake::waiters::WARM_EXPIRY)), "{claude:?}");
        assert!(claude.iter().any(|l| l.contains("arm `fleet chat wait --seat seat-a --replace --follow` with your native streaming monitor") && l.contains("re-arm only when it reports its timeout")), "{claude:?}");
        assert!(!claude.iter().any(|l| l.contains("run_in_background") || l.contains("re-arm after it exits")), "a warm seat is never taught the one-shot: {claude:?}");
        let agy = boot_lines_with_settings(serde_json::json!({"harness": crate::recipe::VENDOR_CLI, "cli": "agy"}), "cold-agy", false, &setting);
        assert_eq!(agy[0], "Start seat-a: Bash(command: \"fleet chat wait --seat seat-a\", run_in_background: true)", "{agy:?}");
        assert!(agy.iter().any(|l| l == &format!("Expiry: {}", crate::wake::waiters::ONE_SHOT_EXPIRY)), "{agy:?}");
        assert!(!agy.iter().any(|l| l.contains("Monitor(") || l.contains("--follow")), "a vendor seat keeps the one-shot: {agy:?}");
    }

    /// task/13753, the red-first tooth: `--rearm` must NOT print a re-arm it cannot prove. With no live waiter the answer
    /// exits non-zero and names the exact arm; with a live one it exits 0 and says how many. A caller that read no census
    /// is UNKNOWN and refused, never claimed.
    #[test]
    fn rearm_refuses_unless_a_waiter_is_proved_live() {
        let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let global = std::env::temp_dir().join(format!("fleetd-seats-rearm-{}", stamp));
        std::fs::create_dir_all(global.join(".state")).unwrap();
        let record: Map<String, Value> = serde_json::json!({"harness": crate::recipe::CLAUDE_NATIVE}).as_object().unwrap().clone();
        let env = Map::new();
        let setting = |key: &str| -> Option<Value> {
            match key {
                "seats.brief_rearm_steps" => Some(serde_json::json!(["Resume {seat}."])),
                "beacons.arm_recipes" => Some(serde_json::json!(["claude-native=fleet chat wait --seat {seat} --replace --follow"])),
                "beacons.lease_s" => Some(serde_json::json!(600)),
                _ => None,
            }
        };
        let run = |waiter: Option<WaiterProof>| {
            let inputs = BriefInputs { seat: "seat-a", record: &record, env: &env, key_hex: None, global: &global, setting: &setting, now: 0.0, waiter };
            boot_brief(&inputs, true)
        };
        let dead = run(Some(WaiterProof { live: 0, verdict: "DEAF".into() }));
        assert_eq!(dead.rc, 1, "no live waiter must exit non-zero: {dead:?}");
        assert!(dead.notes.iter().any(|n| n.contains("NOT re-armed") && n.contains("fleet chat wait --seat seat-a")), "{:?}", dead.notes);
        let unknown = run(None);
        assert_eq!(unknown.rc, 1, "an unread census is UNKNOWN, refused: {unknown:?}");
        assert!(unknown.notes.iter().any(|n| n.contains("UNKNOWN")), "{:?}", unknown.notes);
        let live = run(Some(WaiterProof { live: 2, verdict: "LIVE".into() }));
        assert_eq!(live.rc, 0, "a proved waiter passes: {live:?}");
        assert!(live.notes.iter().any(|n| n.contains("re-armed") && n.contains("2 live waiter")), "{:?}", live.notes);
        let _ = std::fs::remove_dir_all(&global);
    }

    /// The parity input fleet-codex ran against gen3 (job_228547b627bee31f91d4e1fc): the same two vendor records,
    /// normalized as sorted compact JSON and hashed as ledger/divergences.jsonl hashes an outcome.
    #[test]
    fn boot_brief_parity_input_hashes_the_gen5_outcome() {
        let devin = boot_lines_at(serde_json::json!({"harness": crate::recipe::VENDOR_CLI, "cli": "devin"}), "parity-devin", "fixture-seat")
            .iter().any(|line| line.contains("arm `fleet chat wait --seat fixture-seat`"));
        let agy = boot_lines_at(serde_json::json!({"harness": crate::recipe::VENDOR_CLI, "cli": "agy"}), "parity-agy", "fixture-seat")
            .iter().any(|line| line.contains("arm `fleet chat wait --seat fixture-seat`"));
        let outcome = serde_json::json!({"devin_waiter_arm": devin, "agy_waiter_arm": agy});
        let normalized = fleetd_infra::pyjson::dumps_value_compact_utf8(&outcome, true);
        let digest = fleetd_infra::crypto::sha256_hex(normalized.as_bytes());
        println!("{normalized}\nsha256:{digest}");
        assert_eq!(normalized, "{\"agy_waiter_arm\":true,\"devin_waiter_arm\":false}");
        assert_eq!(digest, "b2669bf3e9113a59a44a5d2bacf1dbb0011351f6b49c5e5252be7e08a860d491");
    }

    #[test]
    fn boot_brief_custom_brief_steps_never_leaks_waiter_arm_or_expiry_to_pane_woken_seat() {
        let record = serde_json::json!({"harness": crate::recipe::VENDOR_CLI, "cli": "devin"});
        for (mode_label, beacon_mode) in [("default", None), ("burst", Some("burst"))] {
            let setting = |key: &str| -> Option<Value> {
                match key {
                    "seats.brief_steps" => Some(serde_json::json!(["Start {seat}: {arm}", "Expiry: {expiry}"])),
                    "seats.brief_rearm_steps" => Some(serde_json::json!(["Resume {seat}: {arm}", "Expiry: {expiry}"])),
                    "seats_advice.beacon_mode" => beacon_mode.map(|m| Value::String(m.to_owned())),
                    _ => None,
                }
            };
            for rearm in [false, true] {
                let tag = format!("pane-custom-{mode_label}-{}", if rearm { "rearm" } else { "fresh" });
                let lines = boot_lines_with_settings(record.clone(), &tag, rearm, &setting);
                let step = &lines[0];
                let expiry_line = lines.iter().find(|l| l.starts_with("Expiry: ")).expect("custom expiry step missing");
                assert!(
                    step.contains("arm no `fleet chat wait`") && step.contains("pane-woken"),
                    "{tag}: custom {{arm}} must reflect pane-woken semantics: {step:?}"
                );
                assert!(
                    expiry_line.contains("pane-woken") && expiry_line.contains("fleet chat read --dm"),
                    "{tag}: custom {{expiry}} must reflect pane-woken semantics: {expiry_line:?}"
                );
                for forbidden in ["Bash(", "Monitor(", "fleet chat wait --seat", "run_in_background", "--follow", "one-shot:", "WARM:", "re-arm"] {
                    assert!(
                        !lines.iter().any(|l| l.contains(forbidden)),
                        "{tag}: pane-woken brief must not leak {forbidden:?}: {lines:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn boot_brief_custom_brief_steps_keeps_waiter_arm_and_expiry_for_hooked_and_self_waking_seats() {
        let records = [
            ("hooked", serde_json::json!({"harness": crate::recipe::CLAUDE_NATIVE})),
            ("self-waking", serde_json::json!({"harness": crate::recipe::VENDOR_CLI, "cli": "agy"})),
        ];
        for (seat_label, record) in records {
            for (mode_label, beacon_mode) in [("default", None), ("burst", Some("burst"))] {
                let setting = |key: &str| -> Option<Value> {
                    match key {
                        "seats.brief_steps" => Some(serde_json::json!(["Start {seat}: {arm}", "Expiry: {expiry}"])),
                        "seats.brief_rearm_steps" => Some(serde_json::json!(["Resume {seat}: {arm}", "Expiry: {expiry}"])),
                        "seats_advice.beacon_mode" => beacon_mode.map(|m| Value::String(m.to_owned())),
                        _ => None,
                    }
                };
                for rearm in [false, true] {
                    let tag = format!("{seat_label}-custom-{mode_label}-{}", if rearm { "rearm" } else { "fresh" });
                    let lines = boot_lines_with_settings(record.clone(), &tag, rearm, &setting);
                    let step = &lines[0];
                    let expiry_line = lines.iter().find(|l| l.starts_with("Expiry: ")).expect("custom expiry step missing");
                    if beacon_mode == Some("burst") && seat_label == "hooked" {
                        assert!(
                            step.contains("Monitor(command: \"fleet chat wait --seat seat-a --follow\""),
                            "{tag}: burst {{arm}} missing Monitor call: {step:?}"
                        );
                        assert!(
                            expiry_line.contains(crate::wake::waiters::WARM_EXPIRY),
                            "{tag}: burst {{expiry}} missing burst rule: {expiry_line:?}"
                        );
                    } else {
                        assert!(
                            step.contains("Bash(command: \"fleet chat wait --seat seat-a\", run_in_background: true)"),
                            "{tag}: default {{arm}} missing Bash call: {step:?}"
                        );
                        assert!(
                            expiry_line.contains(crate::wake::waiters::ONE_SHOT_EXPIRY),
                            "{tag}: default {{expiry}} missing one-shot rule: {expiry_line:?}"
                        );
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod hardening_w3_tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Duration;

    #[test]
    fn candidates_refuses_symlink_and_fifo() {
        let base = std::env::temp_dir().join(format!("fleetd-seats-w3-seatwords-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let global = base.join("global");
        let state = global.join(".state");
        std::fs::create_dir_all(&state).unwrap();
        let outside = base.join("outside.sqlite");
        let conn = rusqlite::Connection::open(&outside).unwrap();
        conn.execute("CREATE TABLE nouns (key TEXT, value TEXT)", []).unwrap();
        let row = serde_json::json!({"text": "leaked-candidate"}).to_string();
        conn.execute("INSERT INTO nouns VALUES ('candidate:1', ?1)", rusqlite::params![row]).unwrap();
        drop(conn);
        let db = state.join("owner-actuators.sqlite");
        std::os::unix::fs::symlink(&outside, &db).unwrap();
        let got = candidates(&global);
        assert_eq!(got.len(), 1);
        assert!(got[0].starts_with("candidates omitted:"), "symlink must not be followed: {got:?}");
        std::fs::remove_file(&db).unwrap();
        assert!(std::process::Command::new("mkfifo").arg(&db).status().unwrap().success());
        let g = global.clone();
        let (tx, rx) = mpsc::channel();
        let handle = std::thread::spawn(move || {
            let _ = tx.send(candidates(&g));
        });
        let got_fifo = match rx.recv_timeout(Duration::from_secs(1)) {
            Ok(v) => {
                let _ = handle.join();
                v
            }
            Err(_) => {
                let _ = std::fs::OpenOptions::new().write(true).open(&db);
                let _ = handle.join();
                panic!("candidates blocked on FIFO");
            }
        };
        assert_eq!(got_fifo.len(), 1);
        assert!(got_fifo[0].starts_with("candidates omitted:"), "FIFO must fail closed: {got_fifo:?}");
        let _ = std::fs::remove_dir_all(&base);
    }
}
