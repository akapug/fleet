//! The quota: what the seats spend against their budget, and the accounts that answer for it.
use super::*;

pub(crate) fn f64_field(v: &Value, k: &str) -> Option<f64> { v.get(k).and_then(|x| x.as_f64().or_else(|| x.as_str().and_then(|s| s.parse().ok()))).filter(|x| x.is_finite()) }

/// This machine's own row in a node list: fabd's local executor row, else the row named `local`, else the row named as this machine.
pub(crate) fn this_machine_node(doc: &Value) -> Option<&Value> {
    let rows: Vec<&Value> = doc["nodes"].as_array().into_iter().flatten().collect();
    if let Some(n) = rows.iter().copied().find(|n| sv(n, "executor") == "local").or_else(|| rows.iter().copied().find(|n| sv(n, "host") == "local")) {
        return Some(n);
    }
    let me = crate::listen::machine_short_hostname();
    if me.is_empty() { return None; }
    rows.iter().copied().find(|n| sv(n, "host").to_ascii_lowercase().split('.').next() == Some(me.as_str()))
}

pub(crate) fn mask_identity(email: &str) -> String {
    crate::owner_reads::masked_label(email, |local, domain| !local.is_empty() && !domain.is_empty())
}


fn fnum(v: &Value, k: &str) -> Option<f64> { v.get(k).and_then(Value::as_f64) }

fn pick_primary_gauge(v: &Value) -> Option<&Value> {
    let gauges = v["gauges"].as_array()?;
    gauges.iter().find(|g| sv(g, "kind") == "period" || sv(g, "label") == "7d").or_else(|| gauges.first())
}

