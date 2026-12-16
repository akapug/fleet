//! `cli.run` for `fleet accounts` (bare, `--json`, `show`, `short`, `names`, `store`, `line`, `teach`)
//! on Duty 10 (`fleetd-planner`), lifted from gen3 `rust/crates/fleetd-bin/src/cli_accounts.rs` and
//! `accountsread.rs` (census rows `fleet accounts`, `fleet accounts short`, `fleet accounts names`,
//! `fleet accounts store`).
//!
//! Reads `<fleet_global>/accounts.json` and `<fleet_global>/accounts-shorts.json` with
//! `fleetd_infra::fs::read_regular` / strict JSON decode. Masks `measured_as` in all human renderings
//! and carries it whole only in `--json`.

use crate::Verb;
use fleetd_infra::duty::CliAnswer;
use fleetd_infra::fs::read_regular;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

const USAGE: &str = concat!(
    "usage: fleet accounts [--json]                  the declared inventory\n",
    "       fleet accounts show <id> [--json]        one account, every field\n",
    "       fleet accounts short [--json]            the shortname table; `short resolve <q>`\n",
    "       fleet accounts names [--json]            each seat's canonical <project>-<family>\n",
    "       fleet accounts line                      the pointer for agents + one line per account\n",
    "       fleet accounts teach                     print the store commands for the JIT lane\n",
    "       fleet accounts store [--json]            read-only credential home inventory",
);

const STORE_USAGE: &str =
    "usage: fleet accounts store [--json] [--usage]  fleet's ACCOUNT STORE, read-only";
const SHORT_USAGE: &str = concat!(
    "usage: fleet accounts short [--json]              the shortname table\n",
    "       fleet accounts short resolve <short|email|label>  either direction",
);

const NOTHING: &str = "fleet accounts: nothing declared yet — the owner adds these on the cockpit's quota tab, or `fleet accounts seed --apply` adds a row for every account fleet already knows about.";

const FIELDS: [&str; 19] = [
    "id", "vendor", "plan", "price_month", "count", "good_for", "not_for", "reach", "measured_as",
    "renews_on", "notes", "seeded_from", "billing", "allowance", "key_where", "plan_policy",
    "owner_project", "confirmed", "updated_at",
];

fn asks_help(args: &[String]) -> bool {
    args.iter()
        .take_while(|a| a.as_str() != "--")
        .any(|a| matches!(a.as_str(), "-h" | "--help" | "help"))
}

fn pad(text: &str, width: usize) -> String {
    let len = text.chars().count();
    if len >= width {
        text.to_owned()
    } else {
        format!("{text}{}", " ".repeat(width - len))
    }
}

fn billing_word(code: Option<&str>) -> &'static str {
    match code.unwrap_or("") {
        "sub" => "subscription",
        "payg" => "pay-as-you-go",
        "prepaid" => "prepaid",
        "free" => "free",
        _ => "not declared",
    }
}

fn mask_address(raw: &str) -> String {
    let Some((local, domain)) = raw.split_once('@') else {
        return raw.to_owned();
    };
    let head: String = local.chars().take(2).collect();
    format!("{head}***@{domain}")
}

fn headline(row: &Map<String, Value>) -> String {
    let vendor = row.get("vendor").and_then(Value::as_str).unwrap_or("?");
    let plan = row.get("plan").and_then(Value::as_str).unwrap_or("?");
    let count = row.get("count").and_then(Value::as_i64).unwrap_or(1);
    let price = row
        .get("price_month")
        .and_then(|v| v.as_str().map(str::to_owned).or_else(|| v.as_f64().map(|f| format!("${f}"))))
        .filter(|s| !s.is_empty());
    let mult = if count > 1 { format!(" x{count}") } else { String::new() };
    match price {
        Some(p) => format!("{vendor} {plan}{mult} ({p}/mo)"),
        None => format!("{vendor} {plan}{mult}"),
    }
}

fn accounts_path(root: &Path) -> PathBuf {
    root.join("accounts.json")
}

fn shorts_path(root: &Path) -> PathBuf {
    root.join("accounts-shorts.json")
}

