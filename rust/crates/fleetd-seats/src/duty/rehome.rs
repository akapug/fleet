use super::*;

const RENAME_USAGE: &str = crate::rename::USAGE;

const REHOME_USAGE: &str = "usage: fleet seat rehome <seat> --config-home DIR [--pin-until TIME --because WORDS] [--approve-start] [--dry-run] [--no-session]\n  --approve-start lets the seat's next start trust its worktree and its repository";

/// A setting as the rehome reads it: the fold's facts when this duty carries them, else the host's settings.
fn rehome_setting(duty: &SeatsDuty, key: &str) -> Option<Value> {
    if duty.fact_settings.is_some() { crate::ownaccount::counted_value(&duty.global_dir, key, duty.fold_setting(key)) } else {
        crate::host::Settings::get(&DutyHostSettings { global: &duty.global_dir, state_root: &duty.state_root }, key).ok()
    }
}

/// ONE PUBLIC VERSION CALLED THE FLEET HOME OTHERWISE. In 0.1.6 the export had put a neutral seat name into the shipped
/// default of `accounts.fleet_home_path`: `fleet-demo<letters>-claude-home`. Where only that link stands, the one the default
/// names is made beside it, to the same target; the old link stays, for the agents that run on it. A record that
/// names such a link starts its seat on the fleet home from now on, while both lead to the same folder: a start refuses
/// the old one, which fleet no longer manages. Only for the shipped default; no folder, login or setting is touched.
// writes: fleet's own
pub(super) fn take_over_fleet_home(duty: &SeatsDuty) {
    const KEY: &str = "accounts.fleet_home_path";
    let shipped = super::settings::shipped_defaults().get(KEY);
    // Settings that do not read are nobody's default: then nothing is touched.
    if shipped.is_none() || rehome_setting(duty, KEY).as_ref() != shipped { return; }
    let Some(home) = crate::rehome::fleet_home(shipped, &duty.global_dir) else { return };
    let Some(there) = home.parent().and_then(|fleet| std::fs::read_dir(fleet).ok()) else { return };
    let olds: Vec<PathBuf> = there.flatten().filter(|f| {
        f.file_name().to_str().and_then(|n| n.strip_prefix("fleet-demo")?.strip_suffix("-claude-home"))
            .is_some_and(|word| !word.is_empty() && word.bytes().all(|b| b.is_ascii_lowercase()))
    }).map(|f| f.path()).collect();
    if olds.is_empty() { return; }
    // A start takes a link only when it names its folder outright (home::config_dir).
    let absolute = |link: &Path| std::fs::read_link(link).ok().filter(|to| to.is_absolute());
    if home.symlink_metadata().is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) {
        let [old] = olds.as_slice() else { return };
        let Some(target) = absolute(old).filter(|_| old.is_dir()) else { return };
        // It replaces nothing: a link that came to stand there meanwhile stays.
        if let Err(e) = std::os::unix::fs::symlink(target, &home) {
            eprintln!("fleetd: the fleet home {} was not made from {}: {e}", home.display(), old.display());
            return;
        }
    }
    let usable = absolute(&home).is_some() || home.symlink_metadata().is_ok_and(|md| md.is_dir());
    let Some(folder) = std::fs::canonicalize(&home).ok().filter(|real| usable && real.is_dir()) else { return };
    let same: Vec<&PathBuf> = olds.iter().filter(|old| absolute(old).is_some() && std::fs::canonicalize(old).is_ok_and(|real| real == folder)).collect();
    let names_old = |v: Option<&Value>| v.and_then(Value::as_str).is_some_and(|h| same.iter().any(|old| old.as_path() == Path::new(h.trim())));
    let register = duty.register();
    for seat in register.own_names().unwrap_or_default() {
        if !register.get_map(&seat).is_ok_and(|rec| rec.is_some_and(|rec| names_old(rec.get("config_home")))) { continue; }
        let moved = register.update_map(&seat, |rec| {
            if !names_old(rec.get("config_home")) { return false; }
            let new = json!(home.to_string_lossy());
            if let Some(stamp) = rec.get_mut("minted_home").and_then(Value::as_object_mut).filter(|s| names_old(s.get("config_home"))) {
                stamp.insert("config_home".into(), new.clone());
            }
            rec.insert("config_home".into(), new);
            true
        });
        if let Err(e) = moved { eprintln!("fleetd: {seat}'s record still names an old link of the fleet home: {e}"); }
    }
}

/// Why `record` is project-homed under THE POOL-SEAT LAW, or None for a pool seat.
fn pool_law(duty: &SeatsDuty, record: &Map<String, Value>) -> Option<String> {
    crate::rehome::homed_by_settings(record, |key| rehome_setting(duty, key)).unwrap_or(None)
}

/// The `fleet seat rehome` line that puts `seat`'s record on a home [`seat_rehome`] admits, for a refusal to print: any DIR
/// for a project-homed seat; the fleet home itself for a pool seat (named outright, so the line runs as printed); else DIR
/// under the pin a pool seat off the fleet home needs. A start that refuses a record with no home prints it.
pub(super) fn rehome_line(duty: &SeatsDuty, seat: &str, record: &Map<String, Value>) -> String {
    let fleet_home = crate::rehome::fleet_home(rehome_setting(duty, "accounts.fleet_home_path").as_ref(), &duty.global_dir);
    match (pool_law(duty, record), fleet_home) {
        (Some(_), _) => format!("fleet seat rehome {seat} --config-home DIR"),
        (None, Some(home)) => format!("fleet seat rehome {seat} --config-home {}", crate::recipe::quote(&home.to_string_lossy())),
        (None, None) => format!("fleet seat rehome {seat} --config-home DIR --pin-until TIME --because WORDS"),
    }
}

