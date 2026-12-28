
use super::*;

pub(super) fn resets_doc(state_dir: &Path, cfg: &BurnCfg, now: f64) -> Py {
    let payload = read_state_json(state_dir, "burn-declarations.json");
    let table = payload.as_ref().and_then(|d| {
        if matches!(d.get("families"), Some(Py::Object(_))) {
            d.get("resets")
        } else {
            None
        }
    });
    let mut fams_out: BTreeMap<String, Vec<Py>> = BTreeMap::new();
    if let Some(Py::Object(fam_map)) = table {
        for (fk, windows) in fam_map {
            let fam = fk.clone();
            let mut entries: Vec<(f64, usize, Py)> = Vec::new();
            if let Py::Object(wmap) = windows {
                for (wk, rec) in wmap {
                    let win = wk.clone();
                    let Some(order) = RESET_WINDOWS.iter().position(|&w| w == win) else {
                        continue;
                    };
                    let Py::Object(_) = rec else { continue };
                    let Some(at) = py_num(rec.get("at")).filter(|a| *a > now) else {
                        continue;
                    };
                    let stamp = py_num(rec.get("recorded_at"));
                    let age_s = stamp.map(|st| (now - st) as i64);
                    let source = py_str(rec.get("source"));
                    let text = format!(
                        "{fam} {win} reset at {}, {} (RECORDED {} by {})",
                        owner_clock(&cfg.clock_zone, at, now),
                        fmt_when(Some(at), now),
                        fmt_ago(age_s),
                        source.as_deref().unwrap_or("?"),
                    );
                    let entry = py_dict(vec![
                        ("window", s(&win)),
                        ("at", Py::Float(at)),
                        ("kind", s("recorded")),
                        ("source", source.map(|v| s(&v)).unwrap_or(Py::Null)),
                        ("recorded_at", stamp.map(Py::Float).unwrap_or(Py::Null)),
                        ("age_s", age_s.map(py_int).unwrap_or(Py::Null)),
                        ("text", s(&text)),
                    ]);
                    entries.push((at, order, entry));
                }
            }
            if !entries.is_empty() {
                entries.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
                fams_out.insert(fam, entries.into_iter().map(|(_, _, e)| e).collect());
            }
        }
    }
    let fams_py = Py::Object(fams_out.into_iter().map(|(k, v)| (key(&k), Py::Array(v))).collect());
    py_dict(vec![("families", fams_py)])
}

