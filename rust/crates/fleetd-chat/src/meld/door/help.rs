//! The help ask and its answer (gen3 parts/meld.py `_help`, `_advise`), and a review HOLD's class (`_hold_class_flag`, through
//! holdclass.rs): a stuck seat's one question to the seat that planned its work, as a meeting, answered once with PLAN,
//! CORRECTION or STOP.

use super::*;
use crate::holdclass;

pub(super) const HELP_ROOM: &str = "meld-0-help-lane-";

/// Every value of a repeated flag, in order (`_flags`).
fn flags(args: &mut Vec<String>, name: &str) -> Vec<String> {
    let mut out = Vec::new();
    while let Some(v) = flag(args, name) { out.push(v); }
    out
}

/// `_rescuers`: seats a later stall wake (n >= 2) invited into this epoch to take it on.
fn rescuers(room: &Room, epoch: i64) -> BTreeSet<String> {
    fn attr<'a>(e: &'a Value, k: &str) -> Option<&'a str> { e.get("attrs").and_then(|a| a.get(k)).and_then(Value::as_str) }
    let mut out = BTreeSet::new();
    let want = format!("meld:{epoch}");
    for row in room.rows.iter().filter(|r| r.get("from").and_then(Value::as_str) == Some(meeting::WAKE_SENDER)) {
        let Some(field) = crate::tags::form(row) else { continue };
        let Some(fact) = field.iter().find(|e| e.get("tag").and_then(Value::as_str) == Some("fact") && attr(e, "kind") == Some("meld-stall")) else { continue };
        let is = attr(fact, "is").unwrap_or("");
        if attr(fact, "about") == Some(want.as_str()) && !is.is_empty() && is.bytes().all(|b| b.is_ascii_digit()) && is.parse::<u64>().is_ok_and(|n| n >= 2) {
            out.extend(field.iter().filter(|e| e.get("tag").and_then(Value::as_str) == Some("ask")).filter_map(|e| attr(e, "of").map(str::to_string)));
        }
    }
    out
}

