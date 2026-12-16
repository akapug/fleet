//! `fleet seat`'s one table: each word duty 2 answers, the line the usage prints for it and the body that runs it. The
//! dispatcher ([`SeatsDuty::seat`]) and `fleet seat`'s own usage ([`usage`]) both read it, so a word is listed when it is
//! served and served when it is listed.

use super::*;

/// What answers a word.
pub(super) enum Run {
    Answer(fn(&SeatsDuty, &Call<'_>, &[String]) -> Result<CliAnswer, Refusal>),
    /// One of the start verbs: they read the whole line, for what follows its `--`.
    Start(StartMode),
    /// Another duty claims `seat <word>`; the words router hands it there before this table is read.
    Elsewhere,
}
use Run::{Answer, Elsewhere, Start};

pub(super) struct SeatVerb {
    pub word: &'static str,
    /// Its arguments, as short as names the choice; `fleet seat <word> --help` prints them whole. Never " | ", which
    /// parts two verbs in the usage.
    args: &'static str,
    pub run: Run,
}

const fn verb(word: &'static str, args: &'static str, run: Run) -> SeatVerb {
    SeatVerb { word, args, run }
}

/// The words, under the heads the usage prints them by.
pub(super) static TABLE: [(&str, &[SeatVerb]); 6] = [
    ("reads", &[
        verb("list", "[--json]", Answer(|d, _, r| Ok(seat_list(d, r)))),
        verb("status", "[<seat>] [--json]", Answer(|d, _, r| Ok(seat_status(d, r)))),
        verb("where", "<seat> [--json]", Answer(|d, _, r| Ok(seat_where(d, r)))),
        verb("state", "<seat> [--json]", Answer(|d, _, r| Ok(seat_state(d, r)))),
        verb("who", "<seat> [--json]", Answer(|d, c, r| Ok(crate::who::seat_serve(d, c, r)))),
        verb("availability", "<seat> [--json]", Answer(|d, _, r| Ok(seatreads::availability(d, r)))),
        // The console roster's one reader (gen3 doctor.py `check_verb` -> console_roster `seat_check`), bound by the front
        // once the console exists; unbound it refuses naming the missing reader, never route_no_answer.
        verb("check", "<seat> [--json]", Answer(|d, _, r| Ok(seatreads::check(d, r)))),
        verb("doctor", "[<seat>...] [--json]", Elsewhere),
        verb("board", "[--json]", Answer(|d, _, r| Ok(roster::seat_board(d, r)))),
        verb("faces", "[--json]", Answer(|d, _, r| Ok(seatreads::faces(d, r)))),
        verb("catalog", "[--json]", Answer(|d, _, r| Ok(catalog(&d.register(), r)))),
        verb("names", "[--check] [--json]", Answer(|d, _, r| Ok(seat_names(&d.global_dir, &d.register(), r)))),
        verb("identity-status", "[--json]", Answer(seat_identity_status)),
        verb("composers", "[--json]", Answer(|d, _, r| Ok(composers::seat_composers(d, r)))),
        verb("resume-turn", "--show TOKEN|--status [--json]", Answer(|d, _, r| Ok(seatreads::resume_turn(d, r)))),
    ]),
    ("the seat", &[
        verb("boot-brief", "[--rearm]", Answer(|d, c, r| Ok(d.boot_brief(c, r)))),
        verb("face", "<glyph>", Answer(|d, c, r| Ok(face(d, c, r)))),
        verb("mood", "[<seat>]|set <word> [--rating 1-5]|rank|kudos <seat> <sticker>", Answer(|d, c, r| Ok(seat_mood(d, c, r)))),
        verb("rest", "<seat> --because TEXT [--until T] [--end]", Answer(|d, c, r| Ok(seat_rest(d, c, r)))),
        verb("helper", "add <seat> <name> --brief FILE [--model M]", Answer(|d, c, r| Ok(helpers::seat_helper(d, c, r)))),
        verb("learn", "slice|undo RECEIPT", Answer(|d, c, r| Ok(match &d.learn {
            Some(learn) => learn(held(c).as_ref(), r),
            None => CliAnswer::refuse(1, "fleet seat learn: no actuator seam is bound to this front's duty 2".into()),
        }))),
        verb("key", "<seat> [ctrl+b|enter|up|down] [--json]", Answer(seat_key)),
        verb("type", "<seat> --text LINE", Answer(|d, c, r| Ok(seat_type(d, c, r)))),
        verb("silent-drop", "[--seat S] [--once] [--dry-run] [--json]", Answer(|d, c, r| Ok(silentdrop::seat_silent_drop(d, c, r)))),
    ]),
    ("record", &[
        verb("add", "<seat> --harness H [--project P] [--family F] ...", Answer(|d, c, r| Ok(seat_add(d, c, r)))),
        verb("set", "<seat> --project NAME ...", Answer(|d, c, r| Ok(seatset::serve(d, c, r)))),
        verb("model", "[<seat> [<model>]] [--dry-run] [--json] [--because TEXT]", Answer(|d, c, r| Ok(model::serve(d, c, r)))),
        verb("window", "<seat> [<tokens>|default] [--json]", Answer(|d, c, r| Ok(seat_window(d, c, r)))),
        verb("rename", "<seat> <new> [--apply]", Answer(|d, c, r| Ok(seat_rename(d, c, r)))),
        verb("rehome", "<seat> --config-home DIR [--dry-run]", Answer(|d, c, r| Ok(seat_rehome(d, c, r)))),
        verb("rebind", "<seat>|--all [--apply]", Answer(|d, _, r| Ok(seat_rebind(d, r)))),
        verb("rerender", "<seat>|--all [--hooks] [--apply]", Answer(|d, _, r| Ok(seat_rerender(d, r)))),
        verb("archive", "<seat> --because TEXT", Answer(|d, c, r| Ok(seat_archive(d, c, r)))),
        verb("toggle", "[NAME [on|off]] [--json] [--because TEXT]", Answer(|d, c, r| Ok(match &d.toggle {
            Some(toggle) => toggle(held(c).as_ref(), c.caller_text("name").unwrap_or(""), r),
            None => CliAnswer::refuse(1, "fleet seat toggle: no settings writer is bound to this front's duty 2".into()),
        }))),
    ]),
    ("identity", &[
        verb("role", "<seat> <role> [--apply] [--json]", Answer(|d, c, r| Ok(seat_promote(d, c, r, "role")))),
        verb("grant", "<seat> <capability>[,...] [--dry-run] [--json]", Answer(|d, c, r| Ok(seat_promote(d, c, r, "grant")))),
        verb("agent-mint", "<seat>... [--dry-run]", Answer(|d, c, r| Ok(seat_agent_mint(d, c, r)))),
        verb("account-select", "<account-id>", Answer(|d, c, r| Ok(seat_account_select(d, c, r)))),
    ]),
    ("lifecycle", &[
        verb("recipe", "<seat> [--json]", Answer(|d, c, r| Ok(seat_recipe(d, c, r)))),
        verb("start", "<seat>", Start(StartMode::Start)),
        verb("launch", "<seat>", Start(StartMode::Launch)),
        verb("spawn", "<seat>", Start(StartMode::Spawn)),
        verb("resume", "<seat>", Start(StartMode::Resume)),
        verb("relaunch", "<seat> [--now [WHY]] [--dry-run]", Answer(|d, c, r| Ok(seat_relaunch(d, c, r)))),
        verb("stop", "<seat> [--reason R] [--dry-run]", Answer(|d, c, r| Ok(seat_stop(d, c, r)))),
        // gen3 `verbs.py:3242 down` / `:3291 up` pass `hosts`/proxy; the `_on` forms take a test's fake seams.
        verb("down", "<seat> [--reason R] [--print]", Answer(|d, c, r| Ok(downup::seat_down(d, c, r)))),
        verb("up", "<seat> [--print]", Answer(|d, c, r| Ok(downup::seat_up(d, c, r)))),
        verb("close", "<seat> --because TEXT [--force]", Answer(|d, c, r| Ok(seat_close(d, c, r)))),
        verb("freeze", "<seat> --until T --because TEXT", Answer(|d, c, r| Ok(seat_freeze(d, c, r)))),
        verb("thaw", "<seat>", Answer(|d, c, r| Ok(seat_thaw(d, c, r)))),
        verb("park", "<seat>", Answer(|d, c, r| Ok(d.seat_park(c, "park", r)))),
        verb("unpark", "<seat> --episode ID", Answer(|d, c, r| Ok(d.seat_park(c, "unpark", r)))),
        // gen3 grammar (fleetd/seats/fold.py:31,60): `seat fold --dry-run` MAKES AND CHECKS a fold and places nothing; the
        // carried seed (`seed_carried`, fold.py:346) rides the notice of the fold it writes.
        verb("fold", "<seat>|status <seat>|undo <seat> [--dry-run] [--json]", Answer(|d, c, r| Ok(match r.split_first() {
            Some((undo, rest)) if undo == "undo" => seat_fold_undo(d, c, rest),
            _ => seat_fold(d, c, r),
        }))),
        verb("autocompact", "--dry-run [--seat S] [--json]", Answer(|d, _, r| Ok(seat_autocompact(d, r)))),
        verb("supervise", "[--boot] [--apply]", Answer(|d, c, r| Ok(seat_supervise(d, c, r)))),
        verb("restore-launch", "[--nul] -- <argv>", Answer(|d, c, r| Ok(restorelaunch::serve_words(d, c.request, r)))),
        verb("scrub-env", "", Answer(|_, c, r| Ok(crate::seatwords::seat_scrub_env(c, r)))),
    ]),
    ("a node", &[
        verb("drain", "--node N [--because TEXT] [--force] [--dry-run]|--status", Answer(|d, c, r| Ok(nodedoor::serve(d, c, "drain", r)))),
        verb("return", "--node N [--dry-run]|--status", Answer(|d, c, r| Ok(nodedoor::serve(d, c, "return", r)))),
    ]),
];

pub(super) fn find(word: &str) -> Option<&'static SeatVerb> {
    TABLE.iter().flat_map(|(_, verbs)| verbs.iter()).find(|verb| verb.word == word)
}

/// What the caller may do, as the two seams bound by the front read it.
fn held(call: &Call<'_>) -> Option<std::collections::BTreeSet<String>> {
    identity::capability_set(identity::Subject::Context(call.caller.unwrap_or(&Value::Null)))
}

/// gen3 `fleetd/seats/seatwords.py` `USAGE`: what a bare `fleet seat` (or `fleet seat --help`) prints.
pub(super) fn usage() -> String {
    const WIDTH: usize = 120;
    let mut out = String::from("usage: fleet seat <verb> [args]");
    for (head, verbs) in &TABLE {
        let mut line = format!("  {head:<10}");
        let mut begun = false;
        for verb in *verbs {
            let item = format!("{} {}", verb.word, verb.args);
            let item = item.trim_end();
            if begun && line.len() + 3 + item.len() > WIDTH {
                out.push('\n');
                out.push_str(&line);
                line = " ".repeat(12);
                begun = false;
            }
            if begun {
                line.push_str(" | ");
            }
            line.push_str(item);
            begun = true;
        }
        out.push('\n');
        out.push_str(&line);
    }
    out.push_str("\n`fleet seat <verb> --help` prints one verb's usage; any other verb is not available.");
    out
}
