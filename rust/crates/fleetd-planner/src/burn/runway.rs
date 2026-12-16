//! `fleet burn horizon` and `fleet burn runway` (gen3 fleetd/burnverbs.py `_horizon`, `_runway`, `codex_reading`,
//! `codex_render`): the owner's Claude pool horizon (`pace-horizon.json`) and the codex pool's per-account pace
//! (`codex-runway.json`, `codex-pool-budget.json`).

use super::*;

pub(super) fn serve_horizon(state_dir: &Path, now: f64) -> Read {
    let path = state_dir.join("pace-horizon.json");
    let text = match read_text(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Read::Answer(Answer {
                lines: vec![
                    "fleet burn horizon: anthropic has no owner horizon; the pool paces to the soonest weekly reset that returns at least half a week".to_string(),
                ],
                notes: Vec::new(),
                rc: 0,
            });
        }
        Err(_) => {
            return Read::Answer(Answer {
                lines: vec!["fleet burn horizon: UNKNOWN — authored horizon unreadable/malformed".to_string()],
                notes: Vec::new(),
                rc: 3,
            });
        }
    };
    let doc = match py_loads(&text) {
        Ok(d) => d,
        Err(_) => {
            return Read::Answer(Answer {
                lines: vec!["fleet burn horizon: UNKNOWN — authored horizon unreadable/malformed".to_string()],
                notes: Vec::new(),
                rc: 3,
            });
        }
    };
    let Py::Object(_) = &doc else {
        return Read::Answer(Answer {
            lines: vec!["fleet burn horizon: UNKNOWN — authored horizon malformed".to_string()],
            notes: Vec::new(),
            rc: 3,
        });
    };
    let Some(rec) = doc.get(NATIVE_FAMILY) else {
        return Read::Answer(Answer {
            lines: vec![
                "fleet burn horizon: anthropic has no owner horizon; the pool paces to the soonest weekly reset that returns at least half a week".to_string(),
            ],
            notes: Vec::new(),
            rc: 0,
        });
    };
    let Some(at) = (match rec {
        Py::Object(_) => py_num(rec.get("at")),
        _ => None,
    }) else {
        return Read::Answer(Answer {
            lines: vec!["fleet burn horizon: UNKNOWN — authored horizon instant malformed".to_string()],
            notes: Vec::new(),
            rc: 3,
        });
    };
    if at <= now {
        return Read::Answer(Answer {
            lines: vec![format!(
                "fleet burn horizon: UNKNOWN — authored horizon expired {}; `fleet burn horizon {NATIVE_FAMILY} --clear` retires it",
                fmt_utc_ymd_hm(at)
            )],
            notes: Vec::new(),
            rc: 3,
        });
    }
    if let Some(raw_rate) = rec.get("max_pct_per_hour") {
        let rate = py_num(Some(raw_rate));
        if rate.is_none_or(|r| r <= 0.0) {
            return Read::Answer(Answer {
                lines: vec!["fleet burn horizon: UNKNOWN — authored horizon rate malformed".to_string()],
                notes: Vec::new(),
                rc: 3,
            });
        }
    }
    let by = py_str(rec.get("by")).filter(|v| !v.is_empty()).unwrap_or_else(|| "?".to_string());
    let why_part = py_str(rec.get("why"))
        .filter(|v| !v.is_empty())
        .map(|w| format!(": {w}"))
        .unwrap_or_default();
    let rate_part = py_num(rec.get("max_pct_per_hour"))
        .map(|r| format!("; pace target {r:.1}%/h"))
        .unwrap_or_default();
    Read::Answer(Answer {
        lines: vec![format!(
            "fleet burn horizon: anthropic lasts until {} (set by {by}{why_part}{rate_part})",
            fmt_utc_day(Some(at))
        )],
        notes: Vec::new(),
        rc: 0,
    })
}

// -- runway ---------------------------------------------------------------------------------------

pub(super) fn codex_policy_ok(fleet_global: &Path, payload_ts: f64) -> bool {
    let policy_path = fleet_global.join("codex").join("eligibility-policy.json");
    if !policy_path.exists() {
        return true;
    }
    let Ok(text) = read_text(&policy_path) else {
        return false;
    };
    let Ok(doc) = py_loads(&text) else {
        return false;
    };
    let Some(rev) = py_num(doc.get("revision")) else {
        return false;
    };
    let Some(updated_at) = py_num(doc.get("updated_at")) else {
        return false;
    };
    !(rev > 0.0 && updated_at >= payload_ts)
}

