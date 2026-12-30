
use super::*;
use fleetd_infra::argv::{self, Arity, Error as ArgvError, FlagSpec, Grammar, NextValue, Positionals, Repeat, Terminator, UnknownOption, ValueForm};
use fleetd_infra::time::{Deadline, UtcTimestamp};
use fleetd_seats::seatwords::UNKNOWN_WORD;
use serde_json::Map;

const ROSTER_USAGE: &str = "fleet burn roster [--json] [--offer [--apply]]";
const CERTIFY_USAGE: &str = "fleet burn certify <seat> --until <iso|duration> [evidence...] | fleet burn certify <seat> --revoke [note...]";
const CERTIFICATION_CEILING_S: f64 = 86400.0;
const CERT_STORE_NAME: &str = "burn-certifications.json";
const CERT_STORE_VERSION: i64 = 1;

const fn sw(name: &'static str) -> FlagSpec<'static> { FlagSpec { name, aliases: &[], arity: Arity::Switch, repeat: Repeat::Last } }

fn fmt_iso_hm(epoch: Option<f64>) -> String {
    epoch.and_then(|at| UtcTimestamp::from_unix_parts(at.floor() as i64, 0))
        .map_or_else(|| "?".to_string(), |u| format!("{}Z", &u.format_utc_seconds()[..16]))
}

/// `chatread/cursor.py _sid8(session)`: `pk.slug(session)[:8]`.
fn session_key(session: Option<&str>) -> Option<String> {
    let s = session.filter(|v| !v.is_empty())?;
    Some(fleetd_infra::text::pk_slug(s, 60).chars().take(8).collect())
}

/// Delegate the duration-or-instant grammar (`Ns`, `Nm`, `Nh`, `Nd`, a bare `YYYY-MM-DD` day in `zone`,
/// or ISO-8601 UTC instant, plus future-only and epoch overflow checks) to the single parser
/// `fleetd_seats::lifecycle::parse_until`, then enforce certification's 24h ceiling on top.
pub(super) fn parse_until_instant(until: &str, now: f64, zone: &fleetd_infra::time::Zone) -> Result<f64, String> {
    let stamp = match fleetd_seats::lifecycle::parse_until(until, now, zone) {
        (Some(t), None) => t,
        (_, Some(why)) => return Err(why),
        (None, None) => return Err(format!("--until {} could not be parsed", py_repr(until))),
    };
    if stamp - now > CERTIFICATION_CEILING_S {
        return Err(format!(
            "--until {} ends {:.1}h from now, past the {}h ceiling on one certification: renew it instead of holding it long",
            py_repr(until),
            (stamp - now) / 3600.0,
            (CERTIFICATION_CEILING_S as i64) / 3600
        ));
    }
    Ok(stamp)
}

/// A missing identity is not a family shared by every unlabelled seat.
fn registered_family(seat: &crate::capacity::Seat) -> Option<&str> {
    fleetd_seats::seatwords::registered_family(&seat.name, seat.record.as_ref()?.as_object()?)
}

fn kind_of(record: Option<&Py>) -> &'static str {
    if record.and_then(|r| py_str(r.get("harness"))).as_deref() == Some("claude-native") {
        "native"
    } else {
        "longtail"
    }
}

fn read_certifications(state_root: &Path) -> (Py, Option<String>) {
    let path = state_root.join(CERT_STORE_NAME);
    let empty = || py_dict(vec![("v", py_int(CERT_STORE_VERSION)), ("seats", Py::Object(Vec::new()))]);
    let text = match read_text(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return (empty(), None),
        Err(_) => return (empty(), Some(format!("{} unreadable (OSError)", path.display()))),
    };
    let doc = match py_loads(&text) {
        Ok(d) => d,
        Err(_) => return (empty(), Some(format!("{} unreadable (JSONDecodeError)", path.display()))),
    };
    if !matches!(doc, Py::Object(_)) || !matches!(doc.get("seats"), Some(Py::Object(_))) {
        return (empty(), Some(format!("{} is not a table of seats", path.display())));
    }
    (doc, None)
}

fn write_certification(state_root: &Path, seat: &str, wait: std::time::Duration, build: impl FnOnce(Option<&Py>) -> Py) -> Result<(), String> {
    let path = state_root.join(CERT_STORE_NAME);
    fleetd_infra::fs::create_private_dirs(state_root).map_err(|e| e.to_string())?;
    let lock_path = state_root.join(format!("{CERT_STORE_NAME}.lock"));
    let deadline = Deadline::after(wait.min(std::time::Duration::from_secs(3600)))
        .map_or_else(std::time::Instant::now, Deadline::instant);
    let _lock = fleetd_infra::fs::LockGuard::exclusive_until(&lock_path, deadline, std::time::Duration::from_millis(20))
        .map_err(|e| format!("{}: {e}", lock_path.display()))?;
    // Only an absent store may start empty; preserve an unreadable store.
    let (mut doc, read_error) = read_certifications(state_root);
    if let Some(why) = read_error {
        return Err(why);
    }
    let prior = doc.get("seats").and_then(|s| s.get(seat)).cloned();
    let next_rec = build(prior.as_ref());
    let mut seats_pairs = match doc.get("seats") {
        Some(Py::Object(p)) => p.clone(),
        _ => Vec::new(),
    };
    set_field(&mut seats_pairs, seat, next_rec);
    if let Py::Object(ref mut root_pairs) = doc {
        set_field(root_pairs, "seats", Py::Object(seats_pairs));
        set_field(root_pairs, "v", py_int(CERT_STORE_VERSION));
    }
    let body = format!("{}\n", dumps_sorted(&doc));
    fleetd_infra::fs::replace_atomic(&path, body.as_bytes(), fleetd_infra::fs::ReplaceOptions { mode: 0o600 })
        .map_err(|e| e.to_string())
}