fn read_json_object(path: &Path) -> Result<Option<Map<String, Value>>, String> {
    let bytes = match read_regular(path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("could not read {}: {e}", path.display())),
    };
    let val = fleetd_infra::json::decode_strict(&bytes)
        .map_err(|e| format!("{} did not parse: {e}", path.display()))?;
    match val {
        Value::Object(map) => Ok(Some(map)),
        _ => Err(format!("{} is not a JSON object", path.display())),
    }
}

type AccountRow = (String, Map<String, Value>);

fn load_rows(root: &Path) -> Result<(PathBuf, Vec<AccountRow>), String> {
    let path = accounts_path(root);
    let Some(doc) = read_json_object(&path)? else {
        return Ok((path, Vec::new()));
    };
    let accounts = doc
        .get("accounts")
        .and_then(Value::as_object)
        .unwrap_or(&doc);
    let mut rows: Vec<(String, Map<String, Value>)> = accounts
        .iter()
        .filter_map(|(k, v)| {
            let mut m = v.as_object()?.clone();
            m.entry("id".to_owned()).or_insert_with(|| json!(k));
            Some((k.clone(), m))
        })
        .collect();
    rows.sort_by(|a, b| a.0.cmp(&b.0));
    Ok((path, rows))
}

fn serve_inventory(root: &Path, args: &[String]) -> CliAnswer {
    if args.iter().any(|a| a != "--json") {
        return CliAnswer::refuse(2, USAGE.to_owned());
    }
    let as_json = args.iter().any(|a| a == "--json");
    let (path, rows) = match load_rows(root) {
        Ok(v) => v,
        Err(why) => return CliAnswer::refuse(1, format!("fleet accounts: {why}")),
    };
    if as_json {
        let out = json!({
            "path": path.display().to_string(),
            "accounts": rows.iter().map(|(_, m)| Value::Object(m.clone())).collect::<Vec<_>>(),
        });
        let rendered = serde_json::to_string_pretty(&out).unwrap_or_else(|_| out.to_string());
        return CliAnswer::out(0, rendered.lines().map(String::from).collect());
    }
    if rows.is_empty() {
        return CliAnswer::out(0, vec![NOTHING.to_owned()]);
    }
    let mut lines = vec![format!("fleet accounts ({} declared · {}):", rows.len(), path.display())];
    let mut units = 0i64;
    let mut free = 0i64;
    for (id, row) in &rows {
        let count = row.get("count").and_then(Value::as_i64).unwrap_or(1);
        units = units.saturating_add(count);
        if row.get("billing").and_then(Value::as_str) == Some("free") {
            free = free.saturating_add(count);
        }
        let mark = if row.get("seeded_from").is_some() && row.get("confirmed").and_then(Value::as_bool) != Some(true) {
            " [seeded — confirm]"
        } else {
            ""
        };
        lines.push(format!("  {} {}{mark}", pad(id, 20), headline(row)));
        lines.push(format!("      for: {}", row.get("good_for").and_then(Value::as_str).unwrap_or("None")));
        lines.push(format!("      NOT: {}", row.get("not_for").and_then(Value::as_str).unwrap_or("None")));
        let allow = row.get("allowance").and_then(Value::as_str).filter(|s| !s.is_empty()).map(|a| format!("  · allows {a}")).unwrap_or_default();
        let kw = row.get("key_where").and_then(Value::as_str).filter(|s| !s.is_empty()).map(|k| format!("  · key at {k}")).unwrap_or_default();
        lines.push(format!("      billing: {}{allow}{kw}", billing_word(row.get("billing").and_then(Value::as_str))));
        let measured = row
            .get("measured_as")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(|m| format!("  · measured as {}", mask_address(m)))
            .unwrap_or_default();
        lines.push(format!("      reach: {}{measured}", row.get("reach").and_then(Value::as_str).unwrap_or("None")));
    }
    let free_part = if free != 0 { format!(" ({free} free)") } else { String::new() };
    lines.push(format!("  totals: {} account(s), {units} unit(s){free_part}", rows.len()));
    CliAnswer::out(0, lines)
}

