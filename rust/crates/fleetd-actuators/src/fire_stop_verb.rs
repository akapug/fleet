//! - `stops` is a read, answered by the front.
//! - `stop` and `lift` answer an `exec` of this release's `fleetd fire --global DIR ...`, as `fleet interview` does: the
//!   two facts that decide them, a trajectory among the caller's ancestors and a person at the caller's terminal, are
//!   true only of the caller's process. The front checks the words first, so a misspelt call starts nothing.

use crate::fire_list;
use crate::fire_store::{Home, Machine};
use crate::fire_stops;
use fleetd_infra::argv::asks_help;
use fleetd_infra::duty::CliAnswer;
use serde_json::{json, Map, Value};
use std::io::IsTerminal;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

/// Every `fleet fire` word this front serves.
pub const USAGE: &str = "usage: fleet fire list [WORDS...]   (see fleet fire list --help)
       fleet fire stops
       fleet fire stop ID | --tree ID | --all [--by WHO] [--why TEXT]   (--all: a person, at a terminal)
       fleet fire lift STOP --by NAME [--why TEXT]   (a person, at a terminal)";

/// The words [`answer`] takes after `fire`.
pub(crate) const WORDS: [&str; 3] = ["stops", "stop", "lift"];

const REFUSED_RC: i32 = 6;

