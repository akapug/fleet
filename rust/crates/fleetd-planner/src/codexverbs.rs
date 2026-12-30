
use crate::codexstore::Store;
use crate::credhomes::{self, Paths, PlanDecision};
use crate::settings::Settings;
use crate::Verb;
use fleetd_infra::duty::CliAnswer;
use serde_json::Value;
use std::path::Path;

/// quotaverbs.py `CODEX_USAGE`.
pub const USAGE: &str = "usage: fleet codex [list] | pooled | capacity
       fleet codex (unpool | pool) <account> --because TEXT --dry-run
       (pool changes are closed until the standalone proxy enforces native policy)";

const READS: [&str; 3] = ["list", "pooled", "capacity"];
/// The bounds one read of the account inventory and of the chat roster are held to.
const ACCOUNTS_MAX_BYTES: u64 = 16 << 20;
const ROSTER_MAX_BYTES: u64 = 16 << 20;

pub fn serve(call: &Verb, args: &[String]) -> CliAnswer {
    let (verb, rest) = match args.split_first() {
        Some((v, r)) => (v.as_str(), r),
        None => ("list", &[][..]),
    };
    if matches!(verb, "-h" | "--help") {
        return CliAnswer::out(0, USAGE.lines().map(str::to_owned).collect());
    }
    if matches!(verb, "pool" | "unpool") {
        return CliAnswer::refuse(2, format!("fleet codex {verb}: not served on this front: standalone proxy policy readback \
verification around a pool change is not bound here; nothing changed"));
    }
    if !READS.contains(&verb) {
        return CliAnswer::refuse(2, format!("fleet codex {verb} is not served here\n{USAGE}"));
    }
    if let Some(answer) = guard_tail(verb, rest) {
        return answer;
    }
    let settings = match Settings::load(call.state_root) {
        Ok(s) => s,
        Err(why) => return CliAnswer::refuse(1, format!("fleet codex: UNKNOWN: the settings did not read ({why})")),
    };
    let user_home = user_home();
    let p = credhomes::paths(&settings, &settings.path(call.state_root, "planner.seats_dir"), Some(&user_home));
    let store = Store::new(call.state_root);
    let mut out = Vec::new();
    let (rc, notes) = match verb {
        "list" => (list(&p, &store, &settings, &mut out), Vec::new()),
        "pooled" => pooled(&p, &store, &mut out),
        _ => capacity(call, &p, &store, &settings, &mut out),
    };
    CliAnswer { lines: out, notes, rc }
}

/// argv.py `guard_tail` with no flags: a junk word refuses before any read, a clean `-h` prints the usage and how it is typed.
fn guard_tail(verb: &str, rest: &[String]) -> Option<CliAnswer> {
    if let Some(junk) = rest.iter().find(|a| !matches!(a.as_str(), "-h" | "--help")) {
        return Some(CliAnswer::refuse(2, format!("fleet codex {verb}: unknown arg '{junk}' (codex {verb})")));
    }
    if rest.iter().any(|a| matches!(a.as_str(), "-h" | "--help")) {
        return Some(CliAnswer::out(0, vec![USAGE.to_owned(), format!("example: fleet codex {verb}")]));
    }
    (!rest.is_empty()).then(|| CliAnswer::out(0, vec![format!("codex {verb}")]))
}

fn user_home() -> std::path::PathBuf {
    std::env::var_os("HOME").filter(|h| !h.is_empty()).map(std::path::PathBuf::from).unwrap_or_default()
}

fn plural(n: usize) -> &'static str {
    if n == 1 { "" } else { "s" }
}

/// quotaverbs.py `_print_list`.
fn list(p: &Paths, store: &Store, settings: &Settings, out: &mut Vec<String>) -> i32 {
    let census = store.legacy_census(&p.codex_pool);
    let mut rows = credhomes::codex_list(p, Some(&census));
    if rows.is_empty() {
        out.push(format!("fleet codex: no codexhomes under {} — `fleet homes prepare codex <email>` starts one", p.codex_homes.display()));
        return 0;
    }
    let n_pooled = if rows[0].pool_unread { "?".to_owned() } else { rows.iter().filter(|r| r.pooled.is_some()).count().to_string() };
    out.push(format!("fleet codex: {} codexhome{} under {} ({n_pooled} pooled -> {})", rows.len(), plural(rows.len()),
        p.codex_homes.display(), p.codex_pool.display()));
    rows.sort_by(|a, b| a.name.cmp(&b.name));
    for r in rows {
        let mut flags = Vec::new();
        if !r.authed {
            flags.push("no-auth".to_owned());
        } else if r.email.is_none() {
            flags.push("identity?".to_owned());
        }
        if r.member_unproven {
            flags.push("member?".to_owned());
        }
        if let Some(rl) = credhomes::latest_codex_rate_limits(&p.codex_homes.join(&r.name), settings) {
            if rl.get("primary").and_then(|pr| pr.get("used_percent")).and_then(Value::as_f64).is_some_and(|pct| pct >= 80.0) {
                flags.push("near-limit".to_owned());
            }
        }
        flags.push(match (&r.pooled, r.pool_unread) {
            (Some(f), _) => format!("pooled:{f}"),
            (None, true) => "pooled:?".to_owned(),
            (None, false) => "-".to_owned(),
        });
        let alias = if r.aliases.is_empty() { String::new() } else { format!(" [alias: {}]", r.aliases.join(",")) };
        out.push(format!("  {:<26} {:<32} {:<6} {:<10} {}{alias}", r.name, r.email.as_deref().unwrap_or("-"),
            r.tier.as_deref().unwrap_or("?"), credhomes::short(r.account_id.as_deref()), flags.join("; ")));
    }
    0
}

