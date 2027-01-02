
use crate::capacity::{Cap, Door, Inputs, Limit, Raised};
use crate::settings::{self, Settings};
use crate::words::{self, State};
use crate::Verb;
use fleetd_infra::duty::{Call, CliAnswer};
use fleetd_store::settings::scoped::{BY_FAMILY, SCOPED_CAP};
use fleetd_store::SettingsDuty;
use serde_json::{json, Map, Value};

pub const USAGE: &str = "capacity [board [--seat NAME | --mine] [--project P] [--all] [--json] | rules [--json] | \
probe [--dry] [--json] | lanes [--json] | standby [--json] [BATCH ROOT]... | set <seat-or-family> (<n>|default) --because TEXT [--until YYYY-MM-DD] \
[--premise <store-id>] | stated [--json] | stated add ... | stated paste ...]";
const SET_USAGE: &str =
    "capacity set <seat-or-family> (<n>|default) --because TEXT [--until YYYY-MM-DD] [--premise <store-id>] [--ceiling] [--burst]";
pub const STATED_USAGE: &str = "capacity stated [--json] | stated add --family F --account A --window \
5h|daily|weekly|monthly --used PCT [--resets-at ISO | --resets-in \"16d 8h\"] [--seat S ...] [--source \
owner|owner-paste|programmatic] [--read-at ISO] [--note T] | stated paste --family F --account A [--seat S ...] \
[--read-at ISO] [--note T] [--text T] < console text";
pub(crate) const WIDTH_RULE: &str = "the owner's rule, verbatim: \"i think as longas you see no 429s on your seat, you cna keep bumping \
up\" — read YOUR seat's own line, never the key's AGGREGATE line over every seat and project";
const AUTOROUTE: &str = "fleet capacity autoroute is consolidated into run-next: `fleet plan` prints \
what to run next with the room each seat has, and the resident's hourly tick sends the project lead its top picks. \
Autoroute timers are retired; run-next names work and never claims a row for a seat";
const TOKENS: &str = "fleet capacity tokens is retired (12-22): its record (.state/tokencost-usage.json) was written only by \
prior's hand-run token-cost study (staging/tokencost.py, last run 2026-11-12), so it read UNKNOWN from 11-14 on. Read the \
ledger's live folds instead: the board's opencode-go usage and api-credit lines (`fleet capacity board`), and `fleet q cost` \
for what tokens cost";
const SHARE_LEVERS: &str = "the family share binds, so raising this word changes nothing; the levers are that budget's N or its split weights (subagent_cap.family_lanes, a settings.set holder's write)";
const UNCHANGED_TAIL: &str = "nothing was written and nobody was told";
const BURST_KEY: &str = "pace.main_burst";

fn ceiling_levers(inputs: &Inputs, door: &Door, asked: i64) -> Option<String> {
    let held = door.evidence["ceiling_word"].as_str()?;
    let word = held.strip_prefix("ceiling ")?;
    let name = word.split_once('=')?.0;
    let standing = inputs.ceilings.get(name);
    // The end the standing ceiling carries, so the moved word ends with it; today's day when it carries none.
    let today = inputs.clock.today();
    let end = standing
        .and_then(|w| w.valid_until.as_deref())
        .unwrap_or(today.as_str());
    let holds = match door.cap {
        Limit::Lanes(n) => format!("cap {n}"),
        Limit::Uncapped => "uncapped".to_owned(),
        Limit::Unknown => "cap UNKNOWN".to_owned(),
    };
    Some(format!(
        "  holds at {holds}: {held}; move it with fleet settings set {} --drop '{word}' --add '{name}={asked}:valid_until={end}' --because TEXT",
        crate::capacity::CEILING_KEY,
    ))
}

/// A hand-set hard ceiling (`subagent_cap.ceiling` written by a person, not by the capacity probe: no
/// `premise=capacity-rule-*`) over `seat` that stands under the count just asked, said as the word that holds it.
fn hand_ceiling_under(inputs: &Inputs, name: &str, asked: i64) -> Option<String> {
    let asked = (asked >= 0).then_some(asked)?;
    let held = inputs
        .ceilings
        .get(name)
        .filter(|w| w.premise.as_deref().is_none_or(|p| !p.starts_with("capacity-rule-")))
        .filter(|w| w.state != State::Expired)
        .filter(|w| w.cap.is_some_and(|cap| cap < asked))?;
    let today = inputs.clock.today();
    let end = held.valid_until.as_deref().unwrap_or(today.as_str());
    Some(format!(
        "  the hand-set ceiling {}={} holds this seat under the count asked (cap {}); it goes with fleet capacity set {name} --ceiling {asked} --because TEXT, or ends by itself at {end}",
        crate::capacity::CEILING_KEY, held.word, held.cap?
    ))
}

