//! What the model knows before he speaks: the status, what waits for him, and who does what.

use super::call_record::TurnSource;
use super::heard::{CallKey, Heard};
use super::projects::spoken_project_name;
use super::settings::FrontConfig;
use super::text::{clip_chars, is_noise_text, read_json_bounded, single_line};
use super::tone::Tone;
use fleetd_chat::render::{truthy, Row};
use fleetd_chat::store::ChatStore;
use fleetd_infra::filecache::read_bounded;
use serde_json::{Map, Value};
use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

/// Live briefing soft char budget (Contract §2b: under 1,500 tokens).
const TALK_BRIEFING_MAX_CHARS: usize = 4800;

/// Max bytes read from `loop.md` so an oversized file never stalls a voice turn.
const LOOP_MD_MAX_BYTES: u64 = 64 * 1024;

/// Maximum seats included in the dynamic routing table prompt block.
const MAX_ROUTING_TABLE_SEATS: usize = 24;

/// TTL for in-memory live briefing snapshots so rapid voice turns avoid redundant reads.
pub(crate) const BRIEFING_CACHE_TTL: Duration = Duration::from_secs(15);

/// Live operational briefing injected into the voice front on every turn so it can answer status,
/// what-is-X, and who-is-doing-Y questions directly in 1-3 spoken sentences.
#[derive(Clone, Debug, Default)]
pub struct LiveBriefing {
    pub stack_top: Vec<String>,
    pub capacity_load: String,
    pub open_directives: Vec<String>,
    pub top_p0_tasks: Vec<String>,
    /// What landed on main in the last hour and day, by project.
    pub landings: Vec<String>,
    /// How each project is, in the sentence its lead wrote of it (`fleet projects say`).
    pub project_headlines: Vec<String>,
    /// The titles of what waits for him, newest first, each with whether it is a question ([`crate::decisions::DecisionStore::waiting_titles`]); None
    /// when it could not be read.
    pub waiting: Option<Vec<(bool, String)>>,
}

/// The briefing's line on what he is needed for: how many, and the newest five.
pub(crate) fn waiting_line(waiting: Option<&[(bool, String)]>, named: &dyn Fn(&str) -> bool) -> String {
    let (known, waiting) = match waiting {
        Some(titles) => {
            let (known, new): (Vec<_>, Vec<_>) = titles.iter().cloned().partition(|(_, title)| named(title));
            (known, Some(new))
        }
        None => (Vec::new(), None),
    };
    if !known.is_empty() {
        let new = waiting.as_deref().filter(|new| !new.is_empty()).map_or_else(|| "nothing new\n".to_owned(), |new| waiting_line(Some(new), &|_| false).replacen("WAITING FOR THE OWNER: ", "", 1));
        let known: Vec<&str> = known.iter().map(|(_, title)| title.as_str()).collect();
        return format!("WAITING FOR THE OWNER: {new}He heard these from you earlier in this call and has them: {}. Do not bring them up again, by name or by number. Only when he himself asks what waits for him or what he has to do, name them.\n", known.join("; "));
    }
    let waiting = waiting.as_deref();
    let by_hand = |titles: &[(bool, String)]| {
        let to_do: Vec<&str> = titles.iter().take(WAITING_NAMED).filter(|(question, _)| !question).map(|(_, title)| title.as_str()).collect();
        if to_do.is_empty() || titles.iter().all(|(question, _)| !question) { String::new() } else { format!(". Of these a thing to do, not a question: {}", to_do.join("; ")) }
    };
    let said = match waiting {
        None => "could not be read, and no look-up reads it: say you cannot tell".to_owned(),
        Some([]) => "none (read just now)".to_owned(),
        Some(titles) if titles.len() <= WAITING_NAMED => {
            let named: Vec<&str> = titles.iter().map(|(_, title)| title.as_str()).collect();
            format!("{}, newest first: {}{}", waiting_kinds(titles), named.join("; "), by_hand(titles))
        }
        // The front model counts badly: how many, and the three to name, are worked out here.
        Some(titles) => {
            let named: Vec<&str> = titles.iter().take(WAITING_NAMED).map(|(_, title)| title.as_str()).collect();
            let (said, others) = named.split_at(WAITING_SAID);
            format!("{}, newest first. Say that there are {} in all and name these three: {}. That is the whole answer, no @ line. Only if he asks for the others: {}{}", waiting_kinds(titles), titles.len(), said.join("; "), others.join("; "), by_hand(titles))
        }
    };
    format!("WAITING FOR THE OWNER: {said}\n")
}

/// How many are questions and how many are not: he asks for either alone.
fn waiting_kinds(titles: &[(bool, String)]) -> String {
    let asked = titles.iter().filter(|(question, _)| *question).count();
    crate::decisions::asked_and_to_do(asked, titles.len() - asked)
}

