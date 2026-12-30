//! What `fleetd`'s command line asks for, decided before anything opens.

use std::path::{Path, PathBuf};

/// The verbs `fleetd` runs instead of serving; each reads the words after it with its own parser.
pub const VERBS: &[&str] = &[
    "land-door",
    "commit-guard",
    "tick",
    "release-manifest",
    "box-weight",
    "wallfront",
    "notary",
    "fold-child",
    "fab-eval",
    "fab-alarm",
    "fab-share-check",
    "twice",
    "interview",
    "project-setup",
    "watch",
    "guest",
    "desktop-wake",
    "export",
    "row-moves-dry",
    "moved-in",
    "blanked-book",
];

/// What `fleetd --help` prints, and what follows a refusal.
pub const USAGE: &str = "usage: fleetd                          serve the front: its state root from FLEETD_STATE_ROOT, else
                                       FLEET_HOME/_global/fleetd-front, else ~/.fleet/_global/fleetd-front
       fleetd --state-root DIR [--socket DIR/run/fleetd.sock] [--registry-binding-home DIR]
                                       serve, naming the root the environment already resolves (a unit's
                                       spelling of it); a root or socket it does not resolve is refused
       fleetd --registry-binding-home DIR
                                       serve with the release-selected estate: join the Store's own
                                       project/repository pair to the one registry key at DIR (the release
                                       manifest's home_repo); an operator registry-bindings.json stays
                                       authoritative for every pair it names
       fleetd tick NAME [ARGS...]      run one timer pass
       fleetd land-door ARGS...        what git asks of a land: merge-file, push-hook
       fleetd commit-guard VERB ARGS...
                                       the commit doors' native leak guard: its rungs and its installer
       fleetd release-manifest DIR     write into DIR's artifact-manifest.json the digest of every file of that release (what
                                       scripts/install runs before the release is live: a plugin loads by its digests)
       fleetd box-weight ARGS...       weigh agent systemd user units
       fleetd wallfront ARGS...        the wall front
       fleetd notary ARGS...           fleet notary in its own process (the whole audit)
       fleetd fold-child --memory-bytes N
                                       one fold job (JSON on stdin) under a memory bound; the front's fold
                                       jobs run here, never in the front's own process
       fleetd fab-eval stack|reading|overflow
                                       evaluate fab stack or utilization JSON from stdin (pure reader)
       fleetd fab-alarm --kind queue [--settings PATH] [--dry-run]
                                       one pass of the fab queue alarm (fab-queue-alarm-native timer)
       fleetd fab-share-check [--json] [--state PATH] [--post] [--room ROOM] [--owner SEAT]
                                       one spot check of every fab node and fabd's queue (fab-share-check timer)
       fleetd twice WORDS FILE | [--whole [MIN]] [--calls [THRESH]] FILE
                                       what the changed lines or functions of FILE hold that stands elsewhere in its
                                       checkout already (a line per copy, for the after-edit check)
       fleetd project-setup GLOBAL PATH add|forget FOLDER NAME [FLAGS]
                                       find, try and set what a project's landings ask, or take it back, in the
                                       caller's terminal (exec'd by fleet projects add|forget)
       fleetd guest gate GLOBAL SEAT   the one program a guest seat's ssh key can start: its calls, and no shell
       fleetd guest GLOBAL STATE CHAT join|leave|list ...
                                       let another person's agent in, or out again (exec'd by fleet seat guest)
       fleetd watch --global DIR [--to SEAT] [--dry-run] -- COMMAND [ARGS...] | --pane HANDLE [--host NAME]
                                       run COMMAND (or read a pane) in the caller's terminal and tell SEAT in chat
                                       when it errors, stalls or finishes (exec'd by fleet watch)
       fleetd desktop-wake --here --state-root DIR [--base-dir DIR]
                                       one hub desktop timer-wake & keystroke-echo probe run inside app.slice at Nice=0
       fleetd row-moves-dry [--state-root DIR]
                                       the rows the word measured of runnext.move_seats would move this minute (a
                                       list; nothing is moved or written)
       fleetd moved-in                 once, before the first start of a state folder that was copied here whole: prove every
                                       record of its tasks and questions, then open them in this place. One that is
                                       changed, cut or in use is refused, and nothing is written
       fleetd blanked-book COPY BLANKED
                                       COPY holds the tasks and questions of a Fleet as copied, BLANKED the same files with
                                       secret values written over with *: prove COPY, then seal BLANKED anew so that
                                       moved-in takes it. One that differs in anything but the * is refused
       fleetd export approve-spans --sha256 HEX
                                       record the operator-approved SHA-256 of reviewed_name_spans in the names table
       fleetd --version | -V           print the version
       fleetd --help | -h | help       print this
";

/// One reading of the command line.
#[derive(Debug, PartialEq, Eq)]
pub enum Invocation {
    /// Serve the front (`crate::run_estate`): the release-selected estate home the start names
    /// (`--registry-binding-home`), if any.
    Serve(Option<PathBuf>),
    /// Run a verb on the words after it.
    Verb(&'static str),
    Version,
    Help,
    /// Refused before anything opens: why, naming the word.
    Refuse(String),
}

/// Read `args` (argv after argv[0]) against the table. `state_root` resolves the root the environment names
/// (`crate::listen::state_root_from_env`), read only when a serve flag names one, and it opens nothing.
pub fn parse(args: &[String], state_root: impl FnOnce() -> Result<PathBuf, String>) -> Invocation {
    let Some(first) = args.first() else { return Invocation::Serve(None) };
    if let Some(verb) = VERBS.iter().find(|verb| **verb == first.as_str()) {
        return Invocation::Verb(verb);
    }
    if args.iter().any(|a| matches!(a.as_str(), "--help" | "-h")) || (args.len() == 1 && first == "help") {
        return Invocation::Help;
    }
    if args.len() == 1 && matches!(first.as_str(), "--version" | "-V") {
        return Invocation::Version;
    }
    let (mut root, mut socket, mut estate_home) = (None, None, None);
    let mut words = args.iter();
    while let Some(word) = words.next() {
        let (flag, inline) = match word.split_once('=') {
            Some((f @ ("--state-root" | "--socket" | "--registry-binding-home"), v)) => (f, Some(v)),
            _ => (word.as_str(), None),
        };
        let slot = match flag {
            "--state-root" => &mut root,
            "--socket" => &mut socket,
            "--registry-binding-home" => &mut estate_home,
            other => return Invocation::Refuse(format!("unknown argument {other:?}")),
        };
        let value = match inline {
            Some(v) if !v.is_empty() => v,
            Some(_) => return Invocation::Refuse(format!("{flag} wants a value")),
            None => match words.next() {
                Some(v) if !v.is_empty() => v.as_str(),
                _ => return Invocation::Refuse(format!("{flag} wants a value")),
            },
        };
        if slot.replace(PathBuf::from(value)).is_some() {
            return Invocation::Refuse(format!("{flag} given twice"));
        }
    }
    if let Some(home) = estate_home.as_deref().filter(|home| !home.is_absolute()) {
        return Invocation::Refuse(format!(
            "--registry-binding-home {} is not absolute: the release-selected estate home is a plain absolute directory",
            home.display()
        ));
    }
    let resolved = match state_root() {
        Ok(resolved) => resolved,
        Err(why) => return Invocation::Refuse(why),
    };
    if let Some(root) = root.filter(|root| *root != resolved) {
        return Invocation::Refuse(format!(
            "--state-root {} is not the state root the environment names ({}): the front reads its root from \
             FLEETD_STATE_ROOT, FLEET_HOME or HOME",
            root.display(),
            resolved.display()
        ));
    }
    let derived = socket_of(&resolved);
    if let Some(socket) = socket.filter(|socket| *socket != derived) {
        return Invocation::Refuse(format!(
            "--socket {} is not the front's socket ({}): it is always <state root>/run/fleetd.sock",
            socket.display(),
            derived.display()
        ));
    }
    Invocation::Serve(estate_home)
}

fn socket_of(root: &Path) -> PathBuf {
    crate::listen::SOCKET_REL.iter().fold(root.to_path_buf(), |path, part| path.join(part))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(args: &[&str]) -> Vec<String> {
        args.iter().map(|a| (*a).to_string()).collect()
    }

    fn read(args: &[&str]) -> Invocation {
        parse(&words(args), || Ok(PathBuf::from("/srv/front")))
    }

    #[test]
    fn every_word_is_read_against_the_table() {
        assert_eq!(read(&[]), Invocation::Serve(None));
        assert_eq!(read(&["--help"]), Invocation::Help);
        assert_eq!(read(&["-h"]), Invocation::Help);
        assert_eq!(read(&["help"]), Invocation::Help);
        assert_eq!(read(&["--state-root", "/srv/front", "--help"]), Invocation::Help);
        assert_eq!(read(&["--version"]), Invocation::Version);
        assert_eq!(read(&["-V"]), Invocation::Version);
        assert_eq!(read(&["tick", "--bogus"]), Invocation::Verb("tick"));
        assert_eq!(read(&["fab-eval", "stack"]), Invocation::Verb("fab-eval"));
        assert_eq!(read(&["commit-guard", "--help"]), Invocation::Verb("commit-guard"));
        assert_eq!(read(&["fab-share-check", "--json"]), Invocation::Verb("fab-share-check"));
        assert_eq!(read(&["box-weight", "--dry-run"]), Invocation::Verb("box-weight"));
        assert_eq!(read(&["interview", "--global", "/srv/global", "--questions"]), Invocation::Verb("interview"));
        assert_eq!(read(&["watch", "--global", "/srv/global", "--", "cargo", "--help"]), Invocation::Verb("watch"));
        assert_eq!(read(&["desktop-wake", "--here", "--state-root", "/srv/global"]), Invocation::Verb("desktop-wake"));
        assert_eq!(read(&["export", "approve-spans", "--sha256", &"0".repeat(64)]), Invocation::Verb("export"));
        assert_eq!(read(&["--state-root", "/srv/front", "--socket", "/srv/front/run/fleetd.sock"]), Invocation::Serve(None));
        assert_eq!(read(&["--registry-binding-home", "/srv/home"]), Invocation::Serve(Some(PathBuf::from("/srv/home"))));
        assert_eq!(read(&["--registry-binding-home=/srv/home"]), Invocation::Serve(Some(PathBuf::from("/srv/home"))));
        assert_eq!(read(&["--state-root=/srv/front", "--socket=/srv/front/run/fleetd.sock"]), Invocation::Serve(None));
        for refused in [
            &["--bogus"][..],
            &["--bogus=x"],
            &["serve"],
            &["--version", "x"],
            &["--state-root"],
            &["--state-root", ""],
            &["--state-root="],
            &["--socket="],
            &["--state-root", "/srv/front", "--state-root", "/srv/front"],
            &["--state-root=/srv/front", "--state-root", "/srv/front"],
            &["--state-root", "/elsewhere"],
            &["--state-root=/elsewhere"],
            &["--socket", "/tmp/fleetd.sock"],
            &["--socket=/tmp/fleetd.sock"],
            &["--registry-binding-home"],
            &["--registry-binding-home="],
            &["--registry-binding-home", "relative/home"],
            &["--registry-binding-home", "/srv/home", "--registry-binding-home", "/srv/home"],
        ] {
            assert!(matches!(read(refused), Invocation::Refuse(_)), "{refused:?} was not refused: {:?}", read(refused));
        }
    }

    #[test]
    fn a_root_the_environment_cannot_resolve_is_refused() {
        let got = parse(&words(&["--state-root", "/srv/front"]), || Err("no state root".into()));
        assert_eq!(got, Invocation::Refuse("no state root".into()));
    }
}