fn project_even_pace_pool(p: &Value, now: f64) -> Value {
    let state = match sv(p, "state") { "" => "UNKNOWN", s => s };
    let known = matches!(state, "AHEAD" | "BEHIND" | "ON PACE" | "SPENT");
    let fold_room = p.get("fold").and_then(|f| f.get("room")).filter(|r| r.is_object());
    let fold_unread_n = fold_room.and_then(|r| r.get("unread")).and_then(Value::as_array).map(Vec::len).unwrap_or(0);
    let fold_unread = fold_unread_n > 0;
    let mut left_pct = if let Some(pct) = fold_room.filter(|_| !fold_unread).and_then(|r| fnum(r, "pct")) {
        Some(pct)
    } else if known || (p.get("quota_known").and_then(Value::as_bool) == Some(true) && p.get("takeability_known").and_then(Value::as_bool) == Some(true)) {
        fnum(p, "remaining_pct")
    } else {
        None
    };
    if state == "SPENT" && left_pct.is_none() { left_pct = Some(0.0); }
    let left_floor_pct = if left_pct.is_none() && fold_unread {
        fold_room.and_then(|r| fnum(r, "pct"))
    } else {
        None
    };
    let capacity_pct = fold_room.and_then(|r| fnum(r, "of_pct")).or_else(|| fnum(p, "capacity_pct")).filter(|c| *c > 0.0);
    let act = if state == "SPENT" { Value::String("spent".into()) } else { Value::Null };
    let says = match sv(p, "why") {
        w if !w.is_empty() => w.to_owned(),
        _ if state == "UNKNOWN" => "no reading".into(),
        _ => fnum(p, "actual_pct_per_h").map_or_else(String::new, |r| format!("pace {r:.1}%/h")),
    };
    let member_labels = p.get("member_labels").and_then(Value::as_object);
    fn index_by_label(arr: Option<&Vec<Value>>) -> BTreeMap<&str, Option<&Value>> {
        let mut out: BTreeMap<&str, Option<&Value>> = BTreeMap::new();
        for a in arr.into_iter().flatten() {
            if let Some(lbl) = a.get("label").and_then(Value::as_str) {
                out.entry(lbl).and_modify(|slot| *slot = None).or_insert(Some(a));
            }
        }
        out
    }
    let details = index_by_label(p["account_details"].as_array());
    let rw_accounts = index_by_label(p.pointer("/reset_walk/accounts").and_then(Value::as_array));
    let fold_accounts = index_by_label(p.pointer("/fold/accounts").and_then(Value::as_array));
    let fold_out: BTreeSet<&str> = p.pointer("/fold/room/out")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|o| o.get("label").and_then(Value::as_str))
        .collect();
    let fold_next_at = p.pointer("/fold/next_reset/at").and_then(Value::as_f64);
    let mut fold_next_refills: BTreeMap<&str, Option<f64>> = BTreeMap::new();
    let mut next_refill_left_sum = 0.0f64;
    let mut next_refill_left_ok = false;
    if let Some(refills) = p.pointer("/fold/next_reset/refills").and_then(Value::as_array) {
        if !refills.is_empty() {
            next_refill_left_ok = true;
            for r in refills {
                let lbl = r.get("label").and_then(Value::as_str);
                let used = fnum(r, "used_pct");
                if let Some(l) = lbl {
                    fold_next_refills.insert(l, used);
                }
                if let Some(u) = used {
                    let sz = lbl.and_then(|l| rw_accounts.get(l).copied().flatten())
                        .and_then(|a| fnum(a, "size"))
                        .unwrap_or(1.0);
                    next_refill_left_sum += (100.0 - u).clamp(0.0, 100.0) * sz;
                } else {
                    next_refill_left_ok = false;
                }
            }
        }
    }
    let plans: BTreeSet<&str> = p["plans"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    let single_plan = plans.len() <= 1;
    let mut rows = Vec::new();
    let mut counted = BTreeSet::new();
    for d in p["draw"].as_array().into_iter().flatten() {
        let lbl = match sv(d, "label") { "" => "?", s => s };
        counted.insert(lbl.to_owned());
        let lpct = fnum(d, "remaining_pct");
        let ppct = fnum(d, "pool_pct").or(if single_plan { lpct } else { None });
        let reset_h = fnum(d, "reset_at").map(|at| ((at - now) / 3600.0).max(0.0)).or_else(|| fnum(d, "hours_to_reset"));
        let det = details.get(lbl).copied().flatten();
        let mkey = member_labels.and_then(|m| m.get(lbl)).and_then(Value::as_str).or_else(|| det.and_then(|a| a.get("member_key")).and_then(Value::as_str));
        rows.push(json!({"label": lbl, "member_key": mkey, "left_pct": lpct, "size": fnum(d, "size"), "pool_pct": ppct, "reset_h": reset_h, "reset_at": d["reset_at"], "use_pct_per_h": fnum(d, "use_pct_per_h"), "why": Value::Null}));
    }
    for u in p["undrawn"].as_array().into_iter().flatten() {
        let lbl = match sv(u, "label") { "" => "?", s => s };
        counted.insert(lbl.to_owned());
        let why = match sv(u, "why") { "" => "not drawn", s => s };
        let det = details.get(lbl).copied().flatten();
        let rw = rw_accounts.get(lbl).copied().flatten();
        let fa = fold_accounts.get(lbl).copied().flatten();
        let is_aged = det.is_some_and(|a| a.get("aged").is_some_and(Value::is_object));
        let usable = !is_aged && !fold_out.contains(lbl);
        let reset_at = if usable {
            fnum(u, "reset_at")
                .or_else(|| rw.and_then(|a| fnum(a, "reset_at")))
                .or_else(|| fold_next_at.filter(|_| fold_next_refills.contains_key(lbl)))
                .or_else(|| fa.and_then(|a| fnum(a, "next_reset_at")))
                .or_else(|| {
                    det.and_then(|a| a.get("meters").and_then(Value::as_array)).and_then(|ms| {
                        ms.iter().find(|m| m.get("primary").and_then(Value::as_bool) == Some(true))
                            .and_then(|m| fnum(m, "reset_at"))
                            .or_else(|| ms.iter().find_map(|m| fnum(m, "reset_at")))
                    })
                })
        } else {
            None
        };
        let reset_h = reset_at.filter(|at| *at >= now).map(|at| ((at - now) / 3600.0).max(0.0))
            .or_else(|| usable.then(|| fnum(u, "hours_to_reset").filter(|h| *h >= 0.0)).flatten());
        let size = fnum(u, "size").or_else(|| rw.and_then(|a| fnum(a, "size")));
        let lpct = if usable {
            fnum(u, "left_pct")
                .or_else(|| rw.and_then(|a| fnum(a, "used_pct")).map(|used| (100.0 - used).clamp(0.0, 100.0)))
                .or_else(|| fa.and_then(|a| fnum(a, "left_pct")))
                .or_else(|| fold_next_refills.get(lbl).copied().flatten().map(|used| (100.0 - used).clamp(0.0, 100.0)))
        } else {
            None
        };
        let mkey = member_labels.and_then(|m| m.get(lbl)).and_then(Value::as_str).or_else(|| det.and_then(|a| a.get("member_key")).and_then(Value::as_str));
        let mut obj = Map::from_iter([
            ("label".into(), json!(lbl)), ("member_key".into(), json!(mkey)), ("left_pct".into(), json!(lpct)), ("size".into(), json!(size)),
            ("pool_pct".into(), json!(fnum(u, "pool_pct"))), ("reset_h".into(), json!(reset_h)), ("use_pct_per_h".into(), Value::Null), ("why".into(), json!(why)),
        ]);
        if let Some(a) = det {
            if let Some(aged) = a.get("aged").filter(|v| v.is_object()) { obj.insert("aged".into(), aged.clone()); }
            if let Some(w) = fnum(a, "weekly_used_pct") { obj.insert("weekly_used_pct".into(), json!(w)); }
        }
        rows.push(Value::Object(obj));
    }
    for m in p["members"].as_array().into_iter().flatten().filter_map(Value::as_str) {
        if counted.insert(m.to_owned()) {
            let mkey = member_labels.and_then(|ml| ml.get(m)).and_then(Value::as_str);
            rows.push(json!({"label": m, "member_key": mkey, "left_pct": Value::Null, "size": Value::Null, "pool_pct": Value::Null, "reset_h": Value::Null, "use_pct_per_h": Value::Null, "why": "counted by the pool's head; this publication lists no row for it"}));
        }
    }
    // Which window each number is of, when that window ends and when its account was read (http/picture.rs).
    for row in &mut rows {
        let of = details.get(sv(row, "label")).copied().flatten();
        let meter = of.and_then(|a| a["meters"].as_array()?.iter().find(|m| m["primary"] == true));
        let window = meter.and_then(|m| m["kind"].as_str()).map(str::to_owned).or_else(|| fnum(p, "window_h").map(|h| format!("{}d", h / 24.0)));
        let reading = json!({"window": window, "ends_at": meter.filter(|_| row["left_pct"].is_number()).and_then(|m| fnum(m, "reset_at")), "read_at": of.and_then(|a| fnum(a, "observed_at"))});
        row["reading"] = reading;
    }
    let next_reset_h = fold_next_at.filter(|at| *at >= now).map(|at| ((at - now) / 3600.0).max(0.0))
        .or_else(|| fnum(p, "next_reset_at").filter(|at| *at >= now).map(|at| ((at - now) / 3600.0).max(0.0)))
        .or_else(|| fnum(p, "next_reset_h").filter(|h| *h >= 0.0));
    let next_reset_left_pct = next_refill_left_ok.then_some(next_refill_left_sum);
    json!({"name": sv(p, "name"), "family": sv(p, "family"), "scope": sv(p, "scope"), "quota_group": p["quota_group"], "pool_id": p["pool_id"], "state": state, "act": act, "meter": p["meter"], "left_pct": left_pct, "left_floor_pct": left_floor_pct, "unread_count": fold_unread_n, "capacity_pct": capacity_pct, "actual_pct_per_h": fnum(p, "actual_pct_per_h"), "next_reset_h": next_reset_h, "next_reset_left_pct": next_reset_left_pct, "says": says, "accounts": p.get("accounts").and_then(Value::as_u64), "draw": rows})
}

