//! Nothing polls tightly and no HTTP handler blocks on an upstream LLM call: `ChatPage::dm_with`
//! writes the owner's DM row into `dm-<voice_front_seat>`, builds a sub-millisecond digest from
//! the console's already-cached room summaries + scoreboard + `loop.md` NOW, and hands the turn to
//! a bounded background worker. The worker writes the fast spoken reply (or `"Asking the lead."`
//! ack + verbatim forwarded room row) into `dm-<voice_front_seat>`, where the page's live SSE
//! (`?stream=1`) and `console_voice.js` speak it through Kokoro TTS. When a turn was forwarded,
//! the same worker watches the target room via `RoomWatch` + `WakePlane` and writes a concise
//! spoken follow-up into `dm-<voice_front_seat>` when the reply arrives.

use fleetd_chat::post::{dm as chat_dm, post as chat_post, PostOptions};
use fleetd_chat::render::{truthy, Row};
use fleetd_chat::rows::{parse as parse_rows, read_checked};
use fleetd_chat::settings::Settings as ChatSettings;
use fleetd_chat::store::{slug, ChatStore};
use fleetd_chat::wait::WakePlane;
use fleetd_chat::wake::{PlaneSink, RoomWatch};
use fleetd_infra::fs::read_regular;
use fleetd_infra::time::UtcTimestamp;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashSet};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Default virtual DM seat name for the fast voice front lane (`console.voice_front_seat`).
const DEFAULT_FRONT_SEAT: &str = "voice-front";
/// Default model name sent to the fast front OpenAI-compatible endpoint (`console.voice_front_model`).
const DEFAULT_FRONT_MODEL: &str = "qwenlocal";
/// Default ordinary chat room for forwarded deep asks (`console.voice_front_room`).
const DEFAULT_FRONT_ROOM: &str = "main";
/// Default fast-model HTTP timeout in seconds (`console.voice_front_timeout_s`).
const DEFAULT_TIMEOUT_S: f64 = 4.0;
const MIN_TIMEOUT_S: f64 = 0.2;
const MAX_TIMEOUT_S: f64 = 15.0;
/// Default follow-up wait budget in seconds (`console.voice_front_wait_s`).
const DEFAULT_WAIT_S: f64 = 600.0;
const MIN_WAIT_S: f64 = 5.0;
const MAX_WAIT_S: f64 = 3600.0;
/// Default completion token cap (`console.voice_front_max_tokens`).
const DEFAULT_MAX_TOKENS: usize = 140;
const MIN_MAX_TOKENS: usize = 32;
const MAX_MAX_TOKENS: usize = 512;
/// Hard cap on concurrent voice-front worker threads so a burst cannot exhaust threads.
const MAX_ACTIVE_WORKERS: usize = 16;
/// Max bytes read from `loop.md` so an oversized file never stalls a voice turn.
const LOOP_MD_MAX_BYTES: u64 = 64 * 1024;
/// Fallback check interval while waiting on `WakePlane` (used when OS inotify is unavailable).
const WATCH_STEP: Duration = Duration::from_millis(120);
/// Replies at or under this length are spoken directly without an extra summarization round-trip.
const DIRECT_FOLLOWUP_CHARS: usize = 220;
/// Minimum confidence required to route directly to a non-lead specialist (Guard 2).
const MIN_ROUTE_CONFIDENCE: f64 = 0.7;
/// Maximum secondary `cc` seats forwarded alongside the primary seat + mandatory lead.
const MAX_CC_SEATS: usize = 4;
/// Maximum bytes read for any single seat/project metadata file when assembling the routing table.
const REGISTRY_FILE_MAX_BYTES: u64 = 64 * 1024;
/// Maximum seats included in the dynamic routing table prompt block.
const MAX_ROUTING_TABLE_SEATS: usize = 24;

/// How long after his last heard words an ask uses the status its warm-up was made with, so that both prompts begin with
/// the same bytes; and the age at which that status is told no more, however long he speaks.
const WARM_DIGEST_TTL: Duration = Duration::from_secs(30);
const WARM_DIGEST_MAX_AGE: Duration = Duration::from_secs(180);
/// How long a warm-up may take. Nobody waits for it, so the ask's own limit (`console.voice_front_timeout_s`) is not its.
const WARM_TIMEOUT: Duration = Duration::from_secs(15);

/// TTL for in-memory live briefing snapshots so rapid voice turns avoid redundant reads.
pub(crate) const BRIEFING_CACHE_TTL: Duration = Duration::from_secs(15);

const FRONT_SYSTEM_RULES: &str = "\
You are the fast spoken triage front agent for Fleet. Keep every spoken reply plain, natural, intelligent, and concise for TTS (1-3 short sentences, no markdown, no code fences, no bullet lists).\n\
ANSWER FIRST: You have a LIVE BRIEFING (landings on main, stack status, capacity load, lead headlines, open directives, top P0 tasks), a LIVE STATUS DIGEST, and a ROUTING TABLE.\n\
- Answer status questions, 'what is X', 'who is doing Y', greetings, or conversational check-ins YOURSELF in 1-3 concrete spoken sentences grounded in the briefing/digest. Never say only 'Asking the lead' when you can give a useful answer, and read 'bar < N' accurately (values above N are high/over-budget, not low).\n\
- Forward ONLY when the owner asks for new engineering work, a bug fix, a seat/config change, an investigation of facts missing from the briefing, or a decision/ruling to route. If the briefing lacks the fact needed to answer, ALWAYS forward rather than answering 'I cannot confirm'.\n\
- This line hears him. Its loudness and how the call works are fleet's own matter, never his device's. If he says it is too quiet or broken, forward that as a fault; never claim you fixed it or cannot.\n\
ROLE BOUNDARIES (when forwarding):\n\
- The seats expert owns seat infrastructure: wall-detector bugs, client/pane untypable or stuck failures, idle-seat wake/dispatch disconnects, account resets/restarts, and capacity/ceiling mechanics.\n\
- Named worker seats receive asks directly steering their own active lanes, free-day/billing runs, or duplicate/reassigned work.\n\
- The lead owns owner decisions, priorities, model-tier rankings, budget, SOP/rules, direct clarifications of the lead's prior statements, and unidentified links/items needing triage before routing.\n\
- When unsure or cross-cutting, route to the lead with confidence below 0.7.\n\
Reply with STRICT JSON on one line ONLY — no other text:\n\
- To answer yourself: {\"action\":\"answer\",\"say\":\"<1-3 short concrete spoken sentences grounded in the briefing/digest>\"}\n\
- To forward decisions or new work verbatim: {\"action\":\"forward\",\"target_seat\":\"<seat from ROUTING TABLE or lead>\",\"cc\":[\"<optional valid secondary seat(s) on multi-topic asks>\"],\"confidence\":0.0,\"reason\":\"<under 12 words>\",\"say\":\"<short destination ack>\"}\n\
Never invent facts missing from the briefing/digest or seat names missing from the ROUTING TABLE.";