fn certification_view(seat: &str, store: &Py, now: f64, unreadable: Option<&str>) -> Py {
    if let Some(why) = unreadable {
        return py_dict(vec![
            ("state", s("UNKNOWN")),
            ("text", s(&format!("certification UNKNOWN ({why})"))),
        ]);
    }
    let rec = store.get("seats").and_then(|m| m.get(seat));
    let Some(rec @ Py::Object(_)) = rec else {
        return py_dict(vec![
            ("state", s("NOT CERTIFIED")),
            (
                "text",
                s(&format!(
                    "NOT CERTIFIED: never certified; certify it with `fleet burn certify {seat} --until 24h <evidence>`"
                )),
            ),
        ]);
    };
    let by = py_str(rec.get("by")).filter(|v| !v.is_empty()).unwrap_or_else(|| "?".to_string());
    let until = py_num(rec.get("until"));
    let note = rec.get("note").cloned().unwrap_or(Py::Null);
    if let Some(rev_at) = py_num(rec.get("revoked_at")).filter(|v| *v != 0.0) {
        let rev_by = py_str(rec.get("revoked_by")).filter(|v| !v.is_empty()).unwrap_or(by);
        let rev_note = py_str(rec.get("revoke_note"))
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| "no note".to_string());
        return py_dict(vec![
            ("state", s("REVOKED")),
            ("by", s(&rev_by)),
            ("until", until.map(Py::Float).unwrap_or(Py::Null)),
            (
                "text",
                s(&format!("certification REVOKED by {rev_by} at {} ({rev_note})", fmt_iso_hm(Some(rev_at)))),
            ),
        ]);
    }
    if let Some(u) = until {
        if u > now {
            let note_part = py_str(Some(&note))
                .filter(|v| !v.is_empty())
                .map(|n| format!(" ({n})"))
                .unwrap_or_default();
            return py_dict(vec![
                ("state", s("CERTIFIED")),
                ("by", s(&by)),
                ("until", Py::Float(u)),
                ("note", note),
                ("text", s(&format!("CERTIFIED by {by} until {}{note_part}", fmt_iso_hm(Some(u))))),
            ]);
        }
    }
    let until_truthy = until.filter(|&u| u != 0.0);
    py_dict(vec![
        ("state", s("LAPSED")),
        ("by", s(&by)),
        ("until", until.map(Py::Float).unwrap_or(Py::Null)),
        ("note", note),
        (
            "text",
            s(&format!(
                "certification by {by} LAPSED at {}, {} ago: nothing renewed it",
                fmt_iso_hm(until_truthy),
                until_truthy.map(|u| age_m_dh(now - u)).unwrap_or_else(|| "?".to_string())
            )),
        ),
    ])
}

fn read_claims(global: &Path, now: f64) -> Option<BTreeMap<String, String>> {
    let path = fleetd_infra::claimsbook::path(global).ok()?;
    let bytes = match fleetd_infra::filecache::read_bounded(&path, 16 << 20) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Some(BTreeMap::new()),
        Err(_) => return None,
    };
    let book: Map<String, Value> = fleetd_infra::json::decode(&bytes).ok()?;
    let live = book.iter().filter(|(k, row)| k.as_str() != "_fence" && fleetd_infra::claimsbook::live(row, now));
    Some(live.map(|(k, row)| (k.clone(), row.get("holder").and_then(Value::as_str).unwrap_or_default().to_owned())).collect())
}

fn owner_of(row: &Map<String, Value>) -> Option<&str> {
    use fleetd_tasks::record;
    let open = record::status_word(row).is_some_and(|st| record::OPEN_STATUSES.contains(&st));
    let owner = record::owner_of(row);
    (open && !owner.is_empty()).then_some(owner)
}

/// {owner: its open and in-progress row ids} from duty 8's task fold, or None when it is not bound or did not read. Only
/// the owned rows are copied out of the fold.
fn read_owned_tasks(call: &Verb) -> Option<BTreeMap<String, Vec<String>>> {
    let rows = call.sources.tasks.as_ref().and_then(|read| read(&|pick| pick(&|r| owner_of(r).is_some())).ok())?;
    let mut out: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for row in rows.iter().filter_map(Value::as_object) {
        let Some(owner) = owner_of(row) else { continue };
        let id = match row.get("id").unwrap_or(&Value::Null) {
            Value::String(text) => text.clone(),
            other => other.to_string(),
        };
        out.entry(owner.to_owned()).or_default().push(id);
    }
    Some(out)
}

fn wall_of_flag(flag: Option<&Py>) -> Option<(&'static str, String)> {
    let flag = flag?;
    let Py::Object(_) = flag else { return None };
    if py_str(flag.get("colour")).as_deref() != Some("RED") {
        return None;
    }
    let axis = py_str(flag.get("axis")).unwrap_or_default();
    if axis != "money" && axis != "reach" {
        return None;
    }
    let cid = py_str(flag.get("cause_id")).unwrap_or_default();
    let cls = match cid.as_str() {
        "money:vendor-quota-wall"
        | "reach:vendor-quota-wall"
        | "money:window-wall"
        | "money:capped"
        | "reach:turn-quota-wall"
        | "reach:rate-limit" => "quota",
        "money:turn-wall" => "credit",
        "reach:turn-wall" => "auth",
        _ => "reach",
    };
    let cause = py_str(flag.get("cause"))
        .filter(|c| !c.is_empty())
        .or_else(|| (!cid.is_empty()).then_some(cid))
        .unwrap_or_else(|| "a measured wall".to_string());
    Some((cls, format!("{cls}: {cause}")))
}

fn reset_of_wall(cls: &str, flag: Option<&Py>, now: f64) -> (Option<f64>, String) {
    let at = flag.and_then(|f| {
        py_num(f.get("expires_at"))
            .filter(|&v| v != 0.0)
            .or_else(|| py_num(f.get("reach_expires_at")).filter(|&v| v != 0.0))
    });
    if let Some(at) = at {
        if matches!(cls, "quota" | "cooldown" | "credit" | "reach") {
            return (Some(at), format!("resets in {} ({})", age_m_dh(at - now), fmt_iso_hm(Some(at))));
        }
    }
    let reason = match cls {
        "quota" => "the vendor's quota refusal carried no reset instant",
        "cooldown" => "fleet's proxy is cooling a credential the vendor refused, and that refusal carried no reset instant",
        "auth" => "an auth wall lifts only with a working credential, not with time",
        "credit" => "a credit wall lifts only when the balance is topped up",
        "reach" => "the upstream state names no reset",
        "proxy" => "fleet's own proxy refused; the fix is ours, not a reset",
        "model" => "the vendor refused this model for this account; no reset is stated and time does not lift it",
        _ => "nothing records when this lifts",
    };
    (None, format!("unknown, because {reason}"))
}

