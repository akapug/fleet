
use super::{fold, kernel, measured_key, n, text, Cfg};
use fleetd_infra::settings_until::{parse_until_value, restore_prior, same_value, RECORDS};
use serde_json::{json, Value};
use std::collections::BTreeMap;

pub(super) const EXCLUDED: &str = "switchrule.excluded_homes";
const LAST: &str = "switchrule.last_resort_homes";

/// The member key of an account word.
fn member(word: &str) -> String {
    measured_key(word.split('#').next().unwrap_or_default())
}

/// {member key: the instant `setting`'s hold on it ends, f64::MAX when nothing dates an end}.
fn words(cfg: &Cfg, setting: &str, now: f64) -> BTreeMap<String, f64> {
    let s = &cfg.settings;
    let record = s.get(RECORDS);
    let timed = record[setting].as_object()
        .filter(|r| r.get("value").is_some_and(|v| same_value(v, &s.get(setting))));
    let until = timed.and_then(|r| r.get("until")).and_then(parse_until_value).filter(|t| *t > now);
    // A word the timed write's fallback holds too stands after it.
    let stays: Vec<String> = timed.and_then(restore_prior).and_then(|v| v.as_array().cloned()).unwrap_or_default()
        .iter().filter_map(Value::as_str).map(member).collect();
    s.words(setting).iter().map(|w| member(w))
        .map(|k| { let end = until.filter(|_| !stays.contains(&k)).unwrap_or(f64::MAX); (k, end) }).collect()
}

