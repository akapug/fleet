//! The per-account blocks under each family's flag (gen3 fleetd/burnverbs.py `account_blocks`, `anthropic_lines`,
//! `codex_lines`; burnread.py `render`): the native accounts from the resident's fold of the native usage history
//! (`NativeFold`), the homes each login is held in, and the codex accounts from the posting pass's runway record.

use super::*;
use std::os::unix::fs::MetadataExt;

pub(super) const ACCOUNT_WINDOWS: [&str; 2] = ["5h", "7d"];

/// Port of `burnread.py account_key(label)`: `'acct:' + sha256(label.strip().casefold())[:6]`.
pub(super) fn account_key(label: &str) -> Option<String> {
    let norm = label.trim().to_lowercase();
    if norm.is_empty() {
        return None;
    }
    let hex = fleetd_infra::crypto::sha256_hex(norm.as_bytes());
    let prefix = hex.get(..6)?;
    Some(format!("acct:{prefix}"))
}

/// Port of `re.sub(r"acct:[0-9a-f]{6}", lambda m: names.get(m.group(0), m.group(0)), cause)`.
pub(super) fn substitute_acct_keys(cause: &str, names: &BTreeMap<String, String>) -> String {
    if names.is_empty() || !cause.contains("acct:") {
        return cause.to_string();
    }
    let bytes = cause.as_bytes();
    let mut out = String::with_capacity(cause.len());
    let mut i = 0;
    while i < bytes.len() {
        if i + 11 <= bytes.len()
            && &bytes[i..i + 5] == b"acct:"
            && bytes[i + 5..i + 11]
                .iter()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(b))
        {
            if let Some(handle) = cause.get(i..i + 11) {
                if let Some(replacement) = names.get(handle) {
                    out.push_str(replacement);
                    i += 11;
                    continue;
                }
            }
        }
        if let Some(ch) = cause[i..].chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    out
}

pub(super) fn clean_email(v: &str) -> Option<String> {
    let email = v.trim().to_lowercase();
    let mut parts = email.split('@');
    let _local = parts.next()?;
    let domain = parts.next()?;
    if parts.next().is_some() || !domain.contains('.') {
        return None;
    }
    if email.chars().any(|c| (c as u32) < 32 || (c as u32) == 127) {
        return None;
    }
    let slug: String = email
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { '-' })
        .collect();
    if slug.trim_matches('-').is_empty() {
        return None;
    }
    Some(email)
}

pub(super) fn read_plain_json(path: &Path) -> Option<Py> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.file_type().is_file() {
        return None;
    }
    let text = read_text(path).ok()?;
    py_loads(&text).ok()
}

pub(super) fn claude_email(config_dir: &Path) -> Option<String> {
    let real = std::fs::canonicalize(config_dir).unwrap_or_else(|_| config_dir.to_path_buf());
    let doc = read_plain_json(&real.join(".claude.json"))?;
    let oa = doc.get("oauthAccount")?;
    let raw = py_str(oa.get("emailAddress"))?;
    clean_email(&raw)
}

pub(super) fn native_identities(cfg: &BurnCfg) -> BTreeMap<String, Option<String>> {
    let mut seen: BTreeSet<(u64, u64)> = BTreeSet::new();
    let mut homes: Vec<PathBuf> = Vec::new();
    let claude_root = expand_tilde(&cfg.claude_homes);
    if let Ok(entries) = std::fs::read_dir(&claude_root) {
        let mut dirs: Vec<PathBuf> = entries
            .filter_map(|e| e.ok().map(|de| de.path()))
            .filter(|p| p.is_dir())
            .collect();
        dirs.sort();
        for dir in dirs {
            let real = std::fs::canonicalize(&dir).unwrap_or(dir);
            if let Ok(st) = std::fs::metadata(&real) {
                if seen.insert((st.dev(), st.ino())) {
                    homes.push(real);
                }
            }
        }
    }
    let user_home = std::env::var("HOME").unwrap_or_default();
    if !user_home.is_empty() {
        let default_dir = PathBuf::from(&user_home).join(".claude");
        let real_def = std::fs::canonicalize(&default_dir).unwrap_or(default_dir);
        if let Ok(st) = std::fs::metadata(&real_def) {
            if !seen.contains(&(st.dev(), st.ino())) {
                let creds = real_def.join(".credentials.json");
                let creds_present = match std::fs::metadata(&creds) {
                    Ok(_) => true,
                    Err(e) => e.kind() != std::io::ErrorKind::NotFound,
                };
                if creds_present {
                    homes.push(real_def);
                }
            }
        }
    }
    let mut out = BTreeMap::new();
    for home in homes {
        let email = claude_email(&home);
        out.insert(home.display().to_string(), email);
    }
    out
}

