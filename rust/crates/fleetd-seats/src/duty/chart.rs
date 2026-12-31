//! The authored team says who leads. Its role word says where an agent stands — expert, reader, front, advisor,
//! representative, or a worker for any other — and its `area` says what it looks after, read by the one claim reader
//! ([`crate::realms::Claim::of`]). The chief
//! stands above every lead
//! (contrib/cultures/arc/roles/foreman/ROLE-PAIRS.md): see [`chief`].

use super::*;
use crate::identity;
use crate::state;

/// The places below a lead, in the order a chart lists them.
const PLACES: [&str; 6] = ["expert", "reader", "front", "advisor", "representative", "worker"];
/// The most chart lines: with `fleet team`'s own lines a project stays within forty.
const MOST_LINES: usize = 35;
const UNKNOWN: &str = "unknown";

/// A right in plain words; None for the rights every agent has for its own work.
pub fn plain(right: &str) -> Option<&str> {
    Some(match right {
        "events.append" | "meld.block" | "session.open" | "identity.bind" | "identity.rename" => return None,
        "seats.manage" => "start, stop and change other agents",
        identity::DRAIN_NODE => "drain and return one computer's agents",
        "settings.set" => "change Fleet settings",
        "settings.scoped_set" => "change its own project's settings",
        "settings.revert" => "take settings changes back",
        "identity.add" => "enrol agents and give rights",
        "identity.revoke" => "end an agent's key",
        "chat.read_any_lane" => "read any agent's messages",
        "history.rewind" => "rewind history",
        "tool_secrets.grant" => "give tools their secrets",
        "pause.write" => "pause work",
        identity::AUTOSWITCH_RUN => "switch accounts",
        identity::READS_ONLY => "read, and change nothing",
        other => other,
    })
}

/// What one read of each record gives every office.
struct Read<'a> {
    duty: &'a SeatsDuty,
    views: BTreeMap<String, SeatView>,
    /// What the count of each one's helpers reads; None where nobody asked for it (`--places`).
    census: Option<crate::census::Census>,
    /// Each name's rights across its keys, after the deny policy; None where the key store does not read.
    rights: Option<BTreeMap<String, BTreeSet<String>>>,
    /// Each account id with the measured key of the login it names, for [`Read::account`].
    accounts: Vec<(String, String)>,
    lead_acts: Vec<String>,
    style: Option<fleetd_infra::teamstyle::Style>,
}

