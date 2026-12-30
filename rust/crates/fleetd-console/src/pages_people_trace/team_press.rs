
use super::*;
use crate::press::{form, END};
use fleetd_seats::team;

const ROUTE: &str = "/api/owner/projects/team";
/// The reason a press here writes. A rename writes the team too, and is not taken back here.
const WHY: &str = "his press on the Team tab";

fn seat(m: &Value) -> &str { m["seat"].as_str().unwrap_or_default() }
fn role(m: &Value) -> &str { m["role"].as_str().unwrap_or_default() }

/// The stand-ins by place, as `fleetd_seats::team::Team::stand_ins` reads them.
fn stand_ins(members: &[Value]) -> Vec<&str> {
    let mut named: Vec<(i64, &str)> = members.iter().filter(|m| role(m) != "lead").filter_map(|m| Some((m["stands_in"].as_i64()?, seat(m)))).collect();
    named.sort_unstable();
    named.into_iter().map(|(_, name)| name).collect()
}

/// What one write did, as the words after "You" or a name.
pub(crate) fn did(was: &[Value], now: &[Value]) -> String {
    let lead = |of: &[Value]| of.iter().find(|m| role(m) == "lead").map(|m| seat(m).to_owned());
    let of = |list: &[Value], name: &str| list.iter().find(|m| seat(m).eq_ignore_ascii_case(name)).cloned();
    let names = |list: &[Value], gone_from: &[Value]| list.iter().map(seat).filter(|s| of(gone_from, s).is_none()).collect::<Vec<_>>().join(", ");
    let (joined, left) = (names(now, was), names(was, now));
    match lead(now) {
        Some(lead_now) if lead(was).as_ref() != Some(&lead_now) => return format!("made {lead_now} the lead"),
        None if lead(was).is_some() => return "left the team with no lead".into(),
        _ => {}
    }
    if !joined.is_empty() { return format!("put {joined} on the team"); }
    if !left.is_empty() { return format!("took {left} off the team"); }
    if let Some(m) = now.iter().find(|m| of(was, seat(m)).is_some_and(|w| role(&w) != role(m))) { return format!("gave {} the role {}", seat(m), role(m)); }
    match stand_ins(now)[..] {
        ref names if *names == stand_ins(was)[..] => "changed nothing".into(),
        [] => "named nobody to stand in".into(),
        ref names => format!("named {} to stand in", names.join(", then ")),
    }
}

