
use super::*;

pub(super) const COLOURS: [&str; 5] = ["GREEN", "YELLOW", "ORANGE", "RED", "GREY"];
pub(super) const DATED_WALL_KINDS: [&str; 3] = ["vendor-reset", "session-reset", "window-reset"];
pub(super) const EXPIRY_ORDER: [&str; 9] = [
    "reset-credit", "weekly-reset", "window-reset", "vendor-reset", "proxy-cooldown",
    "owner-declared", "local-certification", "daily-rollover", "none",
];
pub(super) const MONEY_COVERAGE_FIELDS: [&str; 5] = ["coverage", "capped_by_coverage", "coverage_why", "abundance_read", "caveat"];
pub(super) const SPEND_DOWN_SAY: &str = "keep working at a steady pace until the vendor refuses; do not route critical-path work here";

pub(super) fn colour_rank(c: &str) -> i32 {
    match c {
        "GREEN" => 0,
        "YELLOW" => 1,
        "ORANGE" => 2,
        "RED" => 3,
        _ => -1,
    }
}

pub(super) fn behaviour_for(colour: &str) -> (&'static str, i64, f64) {
    match colour {
        "GREEN" => ("open more lanes for work that is already built up; never speculative", 4, 1.0),
        "YELLOW" => ("normal work", 4, 1.0),
        "ORANGE" => ("pace the work to the measured reset on this account or pool", 4, 1.0),
        "RED" => ("start nothing new on this family; finish or park what is running", 0, 0.0),
        _ => ("not measured: keep eligible work moving and name the unread reader", 4, 1.0),
    }
}

pub(super) fn behaviour_py(say: &str, capacity: i64, delegate_factor: f64) -> Py {
    py_dict(vec![
        ("say", s(say)),
        ("capacity", py_int(capacity)),
        ("delegate_factor", Py::Float(delegate_factor)),
    ])
}

pub(super) fn resolve_codex_pacing(cfg: &BurnCfg, family: &str, now: f64) -> Py {
    if family != CODEX_FAMILY {
        return py_dict(vec![("state", s("none")), ("active", Py::Bool(false))]);
    }
    let Some(ref until) = cfg.codex_pacing_exemption_until else {
        return py_dict(vec![
            ("state", s("unknown")),
            ("active", Py::Null),
            ("why", s("pacing_exemption until must be YYYY-MM-DD")),
        ]);
    };
    let starts = "2026-10-04";
    let premise = "codex-resets-frequent-oct-2026-run-codex-harder";
    let Some(starts_at) = parse_pk_ts_epoch(starts) else {
        return py_dict(vec![
            ("state", s("unknown")),
            ("active", Py::Null),
            ("why", s("pacing_exemption starts is not a calendar date")),
        ]);
    };
    if until.len() != 10 || until.as_bytes()[4] != b'-' || until.as_bytes()[7] != b'-' {
        return py_dict(vec![
            ("state", s("unknown")),
            ("active", Py::Null),
            ("why", s("pacing_exemption until must be YYYY-MM-DD")),
        ]);
    }
    let Some(until_at) = parse_pk_ts_epoch(until) else {
        return py_dict(vec![
            ("state", s("unknown")),
            ("active", Py::Null),
            ("why", s("pacing_exemption until is not a calendar date")),
        ]);
    };
    if fmt_epoch_ts(until_at).get(..10) != Some(until.as_str()) {
        return py_dict(vec![
            ("state", s("unknown")),
            ("active", Py::Null),
            ("why", s("pacing_exemption until is not a calendar date")),
        ]);
    }
    if starts_at > until_at {
        return py_dict(vec![
            ("state", s("unknown")),
            ("active", Py::Null),
            ("why", s("pacing_exemption starts after until")),
        ]);
    }
    let expires_at = until_at + 86400.0;
    let state = if now < starts_at {
        "not-yet"
    } else if now >= expires_at {
        "expired"
    } else {
        "active"
    };
    py_dict(vec![
        ("starts", s(starts)),
        ("until", s(until)),
        ("premise", s(premise)),
        ("starts_at", Py::Float(starts_at)),
        ("expires_at", Py::Float(expires_at)),
        ("state", s(state)),
        ("active", Py::Bool(state == "active")),
    ])
}

pub(super) fn dated_wall(cfg: &BurnCfg, flag: &Py, now: f64) -> Option<f64> {
    if py_str(flag.get("colour")).as_deref() != Some("RED") {
        return None;
    }
    if !py_str(flag.get("expires_kind")).is_some_and(|k| DATED_WALL_KINDS.contains(&k.as_str())) {
        return None;
    }
    let at = py_num(flag.get("expires_at"))?;
    if at <= now || at - now > cfg.walled_until_max_s {
        return None;
    }
    Some(at)
}

