use super::*;

/// gen3 `fleetd/seats/rename.py:42` `USAGE`.
const RENAME_USAGE: &str = crate::rename::USAGE;

const REHOME_USAGE: &str = "usage: fleet seat rehome <seat> --config-home DIR [--pin-until TIME --because WORDS] [--dry-run] [--no-session]";

/// `fleet seat rehome <seat> --config-home DIR` (gen3 `fleetd/seats/verbs.py:1417`, routed at `ops.py:421`): point a
/// seat's record at another credential home. The start reads `config_home` for `CLAUDE_CONFIG_DIR`, so this writes that
/// one field and nothing else — it never copies, reads or writes a credential value.
///
/// THE ONE GEN5-FIRST ADDITION, and the reason this row exists: after the record moves, the TARGET home is seeded with
/// Claude Code's folder trust for the seat's own cwd (`home::ensure_claude_trust`). gen3 does not do this, and a seat
/// relaunched onto a home that had never trusted its repo sat ~16 min DEAF at the "trust this folder" dialog until a
/// human clicked it (12-06 3:20-3:36pm PT). The seed follows `owed_seed`'s own rule — it trusts the cwd only when the
/// TARGET home already trusts the repository the cwd is a worktree of — so this cannot be used to make an untrusted
/// home trust an arbitrary path.
///
/// gen3's refusals are carried exactly: authority before any read of the register; a non-absolute `--config-home`; a
/// path that is not a readable, searchable directory; a seat whose harness starts from no credential home; a seat
/// already on that home; and a live seat other than the caller.
///
/// THE POOL-SEAT LAW ([`crate::rehome`], meta row 89ac837f): a pool seat is rehomed onto the fleet home freely, and
/// anywhere else only with `--pin-until TIME --because WORDS`, which records `rehome_pin` for autoswitch to move it back
/// once the pin has expired. A project-homed seat rehomes freely, and a move onto the fleet home ends any pin. A seat that
/// became project-homed under its pin is named its own home again to end the pin; that needs no stop.
pub(super) fn seat_rehome(duty: &SeatsDuty, call: &Call<'_>, rest: &[String]) -> CliAnswer {
    const USAGE: &str = REHOME_USAGE;
    // `--config-home` TAKES A VALUE, so this verb parses its own words: `parse` collects flag NAMES only, and would
    // leave the DIR as a positional word.
    let (mut words, mut target, mut dry, mut carry) = (Vec::<String>::new(), None::<String>, false, true);
    let (mut pin_until, mut because) = (None::<String>, None::<String>);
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
    // Authority before any read of the register, as gen3 does: one who may not write the seat hears the same refusal
    // whether or not it has a record.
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
    let harness = record.get("harness").and_then(Value::as_str).unwrap_or("");
    if !matches!(harness, crate::recipe::CLAUDE_NATIVE | crate::recipe::CLAUDE_PROXY) {
        return CliAnswer::refuse(1, format!(
            "fleet seat rehome: {seat} runs {harness} and starts from no credential home; `fleet seat add {seat} --harness {harness} --config-home DIR --replace` records how it starts"));
    }
    let before = record.get("config_home").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned);
    let setting = |key: &str| if duty.fact_settings.is_some() { duty.fold_setting(key) } else {
        crate::host::Settings::get(&DutyHostSettings { global: &duty.global_dir, state_root: &duty.state_root }, key).ok()
    };
    let homed = crate::rehome::project_homed(&record, &crate::rehome::homed_projects(setting("capacity.homed_pools").as_ref()),
                                             &crate::rehome::words(setting("switchrule.excluded_homes").as_ref()));
    if before.as_deref() == Some(target.as_str()) {
        // A pin left from when the seat was a pool seat: once it is project-homed the pin guards nothing, and at its end
        // autoswitch would move the seat onto the fleet home. Only the record changes, and only autoswitch reads the pin,
        // so a live seat needs no stop.
        if let (Some(why), None, true) = (&homed, &pin_until, record.contains_key(crate::rehome::PIN_FIELD)) {
            if dry {
                return CliAnswer::out(0, vec![format!("fleet seat rehome {seat} - plan (nothing recorded): it stays on {target}; its rehome pin ends ({why})")]);
            }
            record.remove(crate::rehome::PIN_FIELD);
            if let Err(err) = record::put_map(&register, seat, &mut record) {
                return CliAnswer::refuse(1, format!("fleet seat rehome: the record: {err}; nothing was written"));
            }
            return CliAnswer::out(0, vec![format!("fleet seat rehome: {seat} stays on {target}; its rehome pin ended ({why})")]);
        }
        return CliAnswer::refuse(1, format!("fleet seat rehome: {seat} is already on {target}; nothing to move"));
    }
    // A live seat other than the caller keeps its old home until it restarts, so the record would say otherwise.
    let caller = call.caller_text("name").unwrap_or("").to_owned();
    let live = duty.walk_census().by_seat.get(seat).cloned().unwrap_or_default();
    let live_pids: Vec<String> = live.iter().map(i32::to_string).collect();
    if !live_pids.is_empty() && caller != seat {
        return CliAnswer::refuse(1, format!(
            "fleet seat rehome: {seat} is live (pid {}); stop it first (`fleet seat stop {seat}`), then rehome it", live_pids.join(", ")));
    }
    // THE POOL-SEAT LAW: a pool seat off the fleet home only under a pin.
    let fleet_home = crate::rehome::fleet_home(setting("accounts.fleet_home_path").as_ref(), &duty.global_dir);
    let onto_fleet = fleet_home.as_deref().is_some_and(|f| crate::rehome::same_dir(f, &target_path));
    let fleet_said = fleet_home.as_deref().map_or_else(|| "(accounts.fleet_home_path is unset)".into(), |f| f.display().to_string());
    let pin = match (onto_fleet, &homed, pin_until.as_deref(), because.as_deref()) {
        (true, _, None, _) | (false, Some(_), None, _) => None,
        (true, _, Some(_), _) => return CliAnswer::refuse(2, format!(
            "fleet seat rehome: {target} is the fleet home, where a pool seat belongs; a rehome onto it takes no --pin-until")),
        (false, Some(why), Some(_), _) => return CliAnswer::refuse(2, format!(
            "fleet seat rehome: {seat} is project-homed ({why}), so it rehomes freely; --pin-until is for a pool seat off the fleet home")),
        (false, None, Some(until), Some(words)) => {
            let now = UtcTimestamp::now().map(|t| t.as_unix_f64()).unwrap_or(0.0);
            match crate::lifecycle::parse_until(until, now) {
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
    // The cwd the next start opens, and the folder fleet approved when it minted this home for the seat (if it did).
    let minted = crate::home::minted_cwd(&record);
    let cwd = minted.clone().or_else(|| record.get("worktree").and_then(Value::as_str).filter(|s| !s.is_empty()).map(PathBuf::from));
    if dry {
        let trust = cwd.as_deref().map_or_else(String::new, |cwd| trust_unseeded(&target_path, cwd, minted.as_deref()));
        return CliAnswer::out(0, vec![format!(
            "fleet seat rehome {seat} - plan (nothing recorded): config_home {shown} -> {target}{pin_said}{trust}")]);
    }
    match &pin {
        Some((until, words, at)) => { record.insert(crate::rehome::PIN_FIELD.into(), crate::rehome::pin(*until, words, &target, *at, &caller)); }
        None => { record.remove(crate::rehome::PIN_FIELD); }
    }
    // The home it left, so a later `relaunch --resume` can top up the carried transcript once the old process has ended.
    match &before { Some(b) if carry => { record.insert("rehomed_from".into(), Value::String(b.clone())); } _ => { record.remove("rehomed_from"); } }
    if let Err(err) = record::put_map(&register, seat, &mut record) {
        return CliAnswer::refuse(1, format!("fleet seat rehome: the record: {err}; nothing was written"));
    }
    // THE GEN5-FIRST SEED: the target home learns to trust this seat's own cwd, so its next start opens no dialog.
    // A seed that cannot run is said, never fatal: the record has already moved and a start still works.
    let mut note = String::new();
    if let Some(cwd) = &cwd {
        note = match crate::home::ensure_claude_trust(&target_path, cwd, std::time::Duration::from_secs(5), 3) {
            Ok(Some(_)) => format!("; the target home now trusts {}", cwd.display()),
            Ok(None) => trust_unseeded(&target_path, cwd, minted.as_deref()),
            Err(err) => trust_unread(&err),
        };
    }
    if carry {
        match record.get("session").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            Some(sid) => note.push_str(&carry_session(&record, before.as_deref(), &target_path, sid).unwrap_or_else(|why| why)),
            None => note.push_str("; no session was carried (the record names none)"),
        }
    }
    CliAnswer::out(0, vec![format!(
        "fleet seat rehome: {seat} starts on {target} now (was {shown}){pin_said}{note}. No credential file was copied, read or written.")])
}

/// What the seat's next start meets on `home` when this verb seeded nothing there (or, in a plan, has not yet). The seed
/// rule is `home::ensure_claude_trust`'s and is not widened here: a repository the home never trusted is said, not trusted.
fn trust_unseeded(home: &Path, cwd: &Path, minted: Option<&Path>) -> String {
    use crate::home::StartTrust;
    match crate::home::start_trust(home, cwd, minted) {
        Ok(StartTrust::Held) => format!("; the target home already trusts {}, so there is nothing to seed", cwd.display()),
        Ok(StartTrust::Owed) => format!("; trust for {} is seeded by the seat's next start at the latest", cwd.display()),
        Ok(unseeded) => unseeded.warning(cwd).map_or_else(String::new, |words| format!("; {words}")),
        Err(err) => trust_unread(&err),
    }
}

fn trust_unread(err: &crate::Error) -> String {
    format!("; {}", crate::home::trust_unread(err))
}

/// SESSION CARRY (owner 12-07 10:01am PT p0, relayed by meta row caba349a: "did the rehoming verb land in gen5 yet? ...
/// that's a high-use action"). Claude Code's `--resume` looks for the transcript under CLAUDE_CONFIG_DIR, so after a rehome
/// the session's transcript (`projects/<slug>/<session>.jsonl`) and its folder of subagent transcripts
/// (`projects/<slug>/<session>/`) are COPIED into the new home under the same project slug (the worktree with `/` and
/// `.` as `-`, as the saved-session fact reads it). Copy, never move: the old home keeps its copy, so a rehome back is a
/// record change again. A transcript is append-only, so a target file is replaced only when the source is LONGER (the
/// relaunch top-up after the old process ended); otherwise it is kept. No credential file is touched. gen3 rehome does
/// not carry a session; this is a gen5-first addition. `--no-session` skips it.
pub(super) fn carry_session(record: &Map<String, Value>, old_home: Option<&str>, new_home: &Path, sid: &str) -> Result<String, String> {
    let wt = ["worktree", "repo"].iter().find_map(|k| record.get(*k).and_then(Value::as_str).filter(|s| !s.is_empty()));
    let (Some(old), Some(wt)) = (old_home.filter(|s| !s.is_empty()), wt) else {
        return Err("; no session was carried (the record names no old home or worktree)".into());
    };
    if sid.contains('/') || sid.contains("..") || sid.trim().is_empty() {
        return Err(format!("; no session was carried ({sid:?} is not a session id)"));
    }
    let slug = wt.replace(['/', '.'], "-");
    let (src_dir, dst_dir) = (Path::new(old).join("projects").join(&slug), new_home.join("projects").join(&slug));
    let (src, dst) = (src_dir.join(format!("{sid}.jsonl")), dst_dir.join(format!("{sid}.jsonl")));
    // THE CARRY IS PROVED BY ITS RESULT: the new home holds the old one's final transcript, or a history it extends. With no
    // final source there is no proof (a copy already on the new home may be older than the last turn), so it is refused;
    // a relaunch that carried consumes `rehomed_from` (`seat_relaunch`), so a later one never asks for a source again.
    if !src.is_file() {
        return Err(format!("; no session was carried ({} is not on disk, so the new home's copy cannot be proved final)", src.display()));
    }
    let mut copied = 0usize;
    let res = (|| -> std::io::Result<()> {
        std::fs::create_dir_all(&dst_dir)?;
        if copy_if_longer(&src, &dst)? { copied += 1; }
        let sub = src_dir.join(sid);
        if sub.is_dir() { copied += copy_tree_longer(&sub, &dst_dir.join(sid))?; }
        Ok(())
    })();
    let held = |p: &Path| std::fs::metadata(p).map(|m| m.len()).ok();
    match (res, held(&src), held(&dst)) {
        (Ok(()), Some(s), Some(d)) if d >= s => Ok(format!("; session {sid} carried to {} ({copied} file(s) copied; the old home keeps its copy)", dst_dir.display())),
        (Err(err), ..) => Err(format!("; WARNING session {sid} was not fully carried ({err}), so a --resume on the new home may not find it")),
        _ => Err(format!("; WARNING session {sid} was not carried: {} is missing or shorter than {}", dst.display(), src.display())),
    }
}

/// Carry `src` to `dst` when `dst` is missing or shorter (an append-only transcript only grows). A missing `dst` is a HARD
/// LINK first (measured 12-07: a lead's transcript is 1.49 GB, and a link is one inode, so lines the old process writes
/// before its stop land in both names); a link that cannot be made (another filesystem) falls back to a copy. A `dst`
/// that is the same inode is already carried. `Ok(true)` = linked or copied. TWO HISTORIES THAT DIVERGE (neither file a
/// prefix of the other: the conversation went on in both homes) are refused, both copies kept: replacing the shorter one
/// on length alone would drop the turns only it holds.
fn copy_if_longer(src: &Path, dst: &Path) -> std::io::Result<bool> {
    use std::os::unix::fs::MetadataExt;
    let s = std::fs::metadata(src)?;
    let d = match std::fs::metadata(dst) {
        Ok(d) => d,
        Err(_) => { if std::fs::hard_link(src, dst).is_err() { std::fs::copy(src, dst)?; } return Ok(true); }
    };
    if d.ino() == s.ino() && d.dev() == s.dev() { return Ok(false); }
    let (short, long) = if d.len() < s.len() { (dst, src) } else { (src, dst) };
    if !prefix_of(short, long)? {
        return Err(std::io::Error::other(format!("{} and {} hold diverging histories, so neither replaces the other", src.display(), dst.display())));
    }
    if d.len() >= s.len() { return Ok(false); }
    std::fs::copy(src, dst)?;
    Ok(true)
}

/// Whether `short`'s bytes are the first bytes of `long`, read in bounded chunks (a transcript can be gigabytes).
fn prefix_of(short: &Path, long: &Path) -> std::io::Result<bool> {
    use std::io::Read;
    // fail-open-allow: each open's error is returned to the carry, which then refuses the start.
    let (mut a, mut b) = (std::fs::File::open(short)?, std::fs::File::open(long)?);
    let (mut x, mut y) = (vec![0u8; 1 << 16], vec![0u8; 1 << 16]);
    loop {
        let n = a.read(&mut x)?;
        if n == 0 { return Ok(true); }
        b.read_exact(&mut y[..n]).map_err(|e| if e.kind() == std::io::ErrorKind::UnexpectedEof { std::io::Error::other("the longer file ended first") } else { e })?;
        if x[..n] != y[..n] { return Ok(false); }
    }
}

fn copy_tree_longer(src: &Path, dst: &Path) -> std::io::Result<usize> {
    std::fs::create_dir_all(dst)?;
    let mut n = 0;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let (from, to, ft) = (entry.path(), dst.join(entry.file_name()), entry.file_type()?);
        if ft.is_dir() { n += copy_tree_longer(&from, &to)?; } else if ft.is_file() && copy_if_longer(&from, &to)? { n += 1; }
    }
    Ok(n)
}