/// Whether `record` starts Claude Code on the login of its own home: no proxy, no endpoint of its own, no other computer.
pub(super) fn spends_home_login(record: &Map<String, Value>) -> bool {
    claude_harness(record) && record.get("harness").and_then(Value::as_str) != Some(crate::recipe::CLAUDE_PROXY)
        && crate::proxytriple::direct_endpoint(record).is_none() && crate::healthtick::remote_node_map(record).is_none()
}

/// The fleet home for a new seat whose add names no home; Err: its own folder instead, with the reason where the signed-in
/// fleet home is not open to it. Only a native Claude seat of this host without an endpoint spends a home's login. A project
/// with an account of its own, or one `autoswitch.account_copy_never` names, never lands there by default, and neither does
/// anybody while the fleet home is on an account that does not pay for the seat's project.
pub(super) fn shared_home(duty: &SeatsDuty, seat: &str, record: &Map<String, Value>) -> Result<PathBuf, Option<String>> {
    use crate::accountpage::{never_names, Closed, NEVER_KEY};
    let text = |key: &str| record.get(key).and_then(Value::as_str);
    let settings = super::settings::start_settings_map(&duty.global_dir).map_err(|why| Some(format!("the settings did not read ({why})")))?;
    if text("harness") != Some(crate::recipe::CLAUDE_NATIVE) || record.contains_key("endpoint")
        || text("family") != settings.get("seats.native_family").and_then(Value::as_str)
        || crate::healthtick::remote_node_map(record).is_some() { return Err(None); }
    let home = crate::rehome::fleet_home(settings.get("accounts.fleet_home_path"), &duty.global_dir).filter(|h| h.is_dir()).ok_or(None)?;
    let account = crate::rehome::account_of(&home).ok_or(None)?;
    let closed = Closed::of(|key| settings.get(key).cloned()).map_err(|why| Some(why.trim_end_matches("; nothing copied").to_owned()))?;
    if let Some(word) = never_names(seat, text("project"), &crate::rehome::words(settings.get(NEVER_KEY))) { return Err(Some(format!("{NEVER_KEY} names {word}"))); }
    if let Some(why) = pool_law(duty, record) { return Err(Some(why)); }
    if closed.not_payer(text("project"), Some(&account)).is_some() { return Err(Some("the account it is on now does not pay for this project".to_owned())); }
    Ok(home)
}

