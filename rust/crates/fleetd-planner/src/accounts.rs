//! Reads `<fleet_global>/accounts.json` and `<fleet_global>/accounts-shorts.json` with
//! `fleetd_infra::fs::read_regular` / strict JSON decode. Masks `measured_as` in human inventory
//! renderings (carries it whole in `--json`) and masks email addresses in both human and `--json`
//! renderings of `fleet accounts store`.

use crate::Verb;
use fleetd_infra::duty::CliAnswer;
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
const NAMES_USAGE: &str = concat!(
    "usage: fleet accounts names [--json]\n",
    "       Each agent's full name, project and family, as the record has it.\n",
    "example: fleet accounts names",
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
    let bytes = match fleetd_infra::filecache::read_bounded(path, 4 << 20) {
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
        return CliAnswer::out(0, NAMES_USAGE.lines().map(String::from).collect());
    }
    let as_json = args.iter().any(|a| a == "--json");
    if args.iter().any(|a| a != "--json") {
        return CliAnswer::refuse(2, NAMES_USAGE.to_owned());
    }
    let register = match crate::settings::Settings::load(root).and_then(|s| crate::capacity::read_register_with_front(root, &s)) {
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

const STORE_ROOT_REL: &str = "accounts/claude";
const RETIRE_SUFFIX: &str = ".retired-%Y-%m-%d";

fn read_store_settings(root: &Path) -> Result<(bool, PathBuf, String, PathBuf), String> {
    let settings = crate::settings::Settings::load(root)?;
    let enabled = match settings.get("accounts.store") {
        Value::Bool(v) => v,
        other => {
            return Err(format!(
                "setting accounts.store must be boolean true or false (got {other})"
            ))
        }
    };
    let expanded_root = root.join(STORE_ROOT_REL);
    let store_root = if expanded_root.is_dir() {
        expanded_root
    } else {
        root.join("accounts")
    };
    // The usage reader's record, the same file `fleet creds` reads (planner.usage_record).
    let usage_record = crate::meters::expand(&settings.text("planner.usage_record"));
    Ok((enabled, store_root, RETIRE_SUFFIX.to_owned(), usage_record))
}

fn format_retire_suffix(pattern: &str) -> String {
    let now_s = fleetd_infra::time::UtcTimestamp::now()
        .map(|u| u.as_unix_f64().floor() as i64)
        .unwrap_or(0);
    let (y, m, d) = fleetd_infra::time::civil_from_days(now_s.div_euclid(86_400));
    pattern
        .replace("%Y", &format!("{y:04}"))
        .replace("%m", &format!("{m:02}"))
        .replace("%d", &format!("{d:02}"))
}

// writes: the folder of the retired account; asked fleet accounts store --retire --apply
fn serve_store_retire(accounts_dir: &Path, suffix_pattern: &str, args: &[String]) -> CliAnswer {
    let apply = args.iter().any(|a| a == "--apply");
    let target = args
        .iter()
        .find(|a| !a.starts_with('-'))
        .map(String::as_str);
    let Some(home) = target else {
        return CliAnswer::refuse(
            2,
            "usage: fleet accounts store --retire <home> [--apply]".to_owned(),
        );
    };
    if home.is_empty() || home.contains('/') || home.contains('\\') || home == "." || home == ".." {
        return CliAnswer::refuse(2, format!("fleet accounts store --retire: invalid home name '{home}'"));
    }
    let suffix = format_retire_suffix(suffix_pattern);
    if suffix.contains('/') || suffix.contains('\\') || suffix.is_empty() {
        return CliAnswer::refuse(
            2,
            format!("fleet accounts store --retire: invalid accounts.retire_suffix '{suffix_pattern}'"),
        );
    }
    let src = accounts_dir.join(home).join(".credentials.json");
    if std::fs::symlink_metadata(&src).is_err() {
        return CliAnswer::refuse(
            1,
            format!("fleet accounts store --retire: {} does not exist", src.display()),
        );
    }
    let dst = accounts_dir.join(home).join(format!(".credentials.json{suffix}"));
    if std::fs::symlink_metadata(&dst).is_ok() {
        return CliAnswer::refuse(
            1,
            format!("fleet accounts store --retire: target {} already exists", dst.display()),
        );
    }
    if !apply {
        return CliAnswer::out(
            0,
            vec![format!("dry-run: would rename {} -> {}", src.display(), dst.display())],
        );
    }
    match std::fs::rename(&src, &dst) {
        Ok(()) => CliAnswer::out(
            0,
            vec![format!("retired {} -> {}", src.display(), dst.display())],
        ),
        Err(e) => CliAnswer::refuse(
            1,
            format!("fleet accounts store --retire: rename {} -> {} failed: {e}", src.display(), dst.display()),
        ),
    }
}

fn read_marker_text(path: &Path) -> Result<Option<String>, String> {
    let bytes = match fleetd_infra::filecache::read_bounded(path, 1 << 20) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("could not read {}: {e}", path.display())),
    };
    let text = String::from_utf8(bytes.to_vec())
        .map_err(|e| format!("{} is not valid UTF-8: {e}", path.display()))?;
    let trimmed = text.trim();
    Ok((!trimmed.is_empty()).then(|| trimmed.to_owned()))
}