pub(super) fn serve_certify(call: &Verb, args: &[String], now: f64) -> Read {
    let Some((seat, tail)) = args.split_first().filter(|(s, _)| !s.starts_with('-')) else { return refuse(CERTIFY_USAGE); };
    const GRAMMAR: Grammar<'static> = Grammar {
        flags: &[sw("--revoke"), FlagSpec { name: "--until", aliases: &[], arity: Arity::Value(ValueForm::Next(NextValue::Any)), repeat: Repeat::Reject }],
        positionals: Positionals::Intermixed, unknown: UnknownOption::Keep, terminator: Terminator::None,
    };
    let parsed = match argv::parse(GRAMMAR, tail) {
        Ok(p) => p,
        Err(ArgvError::MissingValue(_)) => return refuse("fleet burn certify: --until needs a duration or an instant"),
        Err(ArgvError::RepeatedOption { option: t, .. } | ArgvError::UnexpectedValue(t)) => {
            return refuse(&format!("fleet burn certify: {} is not a word it takes\n{CERTIFY_USAGE}", py_repr(&tail[t.index])));
        }
        Err(other) => return refuse(&format!("fleet burn certify: {other}\n{CERTIFY_USAGE}")),
    };
    let revoke = parsed.effective("--revoke").next().is_some();
    let until = parsed.effective("--until").next().and_then(|m| m.value.as_ref()).map(|v| v.text.clone());
    if revoke == until.is_some() {
        return refuse(&format!("fleet burn certify: give exactly one of --until <iso|duration> or --revoke\n{CERTIFY_USAGE}"));
    }
    if let Some(junk) = parsed.remaining.iter().find(|t| t.text.starts_with('-')) {
        return refuse(&format!("fleet burn certify: {} is not a word it takes\n{CERTIFY_USAGE}", py_repr(&junk.text)));
    }
    let joined = parsed.remaining.iter().map(|t| t.text.as_str()).collect::<Vec<_>>().join(" ");
    let note: Option<String> = (!joined.trim().is_empty()).then(|| joined.trim().to_string());
    let Some(by) = call.caller.name.as_deref().filter(|s| !s.is_empty()) else {
        return refuse("fleet burn certify: this call carries no seat identity, so it cannot say who certified");
    };
    let (settings, register) = match register_of(call) {
        Ok(pair) => pair,
        Err(why) => return Read::Answer(Answer { lines: Vec::new(), notes: vec![format!("fleet burn certify: UNKNOWN: {why}")], rc: 1 }),
    };
    let target_rec = register.get(seat.as_str()).and_then(|x| x.record.as_ref()).map(Py::from);
    let Some(ref target_doc) = target_rec else {
        return refuse(&format!("fleet burn certify: {seat} is not a seat this fleet's register holds"));
    };
    if kind_of(Some(target_doc)) == "native" {
        return refuse(&format!(
            "fleet burn certify: {seat} is the fleet's own Claude seat, not a longtail seat: a local family's certification comes from its operator through `fleet burn certify-local`, which is still the old release's"
        ));
    }
    let mine = register.get(by).and_then(registered_family);
    let theirs = register.get(seat.as_str()).and_then(registered_family);
    // Two words can name one trainer (`demomb`, `demopb`): the naming canon's own table says which.
    // A keyed setting: its override names the words it changes, the shipped ones stay under it.
    let mut words = fleetd_seats::record::name_families_of(None);
    words.extend(fleetd_seats::record::name_families_of(Some(&settings.get(fleetd_seats::record::NAME_FAMILIES_KEY))));
    let trainer = |family: &str| fleetd_seats::record::trainer_word(family, &words);
    let shared = mine.zip(theirs).filter(|(a, b)| a == b || trainer(a) == trainer(b));
    if by.eq_ignore_ascii_case(seat) || shared.is_some() {
        let read_as = shared.filter(|(a, b)| a != b).map(|(a, b)| format!(" ({a} and {b} both read as {} in seats.name_families)", trainer(a))).unwrap_or_default();
        return refuse(&format!(
            "fleet burn certify: a seat may not certify itself: a certification is another seat's word that {seat} works well, and {by} is in that family{read_as}"
        ));
    }
    // An absent or rejected label proves no independence. Revocation grants no trust.
    if !revoke {
        let mut missing = Vec::new();
        for (role, name, family) in [("caller", by, mine), ("target", seat.as_str(), theirs)] {
            if family.is_none() || register.get(name).is_none_or(|row| row.family.is_err()) {
                missing.push(format!("{role} {name}: family UNKNOWN; ask a seat manager to run `fleet seat set {name} --family WORD`"));
            }
        }
        if !missing.is_empty() {
            return refuse(&format!("fleet burn certify: {}", missing.join("; ")));
        }
    }
    let skey = session_key(None);
    let wait_s = settings
        .spec()
        .number(&fleetd_infra::settings_spec::planner::BURN_CERTIFY_LOCK_WAIT_S);
    let wait = fleetd_infra::time::safe_duration_secs(wait_s);
    let (store, _) = read_certifications(call.state_root);
    let prior = store.get("seats").and_then(|m| m.get(seat));

    if revoke {
        if let Some(p) = prior {
            if py_num(p.get("revoked_at")).is_some_and(|v| v != 0.0)
                && py_str(p.get("revoke_note")) == note
                && py_str(p.get("revoked_by")).as_deref() == Some(by)
            {
                return Read::Answer(Answer {
                    lines: vec![format!("fleet burn certify {seat} --revoke: unchanged (revoked by {by})")],
                    notes: Vec::new(),
                    rc: 0,
                });
            }
        }
        let res = write_certification(call.state_root, seat, wait, |prior_opt| {
            let mut pairs = match prior_opt {
                Some(Py::Object(p)) => p.clone(),
                _ => Vec::new(),
            };
            set_field(&mut pairs, "seat", s(seat));
            set_field(&mut pairs, "until", Py::Float(now));
            set_field(&mut pairs, "revoked_at", Py::Float(now));
            set_field(&mut pairs, "revoked_by", s(by));
            set_field(&mut pairs, "revoked_session_key", skey.as_deref().map(s).unwrap_or(Py::Null));
            set_field(&mut pairs, "revoke_note", note.as_deref().map(s).unwrap_or(Py::Null));
            Py::Object(pairs)
        });
        return match res {
            Ok(()) => Read::Answer(Answer {
                lines: vec![format!("fleet burn certify: {seat} certification revoked by {by}")],
                notes: Vec::new(),
                rc: 0,
            }),
            Err(err) => Read::Answer(Answer {
                lines: Vec::new(),
                notes: vec![format!("fleet burn certify: {err}")],
                rc: 1,
            }),
        };
    }

    let until_raw = until.as_deref().unwrap_or("");
    let zone = fleetd_infra::settings_until::owner_zone(&|key| {
        settings.get(key).as_str().map(str::trim).filter(|v| !v.is_empty()).map(str::to_owned)
    });
    let stamp = match parse_until_instant(until_raw, now, &zone) {
        Ok(t) => t,
        Err(why) => return refuse(&format!("fleet burn certify: {why}")),
    };
    if let Some(p) = prior {
        if py_num(p.get("revoked_at")).is_none()
            && py_num(p.get("until")) == Some(stamp)
            && py_str(p.get("by")).as_deref() == Some(by)
            && py_str(p.get("session_key")) == skey
            && py_str(p.get("note")) == note
        {
            return Read::Answer(Answer {
                lines: vec![format!(
                    "fleet burn certify {seat}: unchanged (certified by {by} until {})",
                    fmt_iso_hm(Some(stamp))
                )],
                notes: Vec::new(),
                rc: 0,
            });
        }
    }
    let res = write_certification(call.state_root, seat, wait, |_| {
        py_dict(vec![
            ("seat", s(seat)),
            ("certified_at", Py::Float(now)),
            ("until", Py::Float(stamp)),
            ("by", s(by)),
            ("session_key", skey.as_deref().map(s).unwrap_or(Py::Null)),
            ("note", note.as_deref().map(s).unwrap_or(Py::Null)),
        ])
    });
    match res {
        Ok(()) => Read::Answer(Answer {
            lines: vec![format!(
                "fleet burn certify: {seat} certified by {by} until {}; the capacity roster reads it CERTIFIED and rent-out may offer it work until then",
                fmt_iso_hm(Some(stamp))
            )],
            notes: Vec::new(),
            rc: 0,
        }),
        Err(err) => Read::Answer(Answer {
            lines: Vec::new(),
            notes: vec![format!("fleet burn certify: {err}")],
            rc: 1,
        }),
    }
}


