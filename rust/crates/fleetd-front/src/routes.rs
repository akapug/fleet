
use serde::Deserialize;
use std::collections::HashMap;

/// The ledger rows, as committed.
pub const LEDGER: &str = include_str!("../../../../ledger/routes-duty1.jsonl");

/// How the front serves an op today: `Native` (front itself), `NotImplemented` (duty not built yet),
/// `Duty` (plugged through `fleetd_infra::duty`), `Unavailable` (hook frame with no hook engine).
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Serve { Native, NotImplemented, Duty, Unavailable }

/// What kind of word the op is: `Handshake` (hello), `Transport` (ping/hook/page.next), or `Handler`.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Kind { Handshake, Transport, Handler }

/// One row of the table.
#[derive(Clone, Debug, Deserialize)]
pub struct Route {
    pub op: String, pub duty: u8, pub duty_name: String, pub kind: Kind, pub serve: Serve,
    pub authenticated: bool, pub fields: Vec<String>,
    #[serde(default)] pub mutating: bool,
    #[serde(default)] pub writes_by_request: bool,
    #[serde(default)] pub waits: bool,
    /// The data member a list answer streams in ("stdout" or "lines"): a `pages: true` call is answered in pages.
    #[serde(default)] pub pages: Option<String>,
    #[serde(default)] pub deadline_s: Option<f64>,
}

/// The table, by op.
pub struct Table { routes: HashMap<String, Route> }

impl Table {
    /// The compiled-in ledger. A row that does not read is a build defect, caught by this crate's tests.
    pub fn ledger() -> Table { Table::parse(LEDGER).expect("ledger/routes-duty1.jsonl reads (routes::tests)") }

    pub fn parse(text: &str) -> Result<Table, String> {
        let mut routes = HashMap::new();
        for (n, line) in text.lines().enumerate().filter(|(_, l)| !l.trim().is_empty()) {
            let ln = n + 1;
            let route: Route = fleetd_infra::json::decode(line.as_bytes()).map_err(|e| format!("ledger line {ln}: {e}"))?;
            if crate::duty_name(route.duty) != Some(route.duty_name.as_str()) {
                return Err(format!("ledger line {ln}: {} names duty {} as {:?}, PLAN.md does not", route.op, route.duty, route.duty_name));
            }
            if route.deadline_s.is_some_and(|s| !s.is_finite() || s <= 0.0 || std::time::Duration::try_from_secs_f64(s).is_err()) {
                return Err(format!("ledger line {ln}: {} has invalid deadline_s", route.op));
            }
            let op = route.op.clone();
            if routes.insert(op.clone(), route).is_some() { return Err(format!("ledger line {ln}: {op} has two rows")); }
        }
        Ok(Table { routes })
    }

    pub fn get(&self, op: &str) -> Option<&Route> { self.routes.get(op) }
    pub fn len(&self) -> usize { self.routes.len() }
    pub fn is_empty(&self) -> bool { self.routes.is_empty() }
    pub fn iter(&self) -> impl Iterator<Item = &Route> { self.routes.values() }

    /// Effective client read deadline in ms for `op` from `client.op_deadline_ms`, floored at the
    /// op's handler deadline (`route.deadline_s` or `handler_default`) so a write is never cut
    /// while its handler still runs (parity with kept Go client `go/client/internal/sock/opdeadline.go`).
    pub(crate) fn client_op_deadline_ms(
        &self,
        op: &str,
        settings: &serde_json::Map<String, serde_json::Value>,
        handler_default: std::time::Duration,
    ) -> u64 {
        let map = settings.get("client.op_deadline_ms").and_then(serde_json::Value::as_object);
        let star = map
            .and_then(|m| m.get("*"))
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(2_000);
        let configured = map
            .and_then(|m| m.get(op))
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(star);
        let floor_ms = self
            .routes
            .get(op)
            .filter(|r| r.mutating || r.writes_by_request)
            .map(|r| {
                r.deadline_s
                    .map(|s| (s * 1_000.0).ceil() as u64)
                    .unwrap_or_else(|| handler_default.as_millis() as u64)
            })
            .unwrap_or(0);
        configured.max(floor_ms)
    }
}