fn read_quota_pools(store: &BackingStore, now: f64, sources: &mut Vec<SourceReport>) -> (&'static str, Option<String>, Vec<Value>, Option<i64>) {
    let ep_path = store.global_path(".state/even-pace.json");
    match opt_doc(store, &ep_path) {
        Ok(Some((ep_doc, ep_bytes))) => {
            sources.push(SourceReport::ready("even-pace", &ep_path, true, ep_bytes));
            let raw_pools = ep_doc["pools"].as_array().map_or(&[][..], Vec::as_slice);
            let mut pools: Vec<Value> = raw_pools.iter().map(|p| project_even_pace_pool(p, now)).collect();
            pools.sort_by_key(|r| (sv(r, "scope") != "shared", sv(r, "state") == "UNKNOWN"));
            let published_at = fnum(&ep_doc, "ts").or_else(|| raw_pools.iter().find_map(|p| fnum(p, "ts")));
            return ("ok", None, pools, published_at.map(|ts| (now - ts).max(0.0) as i64));
        }
        Err(e) => {
            let why = format!("even-pace.json {e}");
            sources.push(SourceReport::unknown("even-pace", &ep_path, true, why.clone()));
            return ("unread", Some(why), Vec::new(), None);
        }
        Ok(None) => {}
    }
    let (mut pools, mut age_s) = (Vec::new(), None);
    if let Some(upath) = store.user_cache_fleet().map(|d| d.join("usage-reader.json")) {
        match opt_doc(store, &upath) {
            Ok(Some((udoc, ubytes))) => {
                sources.push(SourceReport::ready("usage-reader", &upath, true, ubytes));
                age_s = fnum(&udoc, "tick_at").map(|ts| (now - ts).max(0.0) as i64);
                let (mut draw, mut left_sum, mut left_n) = (Vec::new(), 0.0f64, 0usize);
                for (a, v) in udoc["accounts"].as_object().into_iter().flatten() {
                    let gauge = pick_primary_gauge(v);
                    let left = gauge.and_then(|x| fnum(x, "utilization")).map(|u| ((1.0 - u) * 100.0).clamp(0.0, 100.0));
                    let reset_h = gauge.and_then(|x| fnum(x, "reset")).map(|at| ((at - now) / 3600.0).max(0.0));
                    let err_why = sv(v, "error");
                    if let Some(l) = left { left_sum += l; left_n += 1; }
                    draw.push(json!({"label": mask_identity(a), "left_pct": left, "pool_pct": left, "reset_h": reset_h, "why": if err_why.is_empty() { Value::Null } else { json!(err_why) }}));
                }
                if !draw.is_empty() {
                    let (pool_left, pool_state, pool_act) = if left_n == 0 {
                        (Value::Null, "UNKNOWN", Value::Null)
                    } else {
                        let avg = ((left_sum / left_n as f64) * 10.0).round() / 10.0;
                        if avg <= 0.0 { (json!(0.0), "SPENT", json!("spent")) } else { (json!(avg), "ON PACE", Value::Null) }
                    };
                    pools.push(json!({"name": "accounts", "family": "fleet", "scope": "shared", "state": pool_state, "act": pool_act, "left_pct": pool_left, "accounts": draw.len(), "draw": draw}));
                }
            }
            Err(e) => {
                let why = format!("usage-reader.json {e}");
                sources.push(SourceReport::unknown("usage-reader", &upath, true, why.clone()));
                return ("unread", Some(why), Vec::new(), None);
            }
            Ok(None) => {}
        }
    }
    ("ok", None, pools, age_s)
}