#[derive(Clone)]
pub(super) struct AcctWindow {
    label: String,
    used_percent: Option<f64>,
    reset_at: Option<f64>,
}

#[derive(Clone)]
pub(super) struct AcctRow {
    account: String,
    state: String,
    read_at: Option<f64>,
    windows: Vec<AcctWindow>,
}

pub(super) fn acct_row_read(row: &AcctRow) -> bool {
    matches!(row.state.as_str(), "ok" | "no-window" | "exhausted")
        && row.windows.iter().any(|w| w.used_percent.is_some())
}

pub(super) fn fmt_acct_window(cfg: &BurnCfg, row: &AcctRow, label: &str, now: f64) -> Option<String> {
    let w = row.windows.iter().find(|w| w.label == label)?;
    let Some(used) = w.used_percent else {
        return Some(format!("{label} UNKNOWN"));
    };
    let tail = match w.reset_at {
        Some(at) if at > now => format!(" resets {}", owner_clock(&cfg.clock_zone, at, now)),
        _ => String::new(),
    };
    Some(format!("{label} {used:.0}%{tail}"))
}

pub(super) fn fmt_account_line(cfg: &BurnCfg, label: &str, row: Option<&AcctRow>, extra: &str, now: f64) -> String {
    let Some(row) = row.filter(|r| acct_row_read(r)) else {
        let last = row.and_then(|r| r.read_at);
        let state = match last {
            Some(t) if t != 0.0 => format!("UNKNOWN (no reading; last read {})", owner_clock(&cfg.clock_zone, t, now)),
            _ => "UNKNOWN (no reading)".to_string(),
        };
        return format!("      {label:<30} {state}{extra}");
    };
    let spent = row.state == "exhausted" || row.windows.iter().any(|w| w.used_percent.unwrap_or(0.0) >= 100.0);
    let win_parts: Vec<String> = ACCOUNT_WINDOWS
        .iter()
        .filter_map(|w| fmt_acct_window(cfg, row, w, now))
        .collect();
    let status = if spent { "exhausted" } else { "ok" };
    format!("      {label:<30} {}  {status}{extra}", win_parts.join("  "))
}

pub(super) fn account_identity_of(row: &Py) -> String {
    let raw_label = py_str(row.get("account")).unwrap_or_default();
    let ident = py_str(row.get("answers_as"))
        .filter(|v| !v.is_empty())
        .or_else(|| py_str(row.get("email")).filter(|v| !v.is_empty()))
        .unwrap_or_else(|| raw_label.split('#').next().unwrap_or("").to_string());
    if ident.contains('@') {
        ident.trim().to_lowercase()
    } else {
        ident
    }
}

