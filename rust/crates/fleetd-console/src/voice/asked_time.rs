//! The time a question is about, on his own clock.

use fleetd_chat::render::Row;
use fleetd_chat::store::ChatStore;
use fleetd_infra::time::{days_from_civil, parse_ts_epoch, Zone};
use serde_json::Value;
use std::path::Path;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

/// The time his question is about, on his own clock (`clock.zone`). Each row a look-up gives carries its day, hour
/// and age, so that a row of last week is never told as the news of last night.
#[derive(Clone)]
pub(crate) struct AskedTime {
    zone: Arc<Zone>,
    now: i64,
    pub(super) since: i64,
    /// The span in his words: "last night".
    pub(super) span: std::borrow::Cow<'static, str>,
    /// How many hours back, when he named them: a count is then of these and of no others.
    pub(super) hours: Option<i64>,
    /// Whether he named it himself. Without a word of his the last day counts as now.
    pub(super) named: bool,
    /// He asked for counts: every project's is then told, not only the two busiest.
    pub(super) every_project: bool,
    /// He asked for the last or newest thing: it is told by its time, not by its weight.
    pub(super) newest: bool,
}

/// The hours of "the last 12 hours", "past twenty-four hours", "half a day", "last day"; none named: None.
fn asked_hours(words: &str) -> Option<i64> {
    if words.contains(" half a day ") {
        return Some(12);
    }
    if words.contains(" last day ") || words.contains(" past day ") {
        return Some(24);
    }
    let words: Vec<&str> = words.split_whitespace().collect();
    words.iter().enumerate().filter(|(_, w)| matches!(**w, "last" | "past")).find_map(|(at, _)| {
        let rest = &words[at + 1..];
        let end = rest.iter().take(3).position(|w| matches!(*w, "hour" | "hours"))?;
        if end == 0 {
            return (rest[0] == "hour").then_some(1);
        }
        number(&rest[..end].concat())
    })
    // "12h", as he or the model writes it short.
    .or_else(|| words.iter().find_map(|w| number(w.strip_suffix('h')?)))
}

/// "since 9 pm", "since 930", "since noon": the last time the clock stood there, and how it is said.
fn asked_since(words: &str, zone: &Zone, now: i64) -> Option<(i64, String)> {
    let mut rest = words.split_whitespace().skip_while(|w| *w != "since").skip(1);
    let (word, next) = (rest.next()?, rest.next().unwrap_or(""));
    let digits: String = word.chars().take_while(char::is_ascii_digit).collect();
    let half = [&word[digits.len()..], next].into_iter().find(|w| matches!(*w, "am" | "pm"));
    let (hour, minute) = match word {
        "noon" => (12, 0),
        "midnight" => (0, 0),
        _ => {
            let n: i64 = digits.parse().ok()?;
            if digits.len() > 2 { (n / 100, n % 100) } else { (n, 0) }
        }
    };
    if hour > 23 || minute > 59 {
        return None;
    }
    // Without "am" or "pm" it is the later of the two that has passed.
    let hours = match half {
        Some("am") => vec![hour % 12],
        Some("pm") => vec![hour % 12 + 12],
        None if (1..=12).contains(&hour) && word != "noon" => vec![hour % 12, hour % 12 + 12],
        _ => vec![hour],
    };
    let (y, m, d) = zone.date_at(now);
    let midnight = zone.wall_to_utc(days_from_civil(y, m, d) * 86_400);
    let at = hours.into_iter().map(|h| midnight + h * 3600 + minute * 60).map(|at| if at > now { at - 86_400 } else { at }).max()?;
    Some((at, format!("since {}", zone.clock_12h(at))))
}