/// crate::plan_value's rows. A forecast that does not read gives none: the pools above already say why.
fn read_plan_value(store: &BackingStore, rows: &[Value], now: f64) -> Value {
    let forecast = opt_doc(store, &store.global_path(".state/even-pace.json")).ok().flatten().map_or(Value::Null, |(doc, _)| doc); // fail-open-allow: said by the pools
    crate::plan_value::value(&forecast, rows, &fleetd_infra::statusline_readings(&store.global_dir()), now)
}

fn read_quota_declared(store: &BackingStore, now: f64) -> Value {
    let path = store.global_path(".state/burn-declarations.json");
    match opt_doc(store, &path) {
        Ok(None) => json!({"state": "ok", "rows": []}),
        Err(e) => json!({"state": "unread", "why": format!("burn-declarations.json {e}")}),
        Ok(Some((doc, _))) => {
            let Some(fams) = doc.get("families").and_then(Value::as_object) else {
                return json!({"state": "unread", "why": "burn-declarations.json holds no families map"});
            };
            let mut rows: Vec<(bool, String, Value)> = fams.iter().filter_map(|(family, rec)| {
                if !rec.is_object() { return None; }
                let until = fnum(rec, "until");
                let live = until.is_some_and(|u| u > now);
                let colour = match sv(rec, "colour") { "" => "?", c => c };
                let row = json!({"family": family, "colour": colour, "why": sv(rec, "why"), "until": until, "declared_at": rec.get("declared_at").cloned().unwrap_or(Value::Null), "live": live, "by_door": rec.get("lighten").and_then(Value::as_bool).unwrap_or(false)});
                Some((!live, family.clone(), row))
            }).collect();
            rows.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
            json!({"state": "ok", "rows": rows.into_iter().map(|(_, _, r)| r).collect::<Vec<_>>()})
        }
    }
}

