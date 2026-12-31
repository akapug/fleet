//! The settings the voice reads, afresh for each turn.

use super::tone::Tone;
use fleetd_chat::settings::Settings as ChatSettings;
use serde_json::Value;
#[cfg(test)]
use serde_json::{json, Map};

/// Virtual DM seat name for the fast voice front lane.
const DEFAULT_FRONT_SEAT: &str = "voice-front";
/// What the Calls page says while no model is named.
pub(crate) const NO_MODEL: &str = "Calls need a model that answers: set console.voice_front_url.";
/// Default model name sent to the fast front OpenAI-compatible endpoint (`console.voice_front_model`).
const DEFAULT_FRONT_MODEL: &str = "qwenlocal";
/// Default ordinary chat room for forwarded deep asks (`console.voice_front_room`).
const DEFAULT_FRONT_ROOM: &str = "main";
/// Default fast-model HTTP timeout in seconds (`console.voice_front_timeout_s`).
const DEFAULT_TIMEOUT_S: f64 = 4.0;
const MIN_TIMEOUT_S: f64 = 0.2;
const MAX_TIMEOUT_S: f64 = 15.0;
/// Default follow-up wait budget in seconds.
const DEFAULT_WAIT_S: f64 = 600.0;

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
    /// A turn goes to the model with one tool (`one_loop`, `console.voice_one_loop`), not through the look-ups.
    pub one_loop: bool,
    /// Default starting tone before the owner changes it by word (persisted in `<state>/voice-calls/tone`).
    pub tone: Tone,
}

/// The settings with which a test of another module gives the voice a model at `url` that answers in one piece.
#[cfg(test)]
pub(crate) fn asks_at(url: &str) -> Map<String, Value> {
    [("console.voice_front_url", url), ("console.voice_front_room", "main")].into_iter().map(|(k, v)| (k.to_owned(), json!(v))).collect()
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
                let words: Vec<String> = if let Some(arr) = v.as_array() {
                    arr.iter().filter_map(Value::as_str).map(str::to_owned).collect()
                } else if let Some(s) = v.as_str() {
                    vec![s.to_owned()]
                } else {
                    Vec::new()
                };
                fleetd_infra::assistant::effective_command(&words)
                    .into_iter()
                    .next()
                    .map(|s| s.to_ascii_lowercase())
            })
            .unwrap_or_default();
        let num = |k: &str, default: f64, min: f64, max: f64| -> f64 {
            settings
                .foreign(k)
                .and_then(|v| v.as_f64().filter(|n| n.is_finite()))
                .unwrap_or(default)
                .clamp(min, max)
        };

        Self {
            url: opt_text("console.voice_front_url"),
            model: text("console.voice_front_model", DEFAULT_FRONT_MODEL),
            seat: DEFAULT_FRONT_SEAT.to_owned(),
            room: text("console.voice_front_room", DEFAULT_FRONT_ROOM),
            lead: opt_text("console.voice_front_lead"),
            loop_md: opt_text("console.voice_front_loop_md"),
            node_seat: opt_text("land.late.node_seat"),
            assistant_name,
            timeout_s: num("console.voice_front_timeout_s", DEFAULT_TIMEOUT_S, MIN_TIMEOUT_S, MAX_TIMEOUT_S),
            wait_s: DEFAULT_WAIT_S,
            one_loop: settings.foreign("console.voice_one_loop").and_then(|v| v.as_bool()).unwrap_or(false),
            tone: Tone::default(),
        }
    }

    /// True when an upstream model URL is configured so the voice-front DM lane is active.
    pub(crate) fn enabled(&self) -> bool {
        !self.url.is_empty()
    }
}