const FOLLOWUP_SYSTEM_RULES: &str = "\
Summarize this seat reply for spoken TTS in 1-2 short plain sentences (no markdown, no code fences, under 220 characters). Keep concrete status, numbers, and next steps intact.";

/// Runtime snapshot of the voice-front settings read from `settings.json`.
#[derive(Clone, Debug)]
pub(crate) struct FrontConfig {
    pub url: String,
    pub model: String,
    pub seat: String,
    pub room: String,
    pub lead: String,
    pub loop_md: String,
    pub node_seat: String,
    pub assistant_name: String,
    pub timeout_s: f64,
    pub wait_s: f64,
    pub max_tokens: usize,
}

impl FrontConfig {
    /// Read the voice-front configuration from `settings` (one pass, all catalog bounds clamped).
    pub(crate) fn read(settings: &ChatSettings) -> Self {
        let text = |k: &str, default: &str| -> String {
            settings
                .foreign(k)
                .and_then(|v| v.as_str().map(str::to_owned))
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| default.to_owned())
        };
        let opt_text = |k: &str| -> String {
            settings
                .foreign(k)
                .and_then(|v| v.as_str().map(str::to_owned))
                .map(|s| s.trim().to_owned())
                .unwrap_or_default()
        };
        let assistant_name = settings
            .foreign("assistant.command")
            .and_then(|v| {
                v.as_array()
                    .and_then(|arr| arr.first())
                    .and_then(Value::as_str)
                    .or_else(|| v.as_str())
                    .map(|s| s.trim().to_ascii_lowercase())
            })
            .unwrap_or_default();
        let num = |k: &str, default: f64, min: f64, max: f64| -> f64 {
            settings
                .foreign(k)
                .and_then(|v| v.as_f64().filter(|n| n.is_finite()))
                .unwrap_or(default)
                .clamp(min, max)
        };
        let max_tokens = settings
            .foreign("console.voice_front_max_tokens")
            .and_then(|v| v.as_u64())
            .and_then(|n| usize::try_from(n).ok())
            .unwrap_or(DEFAULT_MAX_TOKENS)
            .clamp(MIN_MAX_TOKENS, MAX_MAX_TOKENS);

        Self {
            url: opt_text("console.voice_front_url"),
            model: text("console.voice_front_model", DEFAULT_FRONT_MODEL),
            seat: text("console.voice_front_seat", DEFAULT_FRONT_SEAT),
            room: text("console.voice_front_room", DEFAULT_FRONT_ROOM),
            lead: opt_text("console.voice_front_lead"),
            loop_md: opt_text("console.voice_front_loop_md"),
            node_seat: opt_text("land.late.node_seat"),
            assistant_name,
            timeout_s: num("console.voice_front_timeout_s", DEFAULT_TIMEOUT_S, MIN_TIMEOUT_S, MAX_TIMEOUT_S),
            wait_s: num("console.voice_front_wait_s", DEFAULT_WAIT_S, MIN_WAIT_S, MAX_WAIT_S),
            max_tokens,
        }
    }

    /// True when an upstream model URL is configured so the voice-front DM lane is active.
    pub(crate) fn enabled(&self) -> bool {
        !self.url.is_empty()
    }
}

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
}

/// Compact live status digest passed to the fast front model on each voice turn.
#[derive(Clone, Debug, Default)]
pub(crate) struct LiveDigest {
    pub scoreboard: String,
    pub loop_now: String,
    pub open_asks: Vec<String>,
    pub seat_last_rows: Vec<String>,
    pub lead_headlines: Vec<String>,
    pub briefing: LiveBriefing,
    pub routing_table: Vec<String>,
    pub dm_history: Vec<(String, String)>,
    pub ask_id: String,
}

impl LiveDigest {
    /// Render the live briefing, status digest, and dynamic routing table into a compact prompt block.
    fn format_prompt(&self) -> String {
        // What seldom changes stands first: the model's server keeps a prompt warm up to its first changed word, and the
        // status changes at every ask.
        let mut out = String::new();
        if !self.routing_table.is_empty() {
            out.push_str("ROUTING TABLE:\n");
            for entry in &self.routing_table {
                out.push_str("- ");
                out.push_str(entry);
                out.push('\n');
            }
        }
        out.push_str("LIVE STATUS DIGEST:\n");
        if !self.scoreboard.is_empty() {
            out.push_str("Scoreboard: ");
            out.push_str(&self.scoreboard);
            out.push('\n');
        }
        if !self.briefing.landings.is_empty() {
            out.push_str("Landings on main:\n");
            for line in &self.briefing.landings {
                out.push_str("- ");
                out.push_str(line);
                out.push('\n');
            }
        }
        if !self.briefing.stack_top.is_empty() {
            out.push_str("Stack status:\n");
            for line in &self.briefing.stack_top {
                out.push_str("- ");
                out.push_str(line);
                out.push('\n');
            }
        }
        if !self.briefing.capacity_load.is_empty() {
            out.push_str("Capacity load: ");
            out.push_str(&self.briefing.capacity_load);
            out.push('\n');
        }
        if !self.loop_now.is_empty() {
            out.push_str("Loop NOW: ");
            out.push_str(&self.loop_now);
            out.push('\n');
        }
        if !self.lead_headlines.is_empty() {
            out.push_str("Lead last 3 headlines:\n");
            for line in &self.lead_headlines {
                out.push_str("- ");
                out.push_str(line);
                out.push('\n');
            }
        }
        if !self.briefing.open_directives.is_empty() {
            out.push_str("Open owner directives:\n");
            for line in &self.briefing.open_directives {
                out.push_str("- ");
                out.push_str(line);
                out.push('\n');
            }
        }
        if !self.briefing.top_p0_tasks.is_empty() {
            out.push_str("Top P0 tasks:\n");
            for line in &self.briefing.top_p0_tasks {
                out.push_str("- ");
                out.push_str(line);
                out.push('\n');
            }
        }
        if !self.open_asks.is_empty() {
            out.push_str("Open asks:\n");
            for ask in &self.open_asks {
                out.push_str("- ");
                out.push_str(ask);
                out.push('\n');
            }
        }
        if !self.seat_last_rows.is_empty() {
            out.push_str("Seat last rows:\n");
            for row in &self.seat_last_rows {
                out.push_str("- ");
                out.push_str(row);
                out.push('\n');
            }
        }
        out
    }
}

/// Parsed decision returned by the fast front model.
#[derive(Clone, Debug, PartialEq)]
enum FrontDecision {
    Answer { say: String },
    Forward {
        to: Option<String>,
        cc: Vec<String>,
        confidence: Option<f64>,
        reason: String,
        say: String,
        parse_fallback: bool,
    },
}

#[derive(Clone, Debug)]
struct ResolvedRoute {
    room: String,
    target: Option<String>,
    cc: Vec<String>,
    lead: Option<String>,
    fallback: bool,
}

