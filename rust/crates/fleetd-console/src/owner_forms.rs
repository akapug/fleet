//! The owner's forms, each drawn on the page of its subject when the address asks for it: /work?task=ID opens that
//! task's comments on Work, /capacity?cap=NAME one agent's limit on Capacity. Each names the door's own reading it
//! needs, so a form shows what stands now and sends back the version it showed; the writes, their checks and their
//! field names are the door's, unchanged.

use crate::pages_b2::{arr_field as rows, qenc, qv, sv, val_str};
use crate::press::{form, END};
use crate::render::esc;
use serde_json::{json, Map, Value};

struct Form {
    /// The word of the address that asks for it, and the page and tab that hold it.
    key: &'static str,
    page: &'static str,
    path: &'static str,
    /// The door's reading behind it, by route; empty when the form needs none.
    read: &'static str,
    /// Whether a signed-in phone or laptop may press it too, as it could before. The others are pressed on the hub.
    device: bool,
    draw: Draw,
}

type Draw = fn(&str, &Value, &Map<String, Value>, Option<CapClock>) -> String;

const FORMS: &[Form] = &[
    Form { key: "cap", page: "capacity", path: "/capacity?tab=seats", read: "/api/owner/capacity", device: true, draw: cap },
    // One limit for every agent of one kind: the same reading and the same route, which take a family's name too.
    Form { key: "family-cap", page: "capacity", path: "/capacity?tab=seats", read: "/api/owner/capacity", device: true, draw: family_cap },
    Form { key: "declare", page: "capacity", path: "/capacity?tab=accounts", read: "/api/owner/burn/families", device: true, draw: declare },
    Form { key: "codex-reset", page: "capacity", path: "/capacity?tab=accounts", read: "/api/owner/codex-reset", device: false, draw: codex_reset },
    Form { key: "account", page: "capacity", path: "/capacity?tab=accounts", read: "/api/owner/accounts", device: false, draw: account },
    Form { key: "homes", page: "capacity", path: "/capacity?tab=accounts", read: "/api/owner/homes", device: false, draw: homes },
    Form { key: "project", page: "projects", path: "/projects", read: "", device: false, draw: project },
    Form { key: "model", page: "models", path: "/models", read: "", device: false, draw: model },
    Form { key: "proposal", page: "models", path: "/models", read: "", device: false, draw: proposal },
    Form { key: "tree", page: "models", path: "/models", read: "", device: false, draw: |_, _, _, _| String::new() },
    Form { key: "tray", page: "sessions", path: "/sessions", read: "", device: false, draw: tray },
    Form { key: "session", page: "sessions", path: "/sessions", read: "", device: false, draw: session },
    Form { key: "task", page: "work", path: "/work", read: "/api/owner/task/notes", device: false, draw: task },
    Form { key: "force", page: "work", path: "/work", read: "/api/owner/force-move", device: false, draw: force },
    Form { key: "toggle", page: "actuators", path: "/actuators", read: "/api/owner/toggle", device: false, draw: toggle },
    Form { key: "dial", page: "actuators", path: "/actuators", read: "/api/owner/friction/dial", device: false, draw: dial },
    Form { key: "modules", page: "actuators", path: "/actuators", read: "/api/owner/modules/pieces", device: false, draw: modules },
    Form { key: "piece", page: "actuators", path: "/actuators", read: "/api/owner/piece", device: false, draw: piece },
    Form { key: "skill", page: "configs", path: "/configs", read: "/api/owner/skill", device: false, draw: skill },
    Form { key: "config", page: "configs", path: "/configs", read: "/api/owner/config", device: false, draw: config },
    Form { key: "store", page: "on-you", path: "/on-you", read: "/api/owner/store/review", device: false, draw: store_review },
    Form { key: "reboot", page: "health", path: "/health", read: "/api/owner/reboot-plan", device: false, draw: reboot },
    Form { key: "break-glass", page: "landed", path: "/landed", read: "/api/owner/break-glass", device: true, draw: break_glass },
    Form { key: "furlough", page: "seats", path: "/seats", read: "/api/owner/furlough", device: false, draw: furlough },
];

/// The door's own reading of one thing, by its route and the name asked for.
pub(crate) type Reading<'a> = &'a dyn Fn(&str, &str) -> Result<Value, (u16, String)>;

/// The owner's clock a limit's end day reads in: the zone `clock.zone` names, and the instant a `YYYY-MM-DD` day ends on it (`Zone::day_end`, the moment `read_cap_word` lifts a cap word at).
pub(crate) struct CapClock { zone: fleetd_infra::time::Zone }

impl CapClock {
    pub(crate) fn new(zone: fleetd_infra::time::Zone) -> Self { Self { zone } }

    /// The instant `day` (`YYYY-MM-DD`) ends on the owner's clock: the next local midnight in [`Self::zone`]. None
    /// when the day is no date, or its end leaves years 0001-9999.
    fn day_end(&self, day: &str) -> Option<i64> {
        let (y, m, d) = fleetd_infra::time::parse_date(day)?;
        self.zone.day_end(y, m, d)
    }

    /// The moment `day` ends, said on the owner's clock: "Jan 6, 12:00 AM". None for no date, so the caller shows the
    /// word as it stands.
    fn moment(&self, day: &str) -> Option<String> {
        self.day_end(day).map(|end| crate::look::moment_in(&self.zone, end as f64))
    }
}

/// The address of the form `key` asks for, on its page.
pub(crate) fn href(key: &str, value: &str) -> String {
    let Some(f) = FORMS.iter().find(|f| f.key == key) else { return "/on-you".to_owned() };
    format!("{}{}{key}={}#form", f.path, if f.path.contains('?') { '&' } else { '?' }, qenc(value))
}

/// The same for an old address of the door, with the words its form also read.
pub(crate) fn href_of(query: &Map<String, Value>) -> Option<String> {
    // No account named is a new one; any other word without a value names nothing.
    let f = FORMS.iter().find(|f| query.contains_key(f.key) && (f.key == "account" || !qv(query, f.key).is_empty()))?;
    let mut to = href(f.key, qv(query, f.key));
    if !qv(query, "roles").is_empty() { to = to.replace("#form", &format!("&roles={}#form", qenc(qv(query, "roles")))); }
    Some(to)
}