pub(super) fn codex_reading(fleet_global: &Path, state_dir: &Path, cfg: &BurnCfg, now: f64) -> Option<Py> {
    let payload = read_state_json(state_dir, "codex-runway.json")?;
    let Py::Object(_) = &payload else {
        return None;
    };
    if py_num(payload.get("v")).map(|n| n as i64) != Some(1) {
        return None;
    }
    let ts = py_num(payload.get("ts"))?;
    let age = now - ts;
    if age < 0.0 || age > cfg.max_age_s as f64 {
        return None;
    }
    let expected_policy = cfg.pool_policy();
    match payload.get("pool_policy") {
        Some(pol) if py_eq(pol, &expected_policy) => {}
        _ => return None,
    }
    if py_num(payload.get("bonus_tokens_per_credit")) != Some(cfg.bonus_tokens_per_credit) {
        return None;
    }
    if !codex_policy_ok(fleet_global, ts) {
        return None;
    }
    Some(payload)
}

pub(super) fn fmt_py_float(v: f64) -> String {
    if v.fract() == 0.0 && v.abs() < 1e15 {
        format!("{v:.1}")
    } else {
        format!("{v}")
    }
}

pub(super) fn backtest_line(stored: Option<&Py>, now: Option<f64>) -> String {
    let at = stored.and_then(|s| py_num(s.get("ts")));
    let age = match (now, at) {
        (Some(n), Some(a)) => Some(n - a),
        _ => None,
    };
    let best = stored.and_then(|s| py_str(s.get("best"))).filter(|b| !b.is_empty());
    let Some(best) = best else {
        let reason = match stored {
            Some(Py::Object(_)) => format!(
                "{} history line(s), no window with n >= {CALIBRATE_MIN_N}",
                py_num(stored.and_then(|s| s.get("lines"))).unwrap_or(0.0) as i64
            ),
            _ => "the watchdog pass has not stored one".to_string(),
        };
        return match age {
            Some(a) => format!("runway backtest: UNCALIBRATED ({reason}; stored {}s ago)", a as i64),
            None => format!("runway backtest: UNCALIBRATED ({reason})"),
        };
    };
    if matches!(stored.and_then(|s| s.get("uncalibrated")), Some(Py::Bool(true))) {
        let lines = py_num(stored.and_then(|s| s.get("lines"))).unwrap_or(0.0) as i64;
        return format!("runway backtest: UNCALIBRATED ({lines} history line(s), no window with n >= {CALIBRATE_MIN_N})");
    }
    let win = stored.and_then(|s| s.get("windows")).and_then(|w| w.get(&best));
    let med = py_num(win.and_then(|w| w.get("median_abs_h"))).unwrap_or(0.0);
    let bias = py_num(win.and_then(|w| w.get("bias_h"))).unwrap_or(0.0);
    let n = py_num(win.and_then(|w| w.get("n"))).unwrap_or(0.0) as i64;
    let best_f: f64 = best.parse().unwrap_or(0.0);
    format!(
        "runway backtest: median {med:+.2}h, bias {bias:+.2}h, n={n} (best {}h window)",
        fmt_py_float(best_f)
    )
}

pub(super) fn pool_member(cfg: &BurnCfg, row: &Py) -> Option<bool> {
    let eff = row.get("effective_plan");
    let eff_state = eff.and_then(|e| py_str(e.get("state")));
    if eff_state.as_deref() == Some("unknown") {
        return None;
    }
    if eff_state.as_deref() == Some("excluded") {
        return Some(false);
    }
    let plan = if eff_state.as_deref() == Some("active") {
        eff.and_then(|e| py_str(e.get("class")))
    } else {
        py_str(row.get("plan")).map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
    }?;
    let selected = cfg
        .account_classes
        .iter()
        .any(|w| w.trim().eq_ignore_ascii_case(&plan));
    if selected && matches!(row.get("plan_proven"), Some(Py::Bool(false))) {
        None
    } else {
        Some(selected)
    }
}

