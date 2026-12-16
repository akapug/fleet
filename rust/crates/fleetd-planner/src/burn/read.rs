//! The common capacity record's pools as `fleet burn` reads them (gen3 fleetd/burnread.py `cached`, `_valid_pool`,
//! `_expired`, `line`, `burn_head`, `family_pool`; fleetd/poolfold.py `text`): each row validated against its own
//! record, a row past its own transition UNKNOWN alone, a malformed row its own UNKNOWN, and THE POOL LINE.

use super::*;

pub(super) fn family_word(family: &str) -> &str {
    match family {
        "anthropic" => "claude",
        "codex" => "codex",
        "devin" => "devin",
        other => other,
    }
}

pub(super) fn unknown_pool(family: &str, why: &str, now: f64) -> Py {
    let name = format!("{} pool", family_word(family));
    py_dict(vec![
        ("family", s(family)),
        ("name", s(&name)),
        ("scope", s("shared")),
        ("pool_id", s(&name)),
        ("accounts", py_int(0)),
        ("ts", Py::Float(now)),
        ("state", s("UNKNOWN")),
        ("why", s(why)),
        ("even_pct_per_h", Py::Null),
        ("actual_pct_per_h", Py::Null),
        ("unread", Py::Array(Vec::new())),
        ("usability_unread", Py::Array(Vec::new())),
        ("keys", Py::Array(Vec::new())),
        ("families", Py::Array(Vec::new())),
        ("draw", Py::Array(Vec::new())),
        ("draw_first", Py::Null),
        ("authority_until", Py::Null),
        ("evidence_until", Py::Null),
        ("banked", Py::Array(Vec::new())),
        ("measured_keys", Py::Array(Vec::new())),
        ("order", Py::Array(Vec::new())),
        ("credits_unread", Py::Array(Vec::new())),
    ])
}

pub(super) const MALFORMED_WHY: &str = "this pool's record in the common cache is malformed; the other pools read";
pub(super) const EXPIRED_WHY: &str = "common cache pool evidence/authority interval expired";
pub(super) const SPLIT_AUTHORITY_WHY: &str = "no single shared family spend authority; member accounts belong to multiple common pools";
pub(super) const TRANSITION_KEYS: [&str; 4] = ["authority_until", "next_reset_at", "horizon_at", "evidence_until"];
pub(super) const POOL_STATES: [&str; 5] = ["UNKNOWN", "AHEAD", "BEHIND", "ON PACE", "SPENT"];

pub(super) fn py_eq(a: &Py, b: &Py) -> bool {
    match (a, b) {
        (Py::Null, Py::Null) => true,
        (Py::Bool(x), Py::Bool(y)) => x == y,
        (Py::Int(_), Py::Int(_))
        | (Py::Float(_), Py::Float(_))
        | (Py::Int(_), Py::Float(_))
        | (Py::Float(_), Py::Int(_)) => py_num(Some(a)) == py_num(Some(b)),
        (Py::Str(x), Py::Str(y)) => x == y,
        (Py::Array(x), Py::Array(y)) => x.len() == y.len() && x.iter().zip(y.iter()).all(|(l, r)| py_eq(l, r)),
        (Py::Object(x), Py::Object(y)) => {
            if x.len() != y.len() {
                return false;
            }
            x.iter().all(|(k, v)| {
                y.iter()
                    .find(|(yk, _)| yk == k)
                    .is_some_and(|(_, yv)| py_eq(v, yv))
            })
        }
        _ => false,
    }
}

pub(super) fn label_seconds(label: &str) -> Option<i64> {
    let text = label.trim();
    if text == "free-limit" {
        return Some(3600);
    }
    if text.len() < 2 || !text.is_ascii() {
        return None;
    }
    let (num_s, unit_s) = text.split_at(text.len() - 1);
    if !num_s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let mult: i64 = match unit_s {
        "h" => 3600,
        "d" => 86400,
        "m" => 60,
        "w" => 604800,
        _ => return None,
    };
    num_s.parse::<i64>().ok().and_then(|n| n.checked_mul(mult))
}

pub(super) fn label_hours(label: Option<&str>) -> Option<f64> {
    let secs = label_seconds(label?)?;
    if secs > 0 { Some((secs as f64) / HOUR) } else { None }
}


pub(super) fn py_is_strict_int(v: Option<&Py>) -> Option<i64> {
    match v {
        Some(Py::Int(n)) => n.parse::<i64>().ok(),
        _ => None,
    }
}

pub(super) fn valid_bank(b: &Py) -> bool {
    let Some(proof @ Py::Object(_)) = b.get("provenance") else {
        return false;
    };
    if py_str(proof.get("basis")).as_deref() != Some("native-reset-since") {
        return false;
    }
    ["bound_at", "observed_at", "closed_reset_at", "closed_used_pct", "assumed_used_pct"]
        .iter()
        .all(|k| py_num(proof.get(k)).is_some())
}