pub(super) fn seat_rehome(duty: &SeatsDuty, call: &Call<'_>, rest: &[String]) -> CliAnswer {
    const USAGE: &str = REHOME_USAGE;
    // `--config-home` TAKES A VALUE, so this verb parses its own words: `parse` collects flag NAMES only, and would
    // leave the DIR as a positional word.
    let (mut words, mut target, mut dry, mut carry) = (Vec::<String>::new(), None::<String>, false, true);
    let (mut pin_until, mut because) = (None::<String>, None::<String>);
    let mut approve = false;
    let mut i = 0;
    while i < rest.len() {
        match rest[i].as_str() {
            h if HELP.contains(&h) => return CliAnswer::refuse(2, USAGE.into()),
            "--config-home" => {
                let Some(v) = rest.get(i + 1).filter(|v| !v.starts_with("--")) else {
                    return CliAnswer::refuse(2, format!("fleet seat rehome: --config-home takes a directory; {USAGE}"));
                };
                target = Some(v.clone()); i += 2;
            }
            flag @ ("--pin-until" | "--because") => {
                let Some(v) = rest.get(i + 1).filter(|v| !v.starts_with("--") && !v.trim().is_empty()) else {
                    return CliAnswer::refuse(2, format!("fleet seat rehome: {flag} takes a value; {USAGE}"));
                };
                if flag == "--pin-until" { pin_until = Some(v.clone()) } else { because = Some(v.trim().to_owned()) }
                i += 2;
            }
            "--dry-run" => { dry = true; i += 1; }
            "--no-session" => { carry = false; i += 1; }
            "--approve-start" => { approve = true; i += 1; }
            other if other.starts_with("--") => return CliAnswer::refuse(2, format!("fleet seat rehome: {other} is not a flag it takes")),
            other => { words.push(other.to_owned()); i += 1; }
        }
    }
    let Some(target) = target else {
        return CliAnswer::refuse(2, format!("fleet seat rehome: --config-home DIR is required; {USAGE}"));
    };
    if words.len() != 1 || !record::valid_name(&words[0]) {
        return CliAnswer::refuse(2, USAGE.into());
    }
    let seat = words[0].as_str();
    if let Err(ans) = require_manage(duty, call, "fleet seat rehome", Some(seat)) { return ans; }
    let target_path = PathBuf::from(&target);
    if !target_path.is_absolute() {
        return CliAnswer::refuse(1, "fleet seat rehome: --config-home takes an absolute path".into());
    }
    if !target_path.is_dir() {
        return CliAnswer::refuse(1, format!("fleet seat rehome: {target} is not a directory, so it cannot be a credential home"));
    }
    let register = duty.register();
    let Ok(Some(mut record)) = register.get_map(seat) else {
        return CliAnswer::refuse(1, format!("fleet seat rehome: {seat} has no record, so it has no credential home to move"));
    };
    let was = record.clone();
    // A Claude seat to every start (`claude_harness`: a record naming no harness, or `claude`, is one) reads its home from
    // this record, so only a vendor CLI is refused here, and its harness is a word the add below takes.
    if !claude_harness(&record) {
        let harness = record.get("harness").and_then(Value::as_str).unwrap_or("");
        let family = crate::seatwords::registered_family(seat, &record).unwrap_or("WORD");
        return CliAnswer::refuse(1, format!(
            "fleet seat rehome: {seat} runs {harness} and starts from no credential home; `fleet seat add {seat} --harness {harness} --family {family} --config-home DIR --replace` records how it starts"));
    }
    let before = record.get("config_home").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned);
    let setting = |key: &str| rehome_setting(duty, key);
    let homed = pool_law(duty, &record);
    if before.as_deref() == Some(target.as_str()) {
        // A pin left from when the seat was a pool seat: once it is project-homed the pin guards nothing, and at its end
        // autoswitch would move the seat onto the fleet home. Only the record changes, and only autoswitch reads the pin,
        // so a live seat needs no stop.
        let pin_ends = homed.is_some() && pin_until.is_none() && record.contains_key(crate::rehome::PIN_FIELD);
        // THE OWNER DOOR'S MARK, owed. A project-homed seat named its own home again is marked homed there; nothing else
        // moves, so a live seat needs no stop either.
        let onto_fleet = crate::rehome::fleet_home(setting("accounts.fleet_home_path").as_ref(), &duty.global_dir)
            .is_some_and(|f| crate::rehome::same_dir(&f, &target_path));
        let mark_owed = homed.is_some() && pin_until.is_none() && !onto_fleet && crate::rehome::rehomed_onto(&record, &target_path).is_none();
        let approves = approve && pin_until.is_none();
        if approves {
            if let Err(ans) = approve_worktree(seat, &target, &mut record) { return ans; }
        }
        if pin_ends || mark_owed || approves {
            let why = homed.as_deref().unwrap_or_default();
            let approved = || crate::home::minted_cwd(&record).map(|wt| format!("its next start there is approved for {}{}", wt.display(), trust_unseeded(duty, &target_path, &wt, Some(&wt))));
            let said: Vec<String> = [pin_ends.then(|| format!("its rehome pin {} ({why})", if dry { "ends" } else { "ended" })),
                mark_owed.then(|| format!("marked homed on {target}, nothing moved")), approves.then(approved).flatten()].into_iter().flatten().collect();
            if dry {
                return CliAnswer::out(0, vec![format!("fleet seat rehome {seat} - plan (nothing recorded): it stays on {target}; {}", said.join("; "))]);
            }
            if pin_ends { record.remove(crate::rehome::PIN_FIELD); }
            if mark_owed {
                let at = UtcTimestamp::now().map(|t| t.as_unix_f64()).unwrap_or(0.0);
                let by = call.caller_text("name").filter(|c| !c.is_empty()).unwrap_or("an unnamed caller");
                record.insert(crate::rehome::HOMED_FIELD.into(), crate::rehome::homed_mark(&target, at, by));
            }
            if let Err(err) = record::put_changed(&register, seat, &was, &record) {
                return CliAnswer::refuse(1, format!("fleet seat rehome: the record: {err}; nothing was written"));
            }
            return CliAnswer::out(0, vec![format!("fleet seat rehome: {seat} stays on {target}; {}", said.join("; "))]);
        }
        return CliAnswer::refuse(1, format!("fleet seat rehome: {seat} is already on {target}; nothing to move"));
    }
    // A live seat other than the caller keeps its old home until it restarts, so the record would say otherwise.
    let caller = call.caller_text("name").unwrap_or("").to_owned();
    let census = duty.walk_census();
    let live = census.by_seat.get(seat).cloned().unwrap_or_default();
    if let (true, Some(why)) = (live.is_empty() && caller != seat, census.unproven(seat)) {
        return CliAnswer::refuse(1, format!("fleet seat rehome: whether {seat} is live is UNKNOWN: {why}; nothing was written"));
    }
    let live_pids: Vec<String> = live.iter().map(i32::to_string).collect();
    if !live_pids.is_empty() && caller != seat {
        return CliAnswer::refuse(1, format!(
            "fleet seat rehome: {seat} is live (pid {}); stop it first (`fleet seat stop {seat}`), then rehome it", live_pids.join(", ")));
    }
    // THE POOL-SEAT LAW: a pool seat off the fleet home only under a pin.
    let fleet_home = crate::rehome::fleet_home(setting("accounts.fleet_home_path").as_ref(), &duty.global_dir);
    let onto_fleet = fleet_home.as_deref().is_some_and(|f| crate::rehome::same_dir(f, &target_path));
    // A PROJECT WITH AN ACCOUNT OF ITS OWN never goes onto the shared one; its next start would only take it back.
    if onto_fleet && spends_home_login(&record) {
        match crate::ownaccount::of(&duty.global_dir, record.get("project").and_then(Value::as_str).unwrap_or_default()) {
            Ok(None) => {}
            Ok(Some(own)) => return CliAnswer::refuse(1, format!(
                "fleet seat rehome: {seat}'s project {0} has an account of its own, so {seat} never goes onto the fleet home; `fleet projects account {0} --shared --apply` takes that account off the project first; nothing moved", own.project)),
            Err(why) => return CliAnswer::refuse(1, format!("fleet seat rehome: {why}; nothing moved")),
        }
    }
    let fleet_said = fleet_home.as_deref().map_or_else(|| "(accounts.fleet_home_path is unset)".into(), |f| f.display().to_string());
    let pin = match (onto_fleet, &homed, pin_until.as_deref(), because.as_deref()) {
        (true, _, None, _) | (false, Some(_), None, _) => None,
        (true, _, Some(_), _) => return CliAnswer::refuse(2, format!(
            "fleet seat rehome: {target} is the fleet home, where a pool seat belongs; a rehome onto it takes no --pin-until")),
        (false, Some(why), Some(_), _) => return CliAnswer::refuse(2, format!(
            "fleet seat rehome: {seat} is project-homed ({why}), so it rehomes freely; --pin-until is for a pool seat off the fleet home")),
        (false, None, Some(until), Some(words)) => {
            let now = UtcTimestamp::now().map(|t| t.as_unix_f64()).unwrap_or(0.0);
            match crate::lifecycle::parse_until(until, now, &crate::lifecycle::owner_zone(&duty.global_dir)) {
                (Some(u), None) => Some((u, words.to_owned(), now)),
                (_, why) => return CliAnswer::refuse(2, format!("fleet seat rehome: --pin-{}", why.unwrap_or_default().trim_start_matches("--"))),
            }
        }
        (false, None, _, _) => return CliAnswer::refuse(1, format!(
            "fleet seat rehome: {seat} is a pool seat (its project is not homed in capacity.homed_pools, and its home is on no \
switchrule.excluded_homes account), so it lives on the fleet home {fleet_said}. Moving it to {target} needs \
--pin-until <time> --because <words> (the pin ends on its own: autoswitch moves it back once it expires); nothing moved")),
    };
    let pin_said = pin.as_ref().map_or_else(String::new, |(u, b, _)| format!("; pinned there until {} ({b}), then autoswitch moves it back onto the fleet home",
        crate::lifecycle::epoch_ts(*u).unwrap_or_else(|| u.to_string())));
    let shown = before.clone().unwrap_or_else(|| "(none)".into());
    record.insert("config_home".into(), Value::String(target.clone()));
    if approve {
        if let Err(ans) = approve_worktree(seat, &target, &mut record) { return ans; }
    }
    // The cwd the next start opens, and the folder fleet approved when it minted this home for the seat (if it did).
    let minted = crate::home::minted_cwd(&record);
    let cwd = minted.clone().or_else(|| record.get("worktree").and_then(Value::as_str).filter(|s| !s.is_empty()).map(PathBuf::from));
    if dry {
        let trust = cwd.as_deref().map_or_else(String::new, |cwd| trust_unseeded(duty, &target_path, cwd, minted.as_deref()));
        return CliAnswer::out(0, vec![format!(
            "fleet seat rehome {seat} - plan (nothing recorded): config_home {shown} -> {target}{pin_said}{trust}")]);
    }
    match &pin {
        Some((until, words, at)) => { record.insert(crate::rehome::PIN_FIELD.into(), crate::rehome::pin(*until, words, &target, *at, &caller)); }
        None => { record.remove(crate::rehome::PIN_FIELD); }
    }
    // THE OWNER DOOR'S MARK (crate::rehome::HOMED_FIELD): who put the seat on this home and when, so autoswitch's off-home
    // moves leave it there. A rehome onto the fleet home is home again, and holds nothing.
    if onto_fleet {
        record.remove(crate::rehome::HOMED_FIELD);
    } else {
        let at = UtcTimestamp::now().map(|t| t.as_unix_f64()).unwrap_or(0.0);
        let by = if caller.is_empty() { "an unnamed caller" } else { caller.as_str() };
        record.insert(crate::rehome::HOMED_FIELD.into(), crate::rehome::homed_mark(&target, at, by));
    }
    // The home it left, so a later `relaunch --resume` can top up the carried transcript once the old process has ended.
    match &before { Some(b) if carry => { record.insert("rehomed_from".into(), Value::String(b.clone())); } _ => { record.remove("rehomed_from"); } }
    if let Err(err) = record::put_changed(&register, seat, &was, &record) {
        return CliAnswer::refuse(1, format!("fleet seat rehome: the record: {err}; nothing was written"));
    }
    let mut note = String::new();
    if let Some(cwd) = &cwd {
        note = match crate::home::ensure_claude_trust(&target_path, cwd, std::time::Duration::from_secs(5), 3) {
            Ok(Some(_)) => format!("; the target home now trusts {}", cwd.display()),
            Ok(None) => trust_unseeded(duty, &target_path, cwd, minted.as_deref()),
            Err(err) => trust_unread(&err),
        };
    }
    if carry {
        match record.get("session").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            Some(sid) => note.push_str(&carry_session_in(Some(&duty.global_dir), &record, before.as_deref(), &target_path, sid).unwrap_or_else(|why| why)),
            None => note.push_str("; no session was carried (the record names none)"),
        }
    }
    CliAnswer::out(0, vec![format!(
        "fleet seat rehome: {seat} starts on {target} now (was {shown}){pin_said}{note}. No credential file was copied, read or written.")])
}