impl Door<'_> {
    /// `_hold_class_flag`: `--class` / `--hold-class`, the canonical class or None.
    pub(super) fn hold_class_flag(&self, args: &mut Vec<String>) -> R<Option<&'static str>> {
        let (c1, c2) = (flag(args, "--class"), flag(args, "--hold-class"));
        if let (Some(a), Some(b)) = (&c1, &c2) {
            if a.trim_matches(py_space).to_lowercase() != b.trim_matches(py_space).to_lowercase() {
                return Err(self.refuse("hold_class_conflict", &[kv("a", a), kv("b", b)]));
            }
        }
        let Some(raw) = c1.or(c2) else { return Ok(None) };
        match holdclass::normalize_class(Some(&raw)) {
            Err(why) => Err(refused(format!("fleet chat {}: {why}", self.via))),
            Ok(None) => Err(self.refuse("hold_class_bad", &[kv("got", crate::render::py_repr(&json!(raw)))])),
            Ok(Some(c)) => Ok(Some(c)),
        }
    }

    /// `_help`: a decision and at least two options, what it already read and how many turns it spent, as a new epoch of
    /// the lane's one help room.
    pub(super) fn help(&self, mut args: Vec<String>) -> R<Answer> {
        let (lane, decision, turns) = (flag(&mut args, "--lane").unwrap_or_default(), flag(&mut args, "--decision").unwrap_or_default(), flag(&mut args, "--turns"));
        let trimmed = |args: &mut Vec<String>, name: &str| flags(args, name).into_iter().map(|s| s.trim_matches(py_space).to_string()).filter(|s| !s.is_empty()).collect::<Vec<_>>();
        let (options, read) = (trimmed(&mut args, "--option"), trimmed(&mut args, "--read"));
        if args.len() != 1 || lane.is_empty() || decision.trim_matches(py_space).is_empty() || options.len() < 2 {
            return Err(self.refuse("help_usage", &[kv("via", &self.via), kv("n", options.len())]));
        }
        if turns.as_deref().is_some_and(|t| t.is_empty() || !t.bytes().all(|b| b.is_ascii_digit())) {
            return Err(self.refuse("help_turns", &[]));
        }
        let lane = lane.strip_prefix("refs/heads/").unwrap_or(&lane);
        let lane = lane.strip_prefix("wt/").unwrap_or(lane);
        let mut squeezed = String::new();
        for c in slug(lane).chars().take(40).map(|c| if c == '_' { '-' } else { c }) {
            if !(c == '-' && squeezed.ends_with('-')) { squeezed.push(c); }
        }
        let room = format!("{HELP_ROOM}{}", squeezed.trim_matches('-'));
        let spent = Room::read(self.store, &room)?.seeds().iter().filter(|s| s.2.contains(" ask=help")).count();
        let topic = t("help_topic", &[
            kv("lane", lane),
            kv("decision", decision.split_whitespace().collect::<Vec<_>>().join(" ")),
            kv("options", options.iter().enumerate().map(|(i, o)| format!("{}. {o}", i + 1)).collect::<Vec<_>>().join(" ")),
            kv("read", if read.is_empty() { "nothing cited".to_string() } else { read.join("; ") }),
            kv("turns", turns.unwrap_or_else(|| "unreported".into())),
        ]);
        let (_room, mut out) = self.invite(&args[0], &topic, Some(&room), None, None, Some("help"), false, false, None)?;
        out.lines.push(t("help_asked", &[kv("spent", spent + 1)]));
        Ok(out)
    }

    /// `_advise`: the planner's one answer, PLAN, CORRECTION or STOP and a few lines, as its DONE.
    pub(super) fn advise(&self, mut args: Vec<String>, body: Option<&str>) -> R<Answer> {
        let hold_cls = self.hold_class_flag(&mut args)?;
        if args.len() < 2 { return Err(self.refuse("advise_usage", &[kv("via", &self.via)])); }
        let (reference, kind) = (args[0].clone(), args[1].to_lowercase());
        let joined = args[2..].join(" ");
        let mut text = if joined.trim_matches(py_space).is_empty() { body.unwrap_or("") } else { &joined }.trim_matches(py_space).to_string();
        if !meeting::ADVICE.contains(&kind.as_str()) || text.is_empty() {
            return Err(self.refuse("advise_usage", &[kv("via", &self.via)]));
        }
        if hold_cls.is_some() && kind != "stop" {
            return Err(self.refuse("hold_class_marker", &[kv("what", format!("advise {kind}")), kv("want", "advise ... stop")]));
        }
        let (room_name, want) = room_ref(&reference, &self.via)?;
        let room = Room::read(self.store, &room_name)?;
        let (epoch, convener, seed) = room.seed(want, false);
        let help = seed.as_deref().is_some_and(|s| meeting::read_norms(s, &meeting::Norms::default()).ask.as_deref() == Some("help"));
        let (Some(epoch), Some(seed), true) = (epoch, seed, help) else {
            return Err(self.refuse("advise_not_help", &[kv("room", &room_name)]));
        };
        let mut planners = invited(&seed);
        planners.extend(rescuers(&room, epoch));
        if !has(&planners, &self.seat) {
            return Err(self.refuse("advise_not_planner", &[kv("room", &room_name), kv("seat", safe(&self.seat)), kv("invited", pinned(&planners))]));
        }
        if room.said().any(|s| s.epoch == Some(epoch) && Some(&s.from) != convener.as_ref() && meeting::advice_kind(&s.text).is_some()) {
            return Err(self.refuse("advise_again", &[kv("room", &room_name), kv("epoch", epoch)]));
        }
        if kind == "stop" && hold_cls.is_none() && holdclass::parse_hold_class(&text).is_none() {
            return Err(self.refuse("hold_class_required", &[]));
        }
        if let Some(cls) = hold_cls {
            if holdclass::parse_hold_class(&text) != Some(cls) { text = format!("class={} | {text}", cls.to_lowercase()); }
        }
        self.say(&format!("{room_name}@{epoch}"), "DONE", &format!("ADVICE: {} | {text}", kind.to_uppercase()))
    }
}