pub(super) fn with_pacing(cfg: &BurnCfg, flag: &Py, now: f64) -> Py {
    let mut pairs = match flag {
        Py::Object(p) => p.clone(),
        _ => Vec::new(),
    };
    let colour = py_str(flag.get("colour")).filter(|c| !c.is_empty()).unwrap_or_else(|| "GREY".to_string());
    let family = py_str(flag.get("family")).unwrap_or_default();
    let exemption = resolve_codex_pacing(cfg, &family, now);
    let (base_say, mut cap, mut df) = behaviour_for(&colour);
    let mut say = base_say.to_string();
    if py_str(flag.get("cause_id")).as_deref() == Some("money:ondemand-off-spend-down") && colour == "ORANGE" {
        say = SPEND_DOWN_SAY.to_string();
    }
    pairs.retain(|(k, _)| k.clone() != "dated_wall");
    if let Some(walled) = dated_wall(cfg, flag, now) {
        let ts_s = fmt_epoch_ts(walled);
        let label = format!("WALLED-until-{ts_s}");
        let frozen = cfg.freeze_on_wall;
        say = if frozen {
            format!(
                "WALLED-until-{ts_s}: a dated vendor window, not money; work in flight is held in place (frozen) and resumes at the reset; start nothing new on this family before then"
            )
        } else {
            format!(
                "WALLED-until-{ts_s}: a dated vendor window, not money; nothing freezes its seats (proxy.freeze_on_wall is off and no freeze record is confirmed), so work in flight may fail against the wall until the reset; it is not moved or stopped; start nothing new on this family before then"
            )
        };
        set_field(
            &mut pairs,
            "dated_wall",
            py_dict(vec![
                ("until", Py::Float(walled)),
                ("label", s(&label)),
                ("frozen", Py::Bool(frozen)),
            ]),
        );
    }
    let reach_col = flag.get("axes").and_then(|a| py_str(a.get("reach")));
    let applied = colour == "ORANGE"
        && matches!(exemption.get("active"), Some(Py::Bool(true)))
        && !matches!(reach_col.as_deref(), Some("ORANGE" | "RED"))
        && py_str(flag.get("axis")).as_deref() != Some("reach")
        && py_str(flag.get("family_colour")).as_deref() != Some("RED")
        && !truthy(flag.get("share").and_then(|sh| sh.get("rationed")))
        && !truthy(flag.get("share").and_then(|sh| sh.get("capacity_measured")));
    if applied {
        let (_, gcap, gdf) = behaviour_for("GREEN");
        cap = gcap;
        df = gdf;
        let until = py_str(exemption.get("until")).unwrap_or_default();
        let premise = py_str(exemption.get("premise")).unwrap_or_default();
        say = format!("ORANGE, pacing exempt until {until} (premise {premise})");
    } else if py_str(exemption.get("state")).as_deref() == Some("unknown") {
        let why = py_str(exemption.get("why")).unwrap_or_default();
        say.push_str(&format!("; pacing exemption UNKNOWN: {why}"));
    }
    let mut ex_pairs = match exemption {
        Py::Object(ep) => ep,
        _ => Vec::new(),
    };
    set_field(&mut ex_pairs, "applied", Py::Bool(applied));
    set_field(&mut pairs, "behaviour", behaviour_py(&say, cap, df));
    set_field(&mut pairs, "pacing_exemption", Py::Object(ex_pairs));
    Py::Object(pairs)
}

pub(super) fn overall_pacing(over: Option<&Py>, flags: &BTreeMap<String, Py>) -> Py {
    let mut pairs = match over {
        Some(Py::Object(p)) => p.clone(),
        _ => Vec::new(),
    };
    let scope = over.and_then(|o| py_str(o.get("scope"))).unwrap_or_default();
    let names: Vec<String> = match over.and_then(|o| o.get("families")) {
        Some(Py::Array(list)) => list.iter().filter_map(|v| py_str(Some(v))).collect(),
        _ if scope == "all-families" => flags.keys().cloned().collect(),
        _ => Vec::new(),
    };
    let over_col = over.and_then(|o| py_str(o.get("colour")));
    let tied: Vec<i64> = names
        .iter()
        .filter_map(|f| flags.get(f))
        .filter(|fl| py_str(fl.get("colour")) == over_col)
        .filter_map(|fl| fl.get("behaviour").and_then(|b| py_num(b.get("capacity"))).map(|c| c as i64))
        .collect();
    if let Some(min_cap) = tied.into_iter().min() {
        set_field(&mut pairs, "capacity", py_int(min_cap));
    } else if let Some(fam) = over.and_then(|o| py_str(o.get("family"))) {
        if let Some(fl) = flags.get(&fam) {
            if let Some(fl_cap) = fl.get("behaviour").and_then(|b| py_num(b.get("capacity"))).map(|c| c as i64) {
                let cur = over.and_then(|o| py_num(o.get("capacity"))).map(|c| c as i64).unwrap_or(0);
                set_field(&mut pairs, "capacity", py_int(cur.min(fl_cap)));
            }
        }
    }
    Py::Object(pairs)
}

pub(super) fn compute_overall(flags: &BTreeMap<String, Py>, critical: Option<&[String]>) -> Py {
    let names: Vec<String> = match critical {
        Some(crit) => crit.iter().filter(|f| flags.contains_key(*f)).cloned().collect(),
        None => flags.keys().cloned().collect(),
    };
    let scope = if critical.is_some() { "critical-path" } else { "all-families" };
    let ranked: Vec<&Py> = names
        .iter()
        .filter_map(|f| flags.get(f))
        .filter(|fl| py_str(fl.get("colour")).as_deref() != Some("GREY"))
        .collect();
    if ranked.is_empty() {
        let (_, gcap, _) = behaviour_for("GREY");
        return py_dict(vec![
            ("colour", s("GREY")),
            ("family", Py::Null),
            ("until", Py::Null),
            ("scope", s(scope)),
            ("capacity", py_int(gcap)),
        ]);
    }
    let mut best = ranked[0];
    let rank_key = |fl: &Py| -> (i32, i32) {
        let col = py_str(fl.get("colour")).unwrap_or_default();
        let no_exp = i32::from(matches!(fl.get("expires_at"), None | Some(Py::Null)));
        (colour_rank(&col), no_exp)
    };
    for fl in ranked.iter().skip(1) {
        if rank_key(fl) > rank_key(best) {
            best = fl;
        }
    }
    let best_col = py_str(best.get("colour")).unwrap_or_default();
    let min_cap = ranked
        .iter()
        .filter(|fl| py_str(fl.get("colour")).as_deref() == Some(best_col.as_str()))
        .map(|fl| {
            fl.get("behaviour")
                .and_then(|b| py_num(b.get("capacity")))
                .map(|c| c as i64)
                .unwrap_or_else(|| behaviour_for(&best_col).1)
        })
        .min()
        .unwrap_or(0);
    py_dict(vec![
        ("colour", s(&best_col)),
        ("family", best.get("family").cloned().unwrap_or(Py::Null)),
        ("until", best.get("expires_at").cloned().unwrap_or(Py::Null)),
        ("scope", s(scope)),
        ("families", Py::Array(names.into_iter().map(|n| s(&n)).collect())),
        ("capacity", py_int(min_cap)),
    ])
}

