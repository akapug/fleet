//! `fleet sessions resume <id-prefix> [--model M] [--json] [--go]`: print a session's resume line, or with `--go` open it in a new pane through the configured pane host.

use super::*;
use crate::sessions_catalog::{self, Res};

/// The page `fleet sessions resume --help` prints, and the tail of every refusal that ends in code 2 (an unknown flag,
/// a second word, no id): the first line is the usage alone, as other tests and scenarios read it. Each sentence below
/// is what [`resume`] does: with `--go` the session is opened in a new pane through the machine's pane host, and a
/// session already running is refused (two processes on one id write the same transcript); a session that belongs to a
/// seat is refused, naming `fleet seat resume <seat>`, the seat lifecycle's own door; without `--go` the line is only
/// printed for you to paste.
const USAGE: &str = "usage: fleet sessions resume <id-prefix> [--model M] [--json] [--go]
Prints the line that goes on with this session. --go opens it in a new window; it is refused where the session already runs.
example: fleet sessions resume 082bca18";

/// The pane host a resume opens in: the test seam when bound, else the machine's detected host (`seats.pane_host`).
fn host_for(duty: &SeatsDuty) -> Result<Box<dyn crate::host::PaneHost>, String> {
    if let Some(build) = &duty.host_fn {
        return build(None).map_err(|e| format!("pane host: {e}"));
    }
    let hs = DutyHostSettings { global: &duty.global_dir, state_root: &duty.state_root };
    match crate::host::detect(&hs) {
        Ok(Some((_, host))) => Ok(host),
        Ok(None) => Err("no pane host available".to_owned()),
        Err(err) => Err(format!("pane host error: {err}")),
    }
}