fn claude_email(doc: &Map<String, Value>) -> Option<String> {
    doc.get("oauthAccount")
        .and_then(Value::as_object)
        .and_then(|o| o.get("emailAddress"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn store_usage_text(owner: Option<&str>, accounts: &BTreeMap<String, crate::creds::Account>, now: f64) -> String {
    let Some(a) = owner.and_then(|e| accounts.get(&e.to_lowercase())) else {
        return "NOT READ".to_owned();
    };
    if a.windows.is_empty() {
        return "NOT READ".to_owned();
    }
    let parts: Vec<String> = a
        .windows
        .iter()
        .map(|(label, left, _)| {
            let pct = left.map_or_else(|| "?".to_owned(), crate::creds::used);
            format!("{label} {pct} left")
        })
        .collect();
    let read = a
        .read_at
        .map_or_else(|| "read -".to_owned(), |t| format!("read {} ago", fleetd_infra::time::age_dh(now - t)));
    format!("{} · {read}", parts.join(" / "))
}

fn serve_store(root: &Path, now: f64, args: &[String]) -> CliAnswer {
    if asks_help(args) {
        return CliAnswer::out(0, vec![STORE_USAGE.to_owned()]);
    }
    let (enabled, accounts_dir, retire_suffix, usage_record) = match read_store_settings(root) {
        Ok(v) => v,
        Err(why) => return CliAnswer::refuse(1, format!("fleet accounts store: UNKNOWN: {why}")),
    };
    if args.iter().any(|a| a == "--retire") {
        return serve_store_retire(&accounts_dir, &retire_suffix, args);
    }
    let as_json = args.iter().any(|a| a == "--json");
    if args.iter().any(|a| !matches!(a.as_str(), "--json" | "--usage")) {
        return CliAnswer::refuse(2, STORE_USAGE.to_owned());
    }
    let as_usage = args.iter().any(|a| a == "--usage");
    // Read only when asked: the record is the usage reader's, up to 8 MiB, and `fleet accounts store` without
    // --usage must stay the read-only inventory it was. A record that did not read leaves every home NOT READ,
    // with the why named once in the notes.
    let mut usage_why: Option<String> = None;
    let usage_accounts: BTreeMap<String, crate::creds::Account> = if as_usage {
        match crate::creds::read_accounts(&usage_record) {
            Ok((accounts, _)) => accounts
                .into_iter()
                .map(|a| (a.account.to_lowercase(), a))
                .collect(),
            Err(why) => {
                usage_why = Some(why);
                BTreeMap::new()
            }
        }
    } else {
        BTreeMap::new()
    };
    let mut homes: Vec<Value> = Vec::new();
    let mut errors: Vec<String> = Vec::new();
    let mut root_errors: Vec<String> = Vec::new();
    match std::fs::read_dir(&accounts_dir) {
        Ok(entries) => {
            for entry_res in entries {
                let entry = match entry_res {
                    Ok(e) => e,
                    Err(e) => {
                        let msg = format!("could not read entry in {}: {e}", accounts_dir.display());
                        root_errors.push(msg.clone());
                        errors.push(msg);
                        continue;
                    }
                };
                let p = entry.path();
                let meta = match std::fs::metadata(&p) {
                    Ok(m) => m,
                    Err(e) => {
                        let msg = format!("could not stat {}: {e}", p.display());
                        root_errors.push(msg.clone());
                        errors.push(msg);
                        continue;
                    }
                };
                if !meta.is_dir() {
                    continue;
                }
                let name = entry.file_name().to_string_lossy().into_owned();
                let (claude, claude_owner, claude_error) = match read_json_object(&p.join(".claude.json")) {
                    Ok(Some(doc)) => (Value::Bool(true), claude_email(&doc), None),
                    Ok(None) => (Value::Bool(false), None, None),
                    Err(why) => {
                        errors.push(format!("{name}: {why}"));
                        (Value::Null, None, Some(why))
                    }
                };
                let (codex, codex_error) = match read_json_object(&p.join("auth.json")) {
                    Ok(Some(_)) => (Value::Bool(true), None),
                    Ok(None) => (Value::Bool(false), None),
                    Err(why) => {
                        errors.push(format!("{name}: {why}"));
                        (Value::Null, Some(why))
                    }
                };
                let (marker, marker_error) = match read_marker_text(&p.join(".orca-account")) {
                    Ok(m) => (m, None),
                    Err(why) => {
                        errors.push(format!("{name}: {why}"));
                        (None, Some(why))
                    }
                };
                let owner = claude_owner.or_else(|| marker.clone());
                let mut row = Map::new();
                row.insert("name".to_owned(), json!(name));
                row.insert("path".to_owned(), json!(p.display().to_string()));
                row.insert("claude".to_owned(), claude);
                row.insert("codex".to_owned(), codex);
                if as_usage {
                    row.insert(
                        "usage".to_owned(),
                        json!(store_usage_text(owner.as_deref(), &usage_accounts, now)),
                    );
                }
                if let Some(own) = owner {
                    row.insert("owner".to_owned(), json!(mask_address(&own)));
                }
                if let Some(mk) = marker {
                    row.insert("marker".to_owned(), json!(mask_address(&mk)));
                }
                if let Some(err) = claude_error {
                    row.insert("claude_error".to_owned(), json!(err));
                }
                if let Some(err) = codex_error {
                    row.insert("codex_error".to_owned(), json!(err));
                }
                if let Some(err) = marker_error {
                    row.insert("marker_error".to_owned(), json!(err));
                }
                homes.push(Value::Object(row));
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            let msg = format!("could not read {}: {e}", accounts_dir.display());
            root_errors.push(msg.clone());
            errors.push(msg);
        }
    }
    homes.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
    let rc = if errors.is_empty() { 0 } else { 1 };
    let mut notes = if errors.is_empty() {
        Vec::new()
    } else {
        vec![format!("fleet accounts store: UNKNOWN: {}", errors.join("; "))]
    };
    if let Some(why) = usage_why {
        notes.push(format!("fleet accounts store --usage: {why}"));
    }
    if as_json {
        let doc = json!({
            "enabled": enabled,
            "root": accounts_dir.display().to_string(),
            "homes": homes,
            "errors": errors,
        });
        let rendered = serde_json::to_string_pretty(&doc).unwrap_or_else(|_| doc.to_string());
        return CliAnswer {
            lines: rendered.lines().map(String::from).collect(),
            notes,
            rc,
        };
    }
    let mode = if enabled { "ON" } else { "OFF" };
    if homes.is_empty() && errors.is_empty() {
        return CliAnswer::out(
            0,
            vec![format!("fleet accounts store ({mode}): no credhomes under {}", accounts_dir.display())],
        );
    }
    let mut lines = vec![format!(
        "fleet accounts store ({mode} · {} credhome(s) under {}):",
        homes.len(),
        accounts_dir.display()
    )];
    for h in &homes {
        let claude_s = match h["claude"].as_bool() {
            Some(b) => b.to_string(),
            None => "UNKNOWN".to_owned(),
        };
        let codex_s = match h["codex"].as_bool() {
            Some(b) => b.to_string(),
            None => "UNKNOWN".to_owned(),
        };
        let owner_part = h
            .get("owner")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(|o| format!("  owner={o}"))
            .unwrap_or_default();
        let home_errs: Vec<&str> = ["claude_error", "codex_error", "marker_error"]
            .into_iter()
            .filter_map(|k| h.get(k).and_then(Value::as_str))
            .collect();
        let err_part = if home_errs.is_empty() {
            String::new()
        } else {
            format!("  UNKNOWN: {}", home_errs.join("; "))
        };
        let usage_part = h
            .get("usage")
            .and_then(Value::as_str)
            .map(|u| format!("  usage={u}"))
            .unwrap_or_default();
        lines.push(format!(
            "  {}  claude={claude_s} codex={codex_s}{owner_part}{err_part}{usage_part}",
            pad(h["name"].as_str().unwrap_or(""), 24),
        ));
    }
    for err in &root_errors {
        lines.push(format!("  UNKNOWN: {err}"));
    }
    CliAnswer { lines, notes, rc }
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
            "short" => SHORT_USAGE,
            "names" => NAMES_USAGE,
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
        "store" => serve_store(verb.state_root, verb.now, rest),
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
        // the help of names is the help of names, and shows one call.
        let help = serve(&verb, &w(&["names", "--help"])).lines.join("\n");
        assert!(help.starts_with("usage: fleet accounts names [--json]") && help.contains("example: fleet accounts names"), "{help}");
        assert_eq!(names_out.lines, vec!["[]"]);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn serve_store_obeys_exact_boolean_switch_semantics_for_accounts_store() {
        let dir = tmp("store-switch");
        let sources = Sources::default();
        let verb = Verb {
            state_root: &dir,
            caller: Caller::default(),
            stdin: None,
            now: 1_700_000_000.0,
            sources: &sources,
            deadline: None,
        };
        let home_a = dir.join("accounts/alpha");
        std::fs::create_dir_all(&home_a).unwrap();
        std::fs::write(
            home_a.join(".claude.json"),
            r#"{"oauthAccount": {"emailAddress": "alpha@example.com"}}"#,
        )
        .unwrap();

        // Default (unset): enabled=true.
        let def_json = serve(&verb, &w(&["store", "--json"]));
        assert_eq!(def_json.rc, 0, "{def_json:?}");
        let doc: Value = serde_json::from_str(&def_json.lines.join("\n")).unwrap();
        assert_eq!(doc["enabled"], json!(true), "{doc}");
        assert_eq!(doc["homes"].as_array().unwrap().len(), 1, "{doc}");
        assert_eq!(doc["homes"][0]["name"], json!("alpha"), "{doc}");
        assert_eq!(doc["homes"][0]["claude"], json!(true), "{doc}");
        assert_eq!(doc["homes"][0]["owner"], json!("al***@example.com"), "store --json must mask owner email: {doc}");
        assert!(
            !def_json.lines.join("\n").contains("alpha@example.com"),
            "store --json must never leak raw email: {}",
            def_json.lines.join("\n")
        );

        // Explicit boolean false: reports OFF without claiming store ON, still inspects homes.
        std::fs::write(dir.join("settings.json"), r#"{"accounts.store": false}"#).unwrap();
        let off_json = serve(&verb, &w(&["store", "--json"]));
        assert_eq!(off_json.rc, 0, "{off_json:?}");
        let doc: Value = serde_json::from_str(&off_json.lines.join("\n")).unwrap();
        assert_eq!(doc["enabled"], json!(false), "{doc}");
        let off_human = serve(&verb, &w(&["store"]));
        assert_eq!(off_human.rc, 0, "{off_human:?}");
        assert!(off_human.lines[0].contains("OFF"), "{:?}", off_human.lines);

        // Non-boolean values (including truthy strings like "false", "off", "true", 1, 0, null, paths)
        // must NOT silently coerce or default to ON/OFF: refuse explicitly as UNKNOWN.
        for raw in [
            json!("false"),
            json!("off"),
            json!("true"),
            json!("/tmp/store"),
            json!(1),
            json!(0),
            Value::Null,
            json!([]),
        ] {
            std::fs::write(
                dir.join("settings.json"),
                json!({"accounts.store": raw}).to_string(),
            )
            .unwrap();
            let bad = serve(&verb, &w(&["store", "--json"]));
            assert_eq!(bad.rc, 1, "accounts.store={raw} must refuse, got {bad:?}");
            assert!(
                bad.notes.join("\n").contains("accounts.store"),
                "refusal for {raw} must name accounts.store: {bad:?}"
            );
        }

        // Unreadable/corrupt settings.json must refuse, never silently fall back to default.
        std::fs::write(dir.join("settings.json"), "{corrupt").unwrap();
        let corrupt = serve(&verb, &w(&["store"]));
        assert_eq!(corrupt.rc, 1, "{corrupt:?}");
        assert!(corrupt.notes.join("\n").contains("UNKNOWN"), "{corrupt:?}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn serve_store_reports_unreadable_directory_and_corrupt_markers_without_swallowing() {
        let dir = tmp("store-errors");
        let sources = Sources::default();
        let verb = Verb {
            state_root: &dir,
            caller: Caller::default(),
            stdin: None,
            now: 1_700_000_000.0,
            sources: &sources,
            deadline: None,
        };

        // 1. accounts path is a regular file (NotADirectory): must report UNKNOWN (rc 1), never empty (rc 0).
        std::fs::write(dir.join("accounts"), "not-a-dir").unwrap();
        let not_dir_json = serve(&verb, &w(&["store", "--json"]));
        assert_eq!(not_dir_json.rc, 1, "unreadable accounts root must fail, got {not_dir_json:?}");
        let doc: Value = serde_json::from_str(&not_dir_json.lines.join("\n")).unwrap();
        assert!(!doc["errors"].as_array().unwrap().is_empty(), "{doc}");
        let not_dir_human = serve(&verb, &w(&["store"]));
        assert_eq!(not_dir_human.rc, 1, "{not_dir_human:?}");
        assert!(not_dir_human.lines.join("\n").contains("UNKNOWN"), "{not_dir_human:?}");
        std::fs::remove_file(dir.join("accounts")).unwrap();

        // 2. One valid credhome + one credhome with corrupt .claude.json, corrupt auth.json, and non-UTF-8 .orca-account.
        let good = dir.join("accounts/good-home");
        let bad = dir.join("accounts/bad-home");
        std::fs::create_dir_all(&good).unwrap();
        std::fs::create_dir_all(&bad).unwrap();
        std::fs::write(
            good.join(".claude.json"),
            r#"{"oauthAccount": {"emailAddress": "good@example.com"}}"#,
        )
        .unwrap();
        std::fs::write(good.join("auth.json"), r#"{"tokens": {}}"#).unwrap();
        std::fs::write(good.join(".orca-account"), "orca-good@example.com\n").unwrap();
        std::fs::write(bad.join(".claude.json"), "{broken-json").unwrap();
        std::fs::write(bad.join("auth.json"), "not-json").unwrap();
        std::fs::write(bad.join(".orca-account"), [0xff_u8, 0xfe_u8]).unwrap();

        let mixed_json = serve(&verb, &w(&["store", "--json"]));
        assert_eq!(mixed_json.rc, 1, "corrupt markers must surface rc=1: {mixed_json:?}");
        let mixed_json_text = mixed_json.lines.join("\n");
        let doc: Value = serde_json::from_str(&mixed_json_text).unwrap();
        let homes = doc["homes"].as_array().unwrap();
        assert_eq!(homes.len(), 2, "bad-home must not be silently dropped: {doc}");
        let good_row = homes.iter().find(|h| h["name"] == "good-home").unwrap();
        assert_eq!(good_row["claude"], json!(true), "{good_row}");
        assert_eq!(good_row["codex"], json!(true), "{good_row}");
        assert_eq!(good_row["owner"], json!("go***@example.com"), "store --json must mask owner email: {good_row}");
        assert_eq!(good_row["marker"], json!("or***@example.com"), "store --json must mask marker email: {good_row}");
        assert!(
            !mixed_json_text.contains("good@example.com") && !mixed_json_text.contains("orca-good@example.com"),
            "store --json must never leak raw email addresses: {mixed_json_text}"
        );
        let bad_row = homes.iter().find(|h| h["name"] == "bad-home").unwrap();
        assert!(bad_row["claude"].is_null(), "corrupt .claude.json must be null/UNKNOWN, not false: {bad_row}");
        assert!(bad_row["codex"].is_null(), "corrupt auth.json must be null/UNKNOWN, not false: {bad_row}");
        assert!(bad_row["claude_error"].as_str().is_some(), "{bad_row}");
        assert!(bad_row["codex_error"].as_str().is_some(), "{bad_row}");
        assert!(bad_row["marker_error"].as_str().is_some(), "{bad_row}");
        let errs = doc["errors"].as_array().unwrap();
        assert!(errs.len() >= 3, "expected 3 marker diagnostics: {errs:?}");

        // Human view masks good@example.com and surfaces UNKNOWN for bad-home.
        let mixed_human = serve(&verb, &w(&["store"]));
        assert_eq!(mixed_human.rc, 1, "{mixed_human:?}");
        let joined = mixed_human.lines.join("\n");
        assert!(joined.contains("go***@example.com"), "human view must show masked owner: {joined}");
        assert!(!joined.contains("good@example.com"), "human view must never leak raw email: {joined}");
        assert!(joined.contains("UNKNOWN"), "human view must surface unreadable markers: {joined}");

        // 3. Unreadable directory via chmod 0o000 (when not running as root on Unix).
        #[cfg(unix)]
        if fleetd_infra::peer::effective_uid() != 0 {
            use std::os::unix::fs::PermissionsExt;
            let perm_dir = tmp("store-chmod");
            let accts = perm_dir.join("accounts");
            std::fs::create_dir_all(&accts).unwrap();
            std::fs::set_permissions(&accts, std::fs::Permissions::from_mode(0o000)).unwrap();
            let pverb = Verb {
                state_root: &perm_dir,
                caller: Caller::default(),
                stdin: None,
                now: 1_700_000_000.0,
                sources: &sources,
                deadline: None,
            };
            let denied = serve(&pverb, &w(&["store", "--json"]));
            std::fs::set_permissions(&accts, std::fs::Permissions::from_mode(0o700)).unwrap();
            let _ = std::fs::remove_dir_all(&perm_dir);
            assert_eq!(denied.rc, 1, "PermissionDenied on accounts root must fail, got {denied:?}");
            assert!(denied.notes.join("\n").contains("UNKNOWN"), "{denied:?}");
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn serve_store_usage_shows_each_accounts_last_read_usage_and_age() {
        let dir = tmp("store-usage");
        let sources = Sources::default();
        let now = 1_700_000_000.0;
        let verb = Verb {
            state_root: &dir,
            caller: Caller::default(),
            stdin: None,
            now,
            sources: &sources,
            deadline: None,
        };

        let alpha = dir.join("accounts/alpha");
        let beta = dir.join("accounts/beta");
        std::fs::create_dir_all(&alpha).unwrap();
        std::fs::create_dir_all(&beta).unwrap();
        std::fs::write(
            alpha.join(".claude.json"),
            r#"{"oauthAccount": {"emailAddress": "alpha@example.com"}}"#,
        )
        .unwrap();
        std::fs::write(
            beta.join(".claude.json"),
            r#"{"oauthAccount": {"emailAddress": "beta@example.com"}}"#,
        )
        .unwrap();

        // The usage reader's v1 record: alpha's last good reading is one hour old, beta's account is absent.
        let record = dir.join("usage-reader.json");
        std::fs::write(
            dir.join("settings.json"),
            json!({"planner.usage_record": record.display().to_string()}).to_string(),
        )
        .unwrap();
        std::fs::write(
            &record,
            json!({
                "v": 1,
                "accounts": {
                    "alpha@example.com": {
                        "tier": "max",
                        "gauges": [
                            {"label": "5h", "utilization": 0.25, "reset": now - 1800.0},
                            {"label": "7d", "utilization": 0.60, "reset": now + 400_000.0}
                        ],
                        "ok_at": now - 3600.0
                    }
                }
            })
            .to_string(),
        )
        .unwrap();

        // Without --usage nothing names usage, in human or --json output.
        let plain = serve(&verb, &w(&["store"]));
        assert_eq!(plain.rc, 0, "{plain:?}");
        assert!(!plain.lines.join("\n").contains("usage="), "{:?}", plain.lines);
        let plain_json = serve(&verb, &w(&["store", "--json"]));
        let plain_doc: Value = serde_json::from_str(&plain_json.lines.join("\n")).unwrap();
        assert!(
            plain_doc["homes"].as_array().unwrap().iter().all(|h| h.get("usage").is_none()),
            "{plain_doc}"
        );

        let human = serve(&verb, &w(&["store", "--usage"]));
        assert_eq!(human.rc, 0, "{human:?}");
        let joined = human.lines.join("\n");
        assert!(
            joined.contains("usage=5h 75% left / 7d 40% left · read 1h00m ago"),
            "{joined}"
        );
        assert!(joined.contains("usage=NOT READ"), "{joined}");
        assert!(!joined.contains("alpha@example.com") && !joined.contains("beta@example.com"), "{joined}");
        // --usage only appends the usage word to each home line: every other line is byte for byte the plain one.
        assert_eq!(human.lines.len(), plain.lines.len(), "{:?} vs {:?}", human.lines, plain.lines);
        for (with, without) in human.lines.iter().zip(plain.lines.iter()) {
            if with == without {
                continue;
            }
            let rest = with
                .strip_prefix(without.as_str())
                .unwrap_or_else(|| panic!("--usage moved a line: {with:?} vs {without:?}"));
            assert!(rest.starts_with("  usage="), "{rest}");
        }

        let as_json = serve(&verb, &w(&["store", "--json", "--usage"]));
        assert_eq!(as_json.rc, 0, "{as_json:?}");
        let text = as_json.lines.join("\n");
        let doc: Value = serde_json::from_str(&text).unwrap();
        let homes = doc["homes"].as_array().unwrap();
        let alpha_row = homes.iter().find(|h| h["name"] == "alpha").unwrap();
        assert_eq!(
            alpha_row["usage"],
            json!("5h 75% left / 7d 40% left · read 1h00m ago"),
            "{alpha_row}"
        );
        let beta_row = homes.iter().find(|h| h["name"] == "beta").unwrap();
        assert_eq!(beta_row["usage"], json!("NOT READ"), "{beta_row}");
        assert!(!text.contains("alpha@example.com") && !text.contains("beta@example.com"), "{text}");

        // A record that did not read: every home NOT READ, the why named once in the notes, rc unchanged.
        std::fs::remove_file(&record).unwrap();
        let unread = serve(&verb, &w(&["store", "--usage"]));
        assert_eq!(unread.rc, 0, "{unread:?}");
        assert!(unread.lines.join("\n").contains("usage=NOT READ"), "{:?}", unread.lines);
        assert!(
            unread.notes.join("\n").contains("usage reader has not run"),
            "{:?}",
            unread.notes
        );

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

    #[test]
    fn serve_store_uses_accounts_store_root_and_retire_suffix() {
        let dir = std::env::temp_dir().join(format!("g5-accounts-store-root-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let custom = dir.join("accounts/claude/beta");
        std::fs::create_dir_all(&custom).unwrap();
        std::fs::write(custom.join(".claude.json"), r#"{"oauthAccount":{"emailAddress":"beta@example.com"}}"#).unwrap();
        std::fs::write(custom.join(".credentials.json"), r#"{"token":"x"}"#).unwrap();
        let sources = Sources::default();
        let verb = Verb {
            state_root: &dir,
            caller: Caller::default(),
            stdin: None,
            now: 1_700_000_000.0,
            sources: &sources,
            deadline: None,
        };
        let list = serve(&verb, &["store".into(), "--json".into()]);
        assert_eq!(list.rc, 0, "{list:?}");
        let doc: Value = serde_json::from_str(&list.lines.join("\n")).unwrap();
        assert_eq!(doc["root"], json!(dir.join("accounts/claude").display().to_string()));
        assert_eq!(doc["homes"][0]["name"], json!("beta"));

        let dry = serve(&verb, &["store".into(), "--retire".into(), "beta".into()]);
        assert_eq!(dry.rc, 0, "{dry:?}");
        assert!(custom.join(".credentials.json").exists(), "dry run must not rename");

        let applied = serve(&verb, &["store".into(), "--retire".into(), "beta".into(), "--apply".into()]);
        assert_eq!(applied.rc, 0, "{applied:?}");
        assert!(!custom.join(".credentials.json").exists(), "applied retire must rename");
        assert!(applied.lines[0].contains(".credentials.json.retired-"), "{:?}", applied.lines);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