pub(super) fn anthropic_account_block(
    cfg: &BurnCfg,
    fold: Result<&NativeState, String>,
    now: f64,
    names: &mut BTreeMap<String, String>,
) -> Option<Vec<String>> {
    // gen3 burnfold.read: a history that does not read is no rows (its why is the fold's, unsaid on this surface as gen3's).
    let empty = NativeState::default();
    let state = fold.unwrap_or(&empty);
    let best_by_acct = state.best.clone();
    let fold_homes = state.homes.clone();

    let fresh_s = cfg.max_age_s as f64;
    let mut best_money: BTreeMap<String, ((bool, f64), AcctRow)> = BTreeMap::new();
    for row in best_by_acct.values() {
        let probed = py_str(row.get("probed_at")).and_then(|s| parse_pk_ts_epoch(&s));
        let status = py_str(row.get("status")).unwrap_or_default();
        let gauges = match row.get("gauges") {
            Some(Py::Array(g)) => g.as_slice(),
            _ => &[],
        };
        let acct_gauge = gauges.iter().find(|g| py_str(g.get("label")).as_deref() == Some("7d"));
        let fresh = probed.is_some_and(|p| p != 0.0 && (now - p) <= fresh_s);
        let state = if !fresh {
            "stale".to_string()
        } else if !status.starts_with("allowed") && !status.starts_with("blocked") {
            let head = status.split(' ').next().unwrap_or("");
            if head.is_empty() { "unreadable".to_string() } else { head.to_string() }
        } else if acct_gauge.and_then(|g| py_num(g.get("utilization"))).is_none() {
            "no-window".to_string()
        } else {
            "ok".to_string()
        };
        let current = state == "ok" || state == "no-window";
        let mut windows = Vec::new();
        for g in gauges {
            if py_str(g.get("kind")).as_deref() == Some("overage") {
                continue;
            }
            let lbl = py_str(g.get("label")).unwrap_or_default();
            if lbl.contains('-') && !lbl.ends_with("-None") {
                continue;
            }
            let used_percent = if current {
                py_num(g.get("utilization")).map(|u| (u * 1000.0).round() / 10.0)
            } else {
                None
            };
            windows.push(AcctWindow { label: lbl, used_percent, reset_at: py_num(g.get("reset")) });
        }
        let account = account_identity_of(row);
        let rank = (current, probed.unwrap_or(0.0));
        let acct_row = AcctRow { account: account.clone(), state, read_at: probed, windows };
        let take = match best_money.get(&account) {
            None => true,
            Some((prev_rank, _)) => rank > *prev_rank,
        };
        if take {
            best_money.insert(account, (rank, acct_row));
        }
    }

    let rows: Vec<AcctRow> = best_money.into_values().map(|(_, r)| r).collect();
    for r in &rows {
        if let Some(k) = account_key(&r.account) {
            names.insert(k, r.account.clone());
        }
    }

    // native_homes(r, fold, user_home)
    let mut homes: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (path, (_, answer)) in &fold_homes {
        if let Some(addr) = answer.as_ref().filter(|a| !a.is_empty()) {
            homes.entry(addr.clone()).or_default().push(path.clone());
        }
    }
    let held_homes = native_identities(cfg);
    for (path, email) in held_homes {
        if !fold_homes.contains_key(&path) {
            if let Some(addr) = email.filter(|e| !e.is_empty()) {
                homes.entry(addr).or_default().push(path);
            }
        }
    }

    let mut groups: BTreeMap<String, Vec<&AcctRow>> = BTreeMap::new();
    for r in &rows {
        groups.entry(r.account.clone()).or_default().push(r);
    }
    for acct in homes.keys() {
        groups.entry(acct.clone()).or_default();
    }
    let mut block = Vec::new();
    for (held, group) in groups {
        let best = group.into_iter().max_by(|a, b| {
            let ka = (acct_row_read(a), a.read_at.unwrap_or(0.0));
            let kb = (acct_row_read(b), b.read_at.unwrap_or(0.0));
            ka.0.cmp(&kb.0).then_with(|| ka.1.total_cmp(&kb.1))
        });
        let extra = match homes.get(&held).filter(|v| !v.is_empty()) {
            Some(where_paths) => format!("  homes: {}", where_paths.join(", ")),
            None => "  NO HOME (no live login; not capacity)".to_string(),
        };
        block.push(fmt_account_line(cfg, &held, best, &extra, now));
    }
    if block.len() > 1 { Some(block) } else { None }
}