/// quotaverbs.py `_print_pooled`.
fn pooled(p: &Paths, store: &Store, out: &mut Vec<String>) -> (i32, Vec<String>) {
    let census = store.legacy_census(&p.codex_pool);
    if census.unknown() {
        return (1, vec![format!("fleet codex: pool UNKNOWN — {}", census.error.as_deref().unwrap_or("unread"))]);
    }
    let rows = credhomes::pooled_rows(&census);
    if rows.is_empty() {
        out.push(format!("fleet codex: pool empty ({}) — `fleet codex pool <name>` feeds the proxy", p.codex_pool.display()));
        return (0, Vec::new());
    }
    out.push(format!("fleet codex: {} pooled cred{} in {} (proxy hot-reloads this dir)", rows.len(), plural(rows.len()), p.codex_pool.display()));
    for r in rows {
        if let Some(e) = &r.error {
            out.push(format!("  {:<34} {e}", r.file));
            continue;
        }
        let mut flags = if r.disabled { vec!["disabled".to_owned()] } else { Vec::new() };
        if let Some(exp) = r.expired.as_deref().filter(|e| !e.is_empty()) {
            flags.push(format!("exp {exp}"));
        }
        let flags = if flags.is_empty() { "-".to_owned() } else { flags.join("; ") };
        out.push(format!("  {:<34} {:<32} {:<6} {:<10} {flags}", r.file, r.email.as_deref().filter(|e| !e.is_empty()).unwrap_or("-"),
            r.tier.as_deref().or(r.kind.as_deref()).unwrap_or("?"), credhomes::short(r.account_id.as_deref())));
    }
    (0, Vec::new())
}

/// quotaverbs.py `_print_capacity` over credhomes.py `capacity`: each pooled member once, its seats the named baseline
/// unless the inventory authors a plan policy for it. An authored policy's periods are not resolved on this front, so a
/// member one names reads UNKNOWN rather than a guessed count.
fn capacity(call: &Verb, p: &Paths, store: &Store, settings: &Settings, out: &mut Vec<String>) -> (i32, Vec<String>) {
    let census = store.legacy_census(&p.codex_pool);
    let (members, policies_error) = plan_policy_members(call.state_root);
    let report = credhomes::codex_capacity(settings, &census, policies_error.as_deref(), |member, proven, seats, _class| {
        if policies_error.is_some() {
            return PlanDecision { state: "unknown".into(), seats: None, why: Some("plan policy inventory unreadable".into()) };
        }
        if !members.iter().any(|m| m == member) {
            return PlanDecision { state: "baseline".into(), seats: Some(seats), why: Some("no member policy; named baseline".into()) };
        }
        let why = if proven { "authored plan policy is not resolved on this front" } else { "canonical member unproven or policy binding ambiguous" };
        PlanDecision { state: "unknown".into(), seats: None, why: Some(why.into()) }
    });
    if report.unknown {
        return (1, vec![format!("fleet codex: fleet seat capacity UNKNOWN — {}", report.error.as_deref().unwrap_or("unread"))]);
    }
    out.push(format!("fleet codex: fleet seat capacity {} (pooled member plan decisions; absent policy uses the named concurrency \
baseline)", report.total));
    for c in &report.creds {
        let n = c.seats.unwrap_or_default();
        out.push(format!("  {:<32} {:<6} {n} seat{}", c.email.as_deref().filter(|e| !e.is_empty()).unwrap_or("-"), c.tier, plural(n as usize)));
    }
    let live = live_codex_seats(call);
    if !live.is_empty() {
        out.push(format!("  live codex seats: {}", live.join(", ")));
    }
    (0, Vec::new())
}