/// What waits for him, said to him in our own words: no model is asked.
pub(super) fn waiting_answer(waiting: Option<&[(bool, String)]>) -> String {
    match waiting {
        None => "I can not tell right now what waits for you.".to_owned(),
        Some([]) => "Nothing is waiting for you.".to_owned(),
        Some(titles) => {
            let all = titles.len() <= WAITING_NAMED;
            let named: Vec<&str> = titles.iter().take(if all { WAITING_NAMED } else { WAITING_SAID }).map(|(_, title)| title.trim_end_matches(['.', ' '])).collect();
            let head = if all { "" } else { " The first three." };
            format!("Waiting for you: {}.{head} {}.", waiting_kinds(titles), named.join(". "))
        }
    }
}

const WAITING_NAMED: usize = 5;
const WAITING_SAID: usize = 3;

/// Compact live status digest passed to the fast front model on each voice turn.
#[derive(Clone, Debug, Default)]
pub(crate) struct LiveDigest {
    pub loop_now: String,
    pub lead_headlines: Vec<String>,
    pub briefing: LiveBriefing,
    pub routing_table: Vec<String>,
    pub ask_id: String,
    /// Which way the words of this turn came in.
    pub via: TurnSource,
    /// When it was made: the ages on the call sheet are counted to here, so that a warm-up and its ask say the same.
    pub made_ms: u64,
    /// The words of this turn as a microphone heard them; None: he typed them.
    pub heard: Option<Arc<Heard>>,
    /// The call they were heard in, as its page or its Call window names it. Empty: typed.
    pub call: CallKey,
}

impl LiveDigest {
    /// The words were said to her: from here on they stand in the record of his words, before anything of them goes out.
    pub(super) fn said_to_her(&self) {
        if let Some(heard) = &self.heard {
            heard.keep();
        }
    }

    /// What the briefing of `fresh` says otherwise than this one, under its headings: it is said behind this one, whose bytes the
    /// model has read. A list of what is open comes whole, so that what was closed is seen to be gone. What waits for him is not
    /// here: it is said before every answer.
    pub(crate) fn changed_in(&self, fresh: &LiveDigest, landings: bool) -> String {
        let (was, is) = (&self.briefing, &fresh.briefing);
        let mut out = String::new();
        let lines = [
            (format!("Capacity load: {}\n", was.capacity_load), format!("Capacity load: {}\n", is.capacity_load)),
            (format!("Loop NOW: {}\n", clip_chars(&self.loop_now, 320)), format!("Loop NOW: {}\n", clip_chars(&fresh.loop_now, 320))),
        ];
        out.extend(lines.into_iter().filter(|(was, is)| was != is && !is.ends_with(": \n")).map(|(_, is)| is));
        for (heading, was, is) in [("Projects", &was.project_headlines, &is.project_headlines), ("Fleet lead recent chat", &self.lead_headlines, &fresh.lead_headlines)] {
            let new: Vec<_> = is.iter().filter(|line| !was.contains(line)).map(|line| format!("- {line}\n")).collect();
            if !new.is_empty() {
                out.push_str(&format!("{heading}, new:\n{}", new.concat()));
            }
        }
        let landed = if landings { &is.landings } else { &was.landings };
        for (heading, was, is) in [("Landings on main", &was.landings, landed), ("Stack status", &was.stack_top, &is.stack_top), ("Open owner directives", &was.open_directives, &is.open_directives), ("Top P0 tasks", &was.top_p0_tasks, &is.top_p0_tasks)] {
            if was != is {
                let whole = if is.is_empty() { "- nothing listed now\n".to_owned() } else { is.iter().map(|line| format!("- {line}\n")).collect() };
                out.push_str(&format!("{heading}, the whole list now:\n{whole}"));
            }
        }
        if out.is_empty() { out } else { format!("CHANGED SINCE THEN, and this holds, not what stands above:\n{out}") }
    }

    /// Short live briefing (Contract §2b: strictly under 1,500 tokens).
    pub(crate) fn format_talk_briefing(&self) -> String {
        let mut out = String::from("LIVE BRIEFING:\n");
        push_list(
            &mut out,
            "Projects, each in its lead's own sentence; where one asks something of his hands, say how old it is and name the machine as it does:\n",
            &self.briefing.project_headlines,
        );
        push_list(&mut out, "Landings on main:\n", &self.briefing.landings);
        push_list(&mut out, "Stack status:\n", &self.briefing.stack_top);
        if !self.briefing.capacity_load.is_empty() {
            out.push_str("Capacity load: ");
            out.push_str(&self.briefing.capacity_load);
            out.push('\n');
        }
        if !self.loop_now.is_empty() {
            out.push_str("Loop NOW: ");
            out.push_str(&clip_chars(&self.loop_now, 320));
            out.push('\n');
        }
        push_list(&mut out, "Fleet lead recent chat:\n", &self.lead_headlines);
        push_list(&mut out, "Open owner directives:\n", &self.briefing.open_directives);
        push_list(&mut out, "Top P0 tasks:\n", &self.briefing.top_p0_tasks);
        clip_chars(&out, TALK_BRIEFING_MAX_CHARS)
    }

