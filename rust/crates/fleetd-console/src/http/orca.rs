//! The answer is always empty, so Orca never decides for a person. The token is read from Orca's own endpoint file, never
//! from a path a caller names, and is neither logged nor answered. A post that cannot be handed on is dropped.

use super::*;

pub(super) const PATH: &str = "/hook/orca";
/// Orca's own limit on a hook post (HOOK_REQUEST_MAX_BYTES): a larger one it would refuse, so it is read and dropped.
const BODY_MAX: usize = 5 << 18;
/// The most a larger body is read to its end, so its sender gets the empty answer and not a broken connection.
const DRAIN_MAX: usize = 32 << 20;
/// The most an agent waits for Orca.
const WAIT: Duration = Duration::from_millis(800);
/// While `seats.orca_own_hooks_removed` is on, how often a post has Orca's entries taken out again: Orca writes them at
/// each start of it.
const SWEEP_EVERY_S: u64 = 60;
/// Where Orca writes its address of the moment, below the user's home: Linux, then macOS.
const ENDPOINTS: [&str; 2] = [".config/orca/agent-hooks/endpoint.env", "Library/Application Support/orca/agent-hooks/endpoint.env"];

impl Console {
    pub(super) fn orca_post<S: Read>(&self, request: &HttpRequest, body: &mut S, listener: ListenerKind, peer: IpAddr) -> HttpResponse {
        let size = request.header("content-length").and_then(|n| n.parse::<usize>().ok()).unwrap_or(0);
        // A browser names its page's Origin; the hooks of an agent send none.
        let refused = listener != ListenerKind::Loopback || !is_loopback_peer(peer) || request.header("origin").is_some();
        if refused || request.method != "POST" || size > BODY_MAX {
            drain_bounded(&mut body.take(size.min(DRAIN_MAX) as u64), DRAIN_MAX);
            return match () {
                _ if refused => HttpResponse::plain(403, "only an agent on this computer posts here"),
                _ if request.method != "POST" => method_not_allowed_405(),
                _ => nothing(),
            };
        }
        let mut event = vec![0; size];
        if body.read_exact(&mut event).is_ok() { self.hand_to_orca(request, &event); }
        nothing()
    }

    fn hand_to_orca(&self, request: &HttpRequest, event: &[u8]) {
        let said = |names: &[&str]| names.iter().filter_map(|n| request.header(n)).find(|v| !v.is_empty()).unwrap_or("");
        let pane = said(&["x-orca-pane-key", "x-orca-agent-pane"]);
        // Outside an Orca pane there is nothing to tell, and a background job of an agent is no pane's own turn.
        if pane.is_empty() || !said(&["x-claude-job-dir"]).is_empty() { return; }
        let Some(home) = self.store.user_home() else { return };
        self.take_orca_hooks_again();
        let Some(file) = ENDPOINTS.iter().find_map(|at| fleetd_infra::fs::read_regular(&home.join(at)).ok()) else { return };
        let file = String::from_utf8_lossy(&file);
        let word = |key: &str| file.lines().find_map(|l| l.trim().strip_prefix(key)?.strip_prefix('=')).unwrap_or("");
        let Ok(port) = word("ORCA_AGENT_HOOK_PORT").parse::<u16>() else { return };
        let headers: Vec<(String, String)> = [
            ("X-Orca-Agent-Hook-Token", word("ORCA_AGENT_HOOK_TOKEN")),
            ("X-Orca-Pane-Key", pane),
            ("X-Orca-Tab-Id", said(&["x-orca-tab-id"])),
            ("X-Orca-Worktree-Id", said(&["x-orca-worktree-id"])),
            ("X-Orca-Launch-Token", said(&["x-orca-launch-token", "x-orca-agent-launch"])),
            ("X-Orca-Agent-Hook-Env", word("ORCA_AGENT_HOOK_ENV")),
            ("X-Orca-Agent-Hook-Version", word("ORCA_AGENT_HOOK_VERSION")),
        ].into_iter().map(|(name, value)| (name.to_owned(), value.to_owned())).collect();
        // Orca answers 204, which this reads as no reply; either way there is nothing to do with it.
        let url = format!("http://127.0.0.1:{port}/hook/claude");
        let _ = fleetd_infra::http::post_reply_bytes(&url, "application/json", event, &headers, WAIT);
    }

    fn take_orca_hooks_again(&self) {
        static LAST: AtomicU64 = AtomicU64::new(0);
        let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_secs());
        let last = LAST.load(Ordering::Relaxed);
        if now < last.saturating_add(SWEEP_EVERY_S) || LAST.compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed).is_err() { return; }
        let global = self.store.global_dir();
        // Off the agent's wait: a settings file may be another writer's just now.
        thread::spawn(move || {
            if let Some(said) = fleetd_seats::duty::take_orca_hooks(&global) { eprintln!("fleetd: Orca's own hooks: {said}"); }
        });
    }
}

fn nothing() -> HttpResponse { HttpResponse::json(200, Value::Object(Map::new())) }