#[allow(clippy::too_many_arguments)]
pub(super) fn make_axis(
    name: &str,
    colour: &str,
    cause: &str,
    cause_id: &str,
    expires_at: Option<f64>,
    expires_kind: Option<&str>,
    expires_source: Option<&str>,
    measured_at: Option<f64>,
) -> Py {
    py_dict(vec![
        ("axis", s(name)),
        ("colour", s(colour)),
        ("cause", s(cause)),
        ("cause_id", s(cause_id)),
        ("expires_at", expires_at.map(Py::Float).unwrap_or(Py::Null)),
        ("expires_kind", expires_kind.map(s).unwrap_or(Py::Null)),
        ("expires_source", expires_source.map(s).unwrap_or(Py::Null)),
        ("measured_at", measured_at.map(Py::Float).unwrap_or(Py::Null)),
    ])
}

pub(super) fn axis_fully_read(axis: &Py) -> bool {
    let Some(cov @ Py::Object(_)) = axis.get("coverage") else {
        return false;
    };
    py_num(cov.get("unread")) == Some(0.0) && py_num(cov.get("total")).is_some_and(|t| t > 0.0)
}

pub(super) fn axis_in_force(axis: &Py, now: f64) -> bool {
    if !axis_fully_read(axis) {
        return false;
    }
    !py_num(axis.get("expires_at")).is_some_and(|e| e <= now)
}

pub(super) fn axis_caveat(axis: &Py, why: &str) -> Py {
    let said = py_str(axis.get("accounts_read")).filter(|v| !v.is_empty());
    let note = match said {
        Some(sv) => format!("common pace caveat: {why}; {sv}"),
        None => format!("common pace caveat: {why}"),
    };
    let cause_raw = py_str(axis.get("cause")).unwrap_or_default();
    let cause_trim = cause_raw.trim_end_matches([' ', '.']);
    let new_cause = if cause_trim.is_empty() {
        note.clone()
    } else {
        format!("{cause_trim}; {note}")
    };
    let mut pairs = match axis {
        Py::Object(p) => p.clone(),
        _ => Vec::new(),
    };
    set_field(&mut pairs, "caveat", s(&note));
    set_field(&mut pairs, "cause", s(&new_cause));
    Py::Object(pairs)
}

