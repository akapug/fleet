
use super::*;

/// The record of the press "Declare a budget", under the state root; the board looks at its time too (board/budget.rs).
pub(crate) const DECLARED: &str = ".state/burn-declarations.json";

/// The owner's colours in force, one line each (Capacity, "Declare a budget": "Agents read your colour for a family beside the measured one, until it ends").
pub(crate) fn declared_lines(state_root: &Path, settings: &Settings, now: f64) -> Vec<String> {
    let zone = BurnCfg::load(settings).map_or_else(|_| Zone::utc(), |cfg| cfg.clock_zone);
    let unread = |why: String| vec![format!("  DECLARED BY THE OWNER: UNKNOWN: burn-declarations.json {why}")];
    let doc = match read_text(state_root.join(DECLARED)) {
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
    let readings = crate::orcaread::account_readings(record.as_ref(), &[], settings, now);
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
pub(super) fn codex_runway_line(fleet_global: &Path, state_dir: &Path, cfg: &BurnCfg, settings: &Settings, now: f64) -> String {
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
    format!("  {facts}")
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