fn serve_show(root: &Path, args: &[String]) -> CliAnswer {
    let as_json = args.iter().any(|a| a == "--json");
    let operands: Vec<&String> = args.iter().filter(|a| !a.starts_with('-')).collect();
    if operands.len() != 1 || args.iter().any(|a| a.starts_with('-') && a != "--json") {
        return CliAnswer::refuse(2, USAGE.to_owned());
    }
    let (_, rows) = match load_rows(root) {
        Ok(v) => v,
        Err(why) => return CliAnswer::refuse(1, format!("fleet accounts: {why}")),
    };
    let Some((_, row)) = rows.iter().find(|(id, _)| id == operands[0]) else {
        return CliAnswer::refuse(1, format!("fleet accounts: no declared account '{}'", operands[0]));
    };
    if as_json {
        let rendered = serde_json::to_string_pretty(&Value::Object(row.clone())).unwrap_or_else(|_| "{}".into());
        return CliAnswer::out(0, rendered.lines().map(String::from).collect());
    }
    let mut lines = Vec::new();
    for field in FIELDS {
        if field == "billing" {
            lines.push(format!("  {} {}", pad(field, 12), billing_word(row.get("billing").and_then(Value::as_str))));
            continue;
        }
        let Some(v) = row.get(field) else { continue };
        let text = match v {
            Value::Null | Value::Bool(false) => continue,
            Value::Bool(true) => "True".to_owned(),
            Value::String(s) if s.is_empty() => continue,
            Value::String(s) if field == "measured_as" => mask_address(s),
            Value::String(s) => s.clone(),
            other => other.to_string(),
        };
        lines.push(format!("  {} {text}", pad(field, 12)));
    }
    CliAnswer::out(0, lines)
}

fn serve_short(root: &Path, args: &[String]) -> CliAnswer {
    if asks_help(args) {
        return CliAnswer::out(0, SHORT_USAGE.lines().map(String::from).collect());
    }
    let path = shorts_path(root);
    let doc = match read_json_object(&path) {
        Ok(Some(m)) => m,
        Ok(None) => Map::new(),
        Err(why) => return CliAnswer::refuse(1, format!("fleet accounts short: {why}")),
    };
    match args.first().map(String::as_str) {
        None | Some("--json") => {
            let as_json = args.iter().any(|a| a == "--json");
            if as_json {
                let rendered = serde_json::to_string_pretty(&Value::Object(doc)).unwrap_or_else(|_| "{}".into());
                return CliAnswer::out(0, rendered.lines().map(String::from).collect());
            }
            if doc.is_empty() {
                return CliAnswer::out(0, vec!["fleet accounts short: no shortnames declared yet".to_owned()]);
            }
            let mut lines = Vec::new();
            for (k, v) in &doc {
                lines.push(format!("  {}  {v}", pad(k, 16)));
            }
            CliAnswer::out(0, lines)
        }
        Some("resolve") if args.len() == 2 => {
            let q = args[1].as_str();
            if let Some(v) = doc.get(q) {
                return CliAnswer::out(0, vec![format!("{q} -> {v}")]);
            }
            for (k, v) in &doc {
                if v.as_str() == Some(q) || v.to_string().contains(q) {
                    return CliAnswer::out(0, vec![format!("{q} -> {k}")]);
                }
            }
            CliAnswer::refuse(1, format!("fleet accounts short: no match for '{q}'"))
        }
        Some(sub @ ("add" | "alias" | "bind")) => CliAnswer::refuse(
            2,
            format!("fleet accounts short {sub}: write mutation is not supported in fleet 0.1 yet"),
        ),
        _ => CliAnswer::refuse(2, SHORT_USAGE.to_owned()),
    }
}