pub fn serve(call: &Verb, args: &[String]) -> CliAnswer {
    serve_in(call, args, None)
}

/// Only a direct front call carries the original proved caller to the scoped settings writer.
pub(crate) fn serve_in(call: &Verb, args: &[String], store: Option<(&SettingsDuty, &Call)>) -> CliAnswer {
    let (verb, rest) = match args.split_first() {
        Some((v, rest)) => (v.as_str(), rest),
        None => ("board", args),
    };
    let json_out = rest.iter().any(|a| a == "--json");
    match verb {
        "-h" | "--help" | "help" => CliAnswer::out(0, vec![format!("usage: fleet {USAGE}"), WIDTH_RULE.into()]),
        "autoroute" => refuse(2, "retired", AUTOROUTE.into(), json_out),
        "tokens" => refuse(2, "retired", TOKENS.into(), json_out),
        "set" => set_in(call, rest, store),
        "rules" => rules(call, rest),
        "probe" => crate::probe::serve(call, rest),
        "board" => crate::board::serve(call, rest),
        "lanes" => crate::lanes::serve(call, rest),
        "standby" => crate::standby::serve(call, rest),
        "stated" => crate::stated::serve(call, rest),
        v => refuse(2, "unknown_subverb", format!("fleet capacity {v:?}: unknown subverb ({USAGE})"), json_out),
    }
}

/// A refusal: stderr text normally, or one JSON object on stdout when `--json` was asked.
pub(crate) fn refuse(rc: i32, error: &str, detail: String, json_out: bool) -> CliAnswer {
    if !json_out {
        return CliAnswer::refuse(rc, detail);
    }
    let doc = json!({"ok": false, "error": error, "detail": detail});
    CliAnswer::out(rc, vec![String::from_utf8_lossy(&fleetd_infra::json::encode(&doc).unwrap_or_default()).into()])
}

fn write_burst(call: &Verb, s: &Settings, name: &str, word: &str, reason: &str) -> Result<(), String> {
    let standing = s.words(BURST_KEY);
    let mut new: Vec<String> = standing
        .iter()
        .filter(|w| w.split_once('=').map(|(h, _)| h.trim()) != Some(name))
        .cloned()
        .collect();
    new.push(word.to_owned());
    if new == standing {
        return Ok(());
    }
    settings::write_words(call.state_root, BURST_KEY, &standing, &new, call.caller.who(), reason).map(|()| ())
}

fn pace_warning(call: &Verb, name: &str, lanes: Option<i64>, until: Option<&str>, burst_stands: bool) -> Option<String> {
    if burst_stands {
        return None;
    }
    let modes = crate::reading::modes_at(call.state_root, call.now).ok()?;
    let settings = settings::Settings::load(call.state_root).ok()?;
    for mode in modes.values() {
        for mp in &mode.paces {
            if !mp.seats.iter().any(|seat| seat == name) {
                continue;
            }
            if crate::modes::main_burst(name, &settings, call.now).is_some() {
                continue;
            }
            match mp.verdict(name, &settings, call.now, lanes) {
                crate::modes::Verdict::Trim { .. } | crate::modes::Verdict::Rest { .. } => {
                    return Some(match until {
                        Some(day) => format!("the pace keeper may still stop it before {day}; --burst holds it off"),
                        None => "the pace keeper may still stop it; --burst holds it off".to_owned(),
                    });
                }
                _ => {}
            }
        }
    }
    None
}

pub(crate) fn guard(
    verb: &str,
    rest: &[String],
    flags: &[&str],
    valued: &[&str],
) -> Result<Map<String, Value>, CliAnswer> {
    let json_out = flags.contains(&"--json") && rest.iter().any(|a| a == "--json");
    let mut out = Map::new();
    let mut it = rest.iter();
    while let Some(a) = it.next() {
        if flags.contains(&a.as_str()) {
            out.insert(a.clone(), Value::Bool(true));
        } else if valued.contains(&a.as_str()) {
            match it.next() {
                Some(v) if !v.starts_with('-') => { out.insert(a.clone(), Value::from(v.as_str())); }
                _ => return Err(refuse(2, "missing_value", format!("fleet capacity {verb}: {a} wants a value"), json_out)),
            }
        } else {
            return Err(refuse(2, "unknown_option", format!("fleet capacity {verb}: unknown option {a}"), json_out));
        }
    }
    Ok(out)
}