pub(super) fn codex_label(row: &Py) -> String {
    if let Some(email) = py_str(row.get("email")).filter(|v| !v.is_empty()) {
        return email;
    }
    if let Some(aid) = py_str(row.get("account_id")).filter(|v| !v.is_empty()) {
        if aid.chars().count() > 9 {
            let short: String = aid.chars().take(8).collect();
            return format!("{short}…");
        }
        return aid;
    }
    py_str(row.get("file"))
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "?".to_string())
}

pub(super) fn codex_personal_plan(plan: Option<&str>) -> bool {
    matches!(plan, Some("pro"))
}

pub(super) fn codex_plan_proven(row: &Py) -> bool {
    let aid = py_str(row.get("account_id")).filter(|v| !v.is_empty());
    let uid = py_str(row.get("user_id")).filter(|v| !v.is_empty());
    let plan = py_str(row.get("plan")).map(|s| s.trim().to_string()).filter(|v| !v.is_empty());
    (aid.is_some() && codex_personal_plan(plan.as_deref())) || (aid.is_some() && uid.is_some())
}

pub(super) fn codex_account_block(
    fleet_global: &Path,
    state_dir: &Path,
    cfg: &BurnCfg,
    now: f64,
    names: &mut BTreeMap<String, String>,
) -> Option<Vec<String>> {
    let payload = read_state_json(state_dir, "codex-pool-budget.json")?;
    let Py::Object(_) = &payload else { return None };
    let Some(Py::Array(raw_rows)) = payload.get("rows") else { return None };
    let ts = py_num(payload.get("ts")).unwrap_or(0.0);
    let age = now - ts;
    if age < 0.0 || age > cfg.max_age_s as f64 {
        return None;
    }
    // Check eligibility policy file if present; malformed policy -> None (StoreError).
    let policy_path = fleet_global.join("codex").join("eligibility-policy.json");
    let mut withheld_keys: BTreeSet<String> = BTreeSet::new();
    if policy_path.exists() {
        let text = read_text(&policy_path).ok()?;
        let doc = py_loads(&text).ok()?;
        if let Some(Py::Object(decisions)) = doc.get("decisions") {
            for (k, v) in decisions {
                if py_str(v.get("decision")).as_deref() == Some("withhold") {
                    withheld_keys.insert(k.clone());
                }
            }
        }
    }

    let mut rows: Vec<Py> = Vec::new();
    for raw in raw_rows {
        let mut row = if matches!(raw, Py::Object(_)) {
            raw.clone()
        } else {
            py_dict(vec![("state", s("unknown")), ("note", s("malformed budget row"))])
        };
        if !withheld_keys.is_empty() {
            let aid = py_str(row.get("account_id")).unwrap_or_default();
            let uid = py_str(row.get("user_id")).unwrap_or_default();
            let mkey = if !uid.is_empty() { format!("{aid}:{uid}") } else { aid.clone() };
            if withheld_keys.contains(&mkey) || withheld_keys.contains(&aid) {
                continue;
            }
        }
        let proven = codex_plan_proven(&row);
        if let Py::Object(ref mut pairs) = row {
            set_field(pairs, "plan_proven", Py::Bool(proven));
        }
        rows.push(row);
    }

    for row in &rows {
        let src = py_str(row.get("account"))
            .filter(|v| !v.is_empty())
            .or_else(|| py_str(row.get("email")).filter(|v| !v.is_empty()));
        if let Some(acct_src) = src {
            if let Some(k) = account_key(&acct_src) {
                names.insert(k, codex_label(row));
            }
        }
    }

    if rows.len() <= 1 {
        return None;
    }
    rows.sort_by_key(codex_label);
    let mut block = Vec::with_capacity(rows.len());
    for row in &rows {
        let label = codex_label(row);
        let where_str = match pool_member(cfg, row) {
            Some(true) => "  selected capacity".to_string(),
            Some(false) => "  excluded detail, not capacity".to_string(),
            None => {
                let reason = if !matches!(row.get("plan_proven"), Some(Py::Bool(true))) {
                    "canonical member unproven".to_string()
                } else {
                    row.get("effective_plan")
                        .and_then(|e| py_str(e.get("why")))
                        .filter(|v| !v.is_empty())
                        .unwrap_or_else(|| "account class UNKNOWN".to_string())
                };
                format!("  capacity UNKNOWN: {reason}")
            }
        };
        let windows: Vec<AcctWindow> = match row.get("windows") {
            Some(Py::Array(ws)) => ws
                .iter()
                .filter_map(|w| {
                    let wlbl = py_str(w.get("label"))?;
                    Some(AcctWindow {
                        label: wlbl,
                        used_percent: py_num(w.get("used_percent")),
                        reset_at: py_num(w.get("reset_at")),
                    })
                })
                .collect(),
            _ => Vec::new(),
        };
        let acct_row = AcctRow {
            account: label.clone(),
            state: py_str(row.get("state")).unwrap_or_default(),
            read_at: py_num(row.get("read_at")),
            windows,
        };
        block.push(fmt_account_line(cfg, &label, Some(&acct_row), &where_str, now));
    }
    Some(block)
}