/// The operator's approval, bound to the home `target` and the seat's own worktree: the one stamp a start's permission seed reads.
fn approve_worktree(seat: &str, target: &str, record: &mut Map<String, Value>) -> Result<(), CliAnswer> {
    let Some(wt) = record.get("worktree").and_then(Value::as_str).filter(|s| Path::new(s).is_absolute()).map(str::to_owned) else {
        return Err(CliAnswer::refuse(1, format!("fleet seat rehome: --approve-start binds {target} to {seat}'s worktree, and the record names none; nothing moved")));
    };
    record.insert("minted_home".into(), crate::home::approval_stamp(target, &wt));
    Ok(())
}

/// What the seat's next start meets on `home` when this verb seeded nothing there (or, in a plan, has not yet). The seed
/// rule is `home::ensure_claude_trust`'s and is not widened here: a repository the home never trusted is said, not trusted.
fn trust_unseeded(duty: &SeatsDuty, home: &Path, cwd: &Path, minted: Option<&Path>) -> String {
    use crate::home::StartTrust;
    match crate::home::start_trust(home, cwd, minted) {
        Ok(StartTrust::Held) => format!("; the target home already trusts {}, so there is nothing to seed", cwd.display()),
        Ok(StartTrust::Owed) => format!("; trust for {} is seeded by the seat's next start at the latest", cwd.display()),
        Ok(unseeded) => duty.trust_words(&unseeded, cwd).map_or_else(String::new, |words| format!("; {words}")),
        Err(err) => trust_unread(&err),
    }
}

