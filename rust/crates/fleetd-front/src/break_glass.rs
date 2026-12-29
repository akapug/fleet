
use fleetd_infra::breakglass::{CallerContext, Proof};
use fleetd_infra::duty::CliAnswer;
use fleetd_release::argv::ParsedReleaseCommand;
use fleetd_release::follow::{BreakGlassLedgerEntry, BreakGlassPhase, BreakGlassRequest};
use fleetd_release::release_follow_rows as rows;
use fleetd_release::release_follower::{self as follower, Host, RealHost, ReleaseFollowerSettings};
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// How many commits the page offers, the newest first.
const SHOWN: usize = 12;

/// `read`: what is live, what may be pressed and how the last press ended. `press`: record `sha` and `reason` as `owner`.
pub(crate) fn op(global: PathBuf, owner: String) -> fleetd_console::LocalOp {
    Arc::new(move |op: &str, request: Map<String, Value>| {
        let now = fleetd_release::now_epoch_secs().ok_or("the clock did not read")?;
        let s = crate::tick::follower_settings(&global, now);
        let mut host = RealHost { timeout_s: 10, lag_page: &|_, _, _| Err("a press pages nobody".to_owned()) };
        if op == "read" {
            let (live, newer) = newer(&s, &mut host)?;
            // A repeat for a commit that went live meanwhile waits for nothing.
            let open = follower::open_intents(&s, now)?.into_iter().find(|i| newer.iter().any(|c| c["sha"] == i.sha.as_str()));
            return Ok(json!({"live": live, "commits": newer.iter().take(SHOWN).collect::<Vec<_>>(), "last": last(&s, open)?, "off": !s.enabled, "check_min": s.canary_s.div_ceil(60)}));
        }
        let word = |k: &str| request.get(k).and_then(Value::as_str).unwrap_or("").trim().to_owned();
        let (sha, reason) = (word("sha"), word("reason"));
        if op != "press" || reason.is_empty() { return Err("say in one line why".to_owned()); }
        // The door proved the owner before this press got here: the row's actor is his name and its proof says the door's.
        let proof = Proof { caller: CallerContext { name: owner.clone(), principal_id: Some("owner-door".to_owned()), seated: false,
            public_key_hex: None },
            by: fleetd_infra::breakglass::SIGNED_IN_PAGE.to_owned() };
        let mut req = BreakGlassRequest { sha, actor: owner.clone(), reason, ttl_secs: None, now: false, proof: None };
        fleetd_release::follow::admit_break_glass(&global, &mut req, Some(&proof)).map_err(|why| format!("refused - {why}"))?;
        Ok(json!({"said": ask(&s, &mut host, req, now)?.1}))
    })
}