/// Port of `burnread.py _valid_pool(p, ts, states)`.
pub(super) fn valid_pool(p: &Py, ts: f64, states: &[&str]) -> bool {
    let Py::Object(_) = p else { return false };
    let Some(state) = py_str(p.get("state")) else { return false };
    if !states.contains(&state.as_str()) {
        return false;
    }
    if py_num(p.get("ts")) != Some(ts) {
        return false;
    }
    let Some(family) = py_str(p.get("family")) else { return false };
    if !ADAPTER_FAMILIES.contains(&family.as_str()) {
        return false;
    }
    let Some(scope) = py_str(p.get("scope")) else { return false };
    if scope != "shared" && scope != "detail" {
        return false;
    }
    if py_str(p.get("name")).is_none() || py_str(p.get("pool_id")).filter(|v| !v.is_empty()).is_none() {
        return false;
    }
    let Some(accounts) = py_is_strict_int(p.get("accounts")) else { return false };
    if accounts < 0 || p.get("even_pct_per_h").is_none() || p.get("actual_pct_per_h").is_none() {
        return false;
    }
    let numeric = [
        "even_pct_per_h", "actual_pct_per_h", "ratio", "remaining_pct", "runway_h", "next_reset_at",
        "next_reset_h", "horizon_at", "runout_at", "shortage_at", "expiry_pct_per_h", "expiry_ratio",
        "runout_known_through", "target_pct_per_h", "target_ratio", "authority_until", "evidence_until",
        "reserve_held_pct", "supply_pct", "credit_pct", "drain_at", "drain_need_pct_per_h",
        "drain_dry_at", "leg_ratio",
    ];
    for k in numeric {
        if let Some(v) = p.get(k) {
            if !matches!(v, Py::Null) && py_num(Some(v)).is_none_or(|n| n < 0.0) {
                return false;
            }
        }
    }
    if let Some(wb) = p.get("wall_by_h") {
        if !matches!(wb, Py::Null) && py_num(Some(wb)).is_none() {
            return false;
        }
    }
    if let Some(resets) = p.get("limit_resets") {
        if !matches!(resets, Py::Null) {
            let Py::Object(_) = resets else { return false };
            let Some(cnt) = py_is_strict_int(resets.get("count")) else { return false };
            if cnt < 0 {
                return false;
            }
            if let Some(basis) = resets.get("basis") {
                if !matches!(basis, Py::Null)
                    && !matches!(py_str(Some(basis)).as_deref(), Some("provider" | "owner" | "mixed"))
                {
                    return false;
                }
            }
            if let Some(fc) = resets.get("fable_count") {
                if py_is_strict_int(Some(fc)).is_none_or(|n| n < 0) {
                    return false;
                }
            }
        }
    }
    let Some(Py::Array(unread)) = p.get("unread") else { return false };
    for u in unread {
        if !matches!(u, Py::Object(_)) || py_str(u.get("label")).is_none() || py_str(u.get("why")).is_none() {
            return false;
        }
    }
    for k in ["keys", "families", "members", "plans", "usability_unread", "order", "credits_unread", "credits_balance_unread"] {
        if let Some(v) = p.get(k) {
            let Py::Array(list) = v else { return false };
            if list.iter().any(|item| py_str(Some(item)).is_none()) {
                return false;
            }
        }
    }
    let keys_vec: Vec<String> = match p.get("keys") {
        Some(Py::Array(list)) => list.iter().filter_map(|v| py_str(Some(v))).collect(),
        _ => Vec::new(),
    };
    let pool_id = py_str(p.get("pool_id")).unwrap_or_default();
    if scope == "detail" {
        let homed = matches!(p.get("homed"), Some(Py::Bool(true)));
        if homed {
            if keys_vec.is_empty() {
                return false;
            }
        } else if keys_vec != vec![pool_id] {
            return false;
        }
    }
    let Some(Py::Array(measured_py)) = p.get("measured_keys") else { return false };
    let mut measured: Vec<String> = Vec::with_capacity(measured_py.len());
    for item in measured_py {
        let Some(ms) = py_str(Some(item)) else { return false };
        measured.push(ms);
    }
    let measured_set: BTreeSet<&String> = measured.iter().collect();
    let keys_set: BTreeSet<&String> = keys_vec.iter().collect();
    if measured_set.len() != measured.len() || !measured_set.is_subset(&keys_set) {
        return false;
    }
    let Some(Py::Array(banks)) = p.get("banked") else { return false };
    if !banks.is_empty() && !matches!(p.get("member_policy"), Some(Py::Object(_))) {
        return false;
    }
    let mut bank_keys: Vec<String> = Vec::new();
    for b in banks {
        if !matches!(b, Py::Object(_))
            || py_str(b.get("key")).is_none()
            || py_str(b.get("label")).is_none()
            || py_num(b.get("room_pct")) != Some(100.0)
            || py_num(b.get("weighted_pct")).is_none_or(|w| w <= 0.0)
            || family != "anthropic"
            || !valid_bank(b)
        {
            return false;
        }
        if let Some(bk) = py_str(b.get("key")) {
            bank_keys.push(bk);
        }
    }
    let bank_set: BTreeSet<&String> = bank_keys.iter().collect();
    if bank_set.len() != bank_keys.len()
        || !bank_set.is_disjoint(&measured_set)
        || !bank_set.is_subset(&keys_set)
        || (!banks.is_empty() && !py_str(p.get("rate_basis")).unwrap_or_default().contains("banked-reset accounts excluded from burn"))
    {
        return false;
    }
    let Some(Py::Array(draw)) = p.get("draw") else { return false };
    for d in draw {
        if !matches!(d, Py::Object(_))
            || py_str(d.get("label")).is_none()
            || ["remaining_pct", "reset_at", "hours_to_reset", "use_pct_per_h", "weighted"]
                .iter()
                .any(|k| py_num(d.get(k)).is_none())
        {
            return false;
        }
    }
    if state == "UNKNOWN" {
        return py_str(p.get("why")).is_some_and(|w| !w.is_empty());
    }
    if measured.is_empty()
        || ["even_pct_per_h", "actual_pct_per_h", "ratio", "evidence_until"]
            .iter()
            .any(|k| py_num(p.get(k)).is_none())
    {
        return false;
    }
    if py_num(p.get("expiry_pct_per_h")).is_none() {
        return false;
    }
    let Some(Py::Array(constraints)) = p.get("constraints") else { return false };
    let mut forecasts: Vec<(Option<f64>, Option<f64>)> = vec![(
        py_num(p.get("runout_at")),
        py_num(p.get("runout_known_through")),
    )];
    let mut constraint_resets: Vec<f64> = Vec::new();
    for c in constraints {
        if !matches!(c, Py::Object(_)) || label_hours(py_str(c.get("kind")).as_deref()).is_none() {
            return false;
        }
        let Some(Py::Array(unk)) = c.get("unknown") else { return false };
        if unk.iter().any(|u| py_str(Some(u)).is_none()) {
            return false;
        }
        if let Some(nr) = c.get("next_reset_at") {
            if !matches!(nr, Py::Null) {
                let Some(nrv) = py_num(Some(nr)) else { return false };
                if nrv <= ts {
                    return false;
                }
                constraint_resets.push(nrv);
            }
        }
        if !unk.is_empty() {
            if state != "AHEAD"
                || !matches!(c.get("actual_pct_per_h"), None | Some(Py::Null))
                || !matches!(c.get("runout_at"), None | Some(Py::Null))
            {
                return false;
            }
        } else if !matches!(
            py_str(c.get("capacity_basis")).as_deref(),
            Some("single-member scalar cancels" | "equal named-baseline members")
        ) || py_num(c.get("actual_pct_per_h")).is_none_or(|v| v < 0.0)
        {
            return false;
        }
        forecasts.push((py_num(c.get("runout_at")), py_num(c.get("known_through"))));
    }
    let mut gaps: Vec<f64> = Vec::new();
    for (runout, kt) in &forecasts {
        let Some(ktv) = kt else { return false };
        if *ktv <= ts {
            return false;
        }
        if let Some(rv) = runout {
            if *rv < ts || *rv >= *ktv {
                return false;
            }
            gaps.push(*rv);
        }
    }
    let min_gap = gaps.iter().copied().reduce(f64::min);
    let shortage_at = py_num(p.get("shortage_at"));
    if shortage_at != min_gap {
        return false;
    }
    if (!gaps.is_empty() && state != "AHEAD" && state != "SPENT") || (state == "AHEAD" && gaps.is_empty()) {
        return false;
    }
    if !gaps.is_empty() {
        let primary = py_num(p.get("runout_at")) == shortage_at;
        let skind = py_str(p.get("shortage_kind"));
        if primary {
            if label_hours(skind.as_deref()) != py_num(p.get("window_h")) {
                return false;
            }
        } else if !constraints.iter().any(|c| py_str(c.get("kind")) == skind && py_num(c.get("runout_at")) == shortage_at) {
            return false;
        }
    } else if !matches!(p.get("shortage_kind"), None | Some(Py::Null)) {
        return false;
    }
    let evidence_until = py_num(p.get("evidence_until")).unwrap_or(0.0);
    if let Some(min_r) = constraint_resets.into_iter().reduce(f64::min) {
        if evidence_until > min_r {
            return false;
        }
    }
    if py_num(p.get("even_pct_per_h")).is_none_or(|v| v <= 0.0)
        || py_num(p.get("authority_until")).is_some_and(|v| v <= ts)
        || evidence_until <= ts
    {
        return false;
    }
    if let Some(wall) = p.get("wall") {
        if !matches!(wall, Py::Null) && !matches!(py_str(Some(wall)).as_deref(), Some("WALL" | "OK")) {
            return false;
        }
    }
    let Some(Py::Object(credits)) = p.get("credits") else { return false };
    if credits.iter().any(|(_, v)| py_num(Some(v)).is_none_or(|n| n < 0.0)) {
        return false;
    }
    for k in ["normalised", "wall", "next_reset_h", "next_reset_label", "runway_h", "wall_by_h", "draw_first"] {
        if p.get(k).is_none() {
            return false;
        }
    }
    for k in ["unread", "usability_unread", "stranded"] {
        if !matches!(p.get(k), Some(Py::Array(_))) {
            return false;
        }
    }
    if let Some(Py::Array(stranded)) = p.get("stranded") {
        for r in stranded {
            if !matches!(r, Py::Object(_))
                || py_str(r.get("label")).is_none()
                || py_str(r.get("why")).is_none()
                || py_num(r.get("room_pct")).is_none_or(|rp| !(0.0..=100.0).contains(&rp))
            {
                return false;
            }
        }
    }
    for k in ["draw_first", "next_reset_label", "horizon_from", "runway_basis", "rate_basis", "reserve_on", "drain_to"] {
        if let Some(v) = p.get(k) {
            if !matches!(v, Py::Null) && py_str(Some(v)).is_none() {
                return false;
            }
        }
    }
    for k in ["target_pct_per_h", "horizon_at", "reserve_pct", "burn_span_h"] {
        if py_num(p.get(k)).is_none() {
            return false;
        }
    }
    let target = py_num(p.get("target_pct_per_h")).unwrap_or(0.0);
    if (target > 0.0 && py_num(p.get("target_ratio")).is_none())
        || (target == 0.0 && !matches!(p.get("target_ratio"), None | Some(Py::Null)))
    {
        return false;
    }
    if py_num(p.get("horizon_at")).is_none_or(|h| h <= ts)
        || py_num(p.get("reserve_pct")).is_none_or(|r| !(0.0..=100.0).contains(&r))
        || py_num(p.get("burn_span_h")).is_none_or(|b| b <= 0.0)
    {
        return false;
    }
    if !matches!(p.get("normalised"), Some(Py::Bool(_))) {
        return false;
    }
    let unread_empty = unread.is_empty();
    let usab_empty = matches!(p.get("usability_unread"), Some(Py::Array(l)) if l.is_empty());
    let deciding_ok = matches!(
        py_str(p.get("deciding_axis")).as_deref(),
        Some("even-pace" | "horizon-reserve" | "owner-target" | "drain-leg")
    );
    unread_empty && usab_empty && deciding_ok
}