/// The owner's colours in force, one line each (Capacity, "Declare a budget": "Agents read your colour for a family beside the measured one, until it ends").
pub(crate) fn declared_lines(state_root: &Path, settings: &Settings, now: f64) -> Vec<String> {
    let zone = BurnCfg::load(settings).map_or_else(|_| Zone::utc(), |cfg| cfg.clock_zone);
    let unread = |why: String| vec![format!("  DECLARED BY THE OWNER: UNKNOWN: burn-declarations.json {why}")];
    let doc = match read_text(state_root.join(".state/burn-declarations.json")) {
        Ok(text) => py_loads(&text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(e) => return unread(format!("did not read: {e}")),
    };
    let Ok(doc) = doc else { return unread("is not JSON".to_string()) };
    let Some(Py::Object(families)) = doc.get("families") else { return unread("holds no families map".to_string()) };
    let mut out: Vec<String> = families
        .iter()
        .filter_map(|(family, rec)| {
            let until = py_num(rec.get("until")).filter(|end| *end > now)?;
            let colour = py_str(rec.get("colour"))?;
            let means = match colour.as_str() {
                "YELLOW" => "slow down",
                "ORANGE" => "only what matters",
                "RED" => "stop",
                _ => return None,
            };
            let why = py_str(rec.get("why")).unwrap_or_default().split_whitespace().collect::<Vec<_>>().join(" ");
            Some(format!("  DECLARED BY THE OWNER: {family} {colour} ({means}) until {}: {why}", owner_clock(&zone, until, now)))
        })
        .collect();
    out.sort();
    out
}

pub(super) fn reset_lines(resets: &Py) -> Vec<String> {
    let mut rows: Vec<(f64, String, String)> = Vec::new();
    if let Some(Py::Object(fams)) = resets.get("families") {
        for (fk, entries) in fams {
            let fam = fk.clone();
            if let Py::Array(list) = entries {
                for e in list {
                    if let (Some(at), Some(text)) = (py_num(e.get("at")), py_str(e.get("text"))) {
                        rows.push((at, fam.clone(), text));
                    }
                }
            }
        }
    }
    if rows.is_empty() {
        return Vec::new();
    }
    rows.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    let mut out = vec!["  RESETS RECORDED (`fleet burn reset-seen`; recorded, never measured):".to_string()];
    for (_, _, text) in rows {
        out.push(format!("    {text}"));
    }
    out
}

pub(super) fn cgroup_frozen(cg: &Path) -> (Option<bool>, String) {
    if !cg.is_dir() {
        return (Some(false), format!("{} is gone (its scope exited)", cg.display()));
    }
    let mut events_err = None;
    match read_text(cg.join("cgroup.events")) {
        Ok(text) => {
            for line in text.lines() {
                if let Some((k, v)) = line.split_once(' ') {
                    if k == "frozen" {
                        let trimmed = v.trim();
                        return (Some(trimmed == "1"), format!("cgroup.events frozen {trimmed}"));
                    }
                }
            }
        }
        Err(_) => events_err = Some("OSError"),
    }
    match read_text(cg.join("cgroup.freeze")) {
        Ok(text) => {
            let trimmed = text.trim();
            if trimmed == "0" || trimmed == "1" {
                (Some(trimmed == "1"), format!("cgroup.freeze {trimmed}"))
            } else {
                (None, format!("{}/cgroup.freeze reads {}", cg.display(), py_repr(trimmed)))
            }
        }
        Err(_) => (
            None,
            format!(
                "{}: cgroup.events {} and cgroup.freeze unreadable (OSError)",
                cg.display(),
                if let Some(e) = events_err { format!("unreadable ({e})") } else { "has no frozen line".to_string() }
            ),
        ),
    }
}

fn resolve_cgroup_under(root: &Path, cg_str: &str) -> Result<PathBuf, String> {
    if cg_str.is_empty() || cg_str.contains('\0') {
        return Err(format!("invalid cgroup path {}", py_repr(cg_str)));
    }
    let raw = if Path::new(cg_str).is_absolute() {
        PathBuf::from(cg_str)
    } else {
        root.join(cg_str)
    };
    match std::fs::canonicalize(&raw) {
        Ok(real) if real.starts_with(root) => Ok(real),
        Ok(_) => Err(format!("{} escapes cgroup root {}", py_repr(cg_str), root.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if std::fs::symlink_metadata(&raw).is_ok() {
                return Err(format!("{} is a dangling symlink", py_repr(cg_str)));
            }
            let mut norm = PathBuf::new();
            for comp in raw.components() {
                match comp {
                    std::path::Component::CurDir => {}
                    std::path::Component::ParentDir => {
                        norm.pop();
                    }
                    other => norm.push(other.as_os_str()),
                }
            }
            if norm.starts_with(root) {
                Ok(norm)
            } else {
                Err(format!("{} escapes cgroup root {}", py_repr(cg_str), root.display()))
            }
        }
        Err(_) => Err(format!("{} escapes or cannot resolve under {}", py_repr(cg_str), root.display())),
    }
}

pub(super) fn freeze_lines(state_dir: &Path, cfg: &BurnCfg, now: f64) -> Vec<String> {
    let dir = state_dir.join(&cfg.freeze_record_dir);
    let Ok(rd) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut names: Vec<String> = rd
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter_map(|n| n.strip_suffix(".json").map(String::from))
        .filter(|s| (1..=64).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b)))
        .collect();
    names.sort();
    let mut out = Vec::new();
    let root = std::fs::canonicalize(&cfg.cgroup_root).unwrap_or_else(|_| PathBuf::from(&cfg.cgroup_root));
    for seat in names {
        let where_path = dir.join(format!("{seat}.json"));
        let Ok(text) = read_text(&where_path) else {
            continue;
        };
        let Ok(rec) = py_loads(&text) else {
            out.push(format!(
                "  FREEZE UNKNOWN @{seat} — the freeze record {} will not read (JSONDecodeError): it states no horizon, so nothing is held on it; the seat reads UNKNOWN until the writer rewrites or removes it",
                where_path.display()
            ));
            continue;
        };
        let Some(until) = py_num(rec.get("until")).filter(|_| py_str(rec.get("seat")).as_deref() == Some(seat.as_str())) else {
            continue;
        };
        let stamp = fmt_epoch_ts(until);
        let reason = py_str(rec.get("reason")).filter(|r| !r.is_empty()).unwrap_or_else(|| "a dated provider wall".to_string());
        let mut reads = Vec::new();
        if let Some(Py::Array(cgs)) = rec.get("cgroups") {
            for c in cgs {
                if let Some(cg_str) = py_str(Some(c)) {
                    match resolve_cgroup_under(&root, &cg_str) {
                        Ok(p) => reads.push(cgroup_frozen(&p)),
                        Err(why) => reads.push((None, why)),
                    }
                }
            }
        }
        let kernel = if !reads.is_empty() && reads.iter().all(|(v, _)| *v == reads[0].0) {
            reads[0].0
        } else {
            None
        };
        let said: String = reads.iter().map(|(_, w)| w.as_str()).collect::<Vec<_>>().join("; ");
        if kernel == Some(true) && now > until + cfg.overdue_grace_s {
            out.push(format!(
                "  OVERDUE @{seat} — OVERDUE: still FROZEN {}m past its planned thaw {stamp} ({reason}; {said}): the thaw failed or its front and thaw timer died; its pane takes no keystroke and it takes no new work until it is thawed",
                ((now - until) / 60.0).floor() as i64
            ));
        } else if kernel == Some(true) {
            out.push(format!("  FROZEN-until-{stamp} @{seat} — held in place on a dated wall; its work resumes at the thaw, never dead"));
        } else if kernel == Some(false) {
            out.push(format!(
                "  FREEZE UNKNOWN @{seat} — a freeze record says FROZEN until {stamp} but the freezer reads thawed ({said}): the record is stale (the thaw timer fired, or the front died), so nothing holds its wake"
            ));
        } else {
            let tail = if until > now { "; delivery is withheld until then" } else { "" };
            out.push(format!(
                "  FREEZE UNKNOWN @{seat} — a freeze record says FROZEN until {stamp} but the freezer cannot be read ({said}){tail}"
            ));
        }
    }
    out
}