impl<'a> Read<'a> {
    fn new(duty: &'a SeatsDuty, helpers: bool) -> Result<Read<'a>, String> {
        let views = observations::views(duty)?.into_iter().map(|v| (v.seat.clone(), v)).collect();
        let accounts = crate::team::read_obj(&duty.global_dir.join("accounts.json")).ok().flatten()
            .and_then(|doc| doc.get("accounts").and_then(Value::as_object).cloned()).unwrap_or_default()
            .into_iter().filter_map(|(id, row)| row.get("measured_as").and_then(Value::as_str).map(str::to_owned).map(|login| (id, crate::rehome::measured_key(&login)))).collect();
        let lead_acts = start_settings_map(&duty.global_dir).map(|s| setting_words(&s, "seats.lead_acts")).unwrap_or_default();
        Ok(Read { duty, views, census: helpers.then(|| duty.walk_census_cached()), rights: rights(duty), accounts, lead_acts, style: fleetd_infra::teamstyle::worn(&duty.global_dir) })
    }

    /// The id the accounts list gives the account `record`'s own last run proved ([`crate::rehome::RAN_FIELD`]), read where
    /// the seat's home stands now; an address is never answered. `unknown` where the run named no account, or its home has
    /// gone, or the accounts list gives no id to it.
    fn account(&self, record: &Map<String, Value>) -> String {
        let proved = || {
            let ran = record.get(crate::rehome::RAN_FIELD)?;
            let home = Path::new(ran.get("home").and_then(Value::as_str)?);
            let key = ran.get("account").and_then(Value::as_str).filter(|a| !a.is_empty())?;
            // The account was proved on the home the record still names, so a home moved since says nothing of this run.
            record.get("config_home").and_then(Value::as_str).is_some_and(|now| crate::rehome::same_dir(home, Path::new(now)))
                .then(|| crate::wake::read::read_regular(&home.join(".claude.json")).ok())
                .flatten()?;
            Some(key)
        };
        let Some(key) = proved() else { return UNKNOWN.into() };
        let ids: Vec<&str> = self.accounts.iter().filter(|(_, measured)| measured == key).map(|(id, _)| id.as_str()).collect();
        if ids.is_empty() { UNKNOWN.into() } else { ids.join(" or ") }
    }

    fn office(&self, seat: &str, place: &str, on_team: bool) -> Value {
        let view = self.views.get(seat);
        let empty = Map::new();
        let record = view.map_or(&empty, |v| &v.record);
        // No record: nobody of that name is here. A record whose state did not read says neither.
        let held = view.map_or(Some(false), |v| state::held(v.state));
        let word = |k: &str| record.get(k).and_then(Value::as_str).map(str::trim).filter(|w| !w.is_empty());
        let said = view.map_or_else(|| "not here".to_owned(), |v| roster::said(self.duty, seat, v.state, &v.reason));
        let holder = held.map_or_else(|| json!(UNKNOWN), |held| held.then(|| {
            let five = crate::seatwords::five_words(seat, record);
            let part = |k: &str| five.get(k).and_then(Value::as_str).filter(|w| !w.is_empty() && *w != "-").unwrap_or(UNKNOWN).to_owned();
            let computer = match word("node") {
                Some(node) if observations::is_remote_node(record) => node.to_owned(),
                _ if view.is_some_and(|v| v.state == state::ELSEWHERE) => "another".to_owned(),
                _ => "this one".to_owned(),
            };
            json!({"model": part("model"), "program": part("program"), "account": self.account(record), "computer": computer,
                "since": record.get("started_at").and_then(Value::as_f64).map_or_else(|| UNKNOWN.to_owned(), crate::wake::rest::epoch_ts)})
        }).into());
        let may = match self.rights.as_ref().and_then(|r| r.get(seat)) {
            Some(held) => {
                let mut may: Vec<String> = held.iter().filter_map(|r| plain(r)).map(str::to_owned).collect();
                if place == "lead" {
                    may.push("change this project's team".to_owned());
                    if !self.lead_acts.is_empty() {
                        may.push(format!("{} this project's agents", self.lead_acts.join(", ")));
                    }
                }
                json!(may)
            }
            None => json!(UNKNOWN),
        };
        let helpers = match (view, &self.census) {
            (_, None) => Value::Null,
            (Some(_), _) if held == Some(false) => json!(0),
            (Some(v), Some(census)) if v.state != state::ELSEWHERE => self.duty.helpers_running_with_census(record, census).map_or_else(|| json!(UNKNOWN), |n| json!(n)),
            _ => json!(UNKNOWN),
        };
        let claim = crate::realms::Claim::of(seat, crate::keycheck::area_word(record).unwrap_or(""));
        let area = crate::keycheck::area_word(record).and_then(|text| match text.split_once('|') {
            // A bar says what stands before it is paths, so what follows is the plain words, up to `; programs`.
            Some((_, after)) => Some(&after[..after.to_ascii_lowercase().find("; programs").unwrap_or(after.len())]),
            // No bar: the claim reads it as words when it names no path, and as a path when any word holds a slash.
            None if claim.paths.is_empty() => Some(text),
            None => None,
        }).map(str::trim).filter(|w| !w.is_empty()).map(str::to_owned);
        let rest = claim.paths.join(" ");
        let area_paths = Some(if claim.programs.is_empty() { rest } else { format!("{rest}; programs: {}", claim.programs.iter().map(String::as_str).collect::<Vec<_>>().join(" ")) })
            .filter(|r| !r.is_empty());
        let post = self.style.as_ref().map(|style| style.title(if place == "front" { "front door" } else { place }, area.as_deref().unwrap_or("")));
        json!({"name": seat, "on_team": on_team, "place": place, "post": post, "role": word("role").unwrap_or(UNKNOWN), "state": said, "awake": held.map_or(json!(UNKNOWN), Value::from),
            "holder": holder, "area": area, "area_paths": area_paths, "may": may, "helpers": helpers})
    }

    fn place(record: &Map<String, Value>) -> &'static str {
        let role = record.get("role").and_then(Value::as_str).unwrap_or("").trim().to_ascii_lowercase();
        match role.as_str() {
            "expert" => "expert",
            "reader" => "reader",
            "front" | "front-door" => "front",
            "advisor" => "advisor",
            "representative" => "representative",
            _ => "worker",
        }
    }
}

