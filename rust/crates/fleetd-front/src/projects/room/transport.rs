//! The signed take-in door only. No settings, credential loading or CLI activation here.
use fleetd_chat::shared_rooms::{MoveAuthorization, MoveInventory, MoveLook, MoveSite, SignedTakeIn};
use fleetd_chat::{ChatError, Result};
use fleetd_infra::{child, crypto, curlcfg::curl_quote};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::time::Duration;
use std::process::Command;

const WORD: &str = "/auth/take-in/word";
const MAX: usize = 4 * 1024 * 1024;
type Client = fn(&mut Command, &[u8]) -> Option<Vec<u8>>;

pub(super) struct HttpsMoveSite {
    origin: String,
    project: String,
    path: String,
    client: Client,
    approval: Option<(String, Approval)>,
}

fn refused() -> ChatError { ChatError::InvalidInput("room move: destination or reply refused".into()) }

/// A refusal with the site's own sentence (`why`) after it, when it gave one that is plain text and short. Nothing else of
/// its answer is shown.
fn refused_as(reply: &Value) -> ChatError {
    match reply["why"].as_str() {
        Some(why) if !why.trim().is_empty() && why.len() <= 300 && !why.chars().any(char::is_control) =>
            ChatError::InvalidInput(format!("room move: destination or reply refused: {why}")),
        _ => refused(),
    }
}

enum Approval { Press, Confirmed(u64) }

fn now_ms() -> u64 { (fleetd_infra::time::now_epoch() * 1000.0).ceil() as u64 }

fn curl(cmd: &mut Command, config: &[u8]) -> Option<Vec<u8>> {
    // One extra byte past body + status so a clipped response can never look complete.
    let got = child::capped(cmd, Some(config), Duration::from_secs(35), MAX + 5).ok()?;
    got.ok().then_some(got.out)
}

impl HttpsMoveSite {
    pub(super) fn new(configured: Option<&str>, project: &str) -> Result<Self> {
        let origin = configured.ok_or_else(refused)?;
        let host = origin.strip_prefix("https://").ok_or_else(refused)?;
        if host.len() > 253 || !host.ends_with(".invalid") || host.split('.').any(|label| {
            label.is_empty() || label.len() > 63 || label.starts_with('-') || label.ends_with('-')
                || !label.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        }) {
            return Err(refused());
        }
        let path = SignedTakeIn::project_path(project).ok_or_else(refused)?;
        Ok(Self { origin: origin.into(), project: project.into(), path, client: curl, approval: None })
    }

    fn check(&self, req: &SignedTakeIn, word: bool) -> Result<Value> {
        let path = if word { WORD } else { &self.path };
        if req.origin != self.origin || req.path != path || req.body.len() > if word { 4096 } else { MAX }
            || !crypto::is_lower_hex(&req.key, 64) || !crypto::is_lower_hex(&req.signature, 128)
            || !(1..=12).contains(&req.time.len()) || !req.time.bytes().all(|b| b.is_ascii_digit())
            || !req.body.starts_with('{') { return Err(refused()); }
        serde_json::from_str(&req.body).map_err(|_| refused())
    }

    // As in projects/rules.rs, curl sees the entire request through stdin, not argv.
    // Never rebuild signed bytes from the parsed object. Never return curl diagnostics, and of the server's words only its sentence ([`refused_as`]).
    fn post(&self, req: &SignedTakeIn) -> Result<(u16, Value)> {
        let mut config = Vec::new();
        let mut line = |name: &str, value: &str| {
            config.extend_from_slice(name.as_bytes());
            config.extend_from_slice(b" = ");
            curl_quote(&mut config, value.as_bytes());
            config.push(b'\n');
        };
        line("url", &format!("{}{}", self.origin, req.path));
        line("header", "Content-Type: application/json");
        line("header", &format!("x-hub-key: {}", req.key));
        line("header", &format!("x-hub-time: {}", req.time));
        line("header", &format!("x-hub-signature: {}", req.signature));
        line("data-binary", &req.body);
        let mut cmd = Command::new("curl");
        cmd.env_clear().env("PATH", "/usr/local/bin:/usr/bin:/bin")
            .args(["-q", "--silent", "--globoff", "--proto", "=https", "--max-redirs", "0", "--connect-timeout", "10",
                "--max-time", "30", "--max-filesize", &MAX.to_string(), "--write-out", "\n%{http_code}", "--config", "-"]);
        let bytes = (self.client)(&mut cmd, &config).ok_or_else(refused)?;
        if bytes.len() > MAX + 4 { return Err(refused()); }
        let (body, status) = std::str::from_utf8(&bytes).ok().and_then(|s| s.rsplit_once('\n')).ok_or_else(refused)?;
        let status = match status {
            "200" => 200,
            "403" => 403,
            // Only this fixed conflict can choose a local explanation.
            "409" if body == r#"{"error":"done"}"# => 409,
            "400" | "409" => return Err(refused_as(&serde_json::from_str(body).unwrap_or_default())),
            _ => return Err(refused()),
        };
        Ok((status, serde_json::from_str(body).map_err(|_| refused())?))
    }
}