/// Count opaque account identities, not the provider's labels (aliases can name the same identity).
fn passive_codex_observations(root: &Path, settings: &Settings, now: f64) -> usize {
    let record = crate::orcaread::load(root, settings);
    let readings = crate::orcaread::account_readings(record.as_ref(), settings, now);
    readings
        .iter()
        .filter_map(|(address, reading)| {
            let (provider, _) = address.split_once(':')?;
            // The canonical reader leaves used_pct null on stale, failed, or invalid quota readings.
            if crate::modes::family_word(provider, settings) != CODEX_FAMILY || !reading["used_pct"].is_number() {
                return None;
            }
            reading["identity_key"].as_str().filter(|key| !key.trim().is_empty())
        })
        .collect::<BTreeSet<_>>()
        .len()
}

pub(super) fn codex_burn_line(fleet_global: &Path, state_dir: &Path, cfg: &BurnCfg, settings: &Settings, pace: &PoolReading, now: f64) -> String {
    let pool = family_pool(pace, CODEX_FAMILY, now);
    let reading = codex_reading(fleet_global, state_dir, cfg, now);
    let mut facts = "codex runway: not measured (posting valuation absent or stale)".to_string();
    if let Some(ref r) = reading {
        if let (Some(fleet), Some(cause)) = (r.get("fleet"), py_str(r.get("cause"))) {
            let runway = py_num(fleet.get("runway_h"));
            let valid_rw = matches!(fleet.get("runway_h"), None | Some(Py::Null)) || runway.is_some_and(|v| v >= 0.0);
            if valid_rw {
                let rw_part = runway.map(|v| format!("runway {}; ", fmt_hours(Some(v)))).unwrap_or_default();
                facts = format!("codex runway (factual): {rw_part}{cause}");
            }
        }
    } else {
        let count = passive_codex_observations(fleet_global, settings, now);
        if count > 0 {
            let (plural, verb) = if count == 1 { ("", "does") } else { ("s", "do") };
            facts.push_str(&format!(
                "; passive quota: {count} fresh identity-bound Codex login observation{plural} ({verb} not establish pool routing, pace, or whether the pool can take work)"
            ));
        }
    }
    format!("  {}; {facts}", pool_line(&pool, now))
}