fn serve_names(root: &Path, args: &[String]) -> CliAnswer {
    if asks_help(args) {
        return CliAnswer::out(0, SHORT_USAGE.lines().map(String::from).collect());
    }
    let as_json = args.iter().any(|a| a == "--json");
    if args.iter().any(|a| a != "--json") {
        return CliAnswer::refuse(2, SHORT_USAGE.to_owned());
    }
    let register = match crate::settings::Settings::load(root).and_then(|s| crate::capacity::read_register_with_gen5(root, &s)) {
        Ok(r) => r,
        Err(why) => return CliAnswer::refuse(1, format!("fleet accounts names: UNKNOWN: {why}")),
    };
    let mut rows: BTreeMap<String, Value> = BTreeMap::new();
    for (stem, rec) in register.iter().filter_map(|(stem, seat)| Some((stem, seat.record.as_ref()?.as_object()?))) {
        let project = rec.get("project").and_then(Value::as_str).unwrap_or("");
        let family = rec.get("family").and_then(Value::as_str).unwrap_or("");
        let canon = if !project.is_empty() && !family.is_empty() {
            format!("{project}-{family}")
        } else {
            String::new()
        };
        rows.insert(stem.clone(), json!({"seat": stem, "canonical": canon, "project": project, "family": family}));
    }
    if as_json {
        let list: Vec<Value> = rows.into_values().collect();
        let rendered = serde_json::to_string_pretty(&list).unwrap_or_else(|_| "[]".into());
        return CliAnswer::out(0, rendered.lines().map(String::from).collect());
    }
    if rows.is_empty() {
        return CliAnswer::out(0, vec!["fleet accounts names: no seat records found".to_owned()]);
    }
    let lines = rows
        .values()
        .map(|r| {
            format!(
                "  {}  {}",
                pad(r["seat"].as_str().unwrap_or(""), 28),
                r["canonical"].as_str().unwrap_or("-")
            )
        })
        .collect();
    CliAnswer::out(0, lines)
}

fn serve_store(root: &Path, args: &[String]) -> CliAnswer {
    if asks_help(args) {
        return CliAnswer::out(0, vec![STORE_USAGE.to_owned()]);
    }
    if args.iter().any(|a| a == "--retire") {
        return CliAnswer::refuse(
            2,
            "fleet accounts store --retire: credhome retirement is not supported in fleet 0.1 yet".to_owned(),
        );
    }
    let as_json = args.iter().any(|a| a == "--json");
    if args.iter().any(|a| !matches!(a.as_str(), "--json" | "--usage")) {
        return CliAnswer::refuse(2, STORE_USAGE.to_owned());
    }
    let accounts_dir = root.join("accounts");
    let mut homes: Vec<Value> = Vec::new();
    if let Ok(entries) = std::fs::read_dir(&accounts_dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                let name = entry.file_name().to_string_lossy().into_owned();
                let has_claude = p.join(".claude.json").is_file();
                let has_auth = p.join("auth.json").is_file();
                homes.push(json!({"name": name, "path": p.display().to_string(), "claude": has_claude, "codex": has_auth}));
            }
        }
    }
    homes.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
    if as_json {
        let doc = json!({"root": accounts_dir.display().to_string(), "homes": homes});
        let rendered = serde_json::to_string_pretty(&doc).unwrap_or_else(|_| doc.to_string());
        return CliAnswer::out(0, rendered.lines().map(String::from).collect());
    }
    if homes.is_empty() {
        return CliAnswer::out(0, vec![format!("fleet accounts store: no credhomes under {}", accounts_dir.display())]);
    }
    let mut lines = vec![format!("fleet accounts store ({} credhome(s) under {}):", homes.len(), accounts_dir.display())];
    for h in &homes {
        lines.push(format!(
            "  {}  claude={} codex={}",
            pad(h["name"].as_str().unwrap_or(""), 24),
            h["claude"].as_bool().unwrap_or(false),
            h["codex"].as_bool().unwrap_or(false),
        ));
    }
    CliAnswer::out(0, lines)
}

fn serve_line(root: &Path) -> CliAnswer {
    let (_, rows) = match load_rows(root) {
        Ok(v) => v,
        Err(why) => return CliAnswer::refuse(1, format!("fleet accounts: {why}")),
    };
    let mut lines = vec!["fleet accounts — declared inventory (`fleet accounts` for detail):".to_owned()];
    for (id, row) in &rows {
        lines.push(format!(
            "  {id}: {} · {}",
            headline(row),
            billing_word(row.get("billing").and_then(Value::as_str))
        ));
    }
    CliAnswer::out(0, lines)
}