impl MoveSite for HttpsMoveSite {
    fn look(&mut self, origin: &str, inventory: &MoveInventory, move_id: &str, sign: &dyn Fn(&str) -> Result<SignedTakeIn>) -> Result<MoveLook> {
        self.approval = None;
        if origin != self.origin || move_id.is_empty() || move_id.len() > 200 { return Err(refused()); }
        let names: BTreeSet<_> = inventory.agents.iter().map(String::as_str).collect();
        if names.len() > 500 || names.iter().any(|n| n.is_empty() || n.contains(':') || matches!(*n, "owner" | "fleet")) { return Err(refused()); }
        let req = sign(&self.project).map_err(|_| refused())?;
        if self.check(&req, false)? != json!({"move":move_id,"look":true,"names":names}) { return Err(refused()); }
        let (status, reply) = self.post(&req)?;
        if status == 409 { return Err(ChatError::InvalidInput("this room has moved".into())); }
        let mut result = MoveLook { project: self.project.clone(), needs_press: false, taken_agents: vec![] };
        if status == 403 && reply["error"] == "not_allowed" {
            self.approval = Some((req.key, Approval::Press));
            result.needs_press = true;
            return Ok(result);
        }
        if status != 200 || reply["ok"] != true || reply["move"] != move_id { return Err(refused()); }
        let look = &reply["look"];
        if look["empty"] != true { return Err(ChatError::InvalidInput("destination not confirmed empty".into())); }
        let until = look["allowed_until"].as_u64().ok_or_else(refused)?;
        if until < now_ms() + 3_600_000 { return Err(ChatError::InvalidInput("destination approval has less than one hour left".into())); }
        let mut remaining = names;
        for agent in look["taken_agents"].as_array().ok_or_else(refused)? {
            let name = agent.as_str().ok_or_else(refused)?;
            if !remaining.remove(name) { return Err(refused()); }
            result.taken_agents.push(name.to_owned());
        }
        if result.taken_agents.is_empty() { self.approval = Some((req.key, Approval::Confirmed(until))); }
        Ok(result)
    }

    fn authorization(&mut self, req: &SignedTakeIn) -> Result<MoveAuthorization> {
        let (key, approval) = self.approval.take().ok_or_else(refused)?;
        if self.check(req, true)? != json!({"project":self.project}) || req.key != key { return Err(refused()); }
        if let Approval::Confirmed(until) = approval {
            if until < now_ms() + 3_600_000 { return Err(refused()); }
            return Ok(MoveAuthorization::TicketConfirmed);
        }
        let (200, reply) = self.post(req)? else { return Err(refused()) };
        let word = reply["word"].as_str().ok_or_else(refused)?;
        let (until, seal) = word.split_once('.').ok_or_else(refused)?;
        if until.len() != 13 || !until.bytes().all(|b| b.is_ascii_digit()) || !crypto::is_lower_hex(seal, 64)
            || until.parse::<u64>().unwrap_or_default() <= now_ms() { return Err(refused()); }
        Ok(MoveAuthorization::AwaitingPress { word: word.into() })
    }