pub(super) fn claude_lines(state_dir: &Path, cfg: &BurnCfg, pace: &PoolReading, now: f64) -> Vec<String> {
    let Some(snap) = read_state_json(state_dir, "claude-pace5h.json") else {
        return vec!["  claude pace: not measured — the posting watchdog pass writes it (`fleet proxywatch --post`)".to_string()];
    };
    let policy = cfg.pool_policy();
    let plan_policy_ok = match snap.get("plan_policy") {
        Some(pp) => py_eq(pp, &policy),
        None => policy.get("plan_revision").is_none(),
    };
    let weight_ok = match snap.get("baseline_capacity_weight") {
        Some(w) => py_num(Some(w)) == Some(cfg.baseline_capacity_weight),
        None => true,
    };
    let fresh = py_num(snap.get("v")).map(|n| n as i64) == Some(1)
        && py_num(snap.get("ts")).is_some_and(|ts| now - ts >= 0.0 && now - ts <= cfg.max_age_s as f64)
        && matches!(snap.get("accounts"), Some(Py::Object(_)))
        && plan_policy_ok
        && weight_ok;
    if !fresh {
        return vec!["  claude pace: not measured — the posting watchdog pass writes it (`fleet proxywatch --post`)".to_string()];
    }
    let pool = family_pool(pace, NATIVE_FAMILY, now);
    let pool_text = if pool.get("even_pct_per_h").is_some() {
        pool_line(&pool, now)
    } else {
        format!(
            "Claude pool pace UNKNOWN: {}",
            py_str(pool.get("why")).unwrap_or_else(|| "canonical record absent".to_string())
        )
    };
    let Some(Py::Object(accts)) = snap.get("accounts") else {
        return vec![format!("  claude pool pace: {pool_text}")];
    };
    if accts.is_empty() {
        return vec![format!("  claude pool pace: {pool_text}")];
    }
    let mut rows: Vec<(String, &Py)> = accts
        .iter()
        .map(|(_, v)| (py_str(v.get("label")).unwrap_or_else(|| "None".to_string()), v))
        .collect();
    rows.sort_by(|a, b| a.0.cmp(&b.0));
    let mut out = Vec::new();
    for (label, rec) in rows {
        let state = py_str(rec.get("state")).unwrap_or_else(|| "UNKNOWN".to_string());
        let week_pace = match rec.get("week_pace") {
            Some(wp @ Py::Object(_)) => format!(
                "; 7d {:.0}% at {:.2}%/h, resets {}",
                py_num(wp.get("used_pct")).unwrap_or(0.0),
                py_num(wp.get("pct_per_hour")).unwrap_or(0.0),
                fmt_utc_day(py_num(rec.get("weekly_reset_at")))
            ),
            _ if py_str(rec.get("weekly_basis")).as_deref() == Some("reset-since") => {
                "; 7d UNKNOWN (the week reset; pacing waits for the probe)".to_string()
            }
            _ => {
                let reason = if py_num(rec.get("weekly_reset_at"))
                    .is_some_and(|wr| wr > py_num(rec.get("weekly_at")).unwrap_or(0.0))
                {
                    format!("a weekly pace needs a reading before or inside the last {} (poolfold.dry_window)", cfg.dry_window)
                } else {
                    "no measured weekly window is open".to_string()
                };
                format!("; 7d UNKNOWN ({reason})")
            }
        };
        let desc = if matches!(rec.get("no_window"), Some(Py::Bool(true))) {
            week_pace.strip_prefix("; ").unwrap_or(&week_pace).to_string()
        } else if state == "UNKNOWN" {
            format!("5h UNKNOWN: {}{week_pace}", py_str(rec.get("why")).unwrap_or_else(|| "no reading".to_string()))
        } else {
            let pace_s = py_num(rec.get("pct_per_hour"))
                .map(|p| format!("{p:.1}%/h"))
                .unwrap_or_else(|| "?%/h".to_string());
            let mut head = format!("5h {state}: {:.0}% at {pace_s}", py_num(rec.get("used_pct")).unwrap_or(0.0));
            if let Some(hit) = py_num(rec.get("hit_at")) {
                head.push_str(&format!(", hits 100% ~{}", fmt_utc_hm(Some(hit))));
            } else if let Some(proj) = py_num(rec.get("projected_pct")) {
                head.push_str(&format!(", projects {proj:.0}% at the reset"));
            }
            head.push_str(&format!(", resets {}", fmt_utc_hm(py_num(rec.get("reset_at")))));
            format!("{head}{week_pace}")
        };
        let week_sfx = if matches!(rec.get("pool"), Some(Py::Bool(true)))
            && matches!(rec.get("homed"), Some(Py::Bool(false)))
        {
            let warn = if py_num(rec.get("weekly_pct")).is_none() {
                "; WARNING: weekly pacing UNKNOWN"
            } else {
                ""
            };
            format!("; NO HOME (no live login; not capacity); historical reading only{warn}")
        } else if py_str(rec.get("weekly_basis")).as_deref() == Some("reset-since") {
            let sp = if matches!(rec.get("pool"), Some(Py::Bool(true))) { " (switch pool)" } else { "" };
            format!(
                "; week assumed ~{:.0}% after reset; weekly pacing UNKNOWN{sp}",
                py_num(rec.get("weekly_pct")).unwrap_or(0.0)
            )
        } else if let Some(wpct) = py_num(rec.get("weekly_pct")) {
            let sp = if matches!(rec.get("pool"), Some(Py::Bool(true))) { " (switch pool)" } else { "" };
            let age = match py_num(rec.get("weekly_at")) {
                None => "; weekly reading age UNKNOWN".to_string(),
                Some(at) => format!("; weekly read {:.1}h old", (now - at).max(0.0) / HOUR),
            };
            format!("; week {wpct:.0}%{sp}{age}")
        } else if matches!(rec.get("pool"), Some(Py::Bool(true))) {
            "; WARNING: weekly pacing UNKNOWN — no current weekly reading in the pacing history (switch pool)".to_string()
        } else {
            String::new()
        };
        out.push(format!("  claude pace {label}: {desc}{week_sfx}"));
    }
    out.push(format!("  claude pool pace: {pool_text}"));
    out
}