/// Record the ask and start the follower's own unit. -> whether systemd took the start, and what to tell the caller: a taken
/// start is a request and no proof that the unit lived, and a refused one is said, on a repeat too. An error is an ask that
/// left no row.
fn ask(s: &ReleaseFollowerSettings, host: &mut dyn Host, req: BreakGlassRequest, now: u64) -> Result<(bool, String), String> {
    if !s.enabled { return Err("automatic releases are switched off (release.follow.enabled, or release.watch is none), so nothing would pick it up".to_owned()); }
    let ahead = |newer: &[Value]| newer.iter().any(|c| c["sha"] == req.sha.as_str());
    if !ahead(&newer(s, host)?.1) {
        // It may have landed since main was last read here.
        follower::read_main(s, host)?;
        if !ahead(&newer(s, host)?.1) { return Err("that commit is live already, was tried and taken back, or is not on main".to_owned()); }
    }
    let name = req.sha[..12].to_owned();
    if let Some(row) = rows::refuses(&rows::standing(s), host, &s.repo, &req.sha) {
        return Err(format!("{name} is held: {row}. To send it all the same, end that row by its commit first, then ask again: fleetd tick release follow drop-row COMMIT --actor NAME --reason TEXT"));
    }
    // An earlier ask that waits for a voice call does not answer one that says now.
    let asked = follower::open_intents(s, now)?.into_iter().find(|i| i.sha == req.sha && (!req.now || i.extra.get("now").is_some_and(|v| v == true)));
    let already = if asked.is_some() { ", asked for before; nothing was added" } else { "" };
    let row = match asked { Some(row) => row, None => follower::record_break_glass(s, &req, now)? };
    let (zone, tick) = (fleetd_infra::time::Zone::local(), follower::TICK_S / 60);
    let until = i64::try_from(row.expires_at).unwrap_or(i64::MAX);
    let until = format!("{} {}", zone.day_clock(until, zone.date_at(i64::try_from(now).unwrap_or(i64::MAX))), zone.abbr_at(until));
    let recorded = format!("{name} is recorded until {until}{already}");
    match start_unit(s, host) {
        Ok(()) => Ok((true, format!("{recorded}. Start requested, not confirmed: fleet takes it now, or within {tick} minutes of the end of a release it is already making. It is built, put live and checked for {} minutes, and taken back if the check fails. How it ended will stand on the console's Landed page.", s.canary_s.div_ceil(60)))),
        Err(why) => Ok((false, format!("{recorded}; start failed: {why}. The release follower's timer, every {tick} minutes, may still take it; see that it runs."))),
    }
}

/// The land door's way to the follower's rows: a reader's `--not-live` writes one, and a finding's cure goes into the one that
/// waits for it (None: none does).
pub(crate) fn holds(global: PathBuf) -> Arc<fleetd_gates::land::ports::Holds> {
    Arc::new(move |ask: &rows::Ask<'_>| {
        let now = fleetd_release::now_epoch_secs().ok_or("the clock did not read")?;
        let s = crate::tick::follower_settings(&global, now);
        let mut host = RealHost { timeout_s: 20, lag_page: &|_, _, _| Err("a row pages nobody".to_owned()) };
        match (ask.bad, ask.cure) {
            (Some(bad), Some(cure)) => rows::name_cure(&s, &mut host, bad, cure, ask.actor, now),
            _ => rows::record(&s, &mut host, ask, now).map(Some),
        }
    })
}

/// Ask systemd to start the follower's own unit, whose journal is the record of what goes live. -> why it did not.
fn start_unit(s: &ReleaseFollowerSettings, host: &mut dyn Host) -> Result<(), String> {
    let start = ["systemctl", "--user", "start", "--no-block", &format!("{}.service", follower::unit_base(&s.channel))].map(str::to_owned);
    match host.run(&start, &s.estate_root) {
        (0, _) => Ok(()),
        (code, why) => Err(why.lines().map(str::trim).find(|l| !l.is_empty()).map_or_else(|| format!("systemctl ended with {code} and said nothing"), str::to_owned)),
    }
}

/// `fleetd tick release follow --take-back SHA --actor NAME --reason TEXT`: a row for the follower, whose own unit takes the live
/// release back. -> whether systemd took the start, and what to tell the caller.
pub(crate) fn take_back(global: &Path, s: &ReleaseFollowerSettings, host: &mut dyn Host, [sha, actor, reason]: [&str; 3], now: u64) -> Result<(bool, String), String> {
    if let Some(why) = fleetd_release::follow::typed_owner(global, actor) { return Err(why); }
    let asked = follower::ask_take_back(s, sha, actor, reason, now)?;
    let tick = follower::TICK_S / 60;
    Ok(match start_unit(s, host) {
        Ok(()) => (true, format!("{asked}: its start is requested, not confirmed; where a pass runs already, the next one takes it within {tick} minutes of its end")),
        Err(why) => (false, format!("{asked}; start failed: {why}. The release follower's timer, every {tick} minutes, may still take it; see that it runs.")),
    })
}