pub(super) fn row_label(p: &Py) -> String {
    let Py::Object(_) = p else {
        return "a pool row that is no object".to_string();
    };
    let fam = py_str(p.get("family")).unwrap_or_else(|| "?".to_string());
    let scope = py_str(p.get("scope"))
        .filter(|s| s == "shared" || s == "detail")
        .unwrap_or_else(|| "?".to_string());
    let pid = py_str(p.get("pool_id")).unwrap_or_else(|| "?".to_string());
    format!("{fam} {scope} pool {}", py_repr(&pid))
}

pub(super) fn malformed_pool(p: &Py, ts: f64, states: &[&str]) -> Option<Py> {
    let Py::Object(_) = p else { return None };
    let family = py_str(p.get("family"))?;
    if !ADAPTER_FAMILIES.contains(&family.as_str()) {
        return None;
    }
    let scope = py_str(p.get("scope"))?;
    if scope != "shared" && scope != "detail" {
        return None;
    }
    let pool_id = py_str(p.get("pool_id")).filter(|v| !v.is_empty())?;
    let strings_of = |k: &str| -> Vec<Py> {
        match p.get(k) {
            Some(Py::Array(list)) => list.iter().filter(|v| py_str(Some(v)).is_some()).cloned().collect(),
            _ => Vec::new(),
        }
    };
    let mut out = unknown_pool(&family, MALFORMED_WHY, ts);
    let homed = matches!(p.get("homed"), Some(Py::Bool(true))) && scope == "detail";
    let accounts = py_is_strict_int(p.get("accounts")).filter(|&c| c >= 0).unwrap_or(0);
    let name = py_str(p.get("name")).unwrap_or_else(|| pool_id.clone());
    let keys_list = if scope == "detail" && !homed {
        vec![s(&pool_id)]
    } else {
        let ks = strings_of("keys");
        if ks.is_empty() && homed { vec![s(&pool_id)] } else { ks }
    };
    if let Py::Object(ref mut pairs) = out {
        set_field(pairs, "name", s(&name));
        set_field(pairs, "scope", s(&scope));
        set_field(pairs, "pool_id", s(&pool_id));
        set_field(pairs, "accounts", py_int(accounts));
        set_field(pairs, "keys", Py::Array(keys_list));
        set_field(pairs, "families", Py::Array(strings_of("families")));
        set_field(pairs, "members", Py::Array(strings_of("members")));
        if homed {
            set_field(pairs, "homed", Py::Bool(true));
            set_field(pairs, "project", py_str(p.get("project")).map(|v| s(&v)).unwrap_or(Py::Null));
        }
    }
    if valid_pool(&out, ts, states) { Some(out) } else { None }
}