#[derive(Debug, PartialEq, Eq)]
enum Ask {
    /// `seat`: the caller the front proved, when the stop names nobody.
    Stop { scope: &'static str, target: String, by: String, seat: String, why: String },
    Lift { sid: String, by: String, why: String },
}

/// `stop ...` or `lift ...` as the front and the process it execs both read it.
fn parse(args: &[String]) -> Result<Ask, String> {
    let (verb, rest) = args.split_first().ok_or("name stop or lift")?;
    let lifting = match verb.as_str() {
        "stop" => false,
        "lift" => true,
        other => return Err(format!("unknown word {other:?}")),
    };
    let (mut by, mut seat, mut why, mut tree, mut all, mut id) = (None, None, None, None, false, None);
    let mut words = rest.iter();
    while let Some(word) = words.next() {
        let (flag, inline) = match word.split_once('=') {
            Some((flag, value)) if flag.starts_with("--") => (flag, Some(value.to_owned())),
            _ => (word.as_str(), None),
        };
        let slot = match flag {
            "--all" if !lifting && inline.is_none() => {
                all = true;
                continue;
            }
            "--by" => &mut by,
            "--seat" if !lifting => &mut seat,
            "--why" => &mut why,
            "--tree" if !lifting => &mut tree,
            other if other.starts_with('-') => return Err(format!("unknown argument {word:?}")),
            _ => {
                if id.replace(word.clone()).is_some() {
                    return Err("name one id".into());
                }
                continue;
            }
        };
        let value = inline.or_else(|| words.next().cloned()).ok_or_else(|| format!("{flag} wants a value"))?;
        if slot.replace(value).is_some() {
            return Err(format!("{flag} given twice"));
        }
    }
    let why = why.unwrap_or_default();
    let given = |v: &Option<String>| v.as_deref().is_some_and(|v| !v.trim().is_empty());
    if lifting {
        return match (id, by) {
            (Some(sid), by) if given(&by) => Ok(Ask::Lift { sid, by: by.unwrap_or_default(), why }),
            (Some(_), _) => Err("name the person who lifts it (--by NAME)".into()),
            (None, _) => Err("name the stop to lift (fleet fire stops)".into()),
        };
    }
    let (by, seat) = (by.unwrap_or_default(), seat.unwrap_or_default());
    match (all, tree, id) {
        (true, None, None) => Ok(Ask::Stop { scope: "all", target: String::new(), by, seat, why }),
        (false, Some(target), None) if !target.is_empty() => Ok(Ask::Stop { scope: "tree", target, by, seat, why }),
        (false, None, Some(target)) => Ok(Ask::Stop { scope: "one", target, by, seat, why }),
        _ => Err("a stop names one of ID, --tree ID and --all".into()),
    }
}

fn usage(why: &str) -> CliAnswer {
    CliAnswer::refuse(2, format!("{USAGE}\nfleet fire: {why}"))
}

/// The front's half. `args` are the words after `fire`; `seat` is the caller its key proves, who placed a stop that
/// names nobody.
pub(crate) fn answer(global: &Path, args: &[String], seat: Option<&str>) -> Value {
    if asks_help(args) {
        return CliAnswer::out(0, USAGE.lines().map(str::to_owned).collect()).to_value();
    }
    if args.first().is_some_and(|w| w == "stops") {
        return match args.len() {
            1 => stops(global),
            _ => usage("stops takes no more words"),
        }
        .to_value();
    }
    let ask = match parse(args) {
        Ok(ask) => ask,
        Err(why) => return usage(&why).to_value(),
    };
    let exe = match fleetd_infra::proc::own_program() {
        Ok(exe) => exe,
        Err(why) => return CliAnswer::refuse(1, format!("fleet fire: {why}; nothing was stopped or lifted")).to_value(),
    };
    let Some(dir) = global.to_str() else {
        return CliAnswer::refuse(1, "fleet fire: the fleet home's path is not valid UTF-8; nothing was stopped or lifted".into()).to_value();
    };
    let mut argv = vec![json!(exe), json!("fire"), json!("--global"), json!(dir)];
    argv.extend(args.iter().map(|w| json!(w)));
    if let (Ask::Stop { by, .. }, Some(seat)) = (&ask, seat) {
        if by.is_empty() {
            argv.extend([json!("--seat"), json!(seat)]);
        }
    }
    json!({"lines": [], "notes": [], "rc": 0, "exec": {"argv": argv, "env": {}, "cwd": "", "unset": []}})
}

fn stops(global: &Path) -> CliAnswer {
    let stops = match fire_list::active_stops(global) {
        Ok(stops) => stops,
        Err(e) => return CliAnswer::refuse(1, format!("fleet fire stops: the stops did not read ({e})")),
    };
    let mut lines: Vec<String> = stops.iter().map(fire_list::stop_line).collect();
    if lines.is_empty() {
        lines.push("no stop is in force".into());
    }
    lines.extend(fire_list::ended_lines(global));
    CliAnswer::out(0, lines)
}

/// The caller's process. A stop or lift names no host, so none is read.
pub(crate) struct Caller;

impl Machine for Caller {
    fn clock(&self) -> f64 {
        SystemTime::now().duration_since(UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64())
    }
    fn token(&self, nbytes: usize) -> String {
        // With no random source the pid still parts two processes' stops placed in one second.
        let bytes = fleetd_infra::crypto::random_bytes::<8>().unwrap_or_else(|_| u64::from(self.pid()).to_le_bytes());
        fleetd_infra::crypto::hex_encode(&bytes[..nbytes.min(bytes.len())])
    }
    fn pid(&self) -> u32 {
        std::process::id()
    }
    fn host(&self) -> String {
        String::new()
    }
}

/// `fleetd fire --global DIR stop|lift ...`, the program [`answer`] names, run on the caller's terminal.
pub fn cli(args: &[String]) -> i32 {
    let (Some("--global"), Some(global)) = (args.first().map(String::as_str), args.get(1)) else {
        eprintln!("fleet fire: run it as `fleet fire`; the front names the fleet home");
        return 2;
    };
    let ask = match parse(&args[2..]) {
        Ok(ask) => ask,
        Err(why) => {
            eprintln!("{USAGE}\nfleet fire: {why}");
            return 2;
        }
    };
    let home = Home::at(Path::new(global).join("fire"), &Caller);
    let person = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    match act(&home, &ask, person) {
        Ok(said) => {
            println!("{said}");
            0
        }
        Err(why) if why.starts_with("refused") => {
            eprintln!("{why}");
            REFUSED_RC
        }
        Err(why) => {
            eprintln!("refused: {why}");
            REFUSED_RC
        }
    }
}

fn act(home: &Home<'_>, ask: &Ask, person: bool) -> Result<String, String> {
    let text = |rec: &Map<String, Value>, key: &str| rec.get(key).and_then(Value::as_str).unwrap_or("").to_owned();
    match ask {
        Ask::Stop { scope: "all", .. } if !person => Err(
            "refused: a stop on everything is placed by a person at a terminal (stdin and stdout a tty), as it is lifted; \
             this process has none. Stop one trajectory (fleet fire stop ID), or ask a person to run `fleet fire stop --all`"
                .into(),
        ),
        Ask::Stop { scope, target, by, seat, why } => {
            let own = by.is_empty() && !seat.is_empty();
            let by = if own { seat } else if by.is_empty() { "a person at a terminal" } else { by };
            let placed_by = if own && !person { "seat" } else { "person" };
            let rec = fire_stops::place(home, scope, target, by, why, placed_by, None)?;
            let id = text(&rec, "id");
            let until = if fleetd_infra::fire_stops::ends_itself(&rec) { "all its work is over or a person lifts it" } else { "a person lifts it" };
            Ok(format!(
                "stopped: {id} ({scope} {target}). No step is taken under it, in any process, until {until}: \
                 fleet fire lift {id} --by NAME"
            ))
        }
        Ask::Lift { sid, by, why } => {
            let rec = fire_stops::lift(home, sid, by, why, None, Some(person))?;
            Ok(format!("lifted {} by {}", text(&rec, "id"), text(&rec, "lifted_by")))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(words: &[&str]) -> Result<Ask, String> {
        parse(&words.iter().map(|w| (*w).to_owned()).collect::<Vec<_>>())
    }

    #[test]
    fn a_stop_names_one_target_and_a_lift_names_its_stop_and_its_person() {
        let s = |v: &str| v.to_owned();
        assert_eq!(read(&["stop", "t1", "--why=x"]), Ok(Ask::Stop { scope: "one", target: s("t1"), by: s(""), seat: s(""), why: s("x") }));
        assert_eq!(read(&["stop", "--tree", "t1", "--by", "pat"]), Ok(Ask::Stop { scope: "tree", target: s("t1"), by: s("pat"), seat: s(""), why: s("") }));
        assert_eq!(read(&["stop", "--all"]), Ok(Ask::Stop { scope: "all", target: s(""), by: s(""), seat: s(""), why: s("") }));
        assert_eq!(read(&["lift", "s1", "--by", "pat"]), Ok(Ask::Lift { sid: s("s1"), by: s("pat"), why: s("") }));
        for refused in [
            &["stop"][..],
            &["stop", "t1", "--all"],
            &["stop", "t1", "t2"],
            &["stop", "--tree"],
            &["stop", "--tree", ""],
            &["stop", "--bogus"],
            &["lift"],
            &["lift", "s1"],
            &["lift", "s1", "--by", " "],
            &["lift", "s1", "--by", "pat", "--by", "sam"],
            &["lift", "s1", "--all", "--by", "pat"],
            &["start", "x"],
            &[],
        ] {
            assert!(read(refused).is_err(), "{refused:?} was taken: {:?}", read(refused));
        }
    }
}