fn rights(duty: &SeatsDuty) -> Option<BTreeMap<String, BTreeSet<String>>> {
    // Opening a store that is not there would make one.
    if !duty.state_root.join("state.sqlite3").is_file() { return None; }
    let deny = identity::deny_policy(identity::flat_deny_read(&duty.global_dir));
    let store = identity::store::shared::at(&duty.state_root).ok()?;
    let keys = store.read(|opened| Ok(identity::identities_from_store(opened, &deny))).ok()?.ok()?;
    let mut held: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for row in keys.into_values() {
        if let Some(name) = row.name {
            held.entry(name).or_default().extend(row.capabilities);
        }
    }
    Some(held)
}

/// Who stands in for `lead` of project `key` now (crate::standin).
fn stand_in(global: &Path, key: &str, lead: Option<&str>) -> Value {
    let record = match lead.map(|lead| crate::team::stand_in(global, key, lead, crate::record::now_epoch())) {
        Some(Ok(Some(record))) => record,
        Some(Err(_)) => return json!("not read"),
        _ => return json!("nobody"),
    };
    let word = |k: &str| record.get(k).and_then(Value::as_str).unwrap_or(UNKNOWN);
    let until = record.get("until").and_then(Value::as_f64).map_or_else(|| UNKNOWN.to_owned(), crate::wake::rest::epoch_ts);
    json!({"seat": word("seat"), "until": until, "by": word("by"), "because": word("because")})
}

/// The chief, or why none is named. Agents whose record says role `chief` stand for the office, else those with role
/// `front-door`; of several, the one its project's authored team names lead.
fn chief(read: &Read<'_>, projects: &Map<String, Value>) -> Result<String, String> {
    let with = |role: &str| read.views.values()
        .filter(|v| v.state != state::ARCHIVED && v.record.get("role").and_then(Value::as_str) == Some(role)).collect::<Vec<_>>();
    let fit = Some(with("chief")).filter(|v| !v.is_empty()).unwrap_or_else(|| with("front-door"));
    match fit.as_slice() {
        [one] => return Ok(one.seat.clone()),
        [] => return Err("no chief named".to_owned()),
        _ => {}
    }
    let global = &read.duty.global_dir;
    let policy = crate::team::home_policy(global)?;
    let leads: Vec<&&SeatView> = fit.iter().filter(|v| project_key(projects, &v.record)
        .is_some_and(|key| crate::team::team_of(global, key, &policy).ok().flatten().and_then(|t| t.lead()).as_deref() == Some(v.seat.as_str()))).collect();
    match leads.as_slice() {
        [one] => Ok(one.seat.clone()),
        _ => Err(format!("no chief named among {}", fit.iter().map(|v| v.seat.as_str()).collect::<Vec<_>>().join(", "))),
    }
}

/// The project key each record names, None for a name the registry does not hold.
fn project_key<'a>(projects: &'a Map<String, Value>, record: &Map<String, Value>) -> Option<&'a str> {
    let named = record.get("project").and_then(Value::as_str).map(str::trim).filter(|p| !p.is_empty())?;
    crate::team::registered_as(projects, named).map(|(key, _)| key.as_str())
}