/// `press`: the reader is the owner, signed in, where the team door answers him.
pub(super) fn draw(rows: &[AgentRow<'_>], project: &str, press: bool, reads: &SeatsReads<'_>, zone: &fleetd_infra::time::Zone, out: &mut String) {
    let Some(global) = reads.global.filter(|_| press) else { return };
    let read = team::home_policy(global).and_then(|policy| Ok((team::team_of(global, project, &policy)?, policy.roles)));
    // A project fleet does not know has no team to change; a team that does not read is said by the tree below.
    let Ok((now, roles)) = read else { return };
    let (v, members, said) = now.map_or_else(|| (0, Vec::new(), Map::new()), |t| (t.v, t.members, t.said));
    let open = |what: &str, more: Value| {
        let mut fixed = serde_json::json!({"name": project, "expect": v, "reason": WHY});
        if let (Some(f), Value::Object(m)) = (fixed.as_object_mut(), more) { f.extend(m); }
        form(ROUTE, &format!("team-{what}:{project}"), &fixed)
    };
    let option = |value: &str, words: &str, on: bool| format!(r#"<option value="{}"{}>{}</option>"#, esc(value), if on { " selected" } else { "" }, esc(words));
    let (mut last, mut back) = (String::new(), String::new());
    if let (Some(before), true) = (said.get("before").and_then(Value::as_array), ["by", "reason"].map(|k| said.get(k).and_then(Value::as_str)) == [Some(reads.owner), Some(WHY)]) {
        let at = local_time_html(said.get("ts").and_then(Value::as_i64).unwrap_or_default(), zone);
        last = format!("<small> · You {} at {at}</small>", esc(&did(before, &members)));
        back = format!("{}<button>Take it back</button>{END}", open("back", serde_json::json!({"take_back": true})));
    }
    let (leads, others): (Vec<&Value>, Vec<&Value>) = members.iter().partition(|m| role(m) == "lead");
    let plain = roles.iter().find(|r| *r == "builder").or_else(|| roles.iter().find(|r| *r != "lead")).map_or("", String::as_str);
    // Closed: he mostly reads this page. A press leaves it open (console.js keeps an open fold open over its refresh).
    // What he changed last stands in the line, behind the words that fold is found again by.
    let _ = write!(out, r#"<details class="tm-r"><summary>Change this team{last}</summary>{back}<div class="presses">"#);
    if !others.is_empty() {
        // One write moves both: the old lead takes the role of the new one, so the team never has two leads or none.
        let picks: String = others.iter().map(|m| {
            let moves: Vec<String> = leads.iter().map(|l| format!("{}:{}", seat(l), role(m))).chain([format!("{}:lead", seat(m))]).collect();
            option(&moves.join(","), seat(m), false)
        }).collect();
        let (first, says) = leads.first().map_or(("Nobody yet", "It leads from its next turn."), |l| (seat(l), "The old lead takes the role of the new one."));
        let _ = write!(out, r#"{}<label>Who leads<select name="role" data-as="list" required>{}{picks}</select></label><p class="sub">{says}</p><button>Make it the lead</button>{END}"#, open("lead", Value::Null), option("", first, true));
        let named = stand_ins(&members);
        let places: String = (0..named.len().max(2)).map(|i| {
            let picks: String = others.iter().map(|m| option(seat(m), seat(m), named.get(i) == Some(&seat(m)))).collect();
            format!(r#"<label>{}<select name="stand_ins.{}" data-empty>{}{picks}</select></label>"#, if i == 0 { "Who answers when the lead is out".to_owned() } else { format!("Number {}, if that one is out too", i + 1) }, i + 1, option("", "Nobody", false))
        }).collect();
        let _ = write!(out, r#"{}{places}<p class="sub">It answers for the lead and gains no right.</p><button>Save</button>{END}"#, open("stand-ins", Value::Null));
    }
    let on = |name: &str| members.iter().any(|m| seat(m).eq_ignore_ascii_case(name));
    let free: String = rows.iter().filter(|r| r.project == project && super::team::is_here(r) && !on(&r.seat) && !r.family.is_empty())
        .map(|r| option(&format!("{}:{plain}:{}", r.seat, r.family), &r.seat, false)).collect();
    if !free.is_empty() {
        let _ = write!(out, r#"{}<label>Add an agent<select name="add" data-as="list" required>{}{free}</select></label><p class="sub">It joins as a {}.</p><button>Add it</button>{END}"#, open("add", serde_json::json!({"no_lead": leads.is_empty()})), option("", "Pick one", true), esc(plain));
    }
    out.push_str("</div>");
    if !others.is_empty() { let _ = write!(out, "<p>Roles, and who to take off</p>"); }
    for m in &others {
        let _ = write!(out, r#"{}<h3>{}</h3>"#, open(&format!("member-{}", seat(m)), serde_json::json!({"no_lead": leads.is_empty()})), esc(seat(m)));
        for r in roles.iter().filter(|r| *r != "lead") {
            let _ = write!(out, r#"<button name="role" value="{}:{}" data-as="list" aria-pressed="{}">{}</button>"#, esc(seat(m)), esc(r), r == role(m), esc(r));
        }
        let _ = write!(out, r#"<button class="risky" name="remove" value="{}" data-as="list">Take off</button>{END}"#, esc(seat(m)));
    }
    out.push_str("</details>");
}