pub(super) fn plan_actionable(row: &Py, now: Option<f64>) -> bool {
    if !matches!(row.get("plan_proven"), Some(Py::Bool(true))) {
        return false;
    }
    let Some(member) = py_str(row.get("plan_member")) else {
        return false;
    };
    let Some((fam, rest)) = member.split_once(':') else {
        return false;
    };
    if fam.is_empty()
        || !fam.as_bytes()[0].is_ascii_lowercase()
        || !fam.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
    {
        return false;
    }
    let hex_part = rest.strip_prefix("m-").unwrap_or(rest);
    if !(16..=64).contains(&hex_part.len()) || !hex_part.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return false;
    }
    let eff = row.get("effective_plan");
    if !matches!(eff.and_then(|e| py_str(e.get("state"))).as_deref(), Some("baseline" | "active")) {
        return false;
    }
    match eff.and_then(|e| py_num(e.get("confidence_until"))) {
        None => true,
        Some(end) => now.is_some_and(|n| n < end),
    }
}

pub(super) fn serve_runway(fleet_global: &Path, state_dir: &Path, cfg: &BurnCfg, args: &[String], now: f64) -> Read {
    let mut as_json = false;
    let mut window_h = CODEX_WINDOW_H;
    let mut i = 0;
    while i < args.len() {
        let tok = &args[i];
        if tok == "--json" {
            as_json = true;
        } else if tok == "--window" && i + 1 < args.len() {
            window_h = args[i + 1].parse::<f64>().unwrap_or(0.0);
            if !(window_h > 0.0 && window_h <= 168.0) {
                return refuse(&format!("fleet burn runway: --window takes hours, more than 0 and at most 168\n{USAGE}"));
            }
            i += 1;
        } else {
            return refuse(&format!(
                "fleet burn runway: unknown argument {}\n{USAGE}",
                py_repr(tok)
            ));
        }
        i += 1;
    }
    let reading = codex_reading(fleet_global, state_dir, cfg, now);
    let common = family_pool(&pools_doc(state_dir, cfg, now), CODEX_FAMILY, now);
    let Some(reading) = reading else {
        let line = if as_json {
            fleetd_infra::pyjson::dumps_indented_utf8(&py_dict(vec![("pool", common), ("facts", Py::Null)]), 0)
        } else {
            pool_line(&common, now)
        };
        return Read::Answer(Answer { lines: vec![line], notes: Vec::new(), rc: 3 });
    };
    let mut notes = Vec::new();
    let rec_win = py_num(reading.get("window_h")).unwrap_or(0.0);
    if window_h != rec_win {
        notes.push(format!(
            "fleet burn runway: cached burn span is {}h; --window does not recompute it",
            fmt_g(rec_win)
        ));
    }
    let has_accounts = matches!(reading.get("accounts"), Some(Py::Array(list)) if !list.is_empty());
    let rc = if has_accounts { 0 } else { 3 };
    if as_json {
        let mut pairs = match reading {
            Py::Object(p) => p,
            _ => Vec::new(),
        };
        pairs.push((key("pool"), common));
        let text = dumps_sorted(&Py::Object(pairs));
        return Read::Answer(Answer { lines: text.lines().map(String::from).collect(), notes, rc });
    }
    let mut lines = vec![pool_line(&common, now)];
    let pace_win = py_str(reading.get("pace_window")).unwrap_or_else(|| format!("{}h", fmt_g(rec_win)));
    let passes = py_num(reading.get("passes")).unwrap_or(0.0) as i64;
    lines.push(format!("codex pace over the last {pace_win} ({passes} budget pass(es) read)"));
    lines.push(format!(
        "  {:<26} {:<5} {:<4} {:>5} {:>7} {:>8} {:>8} {:>7} {:<14} {}",
        "account", "plan", "win", "used", "%/h", "to wall", "to reset", "strands", "tokens/%", "state"
    ));
    let reading_ts = py_num(reading.get("ts"));
    if let Some(Py::Array(accts)) = reading.get("accounts") {
        for a in accts {
            let acct = py_str(a.get("account")).unwrap_or_default();
            let plan = py_str(a.get("plan")).unwrap_or_else(|| "?".to_string());
            let win = py_str(a.get("window")).unwrap_or_else(|| "?".to_string());
            let used = py_num(a.get("used_pct")).map(|v| format!("{v:.0}%")).unwrap_or_else(|| "?".to_string());
            let pph = py_num(a.get("pct_per_hour")).map(|v| format!("{v:.2}")).unwrap_or_else(|| "?".to_string());
            let to_wall = fmt_hours(py_num(a.get("hours_to_wall")));
            let to_reset = fmt_hours(py_num(a.get("hours_to_reset")));
            let strand = py_num(a.get("strand_pct")).map(|v| format!("{v:.0}%")).unwrap_or_else(|| "?".to_string());
            let tpp = match py_num(a.get("tokens_per_pct")) {
                Some(v) if v != 0.0 => {
                    let src = if py_str(a.get("weight_source")).as_deref() == Some("measured") { "own" } else { "plan" };
                    format!("{} ({src})", fmt_tokens(Some(v)))
                }
                _ => "?".to_string(),
            };
            let st = py_str(a.get("state")).unwrap_or_default();
            let suffix = if truthy(a.get("size_why")) {
                " (pane host login: beside the sum, size UNKNOWN)"
            } else if pool_member(cfg, a) == Some(false) {
                " (not capacity)"
            } else if truthy(a.get("proven")) {
                ""
            } else {
                " (member not proven)"
            };
            lines.push(format!(
                "  {:<26} {:<5} {:<4} {:>5} {:>7} {:>8} {:>8} {:>7} {:<14} {st}{suffix}",
                &acct[..acct.floor_char_boundary(26)],
                &plan[..plan.floor_char_boundary(5)],
                win,
                used,
                pph,
                to_wall,
                to_reset,
                strand,
                tpp,
            ));
            if let Some(awhy) = py_str(a.get("why")).filter(|w| !w.is_empty()) {
                if st != "measured" || !plan_actionable(a, reading_ts) {
                    lines.push(format!("      {awhy}"));
                }
            }
        }
    }
    if let Some(fleet) = reading.get("fleet") {
        let fst = py_str(fleet.get("state")).unwrap_or_default();
        let tph = fmt_tokens(py_num(fleet.get("tokens_per_hour")));
        let sup = fmt_tokens(py_num(fleet.get("supply_tokens")));
        let runw = if matches!(fleet.get("idle"), Some(Py::Bool(true))) {
            "idle".to_string()
        } else {
            fmt_hours(py_num(fleet.get("runway_h")))
        };
        let hor = fmt_hours(py_num(fleet.get("horizon_h")));
        let hor_at = fmt_local(&cfg.clock_zone, py_num(fleet.get("horizon_at")));
        lines.push(format!("fleet: {fst}; {tph} tokens/h over {}h; supply {sup} tokens; runway {runw}; horizon {hor} ({hor_at})", fmt_g(rec_win)));
        if let Some(fail_n) = py_num(fleet.get("failed_requests")).map(|v| v as i64).filter(|&n| n > 0) {
            let total_tph = py_num(fleet.get("tokens_per_hour")).unwrap_or(0.0);
            let fail_tph = py_num(fleet.get("failed_per_hour")).unwrap_or(0.0);
            let pct = if total_tph > 0.0 { 100.0 * fail_tph / total_tph } else { 0.0 };
            let plural = if fail_n == 1 { "" } else { "s" };
            let fph = fmt_tokens(Some(fail_tph));
            lines.push(format!("  {pct:.0}% of it was {fail_n} failed request{plural} ({fph} tokens/h): spent, and counted"));
        }
        if let Some(why) = py_str(fleet.get("why")).filter(|w| !w.is_empty()) {
            lines.push(format!("  {why}"));
        }
    }
    lines.push(format!("  {}", backtest_line(reading.get("calibrate"), reading_ts)));
    if let Some(credits @ Py::Object(_)) = reading.get("fleet").and_then(|f| f.get("credits")) {
        let per = match credits.get("per") {
            Some(Py::Array(l)) => l.as_slice(),
            _ => &[],
        };
        let unread = match credits.get("unread") {
            Some(Py::Array(l)) => l.as_slice(),
            _ => &[],
        };
        if !per.is_empty() || !unread.is_empty() {
            let held = py_num(credits.get("held")).unwrap_or(0.0) as i64;
            let usable = py_num(credits.get("usable")).unwrap_or(0.0) as i64;
            let val_tok = fmt_tokens(py_num(credits.get("value_tokens")));
            let cr_rw = fmt_hours(py_num(credits.get("runway_h")));
            let unk = py_num(credits.get("unknown")).unwrap_or(0.0) as i64;
            let unk_s = if unk != 0 { format!("; {unk} credit sources of unknown worth") } else { String::new() };
            let bonus = py_num(credits.get("bonus")).unwrap_or(0.0) as i64;
            let bonus_s = if bonus != 0 {
                let configured = per.iter().any(|p| {
                    py_str(p.get("kind")).as_deref() == Some("bonus") && py_num(p.get("value_tokens")).is_some()
                });
                format!(
                    "; {bonus} bonus credits held beside them (worth {})",
                    if configured { "configured" } else { "unmeasured" }
                )
            } else {
                String::new()
            };
            lines.push(format!(
                "reset credits: {held} held, {usable} usable, {val_tok} tokens counted before the horizon (runway with them {cr_rw}){unk_s}{bonus_s}"
            ));
            for p in per {
                let acct = py_str(p.get("account")).unwrap_or_default();
                let plan = py_str(p.get("plan")).unwrap_or_else(|| "?".to_string());
                let pwhy = py_str(p.get("why")).unwrap_or_default();
                lines.push(format!("  {:<26} {:<5} {pwhy}", &acct[..acct.floor_char_boundary(26)], &plan[..plan.floor_char_boundary(5)]));
            }
            for name in unread {
                let n = py_str(Some(name)).unwrap_or_default();
                lines.push(format!("  {:<26} {:<5} the reset-credit balance was not read", &n[..n.floor_char_boundary(26)], ""));
            }
        }
    }
    let verdict = py_str(reading.get("verdict")).unwrap_or_default();
    let cause = py_str(reading.get("cause")).unwrap_or_default();
    lines.push(format!("verdict {verdict}: {cause}"));
    Read::Answer(Answer { lines, notes, rc })
}