fn rules(call: &Verb, rest: &[String]) -> CliAnswer {
    let flags = match guard("rules", rest, &["--json"], &[]) {
        Ok(f) => f,
        Err(refused) => return refused,
    };
    let inputs = Inputs::load(call.state_root, call.now);
    let s = match &inputs.settings {
        Ok(s) => s,
        Err(why) => return refuse(1, "settings_unread", format!("fleet capacity rules: UNKNOWN: {why}"), flags.contains_key("--json")),
    };
    let (mut good, mut bad) = (Vec::new(), Vec::new());
    for w in s.words("capacity.rules") {
        match parse_rule(&w) {
            Ok(rule) => good.push(rule),
            Err(why) => bad.push(json!([w, why])),
        }
    }
    let words: Map<String, Value> = inputs
        .words
        .iter()
        .map(|(n, w)| {
            (n.clone(), json!({"word": w.word, "cap": w.cap, "state": w.state.word(), "valid_until": w.valid_until,
                               "premise": w.premise, "why": w.why}))
        })
        .collect();
    if flags.contains_key("--json") {
        let doc = json!({"rules": good, "malformed": bad, "words": words});
        return CliAnswer::out(
            0,
            vec![
                String::from_utf8_lossy(&fleetd_infra::json::encode(&doc).unwrap_or_default())
                    .into(),
            ],
        );
    }
    let plural = if good.len() == 1 { "" } else { "s" };
    let mut out = vec![format!(
        "fleet capacity rules — {} rule{plural}, {} malformed",
        good.len(),
        bad.len()
    )];
    for r in &good {
        let account = r["account"]
            .as_str()
            .map(|a| format!(" account={a}"))
            .unwrap_or_default();
        out.push(format!(
            "  {}: {} on {}{account} {} {} -> {}={} (restore {})",
            r["name"].as_str().unwrap_or_default(),
            r["metric"].as_str().unwrap_or_default(),
            r["source"].as_str().unwrap_or_default(),
            op_sign(r["op"].as_str().unwrap_or_default()),
            r["value"],
            r["target"].as_str().unwrap_or_default(),
            plain(&r["cap"]),
            plain(&r["restore"])
        ));
    }
    for b in &bad {
        out.push(format!(
            "  MALFORMED {:?}: {}",
            b[0].as_str().unwrap_or_default(),
            b[1].as_str().unwrap_or_default()
        ));
    }
    for w in inputs.words.values() {
        let owned = match &w.premise {
            Some(p) if p.starts_with("capacity-rule-") => "probe-owned".to_owned(),
            p => format!("premise {}", p.as_deref().unwrap_or("none")),
        };
        let cap = w.cap.map_or("None".into(), |c| c.to_string());
        out.push(format!(
            "  word {} (cap {cap}, {}, {owned})",
            w.word,
            w.state.word()
        ));
    }
    CliAnswer::out(0, out)
}

pub(crate) fn plain(v: &Value) -> String {
    v.as_str().map_or_else(|| v.to_string(), str::to_owned)
}

pub(crate) fn op_sign(op: &str) -> &'static str {
    match op {
        "lt" => "<",
        "lte" => "<=",
        "gt" => ">",
        "gte" => ">=",
        _ => "=",
    }
}

const METRICS: [(&str, &[&str]); 4] = [
    (
        "codex-pool",
        &["bonus_credits", "longest_pct", "reset_credits"],
    ),
    ("native", &["longest_pct", "window_5h_pct"]),
    ("proxy", &["refusals"]),
    ("walls", &["hourly_wall"]),
];
/// The cap a rule over proxy or walled seats writes: a place under the seat's width (probe.rs, probe/walled.rs).
pub(crate) const STEP: &str = "step";