/// What stands where a project's name goes, without the span written around it: "all 12h" -> "all".
pub(super) fn without_span(raw: &str) -> String {
    const SPAN: &[&str] = &[
        "in", "over", "during", "for", "of", "the", "past", "last", "since", "hour", "hours", "hr", "hrs", "day", "half", "a", "today",
        "tonight", "overnight", "yesterday", "night", "morning", "afternoon", "evening", "this", "week", "am", "pm", "noon", "midnight", "or", "so",
    ];
    let spans = |word: &&str| {
        let word = crate::voice::text::normalize_sentence(word);
        let digits = word.trim_start_matches(|c: char| c.is_ascii_digit());
        SPAN.contains(&word.as_str()) || number(&word).is_some() || (digits.len() < word.len() && matches!(digits, "" | "h" | "hr" | "hrs" | "am" | "pm"))
    };
    let words: Vec<&str> = raw.split_whitespace().collect();
    let from = words.iter().position(|w| !spans(w)).unwrap_or(words.len());
    let to = words.iter().rposition(|w| !spans(w)).map_or(from, |at| at + 1);
    words[from..to].join(" ")
}

/// One to forty-eight, in figures or in words ("fortyeight": the hyphen is gone by now).
fn number(word: &str) -> Option<i64> {
    const ONES: [&str; 19] = ["one", "two", "three", "four", "five", "six", "seven", "eight", "nine", "ten", "eleven", "twelve", "thirteen", "fourteen", "fifteen", "sixteen", "seventeen", "eighteen", "nineteen"];
    let one = |w: &str| ONES.iter().position(|o| *o == w).map(|at| at as i64 + 1);
    let tens = [("twenty", 20), ("thirty", 30), ("forty", 40)].iter().find_map(|(ten, n)| {
        let rest = word.strip_prefix(ten)?;
        if rest.is_empty() { Some(*n) } else { one(rest).filter(|o| *o < 10).map(|o| n + o) }
    });
    word.parse().ok().or_else(|| one(word)).or(tens).filter(|n| (1..=48).contains(n))
}

/// Words that only say when: they find no row.
pub(super) const TIME_WORDS: &[&str] = &["overnight", "tonight", "night", "today", "yesterday", "morning", "afternoon", "evening", "now", "currently", "recent", "recently", "latest", "last"];

impl AskedTime {
    pub(crate) fn of(store: &ChatStore, asked: &str) -> Self {
        let name = fleetd_chat::settings::Settings::new(store.settings_root()).foreign("clock.zone").and_then(|v| v.as_str().map(|s| s.trim().to_owned()));
        let name = name.filter(|n| !n.is_empty()).unwrap_or_else(|| "America/Los_Angeles".to_owned());
        let zone = Zone::load(Path::new("/usr/share/zoneinfo"), &name).unwrap_or_else(|_| Zone::local());
        Self::at(zone, now_epoch_s() as i64, asked)
    }

    fn at(zone: Zone, now: i64, asked: &str) -> Self {
        let words = format!(" {} ", crate::voice::text::normalize_sentence(asked));
        let says = |any: &[&str]| any.iter().any(|w| words.contains(&format!(" {w} ")));
        let (y, m, d) = zone.date_at(now);
        let midnight = zone.wall_to_utc(days_from_civil(y, m, d) * 86_400);
        // An evening begins at five; before noon "tonight" is the one just past.
        let evening = |days_ago: i64| midnight - days_ago * 86_400 + 17 * 3600;
        if let Some(hours) = asked_hours(&words) {
            let span = if hours == 1 { "the last hour".into() } else { format!("the last {hours} hours").into() };
            return Self { zone: Arc::new(zone), now, since: now - hours * 3600, span, hours: Some(hours), named: true, every_project: false, newest: false };
        }
        if let Some((since, span)) = asked_since(&words, &zone, now) {
            return Self { zone: Arc::new(zone), now, since, span: span.into(), hours: None, named: true, every_project: false, newest: false };
        }
        let (since, span) = if says(&["overnight", "last night"]) {
            (evening(1), "last night")
        } else if says(&["tonight"]) {
            (evening(i64::from(now < midnight + 12 * 3600)).min(now - 6 * 3600), "tonight")
        } else if says(&["yesterday"]) {
            (midnight - 86_400, "yesterday or today")
        } else if says(&["this morning", "this afternoon", "today"]) {
            (midnight, "today")
        } else if says(&["right now", "currently", "at the moment"]) {
            (now - 12 * 3600, "the last hours")
        } else if says(&["this week", "last week", "past week", "last few days", "monday", "tuesday", "wednesday", "thursday", "friday", "saturday", "sunday"]) {
            (midnight - 13 * 86_400, "the last two weeks")
        } else if says(&["ever"]) {
            (0, "any day")
        } else {
            return Self { zone: Arc::new(zone), now, since: now - 86_400, span: "the last day".into(), hours: None, named: false, every_project: false, newest: false };
        };
        Self { zone: Arc::new(zone), now, since, span: span.into(), hours: None, named: true, every_project: false, newest: false }
    }

