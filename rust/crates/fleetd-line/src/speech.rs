//! Passing speech on an outbound line. Only a notice travels on the stream. The home
//! checks may-ask at claim time; its answer still has to pass this line's caller list.
use crate::{wire::enc, Callers, Curl, Join, SELF};
use fleetd_chat::settings::Settings;
use fleetd_infra::{crypto, http, settings_keyed, time::Deadline};
use fleetd_room::{wire::ProjectView, ActorSort};
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::{atomic::{AtomicUsize, Ordering}, Arc, Weak};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[derive(Clone, Copy, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
enum Op { Hear, Speak }

#[derive(Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Notice {
    id: String,
    project: String,
    room: String,
    op: Op,
    expires_ms: u64,
}

impl Notice {
    fn deadline(&self) -> Option<Deadline> {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?;
        let left = Duration::from_millis(self.expires_ms).checked_sub(now)?;
        if left.is_zero() || left > Duration::from_secs(1) { return None; }
        Deadline::after(left)
    }

    fn room<'a>(&self, project: &'a ProjectView) -> Option<&'a fleetd_room::wire::RoomView> {
        if self.project.len() > 1024 || self.room.len() > 1024 || !crypto::is_lower_hex(&self.id, 32)
            || self.project.is_empty() || self.project != project.id || self.room.is_empty() { return None; }
        project.rooms.iter().find(|r| r.id == self.room && r.away.is_none())
    }
}

#[derive(Deserialize)]
struct Claim {
    #[serde(flatten)]
    notice: Notice,
    person_id: String,
    #[serde(flatten)]
    input: serde_json::Map<String, Value>,
}

impl Claim {
    fn allowed(&self, notice: &Notice, callers: &Callers, only: Option<&[String]>) -> bool {
        let id = &self.person_id;
        self.notice == *notice && !id.is_empty() && !id.chars().any(|c| c.is_whitespace() || c.is_control())
            && callers.may_call(Some(&ActorSort::Person), id) && only.is_none_or(|list| list.contains(id))
    }
}

#[derive(PartialEq)]
struct Service { url: String, voice: Option<String> }

impl Op {
    fn service(self, settings: &Settings) -> Option<Service> {
        let (mode, _engine, route, key) = match self {
            Self::Hear => ("console.voice_stt", "parakeet", "/api/owner/voice/stt", "console.voice_stt_first_url"),
            Self::Speak => ("console.voice_tts", "kokoro", "/api/owner/voice/tts", "console.voice_kokoro_url"),
        };
        // As for the console, an explicit word of another engine (auto, browser_speech, none) or a removed
        // write route wins over a URL. A stored word of no kind the catalog knows — the "browser" of the
        // older day among them — reads as auto, and the named server answers it.
        let word_of = |k: &str| settings.foreign(k).and_then(|v| v.as_str().map(str::to_owned));
        if matches!(word_of(mode).as_deref(), Some("none" | "browser_speech")) { return None; }
        if let Some(routes) = settings.foreign("console.write_routes") {
            let allowed = settings_keyed::resolve_delta(&[route.into()], &routes)
                .map_or_else(|| routes.as_array().is_some_and(|a| a.iter().any(|v| v == route)), |a| a.iter().any(|v| v == route));
            if !allowed { return None; }
        }
        let word = |k| settings.foreign(k)?.as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned);
        let url = word(key)?;
        let host = url.strip_prefix("http://")?.split('/').next()?;
        if host.is_empty() || host.contains('?') || url.contains(['@', '#']) || url.chars().any(|c| c.is_whitespace() || c.is_control()) { return None; }
        let voice = if self == Self::Speak { word("console.voice_kokoro_voice") } else { None };
        Some(Service { url, voice })
    }
}

// Shared across reconnects and all lines. Never queue or wait on the room reader.
static BUSY: AtomicUsize = AtomicUsize::new(0);
struct Slot;
impl Slot {
    fn take() -> Option<Self> {
        BUSY.try_update(Ordering::Relaxed, Ordering::Relaxed, |n| (n < 2).then_some(n + 1)).ok().map(|_| Slot)
    }
}
impl Drop for Slot {
    fn drop(&mut self) { BUSY.fetch_sub(1, Ordering::Relaxed); }
}

pub(crate) struct Relay {
    home: Curl,
    callers: Callers,
    settings: Settings,
    open: Arc<()>,
}