pub(super) fn aged_reading(used_pct: Option<f64>, reset_at: Option<f64>, observed_at: Option<f64>, now: f64) -> Py {
    let Some(at) = observed_at.filter(|&a| a <= now) else {
        return Py::Null;
    };
    let age = (now - at).max(0.0);
    if let Some(r) = reset_at.filter(|&r| r <= now) {
        return py_dict(vec![
            ("state", s("refilled")),
            ("used_floor_pct", Py::Null),
            ("reset_at", Py::Float(r)),
            ("observed_at", Py::Float(at)),
            ("age_s", Py::Float(age)),
        ]);
    }
    let Some(u) = used_pct else {
        return Py::Null;
    };
    py_dict(vec![
        ("state", s("aged")),
        ("used_floor_pct", Py::Float(u)),
        ("reset_at", reset_at.map(Py::Float).unwrap_or(Py::Null)),
        ("observed_at", Py::Float(at)),
        ("age_s", Py::Float(age)),
    ])
}

/// Port of `burnread.py _expired(p, now, grace_s)`.
pub(super) fn expired_pool(p: &Py, now: f64, grace_s: f64) -> Py {
    let mut ends: Vec<(f64, &str, f64)> = Vec::new();
    for k in TRANSITION_KEYS {
        if let Some(t) = py_num(p.get(k)) {
            let eff = t + if k == "evidence_until" { grace_s } else { 0.0 };
            ends.push((eff, k, t));
        }
    }
    ends.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(b.1)));
    let Some(&(min_eff, exp_key, exp_at)) = ends.first() else {
        return p.clone();
    };
    if now < min_eff {
        return p.clone();
    }
    let family = py_str(p.get("family")).unwrap_or_default();
    let mut out = unknown_pool(&family, EXPIRED_WHY, now);
    let aged_details: Vec<Py> = match p.get("account_details") {
        Some(Py::Array(list)) => list
            .iter()
            .map(|a| {
                let mut pairs = match a {
                    Py::Object(ap) => ap.clone(),
                    _ => Vec::new(),
                };
                let existing_aged = a.get("aged").filter(|v| !matches!(v, Py::Null)).cloned();
                let aged = existing_aged.unwrap_or_else(|| {
                    aged_reading(
                        py_num(a.get("weekly_used_pct")),
                        py_num(a.get("reset_at")),
                        py_num(a.get("observed_at")),
                        now,
                    )
                });
                set_field(&mut pairs, "weekly_used_pct", Py::Null);
                set_field(&mut pairs, "burn_pct_h", Py::Null);
                set_field(&mut pairs, "takeable", Py::Null);
                set_field(&mut pairs, "switch_eligible", Py::Null);
                set_field(&mut pairs, "aged", aged);
                set_field(&mut pairs, "switch_why", s("quota-only: routing candidate evidence expired"));
                set_field(&mut pairs, "why", s("pool evidence expired; refresh usage in the pane host on the live account home"));
                Py::Object(pairs)
            })
            .collect(),
        _ => Vec::new(),
    };
    if let Py::Object(ref mut pairs) = out {
        for copy_k in ["name", "scope", "pool_id", "accounts", "keys", "families", "members"] {
            if let Some(v) = p.get(copy_k) {
                set_field(pairs, copy_k, v.clone());
            }
        }
        set_field(pairs, "failover_order", Py::Array(Vec::new()));
        set_field(pairs, "failover_basis", Py::Null);
        set_field(pairs, "account_details", Py::Array(aged_details));
        set_field(
            pairs,
            "expired",
            py_dict(vec![
                ("key", s(exp_key)),
                ("at", Py::Float(exp_at)),
                ("published_at", p.get("ts").cloned().unwrap_or(Py::Null)),
            ]),
        );
        for opt_k in ["homed", "project", "own_meter", "quota_group", "source"] {
            if let Some(v) = p.get(opt_k) {
                set_field(pairs, opt_k, v.clone());
            }
        }
        if let Some(fold @ Py::Object(_)) = p.get("fold") {
            set_field(pairs, "fold", fold.clone());
        }
    }
    out
}

pub(super) fn assumed_note(p: &Py) -> String {
    let Some(Py::Array(assumed)) = p.get("assumed") else {
        return String::new();
    };
    let mut parts: Vec<String> = Vec::new();
    for (kind, tmpl_sg, tmpl_pl) in [
        ("aged", "account at the owner's reading", "accounts at the owner's reading"),
        ("walled", "walled account assumed at 100% until its reset", "walled accounts assumed at 100% until its reset"),
        ("zero", "account assumed at zero supply", "accounts assumed at zero supply"),
    ] {
        let ages: Vec<String> = assumed
            .iter()
            .filter(|a| py_str(a.get("kind")).as_deref() == Some(kind))
            .filter_map(|a| py_num(a.get("age_s")).map(|s| span_hours(s / HOUR)))
            .collect();
        if !ages.is_empty() {
            let words = if ages.len() == 1 { tmpl_sg } else { tmpl_pl };
            parts.push(format!("{} {words} (read {} ago)", ages.len(), ages.join(", ")));
        }
    }
    if parts.is_empty() {
        String::new()
    } else {
        format!("; incl. {}", parts.join(" and "))
    }
}

pub(super) fn poolfold_historical_text(fig: &Py, now: f64) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(room @ Py::Object(_)) = fig.get("room") {
        if let Some(left) = py_num(room.get("pct")) {
            let of_part = py_num(room.get("of_pct"))
                .map(|o| format!(" of {}%", fmt_g(o.round())))
                .unwrap_or_default();
            parts.push(format!("recorded {}% left{of_part}", fmt_g(left.round())));
        }
    }
    if let Some(at) = py_num(fig.get("at")) {
        parts.push(format!("folded {} ago", age_dh(now - at)));
    }
    if let Some(Py::Array(accts)) = fig.get("accounts") {
        for row in accts {
            let Some(read_at) = py_num(row.get("read_at")) else { continue };
            let mut detail = vec![format!("read {} ago", age_dh(now - read_at))];
            if let Some(used) = py_num(row.get("used_pct")) {
                detail.push(format!("recorded {}% used", fmt_g(used)));
            }
            if let Some(reset) = py_num(row.get("reset_at")) {
                detail.push(format!("recorded reset {}", fmt_utc_day(Some(reset))));
            }
            let label = py_str(row.get("label")).filter(|v| !v.is_empty()).unwrap_or_else(|| "account".to_string());
            parts.push(format!("{label} ({})", detail.join(", ")));
        }
    }
    parts.join("; ")
}