/// `fab release follow` in the follower's own words: its status, and a commit asked for by name. `caller` is the proof the
/// front attested on the call; with none (the verb's own process), the key this process was given proves itself — the front's
/// `session.whoami` answer first, the identity store when the front does not answer in time.
pub(crate) fn words(global: &Path, cmd: &ParsedReleaseCommand, caller: Option<&Proof>, now: u64) -> CliAnswer {
    let s = crate::tick::follower_settings(global, now);
    let said: Result<(bool, String), String> = match cmd {
        ParsedReleaseCommand::FollowBreakGlass(req) => {
            let mut req = req.clone();
            if !s.enabled {
                if let Some(why) = fleetd_release::follow::typed_owner(global, &req.actor) { return CliAnswer::refuse(1, why); }
                return CliAnswer::refuse(1, "automatic releases are switched off (release.follow.enabled, or release.watch is none), so nothing would pick it up".to_owned());
            }
            let proof = match caller { Some(p) => Ok(p.clone()), None => prove(&s, global) };
            let proof = match proof {
                Ok(p) => p,
                Err(why) => return CliAnswer::refuse(1, unproved(global, &s, &req, &why)),
            };
            if let Err(why) = fleetd_release::follow::admit_break_glass(global, &mut req, Some(&proof)) {
                return CliAnswer::refuse(1, format!("fab release follow --break-glass: refused - {why}; nothing was recorded"));
            }
            let mut host = RealHost { timeout_s: 60, lag_page: &|_, _, _| Err("an ask pages nobody".to_owned()) };
            ask(&s, &mut host, req, now).map_err(|why| format!("nothing recorded: {why}"))
        }
        ParsedReleaseCommand::FollowStatus => follower::status(&s, now).map(|doc| {
            let last = [&doc["last"]["said"], &doc["last"]["why"]].into_iter().find_map(Value::as_str).unwrap_or("nothing yet");
            (true, format!("follow status of Fleet's releases ({}; no other project's live state is read here): {}\nlast: {}: {last}", s.repo.display(), doc["says"].as_str().unwrap_or_default(), doc["last"]["action"].as_str().unwrap_or("none")))
        }),
        _ => follower::status(&s, now).map(|doc| (true, serde_json::to_string_pretty(&doc).unwrap_or_default())),
    };
    match said {
        Ok((started, line)) => CliAnswer::out(i32::from(!started), line.lines().map(str::to_owned).collect()),
        Err(why) => CliAnswer::refuse(1, format!("fab release follow: {why}")),
    }
}

fn prove(s: &ReleaseFollowerSettings, _global: &Path) -> Result<Proof, String> {
    const WAIT_S: u64 = 5;
    let mut host = RealHost { timeout_s: WAIT_S, lag_page: &|_, _, _| Err("a proof pages nobody".to_owned()) };
    let offline = |front: &str| match crate::tick::proved_offline(&s.front_state_root, crate::tick::key_file().as_deref()) {
        Ok(caller) => Ok(Proof { caller, by: format!("offline: {front}") }),
        Err(why) => Err(format!("{front}; {why}")),
    };
    match crate::tick::proved_by_front(s, &mut host) {
        Ok(proof) if proof.caller.public_key_hex.is_none() => offline("the front's whoami carried no caller key").or(Ok(proof)),
        Ok(proof) => Ok(proof),
        Err(front) => offline(&front),
    }
}