pub(super) fn account_blocks(
    fleet_global: &Path,
    state_dir: &Path,
    cfg: &BurnCfg,
    fold: Result<&NativeState, String>,
    now: f64,
) -> (BTreeMap<String, Vec<String>>, BTreeMap<String, String>) {
    let mut blocks = BTreeMap::new();
    let mut names = BTreeMap::new();
    if let Some(anth) = anthropic_account_block(cfg, fold, now, &mut names) {
        blocks.insert(NATIVE_FAMILY.to_string(), anth);
    }
    if let Some(codex) = codex_account_block(fleet_global, state_dir, cfg, now, &mut names) {
        blocks.insert(CODEX_FAMILY.to_string(), codex);
    }
    (blocks, names)
}

pub(super) fn render_flags(
    unread_why: impl FnOnce() -> String,
    cfg: &BurnCfg,
    snap: Option<&Py>,
    accounts: &BTreeMap<String, Vec<String>>,
    names: &BTreeMap<String, String>,
    now: f64,
) -> Vec<String> {
    let Some(snap) = snap else {
        return vec![format!(
            "fleet burn: NOT MEASURED — no fresh burn-flag snapshot: {}. The writer is the POSTING watchdog pass, not the bare status read: `fleet proxywatch --post`.",
            unread_why()
        )];
    };
    let mut flags: BTreeMap<String, Py> = BTreeMap::new();
    if let Some(Py::Object(fams)) = snap.get("families") {
        for (k, fl) in fams {
            let fam = k.clone();
            flags.insert(fam, with_pacing(cfg, fl, now));
        }
    }
    let over = overall_pacing(snap.get("overall"), &flags);
    let colour = py_str(over.get("colour")).unwrap_or_default();
    let fam_via = py_str(over.get("family"))
        .filter(|f| !f.is_empty())
        .map(|f| format!(" via {f}"))
        .unwrap_or_default();
    let until = fmt_when(py_num(over.get("until")), now);
    let scope = py_str(over.get("scope")).unwrap_or_default();
    let cap = py_num(over.get("capacity")).map(|c| (c as i64).to_string()).unwrap_or_else(|| "None".to_string());
    let mut out = vec![
        format!("OVERALL {colour}{fam_via} — {until} ({scope} scope) — capacity {cap} project(s)"),
        format!("  {:<11} {:<7} {:<9} {:<11} {}", "family", "colour", "axis", "changes", "why"),
    ];
    let mut unread: Vec<String> = Vec::new();
    for (family, fl) in &flags {
        if py_str(fl.get("colour")).as_deref() == Some("GREY")
            && py_str(fl.get("cause_id")).as_deref() == Some("money:no-reader")
            && py_str(fl.get("provenance")).as_deref() == Some("unmeasured")
            && py_str(fl.get("declared_unmeasured")).filter(|v| !v.is_empty()).is_none()
        {
            unread.push(family.clone());
        }
    }
    for (family, fl) in &flags {
        if unread.contains(family) {
            continue;
        }
        let walled = fl.get("dated_wall").filter(|w| matches!(w, Py::Object(_)));
        let col = py_str(fl.get("colour")).unwrap_or_default();
        let disp_col = if walled.is_some() { "WALLED" } else { col.as_str() };
        let axis_s = py_str(fl.get("axis")).filter(|a| !a.is_empty()).unwrap_or_else(|| "-".to_string());
        let disp_axis = if walled.is_some() { "window" } else { axis_s.as_str() };
        let ch = fmt_when(py_num(fl.get("expires_at")), now);
        let raw_cause = py_str(fl.get("cause")).unwrap_or_default();
        let cause = substitute_acct_keys(&raw_cause, names);
        out.push(format!("  {family:<11} {disp_col:<7} {disp_axis:<9} {ch:<11} {cause}"));

        let say = fl.get("behaviour").and_then(|b| py_str(b.get("say"))).unwrap_or_default();
        let mut marks: Vec<String> = Vec::new();
        if walled.is_some() {
            marks.push(say.clone());
        }
        if col == "ORANGE"
            || fl.get("pacing_exemption").and_then(|p| py_str(p.get("state"))).as_deref() == Some("unknown")
        {
            marks.push(say);
        }
        let prov = py_str(fl.get("provenance")).unwrap_or_default();
        if prov == "owner-declared" {
            marks.push("DECLARED by the owner, not measured".to_string());
        }
        if prov == "derived" {
            marks.push("DERIVED from a proxy measure, not a direct reading".to_string());
        }
        if py_str(fl.get("money_provenance")).as_deref() == Some("certified-local") {
            marks.push("money CERTIFIED by the seat that runs the local hardware, not a vendor measurement".to_string());
        }
        if truthy(fl.get("declared_ignored")) {
            marks.push("an owner declaration is OUTRANKED by this measured reading and did not apply".to_string());
        }
        if let Some(du) = py_str(fl.get("declared_unmeasured")).filter(|v| !v.is_empty()) {
            marks.push(format!(
                "the owner DECLARED this family unmeasured ({du}); a declared GREY is a coverage statement and is not ranked against a reading"
            ));
        }
        if truthy(fl.get("capped_by_coverage")) {
            let cov = fl.get("coverage");
            let u = cov.and_then(|c| py_num(c.get("unread"))).unwrap_or(0.0) as i64;
            let t = cov.and_then(|c| py_num(c.get("total"))).unwrap_or(0.0) as i64;
            let uwhy = cov
                .and_then(|c| py_str(c.get("unread_why")))
                .filter(|v| !v.is_empty())
                .unwrap_or_else(|| "no reason recorded".to_string());
            marks.push(format!("GREEN unreachable: {u} of {t} accounts unread ({uwhy})"));
        } else if matches!(fl.get("abundance_read"), Some(Py::Bool(false))) {
            marks.push("GREEN not claimed: no abundance reading exists on this host yet".to_string());
        }
        for mark in marks {
            out.push(format!("      {mark}"));
        }
        if let Some(block) = accounts.get(family) {
            out.extend(block.iter().cloned());
        }
    }
    if !unread.is_empty() {
        let (grey_say, _, _) = behaviour_for("GREY");
        out.push(format!("  GREY        no money reader yet for {} — {grey_say}", unread.join(", ")));
    }
    out
}