pub(super) fn compose_flag(
    cfg: &BurnCfg,
    family: &str,
    axes: &BTreeMap<String, Py>,
    credits: Option<&Py>,
    pool_provenance: Option<&Py>,
    now: f64,
) -> Py {
    let mut headline: Option<&Py> = None;
    let mut colour: Option<String> = None;
    for name in ["money", "reach", "policy"] {
        if let Some(ax) = axes.get(name) {
            if let Some(col) = py_str(ax.get("colour")).filter(|c| c != "GREY") {
                if colour.as_deref().is_none_or(|cur| colour_rank(&col) > colour_rank(cur)) {
                    headline = Some(ax);
                    colour = Some(col);
                }
            }
        }
    }
    let declared = axes.get("declared");
    let mut declared_ignored = false;
    let mut declared_unmeasured: Option<String> = None;
    if let Some(dec) = declared {
        let dcol = py_str(dec.get("colour")).unwrap_or_default();
        if dcol == "GREY" {
            declared_unmeasured = py_str(dec.get("cause"));
            if colour.is_none() {
                headline = Some(dec);
                colour = Some("GREY".to_string());
            }
        } else if !dcol.is_empty() {
            if colour.is_none() {
                headline = Some(dec);
                colour = Some(dcol);
            } else if let Some(ref cur) = colour {
                if colour_rank(&dcol) > colour_rank(cur)
                    || (colour_rank(&dcol) < colour_rank(cur) && truthy(dec.get("lighten")))
                {
                    headline = Some(dec);
                    colour = Some(dcol);
                } else if colour_rank(&dcol) < colour_rank(cur) {
                    declared_ignored = true;
                }
            }
        }
    }
    let money = axes.get("money");
    let coverage = money.and_then(|m| m.get("coverage")).cloned().unwrap_or(Py::Null);
    let (final_colour, cause, cause_id, provenance, axis_name, measured_at) = match (colour, headline) {
        (Some(col), Some(hl)) => {
            let ax_n = py_str(hl.get("axis"));
            let prov = match ax_n.as_deref() {
                Some("declared") => "owner-declared".to_string(),
                Some("policy") => "derived".to_string(),
                _ => py_str(hl.get("provenance")).filter(|v| !v.is_empty()).unwrap_or_else(|| "measured".to_string()),
            };
            (
                col,
                py_str(hl.get("cause")).unwrap_or_default(),
                py_str(hl.get("cause_id")).unwrap_or_default(),
                prov,
                ax_n,
                py_num(hl.get("measured_at")),
            )
        }
        _ => {
            let mut parts = Vec::new();
            for n in ["money", "reach"] {
                if let Some(a) = axes.get(n) {
                    if let Some(c) = py_str(a.get("cause")) {
                        parts.push(c);
                    }
                }
            }
            let c_str = if parts.is_empty() {
                "nothing measures this family".to_string()
            } else {
                parts.join("; ")
            };
            let cid = money
                .and_then(|m| py_str(m.get("cause_id")))
                .filter(|v| !v.is_empty())
                .unwrap_or_else(|| "grey:unmeasured".to_string());
            ("GREY".to_string(), c_str, cid, "unmeasured".to_string(), None, None)
        }
    };
    let (exp_at, exp_kind, exp_src) = match headline {
        None => (None, Some("none".to_string()), None),
        Some(hl) => {
            if let Some(at) = py_num(hl.get("expires_at")).filter(|&v| v != 0.0) {
                (Some(at), py_str(hl.get("expires_kind")), py_str(hl.get("expires_source")))
            } else {
                let hl_col = py_str(hl.get("colour"));
                let mut cands: Vec<&Py> = ["money", "reach", "policy", "declared"]
                    .iter()
                    .filter_map(|n| axes.get(*n))
                    .filter(|a| py_num(a.get("expires_at")).is_some_and(|v| v != 0.0) && py_str(a.get("colour")) == hl_col)
                    .collect();
                cands.sort_by(|a, b| {
                    let ord = |x: &Py| -> usize {
                        py_str(x.get("expires_kind"))
                            .and_then(|k| EXPIRY_ORDER.iter().position(|&e| e == k))
                            .unwrap_or(EXPIRY_ORDER.len())
                    };
                    ord(a).cmp(&ord(b)).then_with(|| {
                        py_num(a.get("expires_at"))
                            .unwrap_or(0.0)
                            .total_cmp(&py_num(b.get("expires_at")).unwrap_or(0.0))
                    })
                });
                if let Some(best) = cands.first() {
                    (
                        py_num(best.get("expires_at")),
                        py_str(best.get("expires_kind")),
                        py_str(best.get("expires_source")),
                    )
                } else {
                    (
                        None,
                        py_str(hl.get("expires_kind")).or_else(|| Some("unknown".to_string())),
                        None,
                    )
                }
            }
        }
    };
    let money_prov = money
        .and_then(|m| py_str(m.get("money_provenance")).or_else(|| py_str(m.get("provenance"))))
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| {
            if money.is_some_and(|m| py_str(m.get("colour")).as_deref() != Some("GREY")) {
                "measured".to_string()
            } else {
                "unmeasured".to_string()
            }
        });
    let axes_summary = py_dict(
        ["money", "reach", "policy", "declared"]
            .into_iter()
            .map(|n| (n, axes.get(n).and_then(|a| a.get("colour").cloned()).unwrap_or(Py::Null)))
            .collect(),
    );
    let mut facts_pairs: Vec<(String, Py)> = Vec::new();
    for name in ["money", "reach", "policy", "declared"] {
        if let Some(ax) = axes.get(name) {
            let mut fp: Vec<(&str, Py)> = Vec::new();
            for k in [
                "axis", "colour", "cause", "cause_id", "expires_at", "expires_kind",
                "expires_source", "measured_at", "provenance", "money_provenance", "lighten",
            ] {
                fp.push((k, ax.get(k).cloned().unwrap_or(Py::Null)));
            }
            if name == "money" {
                for k in MONEY_COVERAGE_FIELDS {
                    fp.push((k, ax.get(k).cloned().unwrap_or(Py::Null)));
                }
            }
            facts_pairs.push((key(name), py_dict(fp)));
        }
    }
    let mut rec_pairs = vec![
        ("family", s(family)),
        ("colour", s(&final_colour)),
        ("axis", axis_name.as_deref().map(s).unwrap_or(Py::Null)),
        ("declared_unmeasured", declared_unmeasured.as_deref().map(s).unwrap_or(Py::Null)),
        ("axes", axes_summary),
        ("cause", s(&cause)),
        ("cause_id", s(&cause_id)),
        ("measured_at", measured_at.map(Py::Float).unwrap_or(Py::Null)),
        (
            "reading_age_s",
            measured_at.map(|m| py_int((now - m).round() as i64)).unwrap_or(Py::Null),
        ),
        ("coverage", coverage),
        ("caveat", money.and_then(|m| m.get("caveat").cloned()).unwrap_or(Py::Null)),
        ("money_provenance", s(&money_prov)),
        ("capped_by_coverage", Py::Bool(truthy(money.and_then(|m| m.get("capped_by_coverage"))))),
        ("coverage_why", money.and_then(|m| m.get("coverage_why").cloned()).unwrap_or(Py::Null)),
        ("abundance_read", money.and_then(|m| m.get("abundance_read").cloned()).unwrap_or(Py::Null)),
        ("reach_cause", axes.get("reach").and_then(|r| r.get("cause").cloned()).unwrap_or(Py::Null)),
        ("reach_expires_at", axes.get("reach").and_then(|r| r.get("expires_at").cloned()).unwrap_or(Py::Null)),
        ("expires_at", exp_at.map(Py::Float).unwrap_or(Py::Null)),
        ("expires_kind", exp_kind.as_deref().map(s).unwrap_or(Py::Null)),
        ("expires_source", exp_src.as_deref().map(s).unwrap_or(Py::Null)),
        ("provenance", s(&provenance)),
        ("declared_ignored", Py::Bool(declared_ignored)),
        ("declared_at", declared.and_then(|d| d.get("measured_at").cloned()).unwrap_or(Py::Null)),
        ("axis_facts", Py::Object(facts_pairs)),
        ("credits", credits.cloned().unwrap_or(Py::Null)),
    ];
    if family == CODEX_FAMILY {
        if let Some(pp) = pool_provenance {
            for k in ["pool_policy", "bonus_tokens_per_credit"] {
                if let Some(v) = pp.get(k) {
                    rec_pairs.push((k, v.clone()));
                }
            }
        } else {
            rec_pairs.push(("pool_policy", cfg.pool_policy()));
            let bonus = money
                .and_then(|m| m.get("bonus_tokens_per_credit").cloned())
                .unwrap_or(Py::Float(cfg.bonus_tokens_per_credit));
            rec_pairs.push(("bonus_tokens_per_credit", bonus));
        }
        let dec_fact = match declared {
            Some(d) => py_dict(
                ["axis", "colour", "cause", "cause_id", "expires_at", "expires_kind", "expires_source", "measured_at", "lighten"]
                    .into_iter()
                    .map(|k| (k, d.get(k).cloned().unwrap_or(Py::Null)))
                    .collect(),
            ),
            None => Py::Null,
        };
        rec_pairs.push(("declared_fact", dec_fact));
    }
    with_pacing(cfg, &py_dict(rec_pairs), now)
}