pub(super) fn roster_lines(state_dir: &Path, now: f64) -> Vec<String> {
    let Some(snap) = read_state_json(state_dir, "capacity-roster.json") else {
        return vec!["  seats: no capacity-roster snapshot yet (the proxywatch pass writes it) — `fleet burn roster` reads it live".to_string()];
    };
    if py_num(snap.get("v")).map(|n| n as i64) != Some(1) {
        return vec!["  seats: no capacity-roster snapshot yet (the proxywatch pass writes it) — `fleet burn roster` reads it live".to_string()];
    }
    let Some(Py::Array(rows)) = snap.get("rows") else {
        return vec!["  seats: no capacity-roster snapshot yet (the proxywatch pass writes it) — `fleet burn roster` reads it live".to_string()];
    };
    let mut groups: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for row in rows {
        let Py::Object(_) = row else { continue };
        let mut name = py_str(row.get("seat")).filter(|v| !v.is_empty()).unwrap_or_else(|| "?".to_string());
        let st = py_str(row.get("state")).filter(|v| !v.is_empty()).unwrap_or_else(|| "UNKNOWN".to_string());
        if st == "DRYDOCK" {
            if let Some(wall) = py_str(row.get("wall")).filter(|w| !w.is_empty()) {
                name.push_str(&format!(" ({wall})"));
            }
        } else if py_str(row.get("sub")).as_deref() == Some("IDLE-READY") {
            name.push_str(" (idle)");
        }
        groups.entry(st).or_default().push(name);
    }
    let ts = py_num(snap.get("ts")).filter(|t| *t != 0.0);
    let age_part = ts.map(|t| format!(", read {} ago", age_m_dh(now - t))).unwrap_or_default();
    let mut parts = Vec::new();
    for st in ["AVAILABLE", "DRYDOCK", "DARK", "UNKNOWN"] {
        if let Some(list) = groups.get(st) {
            if !list.is_empty() {
                parts.push(format!("{st} {}", list.join(", ")));
            }
        }
    }
    let body = if parts.is_empty() { "no seats".to_string() } else { parts.join(" · ") };
    let mut out = vec![format!("  seats (capacity roster{age_part}): {body} — `fleet burn roster` says why")];
    if let Some(behind @ Py::Object(_)) = snap.get("behind") {
        if let Some(text) = py_str(behind.get("text")).filter(|t| !t.is_empty()) {
            let pass_part = ts.map(|t| format!(" (roster pass {} ago)", age_m_dh(now - t))).unwrap_or_default();
            out.push(format!("  capacity{pass_part}: {text}"));
            if let Some(ask) = py_str(behind.get("ask")).filter(|a| !a.is_empty()) {
                out.push(format!("  {ask}"));
            }
        }
    }
    out
}