/// Owned paths and worker tracking for the console's fast voice front agent.
pub(crate) struct VoiceFront {
    chat_dir: PathBuf,
    state_root: PathBuf,
    settings_root: PathBuf,
    active: Arc<AtomicUsize>,
    closing: Arc<AtomicBool>,
    warming: Arc<AtomicUsize>,
    warmed: Mutex<Option<WarmDigest>>,
}

/// The status a warm-up was made with, and until when an ask uses it.
struct WarmDigest {
    made: Instant,
    until: Instant,
    digest: LiveDigest,
}

impl Drop for VoiceFront {
    fn drop(&mut self) {
        self.closing.store(true, Ordering::SeqCst);
    }
}

struct WorkerGuard(Arc<AtomicUsize>);

impl Drop for WorkerGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl VoiceFront {
    pub(crate) fn new(chat_dir: PathBuf, state_root: PathBuf, settings_root: PathBuf) -> Self {
        Self {
            chat_dir,
            state_root,
            settings_root,
            active: Arc::new(AtomicUsize::new(0)),
            closing: Arc::new(AtomicBool::new(false)),
            warming: Arc::new(AtomicUsize::new(0)),
            warmed: Mutex::new(None),
        }
    }

    /// Send the prompt, without his words, on a thread of its own when he begins to speak: the model's server then has it
    /// read before his question comes. One at a time; a failure costs him nothing but the time it would have saved.
    pub(crate) fn warm(&self, cfg: FrontConfig, digest: impl FnOnce(&FrontConfig) -> LiveDigest + Send + 'static) {
        if self.warming.compare_exchange(0, 1, Ordering::SeqCst, Ordering::SeqCst).is_err() {
            return;
        }
        let guard = WorkerGuard(Arc::clone(&self.warming));
        let spawned = std::thread::Builder::new().name("voice-front-warm".into()).spawn(move || {
            let _guard = guard;
            fleetd_infra::dutyio::fold("voice-front", || {
                let body = no_think_chat_body(&cfg.model, 1, front_messages(&digest(&cfg)));
                if let Err(e) = fleetd_infra::http::post(&chat_completions_url(&cfg.url), &body.to_string(), &[], WARM_TIMEOUT) {
                    eprintln!("fleetd-console: voice-front warm-up failed: {e}");
                }
            });
        });
        if let Err(e) = spawned {
            eprintln!("fleetd-console: voice-front warm-up did not start: {e}");
        }
    }

    /// The status for a prompt. A warm-up makes it new and keeps it; an ask soon after uses the kept one, and waits for one
    /// still being made.
    pub(crate) fn digest(&self, now: Instant, warm_up: bool, make: impl FnOnce() -> LiveDigest) -> LiveDigest {
        let mut kept = self.warmed.lock().unwrap_or_else(|e| e.into_inner());
        if warm_up {
            let digest = make();
            *kept = Some(WarmDigest { made: now, until: now + WARM_DIGEST_TTL, digest: digest.clone() });
            return digest;
        }
        if let Some(warm) = kept.as_ref().filter(|warm| now < warm.until) {
            return warm.digest.clone();
        }
        drop(kept);
        make()
    }

    /// His words came in: the ask they belong to follows, so the warm-up's status holds from now on, up to its greatest age.
    pub(crate) fn heard(&self, now: Instant) {
        if let Some(warm) = self.warmed.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
            warm.until = (now + WARM_DIGEST_TTL).min(warm.made + WARM_DIGEST_MAX_AGE);
        }
    }

    /// Current config read from `settings.json`.
    pub(crate) fn config(&self) -> FrontConfig {
        let settings = ChatSettings::new(&self.settings_root);
        FrontConfig::read(&settings)
    }

    /// Spawn one non-blocking voice-front turn after the owner's DM row has been recorded.
    pub(crate) fn dispatch_turn(
        &self,
        owner_name: String,
        utterance: String,
        digest: LiveDigest,
        cfg: FrontConfig,
    ) -> bool {
        let prev = self.active.fetch_add(1, Ordering::SeqCst);
        if prev >= MAX_ACTIVE_WORKERS {
            self.active.fetch_sub(1, Ordering::SeqCst);
            let store = self.store();
            if let Err(e) = append_front_say(
                &store,
                &cfg.seat,
                "Too many voice requests are already in flight; please try again in a moment.",
            ) {
                eprintln!("fleetd-console: voice-front overload notice failed: {e}");
            }
            return false;
        }
        let guard = WorkerGuard(Arc::clone(&self.active));
        let chat_dir = self.chat_dir.clone();
        let state_root = self.state_root.clone();
        let settings_root = self.settings_root.clone();
        let closing = Arc::clone(&self.closing);
        let spawned = std::thread::Builder::new().name("voice-front".into()).spawn(move || {
            let _guard = guard;
            let store = ChatStore::new(&chat_dir, &state_root).with_settings_root(&settings_root);
            fleetd_infra::dutyio::fold("voice-front", || run_turn(&store, &owner_name, &utterance, &digest, &cfg, &closing));
        });
        spawned.is_ok()
    }

    fn store(&self) -> ChatStore {
        ChatStore::new(&self.chat_dir, &self.state_root).with_settings_root(&self.settings_root)
    }
}

/// Normalize an OpenAI-compatible base URL into its `/v1/chat/completions` endpoint (matching ear.py).
fn chat_completions_url(raw: &str) -> String {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.ends_with("/chat/completions") {
        trimmed.to_owned()
    } else if trimmed.ends_with("/v1") {
        format!("{trimmed}/chat/completions")
    } else {
        format!("{trimmed}/v1/chat/completions")
    }
}