pub(crate) fn read_quota_precompute(store: &BackingStore) -> Value {
    let path = store.global_path(".state/precompute.json");
    match opt_doc(store, &path) {
        Ok(None) => json!({"state": "unread", "why": "precompute.json absent: fleetd's precompute refresher has written no state yet"}),
        Err(e) => json!({"state": "unread", "why": format!("precompute.json {e}")}),
        Ok(Some((doc, _))) => {
            if !doc.is_object() { return json!({"state": "unread", "why": "precompute.json holds no state object"}); }
            let accounts = doc.get("accounts").and_then(Value::as_object);
            let launches = doc.get("launches").and_then(Value::as_object);
            let mut homes = BTreeSet::new();
            if let Some(m) = accounts { homes.extend(m.keys().cloned()); }
            if let Some(m) = launches { homes.extend(m.keys().cloned()); }
            for h in doc["covered"].as_array().into_iter().flatten().filter_map(Value::as_str) { homes.insert(h.to_owned()); }
            let rows: Vec<Value> = homes.into_iter().map(|home| {
                let acct = accounts.and_then(|m| m.get(&home)).and_then(Value::as_object);
                let launch = launches.and_then(|m| m.get(&home)).and_then(Value::as_object);
                let account = acct.and_then(|a| a.get("email")).and_then(Value::as_str).filter(|s| !s.is_empty()).map(mask_identity);
                let mode = acct.and_then(|a| a.get("mode")).and_then(Value::as_str);
                let seats: Vec<Value> = launch.and_then(|l| l.get("seat")).and_then(Value::as_str).filter(|s| !s.is_empty()).map_or_else(Vec::new, |s| vec![json!(s)]);
                let proxy = acct.and_then(|a| a.get("proxy")).and_then(Value::as_bool).unwrap_or(false) || launch.and_then(|l| l.get("proxy")).and_then(Value::as_bool).unwrap_or(false);
                let borrowed_from = acct.and_then(|a| a.get("borrowed_from")).and_then(Value::as_str).filter(|s| !s.is_empty()).map(mask_identity);
                let natural = acct.and_then(|a| a.get("natural")).filter(|v| v.is_object()).cloned().unwrap_or(Value::Null);
                let checked_at = acct.and_then(|a| a.get("checked_at")).and_then(Value::as_f64);
                let error = acct.and_then(|a| a.get("error")).and_then(Value::as_str).filter(|s| !s.is_empty());
                json!({"home": home, "account": account, "mode": mode, "seats": seats, "proxy": proxy, "borrowed_from": borrowed_from, "natural": natural, "checked_at": checked_at, "error": error})
            }).collect();
            let last_run = doc.get("last_run").filter(|v| v.is_object()).cloned().unwrap_or_else(|| json!({}));
            json!({"state": "ok", "rows": rows, "last_run": last_run})
        }
    }
}

/// Read `.state/codex-pool-budget.json` into the `reset_inventory` map `pages_ops_supply::quota_resets_cell` expects.
/// Indexes each row by its full `codex_member_id(account+user)` key AND, when `account_id` is unique across rows
/// (personal plans whose `even-pace.json` `member_key` omits `user_id`), by its account-only digest too.
fn read_codex_reset_inventory(store: &BackingStore, sources: &mut Vec<SourceReport>) -> Option<Value> {
    let path = store.global_path(".state/codex-pool-budget.json");
    match opt_doc(store, &path) {
        Ok(None) => None,
        Err(e) => {
            let why = format!("codex-pool-budget.json {e}");
            sources.push(SourceReport::unknown("codex reset inventory", &path, true, why.clone()));
            Some(json!({"state": "unread", "why": why}))
        }
        Ok(Some((doc, bytes))) => {
            sources.push(SourceReport::ready("codex reset inventory", &path, true, bytes));
            let raw_rows = doc.get("rows").and_then(Value::as_array).map_or(&[][..], Vec::as_slice);
            let mut acct_counts: BTreeMap<&str, usize> = BTreeMap::new();
            for r in raw_rows.iter().filter_map(Value::as_object) {
                if let Some(aid) = r.get("account_id").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                    *acct_counts.entry(aid).or_default() += 1;
                }
            }
            let mut rows = Map::new();
            for r in raw_rows.iter().filter_map(Value::as_object) {
                let Some(avail) = r.get("reset_credits").and_then(|rc| rc.get("available")).and_then(Value::as_u64) else {
                    continue;
                };
                let entry = json!({"balance": {"available": avail}});
                rows.insert(crate::owner_reads::codex_member_id(r), entry.clone());
                if let Some(aid) = r.get("account_id").and_then(Value::as_str).filter(|s| !s.is_empty() && acct_counts.get(*s) == Some(&1)) {
                    let mut acct_only = Map::new();
                    acct_only.insert("account_id".into(), Value::String(aid.to_owned()));
                    rows.insert(crate::owner_reads::codex_member_id(&acct_only), entry);
                }
            }
            Some(json!({"state": "ok", "rows": rows}))
        }
    }
}