pub(super) fn render_why(cfg: &BurnCfg, flag: Option<&Py>, now: f64) -> Vec<String> {
    let Some(flag) = flag else {
        return vec!["fleet burn why: NOT MEASURED — no fresh snapshot for that family".to_string()];
    };
    let paced = with_pacing(cfg, flag, now);
    let walled = paced.get("dated_wall").filter(|w| matches!(w, Py::Object(_)));
    let family = py_str(flag.get("family")).unwrap_or_default();
    let colour = py_str(flag.get("colour")).unwrap_or_default();
    let head_col = walled
        .and_then(|w| py_str(w.get("label")))
        .unwrap_or_else(|| colour.clone());
    let wall_note = if walled.is_some() { "; a dated vendor window, not money" } else { "" };
    let prov = py_str(flag.get("provenance")).unwrap_or_default();
    let axis = py_str(flag.get("axis")).filter(|a| !a.is_empty()).unwrap_or_else(|| "no".to_string());
    let say = paced.get("behaviour").and_then(|b| py_str(b.get("say"))).unwrap_or_default();
    let cause = py_str(flag.get("cause")).unwrap_or_default();
    let cause_id = py_str(flag.get("cause_id")).unwrap_or_default();
    let exp_kind = py_str(flag.get("expires_kind")).unwrap_or_default();
    let exp_src = py_str(flag.get("expires_source")).filter(|v| !v.is_empty()).unwrap_or_else(|| "no source recorded".to_string());
    let age_s = match py_num(flag.get("reading_age_s")) {
        None => "unknown".to_string(),
        Some(n) => format!("{}s", n as i64),
    };
    let mut out = vec![
        format!("{family} {head_col} ({prov}, set by the {axis} axis{wall_note})"),
        format!("  do: {say}"),
        format!("  because: {cause}"),
        format!("  handle: {cause_id}"),
        format!("  changes: {} ({exp_kind}; {exp_src})", fmt_when(py_num(flag.get("expires_at")), now)),
        format!("  reading age: {age_s}"),
    ];
    for ax in ["money", "reach", "policy", "declared"] {
        let val = flag
            .get("axes")
            .and_then(|a| py_str(a.get(ax)))
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| "silent".to_string());
        out.push(format!("  axis {ax:<9} {val}"));
    }
    if let Some(du) = py_str(flag.get("declared_unmeasured")).filter(|v| !v.is_empty()) {
        out.push(format!(
            "  the owner declared this family unmeasured: {du} (a declared GREY states coverage and is not ranked)"
        ));
    }
    if let Some(cov @ Py::Object(_)) = flag.get("coverage") {
        let measured = py_num(cov.get("measured")).unwrap_or(0.0) as i64;
        let total = py_num(cov.get("total")).unwrap_or(0.0) as i64;
        let tail = py_str(cov.get("unread_why"))
            .filter(|w| !w.is_empty())
            .map(|w| format!("; unread: {w}"))
            .unwrap_or_default();
        out.push(format!("  coverage: {measured} of {total} accounts read{tail}"));
    }
    out
}