pub(super) fn seat_rename(duty: &SeatsDuty, call: &Call<'_>, rest: &[String]) -> CliAnswer {
    let (words, flags) = match parse(rest, &["--apply", "--dry-run"]) {
        Scan::Help => return CliAnswer::refuse(2, RENAME_USAGE.into()),
        Scan::Unknown(flag) => return CliAnswer::refuse(2, format!("fleet seat rename: {flag} is not a flag it takes")),
        Scan::Words(words, flags) => (words, flags),
    };
    if words.len() != 2 || !words.iter().all(|w| record::valid_name(w)) { return CliAnswer::refuse(2, RENAME_USAGE.into()); }
    let (old, new) = (words[0].as_str(), words[1].as_str());
    let who = call.caller_text("name").unwrap_or("").to_owned();
    let held = identity::capability_set(identity::Subject::Context(call.caller.unwrap_or(&Value::Null)));
    let manage = identity::has_capability(held.as_ref(), crate::rename::MANAGE);
    let register = duty.register();
    let mut rename = crate::rename::Rename::new(&register, &duty.global_dir, old, new, who, manage, duty.seams.clone());
    let plan = match rename.plan() {
        Ok(plan) => plan,
        Err(crate::rename::PlanStop::Refused(why)) => return CliAnswer::refuse(1, format!("fleet seat rename {old} {new}: refused - {why}; nothing was written")),
        Err(crate::rename::PlanStop::Unchanged) => return CliAnswer::out(0, vec![crate::rename::unchanged_line(old, new)]),
    };
    let answer = if !flags.contains("--apply") || flags.contains("--dry-run") { rename.preview(&plan) } else { rename.apply(plan) };
    CliAnswer::out(answer.rc, answer.lines)
}