// -- burn-flags, resets, freezes, claude-pace, roster -------------------------------------------------

pub(super) fn known_families(raw: Option<&Py>) -> Vec<String> {
    let mut set: BTreeSet<String> = BTreeSet::new();
    set.insert(NATIVE_FAMILY.to_string());
    if let Some(doc) = raw {
        if let Some(Py::Object(fams)) = doc.get("families") {
            for (k, _) in fams {
                set.insert(k.clone());
            }
        }
    }
    set.into_iter().collect()
}

#[cfg(test)]
mod prod_panic_audit_tests {
    use super::*;

    #[test]
    fn prod_panic_audit_serve_runway_handles_multibyte_account_and_plan() {
        let dir = std::env::temp_dir().join(format!(
            "burn-runway-utf8-{}",
            fleetd_infra::crypto::hex_encode(&fleetd_infra::crypto::random_bytes::<8>().unwrap())
        ));
        let state_dir = dir.join(".state");
        std::fs::create_dir_all(&state_dir).unwrap();
        let settings = Settings::empty();
        let cfg = BurnCfg::load(&settings).expect("default BurnCfg loads");
        let now = 1_700_000_000.0;
        let long_acct = format!("a{}", "é".repeat(15));
        let long_plan = "ééé".to_string();
        let reading = py_dict(vec![
            ("v", py_int(1)),
            ("ts", Py::Float(now - 5.0)),
            ("window_h", Py::Float(CODEX_WINDOW_H)),
            ("pool_policy", cfg.pool_policy()),
            ("bonus_tokens_per_credit", Py::Float(cfg.bonus_tokens_per_credit)),
            (
                "accounts",
                Py::Array(vec![py_dict(vec![
                    ("account", Py::Str(long_acct.clone())),
                    ("plan", Py::Str(long_plan.clone())),
                    ("state", Py::Str("measured".into())),
                    ("proven", Py::Bool(true)),
                ])]),
            ),
            (
                "fleet",
                py_dict(vec![
                    ("state", Py::Str("measured".into())),
                    (
                        "credits",
                        py_dict(vec![
                            ("held", py_int(1)),
                            ("usable", py_int(1)),
                            (
                                "per",
                                Py::Array(vec![py_dict(vec![
                                    ("account", Py::Str(long_acct.clone())),
                                    ("plan", Py::Str(long_plan)),
                                    ("why", Py::Str("ok".into())),
                                ])]),
                            ),
                            ("unread", Py::Array(vec![Py::Str(long_acct)])),
                        ]),
                    ),
                ]),
            ),
            ("verdict", Py::Str("ok".into())),
            ("cause", Py::Str("healthy".into())),
        ]);
        std::fs::write(
            state_dir.join("codex-runway.json"),
            fleetd_infra::pyjson::dumps_indented_utf8(&reading, 0),
        )
        .unwrap();
        let Read::Answer(ans) = serve_runway(&dir, &state_dir, &cfg, &[], now) else {
            panic!("expected Answer");
        };
        assert_eq!(ans.rc, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