/// `pool` and `held` are fold account rows (fold.rs `account`): the pool's, and those its hold keeps out of it.
pub(super) fn walk(cfg: &Cfg, name: &str, pool: &[Value], held: &[Value], rate: Option<f64>, now: f64, window_h: f64) -> Option<Value> {
    let (excluded, last) = (words(cfg, EXCLUDED, now), words(cfg, LAST, now));
    let key = |r: &Value| text(&r["key"]);
    let named: Vec<String> = cfg.settings.words("switchrule.fallback_order").iter().map(|w| member(w)).collect();
    let (held, theirs): (Vec<&Value>, Vec<&Value>) = held.iter()
        .partition(|r| named.contains(&key(r)) || excluded.get(&key(r)).is_some_and(|end| *end < f64::MAX));
    let mut once = std::collections::BTreeSet::new();
    let mut held = held;
    held.sort_by_key(|r| n(&r["left_pct"]).is_none());
    held.retain(|r| once.insert(key(r)));
    if held.is_empty() && !pool.iter().any(|r| last.contains_key(&key(r))) {
        return None;
    }
    let s = &cfg.settings;
    let share = s.number("capacity.mode.refill_waste_pct").unwrap_or(10.0);
    let clock = crate::clock::Clock::new(now, std::path::Path::new(&s.text("clock.zoneinfo_dir")), &s.text("clock.zone"));
    let all: Vec<(&Value, bool)> = pool.iter().map(|r| (r, false)).chain(held.iter().map(|r| (*r, true))).collect();
    let read = |r: &Value, out: bool| (out || fold::drawable(r)) && n(&r["left_pct"]).is_some() && n(&r["next_reset_at"]).is_some_and(|t| t > now);
    // A host can list one account twice, a living copy and a dead one: it is walked once, as the copy that reads.
    let mut seen = std::collections::BTreeSet::new();
    let walked: Vec<(&Value, bool)> = all.iter().copied().filter(|(r, out)| read(r, *out) && seen.insert(key(r))).collect();
    let unread: Vec<&Value> = all.iter().filter(|(r, _)| seen.insert(key(r))).map(|(r, _)| &r["label"]).collect();
    let size = |r: &Value| n(&r["size"]).unwrap_or(1.0);
    let sizes: BTreeMap<String, f64> = walked.iter().map(|(r, _)| (key(r), size(r))).collect();
    let credit: f64 = walked.iter().map(|(r, _)| n(&r["credit_pct"]).unwrap_or(0.0)).sum();
    let run = |ruled: bool, pace: f64| {
        let rows: Vec<kernel::Row> = walked.iter().map(|(r, out)| {
            let k = key(r);
            let from = excluded.get(&k).filter(|_| ruled && *out);
            let behind = last.get(&k).filter(|_| ruled);
            // Labelled by key: two masked addresses can read the same.
            (json!({"key": k, "label": k, "from": from, "last_until": behind}),
             json!({"used_pct": 100.0 - n(&r["left_pct"]).unwrap_or(0.0), "reset_at": r["next_reset_at"], "banked": null}))
        }).collect();
        kernel::forecast(&rows, &sizes, Some(pace), now, window_h, 0.0, credit, None, None, &[], &[])
    };
    // The walk lists its accounts by reset, which is also the order that loses least.
    let free = run(false, rate.unwrap_or(0.0));
    let labels: BTreeMap<String, Value> = walked.iter().map(|(r, _)| (key(r), r["label"].clone())).collect();
    let order: Vec<Value> = free["accounts"].as_array().into_iter().flatten().filter_map(|a| labels.get(&text(&a["label"])).cloned()).collect();
    let aim = n(&free["break_even_pct_per_h"]);
    let left = |w: &Value, k: &str| {
        w["accounts"].as_array().and_then(|a| a.iter().find(|a| a["label"] == k)).and_then(|a| n(&a["strand_pct"]))
    };
    let paces: Vec<Option<(Value, Value)>> = [rate, aim].iter().map(|p| p.map(|p| (run(true, p), run(false, p)))).collect();
    let until = |end: f64| (end < f64::MAX).then_some(end);
    let till = |end: f64| until(end).map_or_else(|| ", no end dated".to_owned(), |t| format!(" until {}", clock.said(t)));
    let mut waste = Vec::new();
    for (r, out) in &walked {
        let (k, label) = (key(r), &r["label"]);
        let end = if *out { excluded.get(&k) } else { last.get(&k) };
        let Some(&end) = end else { continue };
        // At each pace: what the words leave on it, where that is more than the share AND the words cost more than the share.
        let at: Vec<Option<f64>> = paces.iter().map(|p| p.as_ref().and_then(|(ruled, free)| {
            let (with, without) = (left(ruled, &k)?, left(free, &k)?);
            Some(with).filter(|w| *w > share && *w - without > share)
        })).collect();
        if at.iter().all(Option::is_none) {
            continue;
        }
        let reset = n(&r["next_reset_at"]).unwrap_or(now);
        let cause = if *out { "held" } else { "behind" };
        let ahead: Vec<&Value> = walked.iter().filter(|(o, _)| !*out && !last.contains_key(&key(o))).map(|(o, _)| &o["label"]).collect();
        let why = if *out {
            let also = last.get(&k).map_or_else(String::new, |_| format!(" and last in the order ({LAST})"));
            format!("held by {EXCLUDED}{}{also}", till(end))
        } else {
            format!("behind {} in the order ({LAST}{})", ahead.iter().filter_map(|l| l.as_str()).collect::<Vec<_>>().join(", "), till(end))
        };
        let pct = |v: Option<f64>, pace: Option<f64>, word: &str| match (v, pace) {
            (Some(v), Some(p)) => Some(format!("{v:.0}% at the {word} {p:.2}%/h")),
            _ => None,
        };
        let lost: Vec<String> = [pct(at[0], rate, "measured"), pct(at[1], aim, "mode's aim of")].into_iter().flatten().collect();
        let said = format!("{} {} left at its reset {} ({why})", label.as_str().unwrap_or("?"), lost.join(", "), clock.said(reset));
        waste.push(json!({"label": label, "key": k, "cause": cause, "left_pct": at[0], "left_pct_at_aim": at[1],
                          "reset_at": reset, "until": until(end), "behind": ahead, "said": said}));
    }
    let ruled: Vec<String> = held.iter().map(|r| key(r)).chain(pool.iter().map(&key).filter(|k| last.contains_key(k))).collect();
    let names = |v: &[&Value]| v.iter().filter_map(|l| l.as_str()).collect::<Vec<_>>().join(", ");
    let mut says = Vec::new();
    if !held.is_empty() {
        let each: Vec<String> = held.iter().map(|r| format!("{} ({EXCLUDED}{})", r["label"].as_str().unwrap_or("?"),
                                                              till(excluded.get(&key(r)).copied().unwrap_or(f64::MAX)))).collect();
        says.push(format!("held, not in the sum: {}", each.join(", ")));
    }
    let theirs: Vec<&Value> = theirs.iter().map(|r| &r["label"]).collect();
    if !theirs.is_empty() {
        says.push(format!("not this pool's ({EXCLUDED}, no end): {}", names(&theirs)));
    }
    if !unread.is_empty() {
        says.push(format!("unread, not walked: {}", names(&unread)));
    }
    if rate.is_none() {
        says.push("waste at the measured pace UNKNOWN (no measured pace)".into());
    }
    if !waste.is_empty() {
        let each: Vec<&str> = waste.iter().filter_map(|w| w["said"].as_str()).collect();
        says.push(format!("lost past capacity.mode.refill_waste_pct {share}: {}; order that loses least: {}", each.join("; "),
                          names(&order.iter().collect::<Vec<_>>())));
    }
    Some(json!({"pool": name, "ruled": ruled, "held": held.iter().map(|r| r["label"].clone()).collect::<Vec<_>>(), "not_ours": theirs, "unread": unread,
                "waste": waste, "order": order, "pct_per_h": rate, "aim_pct_per_h": aim, "says": says.join("; ")}))
}