fn trust_unread(err: &crate::Error) -> String {
    format!("; {}", crate::home::trust_unread(err))
}

pub(super) fn carry_session(record: &Map<String, Value>, old_home: Option<&str>, new_home: &Path, sid: &str) -> Result<String, String> {
    carry(None, record, old_home, new_home, sid, true)
}

/// [`carry_session`] with `global` bound so a fallback copy in another folder is checked against the session's hook turns.
pub(super) fn carry_session_in(global: Option<&Path>, record: &Map<String, Value>, old_home: Option<&str>, new_home: &Path, sid: &str) -> Result<String, String> {
    carry(global, record, old_home, new_home, sid, true)
}

/// [`carry_session`] asked with nothing written: the refusal it would give, before a restart ends the old process.
/// When `global` is `Some`, a fallback copy in another folder is checked against the session's hook turns.
pub(super) fn carry_would_in(global: Option<&Path>, record: &Map<String, Value>, old_home: Option<&str>, new_home: &Path, sid: &str) -> Result<(), String> {
    carry(global, record, old_home, new_home, sid, false).map(drop)
}

/// The home an agent left when its project got a Claude account of its own (its record's field).
pub(super) const LEFT: &str = "account_left";

/// The conversation `record` names that stayed on the home its agent left for its project's own account, and that home: nothing
/// carries one onto that account or off it. None once the agent holds a conversation of its new home.
pub(super) fn left_session(record: &Map<String, Value>) -> Option<(String, String)> {
    let text = |k: &str| record.get(k).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
    let (left, home, sid) = (text(LEFT)?, text("config_home")?, text("session")?);
    (left != home && project_transcripts(Path::new(home), sid).is_empty()).then(|| (sid.to_owned(), left.to_owned()))
}

/// Every distinct regular transcript (plain `.jsonl` or packed `.jsonl.zst`, preferring plain per folder) of `sid` under
/// `home/projects/*` (skipping dot-folders), deduplicated by `(dev, ino)` and sorted by path.
fn project_transcripts(home: &Path, sid: &str) -> Vec<PathBuf> {
    use std::os::unix::fs::MetadataExt;
    let Ok(entries) = std::fs::read_dir(home.join("projects")) else { return Vec::new() };
    let mut found = BTreeMap::new();
    for entry in entries.flatten() {
        if entry.file_name().to_string_lossy().starts_with('.') {
            continue;
        }
        if let Some((path, meta)) = fleetd_infra::transcript::in_folder(&entry.path(), sid) {
            found.entry((meta.dev(), meta.ino())).or_insert(path);
        }
    }
    let mut out: Vec<PathBuf> = found.into_values().collect();
    out.sort();
    out
}

/// Where `sid`'s conversation lies under `home`: the record's own folder when it holds it (plain or packed), else
/// the one real file of that name in any folder (`fallback = true`). A record can name another folder than the one
/// the conversation was born in. Two different files (plain or packed) are not chosen between.
fn conversation_in(home: &str, wt: &str, sid: &str) -> Result<Option<(PathBuf, bool)>, String> {
    let here_dir = PathBuf::from(crate::census::claude_project(home, wt));
    if let Some((here, _)) = fleetd_infra::transcript::in_folder(&here_dir, sid) {
        return Ok(Some((here, false)));
    }
    let mut found = project_transcripts(Path::new(home), sid);
    match found.as_slice() {
        [a, b, ..] => Err(format!("; no session was carried ({} and {} are two different files of it, so neither is taken for it)", a.display(), b.display())),
        _ => Ok(found.pop().map(|p| (p, true))),
    }
}