/// The form this page's address asks for, over the rest of the page.
pub(crate) fn panel(page: &str, query: &Map<String, Value>, hub: bool, read: Reading<'_>, cap: Option<CapClock>) -> Option<String> {
    // One agent's limit opens on the Agents page too, where its helpers are read, and closes back to where he was.
    let here = |f: &&Form| query.contains_key(f.key) && (f.page == page || (page == "seats" && f.key == "cap"));
    let Some(f) = FORMS.iter().find(here) else {
        return (page == "landed").then(|| r#"<p class="sub"><a href="/landed?break-glass=1#form">Break glass</a>: put a commit live ahead of its turn.</p>"#.to_owned());
    };
    let asked = qv(query, f.key);
    let body = if !hub && !f.device {
        r#"<p class="notice">This one is pressed on the computer fleet runs on.</p>"#.to_owned()
    } else if f.read.is_empty() {
        (f.draw)(asked, &Value::Null, query, cap)
    } else {
        match read(f.read, asked) {
            Ok(now) => (f.draw)(asked, &now, query, cap),
            // A file of the release service that is not there: the path is for whoever sets it up, not for the sentence.
            Err((_, why)) if f.key == "break-glass" && why.contains("(os error 2)") => format!(r#"<p class="notice warn" title="{}">This cannot be done here: the release service is not set up.</p>"#, esc(&why)),
            Err((_, why)) => format!(r#"<p class="notice warn">It could not be opened: {}.</p>"#, esc(why.trim_end_matches('.'))),
        }
    };
    if body.is_empty() { return None; }
    let from = match qv(query, "seat") {
        _ if page == f.page => f.path.to_owned(),
        "" => "/seats".to_owned(),
        seat => format!("/seats?seat={}", qenc(seat)),
    };
    // A project's forms stand in the fold of its own page, which closes them.
    let back = if matches!(f.key, "tray" | "project") { String::new() } else { format!(r#"<p class="sub"><a class="pill" href="{}">Close</a></p>"#, esc(&from)) };
    Some(format!(r#"<section class="asked-form" id="form">{body}{back}</section>"#))
}

/// Why a reading holds nothing to draw, when it says so itself.
fn not_read(v: &Value, what: &str) -> Option<String> {
    let gone = v.get("unavailable").is_some_and(|u| u.as_bool() != Some(false) && !u.is_null()) || v.get("state").and_then(Value::as_str).is_some_and(|s| s == "unknown");
    gone.then(|| {
        let why = ["why", "reason", "unavailable"].iter().map(|k| sv(v, k)).find(|s| !s.is_empty()).unwrap_or("no reason was given");
        format!(r#"<p class="notice warn">{what} did not read: {}.</p>"#, esc(why.trim_end_matches('.')))
    })
}

const WHY: &str = r#"<label>Why<input name="because" data-else="Changed on the console" placeholder="Optional"></label>"#;

fn options(all: &[&str], now: &str) -> String {
    all.iter().map(|o| format!(r#"<option value="{0}"{1}>{0}</option>"#, esc(o), if *o == now { " selected" } else { "" })).collect()
}
fn whole(v: &Value, key: &str) -> Option<i64> { v.get(key).and_then(Value::as_i64) }
fn when(v: Option<&Value>) -> String {
    let at = v.and_then(crate::roster::epoch_secs).and_then(|t| fleetd_infra::time::UtcTimestamp::from_unix_parts(t as i64, 0));
    at.map_or_else(String::new, |t| format!(r#"<time datetime="{0}">{0}</time>"#, t.format_utc_seconds()))
}

// -- Capacity ------------------------------------------------------------------------------------------------------------

fn count(limit: Option<i64>) -> String { limit.map_or_else(|| "without a limit".to_owned(), |n| n.to_string()) }

/// An agent's number is the one its door gives now; what is set is said beside it when another rule decides.
fn cap(name: &str, now: &Value, _: &Map<String, Value>, cap: Option<CapClock>) -> String {
    let (set, (from, _)) = (whole(now, "limit"), limit_source(name, sv(now, "source")));
    let said = match (whole(now, "now"), set) {
        (run, _) if no_limit(sv(now, "source")) => {
            let most = set.map_or_else(String::new, |w| format!(" It starts at most {w} at once."));
            let holds = match (run, set) {
                (Some(n), Some(w)) if n < w => format!("Now {n}. "),
                (Some(n), Some(w)) if n > w => format!("Now {n}, by another rule. "),
                _ => String::new(),
            };
            format!("{holds}No limit is set for {name}.{most}")
        }
        (None, _) => format!("The limit is {}, from {from}. What it may run right now was not read.", count(set)),
        (Some(n), Some(limit)) if n < limit => format!("Now {n}. The limit is {limit}, from {from}; the room of its account, its pace or helpers of the others hold it lower."),
        (Some(n), Some(limit)) if n > limit => format!("Now {n}. The limit is {limit}, from {from}, and another rule stands above it."),
        (Some(n), _) => format!("Now {n}, from {from}."),
    };
    limit_form(name, now, &format!("How many helpers {} may run", esc(name)), &said, cap)
}

/// A family's number is one sum for all its agents (fleetd-planner capacity.rs `shared_word`); the other two are for each.
fn family_cap(family: &str, now: &Value, _: &Map<String, Value>, cap: Option<CapClock>) -> String {
    let (set, source) = (count(whole(now, "limit")), sv(now, "source"));
    let said = if source.starts_with("the card of") {
        format!("Now {set} for each of them, from the list of families. That number goes first: a limit set here changes nothing.")
    } else if source.starts_with("subagent_cap.default") {
        format!("No limit for all of them together is set. Now {set} for each of them, the limit set for every agent.")
    } else {
        format!("Now {set} for all of them together.")
    };
    limit_form(family, now, &format!("How many helpers all {} agents may run together", esc(family)), &said, cap)
        + r#"<p class="sub">An agent with a limit of its own keeps that one, and its helpers count here too.</p>"#
}

fn limit_form(name: &str, now: &Value, title: &str, said: &str, cap: Option<CapClock>) -> String {
    let limit = whole(now, "limit");
    let word = sv(now, "word");
    let ends = word.split(':').find_map(|c| c.strip_prefix("valid_until=").or_else(|| c.strip_prefix("until="))).unwrap_or_default();
    let unlimited = no_limit(sv(now, "source"));
    let end_word = if ends.is_empty() {
        String::new()
    } else {
        let moment = cap.as_ref().and_then(|cap| cap.moment(ends))
            .unwrap_or_else(|| ends.to_owned());
        format!(" The limit set for {} {} {}.", esc(name), if sv(now, "source").contains(word) { "holds until" } else { "stopped at" }, esc(&moment))
    };
    let out = if word.is_empty() { "" } else { r#"<button name="n" value="default" data-drop="until" formnovalidate>Take this limit out</button>"# };
    let setting = limit_source(name, sv(now, "source")).1;
    let setting = if setting.is_empty() { String::new() } else { format!(r#" title="setting {setting}""#) };
    // The first day he can pick is today on the clock a limit is lifted by, as the refusal of a past day reads it: the UTC
    // day hid today from him every evening. With no clock bound the door alone refuses a past day.
    let first = cap.as_ref().map_or_else(String::new, |cap| {
        let (y, m, d) = cap.zone.date_at(crate::owner_reads::now_epoch());
        format!(r#" min="{y:04}-{m:02}-{d:02}""#)
    });
    format!(
        r#"{}<h2>{title}</h2><p class="sub"{setting}>{}{end_word}</p><label>At most<input name="n" type="number" min="0" step="1" data-as="number" value="{}" required></label><label>Until the end of this day<input name="until" type="date"{first}></label>{WHY}<button>Set the limit</button><button name="n" value="-1" data-as="number" formnovalidate>No limit</button>{out}{END}"#,
        form("/api/owner/capacity/set", &format!("cap:{name}"), &json!({"name": name, "expected": now["version"]})),
        esc(said), limit.filter(|_| !unlimited).map_or_else(String::new, |n| n.to_string()),
    )
}

/// The word that decides is -1, "no limit". The reading gives it as the width the spawn door starts at most
/// (`subagent_cap.declared_uncapped_width`), which is not a number anyone set for this name.
fn no_limit(source: &str) -> bool {
    source.rsplit_once('(').and_then(|(_, word)| word.split_once('=')).is_some_and(|(_, n)| n.starts_with('-'))
}

fn limit_source(name: &str, source: &str) -> (String, &'static str) {
    if source.starts_with("subagent_cap.default") {
        ("the limit set for every agent".to_owned(), "subagent_cap.default")
    } else if let Some(family) = source.strip_prefix("the card of ") {
        (format!("the number of each {family} agent"), "")
    } else if let Some((family, _)) = source.strip_prefix("family ").and_then(|s| s.split_once(' ')) {
        (format!("the limit set for all {family} agents together"), "subagent_cap.by_family")
    } else if source.starts_with("subagent_cap.by_family") {
        (format!("the limit set for {name}"), "subagent_cap.by_family")
    } else {
        (source.to_owned(), "")
    }
}

fn declare(_: &str, now: &Value, _: &Map<String, Value>, _: Option<CapClock>) -> String {
    let names: Vec<&str> = rows(now, "families").iter().filter_map(Value::as_str).collect();
    format!(
        r#"{}<h2>Declare a budget</h2><p class="sub">Agents read your colour for a family beside the measured one, until it ends.</p><label>Family<select name="family">{}</select></label><label>Colour<select name="colour"><option value="YELLOW">Yellow: slow down</option><option value="ORANGE">Orange: only what matters</option><option value="RED">Red: stop</option></select></label><label>For<select name="until"><option value="24h">24 hours</option><option value="7d">7 days</option></select></label><label>Why<input name="reason" data-else="Declared on the console" placeholder="Optional"></label><button>Declare it</button>{END}"#,
        form("/api/owner/burn/declare", "declare", &json!({})), options(&names, ""),
    )
}

fn codex_reset(member: &str, now: &Value, _: &Map<String, Value>, _: Option<CapClock>) -> String {
    let left = now.get("balance").and_then(|b| whole(b, "available"));
    let label = match sv(now, "label") { "" => "this account", l => l };
    let why = sv(now, "why");
    let bank = if !why.is_empty() { why.to_owned() } else { left.map_or_else(|| "How many it has left did not read.".to_owned(), |n| format!("{n} left.")) };
    let press = if why.is_empty() && left.is_some_and(|n| n > 0) {
        format!(r#"<button data-ask="Use one weekly reset of {0} now? It cannot be taken back." data-busy="Asking…">Use one reset</button>"#, esc(label))
    } else { String::new() };
    format!(
        r#"{}<h2>Weekly reset for {}</h2><p class="sub">{} It is read again before anything is used, and no other account changes.</p>{press}{END}"#,
        form("/api/owner/codex-reset", "codex-reset", &json!({"member": member})), esc(label), esc(&bank),
    )
}

fn account(id: &str, now: &Value, _: &Map<String, Value>, _: Option<CapClock>) -> String {
    let may = now.get("editable").and_then(Value::as_bool) == Some(true);
    let row = now.get("row").unwrap_or(&Value::Null);
    let lock = if may { "" } else { " readonly" };
    let fields: String = rows(now, "fields").iter().filter_map(|f| {
        let (key, label) = (f.get(0)?.as_str()?, f.get(1)?.as_str()?);
        Some(format!(r#"<label>{}<input name="fields.{}" data-changed value="{}"{lock}></label>"#, esc(label), esc(key), esc(&row.get(key).map(val_str).unwrap_or_default())))
    }).collect();
    let revision = now.get("revision").cloned().unwrap_or(Value::Null);
    let mut fixed = json!({"action": "save", "revision": revision, "fields": {}});
    let name = if id.is_empty() { r#"<label>Short name<input name="id" required autocapitalize="off"></label>"# } else { fixed["id"] = json!(id); "" };
    let press = if may { "<button>Save</button>".to_owned() } else { format!(r#"<p class="notice">It can only be read here: {}.</p>"#, esc(sv(now, "reason").trim_end_matches('.'))) };
    let remove = if may && !id.is_empty() {
        format!(r#"{}<button class="risky" data-ask="Take {1} off the list? The account itself is not touched.">Take it off the list</button>{END}"#, form("/api/owner/accounts", "account-remove", &json!({"action": "remove", "id": id, "revision": revision})), esc(id))
    } else { String::new() };
    format!(
        r#"{}<h2>{}</h2><p class="sub">What you leave as it is stays as it is. No key or password goes here: fleet refuses one.</p>{name}{fields}{press}{END}{remove}"#,
        form("/api/owner/accounts", "account", &fixed), if id.is_empty() { "Add an account".to_owned() } else { format!("Account {}", esc(id)) },
    )
}

fn homes(_: &str, now: &Value, _: &Map<String, Value>, _: Option<CapClock>) -> String {
    let Some(all) = now.as_array() else { return not_read(now, "The sign-in folders").unwrap_or_else(|| r#"<p class="notice warn">The sign-in folders did not read.</p>"#.into()) };
    let list: String = all.iter().map(|h| {
        let on = |k: &str| h.get(k).and_then(Value::as_bool) == Some(true);
        let mut says = vec![match sv(h, "provider") { "" => "kind not known", p => p }.to_owned()];
        if !sv(h, "identity").is_empty() { says.push(sv(h, "identity").to_owned()); }
        says.push(if on("authed") { "signed in" } else { "not signed in" }.into());
        if on("archived") { says.push("archived".into()); }
        if on("default") { says.push("the default".into()); }
        let live = rows(h, "live_pids").len();
        if live > 0 { says.push(format!("{live} running")); }
        let act = |what: &str, word: &str, ask: &str| format!(r#"<button name="action" value="{what}"{}>{word}</button>"#, if ask.is_empty() { String::new() } else { format!(r#" data-ask="{}""#, esc(ask)) });
        let name = sv(h, "name");
        let acts = if h.get("broken_alias").is_some_and(|b| b.as_bool() != Some(false)) { r#"<p class="sub bad">Its link leads nowhere.</p>"#.to_owned() }
            else if on("archived") { act("unarchive", "Bring it back", "") }
            else {
                let mut acts = act("verify", "Check it", "");
                if h.get("canonical").and_then(Value::as_bool) == Some(false) { acts.push_str(&act("migrate", "Give it its proper name", &format!("Rename {name}? The old name keeps working."))); }
                if !on("default") { acts.push_str(&act("archive", "Archive it", &format!("Archive {name}? It can be brought back."))); }
                acts
            };
        format!(r#"{}<h3>{}</h3><p class="sub">{}</p>{acts}{END}"#, form("/api/owner/homes", &format!("home:{name}"), &json!({"name": name, "provider": h.get("provider").cloned().unwrap_or(Value::Null)})), esc(name), esc(&says.join(", ")))
    }).collect();
    format!(
        r#"<h2>Sign-in folders</h2><p class="sub">Fleet prepares, checks and moves the folders. Signing in is yours to do, and no key is touched here.</p><div class="presses">{list}</div>{}<h3>Prepare a new one</h3><label>For<select name="provider"><option>claude</option><option>codex</option></select></label><label>The account's email<input name="email" type="email" required autocapitalize="off"></label><button>Prepare it</button>{END}"#,
        form("/api/owner/homes", "home-new", &json!({"action": "create"})),
    )
}

// -- Projects and models -------------------------------------------------------------------------------------------------

fn project(name: &str, _: &Value, _: &Map<String, Value>, _: Option<CapClock>) -> String {
    let id = |what: &str| format!("project-{what}:{name}");
    let reason = r#"<label>Why<input name="reason" data-else="Changed on the console" placeholder="Optional"></label>"#;
    format!(
        r#"<div class="presses">{}<h3>Light</h3><p class="sub">Yours stands over the measured one until you clear it.</p><label>Colour<select name="colour"><option value="green">Green</option><option value="yellow">Yellow</option><option value="orange">Orange</option><option value="red">Red</option><option value="clear">Clear mine</option></select></label>{reason}<button>Set the light</button>{END}{}<h3>How it ships</h3><p class="sub">Gated waits for the whole check. Fast lands first and is checked after, for the hours you give it.</p><label>Mode<select name="mode"><option value="gated">Gated</option><option value="fast">Fast</option></select></label><label>Hours, for fast<input name="hours" type="number" min="0" step="any" data-as="number"></label>{WHY}<button>Save</button>{END}</div>"#,
        form("/api/owner/projects/state", &id("light"), &json!({"name": name})), form("/api/owner/ship/mode", &id("ship"), &json!({"project": name})),
    )
}

fn model(name: &str, _: &Value, _: &Map<String, Value>, _: Option<CapClock>) -> String {
    if name.is_empty() { return String::new(); }
    format!(
        r#"<h2>{}</h2><div class="presses">{}<h3>Move it</h3><p class="sub">One step up or down in use, or out of the ranking.</p>{WHY}<button name="action" value="promote">Promote</button><button name="action" value="demote">Demote</button><button name="action" value="unrank">Take its rank off</button>{END}{}<h3>Your rank</h3><label>Rank<input name="rank" type="number" step="any" data-as="number" required></label>{WHY}<button>Save the rank</button>{END}</div>"#,
        esc(name), form("/api/owner/models", &format!("model-move:{name}"), &json!({"name": name})), form("/api/owner/models", &format!("model-rank:{name}"), &json!({"action": "rank", "name": name})),
    )
}

/// `which` is [`proposal_word`]: the place in the list, and what stood there when the list was drawn.
fn proposal(which: &str, _: &Value, _: &Map<String, Value>, _: Option<CapClock>) -> String {
    let mut parts = which.splitn(4, '|');
    let (Some(Ok(index)), Some(name), Some(role), Some(at)) = (parts.next().map(str::parse::<u64>), parts.next(), parts.next(), parts.next()) else { return String::new() };
    format!(
        r#"{}<h2>{}: {}?</h2><p class="sub">It is in the list below.</p>{WHY}<button name="action" value="approve">Approve</button><button name="action" value="reject">Reject</button>{END}"#,
        form("/api/owner/models", &format!("proposal:{index}"), &json!({"index": index, "name": name, "role": role, "at": at})), esc(name), esc(role),
    )
}

pub(crate) fn proposal_word(index: usize, p: &Value) -> String {
    format!("{index}|{}|{}|{}", sv(p, "model"), sv(p, "role"), sv(p, "at"))
}

// -- Sessions ------------------------------------------------------------------------------------------------------------

fn tray(ids: &str, _: &Value, _: &Map<String, Value>, _: Option<CapClock>) -> String {
    let all: Vec<Value> = ids.split(',').filter(|s| !s.is_empty()).map(|id| json!({"session": id})).collect();
    if all.is_empty() { return String::new(); }
    let n = all.len();
    format!(
        r#"{}<h2>Open the picked sessions</h2><p class="sub">Each opens in a window of its own where it left off. The first that is refused stops the rest.</p><button data-busy="Opening…">Open {}</button>{END}"#,
        form("/api/owner/launch", "tray", &Value::Array(all)), if n == 1 { "it".to_owned() } else { format!("all {n}") },
    )
}

fn session(sid: &str, _: &Value, _: &Map<String, Value>, _: Option<CapClock>) -> String {
    let short: String = sid.chars().take(8).collect();
    format!(
        r#"<h2>Session {}</h2><div class="presses">{}<h3>Open it in another folder</h3><p class="sub">Changes the folder it opens in. What was said is not moved.</p><label>Folder<input name="cwd" placeholder="/the/full/path" required autocapitalize="off" spellcheck="false"></label><button>Save</button><button name="cwd" value="null" data-as="json" formnovalidate>Back to its own folder</button>{END}{}<h3>Make a smaller copy</h3><p class="sub">A new session you can open; this one never changes.</p><label>Keep<select name="preset"><option value="lean">Lean</option><option value="window20k">The last 20,000 tokens</option><option value="window">As many tokens as I say</option></select></label><label>Tokens<input name="tokens" type="number" min="1" step="1" data-as="number" placeholder="Only for the last choice"></label><button name="dry" value="true" data-as="json" data-busy="Counting…">Show what it would drop</button><button name="dry" value="false" data-as="json" data-busy="Copying…">Make the copy</button>{END}</div>"#,
        esc(&short), form("/api/owner/cwd", "session-folder", &json!({"sid": sid})), form("/api/owner/prune", "session-copy", &json!({"sid": sid})),
    )
}

// -- Work ----------------------------------------------------------------------------------------------------------------

fn task(id: &str, now: &Value, _: &Map<String, Value>, _: Option<CapClock>) -> String {
    let notes = not_read(now, "Its comments").unwrap_or_else(|| {
        let all = rows(now, "comments");
        if all.is_empty() { return r#"<p class="sub">No comments yet.</p>"#.into(); }
        all.iter().rev().map(|c| {
            let at = match when(c.get("ts_epoch")) { t if t.is_empty() => esc(sv(c, "ts")), t => t };
            format!(r#"<div class="note"><p class="sub"><b>{}</b> {at}</p><p>{}</p></div>"#, esc(match sv(c, "author") { "" => sv(c, "by"), a => a }), esc(sv(c, "text")))
        }).collect()
    });
    let title = sv(now, "title");
    let title = if title.is_empty() { String::new() } else { format!(r#"<p>{}</p>"#, esc(title)) };
    format!(
        r#"{}<h2>{}</h2>{}<label>Your comment<textarea name="text" rows="4" required></textarea></label><button data-busy="Posting…">Comment</button>{END}<h3>Comments, newest first</h3>{notes}"#,
        form("/api/owner/task/comment", &format!("comment:{id}"), &json!({"id": id})), esc(id), title,
    )
}

fn force(id: &str, now: &Value, _: &Map<String, Value>, _: Option<CapClock>) -> String {
    let holder = sv(now, "owner");
    format!(
        r#"{}<h2>Give {} to someone else</h2><p class="sub">Held by {}. It moves even if a check says no. Who holds it now loses it and is told, with your reason and how to undo it.</p><label>To<input name="to" placeholder="An agent's name" required autocapitalize="off"></label><label>Why<input name="reason" required></label><button data-busy="Moving…">Move it</button>{END}"#,
        form("/api/owner/force-move", &format!("force:{id}"), &json!({"row": id, "expected": now.get("owner").cloned().unwrap_or(Value::Null)})), esc(id), if holder.is_empty() { "nobody".to_owned() } else { esc(holder) },
    )
}

// -- Landed --------------------------------------------------------------------------------------------------------------

fn break_glass(_: &str, now: &Value, _: &Map<String, Value>, _: Option<CapClock>) -> String {
    let short = |v: &Value, k: &str| esc(&sv(v, k).chars().take(12).collect::<String>());
    let last = now.get("last").filter(|l| l.is_object()).map_or_else(String::new, |l| {
        let ended = match sv(l, "state") {
            "waiting" => "It is on its way.".to_owned(),
            "live" => "It went live.".to_owned(),
            "failed" => format!("It did not go live: {}.", esc(sv(l, "detail").trim_end_matches('.'))),
            _ => "It was not reached in time, so it has lapsed. Press again if it is still needed.".to_owned(),
        };
        format!(r#"<p class="notice">Last asked for: {} by {}, {}, "{}". {ended}</p>"#, short(l, "sha"), esc(sv(l, "by")), when(l.get("at")), esc(sv(l, "reason")))
    });
    let head = format!(r#"<h2>Break glass</h2><p class="sub">Puts one commit live ahead of its turn. It skips the quiet time after a land, the pause between releases and the watch on the last one. It still waits for a release already being made, for its own build, which gets no better place in the build queue, and for the {}-minute check once it is live. Live now: {}.</p>{last}"#, whole(now, "check_min").unwrap_or(0), short(now, "live"));
    let commits: String = rows(now, "commits").iter().map(|c| format!(r#"<option value="{}">{} {}</option>"#, esc(sv(c, "sha")), short(c, "sha"), esc(sv(c, "what")))).collect();
    if now.get("off").and_then(Value::as_bool) == Some(true) { return format!(r#"{head}<p class="notice warn">Automatic releases are switched off, so nothing would pick it up.</p>"#); }
    if commits.is_empty() { return format!(r#"{head}<p class="sub">Main holds nothing newer.</p>"#); }
    format!(
        r#"{}{head}<label>Commit, newest first<select name="sha">{commits}</select></label><label>Why<input name="reason" required maxlength="200"></label><button class="risky" data-busy="Asking…">Break glass</button>{END}"#,
        form("/api/owner/break-glass", "break-glass", &json!({})),
    )
}

// -- Switches ------------------------------------------------------------------------------------------------------------

fn toggle(name: &str, now: &Value, _: &Map<String, Value>, _: Option<CapClock>) -> String {
    let t = now.get("toggles").and_then(|t| t.get(name)).unwrap_or(&Value::Null);
    if t.is_null() || sv(t, "status") == "UNKNOWN" { return format!(r#"<p class="notice warn">{} did not read, so it is neither on nor off here.</p>"#, esc(name)); }
    let on = t.get("enabled").and_then(Value::as_bool) == Some(true);
    format!(
        r#"{}<h2>{} is {}</h2>{WHY}<button>{}</button>{END}"#,
        form("/api/owner/toggle", &format!("toggle:{name}"), &json!({"name": name, "action": if on { "off" } else { "on" }, "expected": on})), esc(name), if on { "on" } else { "off" }, if on { "Turn it off" } else { "Turn it on" },
    )
}

fn dial(_: &str, now: &Value, _: &Map<String, Value>, _: Option<CapClock>) -> String {
    let n = |k: &str| whole(now, k).map_or_else(String::new, |n| n.to_string());
    let by = if now.get("authored").and_then(Value::as_bool) == Some(true) { format!("set by {}", esc(sv(now, "by"))) } else { "as it ships".into() };
    let problem = match sv(now, "problem") { "" => String::new(), p => format!(r#"<p class="notice warn">{}</p>"#, esc(p)) };
    format!(
        r#"{}<h2>Refusals before an agent is told</h2><p class="sub">Now {}, {by}.</p>{problem}<label>Tell it after<input name="value" type="number" min="{}" max="{}" step="1" data-as="number" value="{}" required></label><button>Save</button>{END}"#,
        form("/api/owner/friction/dial", "dial", &json!({"expected": now.get("value").cloned().unwrap_or(Value::Null)})), n("value"), n("min"), n("max"), n("value"),
    )
}

fn modules(_: &str, now: &Value, _: &Map<String, Value>, _: Option<CapClock>) -> String {
    if let Some(why) = not_read(now, "The parts of fleet") { return why; }
    let run = now.get("loo").unwrap_or(&Value::Null);
    let active = sv(run, "state") == "active";
    let idle = if active { " disabled" } else { "" };
    // A guard that is on is pressed on the Guards page; one switched off here still shows, so that he can put it back.
    let pieces: String = rows(now, "pieces").iter().filter(|c| c.get("guard").and_then(Value::as_bool) != Some(true) || sv(c, "state") == "off").map(|c| {
        let (id, state) = (sv(c, "id"), sv(c, "state"));
        let act = if c.get("core").and_then(Value::as_bool) == Some(true) { r#"<p class="sub">Always on.</p>"#.to_owned() }
            else if c.get("switchable").and_then(Value::as_bool) == Some(true) { format!("<button{idle}>{}</button>", if state == "on" { "Turn it off" } else { "Turn it on" }) }
            else { format!(r#"<p class="sub">{}</p>"#, esc(sv(c, "why"))) };
        format!(r#"{}<h3>{} <small>{}</small></h3><p class="sub">{}</p>{act}{END}"#, form("/api/owner/modules/switch", &format!("part:{id}"), &json!({"piece": id, "state": if state == "on" { "off" } else { "on" }, "expected": state})), esc(id), esc(if state.is_empty() { "not read" } else { state }), esc(sv(c, "summary")))
    }).collect();
    let mut names: Vec<&String> = now.get("presets").and_then(Value::as_object).map(|m| m.keys().collect()).unwrap_or_default();
    names.sort();
    let sets: String = names.iter().map(|n| format!(r#"<button name="name" value="{0}" data-ask="Switch every part to the set {0}?"{idle}>{0}</button>"#, esc(n))).collect();
    let presets = if sets.is_empty() { String::new() } else { format!(r#"{}<h3>Whole sets</h3>{sets}{END}"#, form("/api/owner/modules/preset", "part-set", &json!({}))) };
    let trial = if active {
        let (id, step) = (run.get("run").cloned().unwrap_or(Value::Null), run.get("step").cloned().unwrap_or(Value::Null));
        let results: String = rows(now, "results").iter().filter_map(Value::as_str).map(|r| format!(r#"<button name="result" value="{0}">{0}</button>"#, esc(r))).collect();
        format!(
            r#"{}<h3>A trial is running</h3><p class="sub">Step {}: one part is off at a time.</p><label>What this step cost or broke<input name="note" placeholder="Optional"></label>{results}{END}{}<button name="action" value="next">Next step</button><button name="action" value="stop" class="risky">Stop, and put everything back</button>{END}"#,
            form("/api/owner/modules/loo", "trial-note", &json!({"action": "record", "run": id, "step": step})), esc(&val_str(&step)), form("/api/owner/modules/loo", "trial-step", &json!({"run": id, "step": step})),
        )
    } else {
        let modes: Vec<&str> = rows(now, "modes").iter().filter_map(Value::as_str).collect();
        format!(r#"{}<h3>Find out what a part is worth</h3><p class="sub">Turns the parts that are on off, one at a time.</p><label>How<select name="mode">{}</select></label><button data-ask="Start the trial over every part that is on now?">Start a trial</button>{END}"#, form("/api/owner/modules/loo", "trial", &json!({"action": "start"})), options(&modes, ""))
    };
    format!(r#"<h2>The parts of fleet</h2><div class="presses">{presets}{trial}</div><div class="presses">{pieces}</div>"#)
}

fn piece(name: &str, now: &Value, _: &Map<String, Value>, _: Option<CapClock>) -> String {
    let on = now.get("installed").and_then(Value::as_bool) == Some(true);
    let plan: String = rows(now, "plan").iter().map(|l| format!("<li>{}</li>", esc(&val_str(l)))).collect();
    let refused = sv(now, "refused");
    let press = if !refused.is_empty() { format!(r#"<p class="notice warn">{}</p>"#, esc(refused)) } else { format!(r#"{WHY}<button{}>{}</button>"#, if on { r#" class="risky""# } else { "" }, if on { "Uninstall it" } else { "Put it back" }) };
    format!(
        r#"{}<h2>{} is {}</h2><p class="sub">{}</p>{}{press}{END}"#,
        form("/api/owner/piece", &format!("piece:{name}"), &json!({"name": name, "action": if on { "uninstall" } else { "restore" }})), esc(name), if on { "installed" } else { "not installed" }, esc(sv(now, "doc")), if plan.is_empty() { String::new() } else { format!("<ul>{plan}</ul>") },
    )
}

// -- Skills and files ----------------------------------------------------------------------------------------------------

fn skill(_: &str, now: &Value, _: &Map<String, Value>, _: Option<CapClock>) -> String {
    let (off, name) = (now.get("disabled").and_then(Value::as_bool) == Some(true), sv(now, "name"));
    let head = format!(r#"<h2>{} is {}</h2><p class="sub">In {}.</p>"#, esc(name), if off { "off" } else { "on" }, esc(sv(now, "home")));
    if now.get("release").is_some_and(|r| r.as_bool() != Some(false) && !r.is_null()) { return format!(r#"{head}<p class="notice">It ships with fleet, so it changes with a release, not here.</p>"#); }
    format!(
        r#"{}{head}<button name="action" value="toggle">{}</button><button name="action" value="take-out" class="risky" data-ask="Take {} out? It goes into its folder's trash and is not deleted.">Take it out</button>{END}"#,
        form("/api/owner/skill", "skill", &json!({"path": now.get("path").cloned().unwrap_or(Value::Null)})), if off { "Turn it on" } else { "Turn it off" }, esc(name),
    )
}

fn config(path: &str, now: &Value, _: &Map<String, Value>, _: Option<CapClock>) -> String {
    let may = now.get("editable").and_then(Value::as_bool) == Some(true);
    let revision = now.get("revision").cloned().unwrap_or(Value::Null);
    let says = if may { "The old file is kept first, the new one is checked, then it is saved in one step.".to_owned() } else { format!("It can only be read here: {}.", sv(now, "reason").trim_end_matches('.')) };
    let backs: String = rows(now, "backups").iter().filter(|_| may).map(|b| {
        let at = sv(b, "at");
        format!(r#"{}<button data-ask="Put back the file of {1}? What is there now is kept first.">Put back {1}</button>{END}"#, form("/api/owner/config/restore", &format!("back:{at}"), &json!({"backup": b.get("backup").cloned().unwrap_or(Value::Null), "path": path, "revision": revision})), esc(at))
    }).collect();
    format!(
        r#"{}<h2>{}</h2><p class="sub">{}</p><label>The file<textarea class="code" name="content" rows="20" data-raw data-empty spellcheck="false" autocapitalize="off"{}>
{}</textarea></label>{}{END}{}"#,
        form("/api/owner/config", "config", &json!({"path": path, "revision": revision})), esc(path), esc(&says), if may { "" } else { " readonly" }, esc(sv(now, "content")),
        if may { "<button>Save</button>" } else { "" }, if backs.is_empty() { String::new() } else { format!("<h3>Kept files</h3>{backs}") },
    )
}

// -- Rules, notes, the next restart, resting groups ----------------------------------------------------------------------

fn store_review(_: &str, now: &Value, _: &Map<String, Value>, _: Option<CapClock>) -> String {
    if let Some(why) = not_read(now, "The rules waiting for you") { return why; }
    let all = rows(now, "entries");
    let list: String = all.iter().map(|e| {
        let (id, kind) = (sv(e, "id"), e.get("type").cloned().unwrap_or(Value::Null));
        let by = match sv(e, "xrev_by") { "" => String::new(), b => format!(", read by {}", esc(b)) };
        format!(
            r#"<div class="note"><h3>{}</h3><p>{}</p><p class="sub">For {}{by}</p>{}<button>Approve</button>{END}{}<label>Why not<input name="reason" data-else="Rejected on the console" placeholder="Optional"></label><button>Reject</button>{END}</div>"#,
            esc(id), esc(sv(e, "statement")), esc(match sv(e, "scope") { "" | "global" => "every agent", s => s }),
            form("/api/owner/store/confirm", &format!("rule-yes:{id}"), &json!({"id": id, "type": kind})), form("/api/owner/store/reject", &format!("rule-no:{id}"), &json!({"id": id, "type": kind})),
        )
    }).collect();
    format!(r#"<h2>Rules waiting for you</h2><p class="sub">{}</p>{list}"#, if all.is_empty() { "None." } else { "An approved rule holds for every agent it names from then on." })
}

fn reboot(_: &str, now: &Value, query: &Map<String, Value>, _: Option<CapClock>) -> String {
    let plan = now.get("plan").unwrap_or(&Value::Null);
    let saved = sv(plan, "preset");
    let pick = match qv(query, "preset") { "" if !saved.is_empty() => saved, "" => sv(now, "default_preset"), p => p };
    let chips: String = rows(now, "presets").iter().map(|p| {
        let id = sv(p, "id");
        format!(r#"<a class="pill{}" href="/health?reboot=1&amp;preset={}#form">{}</a>"#, if id == pick { " ok" } else { "" }, qenc(id), esc(sv(p, "label")))
    }).collect();
    let fills = now.get("fills").and_then(|f| f.get(pick)).unwrap_or(&Value::Null);
    let seats: String = rows(now, "seats").iter().map(|r| {
        let seat = sv(r, "seat");
        let kept = if saved == pick { plan.get("seats").map_or("", |s| sv(s, seat)) } else { "" };
        let choice = [kept, sv(fills, seat), sv(r, "choice")].into_iter().find(|c| !c.is_empty()).unwrap_or("");
        let words = options(&["resume", "idle", "down"], choice).replace(">resume<", ">comes back and goes on<").replace(">idle<", ">comes back and waits<").replace(">down<", ">stays down<");
        format!(r#"<label>{} <small>{}, {}</small><select name="seats.{}">{words}</select></label>"#, esc(seat), esc(match sv(r, "project") { "" => "no project", p => p }), esc(sv(r, "state")), esc(seat))
    }).collect();
    let notes: Vec<&str> = rows(now, "notes").iter().filter_map(Value::as_str).collect();
    // A closed fold, so the pills and the press stand on one screen; a select inside a closed fold is still sent.
    let folded = format!(r#"<details class="fold"><summary>Choose for each agent <small>{}</small></summary><div class="presses">{seats}</div></details>"#, rows(now, "seats").len());
    format!(
        r#"<h2>What happens at the next restart</h2><p class="sub">{} {}</p><div class="chips">{chips}</div>{}{folded}<button>Save the plan</button>{END}{}<button>Forget the plan</button>{END}"#,
        esc(sv(now, "next")), esc(&notes.join(" ")), form("/api/owner/reboot-plan", "reboot", &json!({"action": "save", "preset": pick, "seats": {}})), form("/api/owner/reboot-plan", "reboot-clear", &json!({"action": "clear"})),
    )
}

fn furlough(_: &str, now: &Value, _: &Map<String, Value>, _: Option<CapClock>) -> String {
    if let Some(why) = not_read(now, "Who is at rest") { return why; }
    let seats = rows(now, "seats");
    let list: String = seats.iter().map(|s| {
        let until = match when(s.get("until")) { t if t.is_empty() => match s.get("until").map(val_str).unwrap_or_default() { u if u.is_empty() => "you call it back".to_owned(), u => esc(&u) }, t => t };
        format!("<li><b>{}</b> until {until}. {}</li>", esc(sv(s, "seat")), esc(sv(s, "because")))
    }).collect();
    let groups: String = rows(now, "epochs").iter().filter(|e| e.get("live").and_then(Value::as_bool) == Some(true) && e.get("woken_at").is_none_or(|w| w.is_null() || w.as_str() == Some(""))).map(|e| {
        let names: Vec<&str> = rows(e, "members").iter().filter_map(Value::as_str).collect();
        format!(r#"{}<h3>{}</h3><p class="sub">{}</p><button data-ask="Wake everyone in this group now?" data-busy="Waking…">Wake this group</button>{END}"#, form("/api/owner/furlough/recall", &format!("recall:{}", sv(e, "epoch")), &json!({"epoch": e.get("epoch").cloned().unwrap_or(Value::Null)})), esc(match sv(e, "because") { "" => "A resting group", b => b }), esc(&names.join(", ")))
    }).collect();
    format!(r#"<h2>Agents sent to rest</h2>{}{groups}"#, if list.is_empty() && groups.is_empty() { r#"<p class="sub">None.</p>"#.to_owned() } else { format!("<ul>{list}</ul>") })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open(page: &str, query: Value, reading: Value) -> String {
        open_cap(page, query, reading, None)
    }

    fn open_cap(page: &str, query: Value, reading: Value, cap: Option<CapClock>) -> String {
        panel(page, query.as_object().unwrap(), true, &|_, _| Ok(reading.clone()), cap).unwrap_or_default()
    }

    /// Every word of the address the door's two pages answered to has a form here, on a page the console serves.
    #[test]
    fn every_form_of_the_old_door_has_a_page() {
        let old = ["project", "model", "proposal", "tree", "cap", "declare", "tray", "piece", "skill", "account", "config", "toggle", "force", "dial", "reboot", "furlough", "task", "store", "modules", "homes", "session", "codex-reset"];
        for key in old {
            let f = FORMS.iter().find(|f| f.key == key).unwrap_or_else(|| panic!("{key} has no page"));
            let page = crate::registry::page_by_key(f.page).unwrap_or_else(|| panic!("{key}: {} is no page", f.page));
            assert_eq!(page.path, f.path.split('?').next().unwrap(), "{key}");
            assert!(href(key, "a b").ends_with(&format!("{key}=a%20b#form")), "{}", href(key, "a b"));
        }
        assert_eq!(FORMS.len(), old.len() + 2, "and Break glass and one limit for a kind of agent, which that door never had");
    }

    #[test]
    fn a_form_shows_what_stands_now_and_sends_back_the_version_it_showed() {
        let html = open("capacity", json!({"cap": "seat-a"}), json!({"name": "seat-a", "limit": 3, "now": 3, "source": "the default", "word": null}));
        assert!(html.contains(r#"value="3""#) && html.contains("Now 3, from the default"), "{html}");
        let html = open("capacity", json!({"cap": "seat-a"}), json!({"limit": 1, "now": 1, "source": "subagent_cap.default=1"}));
        assert!(html.contains(r#"title="setting subagent_cap.default">Now 1, from the limit set for every agent."#) && !html.contains("default=1"), "{html}");
        assert!(!html.contains("(UTC)"), "the day's end is said on his clock: {html}");
        let html = open("work", json!({"force": "task/1"}), json!({"row": "task/1", "owner": "seat-a"}));
        assert!(html.contains("Held by seat-a") && html.contains("&quot;expected&quot;:&quot;seat-a&quot;"), "{html}");
        let html = open("configs", json!({"config": "/x/y"}), json!({"editable": true, "content": "</textarea><script>", "revision": "r1", "backups": []}));
        assert!(!html.contains("<script>") && html.contains("&quot;revision&quot;:&quot;r1&quot;"), "{html}");
        let la = fleetd_infra::time::Zone::load(std::path::Path::new("/usr/share/zoneinfo"), "America/Los_Angeles").expect("zoneinfo");
        let html = open_cap("capacity", json!({"cap": "seat-a"}), json!({"name": "seat-a", "limit": 3, "now": 3, "source": "seat-a=3:valid_until=2026-01-05", "word": "seat-a=3:valid_until=2026-01-05"}), Some(CapClock::new(la)));
        assert!(html.contains("holds until Jan 6, 12:00 AM"), "the day's end is named on his clock, not the UTC day: {html}");
        assert!(!html.contains("Jan 5, 4:00 PM"), "the UTC day's end must not be said: {html}");
    }

    #[test]
    fn what_did_not_read_says_so_and_a_phone_is_not_shown_what_it_may_not_press() {
        assert!(open("on-you", json!({"store": "1"}), json!({"unavailable": true, "why": "store dir unreadable"})).contains("did not read: store dir unreadable"));
        let refused = panel("work", json!({"task": "task/9"}).as_object().unwrap(), true, &|_, _| Err((404, "task/9 does not exist".into())), None).unwrap();
        assert!(refused.contains("could not be opened: task/9 does not exist") && !refused.contains("<form"), "{refused}");
        let phone = |key: &str, page: &str| panel(page, json!({key: "x"}).as_object().unwrap(), false, &|path, _| { assert_eq!(path, "/api/owner/capacity", "nothing else is read for a phone"); Ok(json!({"limit": 1})) }, None).unwrap();
        assert!(phone("cap", "capacity").contains("<form"));
        assert!(!phone("config", "configs").contains("<form"));
        assert!(panel("work", &Map::new(), true, &|_, _| panic!("nothing was asked"), None).is_none());
    }
}
