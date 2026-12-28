//! What a seat's role DOES, read from one keyed setting ([`KEY`]) by one resolver ([`Traits`]): whether its boot brief arms
//! the goal loop and how often, whether the review reroute may pick it, which posture lines its brief carries, whether the
//! lead's tick offers it a waiting row, whether the board may propose moving its held rows to its peers. A new kind
//! of seat is a row of that setting, never a branch here or a list of seat names.
//!
//! BEHAVIOUR ONLY. What a role may do (seats.role_grants, a team's lead, the `lead` marker a start stamps) is read from the
//! seat's record by its own readers and never through this module: no row here gives or takes a right, and a seat's
//! `as:<role>` borrows that role's behaviour while its record, and so its rights, stay as they are. [`PERMISSION`] is the one
//! trait near a right, and it can only narrow what the fleet's own setting says.
//!
//! A row is `<who>=<trait>:<value>[,<trait>:<value>]`, `<who>` a role word, `seat:<seat>` for one seat, or `*` for every
//! role with no row. The first of these that names a trait answers it: the seat's row, its role's row, `*`, then the
//! trait's own default ([`TRAITS`], the row the catalog ships).

use serde_json::Value;

/// The one keyed words setting of role behaviour.
pub const KEY: &str = "seats.role_traits";
/// A seat's own row starts with this (as `project:<project>=` does in seats.name_families).
const SEAT: &str = "seat:";
/// The row every role with none of its own reads.
const ANY: &str = "*";
/// In a seat's row only: the role whose row it behaves by, in place of its recorded one.
const AS: &str = "as";

pub const GOAL_LOOP: &str = "goal_loop";
pub const GOAL_PERIOD: &str = "goal_period";
pub const REVIEWS: &str = "reviews";
pub const BRIEF: &str = "brief";
pub const OFFERS: &str = "offers";
pub const EFFORT: &str = "effort";
pub const HAND_OFF: &str = "hand_off";

/// The permission mode of a Claude start ([`crate::startmode`]): the one trait beside a right, so it only narrows the fleet's
/// own `seat.launch_permission_mode`; a start refuses one that gives more.
pub const PERMISSION: &str = "permission";

/// Valid Claude Code `--effort` levels (`claude --help`).
pub const EFFORT_LEVELS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];

/// Whether `level` is a valid Claude Code effort level.
pub fn valid_effort(level: &str) -> bool {
    EFFORT_LEVELS.contains(&level)
}

/// Every trait, the values it takes (none listed: a period, `90m`) and its default.
pub const TRAITS: [(&str, &[&str], &str); 8] = [
    (GOAL_LOOP, &["on", "off"], "off"),
    (GOAL_PERIOD, &[], "2h"),
    (REVIEWS, &["on", "off"], "on"),
    (BRIEF, &["pm", "worker"], "pm"),
    (OFFERS, &["on", "off"], "on"),
    (EFFORT, &EFFORT_LEVELS, "high"),
    (HAND_OFF, &["on", "off"], "on"),
    (PERMISSION, &crate::startmode::WORDS, crate::startmode::FLEET),
];

/// The settings these rows replaced. A settings file that still holds one is read through [`carried`].
pub const REPLACED: [&str; 5] = ["goals.refresh_roles", "goals.refresh_period_seats", "goals.refresh_period", "chat.review_reroute_skip", "runnext.pair_skip_seats"];

fn label(s: &str) -> bool {
    !s.is_empty() && s.len() <= 128 && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn period(s: &str) -> bool {
    s.len() <= 8 && s.strip_suffix(['s', 'm', 'h', 'd']).is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) && n.bytes().any(|b| b != b'0'))
}

fn takes(name: &str, value: &str) -> bool {
    TRAITS.iter().any(|(t, values, _)| *t == name && if values.is_empty() { period(value) } else { values.contains(&value) })
}