pub fn parse_rule(word: &str) -> Result<Value, String> {
    const REQUIRED: [&str; 7] = ["name", "target", "source", "metric", "op", "value", "cap"];
    let mut c: Map<String, Value> = Map::new();
    for clause in word.split(':') {
        let Some((k, v)) = clause.split_once('=') else {
            return Err(format!("the clause {clause:?} carries no `=`"));
        };
        if c.contains_key(k) {
            return Err(format!("the clause {clause:?} is not one `key=value`"));
        }
        if !REQUIRED.contains(&k) && k != "account" && k != "restore" {
            return Err(format!(
                "the clause {k:?} is none of {}, account, restore",
                REQUIRED.join(", ")
            ));
        }
        c.insert(k.into(), Value::from(v));
    }
    let get = |k: &str| {
        c.get(k)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    };
    if let Some(k) = REQUIRED.iter().find(|k| !c.contains_key(**k)) {
        return Err(format!("the rule lacks `{k}=`"));
    }
    if !words::is_premise(&get("name")) {
        return Err(format!("the name {:?} is no rule id ([a-z0-9-]; it rides the word's premise, which takes nothing else)", get("name")));
    }
    if !words::is_name(&get("target")) {
        return Err(format!(
            "the target {:?} is no seat/family name",
            get("target")
        ));
    }
    let Some((_, metrics)) = METRICS.iter().find(|(s, _)| *s == get("source")) else {
        return Err(format!(
            "the source {:?} is none of codex-pool, native, proxy, walls",
            get("source")
        ));
    };
    if !metrics.contains(&get("metric").as_str()) {
        return Err(format!(
            "the metric {:?} is none of {}'s {}",
            get("metric"),
            get("source"),
            metrics.join(", ")
        ));
    }
    if !["lt", "lte", "gt", "gte", "eq"].contains(&get("op").as_str()) {
        return Err(format!(
            "the op {:?} is none of eq, gt, gte, lt, lte",
            get("op")
        ));
    }
    let value: f64 = get("value")
        .parse()
        .map_err(|_| format!("the value {:?} is no number", get("value")))?;
    let count = |raw: &str| -> Option<Value> {
        if raw == "default" {
            return Some(Value::from("default"));
        }
        raw.parse::<i64>()
            .ok()
            .filter(|n| *n >= -1 && n.to_string() == raw)
            .map(Value::from)
    };
    // `step` reads a width only a source's own group target names; any other rule takes a count.
    let groups = [("proxy", crate::probe::PROXY_SEATS), ("walls", crate::probe::WALLED_SEATS)];
    for (source, target) in groups {
        if (get("target") == target) != (get("source") == source) {
            return Err(format!("the target {target} reads the source {source}, and the source {source} reads only the target {target}"));
        }
    }
    let stepped = groups.iter().any(|(_, target)| get("target") == *target);
    let cap = if stepped {
        (get("cap") == STEP).then(|| Value::from(STEP)).ok_or_else(|| format!("the cap {:?} over {} is not '{STEP}'", get("cap"), get("target")))?
    } else {
        count(&get("cap")).ok_or_else(|| {
            format!(
                "the cap {:?} is no whole number >= -1 nor 'default'",
                get("cap")
            )
        })?
    };
    let restore = match c.get("restore") {
        None => Value::from("default"),
        Some(_) => count(&get("restore")).ok_or_else(|| {
            format!(
                "the restore {:?} is no whole number >= -1 nor 'default'",
                get("restore")
            )
        })?,
    };
    Ok(
        json!({"word": word, "name": get("name"), "target": get("target"), "source": get("source"),
              "metric": get("metric"), "op": get("op"), "value": value, "cap": cap,
              "account": c.get("account").and_then(Value::as_str).filter(|a| !a.is_empty()), "restore": restore}),
    )
}

/// `capacity set`: write or remove one cap word, then say what the spawn door now enforces, from the spawn door's own
/// reading ([`Inputs::spawn_door`]); the seat filter above it still asks [`Inputs::resolve`], which names the seats a
/// word sets by its source's text, not the width a start is held to.
pub(crate) fn set(call: &Verb, rest: &[String]) -> CliAnswer {
    set_in(call, rest, None)
}