impl Relay {
    pub(crate) fn enabled(join: &Join, home: &Curl, settings: Settings) -> Option<Self> {
        if join.url == SELF || join.url != home.url || home.key.is_empty() { return None; }
        match &join.callers {
            Callers::Everyone => (),
            Callers::Named(ids) if ids.iter().any(|(sort, id)| *sort == ActorSort::Person && !id.is_empty()) => (),
            // Where the home decides (`Callers::Home`), a question is asked for twice before it is let in; speech is not, so it stays out.
            Callers::Named(_) | Callers::Home => return None,
        }
        let current = settings.snapshot();
        if [Op::Hear, Op::Speak].iter().all(|op| op.service(&current).is_none()) { return None; }
        Some(Self { home: home.clone(), callers: join.callers.clone(), settings, open: Arc::new(()) })
    }

    pub(crate) fn offer(&self, project: &ProjectView, data: Value) {
        let Ok(notice) = serde_json::from_value::<Notice>(data) else { return };
        let Some(room) = notice.room(project) else { return };
        let Some(until) = notice.deadline() else { return };
        let Some(slot) = Slot::take() else { return };
        let (home, callers, only) = (self.home.clone(), self.callers.clone(), room.only.clone());
        let (settings, open) = (self.settings.clone(), Arc::downgrade(&self.open));
        let _ = std::thread::Builder::new().name("fleetd-line-speech".into()).spawn(move || {
            let _slot = slot;
            let _ = turn(&home, &callers, only.as_deref(), &settings, &open, notice, until);
        });
    }
}