pub(super) fn poolfold_text(fig: &Py, now: f64) -> String {
    if !matches!(fig, Py::Object(_)) {
        return "pool fold UNKNOWN (no fold published)".to_string();
    }
    let mut parts: Vec<String> = Vec::new();
    let accts_text: String = match fig.get("accounts") {
        Some(Py::Array(list)) => list
            .iter()
            .filter_map(|a| {
                let lbl = py_str(a.get("label"))?;
                let used = py_num(a.get("used_pct"));
                let used_s = used.map(|u| format!("{}%", fmt_g(u))).unwrap_or_else(|| "UNKNOWN".to_string());
                Some(format!("{lbl} {used_s}"))
            })
            .collect::<Vec<_>>()
            .join(", "),
        _ => String::new(),
    };
    if let Some(room @ Py::Object(_)) = fig.get("room") {
        if let Some(pct) = py_num(room.get("pct")) {
            let of_pct = py_num(room.get("of_pct")).unwrap_or(0.0);
            let upper = match room.get("upper") {
                Some(Py::Array(u)) if !u.is_empty() => Some(u),
                _ => None,
            };
            let credit = py_num(room.get("credit_pct"))
                .filter(|&c| c != 0.0)
                .map(|c| format!(" + {}% credit", fmt_g(c.round())))
                .unwrap_or_default();
            parts.push(format!(
                "{}{}% usable of {}%{credit}: {accts_text}",
                if upper.is_some() { "≤" } else { "" },
                fmt_g(pct.round()),
                fmt_g(of_pct.round()),
            ));
            if let Some(u_list) = upper {
                let names: Vec<String> = u_list.iter().filter_map(|v| py_str(Some(v))).collect();
                parts.push(format!("room an upper bound: {} aged or drawn since", names.join(", ")));
            }
            if let Some(Py::Array(unsized_list)) = room.get("unsized") {
                if !unsized_list.is_empty() {
                    let names: Vec<String> = unsized_list.iter().filter_map(|v| py_str(Some(v))).collect();
                    parts.push(format!("sizes unproven: {} counted as one account each", names.join(", ")));
                }
            }
        } else {
            parts.push(format!("room UNKNOWN: {accts_text}"));
        }
        if let Some(Py::Array(beside)) = room.get("beside") {
            if !beside.is_empty() {
                let items: Vec<String> = beside
                    .iter()
                    .filter_map(|b| {
                        let lbl = py_str(b.get("label"))?;
                        let u = py_num(b.get("used_pct"))
                            .map(|v| format!("{}% used", fmt_g(v)))
                            .unwrap_or_else(|| "UNKNOWN".to_string());
                        Some(format!("{lbl} {u}"))
                    })
                    .collect();
                parts.push(format!("beside the sum, size UNKNOWN: {}", items.join(", ")));
            }
        }
    }
    if let Some(Py::Array(pace)) = fig.get("pace") {
        if !pace.is_empty() {
            let items: Vec<String> = pace
                .iter()
                .filter_map(|p| {
                    let win = py_str(p.get("window"))?;
                    match py_num(p.get("pct_per_h")) {
                        Some(r) => Some(format!("{win} {r:.2}%/h")),
                        None => Some(format!("{win} UNKNOWN")),
                    }
                })
                .collect();
            parts.push(format!("pace {}", items.join(", ")));
        } else {
            parts.push("pace UNKNOWN (no window set)".to_string());
        }
    }
    if let Some(nxt @ Py::Object(_)) = fig.get("next_reset") {
        if let Some(at) = py_num(nxt.get("at")) {
            // gen3 poolfold.py:632-634: each account the reset refills, by label and the share it refills (the fold writes
            // `refills`, never a `label` of its own: reading one printed "? refill" on every pool, 12-10).
            let refills: Vec<String> = match nxt.get("refills") {
                Some(Py::Array(rows)) => rows.iter().map(|x| format!("{} {}{}%",
                    py_str(x.get("label")).unwrap_or_else(|| "None".to_string()),
                    if matches!(x.get("floor"), Some(Py::Bool(true))) { "≥" } else { "" },
                    py_num(x.get("used_pct")).map_or_else(|| "None".to_string(), fmt_g))).collect(),
                _ => Vec::new(),
            };
            parts.push(format!(
                "next pool reset in {} ({}: {} refill)",
                age_dh(at - now),
                fmt_utc_day(Some(at)),
                refills.join(", "),
            ));
        }
    } else {
        parts.push("next pool reset UNKNOWN (no account at least the refill floor used resets ahead)".to_string());
    }
    parts.join("; ")
}