fn set_in(call: &Verb, rest: &[String], store: Option<(&SettingsDuty, &Call)>) -> CliAnswer {
    let bad = |why: String| CliAnswer::refuse(2, format!("fleet capacity set: {why}"));
    let (mut operands, mut flags) = (Vec::new(), Map::new());
    let mut it = rest.iter();
    while let Some(a) = it.next() {
        if a == "--ceiling" || a == "--burst" {
            if flags.contains_key(a) {
                return bad(format!("duplicate {a}"));
            }
            flags.insert(a.clone(), Value::from(true));
        } else if ["--because", "--until", "--premise"].contains(&a.as_str()) {
            if flags.contains_key(a) {
                return bad(format!("duplicate {a}"));
            }
            match it.next() {
                Some(v) if !v.starts_with('-') => flags.insert(a.clone(), Value::from(v.as_str())),
                _ => return bad(format!("{a} wants a value")),
            };
        } else if (a.starts_with('-') && a.parse::<i64>().is_err()) || operands.len() >= 2 {
            return bad(format!("unknown arg {a:?} ({SET_USAGE})"));
        } else {
            operands.push(a.as_str());
        }
    }
    let [name, value] = operands[..] else {
        return bad(format!(
            "name <seat-or-family> and (<n>|default) ({SET_USAGE})"
        ));
    };
    if !words::is_name(name) {
        return bad(format!("{name:?} is no seat/family name (a word's name is [A-Za-z0-9._-]; = and : are the grammar's own)"));
    }
    let mut n: Option<i64> = match value {
        "default" => None,
        v => match v.parse::<i64>() {
            Ok(n) if n >= -1 && n.to_string() == v => Some(n),
            _ => {
                return bad(format!(
                    "{v:?} is no cap: a whole number >= -1 (-1 uncaps), or 'default' ({SET_USAGE})"
                ))
            }
        },
    };
    let text = |k: &str| flags.get(k).and_then(Value::as_str).map(str::to_owned);
    let (mut until, premise, because) = (text("--until"), text("--premise"), text("--because"));
    if because.as_deref().is_none_or(|b| b.trim().is_empty()) {
        return CliAnswer::refuse(2, "fleet capacity set: say why with --because".into());
    }
    if n.is_none() && (until.is_some() || premise.is_some()) {
        return CliAnswer::refuse(
            2,
            "fleet capacity set: REFUSED; nothing written: expiry and premise are only for a count"
                .into(),
        );
    }
    let burst = flags.contains_key("--burst");
    let ceiling = flags.contains_key("--ceiling");
    if burst {
        if until.is_none() {
            return bad("--burst wants --until YYYY-MM-DD: fleet capacity set SEAT N --until DATE --burst --because TEXT".into());
        }
        if ceiling {
            return bad("--burst cannot ride --ceiling: the burst holds the pace off a seat's width, never a ceiling".into());
        }
        if value == "default" {
            return bad("--burst wants a count: 'default' removes the width, and a removed width has no end to hold off the pace".into());
        }
        if !call.caller.holds("settings.set") {
            return CliAnswer::refuse(2, format!(
                "fleet capacity set: REFUSED; nothing written: --burst writes {BURST_KEY}, which needs the settings.set grant: {} holds none, and a seat's own word never gives itself a burst",
                call.caller.who()
            ));
        }
    }
    let inputs = Inputs::load(call.state_root, call.now);
    // A burst writes a seat's count, never a family's: the pace keys on seats (modes.rs `main_burst`).
    if burst && inputs.register.as_ref().ok().is_some_and(|r| !r.contains_key(name)) {
        return bad(format!("{name:?} is no seat: the register holds no record for it, and a family has no burst"));
    }
    let s = match &inputs.settings {
        Ok(s) => s.clone(),
        Err(why) => {
            return CliAnswer::refuse(
                1,
                format!(
                "fleet capacity set: REFUSED; nothing written: the settings did not read ({why})"
            ),
            )
        }
    };
    let caller = &call.caller;
    // A ceiling bounds a seat whatever its own word says, so neither a seat's right to its own word nor a scoped grant
    // writes, raises or drops one: each covers one word of subagent_cap.by_family.
    if ceiling && !caller.holds("settings.set") {
        return CliAnswer::refuse(2, format!(
            "fleet capacity set: REFUSED; nothing written: --ceiling writes {}, which needs the settings.set grant: {} holds none, and \
a seat's own word and a scoped grant ({SCOPED_CAP}) each cover one word in {BY_FAMILY}", crate::capacity::CEILING_KEY, caller.who()
        ));
    }
    let mut clamped = None;
    let own = caller.seat.as_deref().is_some_and(|seat| seat.eq_ignore_ascii_case(name));
    let scoped = if caller.holds("settings.set") || own {
        None
    } else if let Some(bound) = store.filter(|_| caller.holds(SCOPED_CAP)) {
        Some(bound)
    } else {
        return CliAnswer::refuse(1, format!(
            "fleet capacity set: REFUSED; nothing written: {} holds no settings.set grant and {name} is not its own seat",
            caller.who()
        ));
    };
    if !caller.holds("settings.set") && own {
        match own_word(&inputs, name, n, &mut until, call) {
            Ok(c) => {
                if let (Some(asked), Some((budget, _))) = (n, &c) {
                    if asked > *budget as i64 {
                        n = Some(*budget as i64);
                    }
                }
                clamped =
                    c.filter(|(budget, _)| value.parse::<i64>().is_ok_and(|v| v > *budget as i64));
            }
            Err(refused) => return refused,
        }
    }
    let word = if let Some(n) = n {
        let mut word = format!("{name}={n}");
        if let Some(day) = &until {
            let end = if ceiling { words::ceiling_end(day, &inputs.clock) } else { inputs.clock.day_end(day) };
            if end.is_none() {
                return CliAnswer::refuse(2, format!("fleet capacity set: REFUSED; nothing written: --until {day:?} is no YYYY-MM-DD calendar day"));
            }
            word.push_str(&format!(":valid_until={day}"));
        }
        if let Some(p) = &premise {
            if !words::is_premise(p) {
                return CliAnswer::refuse(2, format!("fleet capacity set: REFUSED; nothing written: --premise {p:?} is no canonical store id"));
            }
            word.push_str(&format!(":premise={p}"));
        }
        Some(word)
    } else {
        None
    };
    let reason = because.as_deref().unwrap_or_default();
    let key = if ceiling { crate::capacity::CEILING_KEY } else { BY_FAMILY };
    let burst_word = if burst {
        let day = until.as_deref().unwrap_or_default();
        let Some(end) = inputs.clock.day_end(day) else {
            return CliAnswer::refuse(2, format!("fleet capacity set: REFUSED; nothing written: --until {day:?} is no YYYY-MM-DD calendar day"));
        };
        let why: String = reason.chars().map(|c| if c.is_whitespace() || c == ':' { '_' } else { c }).collect();
        Some(format!("{name}=burst:until={}:because={why}", crate::clock::instant(end)))
    } else {
        None
    };
    let written = if let Some((duty, original)) = scoped {
        // Even a repeat must pass the store's scope and key checks before reporting success.
        duty.set_scoped_cap(original, name, word, reason, &s.get(key))
    } else {
        let standing = s.words(key);
        let mut new: Vec<String> = standing
            .iter()
            .filter(|w| w.contains('=') && w.split_once('=').map(|(h, _)| h) != Some(name))
            .cloned()
            .collect();
        new.extend(word);
        if new == standing {
            Ok(false)
        } else {
            settings::write_words(call.state_root, key, &standing, &new, caller.who(), reason)
                .map(|()| true)
        }
    };
    let repeat = match written {
        Ok(false) => true,
        Err(why) => return CliAnswer::refuse(1, format!("fleet capacity set: REFUSED; nothing written: {why}")),
        Ok(true) => false,
    };
    let burst_said = match burst_word.as_deref().map(|word| (word, write_burst(call, &s, name, word, reason))) {
        None => None,
        Some((word, Ok(()))) => Some(format!("  the pace keeper's word {word} written ({BURST_KEY}): the pace stands off until it ends")),
        Some((_, Err(why))) => return CliAnswer::refuse(1, format!("fleet capacity set: cap written, burst NOT written: {why}")),
    };
    if repeat {
        let mut out = repeat_lines(name, n, &inputs);
        out.extend(burst_said);
        out.extend(pace_warning(call, name, n, until.as_deref(), burst));
        return CliAnswer::out(0, out);
    }
    let mut out = vec![format!(
        "fleet capacity set: {name} -> {}",
        match n {
            None => "the default precedence (its word removed)".to_owned(),
            Some(n) => cap_word_said(&inputs, n),
        }
    )];
    out.extend(burst_said);
    let standing_now = if ceiling { &inputs.ceilings } else { &inputs.words };
    if let Some(old) = standing_now.get(name).filter(|w| w.state == State::Active) {
        let mut said = vec![format!("{}={}", old.name, old.cap.unwrap_or_default())];
        said.extend(old.premise.as_ref().map(|p| format!("reason: {p}")));
        said.extend(old.valid_until.as_ref().map(|d| format!("until {d}")));
        out.push(format!("  replacing {}", said.join("; ")));
    }
    if let Some((budget, source)) = clamped {
        out.push(format!(
            "  clamped: asked {value}, the family's budget is {budget} ({source})"
        ));
    }
    if !ceiling {
        if let Some(line) = hand_ceiling_under(&inputs, name, n.unwrap_or(-2)) {
            out.push(line);
        }
    }
    // What the door enforces now, read back through the one resolver: for a seat, that seat; for a family, provider or
    // pool word, every seat whose cap it now sets.
    let after = Inputs::load(call.state_root, call.now);
    let named: Vec<String> = match after.register.as_ref().ok().and_then(|r| r.get(name)) {
        Some(_) => vec![name.to_owned()],
        None => after
            .seats(false)
            .iter()
            .map(|s| s.name.clone())
            .filter(|seat| after.resolve(seat).source.contains(&format!(" {name}=")))
            .collect(),
    };
    for seat in named {
        let door = after.spawn_door(&seat);
        if let (Some(word), Ok(d)) = (n, &door) {
            if seat == name {
                if let Limit::Lanes(cap) = d.cap {
                    if word < 0 || cap < word as u64 {
                        out.push(format!("  word {name}={word}, standing but CLAMPED to {cap} at the spawn door, word valid"));
                    }
                }
            }
        }
        out.push(enforced_line(&seat, &spawn_cap(&door)));
        if let Some(words) = door.as_ref().ok().and_then(|d| d.evidence["qualification"]["words"].as_array()).filter(|w| !w.is_empty()) {
            let words: Vec<&str> = words.iter().filter_map(Value::as_str).collect();
            out.push(format!("    its width words: {}", words.join("; ")));
        }
        if let Ok(door) = &door {
            if let Some(sh) = after.cap_share(&seat, door).filter(|s| s.binds) {
                let wins = sh.override_by.as_ref().map(|who| format!("; the setting that wins is its override={who}")).unwrap_or_default();
                out.push(format!("  {SHARE_LEVERS}{wins}"));
            }
            if let Some(n) = n {
                if let Some(line) = ceiling_levers(&after, door, n) {
                    out.push(line);
                }
            }
        }
    }
    if let Some(line) = pace_warning(call, name, n, until.as_deref(), burst) {
        out.push(line);
    }
    CliAnswer::out(0, out)
}