pub(super) fn resume(duty: &SeatsDuty, call: &Call<'_>, rest: &[String]) -> CliAnswer {
    let (mut go, mut json_out, mut model, mut id, mut i) = (false, false, None::<String>, None::<String>, 0);
    while i < rest.len() {
        match rest[i].as_str() {
            "--go" => { go = true; i += 1; }
            "--json" => { json_out = true; i += 1; }
            "--model" => {
                let Some(v) = rest.get(i + 1) else { return CliAnswer::refuse(2, USAGE.to_owned()); };
                model = Some(v.clone());
                i += 2;
            }
            w if w.starts_with('-') => {
                return CliAnswer::refuse(2, format!("fleet sessions resume: unknown flag {w}\n{USAGE}"));
            }
            w => {
                if id.is_some() { return CliAnswer::refuse(2, USAGE.to_owned()); }
                id = Some(w.to_owned());
                i += 1;
            }
        }
    }
    let Some(id) = id else { return CliAnswer::refuse(2, USAGE.to_owned()); };
    let hs = DutyHostSettings { global: &duty.global_dir, state_root: &duty.state_root };
    let row = match sessions_catalog::resolve(&hs, &duty.global_dir, &id) {
        Res::Row(row) => row,
        Res::Why(why) => return CliAnswer::refuse(1, format!("fleet sessions resume: {}", sessions_catalog::cv_why(&why))),
        Res::Defer(why) => return sessions_catalog::defer("sessions resume", why),
    };
    let sid = row.get("id").and_then(Value::as_str).unwrap_or("").to_owned();
    let short: String = sid.chars().take(8).collect();
    if !sessions_catalog::resumable(&row) {
        let program = row.get("harness").and_then(Value::as_str).unwrap_or("(unnamed)");
        return CliAnswer::refuse(1, format!("fleet sessions resume: session {short} is of the program {program}, which fleet knows no resume line for (nothing was opened)"));
    }
    let home = sessions_catalog::owning_home(&row);
    let line = sessions_catalog::resume_line_in(&row, model.as_deref(), home.as_deref());
    if !go {
        if json_out {
            return CliAnswer::out(0, vec![json!({"cmd": line, "sid": sid}).to_string()]);
        }
        return CliAnswer::out(0, vec![line]);
    }
    if let Err(why) = legacy_projects::allow_bare_resume(duty, call, &row, home.as_deref()) {
        return CliAnswer::refuse(1, format!("fleet sessions resume: refusing --go - {why}; use `fleet seat resume SEAT` for a managed launch (nothing was opened)"));
    }
    if let Err(why) = duty.register().names() {
        return CliAnswer::refuse(1, format!("fleet sessions resume: refusing --go - the seat register did not read ({why}), so whether a seat owns session {short} is not known (nothing was opened)"));
    }
    // A session a seat's record or live process names is the seat lifecycle's: `fleet seat resume SEAT` opens it with
    // the seat's own key, hooks and pane, which a bare resume pane would not carry.
    if let Some((seat, _)) = duty.claude_sessions().into_iter().find(|(_, (sessions, _))| sessions.contains(&sid)) {
        return CliAnswer::refuse(1, format!(
            "fleet sessions resume: refusing --go - session {short} belongs to seat {seat}: run `fleet seat resume {seat}` (nothing was opened)"
        ));
    }
    // A live process already running this session: two processes on one session id interleave both panes' writes.
    // A process list or an environment that did not read is not "nothing runs it".
    let census = duty.walk_census();
    let unread = match census.seats() {
        crate::census::Seats::Unknown(why) => Some(why.to_owned()),
        crate::census::Seats::Known(_) => census.unreadable().into_iter().find(|(source, _)| *source == crate::census::Source::Environ).map(|(_, why)| why.to_owned()),
    };
    if let Some(why) = unread {
        return CliAnswer::refuse(1, format!("fleet sessions resume: refusing --go - the running programs did not read ({why}), so whether session {short} is open already is not known (nothing was opened)"));
    }
    if let Some(live) = census.rows.iter().find(|r| r.session.as_deref() == Some(sid.as_str())) {
        let pane = live.pane.clone().unwrap_or_else(|| "(no pane named)".to_owned());
        return CliAnswer::refuse(1, format!(
            "fleet sessions resume: refusing --go - session {short} is already open in pane {pane} (pid {}); switch to that pane (nothing was opened)",
            live.pid
        ));
    }
    let host = match host_for(duty) {
        Ok(host) => host,
        Err(why) => return CliAnswer::refuse(1, format!("fleet sessions resume: {why}; paste instead: {line}")),
    };
    let cwd = row
        .get("cwd")
        .and_then(Value::as_str)
        .filter(|c| !c.is_empty() && Path::new(c).is_dir())
        .map(str::to_owned)
        .or_else(|| std::env::var("HOME").ok().filter(|h| !h.is_empty()))
        .unwrap_or_else(|| "/".to_owned());
    let title = format!("resume-{short}");
    let start = crate::host::Start {
        cwd: cwd.clone(),
        place: None,
        title: title.clone(),
        line: sessions_catalog::resume_exec_in(&row, model.as_deref(), home.as_deref()),
        folder: None,
        seat: title,
        had: None,
    };
    match host.start(&start) {
        Ok(handle) => {
            let cred = sessions_catalog::named_home(&row, home.as_deref()).map_or_else(|| "default account (unpinned)".to_owned(), |named| named.display().to_string());
            CliAnswer::out(0, vec![
                format!("resumed {short} via {} - pane {handle}", host.name()),
                format!("  cred: {cred}"),
                format!("  cwd : {cwd}"),
            ])
        }
        Err(err) => CliAnswer::refuse(1, format!("fleet sessions resume: cannot open a pane: {err}; paste instead: {line}")),
    }
}

#[cfg(test)]
mod sessions_resume_help {
    use super::*;

    /// The help keeps its first line, says in a sentence what the call does and shows one that can be typed.
    #[test]
    fn help_of_sessions_resume_says_what_go_does() {
        for (page, first, example) in [
            (USAGE, "usage: fleet sessions resume <id-prefix> [--model M] [--json] [--go]", "example: fleet sessions resume "),
        ] {
            assert_eq!(page.lines().next(), Some(first));
            assert!(page.lines().any(|l| l.trim_start().starts_with(example)), "no line {example:?} in: {page}");
            assert!(page.lines().skip(1).any(|l| l.trim_end().ends_with('.') && l.split_whitespace().count() > 6), "no sentence in: {page}");
        }
    }
}