fn turn(home: &Curl, callers: &Callers, only: Option<&[String]>, settings: &Settings, open: &Weak<()>, notice: Notice, until: Deadline) -> Option<()> {
    let path = format!("/v1/fleet/voice/{}?project={}&room={}", notice.id, enc(&notice.project), enc(&notice.room));
    let current = || {
        open.upgrade()?;
        if until.remaining().is_zero() { return None; }
        notice.op.service(&settings.snapshot())
    };
    let service = current()?;
    let claim: Claim = home.voice(&path, None, until)?;
    if !claim.allowed(&notice, callers, only) || service != current()? { return None; }
    let answer = match notice.op {
        Op::Hear => hear(&service, serde_json::from_value(Value::Object(claim.input)).ok()?, until)?,
        Op::Speak => speak(&service, serde_json::from_value(Value::Object(claim.input)).ok()?, until)?,
    };
    let body = answer.to_string();
    if service != current()? { return None; }
    let done: serde_json::Map<String, Value> = home.voice(&path, Some(&body), until)?;
    done.is_empty().then_some(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Audio {
    audio_b64: String,
    media: String,
    #[serde(default)]
    names: Vec<String>,
}

// The site strips codec parameters and splits the 4096-unit names field on commas or
// newlines. Count the separators too, in JavaScript UTF-16 units, not UTF-8 bytes.
fn clip_fields(media: &str, names: &[String]) -> bool {
    if !matches!(media, "audio/wav" | "audio/webm" | "audio/ogg" | "audio/mp4" | "audio/mpeg" | "audio/flac" | "audio/x-wav")
        || names.len() > 64 { return false; }
    let mut units = names.len().saturating_sub(1);
    for name in names {
        let len = name.encode_utf16().count();
        if len == 0 || len > 128 || name.contains(',') || name.chars().any(char::is_control) { return false; }
        units += len;
    }
    units <= 4096
}

fn hear(service: &Service, input: Audio, until: Deadline) -> Option<Value> {
    let Audio { audio_b64, media, names } = input;
    if !clip_fields(&media, &names) { return None; }
    let audio = crypto::base64_decode(&audio_b64)?;
    if audio.is_empty() || audio.len() > 1 << 20 { return None; }
    let boundary = format!("fleet-{}", crypto::hex_encode(&crypto::random_bytes::<16>().ok()?));
    let mut body = format!("--{boundary}\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\nnemo-parakeet-tdt-0.6b-v3\r\n");
    if !names.is_empty() {
        body.push_str(&format!("--{boundary}\r\nContent-Disposition: form-data; name=\"names\"\r\n\r\n{}\r\n", names.join("\n")));
    }
    body.push_str(&format!("--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"segment\"\r\nContent-Type: {media}\r\n\r\n"));
    let mut body = body.into_bytes();
    body.extend_from_slice(&audio);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    let reply = http::post_reply_bytes(&service.url, &format!("multipart/form-data; boundary={boundary}"), &body, &[], until.remaining()).ok()?;
    let said: Value = serde_json::from_slice(&reply.body).ok()?;
    let transcript = said.get("text")?.as_str()?;
    if transcript.len() > 64 * 1024 { return None; }
    Some(json!({"transcript":transcript}))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Words { text: String }

fn speak(service: &Service, input: Words, until: Deadline) -> Option<Value> {
    if input.text.trim().is_empty() || input.text.chars().count() > 600 { return None; }
    let mut body = json!({"input":input.text,"model":"kokoro","response_format":"wav","speed":1.0,"stream":false});
    if let Some(voice) = &service.voice { body["voice"] = json!(voice); }
    let reply = http::post_reply(&service.url, &body.to_string(), &[], until.remaining()).ok()?;
    if !matches!(reply.content_type.as_str(), "audio/wav" | "audio/mpeg") || reply.body.is_empty() || reply.body.len() > 2 << 20 { return None; }
    Some(json!({"audio_b64":crypto::base64_encode(&reply.body),"media":reply.content_type}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::{Came, Reader};

    #[test]
    fn clip_fields_match_site_media_and_utf16_limits() {
        for media in ["audio/flac", "audio/x-wav", "audio/wav", "audio/mp4", "audio/mpeg", "audio/ogg", "audio/webm"] {
            assert!(clip_fields(media, &["語".repeat(128), "𐐀".repeat(64)]));
        }
        assert!(!clip_fields("audio/webm;codecs=opus", &[]));
        assert!(!clip_fields("audio/wav", &["𐐀".repeat(64) + "a"]));
        assert!(!clip_fields("audio/wav", &["語".repeat(129)]));
        assert!(!clip_fields("audio/wav", &["a\rb".into()]));
        assert!(clip_fields("audio/wav", &vec!["a".into(); 64]));
        assert!(!clip_fields("audio/wav", &vec!["a".into(); 65]));
        assert!(!clip_fields("audio/wav", &vec!["a".repeat(128); 32]));
    }

    fn notice() -> Value {
        json!({"id":"0123456789abcdef0123456789abcdef", "project":"p", "room":"r", "op":"hear", "expires_ms":1})
    }

    // danger: secret: accepting a different caller, room or project would route private speech across audiences.
    #[test]
    fn authenticated_person_only_on_matching_claim() {
        let join = Join::read("local=https://home.invalid callers=P1,agent/P2").unwrap();
        let n: Notice = serde_json::from_value(notice()).unwrap();
        let mut data = notice();
        assert!(serde_json::from_value::<Claim>(data.clone()).is_err());
        for who in ["", " ", "P1 ", "P2", "p1", "P1"] {
            data["person_id"] = json!(who);
            let c: Claim = serde_json::from_value(data.clone()).unwrap();
            assert_eq!(c.allowed(&n, &join.callers, None), who == "P1");
            assert_eq!(c.allowed(&n, &Callers::Everyone, None), matches!(who, "P1" | "P2" | "p1"));
            assert!(!c.allowed(&n, &Callers::Everyone, Some(&[])));
            assert!(!c.allowed(&n, &Callers::Home, None), "the home's word alone lets no speech in");
        }
        for (k, v) in [("project",json!("q")), ("room",json!("x")), ("id",json!("other")), ("expires_ms",json!(2)), ("op",json!("speak"))] {
            let mut other = data.clone();
            other[k] = v;
            assert!(!serde_json::from_value::<Claim>(other).unwrap().allowed(&n, &join.callers, None));
        }
    }

    #[test]
    fn split_voice_is_only_a_notice_for_the_joined_project() {
        let mut reader = Reader::default();
        for line in ["HTTP/1.1 200 OK", "", "event: voice", "data: {\"project\":\"p\",\"room\":\"r\",", "data: \"op\":\"hear\",\"id\":\"0123456789abcdef0123456789abcdef\",\"expires_ms\":1}"] {
            assert!(reader.line(line).is_none());
        }
        let Some(Came::Frame { id: None, event, data }) = reader.line("") else { panic!() };
        assert_eq!(event,"voice");
        assert_eq!(data, notice());
        let n: Notice = serde_json::from_value(data.clone()).unwrap();
        assert!(n.deadline().is_none());
        let mut too_late = notice();
        too_late["expires_ms"] = json!(u64::MAX);
        assert!(serde_json::from_value::<Notice>(too_late).unwrap().deadline().is_none());
        let mut project: ProjectView = serde_json::from_value(json!({"id":"p","name":"local","team_id":"t","agents":[],"rooms":[{"id":"r","name":"general","after":""}]})).unwrap();
        assert!(n.room(&project).is_some());
        project.id = "q".into();
        assert!(n.room(&project).is_none());
        project.id = "p".into();
        project.rooms[0].away = Some(1);
        assert!(n.room(&project).is_none());
        for k in ["person_id","audio_b64","text","url"] {
            let mut invalid = data.clone();
            invalid[k] = json!("no");
            assert!(serde_json::from_value::<Notice>(invalid).is_err());
        }
        for id in ["", "0123456789ABCDEF0123456789ABCDEF", "../foo"] {
            let mut invalid = data.clone();
            invalid["id"] = json!(id);
            project.rooms[0].away = None;
            assert!(serde_json::from_value::<Notice>(invalid).unwrap().room(&project).is_none());
        }
    }
}