/// The refusal of a break glass nobody is proved for, with the command the owner runs by hand. It leaves the key for him to
/// fill in: every seat runs as his user, so a line that named his key file would admit whoever pasted it, as him.
fn unproved(global: &Path, s: &ReleaseFollowerSettings, req: &BreakGlassRequest, why: &str) -> String {
    use fleetd_seats::recipe::{join, quote};
    let owner = crate::tick::setting(global, "chat.owner_names").as_array().and_then(|a| a.first()?.as_str().map(str::to_owned)).unwrap_or_else(|| "OWNER".to_owned());
    // No --actor: his key proves his name, and a typed owner name is refused even for him (follow::typed_owner).
    let mut words = vec!["follow".to_owned(), "--channel".to_owned(), s.channel.clone(), "--break-glass".to_owned(), req.sha.clone()];
    if !req.reason.is_empty() { words.extend(["--reason".to_owned(), req.reason.clone()]); }
    if let Some(ttl) = req.ttl_secs { words.extend(["--ttl".to_owned(), ttl.to_string()]); }
    if req.now { words.push("--now".to_owned()); }
    let path = |p: PathBuf| quote(&p.display().to_string());
    format!("fab release follow --break-glass: refused - no proved identity: {why}; nothing was recorded. Only a caller whose key the front or the identity store proves may; a seat that is neither asks one of them and stops here. The owner ({owner}) runs it by hand, with his own key:\n  FLEETD_KEY_FILE=OWNER_KEY_FILE FLEET_HOME={} {} tick release {}",
        path(global.parent().unwrap_or(global).to_path_buf()),
        path(fleetd_release::release_follower::estate_root(global).join("live/bin/fleetd")), join(&words))
}

/// The live release, and main's commits ahead of it that the follower would deploy, newest first: on main's first-parent
/// line, carrying the live one, and never tried and taken back (release_follower's `urgency` and `carries_live`).
fn newer(s: &ReleaseFollowerSettings, host: &mut dyn Host) -> Result<(String, Vec<Value>), String> {
    let live = follower::front_live_sha(s)?;
    let (repo, range) = (s.repo.display().to_string(), format!("{live}..origin/main"));
    let mut git = |words: &[&str]| {
        let argv: Vec<String> = ["env", "GIT_CONFIG_GLOBAL=/dev/null", "git", "-C", &repo].iter().chain(words).map(|w| (*w).to_owned()).collect();
        match host.run(&argv, &s.repo) { (0, said) => Ok(said), (_, said) => Err(format!("main did not read: {}", said.lines().next().unwrap_or("git gave no answer"))) }
    };
    let carries = git(&["rev-list", "--ancestry-path", &range])?;
    let carries: std::collections::BTreeSet<&str> = carries.lines().collect();
    let state = match fleetd_infra::fs::read_regular(&s.estate_root.join("follow-state.json")) {
        Ok(raw) => serde_json::from_slice::<Value>(&raw).map_err(|e| format!("what was tried before did not read: {e}"))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Value::Null,
        Err(e) => return Err(format!("what was tried before did not read: {e}")),
    };
    let tried = |sha: &str| state["tried"].as_array().is_some_and(|t| t.iter().any(|v| v == sha));
    let log = git(&["log", "--first-parent", "--format=%H%x09%ct%x09%s", &range])?;
    let rows = log.lines().filter_map(|l| {
        let mut parts = l.splitn(3, '\t');
        let (sha, at, what) = (parts.next()?, parts.next()?.parse::<u64>().ok()?, parts.next()?);
        (carries.contains(sha) && !tried(sha)).then(|| json!({"sha": sha, "at": at, "what": what}))
    }).collect();
    Ok((live, rows))
}