/// Extract the `NOW` section from a `loop.md` file if present, else a compact head excerpt.
pub(crate) fn extract_loop_now(path: &Path) -> String {
    if path.as_os_str().is_empty() {
        return String::new();
    }
    // fail-open-allow: optional loop.md digest hint; an absent or oversized file simply omits the NOW section.
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return String::new();
    };
    if !meta.file_type().is_file() || meta.len() > LOOP_MD_MAX_BYTES {
        return String::new();
    }
    let Ok(bytes) = read_regular(path) else {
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
pub(crate) fn summarize_landings(read: Result<Vec<(String, Vec<fleetd_land::lands::Land>)>, String>, now_ms: u64) -> Vec<String> {
    let projects = match read {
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
        let each: Vec<String> = by.iter().map(|(n, name)| format!("{name} {n}")).collect();
        if each.is_empty() { "0".to_owned() } else { format!("{all} ({})", each.join(", ")) }
    };
    let mut newest: Vec<_> = projects.iter().flat_map(|(name, lands)| lands.iter().map(move |l| (l.at_ms, name, l))).collect();
    newest.sort_by_key(|(at, ..)| std::cmp::Reverse(*at));
    let mut out = vec![format!("last hour: {}", count(1)), format!("last 24 hours: {}", count(24))];
    out.extend(newest.iter().take(3).map(|(at, name, l)| {
        format!("{} minutes ago: {} by {} ({name})", now_ms.saturating_sub(*at) / 60_000, clip_chars(&single_line(&l.branch), 80), l.author)
    }));
    out
}

/// Build the open-asks and seat-last-rows slices from already-cached room tails (zero disk re-scan).
pub(crate) fn digest_from_room_rows(
    rooms: &[(String, Vec<Row>)],
    roster_seats: &HashSet<String>,
    owner_names: &[String],
) -> (Vec<String>, Vec<String>) {
    let mut asks: Vec<(String, String)> = Vec::new();
    let mut seat_last: BTreeMap<String, (String, String)> = BTreeMap::new();

    for (room, rows) in rooms {
        if room.starts_with("dm-") {
            continue;
        }
        for row in rows {
            if truthy(row.get("ack")) || truthy(row.get("react")) {
                continue;
            }
            let from = row.get("from").and_then(Value::as_str).unwrap_or("").trim();
            let text = row.get("text").and_then(Value::as_str).unwrap_or("").trim();
            let ts = row.get("ts").and_then(Value::as_str).unwrap_or("").to_owned();
            if from.is_empty() || text.is_empty() {
                continue;
            }
            let clean = single_line(text);
            if roster_seats.contains(&from.to_lowercase()) || roster_seats.contains(from) {
                let entry = format!("{from} (#{room}): {}", clip_chars(&clean, 100));
                match seat_last.get(from) {
                    Some((prev_ts, _)) if prev_ts.as_str() >= ts.as_str() => {}
                    _ => {
                        seat_last.insert(from.to_owned(), (ts.clone(), entry));
                    }
                }
            }
            let is_owner = owner_names.iter().any(|o| o.eq_ignore_ascii_case(from));
            let is_ask = clean.contains("[ACT") || clean.contains("[P0") || (is_owner && clean.contains('?'));
            if is_ask {
                asks.push((ts, format!("#{room} {from}: {}", clip_chars(&clean, 110))));
            }
        }
    }

    asks.sort_by(|a, b| b.0.cmp(&a.0));
    let open_asks: Vec<String> = asks.into_iter().take(8).map(|(_, line)| line).collect();

    let mut seats: Vec<(String, String)> = seat_last.into_values().collect();
    seats.sort_by(|a, b| b.0.cmp(&a.0));
    let seat_last_rows: Vec<String> = seats.into_iter().take(12).map(|(_, line)| line).collect();

    (open_asks, seat_last_rows)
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

/// Summarize open owner requests and pending decision cards from `DecisionStore::web_queue()`.
pub(crate) fn summarize_open_directives(queue: &Value) -> Vec<String> {
    let mut out = Vec::new();
    for (key, tag) in [("requests", "directive"), ("entries", "decision")] {
        let Some(arr) = queue.get(key).and_then(Value::as_array) else { continue };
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
                format!("[{tag} {id}] {}", single_line(title))
            } else {
                format!("[{tag} {id} {who}] {}", single_line(title))
            };
            out.push(clip_chars(&label, 120));
            if out.len() >= 6 {
                return out;
            }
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

/// Extract the last `max_turns` conversational turns (owner + front replies) from `dm-<front_seat>`
/// prior to `exclude_id`, returned in chronological order as `(role, clipped_text)` pairs.
pub(crate) fn extract_recent_dm_turns(
    rows: &[Row],
    owner_name: &str,
    front_seat: &str,
    exclude_id: Option<&str>,
    max_turns: usize,
) -> Vec<(String, String)> {
    if max_turns == 0 {
        return Vec::new();
    }
    let mut pairs: Vec<(String, String)> = Vec::new();
    for row in rows {
        if truthy(row.get("ack")) || truthy(row.get("react")) {
            continue;
        }
        let id = row.get("id").and_then(Value::as_str).unwrap_or("");
        if exclude_id.is_some_and(|ex| !ex.is_empty() && id == ex) {
            continue;
        }
        let from = row.get("from").and_then(Value::as_str).unwrap_or("").trim();
        let text = row.get("text").and_then(Value::as_str).unwrap_or("").trim();
        if from.is_empty() || text.is_empty() {
            continue;
        }
        let role = if from.eq_ignore_ascii_case(front_seat) {
            "assistant"
        } else if from.eq_ignore_ascii_case(owner_name) {
            "user"
        } else {
            continue;
        };
        pairs.push((role.to_owned(), clip_chars(&single_line(text), 280)));
    }
    // Keep at most the last `max_turns` user turns plus their accompanying assistant replies.
    let mut user_seen = 0usize;
    let mut start_idx = pairs.len();
    for idx in (0..pairs.len()).rev() {
        start_idx = idx;
        if pairs[idx].0 == "user" {
            user_seen += 1;
            if user_seen >= max_turns {
                break;
            }
        }
    }
    pairs.split_off(start_idx)
}

#[derive(Default)]
struct SeatRegistryMeta {
    role: String,
    project: String,
    family: String,
    duty: String,
    archived: bool,
}

fn read_json_bounded(path: &Path) -> Option<Value> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.file_type().is_file() || meta.len() > REGISTRY_FILE_MAX_BYTES {
        return None;
    }
    let bytes = read_regular(path).ok()?;
    serde_json::from_slice(&bytes).ok()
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
            "Web console pages and UI (/home, /seats, /trace, /progress, /chat), voice front and voice ear, console/hub read-rate performance.",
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

/// Execute one voice-front turn: query fast model -> answer directly or forward verbatim with
/// `[ACT]` + mandatory lead copy + multi-topic `cc`, record Guard (1) ledger, and watch for reply.
fn run_turn(
    store: &ChatStore,
    owner_name: &str,
    utterance: &str,
    digest: &LiveDigest,
    cfg: &FrontConfig,
    closing: &AtomicBool,
) {
    let started = Instant::now();
    let decision = decide_with_model(utterance, digest, cfg);
    let latency_ms = started.elapsed().as_millis() as u64;
    match decision {
        FrontDecision::Answer { say } => {
            let spoken = clean_spoken(&say, "Status is available on the console.");
            if let Err(e) = append_front_say(store, &cfg.seat, &spoken) {
                eprintln!("fleetd-console: voice-front answer write failed: {e}");
            }
            append_triage_ledger(
                store,
                &digest.ask_id,
                None,
                utterance,
                &cfg.seat,
                &[],
                Some(1.0),
                false,
                "answered from live digest",
                latency_ms,
            );
        }
        FrontDecision::Forward { to, cc, confidence, reason, say, parse_fallback } => {
            let resolved = match resolve_triage_route(store, cfg, to.as_deref(), &cc, confidence, parse_fallback) {
                Ok(dest) => dest,
                Err(why) => {
                    if let Err(e) = append_front_say(
                        store,
                        &cfg.seat,
                        &format!("Could not forward your request: {why}."),
                    ) {
                        eprintln!("fleetd-console: voice-front destination error write failed: {e}");
                    }
                    return;
                }
            };
            let forwarded_text = format_verbatim_forward(resolved.target.as_deref(), &resolved.cc, utterance);
            let opts = PostOptions { origin: Some("web".into()), ..Default::default() };
            let row = match chat_post(store, &resolved.room, owner_name, &forwarded_text, &opts) {
                Ok(row) => row,
                Err(e) => {
                    if let Err(err) = append_front_say(
                        store,
                        &cfg.seat,
                        &format!("Could not post to #{}: {e}.", resolved.room),
                    ) {
                        eprintln!("fleetd-console: voice-front post error write failed: {err}");
                    }
                    return;
                }
            };
            let ack = format_destination_ack(&resolved, &reason, &say);
            append_triage_ledger(
                store,
                &digest.ask_id,
                row.id.as_deref(),
                utterance,
                resolved.target.as_deref().unwrap_or(""),
                &resolved.cc,
                confidence,
                resolved.fallback,
                &reason,
                latency_ms,
            );
            if let Err(e) = append_front_say(store, &cfg.seat, &ack) {
                eprintln!("fleetd-console: voice-front ack write failed: {e}");
            }
            let Some(forwarded_id) = row.id.as_deref().filter(|s| !s.is_empty()) else {
                return;
            };
            watch_and_followup(store, &resolved.room, forwarded_id, owner_name, cfg, closing);
        }
    }
}

/// Build a non-thinking OpenAI chat completion request body that suppresses reasoning tokens
/// across `xe-serve` (Qwen4), `llama.cpp`, `vLLM`, and OpenAI-compatible servers.
fn no_think_chat_body(model: &str, max_tokens: usize, messages: Vec<Value>) -> Value {
    json!({
        "model": model,
        "temperature": 0,
        "max_tokens": max_tokens,
        "enable_thinking": false,
        "reasoning_effort": "none",
        "thinking_token_budget": 0,
        "chat_template_kwargs": {"enable_thinking": false},
        "messages": messages,
    })
}

/// All of the prompt that is known before he speaks: the rules, the status and up to the last 2 turns of DM history.
fn front_messages(digest: &LiveDigest) -> Vec<Value> {
    let system_prompt = format!("{FRONT_SYSTEM_RULES}\n\n{}", digest.format_prompt());
    let mut messages = Vec::with_capacity(2 + digest.dm_history.len());
    messages.push(json!({"role": "system", "content": system_prompt}));
    for (role, text) in &digest.dm_history {
        messages.push(json!({"role": role, "content": text}));
    }
    messages
}

/// Call the configured OpenAI-compatible fast model with thinking suppressed. His words come last, after everything a
/// warm-up has sent.
fn decide_with_model(utterance: &str, digest: &LiveDigest, cfg: &FrontConfig) -> FrontDecision {
    let mut messages = front_messages(digest);
    messages.push(json!({"role": "user", "content": utterance}));
    let body = no_think_chat_body(&cfg.model, cfg.max_tokens, messages);
    let endpoint = chat_completions_url(&cfg.url);
    let timeout = fleetd_infra::time::safe_duration_secs(cfg.timeout_s);
    match call_chat_completion(&endpoint, &body, timeout) {
        Some(content) => parse_decision(&content),
        None => FrontDecision::Forward {
            to: None,
            cc: Vec::new(),
            confidence: None,
            reason: "model timeout or error".to_owned(),
            say: "Asking the lead.".to_owned(),
            parse_fallback: true,
        },
    }
}

/// Parse the model's JSON response; fails safe to `Forward` with `parse_fallback = true` on
/// malformed output so asks are never lost.
fn parse_decision(raw: &str) -> FrontDecision {
    let fallback_forward = || FrontDecision::Forward {
        to: None,
        cc: Vec::new(),
        confidence: None,
        reason: "malformed model output".to_owned(),
        say: "Asking the lead.".to_owned(),
        parse_fallback: true,
    };
    let trimmed = strip_leading_think_block(raw.trim());
    let Some(start) = trimmed.find('{') else {
        return fallback_forward();
    };
    let Some(end) = trimmed.rfind('}') else {
        return fallback_forward();
    };
    if end < start {
        return fallback_forward();
    }
    let Ok(val) = serde_json::from_str::<Value>(&trimmed[start..=end]) else {
        return fallback_forward();
    };
    let action = val.get("action").and_then(Value::as_str).unwrap_or("").trim().to_ascii_lowercase();
    let say = val.get("say").and_then(Value::as_str).unwrap_or("").trim().to_owned();
    let reason = val.get("reason").and_then(Value::as_str).unwrap_or("").trim().to_owned();
    let to = val
        .get("target_seat")
        .or_else(|| val.get("to"))
        .and_then(Value::as_str)
        .map(|s| s.trim().trim_start_matches('@').to_owned())
        .filter(|s| !s.is_empty());
    let cc = val
        .get("cc")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(|s| s.trim().trim_start_matches('@').to_owned())
                .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("lead"))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let confidence = val
        .get("confidence")
        .and_then(Value::as_f64)
        .filter(|c| c.is_finite() && (0.0..=1.0).contains(c));
    match action.as_str() {
        "answer" if !say.is_empty() => FrontDecision::Answer { say },
        "forward" => {
            let ack = if say.is_empty() { "Asking the lead.".to_owned() } else { say };
            FrontDecision::Forward { to, cc, confidence, reason, say: ack, parse_fallback: false }
        }
        _ => fallback_forward(),
    }
}

fn call_chat_completion(endpoint: &str, body: &Value, timeout: Duration) -> Option<String> {
    let reply = fleetd_infra::http::post_reply(endpoint, &body.to_string(), &[], timeout).ok()?;
    let parsed: Value = serde_json::from_slice(&reply.body).ok()?;
    parsed
        .get("choices")?
        .as_array()?
        .first()?
        .get("message")?
        .get("content")?
        .as_str()
        .map(str::to_owned)
}

fn resolve_lead(store: &ChatStore, cfg: &FrontConfig, room: &str) -> Option<String> {
    if !cfg.lead.is_empty() {
        return Some(cfg.lead.clone());
    }
    let now_s = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64());
    let record = Map::from_iter([("room".into(), json!(room))]);
    fleetd_seats::lead::lead_for(store.fleet_global(), Some(&store.chat_dir), &record, &|_| None, now_s)
}

/// Resolve primary destination, valid multi-topic `cc` seats, mandatory lead copy, and Guard (2)
/// fail-safe fallback to lead when `confidence < 0.7`, target is unknown/absent, or parse failed.
fn resolve_triage_route(
    store: &ChatStore,
    cfg: &FrontConfig,
    requested_to: Option<&str>,
    requested_cc: &[String],
    confidence: Option<f64>,
    parse_fallback: bool,
) -> Result<ResolvedRoute, String> {
    let room = require_forward_room(store, &cfg.room)?;
    let (roster, _) = fleetd_chat::roster::roster_checked(store);
    let lead = resolve_lead(store, cfg, &room);

    let find_rostered = |name: &str| -> Option<String> {
        roster.keys().find(|k| k.eq_ignore_ascii_case(name)).cloned()
    };

    // Guard (2): a copy wakes a specialist just like the primary address. Only a legacy
    // lead-only forward needs no score. An absent target is not an explicit request for the lead.
    let wants_lead = requested_to.is_some_and(|name| {
        name.eq_ignore_ascii_case("lead") || lead.as_deref().is_some_and(|l| name.eq_ignore_ascii_case(l))
    });
    // A seat at rest answers nobody now, so his question goes to the lead.
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64());
    let answers = |seat: &String| !fleetd_seats::wake::policy::rests(&fleetd_seats::wake::read::rest_record(store.fleet_global(), seat), now);
    let requested = if wants_lead { lead.clone() } else { requested_to.and_then(find_rostered).filter(answers) };
    let confident = confidence.map_or(wants_lead && requested_cc.is_empty(), |c| c >= MIN_ROUTE_CONFIDENCE);
    let fallback = parse_fallback || requested.is_none() || !confident;
    let target = if fallback { lead.clone() } else { requested };

    let mut cc_out: Vec<String> = Vec::new();
    if !fallback {
        let mut push_cc = |seat: String| {
            if cc_out.len() >= MAX_CC_SEATS {
                return;
            }
            if target.as_deref().is_some_and(|t| t.eq_ignore_ascii_case(&seat)) {
                return;
            }
            if cc_out.iter().any(|existing| existing.eq_ignore_ascii_case(&seat)) {
                return;
            }
            cc_out.push(seat);
        };
        // Mandatory lead copy on every non-lead forward.
        if let Some(ref l) = lead {
            push_cc(l.clone());
        }
        for raw_cc in requested_cc {
            if let Some(matched) = find_rostered(raw_cc) {
                push_cc(matched);
            }
        }
    }

    Ok(ResolvedRoute { room, target, cc: cc_out, lead, fallback })
}