/// Why `row` is no row of [`KEY`], or None. `<who>=` alone is one: it takes that word's row out of the list beneath it.
pub fn row_error(row: &str) -> Option<String> {
    let Some((who, does)) = row.split_once('=') else { return Some("the row names no role or seat (`<role>=<trait>:<value>`)".into()) };
    let (who, does) = (who.trim(), does.trim());
    let seat = who.strip_prefix(SEAT);
    if who != ANY && !label(seat.unwrap_or(who)) {
        return Some(format!("{who:?} is no role word, seat:<seat> or *"));
    }
    if does.is_empty() { return None; }
    let mut seen: Vec<&str> = Vec::new();
    for word in does.split(',').map(str::trim) {
        let (name, value) = word.split_once(':').unwrap_or((word, ""));
        if seen.contains(&name) { return Some(format!("{name} is named twice")); }
        seen.push(name);
        if name == AS {
            if seat.is_none() { return Some("as:<role> belongs in a seat's own row".into()); }
            if !label(value) { return Some(format!("{value:?} is no role word")); }
        } else if !takes(name, value) {
            let known = TRAITS.iter().map(|(t, v, _)| format!("{t}:{}", if v.is_empty() { "<N>s|m|h|d".to_owned() } else { v.join("|") })).collect::<Vec<_>>();
            return Some(format!("{word:?} is none of {}, as:<role>", known.join(", ")));
        }
    }
    None
}

/// Merge rows of [`KEY`] (`<who>=<trait>:<value>[,...]`) by `<who>` (case-insensitive) and per trait:
/// a `<who>=` row removes `<who>` from the merged list; a non-empty `<who>=...` row merges its `<trait>:<value>`
/// pairs onto any matching `<who>` row already present (preserving traits from `base` that `over` does not name,
/// and letting `over` win on traits it names, including `as:<role>`). Duplicate `<who>` rows (including mixed
/// case) within `base` or `over` are folded in order so later rows override earlier ones per trait.
pub fn merge_rows(base: &[String], over: &[String]) -> Vec<String> {
    enum Entry {
        Row { who: String, traits: Vec<(String, Option<String>)> },
        Raw(String),
    }

    let parse_traits = |does: &str| -> Vec<(String, Option<String>)> {
        does.split(',')
            .map(str::trim)
            .filter(|w| !w.is_empty())
            .map(|w| match w.split_once(':') {
                Some((t, v)) => (t.to_owned(), Some(v.to_owned())),
                None => (w.to_owned(), None),
            })
            .collect()
    };

    let mut out: Vec<Entry> = Vec::new();
    let fold = |out: &mut Vec<Entry>, row: &str| {
        let Some((who, does)) = row.split_once('=').map(|(w, d)| (w.trim(), d.trim())).filter(|(w, _)| !w.is_empty()) else {
            if !out.iter().any(|e| matches!(e, Entry::Raw(s) if s == row)) {
                out.push(Entry::Raw(row.to_owned()));
            }
            return;
        };
        if does.is_empty() {
            out.retain(|e| !matches!(e, Entry::Row { who: w, .. } if w.eq_ignore_ascii_case(who)));
            return;
        }
        let incoming = parse_traits(does);
        if let Some(Entry::Row { traits, .. }) = out.iter_mut().find(|e| matches!(e, Entry::Row { who: w, .. } if w.eq_ignore_ascii_case(who))) {
            for (name, val) in incoming {
                if let Some((_, existing)) = traits.iter_mut().find(|(t, _)| *t == name) {
                    *existing = val;
                } else {
                    traits.push((name, val));
                }
            }
        } else {
            let mut traits: Vec<(String, Option<String>)> = Vec::new();
            for (name, val) in incoming {
                if let Some((_, existing)) = traits.iter_mut().find(|(t, _)| *t == name) {
                    *existing = val;
                } else {
                    traits.push((name, val));
                }
            }
            out.push(Entry::Row { who: who.to_owned(), traits });
        }
    };

    for row in base {
        fold(&mut out, row);
    }
    for row in over {
        fold(&mut out, row);
    }

    out.into_iter()
        .map(|e| match e {
            Entry::Raw(s) => s,
            Entry::Row { who, traits } => {
                let does = traits
                    .into_iter()
                    .map(|(t, v)| match v {
                        Some(v) => format!("{t}:{v}"),
                        None => t,
                    })
                    .collect::<Vec<_>>()
                    .join(",");
                format!("{who}={does}")
            }
        })
        .collect()
}