/// Clock/flush slack allowed between a session's last hook turn edge and a fallback transcript file's mtime before treating
/// an other-folder copy as stale.
const STALE_FALLBACK_SLACK_S: f64 = 60.0;

/// Whether `other`'s bytes are a prefix of `src`'s plain bytes (opening either plain or packed transcripts read-only).
fn other_is_prefix_of_src(other: &Path, src: &Path) -> std::io::Result<bool> {
    let a = fleetd_infra::transcript::open_own(other)?;
    let b = fleetd_infra::transcript::open_own(src)?;
    if a.metadata()?.len() > b.metadata()?.len() {
        return Ok(false);
    }
    prefix_files(a, b)
}

fn carry(global: Option<&Path>, record: &Map<String, Value>, old_home: Option<&str>, new_home: &Path, sid: &str, write: bool) -> Result<String, String> {
    use std::os::unix::fs::MetadataExt;
    let wt = ["worktree", "repo"].iter().find_map(|k| record.get(*k).and_then(Value::as_str).filter(|s| !s.is_empty()));
    let (Some(old), Some(wt)) = (old_home.filter(|s| !s.is_empty()), wt) else {
        return Err("; no session was carried (the record names no old home or worktree)".into());
    };
    if sid.contains('/') || sid.contains("..") || sid.trim().is_empty() {
        return Err(format!("; no session was carried ({sid:?} is not a session id)"));
    }
    // Check uniqueness and identity across BOTH plain and packed transcripts before restoring anything, so two packed
    // transcripts or a stale fallback are never silently collapsed by `restore`.
    let Some((mut src, fallback)) = conversation_in(old, wt, sid)? else {
        let here = Path::new(&crate::census::claude_project(old, wt)).join(format!("{sid}.jsonl"));
        return Err(format!("; no session was carried ({} is not on disk, so the new home's copy cannot be proved final)", here.display()));
    };
    // When we fell back to another project folder than the record's worktree, verify against the session's hook edges
    // (`counters.json` call-at / turn-ended-at) so a stale copy left behind in one other folder is never mistaken for final.
    if fallback {
        if let Some(global) = global {
            let now = fleetd_infra::time::UtcTimestamp::now().map(|t| t.as_unix_f64()).unwrap_or(0.0);
            if let Some((call, _, ended)) = crate::gather::hook_edges(global, sid, now) {
                if let (Some(last_turn), Some(mtime)) = ([call, ended].into_iter().flatten().reduce(f64::max), super::handoff::mtime(&src)) {
                    if mtime + STALE_FALLBACK_SLACK_S < last_turn {
                        let lag = (last_turn - mtime) as i64;
                        return Err(format!(
                            "; no session was carried ({} is in another project folder and looks stale: its mtime predates the session's last hook turn by {lag}s)",
                            src.display()
                        ));
                    }
                }
            }
        }
    }
    // A session a cold-file cleaner packed is carried as the plain file the resume needs.
    if write && fleetd_infra::transcript::is_packed(&src) {
        fleetd_infra::transcript::restore(old, sid).map_err(|why| format!("; no session was carried (its packed transcript could not be put back: {why})"))?;
        let plain = fleetd_infra::transcript::plain_name(&src);
        if plain.is_file() {
            src = plain;
        }
    }
    // Under the folder name it has: Claude Code 2.1.358 `--resume` finds it there from any cwd.
    let (Some(src_dir), Some(folder)) = (src.parent(), src.parent().and_then(Path::file_name)) else {
        return Err(format!("; no session was carried ({} has no project folder)", src.display()));
    };
    let dst_dir = new_home.join("projects").join(folder);
    let dst = dst_dir.join(format!("{sid}.jsonl"));
    // Two homes that share their projects folder reach one file: it lies where the resume reads it.
    if std::fs::canonicalize(&src).ok().is_some_and(|real| std::fs::canonicalize(&dst).ok() == Some(real)) {
        return Ok(format!("; session {sid} lies in {}, which the new home reads too, so nothing was carried", dst_dir.display()));
    }
    // If `new_home` already holds a newer or diverging copy of `sid` under a DIFFERENT project folder, refuse rather than
    // copying a stale other-folder transcript beside it.
    if let Ok(src_meta) = std::fs::metadata(&src) {
        for other in project_transcripts(new_home, sid) {
            if other.parent().and_then(Path::file_name) == Some(folder) {
                continue;
            }
            if let Ok(om) = std::fs::metadata(&other) {
                if om.dev() == src_meta.dev() && om.ino() == src_meta.ino() {
                    continue;
                }
            }
            if !other_is_prefix_of_src(&other, &src).unwrap_or(false) {
                return Err(format!(
                    "; no session was carried ({} already holds a newer or diverging copy of {sid} in another folder than {}, so neither replaces the other)",
                    other.display(),
                    src.display()
                ));
            }
        }
    }
    // Dry run against a packed source: compare its decoded bytes against an existing `dst` without touching `old_home`.
    if !write && fleetd_infra::transcript::is_packed(&src) {
        let a = fleetd_infra::transcript::open_own(&src)
            .map_err(|err| format!("; WARNING session {sid} was not fully carried ({err}), so a --resume on the new home may not find it"))?;
        match std::fs::symlink_metadata(&dst) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                check_dst_ancestors(&dst)
                    .map_err(|err| format!("; WARNING session {sid} was not fully carried ({err}), so a --resume on the new home may not find it"))?;
            }
            Err(err) => {
                return Err(format!("; WARNING session {sid} was not fully carried ({err}), so a --resume on the new home may not find it"));
            }
            Ok(_) => {
                // fail-open-allow: open error is returned to the carry, which refuses the start.
                let b = std::fs::File::open(&dst)
                    .map_err(|err| format!("; WARNING session {sid} was not fully carried ({err}), so a --resume on the new home may not find it"))?;
                let (sa, sb) = (
                    a.metadata().map_err(|err| format!("; WARNING session {sid} was not fully carried ({err}), so a --resume on the new home may not find it"))?.len(),
                    b.metadata().map_err(|err| format!("; WARNING session {sid} was not fully carried ({err}), so a --resume on the new home may not find it"))?.len(),
                );
                let (short, long) = if sb < sa { (b, a) } else { (a, b) };
                if !prefix_files(short, long)
                    .map_err(|err| format!("; WARNING session {sid} was not fully carried ({err}), so a --resume on the new home may not find it"))?
                {
                    return Err(format!(
                        "; WARNING session {sid} was not fully carried ({} and {} hold diverging histories, so neither replaces the other), so a --resume on the new home may not find it",
                        src.display(),
                        dst.display()
                    ));
                }
            }
        }
        return Ok(String::new());
    }
    let mut copied = 0usize;
    let res = (|| -> std::io::Result<()> {
        if write { std::fs::create_dir_all(&dst_dir)?; }
        if copy_if_longer(&src, &dst, write)? { copied += 1; }
        let sub = src_dir.join(sid);
        if sub.is_dir() { copied += copy_tree_longer(&sub, &dst_dir.join(sid), write)?; }
        Ok(())
    })();
    if !write {
        return res.map(|()| String::new()).map_err(|err| format!("; WARNING session {sid} was not fully carried ({err}), so a --resume on the new home may not find it"));
    }
    let held = |p: &Path| std::fs::metadata(p).map(|m| m.len()).ok();
    match (res, held(&src), held(&dst)) {
        (Ok(()), Some(s), Some(d)) if d >= s => Ok(format!("; session {sid} carried to {} ({copied} file(s) copied; the old home keeps its copy)", dst_dir.display())),
        (Err(err), ..) => Err(format!("; WARNING session {sid} was not fully carried ({err}), so a --resume on the new home may not find it")),
        _ => Err(format!("; WARNING session {sid} was not carried: {} is missing or shorter than {}", dst.display(), src.display())),
    }
}