/// Fail closed when the configured forward room is empty, a DM lane, or does not exist — never
/// leak owner words into an unrelated room.
fn require_forward_room(store: &ChatStore, configured: &str) -> Result<String, String> {
    let room_slug = slug(configured);
    if room_slug.is_empty() || room_slug.starts_with("dm-") {
        return Err(format!("console.voice_front_room '{}' is not a regular room", configured));
    }
    if !store.room_path(&room_slug).exists() {
        return Err(format!("room '#{room_slug}' does not exist"));
    }
    Ok(room_slug)
}

/// Format the forwarded room row so the primary seat + mandatory lead + valid `cc` seats wake
/// with `[ACT]` AND the owner's exact words are preserved verbatim.
fn format_verbatim_forward(target: Option<&str>, cc: &[String], utterance: &str) -> String {
    let cc_clause = if cc.is_empty() {
        String::new()
    } else {
        let mentions = cc.iter().map(|s| format!("@{s}")).collect::<Vec<_>>().join(", ");
        format!(" (cc {mentions})")
    };
    match target {
        Some(seat) if !seat.is_empty() => format!("@{seat} [ACT]{cc_clause} [voice] {utterance}"),
        _ => format!("[ACT]{cc_clause} [voice] {utterance}"),
    }
}

fn format_destination_ack(route: &ResolvedRoute, reason: &str, model_say: &str) -> String {
    let clean_reason = single_line(reason);
    let reason_suffix = if clean_reason.is_empty() {
        ".".to_owned()
    } else {
        format!(": {}.", clean_reason.trim_end_matches('.'))
    };
    let Some(target) = route.target.as_deref().filter(|s| !s.is_empty()) else {
        return format!("Posted to #{}. No lead was resolved.", route.room);
    };
    if route.fallback {
        // The model's acknowledgement may name the rejected destination.
        return clean_spoken(&format!("Asking {target} (fallback){reason_suffix}"), "Asking the lead.");
    }
    let is_lead = route.lead.as_deref().is_some_and(|l| l.eq_ignore_ascii_case(target));
    if is_lead && route.cc.is_empty() && clean_reason.is_empty() {
        return clean_spoken(model_say, "Asking the lead.");
    }
    let cc_part = if route.cc.is_empty() {
        String::new()
    } else {
        format!(" (cc {})", route.cc.join(", "))
    };
    clean_spoken(&format!("Sent to {target}{cc_part}{reason_suffix}"), &format!("Sent to {target}."))
}