pub(super) fn independent_axes(flag: &Py, now: f64) -> BTreeMap<String, Py> {
    let mut facts: BTreeMap<String, Py> = BTreeMap::new();
    if let Some(Py::Object(af)) = flag.get("axis_facts") {
        for (k, v) in af {
            facts.insert(k.clone(), v.clone());
        }
    } else {
        if let Some(df @ Py::Object(_)) = flag.get("declared_fact") {
            facts.insert("declared".to_string(), df.clone());
        }
        if let Some(ax_name) = py_str(flag.get("axis")) {
            if matches!(ax_name.as_str(), "reach" | "policy" | "declared") {
                facts.insert(
                    ax_name,
                    py_dict(
                        ["axis", "colour", "cause", "cause_id", "expires_at", "expires_kind", "expires_source", "measured_at", "provenance"]
                            .into_iter()
                            .map(|k| (k, flag.get(k).cloned().unwrap_or(Py::Null)))
                            .collect(),
                    ),
                );
            }
        }
        if !facts.contains_key("declared") {
            if let Some(dcol) = flag.get("axes").and_then(|a| py_str(a.get("declared"))) {
                if COLOURS.contains(&dcol.as_str()) {
                    let why = py_str(flag.get("declared_unmeasured")).unwrap_or_else(|| {
                        "owner declaration retained from a legacy snapshot; its detailed cause and expiry are UNKNOWN".to_string()
                    });
                    facts.insert(
                        "declared".to_string(),
                        make_axis(
                            "declared",
                            &dcol,
                            &why,
                            "declared:retained-fact",
                            None,
                            None,
                            Some("legacy declaration expiry UNKNOWN"),
                            py_num(flag.get("declared_at")),
                        ),
                    );
                }
            }
        }
        if !facts.contains_key("reach") {
            if let Some(rc) = py_str(flag.get("reach_cause")).filter(|v| !v.is_empty()) {
                let rcol = flag.get("axes").and_then(|a| py_str(a.get("reach"))).unwrap_or_default();
                facts.insert(
                    "reach".to_string(),
                    make_axis(
                        "reach",
                        &rcol,
                        &rc,
                        "reach:retained-fact",
                        py_num(flag.get("reach_expires_at")),
                        None,
                        None,
                        None,
                    ),
                );
            }
        }
    }
    let mut out = BTreeMap::new();
    for name in ["reach", "policy", "declared"] {
        if let Some(fact) = facts.get(name) {
            let ok_axis = py_str(fact.get("axis")).as_deref() == Some(name);
            let ok_col = py_str(fact.get("colour")).is_some_and(|c| COLOURS.contains(&c.as_str()));
            let ok_exp = match fact.get("expires_at") {
                None | Some(Py::Null) => true,
                other => py_num(other).is_some_and(|e| e > now),
            };
            if ok_axis && ok_col && ok_exp {
                out.insert(name.to_string(), fact.clone());
            }
        }
    }
    out
}

/// A pool record's identity fields, in the order `pool_identity` reads them.
pub(super) type PoolIdentity = (Option<String>, Option<String>, Option<String>, Vec<String>, Option<String>);

pub(super) fn pool_identity(pool: Option<&Py>) -> Option<PoolIdentity> {
    let p @ Py::Object(_) = pool? else { return None };
    let keys = match p.get("keys") {
        Some(Py::Array(list)) => list.iter().filter_map(|v| py_str(Some(v))).collect(),
        _ => Vec::new(),
    };
    Some((
        py_str(p.get("family")),
        py_str(p.get("scope")),
        py_str(p.get("pool_id")),
        keys,
        py_str(p.get("state")),
    ))
}

pub(super) fn common_money(cfg: &BurnCfg, axis: &Py, pool: Option<&Py>, family: Option<&str>, now: f64) -> Py {
    if py_str(axis.get("colour")).as_deref() == Some("GREY") {
        return axis.clone();
    }
    if let (Some(p @ Py::Object(_)), Some(fam)) = (pool, family) {
        let ts_ok = py_num(p.get("ts")).is_some_and(|t| {
            let age = now - t;
            age >= 0.0 && age <= cfg.max_age_s as f64 && valid_pool(p, t, &["AHEAD", "BEHIND", "ON PACE", "SPENT"])
        });
        let trans_ok = TRANSITION_KEYS
            .iter()
            .all(|k| py_num(p.get(k)).is_none_or(|t| t > now));
        if py_str(p.get("family")).as_deref() == Some(fam)
            && py_str(p.get("scope")).as_deref() == Some("shared")
            && ts_ok
            && trans_ok
        {
            let has_unk = matches!(
                p.get("constraints"),
                Some(Py::Array(cs)) if cs.iter().any(|c| matches!(c.get("unknown"), Some(Py::Array(u)) if !u.is_empty()))
            );
            if has_unk {
                let mut pairs = match axis {
                    Py::Object(ap) => ap.clone(),
                    _ => Vec::new(),
                };
                set_field(&mut pairs, "capped_by_coverage", Py::Bool(true));
                set_field(
                    &mut pairs,
                    "coverage_why",
                    s("required constrained-window evidence UNKNOWN; known shortage remains restrictive"),
                );
                return Py::Object(pairs);
            }
            if let (Some(used), Some(elapsed)) = (py_num(p.get("used_pct")), py_num(p.get("elapsed_pct"))) {
                let lbl = py_str(p.get("window_label")).unwrap_or_else(|| "binding".to_owned());
                let stepped = elapsed_step(cfg, axis, used, elapsed, &lbl, py_num(p.get("reset_at")));
                if let (Some(ann), Some(cand), Some(held), Some(since_post)) = (
                    py_str(p.get("announced_colour")),
                    py_str(stepped.get("colour")),
                    py_num(p.get("held_s")),
                    py_num(p.get("since_last_post_s")),
                ) {
                    if !dwell_allows_post(cfg, &ann, &cand, held, since_post) {
                        return axis.clone();
                    }
                }
                return stepped;
            }
            return axis.clone();
        }
    }
    let mprov = py_str(axis.get("money_provenance"))
        .or_else(|| py_str(axis.get("provenance")))
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "measured".to_string());
    let exp_ok = match axis.get("expires_at") {
        None | Some(Py::Null) => true,
        other => py_num(other).is_some_and(|e| e > now),
    };
    if py_str(axis.get("colour")).as_deref() == Some("RED") && mprov == "measured" && exp_ok {
        return axis.clone();
    }
    let why = pool.and_then(|p| py_str(p.get("why")));
    if why.as_deref() == Some(SPLIT_AUTHORITY_WHY) && axis_in_force(axis, now) {
        return axis_caveat(axis, SPLIT_AUTHORITY_WHY);
    }
    let said = py_str(axis.get("accounts_read")).filter(|v| !v.is_empty());
    let cause = format!(
        "common pace UNKNOWN: {}{}",
        why.as_deref().unwrap_or("common authority absent or expired"),
        said.map(|sv| format!("; {sv}")).unwrap_or_default()
    );
    let mut pairs = match axis {
        Py::Object(ap) => ap.clone(),
        _ => Vec::new(),
    };
    set_field(&mut pairs, "colour", s("GREY"));
    set_field(&mut pairs, "cause", s(&cause));
    set_field(&mut pairs, "cause_id", s("money:common-pace-unknown"));
    set_field(&mut pairs, "provenance", s("unmeasured"));
    set_field(&mut pairs, "money_provenance", s("unmeasured"));
    set_field(&mut pairs, "capped_by_coverage", Py::Bool(true));
    Py::Object(pairs)
}