/// One trait's answer: its value and what decided it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Said {
    pub value: String,
    pub why: String,
}

impl Said {
    pub fn on(&self) -> bool { self.value == "on" }
}

impl std::fmt::Display for Said {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { write!(f, "{}: {}", self.value, self.why) }
}

/// What one seat does: the rows that speak of it, over the role its record names.
#[derive(Clone, Debug)]
pub struct Traits {
    /// The role it behaves by: its row's `as`, else the recorded one, trimmed and lowercased. None: neither names one.
    pub role: Option<String>,
    /// Its own row, its role's, and `*`, each None when the setting has none.
    rows: [Option<Vec<(String, String)>>; 3],
    borrowed: bool,
}

impl Traits {
    /// `rows` as the setting resolves (shipped rows under the host's, by word). `recorded` is the record's role.
    pub fn new(rows: &[String], seat: &str, recorded: Option<&str>) -> Traits {
        let row = |who: &str| -> Option<Vec<(String, String)>> {
            let mut out: Option<Vec<(String, String)>> = None;
            for (_, does) in rows.iter().filter_map(|r| r.split_once('=')).filter(|(w, _)| w.trim().eq_ignore_ascii_case(who)) {
                let does = does.trim();
                if does.is_empty() {
                    out = None;
                    continue;
                }
                let acc = out.get_or_insert_with(Vec::new);
                for (t, v) in does.split(',').filter_map(|w| w.trim().split_once(':')) {
                    if let Some((_, existing)) = acc.iter_mut().find(|(k, _)| k == t) {
                        *existing = v.to_owned();
                    } else {
                        acc.push((t.to_owned(), v.to_owned()));
                    }
                }
            }
            out
        };
        let word = |r: &str| Some(r.trim().to_lowercase()).filter(|r| !r.is_empty());
        let own = row(&format!("{SEAT}{}", seat.trim()));
        let borrows = own.as_ref().and_then(|o| o.iter().rfind(|(t, _)| t == AS)).and_then(|(_, r)| word(r));
        let borrowed = borrows.is_some();
        let role = borrows.or_else(|| recorded.and_then(word));
        let by_role = role.as_deref().and_then(row);
        Traits { role, rows: [own, by_role, row(ANY)], borrowed }
    }

    pub fn get(&self, name: &str) -> Said {
        let named = |at: usize| self.rows[at].as_ref().and_then(|r| r.iter().find(|(t, v)| t == name && takes(t, v))).map(|(_, v)| v.clone());
        if let Some(value) = named(0) { return Said { value, why: "the seat's own row".into() }; }
        let role = self.role.as_deref().unwrap_or("");
        if let Some(value) = named(1) {
            return Said { value, why: format!("role {role}{}", if self.borrowed { ", by the seat's own row" } else { "" }) };
        }
        let value = named(2).or_else(|| TRAITS.iter().find(|(t, ..)| *t == name).map(|(.., d)| (*d).to_owned())).unwrap_or_default();
        Said { value, why: match (&self.role, &self.rows[1]) {
            (None, _) => "the default, no role recorded".into(),
            (Some(role), None) => format!("the default, role {role} has no row"),
            (Some(role), Some(_)) => format!("the default, role {role}'s row does not name {name}"),
        } }
    }

    pub fn on(&self, name: &str) -> bool { self.get(name).on() }
}