fn describe_down(rec: &Py) -> String {
    let by = py_str(rec.get("by")).unwrap_or_else(|| "None".to_string());
    let at = match rec.get("at") {
        Some(Py::Str(_)) => py_str(rec.get("at")).unwrap_or_else(|| "None".to_string()),
        Some(Py::Int(n)) => n.clone(),
        Some(Py::Float(f)) => fmt_g(*f),
        _ => "None".to_string(),
    };
    let reason = py_str(rec.get("reason")).filter(|r| !r.is_empty());
    let reason_part = match reason {
        Some(r) => format!("reason: {r}"),
        None => "no reason given".to_string(),
    };
    format!("desired-down by {by} at {at} ({reason_part})")
}


/// The register's seats as duty 2 records them (crate::capacity::read_register_with_front), with the settings it was read under.
fn register_of(call: &Verb) -> Result<(Settings, BTreeMap<String, crate::capacity::Seat>), String> {
    let settings = Settings::load(call.state_root)?;
    let mut register = crate::capacity::read_register_with_front(call.state_root, &settings)?;
    crate::capacity::check_recorded_families(&mut register, &settings);
    Ok((settings, register))
}

fn verdict_state(word: &str) -> &'static str {
    match word.trim().to_lowercase().as_str() {
        "parked" => "Parked",
        "asleep" => "Asleep",
        "saved only" => "Saved only",
        "crashed" => "Crashed",
        "gone" => "Gone",
        "retired" => "Retired",
        "archived" => "Archived",
        "paused" => "Paused",
        "unattended" => "Unattended",
        // Whether a seat on another computer runs is not known here.
        "unknown" | "on another computer" => "Unknown",
        _ => "Live",
    }
}