pub(super) fn current_pool_scope(cfg: &BurnCfg, family: &str, flag: &Py, now: f64) -> Py {
    if family != CODEX_FAMILY {
        return flag.clone();
    }
    let expected_pol = cfg.pool_policy();
    let pol_ok = flag.get("pool_policy").is_some_and(|p| py_eq(p, &expected_pol));
    let bonus_ok = py_num(flag.get("bonus_tokens_per_credit")) == Some(cfg.bonus_tokens_per_credit);
    if pol_ok && bonus_ok {
        return flag.clone();
    }
    let cause = "capacity-pool scope UNKNOWN: this snapshot predates or differs from the original-account/allowance policy or configured bonus calibration; the posting pass must refresh it";
    if matches!(py_str(flag.get("cause_id")).as_deref(), Some("money:vendor-quota-wall" | "money:turn-wall")) {
        let mut pairs = match flag {
            Py::Object(p) => p.clone(),
            _ => Vec::new(),
        };
        set_field(&mut pairs, "money_provenance", s("unmeasured"));
        set_field(&mut pairs, "capped_by_coverage", Py::Bool(true));
        set_field(&mut pairs, "coverage_why", s(cause));
        return Py::Object(pairs);
    }
    let mut unk_pairs = match make_axis("money", "GREY", cause, "money:pool-scope-unknown", None, None, None, None) {
        Py::Object(p) => p,
        _ => Vec::new(),
    };
    set_field(&mut unk_pairs, "provenance", s("unmeasured"));
    set_field(&mut unk_pairs, "capped_by_coverage", Py::Bool(true));
    let mut axes = independent_axes(flag, now);
    axes.insert("money".to_string(), Py::Object(unk_pairs));
    let mut renewed = compose_flag(cfg, family, &axes, flag.get("credits"), Some(flag), now);
    if let Some(pp) = flag.get("pool_pace") {
        if let Py::Object(ref mut rp) = renewed {
            set_field(rp, "pool_pace", pp.clone());
        }
    }
    renewed
}

pub(super) fn common_family(pools_doc: Option<&Py>, family: &str) -> Option<String> {
    if ADAPTER_FAMILIES.contains(&family) {
        return Some(family.to_string());
    }
    let doc = pools_doc?;
    let mut named: BTreeSet<String> = BTreeSet::new();
    if let Some(Py::Array(fs)) = doc.get("families").and_then(|f| f.get("devin")).and_then(|d| d.get("families")) {
        for f in fs {
            if let Some(s) = py_str(Some(f)) {
                named.insert(s);
            }
        }
    }
    if let Some(Py::Array(ps)) = doc.get("pools") {
        for p in ps {
            if py_str(p.get("family")).as_deref() == Some("devin") {
                if let Some(Py::Array(fs)) = p.get("families") {
                    for f in fs {
                        if let Some(s) = py_str(Some(f)) {
                            named.insert(s);
                        }
                    }
                }
            }
        }
    }
    named.contains(family).then(|| "devin".to_string())
}

pub(super) fn current_common_scope(cfg: &BurnCfg, pace: &PoolReading, flag: &Py, now: f64) -> Py {
    let family_str = py_str(flag.get("family")).unwrap_or_default();
    let pool = flag.get("pool_pace");
    let cfamily = common_family(pace.0.as_ref(), &family_str);
    if !matches!(pool, Some(Py::Object(_))) && cfamily.is_none() {
        return flag.clone();
    }
    let mut current = family_pool(pace, &family_str, now);
    if py_str(current.get("state")).as_deref() == Some("UNKNOWN") {
        if let Some(ref cf) = cfamily {
            current = family_pool(pace, cf, now);
        }
    }
    let indep = independent_axes(flag, now);
    let unchanged = ["reach", "policy", "declared"].iter().all(|name| {
        let orig = flag.get("axes").and_then(|a| py_str(a.get(name)));
        let now_col = indep.get(*name).and_then(|a| py_str(a.get("colour")));
        orig == now_col
    });
    let same = pool.is_some_and(|p| py_eq(&current, p));
    if unchanged
        && same
        && (py_str(current.get("state")).as_deref() != Some("UNKNOWN")
            || flag.get("axes").and_then(|a| py_str(a.get("money"))).as_deref() == Some("GREY"))
    {
        return flag.clone();
    }
    let mut money = match flag.get("axis_facts").and_then(|af| af.get("money")) {
        Some(m @ Py::Object(_)) => m.clone(),
        _ => {
            let mcol = flag.get("axes").and_then(|a| py_str(a.get("money"))).unwrap_or_default();
            let mcause = py_str(flag.get("cause")).unwrap_or_default();
            let mcid = py_str(flag.get("cause_id")).unwrap_or_default();
            let mexp = if py_str(flag.get("axis")).as_deref() == Some("money") {
                py_num(flag.get("expires_at"))
            } else {
                None
            };
            let mut ax = make_axis("money", &mcol, &mcause, &mcid, mexp, None, None, None);
            if let Py::Object(ref mut ap) = ax {
                set_field(ap, "provenance", flag.get("money_provenance").cloned().unwrap_or(Py::Null));
            }
            ax
        }
    };
    if let Py::Object(ref mut mp) = money {
        for k in MONEY_COVERAGE_FIELDS {
            if !mp.iter().any(|(ek, _)| ek.clone() == k) {
                set_field(mp, k, flag.get(k).cloned().unwrap_or(Py::Null));
            }
        }
        if !matches!(
            mp.iter().find(|(ek, _)| ek.clone() == "capped_by_coverage").map(|(_, v)| v),
            Some(Py::Bool(_))
        ) {
            set_field(mp, "capped_by_coverage", Py::Bool(true));
            set_field(mp, "coverage_why", s("retained money coverage is UNKNOWN"));
        }
    }
    let ident_same = pool_identity(Some(&current)) == pool_identity(pool);
    let pool_family = cfamily.or_else(|| py_str(current.get("family")));
    let mut guarded = if let Some(ref pf) = pool_family {
        common_money(cfg, &money, if ident_same { Some(&current) } else { None }, Some(pf), now)
    } else {
        money.clone()
    };
    if py_eq(&guarded, &money) && unchanged && same {
        return flag.clone();
    }
    if ident_same
        && !same
        && axis_in_force(&money, now)
        && py_str(guarded.get("colour")).as_deref() != Some("GREY")
        && py_str(guarded.get("caveat")).filter(|v| !v.is_empty()).is_none()
    {
        let pname = py_str(current.get("name")).filter(|v| !v.is_empty()).unwrap_or_else(|| family_str.clone());
        guarded = axis_caveat(&guarded, &format!("the common cache's {pname} record differs from the one this snapshot retained"));
    }
    let mut axes = indep;
    axes.insert("money".to_string(), guarded);
    let mut renewed = compose_flag(cfg, &family_str, &axes, flag.get("credits"), Some(flag), now);
    if let Py::Object(ref mut rp) = renewed {
        set_field(rp, "pool_pace", current);
    }
    renewed
}