/// Full port of `burnread.py line(p, now)`.
pub(super) fn pool_line(p: &Py, now: f64) -> String {
    let name = py_str(p.get("name")).unwrap_or_else(|| "?".to_string());
    let accounts = py_num(p.get("accounts")).unwrap_or(0.0) as i64;
    let head = format!("{name} ({accounts})");
    if let Some(fold @ Py::Object(_)) = p.get("fold") {
        if !matches!(p.get("expired"), None | Some(Py::Null) | Some(Py::Bool(false))) {
            let why = py_str(p.get("why")).filter(|w| !w.is_empty()).unwrap_or_else(|| EXPIRED_WHY.to_string());
            return format!(
                "{head}: aged, not admissible headroom ({why}); historical, not current: {}",
                poolfold_historical_text(fold, now)
            );
        }
        return format!("{head}: {}", poolfold_text(fold, now));
    }
    let mut banked = String::new();
    if let Some(Py::Array(blist)) = p.get("banked") {
        if !blist.is_empty() {
            let total: f64 = blist.iter().filter_map(|b| py_num(b.get("weighted_pct"))).sum();
            banked = format!("; banked reset supply {total:.0}% (weighted; assumed fresh; not measured burn)");
        }
    }
    if let Some(resets @ Py::Object(_)) = p.get("limit_resets") {
        if let Some(cnt) = py_is_strict_int(resets.get("count")).filter(|&c| c > 0) {
            let basis = py_str(resets.get("basis")).unwrap_or_else(|| "None".to_string());
            banked.push_str(&format!("; {cnt} weekly resets in reserve ({basis}), the owner's to use"));
        }
        if let Some(fcnt) = py_is_strict_int(resets.get("fable_count")).filter(|&c| c > 0) {
            banked.push_str(&format!(
                "; {fcnt} Fable-only resets (contingent; not a full-week refill; the owner's act)"
            ));
        }
    }
    let state = py_str(p.get("state")).unwrap_or_else(|| "UNKNOWN".to_string());
    if state == "UNKNOWN" || py_num(p.get("even_pct_per_h")).is_none() {
        let why = py_str(p.get("why")).filter(|w| !w.is_empty()).unwrap_or_else(|| "not measured".to_string());
        let mut details = Vec::new();
        if let Some(Py::Array(unread)) = p.get("unread") {
            for u in unread {
                if let (Some(l), Some(w)) = (py_str(u.get("label")), py_str(u.get("why"))) {
                    details.push(format!("{l}: {w}"));
                }
            }
        }
        if let Some(Py::Array(stranded)) = p.get("stranded") {
            for st in stranded {
                if let (Some(rp), Some(l), Some(w)) = (
                    py_num(st.get("room_pct")),
                    py_str(st.get("label")),
                    py_str(st.get("why")),
                ) {
                    details.push(format!("room stranded: {rp:.0}% on {l} ({w})"));
                }
            }
        }
        let suffix = if details.is_empty() { String::new() } else { format!("; {}", details.join("; ")) };
        return format!("{head}: UNKNOWN — {why}{suffix}{}{banked}", assumed_note(p));
    }
    let even = py_num(p.get("even_pct_per_h")).unwrap_or(0.0);
    let actual = py_num(p.get("actual_pct_per_h"));
    let (burn, verdict) = match actual {
        None => {
            let unread_s = match p.get("unread") {
                Some(Py::Array(u)) => u
                    .iter()
                    .filter_map(|r| Some(format!("{}: {}", py_str(r.get("label"))?, py_str(r.get("why"))?)))
                    .collect::<Vec<_>>()
                    .join("; "),
                _ => String::new(),
            };
            (format!("burning UNKNOWN (unread: {unread_s})"), "UNKNOWN".to_string())
        }
        Some(a) if state == "SPENT" => (format!("burning {a:.2}%/h"), "SPENT (no room left until a reset)".to_string()),
        Some(a) => {
            let ratio = py_num(p.get("ratio")).unwrap_or(0.0);
            let mut v = format!("{state}; {ratio:.2}x even (descriptive)");
            if let Some(ef) = py_num(p.get("expiry_pct_per_h")) {
                v.push_str(&format!("; expiry floor {ef:.2}%/h"));
            }
            (format!("burning {a:.2}%/h"), v)
        }
    };
    let unit = if matches!(p.get("normalised"), Some(Py::Bool(true))) {
        " (in largest-plan units)"
    } else {
        ""
    };
    let mut text = format!("{head}: {burn} vs even {even:.2}%/h{unit} -> {verdict}");
    text.push_str(&assumed_note(p));
    let nxt = match py_num(p.get("next_reset_h")) {
        Some(h) => format!(
            "next reset {} ({})",
            span_hours(h),
            py_str(p.get("next_reset_label")).unwrap_or_else(|| "None".to_string())
        ),
        None => "next reset UNKNOWN".to_string(),
    };
    let wall = py_str(p.get("wall"));
    if state == "SPENT" {
        text.push_str(&format!("; {nxt}"));
    } else if wall.as_deref() == Some("WALL") {
        let dry_label = p
            .get("reset_walk")
            .and_then(|w| py_str(w.get("dry_label")))
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| "the next account".to_string());
        text.push_str(&format!(
            "; whole pool dry in {}, {} before {dry_label}'s reset WALL ({nxt})",
            py_num(p.get("runway_h")).map_or_else(|| "?".to_string(), span_hours),
            py_num(p.get("wall_by_h")).map_or_else(|| "?".to_string(), span_hours),
        ));
        if let Some(Py::Object(credits)) = p.get("credits") {
            if !credits.is_empty() {
                let mut pairs: Vec<(String, f64)> = credits
                    .iter()
                    .filter_map(|(k, v)| py_num(Some(v)).map(|n| (k.clone(), n)))
                    .collect();
                pairs.sort_by(|a, b| a.0.cmp(&b.0));
                let held_s: Vec<String> = pairs.iter().map(|(k, v)| format!("{} {k}", fmt_g(*v))).collect();
                let credit_tail = if let Some(cp) = py_num(p.get("credit_pct")).filter(|&v| v != 0.0) {
                    format!("; +{cp:.0}% supply counted")
                } else if matches!(p.get("credits_unread"), Some(Py::Array(l)) if !l.is_empty()) {
                    "; worth unread".to_string()
                } else {
                    "; not counted".to_string()
                };
                text.push_str(&format!(" (held: {}{credit_tail})", held_s.join(", ")));
            }
        }
    } else if wall.as_deref() == Some("OK") {
        let idle = actual.is_none_or(|a| a == 0.0);
        text.push_str(&format!(
            "; {} through the last reset, {nxt} OK",
            if idle { "unbounded (idle)" } else { "no dry time" }
        ));
    } else {
        text.push_str(&format!("; runway UNKNOWN vs {nxt}"));
    }
    if let (Some(df), Some(Py::Array(draw))) = (py_str(p.get("draw_first")), p.get("draw")) {
        if let Some(first) = draw.iter().find(|d| py_str(d.get("label")).as_deref() == Some(df.as_str())) {
            text.push_str(&format!(
                "; draw first: {df} ({:.0}% left by {}, {:.2}%/h to use it)",
                py_num(first.get("remaining_pct")).unwrap_or(0.0),
                fmt_utc_day(py_num(first.get("reset_at"))),
                py_num(first.get("use_pct_per_h")).unwrap_or(0.0),
            ));
        }
    }
    if let Some(Py::Array(stranded)) = p.get("stranded") {
        for st in stranded {
            if let (Some(rp), Some(l), Some(w)) = (
                py_num(st.get("room_pct")),
                py_str(st.get("label")),
                py_str(st.get("why")),
            ) {
                text.push_str(&format!("; room stranded: {rp:.0}% on {l} ({w})"));
            }
        }
    }
    if let Some(ra) = py_num(p.get("runout_at")) {
        text.push_str(&format!("; refill-aware runout {}", fmt_utc_day(Some(ra))));
    } else if let Some(rkt) = py_num(p.get("runout_known_through")) {
        text.push_str(&format!("; no runout proven through {} (bounded forecast)", fmt_utc_day(Some(rkt))));
    }
    if let Some(Py::Array(order)) = p.get("order") {
        if !order.is_empty() {
            let names: Vec<String> = order.iter().filter_map(|o| py_str(Some(o))).collect();
            let res_part = match py_str(p.get("reserve_on")).filter(|v| !v.is_empty()) {
                Some(ron) => format!(", {:.0}% reserve on {ron}", py_num(p.get("reserve_held_pct")).unwrap_or(0.0)),
                None => String::new(),
            };
            text.push_str(&format!("; drains {}{res_part}", names.join(" -> ")));
        }
    }
    if let (Some(need), Some(dat)) = (
        py_num(p.get("drain_need_pct_per_h")),
        py_num(p.get("drain_at")).filter(|&v| v != 0.0),
    ) {
        let dto = py_str(p.get("drain_to")).filter(|v| !v.is_empty()).unwrap_or_else(|| "?".to_string());
        text.push_str(&format!("; this leg needs {need:.2}%/h to {dto}'s reset {}", fmt_utc_day(Some(dat))));
    }
    if let Some(sa) = py_num(p.get("shortage_at")) {
        let sk = py_str(p.get("shortage_kind")).unwrap_or_else(|| "None".to_string());
        text.push_str(&format!("; deciding shortage: {sk} at {}", fmt_utc_day(Some(sa))));
    }
    if let Some(Py::Array(constraints)) = p.get("constraints") {
        for c in constraints {
            let kind = py_str(c.get("kind")).unwrap_or_default();
            if let Some(Py::Array(unk)) = c.get("unknown") {
                if !unk.is_empty() {
                    let names: Vec<String> = unk.iter().filter_map(|v| py_str(Some(v))).collect();
                    text.push_str(&format!(
                        "; {kind} constraint UNKNOWN (burn, quota or same-kind capacity: {})",
                        names.join(", ")
                    ));
                    continue;
                }
            }
            if let Some(ra) = py_num(c.get("runout_at")) {
                text.push_str(&format!("; {kind} constrained-window runout {}", fmt_utc_day(Some(ra))));
            }
        }
    }
    text.push_str(&banked);
    text
}