/// The members the inventory's rows author a plan policy for (accountsread.py `plan_policy_snapshot`), or why the
/// inventory did not read. An absent inventory authors none.
fn plan_policy_members(root: &Path) -> (Vec<String>, Option<String>) {
    let path = root.join("accounts.json");
    let raw = match fleetd_infra::fs::read_no_follow(&path, ACCOUNTS_MAX_BYTES, false) {
        Ok((raw, _)) => raw,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return (Vec::new(), None),
        Err(_) => return (Vec::new(), Some("plan inventory unreadable or malformed".into())),
    };
    let Ok(doc) = serde_json::from_slice::<Value>(&raw) else {
        return (Vec::new(), Some("plan inventory unreadable or malformed".into()));
    };
    match policy_members(&doc) {
        Some((_, members)) => (members, None),
        None => (Vec::new(), Some("plan inventory names no accounts".into())),
    }
}

/// `(rows read, members with an authored plan policy)` of the inventory document. The inventory is stored as a map by short
/// name (`fleet accounts set`; 28 members live); a list of rows is the older shape and reads the same. Neither: `None`.
fn policy_members(doc: &Value) -> Option<(usize, Vec<String>)> {
    let rows: Vec<&Value> = match doc.get("accounts")? {
        Value::Object(map) => map.values().collect(),
        Value::Array(list) => list.iter().collect(),
        _ => return None,
    };
    let members = rows.iter().filter_map(|r| r.get("plan_policy")).map(|pp| pp.get("member").and_then(Value::as_str).unwrap_or_default().to_owned()).collect();
    Some((rows.len(), members))
}

/// The roster's Codex seats (`codex`, `codex-*`), each name with its control characters dropped (names.py `_seat_label`).
fn live_codex_seats(call: &Verb) -> Vec<String> {
    let Some(dir) = call.sources.chat_dir.as_deref() else { return Vec::new() };
    // An unreadable roster names no live seat: the line is an aside to the capacity, which stands without it.
    let read = fleetd_infra::filecache::read_bounded(&dir.join(".roster.json"), ROSTER_MAX_BYTES);
    let Some(doc) = read.ok().and_then(|raw| serde_json::from_slice::<Value>(&raw).ok()) else {
        return Vec::new();
    };
    let mut seats: Vec<String> = doc.as_object().map(|m| m.keys().filter(|s| *s == "codex" || s.starts_with("codex-")).cloned().collect()).unwrap_or_default();
    seats.sort();
    seats.iter().map(|s| s.chars().filter(|c| !c.is_control()).collect::<String>().trim().to_owned()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn scratch(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("g5-codexverbs-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// The inventory is stored as a MAP by short name (`fleet accounts set`), 28 members on the live file; the reader read it as a list
    /// and so always found no plan policy.
    #[test]
    fn plan_policy_members_reads_the_inventory_as_the_map_it_is_stored() {
        let dir = scratch("map");
        let mut rows = serde_json::Map::new();
        for n in 0..28 {
            rows.insert(format!("acct-{n}"), json!({"vendor": "openai", "plan": "pro", "count": 1}));
        }
        rows.insert("acct-3".into(), json!({"vendor": "openai", "plan": "team", "plan_policy": {"member": "m3"}}));
        rows.insert("acct-9".into(), json!({"vendor": "openai", "plan": "team", "plan_policy": {"member": "m9"}}));
        std::fs::write(dir.join("accounts.json"), json!({"version": 1, "accounts": rows, "removed": {}}).to_string()).unwrap();
        let (members, error) = plan_policy_members(&dir);
        assert_eq!((error, members), (None, vec!["m3".to_owned(), "m9".to_owned()]));
        let doc: Value = serde_json::from_slice(&std::fs::read(dir.join("accounts.json")).unwrap()).unwrap();
        assert_eq!(policy_members(&doc).map(|(n, m)| (n, m.len())), Some((28, 2)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn plan_policy_members_still_reads_a_list_and_refuses_no_accounts() {
        let list = json!({"accounts": [{"id": "a", "plan_policy": {"member": "m1"}}, {"id": "b"}]});
        assert_eq!(policy_members(&list), Some((2, vec!["m1".to_owned()])));
        assert_eq!(policy_members(&json!({"version": 1})), None);
        assert_eq!(policy_members(&json!({"accounts": "x"})), None);
    }
    #[test]
    fn help_of_a_codex_read_says_how_it_is_typed() {
        for verb in ["list", "pooled", "capacity"] {
            let said = guard_tail(verb, &["--help".to_owned()]).expect("help answers before any read").lines.join("\n");
            assert!(said.starts_with("usage: fleet codex"), "{verb}: {said}");
        }
    }
}