pub(crate) const NO_ACCOUNTS_YET: &str = "no accounts yet — the accounts probe writes accounts.json once it has read the seats";

pub(crate) fn read_quota(store: &BackingStore, path: PathBuf) -> PageData {
    match read_json_document(&path, store.limits().max_json_document_bytes) {
        Ok((doc, bytes)) if doc.get("pools").is_some() || doc.get("accounts").is_some_and(Value::is_array) => {
            ready_doc("accounts", &path, bytes, doc)
        }
        Ok((doc, bytes)) => {
            let now = now_unix_f64();
            let (mut rows, mut monthly) = (Vec::new(), 0.0f64);
            for (id, v) in doc["accounts"].as_object().into_iter().flatten() {
                let mut obj = v.as_object().cloned().unwrap_or_default();
                obj.entry("id").or_insert_with(|| json!(id));
                let price = obj.get("price_month").and_then(|p| p.as_f64().or_else(|| p.as_str().and_then(|s| s.parse().ok()))).unwrap_or(0.0);
                monthly += price * obj.get("count").and_then(Value::as_f64).unwrap_or(1.0);
                rows.push(Value::Object(obj));
            }
            let mut sources = vec![SourceReport::ready("accounts", &path, true, bytes)];
            let (pool_state, pool_why, pools, age_s) = read_quota_pools(store, now, &mut sources);
            let reset_inv = read_codex_reset_inventory(store, &mut sources);
            let mut out = Map::new();
            out.insert("state".into(), json!(pool_state));
            if let Some(why) = pool_why { out.insert("why".into(), json!(why)); }
            if let Some(age) = age_s { out.insert("age_s".into(), json!(age)); }
            out.insert("pools".into(), Value::Array(pools));
            if let Some(inv) = reset_inv { out.insert("reset_inventory".into(), inv); }
            out.insert("plan_value".into(), read_plan_value(store, &rows, now));
            out.insert("accounts".into(), json!({"state": "ok", "rows": rows, "monthly": monthly}));
            out.insert("declared".into(), read_quota_declared(store, now));
            out.insert("precompute".into(), read_quota_precompute(store));
            let mut facts = Map::new();
            facts.insert("document".into(), Value::Object(out));
            PageData::ready(sources, facts)
        }
        Err(e) => {
            // No accounts file on a fresh install is not an empty page: the pools, declared and
            // precompute sections do not depend on it, so they still render (README hole 5).
            if !matches!(e, ReadError::NotFound) { return unknown_doc("accounts", &path, &e); }
            let now = now_unix_f64();
            let mut sources = vec![SourceReport::unknown("accounts", &path, true, NO_ACCOUNTS_YET)];
            let (pool_state, pool_why, pools, age_s) = read_quota_pools(store, now, &mut sources);
            let reset_inv = read_codex_reset_inventory(store, &mut sources);
            let mut out = Map::new();
            out.insert("state".into(), json!(pool_state));
            if let Some(why) = pool_why { out.insert("why".into(), json!(why)); }
            if let Some(age) = age_s { out.insert("age_s".into(), json!(age)); }
            out.insert("pools".into(), Value::Array(pools));
            if let Some(inv) = reset_inv { out.insert("reset_inventory".into(), inv); }
            out.insert("accounts".into(), json!({"state": "missing", "why": NO_ACCOUNTS_YET, "rows": [], "monthly": 0}));
            out.insert("declared".into(), read_quota_declared(store, now));
            out.insert("precompute".into(), read_quota_precompute(store));
            let mut facts = Map::new();
            facts.insert("document".into(), Value::Object(out));
            PageData::ready(sources, facts)
        }
    }
}
