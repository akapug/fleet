
use crate::settings::Settings;
use crate::store::{slug, DM_PREFIX};
use serde_json::{Map, Value};
use std::path::Path;

const KEY: &str = "chat.room_names";

fn named(s: &str) -> bool {
    s.chars().any(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn pairs(settings: &Settings) -> Vec<(String, String)> {
    settings.words(KEY).iter().filter_map(|w| w.split_once('='))
        // Reject empty or punctuation-only sides before `slug()`, which maps empty slugs to "default".
        .filter(|(k, n)| named(k) && named(n))
        .map(|(k, n)| (slug(k), slug(n)))
        // A private lane keeps its own redirect and its own gate (store.rs `resolve_dm_target`).
        .filter(|(k, n)| k != n && !k.starts_with(DM_PREFIX) && !n.starts_with(DM_PREFIX)).collect()
}

/// The room `room` leads to: the key of the room so named, else `room` as given.
pub fn key(settings: &Settings, room: &str) -> String {
    let asked = room.strip_prefix('#').unwrap_or(room);
    if !named(asked) { return room.to_owned(); }
    let asked = slug(asked);
    pairs(settings).into_iter().find(|(_, n)| *n == asked).map_or_else(|| room.to_owned(), |(k, _)| k)
}

/// The name people read for the room `key`.
pub fn shown(settings: &Settings, key: &str) -> String {
    if !named(key) { return key.to_owned(); }
    let wanted = slug(key);
    pairs(settings).into_iter().find(|(k, _)| *k == wanted).map_or_else(|| key.to_owned(), |(_, n)| n)
}

/// [`key`] for a caller that holds only a state root.
pub fn key_at(root: &Path, room: &str) -> String {
    key(&Settings::new(fleetd_infra::fs::effective_settings_root(root)), room)
}

/// `request` with every room it names by its key, or None when it names none by a second name. The front's one door into
/// chat asks this before any op reads the request, so no op holds one room under two names.
/// `chat.post_prepare` resolves `--room` inside `postop::Poster::parse` after body-token protection so `--room <name>` in
/// message text is never rewritten.
pub(crate) fn led(settings: &Settings, op: &str, request: &Map<String, Value>) -> Option<Map<String, Value>> {
    let settings = settings.snapshot();
    if pairs(&settings).is_empty() { return None; }
    let mut out = request.clone();
    let lead = |v: &mut Value| if let Some(k) = v.as_str().map(|r| key(&settings, r)) { *v = Value::String(k); };
    if let Some(room) = out.get_mut("room") { lead(room); }
    for list in ["args", "words"] {
        if list == "args" && op == "chat.post_prepare" { continue; }
        let Some(words) = out.get_mut(list).and_then(Value::as_array_mut) else { continue };
        for i in 0..words.len() {
            if words[i] == "--" { break; }
            if words[i] == "--room" {
                if let Some(room) = words.get_mut(i + 1) { lead(room); }
                break;
            }
            if let Some(rest) = words[i].as_str().and_then(|s| s.strip_prefix("--room=")) {
                let k = key(&settings, rest);
                if k != rest { words[i] = Value::String(format!("--room={k}")); }
                break;
            }
        }
    }
    (&out != request).then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::duty::ChatDuty;
    use fleetd_infra::duty::{Call, Duty, Roster};
    use serde_json::json;
    use std::time::{Duration, Instant};

    struct EmptyRoster;
    impl Roster for EmptyRoster {
        fn known(&self, _: &str) -> Option<bool> { None }
    }

    #[test]
    fn room_names_reject_empty_sides_and_never_rewrite_post_body_words() {
        let root = std::env::temp_dir().join(format!("g5-roomname-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("chat")).unwrap();
        std::fs::write(
            root.join("settings.json"),
            json!({"chat.room_names": ["ops=works", "ops=works.1", "ops=", "=ghost", "ops=!!!"]}).to_string(),
        ).unwrap();
        let settings = Settings::new(&root);
        // Empty or punctuation-only side of KEY=NAME must never hijack "default", empty room strings, or shown names.
        assert_eq!(key(&settings, ""), "", "empty room must stay empty");
        assert_eq!(key(&settings, "!!!"), "!!!", "punctuation-only room must stay untouched");
        assert_eq!(key(&settings, "default"), "default", "malformed ops= or ops=!!! must never hijack default");
        assert_eq!(key(&settings, "ghost"), "ghost", "empty key must be ignored");
        assert_eq!(key(&settings, "Works"), "ops", "uppercase room alias must map to canonical key");
        assert_eq!(key(&settings, "#Works"), "ops", "hash-prefixed uppercase room alias must map to canonical key");
        assert_eq!(key(&settings, "works.1"), "ops", "dot-containing room alias must normalize via slug before lookup");
        assert_eq!(shown(&settings, "ops"), "works", "valid mapping must not be overwritten by empty name");
        assert_eq!(shown(&settings, "Ops"), "works", "uppercase key must still resolve its display name");

        // A post whose body mentions `--room works` must keep the body intact while still routing `--room works` to ops.
        let duty = ChatDuty::new(&root.join("chat"), &root);
        duty.store().ensure_dirs().unwrap();
        let pk = fleetd_infra::crypto::hex_encode(&fleetd_infra::crypto::ed25519_public_key(&[0x11; 32]));
        let caller = json!({"principal_id": "p-bob", "name": "bob", "public_key_hex": pk});
        let req = json!({
            "verb": "post",
            "id": "1111222233334444",
            "args": ["--room", "works", "run", "fleet", "chat", "read", "--room", "works"]
        });
        let ans = duty.call(&Call {
            op: "chat.post_prepare",
            request: req.as_object().unwrap(),
            caller: Some(&caller),
            roster: &EmptyRoster,
            deadline: Instant::now() + Duration::from_secs(10),
        }).expect("post_prepare succeeds");
        assert_eq!(ans["room"], json!("ops"), "target room routes to key ops: {ans}");
        assert_eq!(ans["row"]["text"], json!("run fleet chat read --room works"), "body must keep --room works verbatim: {ans}");
        // Also verify `led` rewrites `--room=works` and stops after the first `--room` flag.
        let cli_req = json!({"words": ["chat", "seats", "--room=works"]});
        let led_cli = led(&settings, "cli.run", cli_req.as_object().unwrap()).expect("replaces --room=works");
        assert_eq!(led_cli["words"], json!(["chat", "seats", "--room=ops"]));
        let _ = std::fs::remove_dir_all(&root);
    }
}

