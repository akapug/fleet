
use super::*;

pub(super) const POOL_STATES: [&str; 5] = ["UNKNOWN", "AHEAD", "BEHIND", "ON PACE", "SPENT"];
const ADAPTER_FAMILIES: [&str; 5] = ["anthropic", "codex", "devin", "kimi", "antigravity"];
const HOUR: f64 = 3600.0;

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
    for k in ["target_pct_per_h", "horizon_at", "reserve_pct"] {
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
    {
        return false;
    }
    if py_num(p.get("burn_span_h")).is_none_or(|b| b <= 0.0) {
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