    /// Fixed-order static system prefix (Contract §2b: rules + routing table +
    /// active projects in fixed order with no times or counts + earlier calls, so KV cache stays warm).
    pub(super) fn format_talk_system_prefix(&self, rules: &str, tone: Tone, earlier_calls: &str, active_projects: &[String]) -> String {
        // What is known of his end of the call: the way his words come in.
        let his_end = match self.via {
            TurnSource::Page => "he calls from his browser; whether the call goes on with his screen off or locked you cannot tell, and of his phone you know nothing.",
            TurnSource::Phone => "he calls from the calling app; it goes on and you hear him while his screen is off or locked. More of his phone you do not know.",
        };
        let mut out = format!("{rules}{}\n\nTHIS CALL: {his_end}", tone.rules());
        push_list(&mut out, "\n\nROUTING TABLE:\n", &self.routing_table);
        if !active_projects.is_empty() {
            out.push_str("\nACTIVE PROJECTS: ");
            out.push_str(&active_projects.join(", "));
            out.push('\n');
        }
        if !earlier_calls.is_empty() {
            out.push_str("\nEARLIER CALLS:\n");
            out.push_str(earlier_calls);
            out.push('\n');
        }
        out
    }

    /// Seat names currently present in the routing table.
    pub(super) fn routing_seat_names(&self) -> Vec<String> {
        self.routing_table
            .iter()
            .filter_map(|line| line.split_whitespace().next())
            .map(str::to_owned)
            .collect()
    }
}

/// Append a heading and its `- ` lines to `out`. Nothing at all when `lines` is empty: the heading
/// keeps its own newlines and each line ends with one.
fn push_list(out: &mut String, head: &str, lines: &[String]) {
    if lines.is_empty() {
        return;
    }
    out.push_str(head);
    for line in lines {
        out.push_str("- ");
        out.push_str(line);
        out.push('\n');
    }
}

/// Extract the `NOW` section from a `loop.md` file if present, else a compact head excerpt.
pub(crate) fn extract_loop_now(path: &Path) -> String {
    if path.as_os_str().is_empty() {
        return String::new();
    }
    // fail-open-allow: optional loop.md digest hint; an absent or oversized file simply omits the NOW section.
    let Ok(bytes) = read_bounded(path, LOOP_MD_MAX_BYTES) else {
        return String::new();
    };
    let text = String::from_utf8_lossy(&bytes);
    extract_now_section(&text, 600)
}

fn extract_now_section(text: &str, max_chars: usize) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.iter().position(|line| {
        let t = line.trim();
        let stripped = t.trim_start_matches('#').trim();
        stripped.eq_ignore_ascii_case("now")
            || stripped.to_ascii_lowercase().starts_with("now:")
            || stripped.to_ascii_lowercase().starts_with("now ")
            || stripped.to_ascii_lowercase().starts_with("now —")
            || stripped.to_ascii_lowercase().starts_with("now -")
    });
    let excerpt = if let Some(idx) = start {
        let mut collected = Vec::new();
        for (offset, line) in lines[idx..].iter().enumerate() {
            let trimmed = line.trim();
            if offset > 0 && trimmed.starts_with('#') {
                break;
            }
            if !trimmed.is_empty() {
                collected.push(trimmed);
            }
        }
        collected.join(" | ")
    } else {
        lines
            .iter()
            .map(|l| l.trim())
            .filter(|l| !l.is_empty())
            .take(8)
            .collect::<Vec<_>>()
            .join(" | ")
    };
    clip_chars(&excerpt, max_chars)
}

/// The landings of the last hour and day by project, and the newest three: the counts `fleet q lands` gives, from the same log.
/// A log that is not read says so, so that the front never makes up a number.
pub(crate) fn summarize_landings(read: Result<Vec<(String, crate::engine_lands::Landed)>, String>, now_ms: u64) -> Vec<String> {
    let projects = match read {
        Ok(projects) if projects.is_empty() => {
            return vec!["not known right now: no landing log".to_owned()];
        }
        Ok(projects) => projects,
        Err(why) => return vec![format!("not known right now: {}", clip_chars(&single_line(&why), 120))],
    };
    let count = |hours: u64| {
        let since = now_ms.saturating_sub(hours * 3_600_000);
        let mut by: Vec<(usize, &str)> = projects.iter()
            .map(|(name, lands)| (lands.iter().filter(|l| l.at_ms >= since).count(), name.as_str()))
            .filter(|(n, _)| *n > 0)
            .collect();
        by.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(b.1)));
        let all: usize = by.iter().map(|(n, _)| n).sum();
        let each: Vec<String> = by
            .iter()
            .map(|(n, name)| format!("{} {n}", spoken_project_name(name)))
            .collect();
        if each.is_empty() { "0".to_owned() } else { format!("{all} ({})", each.join(", ")) }
    };
    let mut newest: Vec<_> = projects.iter().flat_map(|(name, lands)| lands.iter().map(move |l| (l.at_ms, name, l))).collect();
    newest.sort_by_key(|(at, ..)| std::cmp::Reverse(*at));
    let mut out = vec![format!("in the last hour: {}", count(1)), format!("in the last 24 hours: {}", count(24))];
    out.extend(newest.iter().take(3).map(|(at, name, l)| {
        format!(
            "{} minutes ago: {} by {} ({})",
            now_ms.saturating_sub(*at) / 60_000,
            clip_chars(&single_line(&l.branch), 80),
            l.author,
            spoken_project_name(name)
        )
    }));
    out
}