pub(super) type PoolReading = (Option<Py>, Option<String>);

/// Full port of `burnread.py cached(r, now)`: admission policy, policy-mismatch rejection,
/// `_valid_pool`/`_malformed`, duplicate-identity check, families census, `_expired` grace.
pub(super) fn pools_doc(state_dir: &Path, cfg: &BurnCfg, now: f64) -> PoolReading {
    let path = state_dir.join(&cfg.snapshot_name);
    let Some(mut doc) = read_state_json(state_dir, &cfg.snapshot_name) else {
        let why = if path.exists() {
            "common cache unreadable/malformed"
        } else {
            "common cache absent"
        };
        return (None, Some(why.to_string()));
    };
    let Py::Object(_) = &doc else {
        return (None, Some("common cache incompatible".to_string()));
    };
    if py_num(doc.get("v")).map(|n| n as i64) != Some(CACHE_VERSION) {
        return (None, Some("common cache incompatible".to_string()));
    }
    let Some(ts) = py_num(doc.get("ts")) else {
        return (None, Some("common cache malformed".to_string()));
    };
    let Some(Py::Array(raw_pools)) = doc.get("pools").cloned() else {
        return (None, Some("common cache malformed".to_string()));
    };
    let Some(Py::Object(raw_families)) = doc.get("families").cloned() else {
        return (None, Some("common cache malformed".to_string()));
    };
    let max_until = ts + cfg.max_age_s as f64;
    let until = match doc.get("fresh_until") {
        None | Some(Py::Null) => max_until,
        other => match py_num(other) {
            Some(u) => max_until.min(u),
            None => return (None, Some("common cache freshness bound malformed".to_string())),
        },
    };
    if now < ts || now > until {
        return (None, Some("common cache future-dated or stale".to_string()));
    }
    if let Some(au) = doc.get("authority_until") {
        if !matches!(au, Py::Null) && py_num(Some(au)).is_none() {
            return (None, Some("common cache authority malformed".to_string()));
        }
    }
    if let Some(vu) = doc.get("valid_until") {
        if !matches!(vu, Py::Null) && py_num(Some(vu)).is_none() {
            return (None, Some("common cache validity malformed".to_string()));
        }
    }
    let expected_policy = cfg.pool_policy();
    match doc.get("policy") {
        Some(pol) if py_eq(pol, &expected_policy) => {}
        _ => return (None, Some("common cache configuration/policy authority changed".to_string())),
    }
    let any_valid = raw_pools.iter().any(|p| valid_pool(p, ts, &POOL_STATES))
        || raw_families.iter().any(|(_, p)| valid_pool(p, ts, &POOL_STATES));
    if (raw_pools.is_empty() && raw_families.is_empty()) || !any_valid {
        return (None, Some("common cache pool record malformed".to_string()));
    }
    let mut bad: BTreeSet<String> = BTreeSet::new();
    let mut pools: Vec<Py> = Vec::new();
    for p in &raw_pools {
        if valid_pool(p, ts, &POOL_STATES) {
            pools.push(p.clone());
        } else {
            bad.insert(row_label(p));
            if let Some(kept) = malformed_pool(p, ts, &POOL_STATES) {
                pools.push(kept);
            }
        }
    }
    let mut families_map: BTreeMap<String, Py> = BTreeMap::new();
    for (fk, fp) in &raw_families {
        let fam = fk.clone();
        if valid_pool(fp, ts, &POOL_STATES) {
            families_map.insert(fam, fp.clone());
        } else {
            bad.insert(format!("the {fam} family record"));
            let main: Vec<&Py> = pools
                .iter()
                .filter(|r| py_str(r.get("family")).as_deref() == Some(fam.as_str()) && py_str(r.get("scope")).as_deref() == Some("shared"))
                .collect();
            let replacement = if main.len() == 1 {
                main[0].clone()
            } else {
                unknown_pool(&fam, MALFORMED_WHY, ts)
            };
            families_map.insert(fam, replacement);
        }
    }
    let mut identities: BTreeSet<(String, String, String)> = BTreeSet::new();
    for p in &pools {
        let ident = (
            py_str(p.get("family")).unwrap_or_default(),
            py_str(p.get("scope")).unwrap_or_default(),
            py_str(p.get("pool_id")).unwrap_or_default(),
        );
        if !identities.insert(ident) {
            return (None, Some("common cache duplicate pool identity".to_string()));
        }
    }
    let expected_fams: BTreeSet<&str> = ADAPTER_FAMILIES.iter().copied().collect();
    let actual_fams: BTreeSet<&str> = families_map.keys().map(String::as_str).collect();
    if actual_fams != expected_fams {
        return (None, Some("common cache family census malformed".to_string()));
    }
    for (fam, fp) in &families_map {
        let main: Vec<&Py> = pools
            .iter()
            .filter(|r| py_str(r.get("family")).as_deref() == Some(fam.as_str()) && py_str(r.get("scope")).as_deref() == Some("shared"))
            .collect();
        if py_str(fp.get("family")).as_deref() != Some(fam.as_str())
            || py_str(fp.get("scope")).as_deref() != Some("shared")
        {
            return (None, Some("common cache family/pool identity differs".to_string()));
        }
        let ok = if main.len() == 1 {
            py_eq(main[0], fp)
        } else {
            let why_s = py_str(fp.get("why")).unwrap_or_default();
            py_eq(fp, &unknown_pool(fam, &why_s, ts))
        };
        if !ok {
            return (None, Some("common cache family/pool identity differs".to_string()));
        }
    }
    let grace = cfg.republish_lag_s;
    let exp_pools: Vec<Py> = pools.iter().map(|p| expired_pool(p, now, grace)).collect();
    let exp_fams: Vec<(String, Py)> = families_map
        .into_iter()
        .map(|(k, v)| (key(&k), expired_pool(&v, now, grace)))
        .collect();
    if let Py::Object(ref mut pairs) = doc {
        set_field(pairs, "malformed", Py::Array(bad.into_iter().map(|b| s(&b)).collect()));
        set_field(pairs, "fresh_until", Py::Float(until));
        set_field(pairs, "pools", Py::Array(exp_pools));
        set_field(pairs, "families", Py::Object(exp_fams));
    }
    (Some(doc), None)
}