impl SeatsDuty {
    fn chart(&self, read: &Read<'_>, key: &str, team: Option<&crate::team::Team>) -> Result<(Value, bool), String> {
        let global = &self.global_dir;
        let projects = crate::team::registered(global)?;
        let team_authored = team.is_some();
        let stand_ins = team.map(crate::team::Team::stand_ins).unwrap_or_default();
        let wish = team.and_then(|t| crate::team::wish_line(global, t));
        let team = team.map_or(&[][..], |t| &t.members);
        let named = |m: &Value| m["seat"].as_str().map(str::to_owned);
        let leads: Vec<String> = team.iter().filter(|m| m["role"] == "lead").filter_map(named).collect();
        let lead = (leads.len() == 1).then(|| leads[0].as_str());
        let lead_says = match leads.len() {
            0 => Some("no lead named".to_owned()),
            1 => None,
            _ => Some(format!("two leads: {}", leads.join(", "))),
        };
        let authored: BTreeSet<String> = team.iter().filter_map(named).collect();
        let mut members = authored.clone();
        members.extend(read.views.values().filter(|v| project_key(&projects, &v.record) == Some(key)).map(|v| v.seat.clone()));

        let (mut agents, mut down, mut archived) = (Vec::new(), 0, 0);
        for seat in members.iter().filter(|s| Some(s.as_str()) != lead) {
            let view = read.views.get(seat);
            let place = view.map_or("worker", |v| Read::place(&v.record));
            match view.map(|v| v.state) {
                Some(state::ARCHIVED | state::RETIRED) => archived += 1,
                // An expert's office stands while its agent is down; a worker's does not.
                Some(state::GONE) if place != "expert" => down += 1,
                _ => agents.push(read.office(seat, place, authored.contains(seat))),
            }
        }
        agents.sort_by_key(|a| (PLACES.iter().position(|p| a["place"] == *p), a["awake"] != true));
        let lead_office = lead.map(|seat| read.office(seat, "lead", authored.contains(seat)));

        let named = chief(read, &projects);
        let chief_says = named.as_ref().err().cloned();
        let chief = named.map_or_else(
            |_| json!({"name": null, "place": "chief", "role": UNKNOWN, "state": UNKNOWN, "awake": false, "holder": null, "area": null, "area_paths": null, "may": UNKNOWN, "helpers": 0}),
            |seat| read.office(&seat, "chief", authored.contains(seat.as_str())),
        );
        let working = agents.iter().chain(&lead_office).map(|a| &a["helpers"]).filter(|n| !n.is_null());
        let counts = json!({"down": down, "archived": archived, "helpers": working.clone().filter_map(Value::as_u64).sum::<u64>(),
            "helpers_unknown": working.filter(|h| h.as_u64().is_none()).count()});
        let decides = team_authored && !projects.get(key).is_some_and(|p| crate::team::every_agent_lands(p, projects.len()));
        Ok((json!({"chief": chief, "chief_says": chief_says, "lead": lead_office, "lead_says": lead_says, "stands_in": stand_in(global, key, lead), "stand_ins": stand_ins,
            "agents": agents, "counts": counts, "wish": wish}), decides))
    }
}

fn line(office: &Value, decides: bool) -> String {
    let word = |v: &Value| v.as_str().unwrap_or(UNKNOWN).to_owned();
    let place = word(&office["place"]);
    let name = word(&office["name"]);
    // The chosen style's post stands beside the real place ("Captain · lead"), never in its place: with plain chosen
    // there is no post and the line is byte for byte what it is today.
    let shown = office["post"].as_str().filter(|post| *post != place).map_or_else(|| place.to_owned(), |post| format!("{post} · {place}"));
    // An agent the team does not name cannot land — the door refuses it — so the line says so right after its state.
    // One at rest prints as it did: a resting fleet would only be noise.
    let mark = if decides && office["on_team"] == false && office["awake"] != false { ", cannot land: not on the team" } else { "" };
    let state = word(&office["state"]);
    let mut out = format!("  {shown:<9} {name}");
    let holder = &office["holder"];
    if holder.is_null() {
        out.push_str(&format!(": nobody, it is {state}{mark}"));
    } else if holder == UNKNOWN {
        out.push_str(&format!(": holder not read, it is {state}{mark}"));
    } else {
        out.push_str(&format!(": {state}{mark}, {} on {}, account {}, since {}", word(&holder["model"]), word(&holder["program"]),
            word(&holder["account"]), word(&holder["since"])));
        if holder["computer"] != "this one" {
            out.push_str(&format!(", computer {}", word(&holder["computer"])));
        }
        match office["helpers"].as_u64() {
            _ if office["helpers"].is_null() => {}
            Some(0) => {}
            Some(n) => out.push_str(&format!(", helpers {n}")),
            None => out.push_str(", helpers unknown"),
        }
    }
    if let Some(area) = office["area"].as_str() {
        out.push_str(&format!("; area {}", area.chars().take(60).collect::<String>()));
    }
    match office["may"].as_array() {
        Some(may) if may.is_empty() => {}
        Some(may) => out.push_str(&format!("; may {}", may.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(", "))),
        None => out.push_str("; rights unknown"),
    }
    out
}