/// Whether `op` is a long-poll wait route (`waits: true` in `ledger/routes-duty1.jsonl`:
/// `chat.wait`, `replica.since`). Cached once from the compiled-in ledger.
pub(crate) fn is_wait(op: &str) -> bool {
    static WAITS: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    let ops = WAITS.get_or_init(|| {
        let mut list: Vec<String> = Table::ledger().iter().filter(|r| r.waits).map(|r| r.op.clone()).collect();
        list.sort();
        list
    });
    ops.binary_search_by(|s| s.as_str().cmp(op)).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_ledger_reads_and_names_each_duty_as_plan_does() {
        let table = Table::ledger();
        assert!(
            table.len() >= 97,
            "every routed op, and the transport's own words: {}",
            table.len()
        );
        for op in [
            "hello",
            "ping",
            "hook",
            "page.next",
            "session.whoami",
            "chat.wait",
            "settings.get",
            "cli.run",
        ] {
            assert!(table.get(op).is_some(), "{op}");
        }
        for r in table.iter().filter(|r| r.mutating) {
            assert!(r.authenticated, "{} writes, so it must need a key", r.op);
        }
    }

    #[test]
    fn an_op_takes_every_field_its_client_sends() {
        let table = Table::ledger();
        for (op, sent) in [
            ("chat.pending", &["seat", "session", "outbound", "withdraw", "expire_older"][..]),
            // `parseChatReadArgs` (go/client/cmd/fleet/main.go): `--json` was served by the duty and refused here.
            ("chat.read", &["client", "session", "dm", "positional", "full", "short", "json", "room", "seat", "last", "limit", "since",
                            "after", "recent", "id", "seq", "offset", "artifact", "reviewed-tip", "output"]),
            // `runSettingsRevert`, the same file: `--default` likewise.
            ("settings.revert", &["key", "keys", "all", "default", "because", "expected_version", "held_by", "accept_loss"]),
        ] {
            let fields = table.get(op).expect(op).fields.clone();
            for f in sent {
                assert!(fields.iter().any(|x| x == f), "{op} {f}: {fields:?}");
            }
        }
    }

    #[test]
    fn what_the_front_serves_natively_is_what_the_ledger_says() {
        let table = Table::ledger();
        let mut native: Vec<&str> = table
            .iter()
            .filter(|r| r.serve == Serve::Native)
            .map(|r| r.op.as_str())
            .collect();
        native.sort();
        let mut served: Vec<&str> = crate::server::TRANSPORT_OPS
            .iter()
            .chain(crate::duty::FRONT_OPS.iter())
            .chain([fleetd_infra::duty::WORDS_OP].iter())
            .copied()
            .collect();
        served.sort();
        assert_eq!(native, served);
        let unavailable: Vec<String> = table
            .iter()
            .filter(|r| r.serve == Serve::Unavailable)
            .map(|r| r.op.clone())
            .collect();
        assert_eq!(
            unavailable,
            vec!["hook".to_string()],
            "only a hook frame answers unavailable"
        );
    }

    #[test]
    fn a_row_naming_a_duty_wrongly_or_twice_is_refused() {
        let row = r#"{"op":"x.y","duty":9,"duty_name":"chat + melds","kind":"handler","serve":"not_implemented","authenticated":true,"fields":[]}"#;
        assert!(Table::parse(row).is_ok());
        assert!(Table::parse(&format!("{row}\n{row}")).is_err());
        assert!(Table::parse(&row.replace("chat + melds", "chat")).is_err());
    }
}

#[cfg(test)]
mod hardening_tests {
    use super::*;

    #[test]
    fn hardening_parse_rejects_nonpositive_and_overflow_deadline_s() {
        for bad in [1e300_f64, -1.0, 0.0] {
            let row = serde_json::json!({
                "op": "x.y",
                "duty": 9,
                "duty_name": "chat + melds",
                "kind": "handler",
                "serve": "not_implemented",
                "authenticated": true,
                "fields": [],
                "deadline_s": bad,
            })
            .to_string();
            assert!(
                Table::parse(&row).is_err(),
                "deadline_s={bad} must be rejected at parse time"
            );
        }
    }

    #[test]
    fn client_op_deadline_ms_reads_override_and_floors_at_handler_deadline() {
        let table = Table::ledger();
        let mut settings = serde_json::Map::new();
        settings.insert(
            "client.op_deadline_ms".into(),
            serde_json::json!({ "*": 2500, "chat.post": 45000, "task.add": 5000 }),
        );
        let default_h = std::time::Duration::from_secs(30);
        assert_eq!(table.client_op_deadline_ms("chat.post", &settings, default_h), 45_000);
        // Mutating op with configured 5000ms is floored at 30_000ms handler deadline.
        assert_eq!(table.client_op_deadline_ms("task.add", &settings, default_h), 30_000);
        // Read op falls back to "*" override (2500ms).
        assert_eq!(table.client_op_deadline_ms("hello", &settings, default_h), 2_500);
    }
}