pub(super) fn serve_roster(call: &Verb, settings: &Settings, state_dir: &Path, cfg: Option<&BurnCfg>, args: &[String], now: f64) -> Read {
    const GRAMMAR: Grammar<'static> = Grammar {
        flags: &[sw("--json"), sw("--offer"), sw("--apply")],
        positionals: Positionals::Reject, unknown: UnknownOption::Reject, terminator: Terminator::None,
    };
    let parsed = match argv::parse(GRAMMAR, args) {
        Ok(p) => p,
        Err(ArgvError::UnknownOption(t) | ArgvError::UnexpectedPositional(t) | ArgvError::UnexpectedValue(t)) => {
            return refuse(&format!("fleet burn roster: {} is not a word it takes\n{ROSTER_USAGE}", py_repr(&args[t.index])));
        }
        Err(other) => return refuse(&format!("fleet burn roster: {other}\n{ROSTER_USAGE}")),
    };
    let has = |flag: &'static str| parsed.effective(flag).next().is_some();
    let (has_offer, has_apply, as_json) = (has("--offer"), has("--apply"), has("--json"));
    if has_apply && !has_offer {
        return refuse(&format!("fleet burn roster: --apply sends the rent-out offers, so it needs --offer\n{ROSTER_USAGE}"));
    }
    if has_apply {
        return refuse(
            "fleet burn roster --offer --apply: the rent-out offer's DM door has no 0.1 owner yet, so nothing was sent; `fleet burn roster --offer` prints the seats an offer would go to",
        );
    }
    let register = match crate::capacity::read_register_with_front(call.state_root, settings) {
        Ok(r) => r,
        Err(why) => return Read::Answer(Answer { lines: Vec::new(), notes: vec![format!("fleet burn roster: UNKNOWN: {why}")], rc: 1 }),
    };
    let (store, store_why) = read_certifications(call.state_root);
    let (flags_map, _) = match cfg {
        Some(c) => {
            let raw = read_state_json(state_dir, "burn-flags.json");
            let pace = std::cell::OnceCell::new();
            cached_flags(raw.as_ref(), c, || pace.get_or_init(|| pools_doc(state_dir, c, now)), now)
        }
        None => (BTreeMap::new(), None),
    };
    let flags_why = flags_map
        .is_empty()
        .then(|| "the burn flags record is absent, another version, or past its bound".to_string());
    let claims = read_claims(call.state_root, now);
    let owned = read_owned_tasks(call);
    let names: Vec<String> = register.keys().cloned().collect();
    let live = call.sources.live.as_ref().map(|read| read(&names));
    let owed_map = call.sources.owed.as_ref().map(|read| read(&names));

    let mut rows_out: Vec<Py> = Vec::new();
    for seat in &names {
        let record_doc = register.get(seat).and_then(|x| x.record.as_ref()).map(Py::from);
        let fam = register.get(seat).and_then(registered_family);
        let kind = kind_of(record_doc.as_ref());
        let role = record_doc.as_ref().and_then(|d| d.get("role").cloned()).unwrap_or(Py::Null);
        let (rested, rest_why) = match fleetd_seats::lifecycle::read_rest(call.state_root, seat) {
            fleetd_seats::lifecycle::RestReading::Read(rec) => (rec, None),
            fleetd_seats::lifecycle::RestReading::Unreadable(why) => (None, Some(why)),
        };
        let down = record_doc.as_ref().and_then(|d| d.get("desired_down")).filter(|v| matches!(v, Py::Object(_)));
        let cert = certification_view(seat, &store, now, store_why.as_deref());
        // Duty 9's owed inbox row count when bound; None (UNKNOWN) when unbound or unreadable.
        let owed: Option<i64> = owed_map.as_ref().and_then(|m| m.get(seat).copied().flatten());
        let leases: Option<Vec<String>> = claims.as_ref().map(|m| {
            let mut l: Vec<String> = m.iter().filter(|(_, h)| h.as_str() == seat.as_str()).map(|(r, _)| r.clone()).collect();
            l.sort();
            l
        });
        let owned_seat: Option<Vec<String>> = owned.as_ref().map(|m| {
            let mut o = m.get(seat).cloned().unwrap_or_default();
            o.sort();
            o
        });
        let idle: Option<bool> = match (owed, &leases, &owned_seat) {
            (Some(ow), Some(ls), Some(on)) => Some(ow == 0 && ls.is_empty() && on.is_empty()),
            _ => None,
        };
        let word: Result<String, String> = match live.as_ref().map(|l| l.get(seat).cloned()) {
            Some(Some(got)) => got,
            _ => Err("not bound on this front".to_string()),
        };
        let verdict = word.as_ref().ok().map(|w| (verdict_state(w), w.clone()));

        let state_str;
        let mut sub_val: Option<&'static str> = None;
        let mut why_str;
        let mut wall_val: Option<&'static str> = None;
        let mut reset_at_val: Option<f64> = None;
        let mut reset_val: Option<String> = None;
        let mut owner_resolvable = false;
        let mut dark_val: Option<&'static str> = None;
        let flag = fam.and_then(|family| flags_map.get(family));

        if let Some(rw) = rest_why {
            state_str = "UNKNOWN";
            why_str = format!("rest record UNKNOWN ({rw})");
        } else if let Some(down_rec) = down {
            state_str = "DRYDOCK";
            wall_val = Some("down");
            why_str = format!("stood down: {}", describe_down(down_rec));
            reset_val = Some("when the operator brings it back".to_string());
        } else if let Some(rrec) = rested.as_ref().filter(|r| !fleetd_seats::wake::rest::over(r, now)) {
            state_str = "DRYDOCK";
            wall_val = Some("rest");
            why_str = format!("resting: {}", fleetd_seats::wake::rest::phrase_named(rrec, &fleetd_seats::wake::rest::owner_names(call.state_root)));
            reset_val = Some("when the operator brings it back".to_string());
        } else if verdict.as_ref().is_some_and(|v| v.0 == "Parked") {
            state_str = "DRYDOCK";
            wall_val = Some("park");
            why_str = verdict.as_ref().map(|v| v.1.clone()).unwrap_or_default();
            reset_val = Some("when the stored wall epoch wakes it, or the operator unparks this episode".to_string());
        } else if let Some((cls, wwhy)) = wall_of_flag(flag) {
            let (rat, rtext) = reset_of_wall(cls, flag, now);
            state_str = "DRYDOCK";
            wall_val = Some(cls);
            why_str = wwhy;
            if verdict.as_ref().is_some_and(|v| matches!(v.0, "Asleep" | "Saved only" | "Crashed" | "Gone")) {
                why_str.push_str("; its pane is gone too");
            }
            reset_at_val = rat;
            reset_val = Some(rtext);
            owner_resolvable = matches!(cls, "auth" | "credit" | "model");
        } else {
            match &verdict {
                Some((state, reason)) => {
                    if *state == "Unknown" {
                        state_str = "UNKNOWN";
                        why_str = reason.clone();
                    } else if matches!(*state, "Asleep" | "Saved only" | "Crashed" | "Gone") {
                        state_str = "DARK";
                        dark_val = Some("gone");
                        why_str = format!("pane GONE ({reason}) — `fleet seat spawn {seat}` brings it back");
                    } else if *state == "Retired" {
                        state_str = "DARK";
                        dark_val = Some("gone");
                        why_str = format!("retired: {reason}");
                    } else if *state == "Archived" {
                        state_str = "DARK";
                        dark_val = Some("gone");
                        why_str = format!("archived: {reason}");
                    } else if *state == "Paused" {
                        state_str = "DRYDOCK";
                        wall_val = Some("rest");
                        why_str = reason.clone();
                        reset_val = Some("when the operator brings it back".to_string());
                    } else if *state == "Unattended" {
                        state_str = "DRYDOCK";
                        why_str = reason.clone();
                        reset_val = Some(format!("restart its coordinator pane (`fleet seat relaunch {seat}`)"));
                    } else {
                        state_str = "AVAILABLE";
                        match idle {
                            Some(true) => {
                                sub_val = Some("IDLE-READY");
                                why_str = "nothing owed, no lease".to_string();
                            }
                            Some(false) => {
                                sub_val = Some("WORKING");
                                let mut wparts = Vec::new();
                                if let Some(ow) = owed.filter(|&n| n > 0) {
                                    wparts.push(format!("owes {ow} row{}", if ow != 1 { "s" } else { "" }));
                                }
                                if let Some(ls) = leases.as_ref().filter(|l| !l.is_empty()) {
                                    let head: Vec<&str> = ls.iter().take(2).map(String::as_str).collect();
                                    wparts.push(format!("lease {}", head.join(", ")));
                                }
                                if let Some(on) = owned_seat.as_ref().filter(|o| !o.is_empty()) {
                                    let head: Vec<&str> = on.iter().take(3).map(String::as_str).collect();
                                    wparts.push(format!("owns {}", head.join(", ")));
                                }
                                why_str = wparts.join("; ");
                            }
                            None => {
                                why_str = "its owed rows could not be read".to_string();
                            }
                        }
                    }
                }
                None => {
                    state_str = "UNKNOWN";
                    why_str = format!("seat state could not be read ({})", word.as_ref().err().map_or("", String::as_str));
                }
            }
        }

        rows_out.push(py_dict(vec![
            ("seat", s(seat)),
            ("family", s(fam.unwrap_or(UNKNOWN_WORD))),
            ("kind", s(kind)),
            ("state", s(state_str)),
            ("sub", sub_val.map(s).unwrap_or(Py::Null)),
            ("why", s(&why_str)),
            ("wall", wall_val.map(s).unwrap_or(Py::Null)),
            ("reset_at", reset_at_val.map(Py::Float).unwrap_or(Py::Null)),
            ("reset", reset_val.as_deref().map(s).unwrap_or(Py::Null)),
            ("owner_resolvable", Py::Bool(owner_resolvable)),
            ("cert", cert),
            ("owed", owed.map(py_int).unwrap_or(Py::Null)),
            ("leases", leases.map(|l| Py::Array(l.into_iter().map(|v| s(&v)).collect())).unwrap_or(Py::Null)),
            ("owned", owned_seat.map(|o| Py::Array(o.into_iter().map(|v| s(&v)).collect())).unwrap_or(Py::Null)),
            ("idle", idle.map(Py::Bool).unwrap_or(Py::Null)),
            ("role", role),
            ("dark", dark_val.map(s).unwrap_or(Py::Null)),
        ]));
    }
    if as_json {
        let mut not_carried = vec![
            s("rent-out --apply (no 0.1 DM door)"),
            s("the falling-behind ask (needs the account half)"),
        ];
        if call.sources.owed.is_none() {
            not_carried.push(s("owed inbox rows (duty 9's index is not bound to duty 10)"));
        }
        not_carried.push(s("the DEAF reading (a live pane with no beacon: duty 2's listener fact is not bound to duty 10)"));
        let doc = py_dict(vec![
            ("ts", Py::Float(now)),
            ("seats", Py::Array(rows_out)),
            ("flags_why", flags_why.as_deref().map(s).unwrap_or(Py::Null)),
            ("not_carried", Py::Array(not_carried)),
        ]);
        let text = dumps_sorted(&doc);
        return Read::Answer(Answer { lines: text.lines().map(String::from).collect(), notes: Vec::new(), rc: 0 });
    }

    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut idle_names: Vec<String> = Vec::new();
    for r in &rows_out {
        let st = py_str(r.get("state")).unwrap_or_default();
        *counts.entry(st).or_insert(0) += 1;
        if py_str(r.get("sub")).as_deref() == Some("IDLE-READY") {
            if let Some(sn) = py_str(r.get("seat")) {
                idle_names.push(sn);
            }
        }
    }
    let count_parts: Vec<String> = ["AVAILABLE", "DRYDOCK", "DARK", "UNKNOWN"]
        .iter()
        .filter_map(|st| counts.get(*st).filter(|&&n| n > 0).map(|&n| format!("{n} {st}")))
        .collect();
    let idle_str = if idle_names.is_empty() { "none".to_string() } else { idle_names.join(", ") };
    let mut lines = vec![format!(
        "fleet burn roster — {} seats: {}; idle-ready: {idle_str}",
        rows_out.len(),
        count_parts.join(", ")
    )];
    for r in &rows_out {
        let seat = py_str(r.get("seat")).unwrap_or_default();
        let kind = py_str(r.get("kind")).unwrap_or_default();
        let st = py_str(r.get("state")).unwrap_or_default();
        let state_col = match py_str(r.get("sub")) {
            Some(sub) => format!("{st}/{sub}"),
            None => st.clone(),
        };
        let mut parts = Vec::new();
        if let Some(w) = py_str(r.get("why")).filter(|v| !v.is_empty()) {
            parts.push(w);
        }
        if st == "DRYDOCK" {
            if let Some(res) = py_str(r.get("reset")).filter(|v| !v.is_empty()) {
                parts.push(res);
            }
        }
        if let Some(ct) = r.get("cert").and_then(|c| py_str(c.get("text"))).filter(|v| !v.is_empty()) {
            parts.push(ct);
        }
        if let Some(rl) = py_str(r.get("role")).filter(|v| !v.is_empty()) {
            parts.push(format!("role: {rl}"));
        }
        lines.push(format!("  {seat:<10} {kind:<8} {state_col:<21} {}", parts.join(" · ")));
    }
    if let Some(fw) = flags_why {
        lines.push(format!("  walls: UNKNOWN ({fw}), so no seat reads DRYDOCK on a wall"));
    }
    if has_offer {
        let ready: Vec<String> = rows_out
            .iter()
            .filter(|r| {
                py_str(r.get("sub")).as_deref() == Some("IDLE-READY")
                    && r.get("cert").and_then(|c| py_str(c.get("state"))).as_deref() == Some("CERTIFIED")
            })
            .filter_map(|r| py_str(r.get("seat")))
            .collect();
        let unread_owed: Vec<String> = rows_out
            .iter()
            .filter(|r| {
                py_str(r.get("state")).as_deref() == Some("AVAILABLE")
                    && r.get("cert").and_then(|c| py_str(c.get("state"))).as_deref() == Some("CERTIFIED")
                    && matches!(r.get("owed"), Some(Py::Null) | None)
                    && !matches!(r.get("leases"), Some(Py::Array(v)) if !v.is_empty())
                    && !matches!(r.get("owned"), Some(Py::Array(v)) if !v.is_empty())
            })
            .filter_map(|r| py_str(r.get("seat")))
            .collect();
        match (ready.is_empty(), unread_owed.is_empty()) {
            (false, true) => lines.push(format!(
                "  rent-out: {} seat(s) an offer would go to: {} (the offer's DM door is not carried in 0.1)",
                ready.len(),
                ready.join(", ")
            )),
            (false, false) => lines.push(format!(
                "  rent-out: {} seat(s) an offer would go to: {} (the offer's DM door is not carried in 0.1); inbox rows were not read for {} (would qualify otherwise)",
                ready.len(),
                ready.join(", "),
                unread_owed.join(", ")
            )),
            (true, false) => lines.push(format!(
                "  rent-out: UNKNOWN — inbox rows were not read; would qualify otherwise: {}",
                unread_owed.join(", ")
            )),
            (true, true) => lines.push("  rent-out: no idle, available, certified bench seat".to_string()),
        }
    }
    lines.push("  not carried here: the falling-behind ask (requires account-side pacing)".to_string());
    Read::Answer(Answer { lines, notes: Vec::new(), rc: 0 })
}