/// Extract the lead's last `limit` non-noise headlines from cached room tails (zero disk re-scan).
pub(crate) fn extract_lead_headlines(
    rooms: &[(String, Vec<Row>)],
    lead_seat: &str,
    limit: usize,
) -> Vec<String> {
    if lead_seat.is_empty() || limit == 0 {
        return Vec::new();
    }
    let mut hits: Vec<(String, String)> = Vec::new();
    for (room, rows) in rooms {
        if room.starts_with("dm-") {
            continue;
        }
        for row in rows {
            if truthy(row.get("ack")) || truthy(row.get("react")) {
                continue;
            }
            let from = row.get("from").and_then(Value::as_str).unwrap_or("").trim();
            if !from.eq_ignore_ascii_case(lead_seat) {
                continue;
            }
            let text = row.get("text").and_then(Value::as_str).unwrap_or("").trim();
            if text.is_empty() || is_noise_text(text) {
                continue;
            }
            let ts = row.get("ts").and_then(Value::as_str).unwrap_or("").to_owned();
            hits.push((ts, clip_chars(&single_line(text), 140)));
        }
    }
    hits.sort_by(|a, b| b.0.cmp(&a.0));
    hits.into_iter().take(limit).map(|(_, line)| line).collect()
}

/// Summarize `fleet q stack` stdout into up to 5 compact top lines (`lowest broken:` + layer lines).
pub(crate) fn summarize_stack_output(stdout: &str) -> Vec<String> {
    let mut out = Vec::new();
    for raw in stdout.lines() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        let is_top = line.starts_with("lowest broken:")
            || line.starts_with("all ")
            || line
                .as_bytes()
                .first()
                .is_some_and(|b| b.is_ascii_digit() && !raw.starts_with(' '));
        if is_top {
            out.push(clip_chars(&single_line(line), 160));
            if out.len() >= 5 {
                break;
            }
        }
    }
    out
}

/// Summarize `fleet capacity board --json` into one compact load line (`family=MODE(lanes)`).
pub(crate) fn summarize_capacity_board(doc: &Value) -> String {
    let mut parts = Vec::new();
    if let Some(lines) = doc.get("mode_lines").and_then(Value::as_array) {
        for raw in lines {
            let Some(s) = raw.as_str() else { continue };
            let trimmed = s.trim();
            let Some(rest) = trimmed.strip_prefix("mode ") else { continue };
            let mut toks = rest.split_whitespace();
            let Some(fam) = toks.next() else { continue };
            let Some(mode) = toks.next() else { continue };
            if mode.eq_ignore_ascii_case("UNKNOWN") {
                continue;
            }
            let lanes = rest
                .find("lanes ")
                .and_then(|i| rest[i + 6..].split_whitespace().next())
                .unwrap_or("?");
            parts.push(format!("{fam}={mode}({lanes})"));
            if parts.len() >= 8 {
                break;
            }
        }
    }
    clip_chars(&parts.join(", "), 320)
}

/// Summarize open owner requests from `DecisionStore::web_queue()`. The cards that wait for him are told once, in
/// [`waiting_line`]: a second list of them here held cards he had answered, and she said they were open.
pub(crate) fn summarize_open_directives(queue: &Value) -> Vec<String> {
    let mut out = Vec::new();
    let Some(arr) = queue.get("requests").and_then(Value::as_array) else { return out };
    for item in arr {
        let status = item.get("status").and_then(Value::as_str).unwrap_or("");
        if matches!(status, "closed" | "answered" | "withdrawn" | "dismissed" | "done") {
            continue;
        }
        let id = item.get("id").and_then(Value::as_str).unwrap_or("");
        let title = item
            .get("title")
            .or_else(|| item.get("text"))
            .or_else(|| item.get("summary"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let who = item.get("asker").or_else(|| item.get("seat")).and_then(Value::as_str).unwrap_or("");
        if title.trim().is_empty() {
            continue;
        }
        let label = if who.is_empty() {
            format!("[directive {id}] {}", single_line(title))
        } else {
            format!("[directive {id} {who}] {}", single_line(title))
        };
        out.push(clip_chars(&label, 120));
        if out.len() >= 6 {
            return out;
        }
    }
    out
}

/// Summarize top open/active P0 tasks with owner and due date from `TaskRows`.
pub(crate) fn summarize_p0_tasks(rows: &[Value]) -> Vec<String> {
    let mut p0: Vec<(bool, String, String, String)> = Vec::new();
    for r in rows {
        let prio = r.get("priority").and_then(Value::as_str).unwrap_or("");
        // A native record says `state`, a routed row `status`.
        let status = r.get("status").or_else(|| r.get("state")).and_then(Value::as_str).unwrap_or("");
        if !prio.eq_ignore_ascii_case("P0") || !matches!(status, "open" | "active" | "late" | "in_progress") {
            continue;
        }
        let id = r.get("id").and_then(Value::as_str).unwrap_or("").trim();
        let owner = r.get("owner").and_then(Value::as_str).unwrap_or("unowned").trim();
        let due = r.get("due").and_then(Value::as_str).unwrap_or("none").trim();
        let title = r.get("title").and_then(Value::as_str).unwrap_or("").trim();
        if id.is_empty() {
            continue;
        }
        let no_due = due.is_empty() || due.eq_ignore_ascii_case("none");
        let line = clip_chars(&format!("{id} (owner={owner}, due={due}): {}", single_line(title)), 120);
        p0.push((no_due, due.to_owned(), id.to_owned(), line));
    }
    p0.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)).then_with(|| a.2.cmp(&b.2)));
    p0.into_iter().take(6).map(|(_, _, _, line)| line).collect()
}