    pub(crate) fn now_said(&self) -> String {
        self.told(self.now).trim_end_matches(", just now").to_owned()
    }

    pub(crate) fn told(&self, at: i64) -> String {
        const DAYS: [&str; 7] = ["Thursday", "Friday", "Saturday", "Sunday", "Monday", "Tuesday", "Wednesday"];
        const COUNTS: [&str; 11] = ["no", "one", "two", "three", "four", "five", "six", "seven", "eight", "nine", "ten"];
        let (y, m, d) = self.zone.date_at(at);
        let old = |n: i64, unit: &str| {
            let count = usize::try_from(n).ok().and_then(|n| COUNTS.get(n)).map_or_else(|| n.to_string(), |c| (*c).to_owned());
            format!("{count} {unit}{} old", if n == 1 { "" } else { "s" })
        };
        let age = match (self.now - at).max(0) {
            s if s < 60 => "just now".to_owned(),
            s if s < 3600 => old(s / 60, "minute"),
            s if s < 86_400 => old(s / 3600, "hour"),
            s => old(s / 86_400, "day"),
        };
        let day = DAYS[days_from_civil(y, m, d).rem_euclid(7) as usize];
        format!("{day} {m}-{d:02}, {}, {age}", self.zone.clock_12h(at))
    }

    /// What stands before a row of the time `at`: its day and age, and OLD when it is from before the time he asks about.
    pub(super) fn before_row(&self, at: Option<i64>) -> String {
        match at {
            Some(at) if at < self.since => format!("[OLD: {}] ", self.told(at)),
            Some(at) => format!("[{}] ", self.told(at)),
            None => "[its time is not known] ".to_owned(),
        }
    }
}

pub(super) fn row_time(row: &Row) -> Option<i64> {
    row.get("ts").and_then(Value::as_str).and_then(parse_ts_epoch).map(|t| t as i64)
}

/// The time of a status line, as [`AskedTime::before_row`] takes it.
pub(super) fn status_time(status: &Value) -> Option<i64> {
    status.get("at").and_then(Value::as_f64).filter(|at| *at > 0.0).map(|at| at as i64)
}

/// The time of a look-up: a span he named in this sentence wins over one the model wrote.
pub(crate) fn asked_time(store: &ChatStore, asked: &str, written: &str) -> AskedTime {
    let mut time = Some(AskedTime::of(store, asked)).filter(|t| t.named).unwrap_or_else(|| AskedTime::of(store, written));
    let said = format!(" {} ", crate::voice::text::normalize_sentence(asked));
    const LAST: &[&str] = &[" latest ", " newest ", " most recent ", " last thing ", " last one ", " last landing ", " landed last ", " the last to land "];
    time.newest = LAST.iter().any(|w| said.contains(w));
    time.every_project = [" how many ", " count ", " counts ", " numbers ", " each project ", " per project "].iter().any(|w| said.contains(w));
    time
}

pub(super) fn now_epoch_s() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64())
}