/// Guard (1): append one compact JSONL line per live triage routing decision to
/// `<global>/.state/voice-front-triage.jsonl` for held-out accuracy scoring.
#[allow(clippy::too_many_arguments)]
fn append_triage_ledger(
    store: &ChatStore,
    ask_id: &str,
    row_id: Option<&str>,
    utterance: &str,
    target_seat: &str,
    cc: &[String],
    confidence: Option<f64>,
    fallback: bool,
    reason: &str,
    latency_ms: u64,
) {
    let state_dir = store.fleet_global().join(".state");
    if let Err(e) = std::fs::create_dir_all(&state_dir) {
        eprintln!("fleetd-console: voice-front triage ledger mkdir failed: {e}");
        return;
    }
    let ledger_path = state_dir.join("voice-front-triage.jsonl");
    let ts = UtcTimestamp::now().map(UtcTimestamp::format_utc_seconds).unwrap_or_default();
    let entry = json!({
        "ts": ts,
        "ask_id": ask_id,
        "row_id": row_id,
        "ask_snippet": clip_chars(&single_line(utterance), 140),
        "target_seat": target_seat,
        "cc": cc,
        "confidence": confidence,
        "fallback": fallback,
        "reason": clip_chars(&single_line(reason), 140),
        "elapsed_ms": latency_ms,
    });
    let mut line = entry.to_string();
    line.push('\n');
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).append(true);
    match fleetd_infra::fs::open_no_follow(&ledger_path, &mut opts, true) {
        Ok(mut f) => {
            if let Err(e) = f.write_all(line.as_bytes()) {
                eprintln!("fleetd-console: voice-front triage ledger write failed: {e}");
            }
        }
        Err(e) => eprintln!("fleetd-console: voice-front triage ledger open failed: {e}"),
    }
}