#[derive(Default)]
struct SeatRegistryMeta {
    role: String,
    project: String,
    family: String,
    duty: String,
    archived: bool,
}

/// Build the dynamic routing table from live chat roster, the live seat register, and project
/// team registries (`<fleet_home>/*/registry.json`), enriched with generic standing role duties.
pub(crate) fn build_routing_table(
    store: &ChatStore,
    cfg: &FrontConfig,
    roster: &Map<String, Value>,
) -> Vec<String> {
    let mut meta_by_seat: BTreeMap<String, SeatRegistryMeta> = BTreeMap::new();
    let register = fleetd_seats::record::Register::new(store.global_dir.join("seats"), store.fleet_global().join("seats"));
    for stem in register.own_names().unwrap_or_default() {
        let Some(val) = read_json_bounded(&register.own_path(&stem)) else {
            continue;
        };
        let archived = val.get("retired").and_then(Value::as_bool).unwrap_or(false)
            || val.get("archived").and_then(Value::as_bool).unwrap_or(false);
        let field = |k: &str| {
            val.get(k)
                .and_then(Value::as_str)
                .map(|s| single_line(s.trim()))
                .unwrap_or_default()
        };
        let duty = ["duties", "duty", "description", "notes", "purpose"]
            .iter()
            .map(|k| field(k))
            .find(|s| !s.is_empty())
            .unwrap_or_default();
        meta_by_seat.insert(
            stem.to_ascii_lowercase(),
            SeatRegistryMeta {
                role: field("role"),
                project: field("project"),
                family: field("family"),
                duty,
                archived,
            },
        );
    }

    // Read sibling `<fleet_home>/*/registry.json` team roles when global dir lives under `<fleet_home>/_global`.
    if let Some(fleet_home) = store.fleet_global().parent() {
        if let Ok(entries) = std::fs::read_dir(fleet_home) {
            for entry in entries.flatten() {
                let reg_path = entry.path().join("registry.json");
                let Some(val) = read_json_bounded(&reg_path) else {
                    continue;
                };
                let proj = val
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_owned();
                let Some(members) = val.pointer("/team/members").and_then(Value::as_array) else {
                    continue;
                };
                for m in members {
                    let seat = m.get("seat").and_then(Value::as_str).unwrap_or("").trim();
                    if seat.is_empty() {
                        continue;
                    }
                    let role = m.get("role").and_then(Value::as_str).unwrap_or("").trim();
                    let slot = meta_by_seat.entry(seat.to_ascii_lowercase()).or_default();
                    if slot.role.is_empty() && !role.is_empty() {
                        slot.role = role.to_owned();
                    }
                    if slot.project.is_empty() && !proj.is_empty() {
                        slot.project = proj.to_owned();
                    }
                }
            }
        }
    }

    // Collect candidate seats strictly from live roster (plus configured lead/node_seat if set),
    // prioritizing lead & experts first so bounded prompts always retain core triage seats.
    let mut ranked: Vec<(u8, String, String)> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut push_seat = |seat: &str| {
        let lower = seat.to_ascii_lowercase();
        if lower.is_empty() || lower == cfg.seat.to_ascii_lowercase() || !seen.insert(lower.clone()) {
            return;
        }
        let meta = meta_by_seat.get(&lower);
        if meta.is_some_and(|m| m.archived) {
            return;
        }
        let (rank, line) = describe_routing_seat(seat, meta, cfg);
        ranked.push((rank, seat.to_owned(), line));
    };

    if !cfg.lead.is_empty() {
        push_seat(&cfg.lead);
    }
    if !cfg.node_seat.is_empty() {
        push_seat(&cfg.node_seat);
    }
    for seat in roster.keys() {
        push_seat(seat);
    }
    ranked.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    ranked.into_iter().take(MAX_ROUTING_TABLE_SEATS).map(|(_, _, line)| line).collect()
}