/// The newest press, or null: `waiting` while the follower owes it, else how its row ended.
fn last(s: &ReleaseFollowerSettings, open: Option<BreakGlassLedgerEntry>) -> Result<Value, String> {
    let (row, state) = if let Some(row) = open { (row, "waiting") } else {
        let raw = match fleetd_infra::fs::read_regular(&follower::breakglass_ledger(s)) {
            Ok(raw) => raw,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Value::Null),
            Err(e) => return Err(format!("the last press did not read: {e}")),
        };
        let Some(row) = raw.split(|b| *b == b'\n').filter_map(|l| serde_json::from_slice::<BreakGlassLedgerEntry>(l).ok()).max_by_key(|r| r.ts) else { return Ok(Value::Null) };
        let state = match (&row.phase, row.succeeded) { (BreakGlassPhase::Outcome, Some(true)) => "live", (BreakGlassPhase::Outcome, _) if !row.detail.as_deref().is_some_and(|d| d.starts_with(follower::RAN_OUT)) => "failed", _ => "ran out" };
        (row, state)
    };
    Ok(json!({"sha": row.sha, "by": row.actor, "reason": row.reason, "at": row.ts, "state": state, "detail": row.detail}))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The request is recorded all the same, so neither answer may say that nothing was, and both name the first one's
    /// end. danger: release: a cure somebody asked for by name is lost and nobody hears of it.
    #[test]
    fn an_ask_whose_unit_does_not_start_says_so_each_time_and_until_when_it_is_recorded() {
        const LIVE: &str = "1111111111111111111111111111111111111111";
        const CURE: &str = "2222222222222222222222222222222222222222";
        struct Systemd(i32);
        impl Host for Systemd {
            fn run(&mut self, argv: &[String], _: &Path) -> (i32, String) {
                let has = |w: &str| argv.iter().any(|a| a == w);
                if has("systemctl") { return (self.0, if self.0 == 0 { String::new() } else { "Failed to start: the unit is masked\nmore".to_owned() }); }
                (0, if has("log") { format!("{CURE}\t1000\ta cure\n") } else { format!("{CURE}\n") })
            }
            fn sleep(&mut self, _: u64) {}
            fleetd_release::front_process!(none);
        }
        let dir = std::env::temp_dir().join(format!("front-ask-{}", std::process::id()));
        let now = 1_798_000_000;
        // A lifetime set under two ticks is two ticks.
        let s = ReleaseFollowerSettings { enabled: true, estate_root: dir.join("estate"), repo: dir.clone(), channel: fleetd_release::release_follower::CHANNEL_DEFAULT.into(), unit_dir: dir.join("units"), breakglass_ttl_s: 60, ..crate::tick::follower_settings(&dir.join("_global"), now) };
        let drop_in = s.unit_dir.join(format!("{}.d", s.front_unit));
        std::fs::create_dir_all(&drop_in).expect("units");
        std::fs::create_dir_all(&s.estate_root).expect("estate");
        std::fs::write(drop_in.join("30-front.conf"), format!("[Service]\nExecStart=\nExecStart=/x/releases/{LIVE}/bin/fleetd\n")).expect("drop-in");
        let req = || BreakGlassRequest { sha: CURE.to_owned(), actor: "seat".to_owned(), reason: "a cure".to_owned(), ttl_secs: None, now: false, proof: None };
        // A commit that a row holds is answered with the row and the word that ends it, and nothing is recorded.
        let row = s.estate_root.join(format!("not-without/{CURE}.json"));
        std::fs::create_dir_all(row.parent().unwrap()).unwrap();
        std::fs::write(&row, json!({"bad": CURE, "cure": null, "actor": "a-reader", "reason": "it leaks", "at": now, "until": now + 900}).to_string()).unwrap();
        let held = ask(&s, &mut Systemd(0), req(), now).unwrap_err();
        assert!(held.contains("is held") && held.contains("a-reader") && held.contains("it leaks") && held.contains("drop-row") && follower::open_intents(&s, now).unwrap().is_empty(), "{held}");
        std::fs::remove_file(&row).unwrap();
        let asked = |code: i32, at: u64| ask(&s, &mut Systemd(code), req(), at).expect("recorded");
        let (first, again, taken) = (asked(1, now), asked(1, now + 120), asked(0, now + 180));
        let open = follower::open_intents(&s, now + 599).expect("ledger");
        assert_eq!((open.len(), open[0].expires_at), (1, now + 2 * follower::TICK_S), "one row, its first end");
        let zone = fleetd_infra::time::Zone::local();
        let until = format!("recorded until {} {}", zone.clock_12h(now as i64 + 600), zone.abbr_at(now as i64 + 600));
        for (started, said) in [&first, &again] { assert!(!started && said.contains(&until) && said.contains("start failed: Failed to start: the unit is masked."), "{said}"); }
        assert!(again.1.contains("nothing was added"), "{}", again.1);
        assert!(taken.0 && taken.1.contains(&until) && taken.1.contains("requested, not confirmed"), "{}", taken.1);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