fn append_front_say(store: &ChatStore, front_seat: &str, text: &str) -> Result<(), String> {
    let opts = PostOptions { origin: Some("voice-front".into()), ..Default::default() };
    chat_dm(store, front_seat, front_seat, text, &opts)
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// File stamp used to skip unchanged room files without reading.
type RoomStamp = fleetd_infra::filecache::FileStamp;

fn room_file_stamp(store: &ChatStore, room: &str) -> Option<RoomStamp> {
    let meta = std::fs::symlink_metadata(store.room_path(room)).ok()?;
    if !meta.is_file() {
        return None;
    }
    Some(fleetd_infra::filecache::FileStamp::from_meta(&meta))
}

// Do not mark a reply seen if it landed between the snapshot and the first stat.
fn observed_stamp(read: Option<(u64, u64, u64)>, stamp: Option<RoomStamp>) -> Option<RoomStamp> {
    stamp.filter(|s| read == Some((s.dev, s.ino, s.len)))
}

static VOICE_WATCH_WARNED: AtomicBool = AtomicBool::new(false);

/// Event-driven watcher over `room` using `RoomWatch` + `WakePlane`: waits until the room file's
/// stamp changes, then reads only appended tail bytes (falling back to a full `read_checked` only
/// on rotation/truncation), and speaks a short follow-up into `dm-<voice_front_seat>` when a reply
/// carrying `reply_to == forwarded_id` lands.
fn watch_and_followup(
    store: &ChatStore,
    room: &str,
    forwarded_id: &str,
    owner_name: &str,
    cfg: &FrontConfig,
    closing: &AtomicBool,
) {
    let wake = Arc::new(WakePlane::new());
    let watch = RoomWatch::new(&store.chat_dir, Arc::new(PlaneSink(Arc::clone(&wake))));
    if watch.start() {
        VOICE_WATCH_WARNED.store(false, Ordering::Relaxed);
    } else if let Some(why) = watch.watch_why() {
        if !VOICE_WATCH_WARNED.swap(true, Ordering::Relaxed) {
            eprintln!("fleetd-console: voice-front room watch unavailable, falling back to polling: {why}");
        }
    }
    let deadline = Instant::now() + fleetd_infra::time::safe_duration_secs(cfg.wait_s);

    // Initial bounded check + record the file identity and byte end offset right after our forward.
    let initial = read_checked(store, room);
    if let Some((who, reply_text)) = match_reply_in_slice(initial.refs(), forwarded_id, owner_name, true) {
        let followup = build_followup_speech(&who, &reply_text, cfg);
        if let Err(e) = append_front_say(store, &cfg.seat, &followup) {
            eprintln!("fleetd-console: voice-front followup write failed: {e}");
        }
        return;
    }
    let mut last_identity = initial.identity;
    let mut last_end = initial.ends.last().copied().unwrap_or(0);
    drop(initial);
    let mut last_stamp = observed_stamp(last_identity, room_file_stamp(store, room));

    loop {
        if closing.load(Ordering::SeqCst) || Instant::now() >= deadline {
            return;
        }
        // Stay parked until the room file stamp actually changes (no redundant full scans on idle wakeups).
        let token = wake.token();
        let remaining = deadline.saturating_duration_since(Instant::now());
        let step = remaining.min(WATCH_STEP);
        let _woke = wake.changed(token, step);
        let now_stamp = room_file_stamp(store, room);
        if now_stamp == last_stamp {
            continue;
        }
        last_stamp = now_stamp;

        let found = match (last_identity, now_stamp) {
            (Some((prev_dev, prev_ino, _)), Some(stamp))
                if stamp.dev == prev_dev && stamp.ino == prev_ino && stamp.len > last_end =>
            {
                let (dev, ino, len) = (stamp.dev, stamp.ino, stamp.len);
                match read_appended_rows(store, room, last_end, (dev, ino, len)) {
                    Ok((tail_rows, advanced_end)) => {
                        last_end = advanced_end;
                        last_identity = Some((dev, ino, len));
                        let refs: Vec<&Row> = tail_rows.iter().collect();
                        match_reply_in_slice(refs, forwarded_id, owner_name, false)
                    }
                    Err(_) => {
                        let checked = read_checked(store, room);
                        last_identity = checked.identity;
                        last_end = checked.ends.last().copied().unwrap_or(0);
                        match_reply_in_slice(checked.refs(), forwarded_id, owner_name, true)
                    }
                }
            }
            _ => {
                let checked = read_checked(store, room);
                last_identity = checked.identity;
                last_end = checked.ends.last().copied().unwrap_or(0);
                match_reply_in_slice(checked.refs(), forwarded_id, owner_name, true)
            }
        };

        if let Some((who, reply_text)) = found {
            let followup = build_followup_speech(&who, &reply_text, cfg);
            if let Err(e) = append_front_say(store, &cfg.seat, &followup) {
                eprintln!("fleetd-console: voice-front followup write failed: {e}");
            }
            return;
        }
    }
}

/// Read only the bytes appended past `offset` in `room` and parse complete newline-delimited rows.
fn read_appended_rows(
    store: &ChatStore, room: &str, offset: u64, (dev, ino, len): (u64, u64, u64),
) -> std::io::Result<(Vec<Row>, u64)> {
    // fail-open-allow: Err propagates to watch_and_followup which falls back to read_checked(store, room).
    let mut file = fleetd_infra::fs::open_no_follow(
        &store.room_path(room), std::fs::OpenOptions::new().read(true), true,
    )?;
    let meta = file.metadata()?;
    if !meta.is_file() || (meta.dev(), meta.ino()) != (dev, ino) || meta.len() < len {
        return Err(std::io::Error::other("room changed during tail read"));
    }
    file.seek(SeekFrom::Start(offset))?;
    let mut buf = Vec::new();
    file.take(len.saturating_sub(offset)).read_to_end(&mut buf)?;
    if buf.is_empty() {
        return Ok((Vec::new(), offset));
    }
    // Only advance past complete newline-terminated lines so a concurrent partial write is re-read cleanly.
    let Some(last_nl) = buf.iter().rposition(|&b| b == b'\n') else {
        return Ok((Vec::new(), offset));
    };
    let complete = &buf[..=last_nl];
    let parsed = parse_rows(complete);
    let new_end = offset.saturating_add(complete.len() as u64);
    Ok((parsed.rows, new_end))
}

/// Match ONLY a conversational non-owner reply whose `reply_to` targets `forwarded_id`.
/// Never accepts unrelated rows from the target seat (or replies to a different forwarded ID).
fn match_reply_in_slice(
    rows: Vec<&Row>,
    forwarded_id: &str,
    owner_name: &str,
    require_after_forward: bool,
) -> Option<(String, String)> {
    let mut seen_forward = !require_after_forward;
    for row in rows {
        let id = row.get("id").and_then(Value::as_str).unwrap_or("");
        if require_after_forward && !seen_forward {
            if id == forwarded_id {
                seen_forward = true;
            }
            continue;
        }
        if id == forwarded_id {
            continue;
        }
        if truthy(row.get("ack")) || truthy(row.get("react")) {
            continue;
        }
        let from = row.get("from").and_then(Value::as_str).unwrap_or("").trim();
        let text = row.get("text").and_then(Value::as_str).unwrap_or("").trim();
        if from.is_empty() || text.is_empty() || from.eq_ignore_ascii_case(owner_name) {
            continue;
        }
        if is_noise_text(text) {
            continue;
        }
        let reply_to = row.get("reply_to").and_then(Value::as_str).unwrap_or("").trim();
        if !reply_to.is_empty() && reply_to == forwarded_id {
            return Some((from.to_owned(), text.to_owned()));
        }
    }
    None
}

fn build_followup_speech(who: &str, reply_text: &str, cfg: &FrontConfig) -> String {
    let clean = single_line(reply_text);
    if clean.chars().count() <= DIRECT_FOLLOWUP_CHARS {
        return format!("{who} says: {clean}");
    }
    let body = no_think_chat_body(
        &cfg.model,
        cfg.max_tokens,
        vec![
            json!({"role": "system", "content": FOLLOWUP_SYSTEM_RULES}),
            json!({"role": "user", "content": format!("{who}: {reply_text}")}),
        ],
    );
    let endpoint = chat_completions_url(&cfg.url);
    let timeout = fleetd_infra::time::safe_duration_secs(cfg.timeout_s);
    if let Some(summary) = call_chat_completion(&endpoint, &body, timeout) {
        let spoken = single_line(strip_leading_think_block(&summary));
        if !spoken.is_empty() {
            return format!("{who} replied: {}", clip_chars(&spoken, 260));
        }
    }
    format!("{who} replied: {}", clip_chars(&clean, 220))
}

fn strip_leading_think_block(s: &str) -> &str {
    let mut text = s.trim();
    while let Some(rest) = text.strip_prefix("<think>") {
        // A truncated draft has no final answer. Use the caller's ordinary empty-output fallback.
        let Some((_, after)) = rest.split_once("</think>") else { return "" };
        text = after.trim_start();
    }
    text
}

fn is_noise_text(text: &str) -> bool {
    let s = text.trim();
    s.is_empty() || s.starts_with('[') || (s.starts_with('{') && s.ends_with('}'))
}

fn single_line(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn clean_spoken(s: &str, fallback: &str) -> String {
    let line = single_line(s);
    if line.is_empty() {
        fallback.to_owned()
    } else {
        clip_chars(&line, 360)
    }
}

fn clip_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_owned();
    }
    let kept: String = s.chars().take(max_chars.saturating_sub(1)).collect();
    format!("{kept}…")
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn reply_appended_before_first_stat_still_needs_reading() {
        let stamp = |dev: u64, ino: u64, len: u64| fleetd_infra::filecache::FileStamp {
            dev, ino, len, mtime: 0, mtime_nsec: 0, ctime: 0, ctime_nsec: 0,
        };
        let snapshot = Some((1, 2, 100));
        let unchanged = Some(stamp(1, 2, 100));
        let appended = Some(stamp(1, 2, 160));
        assert_eq!(observed_stamp(snapshot, unchanged), unchanged);
        assert_ne!(observed_stamp(snapshot, appended), appended);
        assert_eq!(observed_stamp(snapshot, Some(stamp(1, 3, 100))), None);
    }

    #[test]
    fn chat_completions_url_normalizes_base_v1_and_full_paths() {
        assert_eq!(chat_completions_url("http://ear-host:8082"), "http://ear-host:8082/v1/chat/completions");
        assert_eq!(chat_completions_url("http://ear-host:8082/v1/"), "http://ear-host:8082/v1/chat/completions");
        assert_eq!(
            chat_completions_url("http://ear-host:8082/v1/chat/completions"),
            "http://ear-host:8082/v1/chat/completions"
        );
    }

    // danger: reached-people: a long question is answered over a second late, or from a status that is minutes old
    #[test]
    fn a_long_question_keeps_the_status_of_its_warm_up_for_three_minutes_at_most() {
        let root = std::env::temp_dir().join(format!("fleetd-console-warm-digest-{}", std::process::id()));
        std::fs::create_dir_all(root.join("chat")).unwrap();
        let page = crate::ChatPage::new(&root.join("chat"), &root);
        let front = &page.voice_front;
        let status = |now: &str| LiveDigest { loop_now: now.to_owned(), ..Default::default() };
        let now = Instant::now();
        let warm = front_messages(&front.digest(now - Duration::from_secs(40), true, || status("old")));
        assert_ne!(front_messages(&front.digest(now, false, || status("new"))), warm, "nothing heard: 40 s is too old");
        // His words come in after 40 s of speech, over the real transcription call (no server is set here).
        assert_eq!(page.voice_stt(b"RIFF", "audio/wav", None).0, 503);
        assert_eq!(front_messages(&front.digest(now, false, || status("new"))), warm, "the ask begins with the same bytes");
        front.heard(now + Duration::from_secs(130));
        assert_eq!(front.digest(now + Duration::from_secs(139), false, || status("new")).loop_now, "old");
        assert_eq!(front.digest(now + Duration::from_secs(141), false, || status("new")).loop_now, "new", "never past three minutes");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn voice_front_never_routes_a_truncated_draft() {
        let draft = r#"<think>{"action":"answer","say":"Not final"}"#;
        assert_eq!(parse_decision(draft), parse_decision(""));
        assert_eq!(parse_decision(&format!("<think>first</think> {draft}")), parse_decision(""));
    }

    #[test]
    fn parse_decision_handles_answer_forward_and_malformed_failsafe() {
        assert_eq!(
            parse_decision(r#"{"action":"answer","say":"All six gates are green."}"#),
            FrontDecision::Answer { say: "All six gates are green.".into() }
        );
        assert_eq!(
            parse_decision(r#"{"action":"forward","target_seat":"@worker-one","cc":["@worker-two"],"confidence":0.85,"reason":"queue fix","say":"Sent to worker-one."}"#),
            FrontDecision::Forward {
                to: Some("worker-one".into()),
                cc: vec!["worker-two".into()],
                confidence: Some(0.85),
                reason: "queue fix".into(),
                say: "Sent to worker-one.".into(),
                parse_fallback: false,
            }
        );
        assert_eq!(
            parse_decision("not json at all"),
            FrontDecision::Forward {
                to: None,
                cc: Vec::new(),
                confidence: None,
                reason: "malformed model output".into(),
                say: "Asking the lead.".into(),
                parse_fallback: true,
            }
        );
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

    #[test]
    fn no_think_chat_body_sets_all_thinking_off_knobs_and_strips_think_block() {
        let body = no_think_chat_body(
            "qwen4-35b-a3b",
            140,
            vec![json!({"role": "user", "content": "status?"})],
        );
        assert_eq!(body["chat_template_kwargs"]["enable_thinking"], json!(false));
        assert_eq!(body["enable_thinking"], json!(false));
        assert_eq!(body["reasoning_effort"], json!("none"));
        assert_eq!(body["thinking_token_budget"], json!(0));
        assert_eq!(
            parse_decision(
                "<think>ignore {bad json} here</think>\n{\"action\":\"answer\",\"say\":\"All green.\"}"
            ),
            FrontDecision::Answer { say: "All green.".into() }
        );
    }
}