fn check_dst_ancestors(dst: &Path) -> std::io::Result<()> {
    for anc in dst.ancestors().skip(1) {
        match std::fs::metadata(anc) {
            Ok(md) if md.is_dir() => return Ok(()),
            Ok(_) => return Err(std::io::Error::other(format!("{} is not a directory", anc.display()))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Carry `src` to `dst` when `dst` is missing or shorter (an append-only transcript only grows). A missing `dst` is
/// a HARD LINK first; a link that cannot be made (another filesystem) falls back to a copy. A `dst` that is the
/// same inode is already carried. `Ok(true)` = linked or copied. TWO HISTORIES THAT DIVERGE (neither file a prefix
/// of the other: the conversation went on in both homes) are refused, both copies kept: replacing the shorter one
/// on length alone would drop the turns only it holds.
// writes: <the agent's new claude home>/projects; asked fleet seat rehome
fn copy_if_longer(src: &Path, dst: &Path, write: bool) -> std::io::Result<bool> {
    use std::os::unix::fs::MetadataExt;
    let s = std::fs::metadata(src)?;
    let d = match std::fs::symlink_metadata(dst) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if write {
                if std::fs::hard_link(src, dst).is_err() { std::fs::copy(src, dst)?; }
            } else {
                // fail-open-allow: open error is returned to the carry, which refuses the start.
                let _ = std::fs::File::open(src)?;
                check_dst_ancestors(dst)?;
            }
            return Ok(true);
        }
        Err(e) => return Err(e),
        Ok(_) => std::fs::metadata(dst)?,
    };
    if d.ino() == s.ino() && d.dev() == s.dev() { return Ok(false); }
    // A HELPER'S META IS A STATE, NOT A HISTORY: Claude Code replaces it whole when the helper ends or goes on, so a
    // helper that ended between the rehome and the stop read as "diverging" and refused the start of its seat. The one
    // written last stands.
    if src.to_str().is_some_and(|p| p.ends_with(".meta.json")) {
        if s.modified()? <= d.modified()? { return Ok(false); }
        if write { std::fs::copy(src, dst)?; }
        return Ok(true);
    }
    let (short, long) = if d.len() < s.len() { (dst, src) } else { (src, dst) };
    if !prefix_of(short, long)? {
        return Err(std::io::Error::other(format!("{} and {} hold diverging histories, so neither replaces the other", src.display(), dst.display())));
    }
    if d.len() >= s.len() { return Ok(false); }
    if write { std::fs::copy(src, dst)?; }
    Ok(true)
}

/// Whether `short`'s bytes are the first bytes of `long`, read in bounded chunks (a transcript can be gigabytes).
fn prefix_of(short: &Path, long: &Path) -> std::io::Result<bool> {
    // fail-open-allow: each open's error is returned to the carry, which then refuses the start.
    prefix_files(std::fs::File::open(short)?, std::fs::File::open(long)?)
}

fn prefix_files(mut a: std::fs::File, mut b: std::fs::File) -> std::io::Result<bool> {
    use std::io::Read;
    let (mut x, mut y) = (vec![0u8; 1 << 16], vec![0u8; 1 << 16]);
    loop {
        let n = a.read(&mut x)?;
        if n == 0 { return Ok(true); }
        b.read_exact(&mut y[..n]).map_err(|e| if e.kind() == std::io::ErrorKind::UnexpectedEof { std::io::Error::other("the longer file ended first") } else { e })?;
        if x[..n] != y[..n] { return Ok(false); }
    }
}

pub(super) fn copy_tree_longer(src: &Path, dst: &Path, write: bool) -> std::io::Result<usize> {
    if write { std::fs::create_dir_all(dst)?; }
    let mut n = 0;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let (from, to, ft) = (entry.path(), dst.join(entry.file_name()), entry.file_type()?);
        if ft.is_dir() { n += copy_tree_longer(&from, &to, write)?; } else if ft.is_file() && copy_if_longer(&from, &to, write)? { n += 1; }
    }
    Ok(n)
}

pub(super) fn seat_rename(duty: &SeatsDuty, call: &Call<'_>, rest: &[String]) -> CliAnswer {
    let (words, flags) = match parse(rest, &["--apply", "--dry-run", "--migrate-keyed"]) {
        Scan::Help => return CliAnswer::refuse(2, RENAME_USAGE.into()),
        Scan::Unknown(flag) => return CliAnswer::refuse(2, format!("fleet seat rename: {flag} is not a flag it takes")),
        Scan::Words(words, flags) => (words, flags),
    };
    if flags.contains("--migrate-keyed") {
        if !words.is_empty() { return CliAnswer::refuse(2, RENAME_USAGE.into()); }
        let apply = flags.contains("--apply") && !flags.contains("--dry-run");
        let held = identity::capability_set(identity::Subject::Context(call.caller.unwrap_or(&Value::Null)));
        if apply && !identity::has_capability(held.as_ref(), crate::rename::MANAGE) {
            return CliAnswer::refuse(1, format!("fleet seat rename --migrate-keyed: refused - --apply needs the capability {}; nothing was written", crate::rename::MANAGE));
        }
        return match crate::rename::migrate_keyed(&duty.global_dir, apply) {
            Ok(lines) => CliAnswer::out(0, lines),
            Err(why) => CliAnswer::refuse(1, format!("fleet seat rename --migrate-keyed: refused - {why}")),
        };
    }
    if words.len() != 2 || !words.iter().all(|w| record::valid_name(w)) { return CliAnswer::refuse(2, RENAME_USAGE.into()); }
    let (old, new) = (words[0].as_str(), words[1].as_str());
    let who = call.caller_text("name").unwrap_or("").to_owned();
    let held = identity::capability_set(identity::Subject::Context(call.caller.unwrap_or(&Value::Null)));
    let manage = identity::has_capability(held.as_ref(), crate::rename::MANAGE);
    let register = duty.register();
    // THE OLD NAME'S KEY LINKS FOLLOW ITS PROCESS: a live one's FLEETD_KEY_FILE names the old link, so the verb is told what
    // the duty's own census reads (the reading a relaunch trusts); a record that does not read leaves it UNKNOWN, links kept.
    let process = match register.get_map(old) {
        Ok(Some(record)) => duty.process_gone(old, &record, &duty.walk_census()).0,
        _ => crate::wake::relaunch::ProcessGone::Unknown,
    };
    let mut rename = crate::rename::Rename::new(&register, &duty.global_dir, old, new, who, manage, duty.seams.clone())
        .with_caller(call.caller)
        .with_process(process);
    let plan = match rename.plan() {
        Ok(plan) => plan,
        Err(crate::rename::PlanStop::Refused(why)) => return CliAnswer::refuse(1, format!("fleet seat rename {old} {new}: refused - {why}; nothing was written")),
        Err(crate::rename::PlanStop::Unchanged) => return CliAnswer::out(0, vec![crate::rename::unchanged_line(old, new)]),
    };
    let answer = if !flags.contains("--apply") || flags.contains("--dry-run") { rename.preview(&plan) } else { rename.apply(plan) };
    let mut lines = answer.lines;
    if answer.rc == 0 && flags.contains("--apply") && !flags.contains("--dry-run") {
        match super::expertwake::move_width_word(duty, call.caller_text("name").unwrap_or("owner"), old, new) {
            Ok(true) => lines.push(format!("its width word is under {new}")),
            Ok(false) => {}
            Err(why) => lines.push(format!("its width word is still under {old} ({why})")),
        }
    }
    CliAnswer::out(answer.rc, lines)
}