#[cfg(test)]
mod hardening_tests {
    use super::*;
    use super::super::tests::temp_dir;
    use std::fs;
    use std::time::Duration;

    fn refresh(root: &Path) -> Result<(), String> {
        write_certification(root, "fixture-a", Duration::from_secs(1), |_| {
            py_dict(vec![("note", s("refreshed"))])
        })
    }

    #[test]
    fn certification_store_refuses_and_preserves_malformed_bytes() {
        let root = temp_dir("cert-store-malformed");
        let path = root.join(CERT_STORE_NAME);
        let malformed = b"{\"v\":1,\"seats\": {\"fixture-b\": {\"note\": \"keep\"}}\n";
        fs::write(&path, malformed).unwrap();
        let result = refresh(&root);
        let bytes = fs::read(&path).unwrap();
        fs::remove_dir_all(&root).unwrap();
        assert_eq!(bytes.as_slice(), malformed, "a refused refresh must not replace the file");
        let why = result.expect_err("a malformed store must be refused");
        assert!(why.contains(CERT_STORE_NAME) && why.contains("JSONDecodeError"), "{why}");
    }

    #[test]
    fn certification_store_initializes_when_missing() {
        let root = temp_dir("cert-store-missing");
        let path = root.join(CERT_STORE_NAME);
        assert!(!path.exists());
        refresh(&root).unwrap();
        let doc: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
        fs::remove_dir_all(&root).unwrap();
        assert_eq!(doc, serde_json::json!({"v": 1, "seats": {"fixture-a": {"note": "refreshed"}}}));
    }

    #[test]
    fn certification_store_keeps_other_rows_on_refresh() {
        let root = temp_dir("cert-store-valid");
        let path = root.join(CERT_STORE_NAME);
        let before = serde_json::json!({"v": 1, "seats": {
            "fixture-a": {"note": "prior"}, "fixture-b": {"note": "keep", "extra": [1, 2]}
        }});
        fs::write(&path, before.to_string()).unwrap();
        refresh(&root).unwrap();
        let doc: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
        fs::remove_dir_all(&root).unwrap();
        assert_eq!(doc["seats"]["fixture-a"]["note"], "refreshed");
        assert_eq!(doc["seats"]["fixture-b"], before["seats"]["fixture-b"]);
    }