/// The rows a settings file's [`REPLACED`] keys amount to, so each seat does what they told it until they leave the file.
/// `get` is the file's own value of a key at the read's instant: a timed value still ends when its clock says. Only
/// `goals.refresh_roles` naming `lead` meant every role but worker, a seat with no role included. Rows for a value the
/// grammar cannot say are left out.
pub fn carried(get: &dyn Fn(&str) -> Option<Value>) -> Vec<String> {
    let words = |key: &str| -> Option<Vec<String>> {
        Some(get(key)?.as_array()?.iter().filter_map(Value::as_str).map(|w| w.trim().to_owned()).filter(|w| !w.is_empty()).collect())
    };
    let [roles, periods, base, skip, unpaired] = REPLACED;
    let (roles, periods) = (words(roles), words(periods).unwrap_or_default());
    let mut every = get(base).and_then(|v| v.as_str().map(str::to_owned));
    let mut rows: Vec<(String, Vec<String>)> = Vec::new();
    fn put(rows: &mut Vec<(String, Vec<String>)>, who: String, does: String) {
        match rows.iter_mut().find(|(w, _)| *w == who) { Some((_, d)) => d.push(does), None => rows.push((who, vec![does])) }
    }
    let on = |yes: bool| format!("{GOAL_LOOP}:{}", if yes { "on" } else { "off" });
    if let Some(roles) = &roles {
        let (lead, worker) = (roles.iter().any(|r| r == "lead"), roles.iter().any(|r| r == "worker"));
        put(&mut rows, ANY.into(), on(lead));
        if worker != lead { put(&mut rows, "worker".into(), on(worker)); }
    }
    let mut seats: Vec<(String, String)> = Vec::new();
    for (who, p) in periods.iter().filter_map(|w| w.split_once('=')).map(|(w, p)| (w.trim(), p.trim().to_owned())) {
        if p.is_empty() || who.is_empty() { continue; }
        if who == ANY { every = Some(p); continue; }
        let who = who.to_lowercase();
        seats.retain(|(s, _)| *s != who);
        seats.push((who, p));
    }
    if let Some(p) = every.filter(|p| takes(GOAL_PERIOD, p)) { put(&mut rows, ANY.into(), format!("{GOAL_PERIOD}:{p}")); }
    for (seat, p) in seats.into_iter().filter(|(_, p)| takes(GOAL_PERIOD, p)) { put(&mut rows, format!("{SEAT}{seat}"), format!("{GOAL_PERIOD}:{p}")); }
    for (list, name) in [(skip, REVIEWS), (unpaired, OFFERS)] {
        let seats: std::collections::BTreeSet<String> = words(list).unwrap_or_default().iter().map(|s| s.to_lowercase()).collect();
        for seat in seats { put(&mut rows, format!("{SEAT}{seat}"), format!("{name}:off")); }
    }
    rows.into_iter().map(|(who, does)| format!("{who}={}", does.join(","))).filter(|r| row_error(r).is_none()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn rows(r: &[&str]) -> Vec<String> { r.iter().map(|s| (*s).to_owned()).collect() }

    /// The owner's sentence as a test: what a role does is a setting, never a code change. `front-door` stands in no
    /// source file; one row gives it its behaviour.
    #[test]
    fn a_role_word_only_a_setting_names_gets_its_behaviour() {
        let set = rows(&["*=goal_loop:on,goal_period:6h", "front-door=goal_loop:off,reviews:off,brief:worker"]);
        let t = Traits::new(&set, "s", Some("Front-Door"));
        assert_eq!(t.get(GOAL_LOOP).to_string(), "off: role front-door");
        assert_eq!((t.get(REVIEWS).value.as_str(), t.get(BRIEF).value.as_str()), ("off", "worker"));
        assert_eq!(t.get(GOAL_PERIOD), Said { value: "6h".into(), why: "the default, role front-door's row does not name goal_period".into() });
    }

    #[test]
    fn a_seat_row_beats_its_role_and_an_unknown_role_reads_the_default_and_says_so() {
        let set = rows(&["*=reviews:on", "expert=reviews:off", "seat:a=reviews:on"]);
        assert_eq!(Traits::new(&set, "A", Some("expert")).get(REVIEWS).to_string(), "on: the seat's own row");
        assert_eq!(Traits::new(&set, "b", Some("expert")).get(REVIEWS).to_string(), "off: role expert");
        assert_eq!(Traits::new(&set, "b", Some("piper")).get(REVIEWS).to_string(), "on: the default, role piper has no row");
        assert_eq!(Traits::new(&set, "b", None).get(REVIEWS).to_string(), "on: the default, no role recorded");
        // No rows at all, or a value no trait takes: the trait's own default.
        assert_eq!(Traits::new(&rows(&["expert=reviews:perhaps"]), "b", Some("expert")).get(REVIEWS).value, "on");
    }

    #[test]
    fn a_seat_borrows_a_roles_behaviour_with_as() {
        let set = rows(&["front-door=reviews:off", "seat:a=as:front-door,goal_loop:on"]);
        let t = Traits::new(&set, "a", Some("lead"));
        assert_eq!(t.get(REVIEWS).to_string(), "off: role front-door, by the seat's own row");
        assert!(t.on(GOAL_LOOP));
    }

    #[test]
    fn later_matching_row_with_different_case_overrides_earlier_per_trait_and_empty_removes() {
        let set = rows(&[
            "*=goal_loop:off,reviews:on,offers:on",
            "seat:carol=reviews:off,offers:off,as:worker",
            "seat:Carol=reviews:on,as:front-door",
            "front-door=goal_loop:on",
        ]);
        let t = Traits::new(&set, "carol", Some("lead"));
        assert!(t.on(REVIEWS), "later mixed-case row must override reviews");
        assert!(!t.on(OFFERS), "earlier trait not named by later row must stand");
        assert_eq!(t.role.as_deref(), Some("front-door"), "later as:<role> must win");
        assert!(t.on(GOAL_LOOP), "borrowed role from later as:<role> must apply");

        let cleared = rows(&["*=reviews:on", "seat:carol=reviews:off", "seat:Carol="]);
        let t_cleared = Traits::new(&cleared, "carol", Some("lead"));
        assert!(t_cleared.on(REVIEWS), "later empty row must clear earlier row");
        assert_ne!(t_cleared.get(REVIEWS).why, "the seat's own row");
    }

    #[test]
    fn a_row_that_says_nothing_known_is_refused_by_name() {
        for good in ["*=goal_loop:on", "front-door=reviews:off,goal_period:90m", "seat:a.b-2=as:guest", "guest="] {
            assert_eq!(row_error(good), None, "{good}");
        }
        for (bad, why) in [("guest", "names no role"), ("guest=review:off", "is none of"), ("guest=reviews:no", "is none of"),
            ("guest=goal_period:0h", "is none of"), ("guest=as:lead", "seat's own row"), ("guest=reviews:on,reviews:off", "twice"),
            ("a b=reviews:on", "no role word"), ("seat:=reviews:on", "no role word")] {
            assert!(row_error(bad).is_some_and(|w| w.contains(why)), "{bad}: {:?}", row_error(bad));
        }
    }

    fn old(file: &Value, seat: &str, role: Option<&str>) -> (Option<String>, bool, bool) {
        let list = |k: &str| file[k].as_array().cloned().unwrap_or_default().iter().filter_map(Value::as_str).map(str::to_owned).collect::<Vec<_>>();
        let launch = if role == Some("worker") { "worker" } else { "lead" };
        let of = |who: &str| list("goals.refresh_period_seats").iter().filter_map(|w| w.split_once('=')).filter(|(w, _)| *w == who).map(|(_, p)| p.to_owned()).next_back();
        let period = of(seat).or_else(|| of("*")).unwrap_or_else(|| file["goals.refresh_period"].as_str().unwrap_or("2h").to_owned());
        (list("goals.refresh_roles").iter().any(|r| r == launch).then_some(period), !list("chat.review_reroute_skip").iter().any(|s| s.eq_ignore_ascii_case(seat)),
            !list("runnext.pair_skip_seats").iter().any(|s| s == seat))
    }

    #[test]
    fn the_replaced_lists_carry_over_and_no_seat_changes() {
        let mut seen = 0;
        for roles in [None, Some(json!([])), Some(json!(["lead"])), Some(json!(["worker"])), Some(json!(["lead", "worker"]))] {
            for periods in [None, Some(json!(["a=1h", "*=6h"])), Some(json!(["a=1h", "a=3h", "b=45m"]))] {
                for base in [None, Some(json!("4h"))] {
                    for (skip, unpaired) in [(None, None), (Some(json!([])), Some(json!([]))), (Some(json!(["B", "c"])), None),
                        (Some(json!(["B", "c"])), Some(json!(["b", "a", "b"])))] {
                        let mut file = serde_json::Map::new();
                        for (k, v) in REPLACED.iter().zip([&roles, &periods, &base, &skip, &unpaired]) {
                            if let Some(v) = v { file.insert((*k).to_owned(), v.clone()); }
                        }
                        let carry = carried(&|k| file.get(k).cloned());
                        let shipped = TRAITS.iter().map(|(t, _, d)| format!("{t}:{d}")).collect::<Vec<_>>().join(",");
                        let set = merge_rows(&[format!("*={shipped}")], &carry);
                        let file = Value::Object(file);
                        for seat in ["a", "b", "c", "d"] {
                            for role in [None, Some("lead"), Some("worker"), Some("expert")] {
                                let t = Traits::new(&set, seat, role);
                                let new = (t.on(GOAL_LOOP).then(|| t.get(GOAL_PERIOD).value), t.on(REVIEWS), t.on(OFFERS));
                                assert_eq!(new, old(&file, seat, role), "{seat} as {role:?} under {file} carried as {carry:?}");
                                assert_eq!(t.get(BRIEF).value, "pm");
                                seen += 1;
                            }
                        }
                    }
                }
            }
        }
        assert_eq!(seen, 5 * 3 * 2 * 4 * 16);
    }

    #[test]
    fn merge_rows_merges_per_trait_case_insensitively_and_handles_tombstones_and_as() {
        let base = rows(&[
            "*=goal_loop:on,goal_period:6h,reviews:on,brief:pm,offers:on",
            "seat:carol=reviews:off,offers:off",
            "seat:a=as:worker,goal_period:1h",
        ]);
        let over = rows(&[
            "*=brief:worker",
            "seat:Carol=reviews:on",
            "seat:A=as:front-door",
        ]);
        let merged = merge_rows(&base, &over);
        assert_eq!(
            merged,
            rows(&[
                "*=goal_loop:on,goal_period:6h,reviews:on,brief:worker,offers:on",
                "seat:carol=reviews:on,offers:off",
                "seat:a=as:front-door,goal_period:1h",
            ])
        );

        // Case-insensitive tombstone removes base row.
        assert_eq!(
            merge_rows(&rows(&["*=reviews:on", "seat:carol=reviews:off"]), &rows(&["seat:Carol="])),
            rows(&["*=reviews:on"])
        );

        // Duplicate mixed-case rows inside `over` fold in order (including tombstone before/after).
        assert_eq!(
            merge_rows(&rows(&["*=reviews:on"]), &rows(&["seat:Carol=reviews:off", "seat:carol=goal_period:1h"])),
            rows(&["*=reviews:on", "seat:Carol=reviews:off,goal_period:1h"])
        );
        assert_eq!(
            merge_rows(&rows(&["seat:carol=reviews:off,offers:off"]), &rows(&["seat:Carol=", "seat:carol=goal_period:1h"])),
            rows(&["seat:carol=goal_period:1h"])
        );
        assert_eq!(
            merge_rows(&rows(&["seat:carol=reviews:off"]), &rows(&["seat:carol=goal_period:1h", "seat:Carol="])),
            Vec::<String>::new()
        );
    }
}