#[cfg(test)]
mod wave3_hardening_tests {
    use super::*;

    #[test]
    fn wave3_freeze_lines_rejects_cgroup_path_traversal_and_escape() {
        let tmp = std::env::temp_dir().join(format!("g5-burn-cg-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let state = tmp.join("state");
        let fdir = state.join("freeze");
        let cg_root = tmp.join("cgroup");
        let outside = tmp.join("outside");
        let inside = cg_root.join("seat-ok.scope");
        std::fs::create_dir_all(&fdir).unwrap();
        std::fs::create_dir_all(&inside).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("cgroup.events"), "frozen 1\n").unwrap();
        std::fs::write(inside.join("cgroup.events"), "frozen 1\n").unwrap();
        std::os::unix::fs::symlink(&outside, cg_root.join("escape-link")).unwrap();

        let now = 1_800_000_000.0;
        let rec = |seat: &str, cg: &str| {
            serde_json::json!({
                "seat": seat,
                "until": now + 3600.0,
                "cgroups": [cg],
            })
            .to_string()
        };
        std::fs::write(fdir.join("rel-esc.json"), rec("rel-esc", "../outside")).unwrap();
        std::fs::write(
            fdir.join("abs-esc.json"),
            rec("abs-esc", outside.to_str().unwrap()),
        )
        .unwrap();
        std::fs::write(fdir.join("sym-esc.json"), rec("sym-esc", "escape-link")).unwrap();
        std::fs::write(fdir.join("good-seat.json"), rec("good-seat", "seat-ok.scope")).unwrap();

        let mut doc = serde_json::Map::new();
        doc.insert("proxy.freeze_record_dir".into(), serde_json::json!("freeze"));
        doc.insert(
            "seat_availability.cgroup_root".into(),
            serde_json::json!(cg_root.to_str().unwrap()),
        );
        let cfg = BurnCfg::load(&Settings::from_doc(doc)).unwrap();
        let out = freeze_lines(&state, &cfg, now);
        let _ = std::fs::remove_dir_all(&tmp);

        for bad in ["@rel-esc", "@abs-esc", "@sym-esc"] {
            let line = out
                .iter()
                .find(|l| l.contains(bad))
                .unwrap_or_else(|| panic!("missing line for {bad}: {out:?}"));
            assert!(
                line.contains("FREEZE UNKNOWN"),
                "escaped cgroup must read FREEZE UNKNOWN, got: {line}"
            );
        }
        let good = out.iter().find(|l| l.contains("@good-seat")).unwrap();
        assert!(
            good.contains("FROZEN-until-"),
            "in-root cgroup must still read FROZEN, got: {good}"
        );
    }
}