pub(super) fn own_pool(doc: Option<&Py>, family: &str) -> Option<Py> {
    let doc = doc?;
    let Py::Array(pools) = doc.get("pools")? else { return None };
    let matches: Vec<&Py> = pools
        .iter()
        .filter(|p| {
            py_str(p.get("scope")).as_deref() == Some("shared")
                && matches!(
                    p.get("families"),
                    Some(Py::Array(fs)) if fs.iter().any(|f| py_str(Some(f)).as_deref() == Some(family))
                )
        })
        .collect();
    if matches.len() == 1 {
        Some(matches[0].clone())
    } else {
        None
    }
}

pub(super) fn burn_head((doc, why): &PoolReading, now: f64) -> Vec<String> {
    if let Some(doc) = doc {
        if let Some(Py::Array(pools)) = doc.get("pools") {
            return pools.iter().map(|p| pool_line(p, now)).collect();
        }
    }
    let msg = why.as_deref().unwrap_or("common cache absent");
    ADAPTER_FAMILIES.iter().map(|f| pool_line(&unknown_pool(f, msg, now), now)).collect()
}

pub(super) fn family_pool((doc, why): &PoolReading, family: &str, now: f64) -> Py {
    if let Some(d) = doc {
        if let Some(rec) = d.get("families").and_then(|f| f.get(family)) {
            return rec.clone();
        }
        if let Some(own) = own_pool(Some(d), family) {
            return own;
        }
    }
    unknown_pool(family, why.as_deref().unwrap_or("family absent from common cache"), now)
}

pub(super) fn family_pools((doc, why): &PoolReading, now: f64) -> Py {
    let fallback_why = why.as_deref().unwrap_or("family absent from common cache");
    let mut fams: BTreeMap<String, Py> = ADAPTER_FAMILIES
        .iter()
        .map(|f| (f.to_string(), unknown_pool(f, fallback_why, now)))
        .collect();
    if let Some(d) = doc {
        if let Some(Py::Object(pairs)) = d.get("families") {
            for (k, v) in pairs {
                fams.insert(k.clone(), v.clone());
            }
        }
        if let Some(Py::Array(pools)) = d.get("pools") {
            let mut extra: BTreeSet<String> = BTreeSet::new();
            for p in pools {
                if py_str(p.get("scope")).as_deref() == Some("shared") {
                    if let Some(Py::Array(fs)) = p.get("families") {
                        for f in fs {
                            if let Some(fs_str) = py_str(Some(f)) {
                                extra.insert(fs_str);
                            }
                        }
                    }
                }
            }
            for fam in extra {
                if let std::collections::btree_map::Entry::Vacant(slot) = fams.entry(fam) {
                    if let Some(own) = own_pool(Some(d), slot.key()) {
                        slot.insert(own);
                    }
                }
            }
        }
    }
    Py::Object(fams.into_iter().map(|(k, v)| (key(&k), v)).collect())
}

// -- horizon --------------------------------------------------------------------------------------

#[cfg(test)]
mod poolfold_age_tests {
    use super::*;

    /// gen3 `poolfold._age` (fleetd/poolfold.py, `%dh%02dm` below 48 hours since a09d9a80ce) words a fold's age and each
    /// account's read age: `1h30m`, never `1.5h`; from 48 hours `2d07h`.
    #[test]
    fn historical_text_words_ages_as_gen3_poolfold() {
        let now = 1_800_000_000.0;
        let fig = Py::obj([
            ("at", Py::Float(now - 5400.0)),
            ("accounts", Py::Array(vec![Py::obj([("read_at", Py::Float(now - 200_000.0))])])),
        ]);
        let text = poolfold_historical_text(&fig, now);
        assert!(text.contains("folded 1h30m ago"), "{text}");
        assert!(text.contains("read 2d07h ago"), "{text}");
    }
}

#[cfg(test)]
mod prod_panic_audit_tests {
    use super::*;

    #[test]
    fn prod_panic_audit_label_seconds_rejects_multibyte_and_overflow() {
        assert_eq!(label_seconds("5é"), None);
        assert_eq!(label_seconds("日本語"), None);
        assert_eq!(label_seconds("99999999999999999w"), None);
    }
}