pub(super) fn cached_flags<'a>(doc: Option<&Py>, cfg: &BurnCfg, pace: impl FnOnce() -> &'a PoolReading, now: f64) -> (BTreeMap<String, Py>, Option<f64>) {
    let Some(doc) = doc else {
        return (BTreeMap::new(), None);
    };
    let Py::Object(_) = doc else {
        return (BTreeMap::new(), None);
    };
    if py_num(doc.get("fold_version")).map(|n| n as i64) != Some(FOLD_VERSION) {
        return (BTreeMap::new(), None);
    }
    let Some(Py::Object(fams)) = doc.get("families") else {
        return (BTreeMap::new(), None);
    };
    if fams.is_empty() {
        return (BTreeMap::new(), None);
    }
    let Some(ts) = py_num(doc.get("ts")) else {
        return (BTreeMap::new(), None);
    };
    let age = now - ts;
    if age < 0.0 || age > cfg.max_age_s as f64 {
        return (BTreeMap::new(), None);
    }
    let pace = pace();
    let mut out = BTreeMap::new();
    for (fk, raw_flag) in fams {
        let family = fk.clone();
        let mut f_pairs = match raw_flag {
            Py::Object(p) => p.clone(),
            _ => Vec::new(),
        };
        set_field(&mut f_pairs, "family", s(&family));
        let f1 = current_pool_scope(cfg, &family, &Py::Object(f_pairs), now);
        let f2 = current_common_scope(cfg, pace, &f1, now);
        let f3 = with_pacing(cfg, &f2, now);
        out.insert(family, f3);
    }
    (out, Some(age))
}

pub(super) fn cached_flags_snap<'a>(doc: Option<&Py>, cfg: &BurnCfg, pace: &impl Fn() -> &'a PoolReading, now: f64) -> (Option<Py>, Option<f64>) {
    let (flags, age) = cached_flags(doc, cfg, pace, now);
    let Some(mut doc) = doc.filter(|_| !flags.is_empty()).cloned() else {
        return (None, None);
    };
    let prior = doc.get("overall").cloned();
    let mut over = overall_pacing(prior.as_ref(), &flags);
    let any_changed = match doc.get("families") {
        Some(Py::Object(old_fams)) => old_fams.iter().any(|(fk, old)| {
            let fam = fk.clone();
            let old_c = py_str(old.get("colour"));
            let new_c = flags.get(&fam).and_then(|f| py_str(f.get("colour")));
            old_c != new_c
        }),
        _ => false,
    };
    if any_changed {
        let is_crit = prior.as_ref().and_then(|p| py_str(p.get("scope"))).as_deref() == Some("critical-path");
        let crit_names: Option<Vec<String>> = if is_crit {
            match prior.as_ref().and_then(|p| p.get("families")) {
                Some(Py::Array(list)) if !list.is_empty() => Some(list.iter().filter_map(|v| py_str(Some(v))).collect()),
                _ => prior.as_ref().and_then(|p| py_str(p.get("family"))).map(|f| vec![f]),
            }
        } else {
            None
        };
        over = compute_overall(&flags, crit_names.as_deref());
    }
    let fams_py = Py::Object(flags.into_iter().map(|(k, v)| (key(&k), v)).collect());
    let pp = family_pools(pace(), now);
    if let Py::Object(ref mut pairs) = doc {
        set_field(pairs, "families", fams_py);
        set_field(pairs, "overall", over);
        set_field(pairs, "pool_pace", pp);
    }
    (Some(doc), age)
}