/// Serve `fleet accounts ...` on Duty 10.
pub fn serve(verb: &Verb<'_>, args: &[String]) -> CliAnswer {
    let sub = args.first().map(String::as_str).unwrap_or("");
    if asks_help(args) {
        let txt = match sub {
            "store" => STORE_USAGE,
            "short" | "names" => SHORT_USAGE,
            _ => USAGE,
        };
        return CliAnswer::out(0, txt.lines().map(String::from).collect());
    }
    let rest = args.get(1..).unwrap_or(&[]);
    match sub {
        "" | "--json" => serve_inventory(verb.state_root, args),
        "show" => serve_show(verb.state_root, rest),
        "short" => serve_short(verb.state_root, rest),
        "names" => serve_names(verb.state_root, rest),
        "store" => serve_store(verb.state_root, rest),
        "line" => serve_line(verb.state_root),
        "teach" => CliAnswer::out(
            0,
            vec!["fleet store add premise:accounts-inventory 'run `fleet accounts` for the declared account inventory'".to_owned()],
        ),
        "set" | "rm" | "seed" => CliAnswer::refuse(
            2,
            format!("fleet accounts {sub}: inventory write mutation is not supported in fleet 0.1 yet"),
        ),
        other => CliAnswer::refuse(2, format!("fleet accounts: unknown verb '{other}'\n{USAGE}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{board::Sources, Caller};
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn tmp(tag: &str) -> PathBuf {
        static N: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "fleetd-planner-accounts-{tag}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn w(words: &[&str]) -> Vec<String> {
        words.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn accounts_inventory_show_short_names_store_and_masking() {
        let dir = tmp("all");
        let sources = Sources::default();
        let verb = Verb {
            state_root: &dir,
            caller: Caller::default(),
            stdin: None,
            now: 1_700_000_000.0,
            sources: &sources,
            deadline: None,
        };

        let empty = serve(&verb, &[]);
        assert_eq!(empty.rc, 0);
        assert_eq!(empty.lines, vec![NOTHING]);

        std::fs::write(
            dir.join("accounts.json"),
            json!({
                "accounts": {
                    "claude-main": {
                        "vendor": "anthropic",
                        "plan": "max",
                        "count": 1,
                        "billing": "sub",
                        "good_for": "lead seats",
                        "not_for": "bulk",
                        "reach": "hub",
                        "measured_as": "alice@example.com"
                    }
                }
            })
            .to_string(),
        )
        .unwrap();

        let text = serve(&verb, &[]);
        assert_eq!(text.rc, 0);
        let joined = text.lines.join("\n");
        assert!(joined.contains("claude-main"), "{joined}");
        assert!(joined.contains("al***@example.com"), "human view masks address: {joined}");
        assert!(!joined.contains("alice@example.com"), "human view never leaks raw email: {joined}");

        let as_json = serve(&verb, &w(&["--json"]));
        assert_eq!(as_json.rc, 0);
        assert!(as_json.lines.join("\n").contains("alice@example.com"));

        let shown = serve(&verb, &w(&["show", "claude-main"]));
        assert_eq!(shown.rc, 0);
        assert!(shown.lines.join("\n").contains("al***@example.com"));

        std::fs::write(dir.join("accounts-shorts.json"), r#"{"a1": "claude-main"}"#).unwrap();
        let resolved = serve(&verb, &w(&["short", "resolve", "a1"]));
        assert_eq!(resolved.rc, 0);
        assert!(resolved.lines[0].contains("claude-main"));

        let store_out = serve(&verb, &w(&["store", "--json"]));
        assert_eq!(store_out.rc, 0);

        let names_out = serve(&verb, &w(&["names", "--json"]));
        assert_eq!(names_out.rc, 0);
        assert_eq!(names_out.lines, vec!["[]"]);

        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod hardening_w3_tests {
    use super::*;
    use crate::{board::Sources, Caller};

    #[test]
    fn serve_inventory_saturates_unit_and_free_counts_without_overflow_panic() {
        let dir = std::env::temp_dir().join(format!("g5-w3-accounts-ovf-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let doc = json!({
            "accounts": {
                "a1": {"vendor": "anthropic", "plan": "free", "count": i64::MAX, "billing": "free"},
                "a2": {"vendor": "anthropic", "plan": "free", "count": 1, "billing": "free"}
            }
        });
        std::fs::write(dir.join("accounts.json"), doc.to_string()).unwrap();
        let sources = Sources::default();
        let verb = Verb {
            state_root: &dir,
            caller: Caller::default(),
            stdin: None,
            now: 1_700_000_000.0,
            sources: &sources,
            deadline: None,
        };
        let ans = serve(&verb, &[]);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(ans.rc, 0);
        assert!(ans.lines.iter().any(|l| l.contains("totals: 2 account(s)")), "{:?}", ans.lines);
    }
}