/// One count as `capacity set` says it: a plain count is itself, and a negative one (uncapped) is the width the door
/// actually admits at, from its one reader (`Inputs::word_width`), never a bare "uncapped" the door does not honour.
fn cap_word_said(inputs: &Inputs, n: i64) -> String {
    if n >= 0 {
        return format!("cap {n}");
    }
    let s = inputs.settings.as_ref().ok();
    match s.and_then(|s| inputs.word_width(s, n)) {
        Some(w) => format!("cap {w}, uncapped (-1, judged at subagent_cap.declared_uncapped_width)"),
        None => "uncapped (-1), its width unread (subagent_cap.declared_uncapped_width is no count)".to_owned(),
    }
}

/// `capwords.repeat_said` / `cli_capacity_door.rs::repeat_lines`: a repeat of the standing word answers the plain
/// unchanged line only when the spawn door enforces that count; else names what the door enforces and the winning override.
fn repeat_lines(name: &str, n: Option<i64>, inputs: &Inputs) -> Vec<String> {
    let Some(asked) = n else {
        return vec![format!("fleet capacity set {name}: already at the default precedence: {UNCHANGED_TAIL}")];
    };
    let door = match inputs.spawn_door(name) {
        Ok(d) => d,
        Err(r) if r.kind == "FamilyUnknown" => {
            return vec![format!("fleet capacity set {name}: already cap {asked} as asked: {UNCHANGED_TAIL}")]
        }
        Err(r) => {
            return vec![
                format!("fleet capacity set {name}: already cap {asked} as asked: {UNCHANGED_TAIL}"),
                format!("  the spawn door enforces: {name} UNKNOWN (its cap did not read: {})", r.kind),
            ]
        }
    };
    if asked >= 0 && door.cap == Limit::Lanes(asked as u64) {
        return vec![format!("fleet capacity set {name}: already cap {asked} as asked: {UNCHANGED_TAIL}")];
    }
    // An uncapped word stands for a width, and a repeat of it is unchanged when the door admits at that width.
    if asked < 0 {
        let width = inputs.settings.as_ref().ok().and_then(|s| inputs.word_width(s, asked));
        let at = match (width, &door.cap) {
            (Some(w), Limit::Lanes(c)) if w == *c => Some(w),
            _ => None,
        };
        if let Some(w) = at {
            return vec![format!(
                "fleet capacity set {name}: already uncapped (-1), judged at cap {w} at the door: {UNCHANGED_TAIL}"
            )];
        }
    }
    let shown = door.cap().said();
    let word = if asked < 0 { "uncapped".to_owned() } else { format!("cap {asked}") };
    let asked_s = if asked < 0 { "uncapped".to_owned() } else { asked.to_string() };
    let mut out = vec![
        format!("fleet capacity set {name}: the word already stands at {word}, but the spawn door enforces {shown}, not {asked_s}: nothing was written"),
        enforced_line(name, &door.cap()),
    ];
    if let Some(sh) = inputs.cap_share(name, &door).filter(|s| s.binds) {
        let wins = sh.override_by.as_ref().map(|who| format!("; the setting that wins is its override={who}")).unwrap_or_default();
        out.push(format!("  {SHARE_LEVERS}{wins}"));
    }
    if let Some(line) = ceiling_levers(inputs, &door, asked) {
        out.push(line);
    }
    if let Some(line) = hand_ceiling_under(inputs, name, asked) {
        out.push(line);
    }
    out
}

