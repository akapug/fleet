
use crate::bodies::{keep_record, read_record};
use serde_json::{json, Value};
use std::path::Path;

const RECORD: &str = "climb-news.json";

/// Both of the last two readings gave back more than half of the way from start to best.
fn lost(c: &Value) -> bool {
    let (Some(start), Some(best), Some([.., a, b])) = (c["start"]["value"].as_f64(), c["best"]["value"].as_f64(), c["curve"].as_array().map(Vec::as_slice)) else { return false };
    let half = (start + best) / 2.0;
    start != best && [a, b].iter().all(|p| p[1].as_f64().is_some_and(|v| if c["better"] == "less" { v > half } else { v < half }))
}

/// One look. A climb seen for the first time is only noted. While `hold`, news waits; a push not taken is tried in an hour.
pub(crate) fn look(global: &Path, push: &dyn Fn(&str, &str, &str) -> bool, hold: bool, now: f64) -> Vec<String> {
    let path = global.join(".state").join(RECORD);
    let (climbs, mut kept) = match (read_record(&global.parent().unwrap_or(global).join("climbs/climbs.json")), read_record(&path)) {
        (Ok(Some(Value::Array(climbs))), Ok(kept)) => (climbs, kept.unwrap_or_else(|| json!({}))),
        (Ok(None), _) => return Vec::new(),
        _ => return vec![format!("the climbs or {RECORD} did not read")],
    };
    if kept["asked"].as_f64().is_some_and(|at| now - at < 3600.0) {
        return Vec::new();
    }
    let mut whys = Vec::new();
    for c in &climbs {
        let (Some(id), Some(name)) = (c["id"].as_str(), c["name"].as_str()) else { continue };
        let is = if lost(c) { "lost" } else if c["state"] == "goal" { "goal" } else { "" };
        let said = kept["said"][id].as_str().map(str::to_owned);
        // A goal stays said until a loss was; a loss, until the number is better again.
        if said.as_deref() == Some(is) || said.as_deref() == Some("goal") && is.is_empty() {
            continue;
        }
        if said.is_some() && !is.is_empty() && c["tell"] == "owner" {
            if hold {
                continue;
            }
            let (title, body) = if is == "goal" {
                ("Goal reached", format!("{name}, {} {}, goal {}", c["now"]["value"], c["unit"].as_str().unwrap_or_default(), c["goals"][0]["value"]))
            } else {
                ("Gain lost", format!("{name}, back at {} from best {}", c["now"]["value"], c["best"]["value"]))
            };
            let body = c["say"][is].as_str().map_or(body, str::to_owned);
            if !push(title, &body, &format!("/climbs#climb-{id}")) {
                kept["asked"] = json!(now);
                whys.push(format!("the owner's push about {id} was not taken"));
                break;
            }
        }
        kept["said"][id] = json!(is);
    }
    whys.extend(keep_record(&path, &kept).err().map(|e| format!("{RECORD} not written ({e})")));
    whys
}

#[cfg(test)]
mod tests {
    use super::*;

    // danger: reached-people: without this test, his phone rings over and over for one climb, or for what was already so
    #[test]
    fn a_climb_that_reaches_its_goal_and_falls_back_is_said_twice_and_no_more() {
        let root = std::env::temp_dir().join(format!("climbnews-{}", std::process::id()));
        let global = root.join("_global");
        std::fs::create_dir_all(root.join("climbs")).unwrap();
        std::fs::create_dir_all(global.join(".state")).unwrap();
        let heard = std::cell::RefCell::new(Vec::new());
        let push = |title: &str, body: &str, page: &str| { heard.borrow_mut().push(format!("{title}: {body} {page}")); true };
        let read = |state: &str, values: &[f64]| {
            let climb = |id: &str, state: &str, values: &[f64]| json!({"id": id, "name": id, "tell": if id == "quiet" { "lead" } else { "owner" }, "say": {"lost": "A landing costs more again"}, "unit": "core-hours", "better": "less", "state": state, "goals": [{"value": 0.5}],
                "start": {"value": 2.0}, "best": {"value": 0.48}, "now": {"value": values.last()}, "curve": values.iter().map(|v| json!(["", v])).collect::<Vec<_>>()});
            std::fs::write(root.join("climbs/climbs.json"), json!([climb("hours", state, values), climb("quiet", state, values), climb("old-news", "goal", &[0.48])]).to_string()).unwrap();
            assert!(look(&global, &push, false, 0.0).is_empty());
        };
        read("climbing", &[2.0]);
        assert!(heard.borrow().is_empty(), "nothing at the first look");
        for values in [&[2.0, 0.48][..], &[2.0, 0.48], &[0.48, 1.6], &[1.6, 1.7], &[1.7, 1.8]] {
            read(if values.last() == Some(&0.48) { "goal" } else { "climbing" }, values);
        }
        std::fs::remove_dir_all(&root).unwrap();
        assert_eq!(*heard.borrow(), ["Goal reached: hours, 0.48 core-hours, goal 0.5 /climbs#climb-hours", "Gain lost: A landing costs more again /climbs#climb-hours"]);
    }
}