fn lines(chart: &Value, key: &str, v: i64, decides: bool) -> Vec<String> {
    let mut out = vec![chart["chief_says"].as_str().map_or_else(|| line(&chart["chief"], decides), |says| format!("  chief     {says}"))];
    out.push(match chart["lead_says"].as_str() {
        Some(says) => format!("  lead      {says}"),
        None => line(&chart["lead"], decides),
    });
    let word = |v: &Value| v.as_str().unwrap_or(UNKNOWN).to_owned();
    let named: Vec<&str> = chart["stand_ins"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    let named = if named.is_empty() { String::new() } else { format!("; the team names {} for it", named.join(", ")) };
    out.push(match chart["stands_in"].as_object() {
        Some(s) => format!("  stands in {} until {}, by the word of {}: {}", word(&s["seat"]), word(&s["until"]), word(&s["by"]), word(&s["because"])),
        None => format!("  stands in {}", word(&chart["stands_in"])),
    } + &named);
    let agents = chart["agents"].as_array().map_or(&[][..], Vec::as_slice);
    let landing = decides && agents.iter().any(|a| a["on_team"] == false && a["awake"] != false);
    let (there, away): (Vec<&Value>, Vec<&Value>) = agents.iter().partition(|a| a["awake"] != false || a["place"] == "expert");
    // Three lines stand above, and two may stand below — three when the foot's command stands too.
    let room = MOST_LINES - if landing { 6 } else { 5 };
    let shown = if there.len() > room { room - 1 } else { there.len() };
    out.extend(there[..shown].iter().map(|a| line(a, decides)));
    let names = |list: &[&Value]| list.iter().filter_map(|a| a["name"].as_str()).collect::<Vec<_>>().join(", ");
    if shown < there.len() {
        out.push(format!("  and {} more: {} (--json has each)", there.len() - shown, names(&there[shown..])));
    }
    if !away.is_empty() {
        out.push(format!("  not awake ({}): {}", away.len(), names(&away)));
    }
    out.push(format!("  counted, not listed: {} down, {} archived", chart["counts"]["down"], chart["counts"]["archived"]));
    if landing {
        out.push(format!("  cannot land: not on the team; put one on it: {}", crate::team::set_line(key, v, "SEAT:builder:FAMILY", "TEXT")));
    }
    out
}

/// `fleet team …` on the front: the read carries the chart, everything else is crate::team's own.
pub(super) fn serve(duty: &SeatsDuty, words: &[String], caller: Option<&Value>) -> Value {
    let helpers = !words.iter().any(|w| w == "--places");
    // One read of the agents answers for every project asked about: their states are most of the work.
    let read = std::cell::OnceCell::new();
    let chart = |key: &str, team: Option<&crate::team::Team>| {
        let read = read.get_or_init(|| Read::new(duty, helpers)).as_ref().map_err(String::clone)?;
        duty.chart(read, key, team).map(|(chart, decides)| (lines(&chart, key, team.map_or(0, |t| t.v), decides), chart))
    };
    crate::team::serve_charted(&duty.global_dir, words, caller, crate::team::LOCK_WAIT, Some(&chart))
}