    /// The owner zone the certify path resolves with no `clock.zone` override: the shipped default.
    fn owner_zone() -> fleetd_infra::time::Zone {
        fleetd_infra::settings_until::owner_zone(&|_| None)
    }

    #[test]
    fn parse_until_instant_rejects_multibyte_utf8_without_panicking() {
        let now = 1_800_000_000.0;
        let zone = owner_zone();
        assert!(parse_until_instant("2é", now, &zone).is_err());
        assert!(parse_until_instant("€", now, &zone).is_err());
        assert!(parse_until_instant("2026-12-10—", now, &zone).is_err());
    }

    #[test]
    fn write_certification_and_serve_certify_bound_extreme_lock_wait() {
        let root = std::env::temp_dir().join(format!("fleet-hardening-burn-roster-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("seats")).unwrap();
        std::fs::write(
            root.join("settings.json"),
            r#"{"planner.seats_dir": "seats", "burn.certify_lock_wait_s": 1e30}"#,
        )
        .unwrap();
        std::fs::write(
            root.join("seats/kimi-1.json"),
            r#"{"harness": "opencode", "family": "kimi"}"#,
        )
        .unwrap();
        write_certification(&root, "kimi-1", std::time::Duration::MAX, |_| {
            py_dict(vec![("seat", s("kimi-1"))])
        })
        .unwrap();
        let sources = crate::board::Sources::default();
        let verb = Verb {
            state_root: &root,
            caller: crate::Caller {
                principal: "seat:codex-1".to_owned(),
                seat: Some("codex-1".to_owned()),
                name: Some("codex-1".to_owned()),
                capabilities: Vec::new(),
            },
            stdin: None,
            now: 1_800_000_000.0,
            sources: &sources,
            deadline: None,
        };
        let ans = serve_certify(
            &verb,
            &["kimi-1".to_owned(), "--revoke".to_owned()],
            1_800_000_000.0,
        );
        assert!(matches!(ans, Read::Answer(a) if a.rc == 0));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn parse_until_instant_matches_seats_parse_until_for_durations_and_instants() {
        let now = 1_800_000_000.0;
        let zone = owner_zone();
        for valid in ["45s", "30m", "2h", "2H", "1d", "2027-01-15", "2027-01-15T10:00:00Z", "2027-01-15T10:00Z"] {
            let (want, why) = fleetd_seats::lifecycle::parse_until(valid, now, &zone);
            assert!(why.is_none(), "seats::parse_until failed on {valid}: {why:?}");
            let got = parse_until_instant(valid, now, &zone)
                .unwrap_or_else(|e| panic!("parse_until_instant({valid:?}) failed: {e}"));
            assert_eq!(got, want.unwrap(), "duration/instant mismatch for {valid:?}");
        }
        if let Some(day_end) = zone.day_end(2027, 1, 15) {
            assert_eq!(
                parse_until_instant("2027-01-15", now, &zone).unwrap(),
                day_end as f64,
                "a bare --until day ends at the owner zone's next midnight, not 00:00 UTC"
            );
        }
        // Grammar refusals, past instants, and overflowing durations must come from the one parser.
        for bad in ["bogus", "0s", "2027-01-15T08:00:00Z", "9999999999999999999999d"] {
            let (epoch, want_why) = fleetd_seats::lifecycle::parse_until(bad, now, &zone);
            assert!(epoch.is_none(), "seats::parse_until unexpectedly accepted {bad:?}");
            let got_err = match parse_until_instant(bad, now, &zone) {
                Err(e) => e,
                Ok(v) => panic!("parse_until_instant({bad:?}) must fail, got {v}"),
            };
            assert_eq!(
                got_err,
                want_why.unwrap(),
                "parse_until_instant({bad:?}) diverged from fleetd_seats::lifecycle::parse_until"
            );
        }
        // Certification still enforces its 24h ceiling above parse_until.
        let over_dur = parse_until_instant("25h", now, &zone).expect_err("25h exceeds 24h ceiling");
        assert!(over_dur.contains("ceiling"), "{over_dur}");
        let over_iso = parse_until_instant("2027-01-16T09:00:00Z", now, &zone).expect_err("25h ISO exceeds 24h ceiling");
        assert!(over_iso.contains("ceiling"), "{over_iso}");
    }

    #[test]
    fn serve_certify_accepts_duration_and_iso_instant_via_single_parser() {
        let root = temp_dir("certify-single-parser");
        let now = 1_800_000_000.0;
        let zone = owner_zone();
        fs::create_dir_all(root.join("seats")).unwrap();
        fs::write(root.join("settings.json"), r#"{"planner.seats_dir": "seats"}"#).unwrap();
        fs::write(root.join("seats/codex-1.json"), r#"{"family":"codex"}"#).unwrap();
        fs::write(root.join("seats/kimi-1.json"), r#"{"harness": "opencode", "family": "kimi"}"#).unwrap();
        let sources = crate::board::Sources::default();
        let verb = Verb {
            state_root: &root,
            caller: crate::Caller {
                principal: "seat:codex-1".to_owned(),
                seat: Some("codex-1".to_owned()),
                name: Some("codex-1".to_owned()),
                capabilities: Vec::new(),
            },
            stdin: None,
            now,
            sources: &sources,
            deadline: None,
        };
        let run = |args: &[&str]| match serve_certify(&verb, &args.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>(), now) {
            Read::Answer(a) => a,
            Read::Retired(w) => panic!("unexpected retired: {w}"),
        };

        let a_dur = run(&["kimi-1", "--until", "2h", "smoke", "passed"]);
        assert_eq!(a_dur.rc, 0, "{:?} {:?}", a_dur.lines, a_dur.notes);
        let doc: Value = serde_json::from_slice(&fs::read(root.join(CERT_STORE_NAME)).unwrap()).unwrap();
        assert_eq!(doc["seats"]["kimi-1"]["until"].as_f64(), fleetd_seats::lifecycle::parse_until("2h", now, &zone).0);

        let a_iso = run(&["kimi-1", "--until", "2027-01-15T12:00:00Z", "iso", "passed"]);
        assert_eq!(a_iso.rc, 0, "{:?} {:?}", a_iso.lines, a_iso.notes);
        let doc: Value = serde_json::from_slice(&fs::read(root.join(CERT_STORE_NAME)).unwrap()).unwrap();
        assert_eq!(
            doc["seats"]["kimi-1"]["until"].as_f64(),
            fleetd_seats::lifecycle::parse_until("2027-01-15T12:00:00Z", now, &zone).0
        );

        let a_bad = run(&["kimi-1", "--until", "9999999999999999999999d"]);
        assert_eq!(a_bad.rc, 2, "{:?} {:?}", a_bad.lines, a_bad.notes);
        let expected_why = fleetd_seats::lifecycle::parse_until("9999999999999999999999d", now, &zone).1.unwrap();
        assert!(a_bad.notes.join("\n").contains(&expected_why), "{:?}", a_bad.notes);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn serve_roster_offer_names_idle_certified_bench_seat_and_refuses_apply() {
        let root = temp_dir("roster-offer-tooth");
        let state_dir = root.join(".state");
        fs::create_dir_all(&state_dir).unwrap();
        fs::create_dir_all(root.join("seats")).unwrap();
        fs::write(root.join("settings.json"), r#"{"planner.seats_dir": "seats"}"#).unwrap();
        fs::write(root.join("seats/codex-1.json"), r#"{"family":"codex"}"#).unwrap();
        for seat in ["bench-idle", "bench-busy", "bench-uncert"] {
            fs::write(
                root.join(format!("seats/{seat}.json")),
                serde_json::json!({"harness": "opencode", "family": "kimi"}).to_string(),
            )
            .unwrap();
        }
        let now = 1_800_000_000.0;
        let settings = Settings::load(&root).unwrap();

        let make_sources = |owed_idle: Option<i64>| crate::board::Sources {
            live: Some(std::sync::Arc::new(|names: &[String]| {
                names.iter().map(|n| (n.clone(), Ok("working".to_owned()))).collect()
            })),
            tasks: Some(std::sync::Arc::new(|_select: &fleetd_tasks::Select<'_>| {
                Ok(vec![serde_json::json!({"id": "task/1", "status": "open", "owner": "bench-busy"})])
            })),
            owed: Some(std::sync::Arc::new(move |names: &[String]| {
                names
                    .iter()
                    .map(|n| {
                        let c = if n == "bench-idle" { owed_idle } else { Some(0) };
                        (n.clone(), c)
                    })
                    .collect()
            })),
            ..Default::default()
        };

        let caller = crate::Caller {
            principal: "seat:codex-1".to_owned(),
            seat: Some("codex-1".to_owned()),
            name: Some("codex-1".to_owned()),
            capabilities: Vec::new(),
        };
        let sources = make_sources(Some(0));
        let verb = Verb { state_root: &root, caller: caller.clone(), stdin: None, now, sources: &sources, deadline: None };

        // Certify bench-idle and bench-busy; leave bench-uncert uncertified.
        for seat in ["bench-idle", "bench-busy"] {
            let res = serve_certify(
                &verb,
                &[seat.to_owned(), "--until".to_owned(), "2h".to_owned(), "ready".to_owned()],
                now,
            );
            assert!(matches!(res, Read::Answer(a) if a.rc == 0), "certify {seat} failed");
        }

        let run_roster = |v: &Verb, args: &[&str]| match serve_roster(
            v,
            &settings,
            &state_dir,
            None,
            &args.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>(),
            now,
        ) {
            Read::Answer(a) => a,
            Read::Retired(w) => panic!("unexpected retired: {w}"),
        };

        // Tooth: --offer MUST name the idle certified bench seat (an always-"no idle seat" bug fails here).
        let offered = run_roster(&verb, &["--offer"]);
        assert_eq!(offered.rc, 0, "{:?} {:?}", offered.lines, offered.notes);
        let rent_line = offered
            .lines
            .iter()
            .find(|l| l.contains("rent-out:"))
            .unwrap_or_else(|| panic!("missing rent-out line: {:?}", offered.lines));
        assert!(
            !rent_line.contains("no idle, available, certified bench seat"),
            "idle certified bench seat must be offered, not reported absent: {rent_line}"
        );
        assert!(
            rent_line.contains("1 seat(s) an offer would go to: bench-idle"),
            "expected bench-idle to be offered: {rent_line}"
        );
        assert!(!rent_line.contains("bench-busy") && !rent_line.contains("bench-uncert"), "{rent_line}");

        // When bench-idle owes an inbox row, it is NOT idle-ready and must not be offered.
        let busy_sources = make_sources(Some(1));
        let busy_verb = Verb { state_root: &root, caller: caller.clone(), stdin: None, now, sources: &busy_sources, deadline: None };
        let no_offer = run_roster(&busy_verb, &["--offer"]);
        assert_eq!(no_offer.rc, 0, "{:?} {:?}", no_offer.lines, no_offer.notes);
        assert!(
            no_offer.lines.iter().any(|l| l.contains("rent-out: no idle, available, certified bench seat")),
            "{:?}",
            no_offer.lines
        );

        // When owed is unreadable (None), unread is NEVER 'nothing there': say inbox rows were not read
        // and name the seats that would qualify otherwise (never 'no idle, available, certified bench seat').
        let unread_sources = make_sources(None);
        let unread_verb = Verb { state_root: &root, caller: caller.clone(), stdin: None, now, sources: &unread_sources, deadline: None };
        let unread_offer = run_roster(&unread_verb, &["--offer"]);
        assert_eq!(unread_offer.rc, 0, "{:?} {:?}", unread_offer.lines, unread_offer.notes);
        let unread_rent = unread_offer
            .lines
            .iter()
            .find(|l| l.contains("rent-out:"))
            .unwrap_or_else(|| panic!("missing rent-out line: {:?}", unread_offer.lines));
        assert!(
            !unread_rent.contains("no idle, available, certified bench seat"),
            "unread owed count must never claim 'no idle, available, certified bench seat': {unread_rent}"
        );
        assert!(
            unread_rent.contains("inbox rows were not read"),
            "unread owed count must report inbox rows were not read: {unread_rent}"
        );
        assert!(
            unread_rent.contains("bench-idle"),
            "unread owed count must name seats that would qualify otherwise: {unread_rent}"
        );
        assert!(
            !unread_rent.contains("bench-busy") && !unread_rent.contains("bench-uncert"),
            "busy/uncertified seats must not be listed as qualifying otherwise: {unread_rent}"
        );

        // --offer --apply refuses clearly without sending; bare --apply refuses because it needs --offer.
        let applied = run_roster(&verb, &["--offer", "--apply"]);
        assert_eq!(applied.rc, 2, "{:?} {:?}", applied.lines, applied.notes);
        assert!(applied.notes.join("\n").contains("nothing was sent"), "{:?}", applied.notes);
        let bare_apply = run_roster(&verb, &["--apply"]);
        assert_eq!(bare_apply.rc, 2, "{:?} {:?}", bare_apply.lines, bare_apply.notes);
        assert!(bare_apply.notes.join("\n").contains("needs --offer"), "{:?}", bare_apply.notes);

        let _ = fs::remove_dir_all(&root);
    }
}