fn describe_routing_seat(seat: &str, meta: Option<&SeatRegistryMeta>, cfg: &FrontConfig) -> (u8, String) {
    let lower = seat.to_ascii_lowercase();
    let role = meta.map(|m| m.role.as_str()).unwrap_or("");
    let proj = meta.map(|m| m.project.as_str()).unwrap_or("");
    let proj_lower = proj.to_ascii_lowercase();
    let custom_duty = meta.map(|m| m.duty.as_str()).unwrap_or("");

    let is_lead = !cfg.lead.is_empty() && seat.eq_ignore_ascii_case(&cfg.lead);
    let is_node_seat = !cfg.node_seat.is_empty() && seat.eq_ignore_ascii_case(&cfg.node_seat);
    let is_assistant_seat = !cfg.assistant_name.is_empty()
        && (lower.contains(&cfg.assistant_name) || proj_lower.contains(&cfg.assistant_name));

    let (rank, label, standing_duty) = if is_lead {
        (
            0u8,
            "lead",
            "Fleet lead & triage: owner decisions, priorities, monthly budget, cross-project policy, model-tier rankings, task ledger, research/SOP policy, clarifications of lead statements, and ambiguous/unidentified items.",
        )
    } else if lower.contains("land-expert") || (lower.contains("land") && lower.contains("expert")) {
        (
            1u8,
            "land-expert",
            "Land train, land queue, backlog, reds-per-land KPIs, land rate, pre-gate, keeper, merges, ticket starvation/ordering, land reruns and test-selection.",
        )
    } else if lower.contains("seats-expert") || (lower.contains("seats") && lower.contains("expert")) {
        (
            1u8,
            "seats-expert",
            "Seat lifecycle, capacity/lane ceilings and water-fill, quota/wall detection and rest doors, account resets/restarts, pools/credentials, terminal/client panes, hooks/compaction/roles/melds, idle/stuck seat wakes.",
        )
    } else if is_node_seat || lower.contains("infra") || proj_lower.contains("infra") {
        (
            1u8,
            "nodes-fab",
            "Build/test cluster (fab/fabd), worker nodes, hardware/disks/swap/network/timers, node toolchains and provisioning, and public releases.",
        )
    } else if lower.contains("local-ai") || lower.contains("local_ai") || proj_lower.contains("local-ai") {
        (
            1u8,
            "local-ai",
            "Local LLM and GPU inference serving, local engine tok/s speed and /metrics, GPU benchmarks, recipe/fit tuning, speculative drafting, and local-seat harness optimization.",
        )
    } else if is_assistant_seat || lower.contains("sandbox") || lower.contains("analyzer") {
        (
            1u8,
            "code-analysis-sandbox",
            "Code search, debugger/xray (pa_xray), test failure debugging (failure_debug), seccomp sandbox (pa_run, pa_workflow), and model-written tools runtime & capability grants.",
        )
    } else if lower.contains("console") || lower.contains("voice") || lower.contains("front-expert") || lower.contains("neon") {
        (
            2u8,
            "console-voice",
            "Web console pages and UI (/home, /seats, /progress, /chat), voice front and voice ear, console/hub read-rate performance.",
        )
    } else if role.eq_ignore_ascii_case("lead") && !proj.is_empty() {
        (3u8, "project-lead", "")
    } else {
        (4u8, if role.is_empty() { "worker" } else { role }, "")
    };

    let mut desc = String::new();
    if !standing_duty.is_empty() {
        desc.push_str(standing_duty);
    }
    if !custom_duty.is_empty() {
        if !desc.is_empty() {
            desc.push(' ');
        }
        desc.push_str(&clip_chars(custom_duty, 140));
    }
    if desc.is_empty() {
        let fam = meta.map(|m| m.family.as_str()).unwrap_or("");
        let mut parts = Vec::new();
        if !proj.is_empty() {
            parts.push(format!("project={proj}"));
        }
        if !fam.is_empty() {
            parts.push(format!("family={fam}"));
        }
        if parts.is_empty() {
            desc.push_str("Active fleet seat.");
        } else {
            desc.push_str(&format!("Seat ({}).", parts.join(", ")));
        }
    }
    (rank, format!("{seat} [{label}]: {desc}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use fleetd_chat::settings::Settings as ChatSettings;
    use serde_json::json;

    /// Two records of one seat: the routing line says the one `fleet seat where` reads, never the leftover in the fleet
    /// global; a seat with only the leftover is not said from it.
    #[test]
    fn routing_reads_the_seats_record_not_the_leftover() {
        let root = std::env::temp_dir().join(format!("voice-one-record-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (global, state) = (root.join("_global"), root.join("_global/fleetd-front"));
        let register = fleetd_seats::record::Register::new(state.join("seats"), global.join("launch")).with_global_dir(&global);
        let mut record = json!({"seat": "two", "project": "right-proj"}).as_object().cloned().unwrap();
        fleetd_seats::record::put_map(&register, "two", &mut record).unwrap();
        // The register refuses to write the leftover folder beside a live one: the leftovers are an older store, moved there.
        let old = fleetd_seats::record::Register::new(root.join("old/seats"), root.join("old/launch"));
        for (seat, project) in [("two", "stale-proj"), ("lone", "old-proj")] {
            let mut record = json!({"seat": seat, "project": project}).as_object().cloned().unwrap();
            fleetd_seats::record::put_map(&old, seat, &mut record).unwrap();
        }
        std::fs::rename(root.join("old/seats"), global.join("seats")).unwrap();
        assert!(global.join("seats/two.json").is_file());
        let store = ChatStore::new(state.join("chat"), &state).with_settings_root(&global);
        let cfg = FrontConfig::read(&ChatSettings::new(&state));
        let roster = json!({"two": {}, "lone": {}}).as_object().cloned().unwrap();
        let said = build_routing_table(&store, &cfg, &roster).join("\n");
        let _ = std::fs::remove_dir_all(&root);
        assert!(said.contains("right-proj") && !said.contains("stale-proj"), "{said}");
        assert!(!said.contains("old-proj"), "{said}");
    }

    #[test]
    fn extract_now_section_pulls_only_the_now_heading() {
        let md = "# Loop\n## PAST\nold item\n## NOW\n- shipping voice front\n- land queue at 0\n## LATER\nother item\n";
        let got = extract_now_section(md, 600);
        assert!(got.contains("shipping voice front") && got.contains("land queue at 0"), "{got}");
        assert!(!got.contains("old item") && !got.contains("other item"), "{got}");
    }

    #[test]
    fn briefing_summarizers_extract_compact_lines() {
        let stack = summarize_stack_output("lowest broken: hub: read rate 3.5 MB/s\n1 hub BROKEN hub env\n    ok load5 0.4\n2 fab OK\n");
        assert_eq!(stack.len(), 3, "{stack:?}");
        assert!(stack[0].contains("3.5 MB/s") && stack[2].contains("2 fab OK"));

        let cap = summarize_capacity_board(&json!({
            "mode_lines": [
                "  mode alpha MIDDLE auto why: x lanes 17/9 (pace)",
                "  mode ghost UNKNOWN auto why: unread lanes UNKNOWN/?",
                "  mode beta SIP auto why: y lanes 1/0 (pace)"
            ]
        }));
        assert_eq!(cap, "alpha=MIDDLE(17/9), beta=SIP(1/0)");

        let p0 = summarize_p0_tasks(&[
            json!({"id": "task/2", "priority": "P1", "status": "open", "owner": "a", "due": "12-21", "title": "skip"}),
            json!({"id": "task/1", "priority": "P0", "status": "active", "owner": "demo-lander", "due": "12-21T12:00", "title": "Write-time checks"}),
        ]);
        assert_eq!(p0.len(), 1);
        assert!(p0[0].contains("task/1") && p0[0].contains("demo-lander") && p0[0].contains("12-21T12:00"));
        // As duty 8 hands them over: a native record says `state`, a routed row `status`.
        let p0 = summarize_p0_tasks(&[
            json!({"id": "task/3", "priority": "P0", "state": "late", "title": "native"}),
            json!({"id": "proj/4", "priority": "P0", "status": "in_progress", "title": "routed"}),
            json!({"id": "task/5", "priority": "P0", "state": "done", "title": "closed"}),
        ]);
        assert!(p0.len() == 2 && p0[0].starts_with("proj/4") && p0[1].starts_with("task/3"), "{p0:?}");
    }

    // danger: false-green: with no landing log at all, the briefing claims zero landed instead of unknown
    #[test]
    fn summarize_landings_reports_unknown_when_no_landing_log_exists() {
        let now_ms = 1_700_000_000_000;
        let none = summarize_landings(Ok(Vec::new()), now_ms);
        assert!(
            none.iter().any(|l| l.to_lowercase().contains("not known") || l.to_lowercase().contains("no landing log")),
            "empty log list must read as unknown, got {none:?}"
        );
        assert!(none.iter().all(|l| !l.contains("last hour: 0")), "{none:?}");

        let empty_project = summarize_landings(Ok(vec![("fleet".to_owned(), Vec::new())]), now_ms);
        assert!(empty_project.iter().any(|l| l == "in the last hour: 0"), "{empty_project:?}");
    }

    // danger: false-green: he asks what is needed of him and is told that nothing waits while something does
    #[test]
    fn the_briefing_says_what_waits_for_the_owner_or_that_it_could_not_be_read() {
        struct NoWriter;
        impl crate::http::DomainWrite for NoWriter {
            fn write(&self, _: &str, _: Value) -> Result<crate::http::WriteOutcome, crate::http::WriteError> {
                Err(crate::http::WriteError::unknown("this test writes nothing"))
            }
        }
        let root = std::env::temp_dir().join(format!("voice-waiting-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let line = |case: &str, asks: &[Value], unreadable: bool| {
            let home = root.join(case);
            let (global, chat) = (home.join("_global"), home.join("chat"));
            std::fs::create_dir_all(&global).unwrap();
            std::fs::create_dir_all(&chat).unwrap();
            let ledger = global.join("owner-asks.jsonl");
            if unreadable {
                std::fs::create_dir(&ledger).unwrap();
            } else {
                std::fs::write(&ledger, asks.iter().map(|row| format!("{row}\n")).collect::<String>()).unwrap();
            }
            let decisions = std::sync::Arc::new(crate::decisions::DecisionStore::new(global.clone(), chat, home.clone()));
            let console = crate::http::Console::try_new(global, crate::settings::ConsoleSettings::default(), None, std::sync::Arc::new(crate::signed::SignedIn), std::sync::Arc::new(NoWriter))
                .unwrap()
                .with_decisions(decisions);
            let briefing = waiting_line(console.voice_briefing().waiting.as_deref(), &|_| false);
            briefing.lines().find(|line| line.starts_with("WAITING FOR THE OWNER:")).unwrap_or_else(|| panic!("{case}: no line: {briefing}")).to_owned()
        };
        let ask = |id: &str, ts: &str, status: &str, what: &str| json!({"id": id, "ts": ts, "status": status, "ask": what, "do": what, "where": "the shed", "takes": "a minute", "seat": "harbor-neon"});
        let two = [
            ask("ask/1", "2026-12-20T01:00:00Z", "open", "Water the pear tree for $40 or 40 dollars (task/41)"),
            ask("ask/2", "2026-12-21T01:00:00Z", "open", "Tell harbor-neon which gate to paint"),
            ask("ask/3", "2026-12-22T01:00:00Z", "reported", "Mend the closed fence"),
        ];
        assert_eq!(line("two", &two, false), "WAITING FOR THE OWNER: 2 things to do, newest first: Tell an agent which gate to paint; Water the pear tree for a sum of money or a sum of money");
        let mixed = [(true, "Paint the gate green or blue".to_owned()), (false, "Water the pear tree".to_owned())];
        assert_eq!(waiting_line(Some(&mixed), &|_| false), "WAITING FOR THE OWNER: 1 question to answer and 1 thing to do, newest first: Paint the gate green or blue; Water the pear tree. Of these a thing to do, not a question: Water the pear tree\n");
        let many: Vec<(bool, String)> = ["Pick a gate colour.", "Name the robin", "Mend the harbor rail", "Water the pear tree"].iter().map(|t| (false, (*t).to_owned())).collect();
        assert_eq!(waiting_answer(Some(&many)), "Waiting for you: 4 things to do. Pick a gate colour. Name the robin. Mend the harbor rail. Water the pear tree.");
        assert_eq!(waiting_answer(Some(&[])), "Nothing is waiting for you.");
        let known = waiting_line(Some(&mixed), &|title| title.starts_with("Water"));
        assert!(known.starts_with("WAITING FOR THE OWNER: 1 question to answer, newest first: Paint the gate green or blue\nHe heard these from you earlier in this call and has them: Water the pear tree."), "{known}");
        assert!(waiting_line(Some(&mixed), &|_| true).starts_with("WAITING FOR THE OWNER: nothing new\nHe heard these"));
        assert_eq!(line("none", &[], false), "WAITING FOR THE OWNER: none (read just now)");
        assert_eq!(line("unreadable", &[], true), "WAITING FOR THE OWNER: could not be read, and no look-up reads it: say you cannot tell");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// danger: stuck: voice_front::build_routing_table re-reads every seat record and registry.json uncached (~522 KiB/run, 0.31 MiB/s live)
    #[cfg(target_os = "linux")]
    #[test]
    fn build_routing_table_caches_settled_seat_and_registry_files() {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!("voice-route-cache-{}-{nanos}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let global = root.join("_global");
        let chat_dir = global.join("chat");
        let seats_dir = global.join("seats");
        let proj_dir = root.join("alpha-proj");
        std::fs::create_dir_all(&seats_dir).unwrap();
        std::fs::create_dir_all(&chat_dir).unwrap();
        std::fs::create_dir_all(&proj_dir).unwrap();
        let pad = "d".repeat(3600);
        let mut roster = Map::new();
        for i in 0..40 {
            let name = format!("seat-{i:02}");
            std::fs::write(
                seats_dir.join(format!("{name}.json")),
                json!({"seat": name, "role": "builder", "project": "alpha-proj", "family": "claude", "notes": pad}).to_string(),
            )
            .unwrap();
            roster.insert(name, json!({"session": null, "sessions": [], "aliases": []}));
        }
        std::fs::write(
            proj_dir.join("registry.json"),
            json!({"name": "alpha-proj", "team": {"members": [{"seat": "seat-00", "role": "lead"}]}, "pad": pad}).to_string(),
        )
        .unwrap();
        let _clock = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(5));
        let store = ChatStore::new(&chat_dir, &global);
        let cfg = FrontConfig::read(&ChatSettings::new(&global));

        // Warm routing table reads.
        let first = build_routing_table(&store, &cfg, &roster);
        assert!(!first.is_empty());

        let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        for _ in 0..10 {
            let lines = build_routing_table(&store, &cfg, &roster);
            assert_eq!(lines.len(), first.len());
        }
        let delta = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);
        let _ = std::fs::remove_dir_all(&root);
        assert!(
            delta < 16 * 1024,
            "10 warm build_routing_table calls over 40 settled seats read {delta} B (expected < 16 KiB)"
        );
    }
}