/// The width a start is really held to, from the spawn door's own reading ([`Inputs::spawn_door`]): the published measured ceiling (seat-facts.json `lanes_ceiling`) bounds it, and the cap's source says the ceiling and where it comes from.
fn spawn_cap(read: &Result<Door, Raised>) -> Cap {
    match read {
        Ok(door) => door.cap(),
        Err(raised) => Cap { limit: Limit::Unknown, source: raised.text.clone() },
    }
}

/// The line `set` ends with: what the spawn door enforces for `seat` now.
pub fn enforced_line(seat: &str, cap: &Cap) -> String {
    format!(
        "  the spawn door enforces: {seat} {} [{}]",
        cap.said(),
        cap.source
    )
}

fn own_word(
    inputs: &Inputs,
    seat: &str,
    n: Option<i64>,
    until: &mut Option<String>,
    call: &Verb,
) -> Result<Option<(u64, String)>, CliAnswer> {
    let refuse = |why: String| {
        Err(CliAnswer::refuse(
            1,
            format!("fleet capacity set: REFUSED; nothing written: {why}"),
        ))
    };
    let Some(asked) = n else {
        return Ok(None);
    };
    if asked < 0 {
        return refuse(
            "-1 uncaps, past any family budget; that is a settings.set holder's write".into(),
        );
    }
    let tomorrow = crate::clock::utc_date_after(call.now, 1);
    match until.as_deref() {
        // Validate YYYY-MM-DD before comparing against tomorrow so non-dates (even 10 bytes like "not-a-date") refuse as no calendar day.
        Some(day) if inputs.clock.day_end(day).is_none() => {
            return Err(CliAnswer::refuse(
                2,
                format!("fleet capacity set: REFUSED; nothing written: --until {day:?} is no YYYY-MM-DD calendar day"),
            ))
        }
        Some(day) if day > tomorrow.as_str() => {
            return refuse(format!(
                "a seat's own word stands at most until {tomorrow} (tomorrow, UTC); {day} is later"
            ))
        }
        Some(_) => {}
        None => *until = Some(tomorrow),
    }
    let own = inputs.register.as_ref().ok().and_then(|r| r.get(seat));
    let family = own.and_then(|s| s.family.clone().ok());
    let project = own.and_then(|s| s.project.clone());
    let (n_budget, source) = match (&inputs.settings, family.as_deref()) {
        (Ok(s), Some(f)) => {
            let modes = crate::reading::modes_at(call.state_root, call.now).unwrap_or_default();
            let in_budget = |b: &words::Budget| inputs.members(b).iter().any(|(n, _)| n == seat);
            crate::modes::family_budget(f, project.as_deref(), Some(seat), in_budget, &inputs.budgets, &modes, s)
        }
        (Err(why), _) => (None, format!("the settings did not read ({why})")),
        (Ok(_), None) => (None, "the seat's family did not read".to_owned()),
    };
    let Some(n_budget) = n_budget.and_then(|n| u64::try_from(n).ok()) else {
        return refuse(format!(
            "{seat}'s family budget is UNKNOWN ({source}), so a seat's own raise has no ceiling to stay under; ask a holder of settings.set"
        ));
    };
    let mut ceiling = (n_budget, source);
    let budget_of = inputs.share(seat).map(|sh| sh.family.clone());
    for name in [family.as_deref(), budget_of.as_deref()]
        .into_iter()
        .flatten()
        .filter(|n| *n != seat && *n != "pool")
    {
        if let Some(c) = inputs
            .words
            .get(name)
            .and_then(|w| w.standing())
            .filter(|c| *c >= 0 && (*c as u64) < ceiling.0)
        {
            ceiling = (c as u64, format!("family word {name}={c} over {}", ceiling.1));
        }
    }
    Ok(Some(ceiling))
}