pub(super) fn snapshot_why(state_dir: &Path, raw: Option<&Py>, cfg: &BurnCfg, now: f64) -> String {
    let Some(doc) = raw else {
        return format!("no burn-flags.json under {}", state_dir.display());
    };
    let fv = doc.get("fold_version");
    if py_num(fv).map(|n| n as i64) != Some(FOLD_VERSION) {
        let shown = match fv {
            Some(Py::Int(n)) => n.to_string(),
            Some(Py::Str(_)) => py_repr(&py_str(fv).unwrap_or_default()),
            _ => "None".to_string(),
        };
        return format!("burn-flags.json is another version ({shown}, this reader folds {FOLD_VERSION})");
    }
    if !matches!(doc.get("families"), Some(Py::Object(_))) || py_num(doc.get("ts")).is_none() {
        return "burn-flags.json holds no families map or no readable ts".to_string();
    }
    let ts = py_num(doc.get("ts")).unwrap_or(0.0);
    let age = now - ts;
    if age < 0.0 || age > cfg.max_age_s as f64 {
        let when = if age > 0.0 { fmt_utc_day(Some(ts)) } else { "a future instant".to_string() };
        return format!(
            "burn-flags.json is {}s old (bound {}s): the posting pass has not written it since {when}",
            age as i64, cfg.max_age_s
        );
    }
    "burn-flags.json is fresh".to_string()
}

pub(super) fn elapsed_step(
    cfg: &BurnCfg,
    axis: &Py,
    used_pct: f64,
    elapsed_pct: f64,
    label: &str,
    reset_at: Option<f64>,
) -> Py {
    let lead = used_pct - elapsed_pct;
    if !lead.is_finite() || lead < cfg.elapsed_lead_pct {
        return axis.clone();
    }
    let colour = py_str(axis.get("colour")).unwrap_or_default();
    if !matches!(colour.as_str(), "GREEN" | "YELLOW") {
        return axis.clone();
    }
    let mut pairs = match axis {
        Py::Object(ap) => ap.clone(),
        _ => return axis.clone(),
    };
    let prev_cause = py_str(axis.get("cause")).unwrap_or_default();
    let mprov = py_str(axis.get("money_provenance"))
        .or_else(|| py_str(axis.get("provenance")))
        .unwrap_or_else(|| "measured".to_string());
    set_field(&mut pairs, "colour", s("ORANGE"));
    set_field(&mut pairs, "cause_id", s("money:elapsed-pace"));
    set_field(&mut pairs, "stepped_from", s(&colour));
    set_field(&mut pairs, "provenance", s("derived"));
    set_field(&mut pairs, "money_provenance", s(&mprov));
    set_field(
        &mut pairs,
        "cause",
        s(&format!(
            "the loosest account's {label} window is {used_pct:.0}% used with {elapsed_pct:.0}% of it elapsed — \
             {lead:.0} points ahead of its own pace (the band is {:.0}) — the money axis steps {colour} to ORANGE; \
             the reading it steps from: {prev_cause}",
            cfg.elapsed_lead_pct
        )),
    );
    if let Some(exp) = reset_at {
        set_field(&mut pairs, "expires_at", Py::Float(exp));
        set_field(&mut pairs, "expires_kind", s("window-reset"));
    }
    Py::Object(pairs)
}

pub(super) fn dwell_allows_post(
    cfg: &BurnCfg,
    announced: &str,
    candidate: &str,
    held_s: f64,
    since_last_post_s: f64,
) -> bool {
    if announced == candidate {
        return false;
    }
    if cfg.change_dwell_s <= 0.0 || candidate == "RED" {
        return true;
    }
    let worsening = colour_rank(candidate) > colour_rank(announced);
    if worsening && since_last_post_s >= cfg.change_dwell_s {
        return true;
    }
    held_s >= cfg.change_dwell_s
}

#[cfg(test)]
mod burnflags_settings_tests {
    use super::*;
    use serde_json::json;

    fn cfg_with(dwell_s: f64, lead_pct: f64) -> BurnCfg {
        let mut doc = serde_json::Map::new();
        doc.insert("burnflags.change_dwell_s".into(), json!(dwell_s));
        doc.insert("burnflags.elapsed_lead_pct".into(), json!(lead_pct));
        BurnCfg::load(&Settings::from_doc(doc)).unwrap()
    }

    #[test]
    fn elapsed_step_paces_ahead_of_window_to_orange_and_never_mints_red() {
        let cfg = cfg_with(1200.0, 25.0);
        let green = py_dict(vec![("colour", s("GREEN")), ("cause", s("under pace"))]);
        // 78% used with 28% elapsed = 50pt lead >= 25 => ORANGE
        let stepped = elapsed_step(&cfg, &green, 78.0, 28.0, "7d", Some(1_800_000_000.0));
        assert_eq!(py_str(stepped.get("colour")).as_deref(), Some("ORANGE"));
        assert_eq!(py_str(stepped.get("cause_id")).as_deref(), Some("money:elapsed-pace"));

        // Higher threshold (60pt) leaves GREEN untouched
        let loose = cfg_with(1200.0, 60.0);
        let kept = elapsed_step(&loose, &green, 78.0, 28.0, "7d", None);
        assert_eq!(py_str(kept.get("colour")).as_deref(), Some("GREEN"));

        // RED is never lightened
        let red = py_dict(vec![("colour", s("RED")), ("cause", s("wall"))]);
        let stayed_red = elapsed_step(&cfg, &red, 95.0, 10.0, "7d", None);
        assert_eq!(py_str(stayed_red.get("colour")).as_deref(), Some("RED"));
    }

    #[test]
    fn dwell_holds_downgrades_and_flip_backs_until_change_dwell_s() {
        let cfg = cfg_with(1200.0, 25.0);
        assert!(dwell_allows_post(&cfg, "ORANGE", "RED", 0.0, 10.0), "RED always posts at once");
        assert!(!dwell_allows_post(&cfg, "ORANGE", "YELLOW", 600.0, 3600.0), "downgrade waits full dwell");
        assert!(dwell_allows_post(&cfg, "ORANGE", "YELLOW", 1200.0, 3600.0), "downgrade posts after dwell");
        assert!(!dwell_allows_post(&cfg, "YELLOW", "ORANGE", 300.0, 600.0), "flip-back within dwell waits");
        assert!(dwell_allows_post(&cfg, "YELLOW", "ORANGE", 0.0, 1500.0), "fresh worsening past dwell posts at once");

        let zero = cfg_with(0.0, 25.0);
        assert!(dwell_allows_post(&zero, "ORANGE", "YELLOW", 0.0, 0.0), "0 posts every crossing immediately");
    }
}