#[cfg(test)]
mod tests {
    use super::super::{epoch_ts, produce, Histories};
    use crate::settings::Settings;
    use fleetd_infra::tail::Delta;
    use serde_json::{json, Value};
    use std::sync::{Arc, Mutex};

    const H: f64 = 3600.0;
    const NOW: f64 = 1_798_130_880.0;
    /// (login, used %, hours to its weekly reset): Sat 11 PM, Mon 8 PM, Mon 11 PM and Wed 5 AM PT.
    const ACCOUNTS: [(&str, f64, f64); 4] = [("held@example.com", 0.0, 62.2), ("base@example.org", 22.0, 107.2),
                                             ("idle@example.com", 0.0, 110.2), ("last@example.net", 0.0, 140.2)];
    const HELD_UNTIL: f64 = NOW + 27.2 * H;

    /// Today's live exclusions, none dated: two other projects' own accounts and another person's.
    const THEIRS: [&str; 3] = ["own@example.invalid", "per@example.invalid", "bot@example.invalid"];

    /// The morning's four accounts and the three others through the producer, under the settings `words`: base@ drew
    /// 3.5 %/h, `unread` has no reading since a reset.
    fn produced(tag: &str, words: Value, unread: &str) -> (std::path::PathBuf, Value) {
        let root = std::env::temp_dir().join(format!("g5-holds-{tag}-{}", std::process::id()));
        let user = root.join("home");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(".state")).unwrap();
        std::fs::create_dir_all(root.join("seats")).unwrap();
        let (mut live, mut lines) = (serde_json::Map::new(), String::new());
        for (i, (login, used, reset_h)) in ACCOUNTS.into_iter().chain(THEIRS.map(|a| (a, 0.0, 50.0))).enumerate() {
            let home = user.join("claude-homes").join(i.to_string());
            std::fs::create_dir_all(&home).unwrap();
            std::fs::write(home.join(".claude.json"), json!({"oauthAccount": {"emailAddress": login}}).to_string()).unwrap();
            let gone = login == unread;
            let reset = if gone { NOW - 5.0 * H } else { NOW + reset_h * H };
            for q in (0..=12).rev() {
                let ago = f64::from(q) * 0.25 + if gone { 30.0 } else { 0.0 };
                let drawn = if login == "base@example.org" { 3.5 * ago } else { 0.0 };
                lines += &format!("{}\n", json!({"provider": "anthropic", "account": login, "answers_as": login, "status": "allowed",
                    "tier": "Max", "probed_at": epoch_ts(NOW - ago * H),
                    "gauges": [{"label": "7d", "utilization": (used - drawn) / 100.0, "reset": reset},
                               {"label": "5h", "utilization": 0.10, "reset": NOW + 3.0 * H}]}));
            }
            if !gone {
                let label = format!("claude:{}\u{2026}@{i}", &login[..1]);
                live.insert(label, json!({"provider": "claude", "status": "ok", "active": i == 1, "updated_at": NOW, "error": null,
                    "identity_key": super::measured_key(login), "session_unopened": false, "buckets": [],
                    "windows": [{"label": "5h", "used_pct": 10.0, "reset_at": NOW + 3.0 * H, "window_min": 300.0},
                                {"label": "7d", "used_pct": used, "reset_at": reset, "window_min": 10080.0}]}));
            }
        }
        std::fs::write(root.join(".state/longtail-usage.json"),
                       json!({"v": 1, "at": NOW, "families": {}, "accounts": live}).to_string()).unwrap();
        let mut doc = json!({"capacity.pace.recent_window_s": 0, "poolfold.dry_window": "2h",
            "quota.claude_homes": user.join("claude-homes"), "quota.codex_homes": user.join("codex-homes"),
            "seats.orca_user_data": user.join("orca"), "incidents.board_owners": ["layer:tokens=pool-owner"]});
        doc.as_object_mut().unwrap().extend(words.as_object().cloned().unwrap());
        std::fs::write(root.join("settings.json"), doc.to_string()).unwrap();
        let s = Settings::from_doc(doc.as_object().cloned().unwrap());
        let mut histories = Histories::new(&s);
        histories.native.feed(&Delta { bytes: lines.into_bytes(), reset: false });
        let record = produce(&root, &user, &s, NOW, None, &mut histories);
        std::fs::write(s.path(&root, "planner.pace_record"), record.to_string()).unwrap();
        (root, record)
    }

    /// This morning: held@ out until Friday noon and last in the order, beside the three.
    fn morning() -> Value {
        let out: Vec<&str> = std::iter::once("held@example.com").chain(THEIRS).collect();
        json!({(super::EXCLUDED): out, (super::LAST): ["held@example.com"],
               "_settings_until": {(super::EXCLUDED): {"value": out, "until": HELD_UNTIL, "prior": THEIRS, "prior_present": true}}})
    }

    /// The pages the pool's owner got over two passes.
    fn pages(root: &std::path::Path) -> Vec<(String, String)> {
        let told: Arc<Mutex<Vec<(String, String)>>> = Arc::default();
        let log = Arc::clone(&told);
        let doors = crate::capexpiry::Doors {
            tell: Some(Arc::new(move |to: &str, text: &str, _: &str| {
                log.lock().unwrap().push((to.into(), text.into()));
                Ok(())
            })),
            ..crate::capexpiry::Doors::default()
        };
        for at in [NOW, NOW + 300.0] {
            crate::capexpiry::pass(root, at, &doors).expect("the pass");
        }
        let told = told.lock().unwrap();
        told.iter().filter(|t| t.1.contains("claude max pool")).cloned().collect()
    }

    fn pool(record: &Value) -> (&Value, String) {
        let pool = record["pools"].as_array().unwrap().iter().find(|p| p["name"] == "claude max pool").expect("the pool");
        (pool, crate::rooms::pool_text(&crate::rooms::room(pool, NOW, None, None)))
    }

    /// danger: money: a week of paid credit expires unused and no line or page says so.
    #[test]
    fn a_hold_that_outlives_its_reason_names_the_week_it_loses_and_pages_the_pools_owner_once() {
        let (root, record) = produced("case", morning(), "");
        let (p, line) = pool(&record);
        let walk = &p["order_walk"];
        let waste = walk["waste"].as_array().unwrap_or_else(|| panic!("no walk: {p}"));
        assert_eq!(waste.len(), 1, "{walk}");
        assert_eq!((waste[0]["label"].as_str(), waste[0]["cause"].as_str(), waste[0]["left_pct"].as_f64()),
                   (Some("h\u{2026}@example.com"), Some("held"), Some(100.0)), "{walk}");
        assert_eq!(waste[0]["until"].as_f64(), Some(HELD_UNTIL), "{walk}");
        for said in ["held by switchrule.excluded_homes until Fri 12:00 PM PST", "Sat 11:00 PM PST", "order that loses least: h\u{2026}@example.com,"] {
            assert!(line.contains(said), "{said}: {line}");
        }
        assert!(line.contains("not this pool's (switchrule.excluded_homes, no end): b\u{2026}@example.invalid"), "{line}");
        assert_eq!(walk["order"].as_array().map(Vec::len), Some(4), "{walk}");
        let pages = pages(&root);
        assert_eq!(pages.len(), 1, "{pages:?}");
        assert_eq!(pages[0].0, "pool-owner");
        assert!(!pages[0].1.contains("example.invalid"), "{pages:?}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// danger: money: a page would have the owner spend another project's or person's week.
    #[test]
    fn with_no_hold_nothing_is_added() {
        let out: Vec<&str> = THEIRS.to_vec();
        let (root, record) = produced("theirs", json!({(super::EXCLUDED): out}), "");
        let (p, line) = pool(&record);
        assert!(p["order_walk"].is_null() && !line.contains("example.invalid") && !line.contains("order that loses"), "{line}");
        assert!(pages(&root).is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// danger: money: our own account whose hold lost its end would expire unused in silence.
    #[test]
    fn an_account_the_order_names_is_ours_though_its_hold_has_no_end() {
        let (root, record) = produced("forgot", json!({(super::EXCLUDED): ["held@example.com"],
            "switchrule.fallback_order": ["held@example.com"]}), "");
        let (p, line) = pool(&record);
        assert_eq!(p["order_walk"]["waste"][0]["cause"], "held", "{line}");
        assert!(line.contains("(switchrule.excluded_homes, no end dated)"), "{line}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// danger: money: a dead copy of an account beside the living one would double the week the page names.
    #[test]
    fn an_account_listed_twice_is_walked_once() {
        let s = Settings::from_doc(json!({(super::EXCLUDED): ["held@example.com"], "switchrule.fallback_order": ["held@example.com"]})
            .as_object().cloned().unwrap());
        let living = json!({"key": super::measured_key("held@example.com"), "label": "h", "left_pct": 100.0, "next_reset_at": NOW + 60.0 * H});
        let dead = json!({"key": living["key"], "label": "h", "state": "unread"});
        let walk = super::walk(&super::super::Cfg::of(&s), "p", &[], &[dead, living.clone(), living], Some(1.0), NOW, 168.0).unwrap();
        for part in ["held", "order", "waste"] {
            assert_eq!(walk[part].as_array().map(Vec::len), Some(1), "{part}: {walk}");
        }
        assert_eq!(walk["unread"], json!([]), "{walk}");
    }

    /// danger: false-green: an unread account left out reads as a pool with nothing to lose.
    #[test]
    fn an_unread_account_is_counted_as_unread() {
        let (root, record) = produced("unread", morning(), "last@example.net");
        let (p, line) = pool(&record);
        assert_eq!(p["order_walk"]["unread"], json!(["l\u{2026}@example.net"]), "{}", p["order_walk"]);
        assert!(line.contains("unread, not walked: l\u{2026}@example.net"), "{line}");
        let _ = std::fs::remove_dir_all(&root);
    }
}