    fn request(&mut self, req: &SignedTakeIn) -> Result<Value> {
        self.approval = None;
        let body = self.check(req, false)?;
        let id = body["move"].as_str().filter(|id| !id.is_empty() && id.len() <= 200).ok_or_else(refused)?;
        if body.get("back").is_some() {
            if body["back"] != true || body.as_object().is_none_or(|fields| fields.len() != 4)
                || !body["rows"].is_u64() || !body["hash"].as_str().is_some_and(|hash| crypto::is_lower_hex(hash, 64)) { return Err(refused()); }
        } else if body.get("look").is_some() || !(body["receipt"] == true || body["give_up"] == true || body["part"].is_u64()) { return Err(refused()); }
        let reply = match self.post(req)? {
            (200, reply) => reply,
            (409, _) if body == json!({"move":id,"give_up":true}) => return Err(ChatError::InvalidInput(
                "the site has the whole room already: press move again to finish; it is not opened here".into(),
            )),
            (_, reply) => return Err(refused_as(&reply)),
        };
        if reply["ok"] != true || reply["move"] != id { return Err(refused()); }
        Ok(reply)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const SITE: &str = "https://copy.invalid";
    const PART: &str = "/v1/take-in/proj%3Aada%2Fgarden";
    const BODY: &str = r#"{"move":"test","part":1,"of":2,"file":{"text":"a\"b\\c"}}"#;

    fn signed(path: &str, body: &str) -> SignedTakeIn {
        SignedTakeIn { origin: SITE.into(), path: path.into(), key: "b".repeat(64), time: "1700000000".into(), signature: "a".repeat(128), body: body.into() }
    }

    fn site(client: Client) -> HttpsMoveSite {
        let mut site = HttpsMoveSite::new(Some(SITE), "proj:ada/garden").unwrap();
        site.client = client;
        site
    }

    #[test]
    fn no_traffic_without_exact_origin_project_route_and_limits() {
        for origin in [None, Some("https://other.example"), Some("http://copy.invalid"), Some("https://copy.invalid/"), Some("https://copy.invalid@other.invalid"), Some("https://copy.invalid?x"), Some("https://copy.invalid\n")] {
            assert!(HttpsMoveSite::new(origin, "proj:ada/garden").is_err());
        }
        for bad in ["garden", "../P", "proj%3Aada%2Fgarden", "proj:ada/garden/x"] {
            assert!(HttpsMoveSite::new(Some(SITE), bad).is_err());
        }
        let mut site = site(|_, _| panic!("unexpected traffic"));
        for path in [WORD, "/v1/take-in/proj%3Aada%2Fother", "/v1/take-in/proj:ada/garden",
            "/v1/take-in/proj%3aada%2fgarden", "/v1/take-in/proj%253Aada%252Fgarden", "/v1/take-in/proj%3Aada%2Fgarden?x", "/v1/take-in/proj%3Aada%2Fgarden/../Q"] {
            assert!(site.request(&signed(path, BODY)).is_err());
        }
        let mut req = signed(PART, BODY);
        req.origin.push_str(".other.invalid");
        assert!(site.request(&req).is_err());
        let mut req = signed(PART, BODY);
        req.time.push('\n');
        assert!(site.request(&req).is_err());
        assert!(site.request(&signed(PART, &"x".repeat(MAX + 1))).is_err());
        assert!(site.authorization(&signed(WORD, r#"{"project":"Q"}"#)).is_err());
        let inventory = MoveInventory { agents: vec![], rooms: vec![], fleets: vec![], missing_keys: vec![] };
        assert!(site.look("https://other.invalid", &inventory, "test", &|_| panic!("unexpected signing")).is_err());
    }

    #[test]
    fn sends_exact_signed_bytes_on_stdin_only() {
        let mut site = site(|cmd, input| {
            let args: Vec<_> = cmd.get_args().map(|a| a.to_str().unwrap()).collect();
            assert!(args[0] == "-q" && args.contains(&"=https") && args.contains(&"--max-time") && args.contains(&"--max-filesize"));
            assert!(!args.iter().any(|a| matches!(*a, "--location" | "-L" | "-k" | "--insecure") || a.contains("invalid") || a.contains("aaaa") || a.contains("bbbb") || a.contains("1700000000") || a.contains("move")));
            let input = std::str::from_utf8(input).unwrap();
            assert!(input.contains("url = \"https://copy.invalid/v1/take-in/proj%3Aada%2Fgarden\""));
            assert!(input.contains(&format!("x-hub-key: {}", "b".repeat(64))) && input.contains("x-hub-time: 1700000000") && input.contains(&format!("x-hub-signature: {}", "a".repeat(128))));
            let data = input.lines().find_map(|line| line.strip_prefix("data-binary = ")).unwrap();
            assert!(serde_json::from_str::<String>(data).unwrap() == BODY);
            Some(b"{\"ok\":true,\"move\":\"test\",\"done\":false}\n200".to_vec())
        });
        assert_eq!(site.request(&signed(PART, BODY)).unwrap()["done"], false);
    }

    fn answer(value: Value) -> Vec<u8> { format!("{value}\n200").into_bytes() }

    fn look(site: &mut HttpsMoveSite) -> Result<MoveLook> {
        let inventory = MoveInventory { agents: vec!["alpha".into()], rooms: vec![], fleets: vec![], missing_keys: vec![] };
        site.look(SITE, &inventory, "test", &|project| {
            assert_eq!(project, "proj:ada/garden");
            Ok(signed(PART, r#"{"move":"test","look":true,"names":["alpha"]}"#))
        })
    }

    fn clean() -> Value {
        json!({"ok":true,"move":"test","look":{"empty":true,"allowed_until":now_ms()+7_200_000,"taken_agents":[]}})
    }

    // danger: refusal: a spent confirmation or one left over from a failed preflight authorizes a move the site refused.
    #[test]
    fn confirmation_is_single_use_and_a_later_failure_clears_it() {
        let mut site = site(|_, _| Some(answer(clean())));
        let word = signed(WORD, r#"{"project":"proj:ada/garden"}"#);
        assert!(site.authorization(&word).is_err());
        assert!(!look(&mut site).unwrap().needs_press);
        site.client = |_, _| panic!("a clean look needs no word request");
        assert!(matches!(site.authorization(&word), Ok(MoveAuthorization::TicketConfirmed)));
        assert!(site.authorization(&word).is_err());
        let bad: [Client; 9] = [
            |_, _| Some(answer(json!({"ok":true,"move":"test","receipt":null}))),
            |_, _| Some(answer({ let mut v = clean(); v["move"] = json!("other"); v })),
            |_, _| Some(answer({ let mut v = clean(); v["ok"] = json!(false); v })),
            |_, _| Some(answer({ let mut v = clean(); v["look"]["empty"] = json!(false); v })),
            |_, _| Some(answer({ let mut v = clean(); v["look"]["allowed_until"] = json!(now_ms()+3_599_999); v })),
            |_, _| Some(answer({ let mut v = clean(); v["look"]["allowed_until"] = json!(1e13); v })),
            |_, _| Some(answer({ let mut v = clean(); v["look"]["taken_agents"] = json!(["unknown"]); v })),
            |_, _| Some(answer({ let mut v = clean(); v["look"]["taken_agents"] = Value::Null; v })),
            |_, _| Some(b"{\"error\":\"forbidden\"}\n403".to_vec()),
        ];
        for client in bad {
            site.client = |_, _| Some(answer(clean()));
            look(&mut site).unwrap();
            site.client = client;
            assert!(look(&mut site).is_err());
            assert!(site.authorization(&word).is_err());
        }
        site.client = |_, _| Some(answer({ let mut v = clean(); v["look"]["taken_agents"] = json!(["alpha"]); v }));
        assert_eq!(look(&mut site).unwrap().taken_agents, ["alpha"]);
        assert!(site.authorization(&word).is_err());
    }

    #[test]
    fn receipt_and_give_up_use_the_saved_move_without_a_new_look() {
        let mut site = site(|_, _| Some(answer(json!({"ok":true,"move":"test","done":true,"receipt":{"move":"test"}}))));
        assert_eq!(site.request(&signed(PART, r#"{"move":"test","receipt":true}"#)).unwrap()["receipt"]["move"], "test");
        site.client = |_, _| Some(answer(json!({"ok":true,"move":"test","given_up":true})));
        assert_eq!(site.request(&signed(PART, r#"{"move":"test","give_up":true}"#)).unwrap()["given_up"], true);
        site.client = |_, _| Some(answer(json!({"ok":true,"move":"test","back":{"at":1}})));
        let back = json!({"move":"test","back":true,"hash":"a".repeat(64),"rows":200});
        assert_eq!(site.request(&signed(PART, &back.to_string())).unwrap()["back"]["at"], 1);
        let mut mixed = back;
        mixed["give_up"] = json!(true);
        assert!(site.request(&signed(PART, &mixed.to_string())).is_err());
    }

    // danger: refusal: a conflict is mistaken for a completed move or permission to reopen the old room after give-up.
    #[test]
    fn done_explains_only_look_and_give_up_without_admitting_either() {
        let done: Client = |_, _| Some(b"{\"error\":\"done\"}\n409".to_vec());
        let mut site = site(done);
        let give_up = signed(PART, r#"{"move":"test","give_up":true}"#);
        let word = signed(WORD, r#"{"project":"proj:ada/garden"}"#);
        let generic = refused().to_string();
        let error = |text: &str| ChatError::InvalidInput(text.into()).to_string();
        assert_eq!(site.request(&give_up).unwrap_err().to_string(),
            error("the site has the whole room already: press move again to finish; it is not opened here"));
        assert_eq!(look(&mut site).err().unwrap().to_string(), error("this room has moved"));
        assert!(site.approval.is_none());
        for body in [BODY, r#"{"move":"test","receipt":true}"#, r#"{"move":"test","receipt":true,"give_up":true}"#] {
            assert_eq!(site.request(&signed(PART, body)).unwrap_err().to_string(), generic);
        }
        site.client = |_, _| Some(b"{\"error\":\"not_allowed\"}\n403".to_vec());
        assert!(look(&mut site).unwrap().needs_press);
        site.client = done;
        assert_eq!(site.authorization(&word).err().unwrap().to_string(), generic);
        let other: [Client; 4] = [
            |_, _| Some(b"{\"error\":\"busy\"}\n409".to_vec()),
            |_, _| Some(b"{\"error\":\"done\",\"detail\":\"private\"}\n409".to_vec()),
            |_, _| Some(b"private\n409".to_vec()),
            |_, _| Some(b"{\"error\":\"done\"}\n403".to_vec()),
        ];
        for client in other {
            site.client = client;
            assert_eq!(site.request(&give_up).unwrap_err().to_string(), generic);
            assert_eq!(look(&mut site).err().unwrap().to_string(), generic);
        }
    }

    #[test]
    fn a_refused_part_says_the_sites_own_sentence_and_nothing_else_of_it() {
        let says: [(Client, &str); 4] = [
            (|_, _| Some(b"{\"error\":\"refused\",\"why\":\"the file speaks under the name of somebody who is not yours to bring\"}\n409".to_vec()),
                ": the file speaks under the name of somebody who is not yours to bring"),
            (|_, _| Some(b"{\"error\":\"not_allowed\",\"why\":\"the press is a day old: press again\"}\n403".to_vec()), ": the press is a day old: press again"),
            (|_, _| Some(b"{\"error\":\"refused\",\"why\":\"a\\u001b[2Jb\"}\n409".to_vec()), ""),
            (|_, _| Some(b"{\"error\":\"private\",\"why\":7}\n400".to_vec()), ""),
        ];
        for (client, sentence) in says {
            let got = site(client).request(&signed(PART, BODY)).unwrap_err().to_string();
            assert_eq!(got, format!("{}{sentence}", refused()));
        }
    }

    #[test]
    fn a_word_is_not_a_ticket() {
        let mut site = site(|_, input| {
            if std::str::from_utf8(input).unwrap().contains(WORD) {
                Some(answer(json!({"word":format!("{}.{}", now_ms() + 600_000, "c".repeat(64))})))
            } else { Some(b"{\"error\":\"not_allowed\"}\n403".to_vec()) }
        });
        assert!(look(&mut site).unwrap().needs_press);
        assert!(matches!(site.authorization(&signed(WORD, r#"{"project":"proj:ada/garden"}"#)), Ok(MoveAuthorization::AwaitingPress { .. })));
    }

    #[test]
    fn rejects_redirects_bad_responses_and_transport_failure_without_echo() {
        let clients: [Client; 6] = [|_, _| None, |_, _| Some(b"{\"ok\":true,\"move\":\"test\"}\n307".to_vec()),
            |_, _| Some(b"private\n403".to_vec()), |_, _| Some(b"private\n200".to_vec()),
            |_, _| Some(b"{\"ok\":true,\"move\":\"wrong\"}\n200".to_vec()),
            |_, _| Some([vec![b' '; MAX], answer(json!({"ok":true,"move":"test"}))].concat())];
        for client in clients {
            let err = site(client).request(&signed(PART, BODY)).unwrap_err();
            assert!(err.to_string() == refused().to_string());
        }
    }
}
