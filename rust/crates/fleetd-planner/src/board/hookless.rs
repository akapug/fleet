use super::board::*;

/// One lazy snapshot per board, including failures. Hooked seats and fresh memos never initialize it.
pub(super) struct HooklessSnapshot {
    rows: Vec<Value>,
    claims: Result<BTreeMap<String, i64>, String>,
}

pub(super) fn hookless_running(
    call: &Verb,
    seat: &crate::capacity::Seat,
    now: f64,
    s: &Settings,
    flights: &DispatchReader,
    snapshot: &std::cell::OnceCell<Result<HooklessSnapshot, String>>,
) -> (Option<i64>, Option<String>, Option<String>, Option<i64>) {
    let Some(record) = seat.record.as_ref().and_then(Value::as_object) else {
        return (None, None, None, None);
    };
    let harness = record.get("harness").and_then(Value::as_str).unwrap_or("");
    if !fleetd_seats::recipe::hookless(harness, Some(record)) {
        return (None, None, None, None);
    }
    let snapshot = match snapshot.get_or_init(|| Ok(HooklessSnapshot { rows: flights()?, claims: hookless_claims(call, now) })) {
        Ok(snapshot) => snapshot,
        Err(why) => return (None, None, Some(format!("its open dispatch rows did not read ({why})")), None),
    };
    let part = fleetd_bones::seat_passes::hookless::dispatch_rows(&snapshot.rows, &seat.name, now, hookless_row_stale_factor(s));
    let mut whys = Vec::new();
    if let Some(reason) = part.unaged.first() {
        let n = part.unaged.len();
        let (suffix, word) = if n == 1 { ("", "it is") } else { ("s", "they are") };
        whys.push(format!("{n} dispatch row{suffix} cannot be aged ({reason}), so {word} counted as running"));
    }
    // Dispatch lanes and claim resources are distinct units. Each reader already deduplicates its own keys.
    let mut count = part.running.len() as i64;
    let sources = match &snapshot.claims {
        Ok(claims) => {
            count += claims.get(&seat.name.to_lowercase()).copied().unwrap_or(0);
            "dispatch rows, claims"
        }
        Err(why) if count == 0 => return (None, None, Some(why.clone()), None),
        Err(why) => {
            whys.push(why.clone());
            "dispatch rows"
        }
    };
    let why = (!whys.is_empty()).then(|| whys.join("; "));
    (Some(count), Some(sources.to_owned()), why, Some(part.stale.len() as i64))
}

fn hookless_row_stale_factor(_s: &Settings) -> i64 {
    fleetd_bones::seat_passes::hookless::ROW_STALE_FACTOR
}

/// The configured assistant call (`assistant.command`) the hooks count a pa call against (fleetd-hooks
/// `settle::record::mix`), read once per board. The board's own `Settings` answer a key's override or its shipped
/// default and carry no culture layer; `assistant.command`'s shipped default is empty and only a culture names it, so
/// this reads it through the one layered reader the settings door serves (project, host override, sibling cross-read,
/// culture, default). A settings that does not read is not a reason to refuse a board: the clause then names no
/// configured call, which is what a host that names none reads as.
pub(super) fn assistant_call(state_root: &std::path::Path) -> Vec<String> {
    use fleetd_store::settings::{catalog::Catalog, products::Product, val};
    let words = Product::fleet(state_root, None, Catalog::shipped_fleet_arc()).lookup("assistant.command", None);
    let raw: Vec<String> = val::as_list(&words.map(|(value, _)| value).unwrap_or(fleetd_store::settings::val::Value::Null))
        .map_or(Vec::new(), |xs| {
            xs.iter()
                .filter_map(|w| match w {
                    fleetd_store::settings::val::Value::Str(s) => Some(s.as_str()),
                    _ => None,
                })
                .filter(|w| !w.trim().is_empty())
                .map(str::to_owned)
                .collect()
        });
    fleetd_infra::assistant::effective_command(&raw)
}

/// Count live resources by holder in the same global claims book the tasks duty reads.
pub(super) fn hookless_claims(call: &Verb, now: f64) -> Result<BTreeMap<String, i64>, String> {
    let path = fleetd_infra::claimsbook::path(call.state_root)
        .map_err(|why| format!("its claims ledger did not read ({why})"))?;
    let bytes = match fleetd_infra::filecache::read_bounded(&path, 16 << 20) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(e) => return Err(format!("its claims ledger did not read ({e})")),
    };
    let doc: Map<String, Value> = match fleetd_infra::json::decode(&bytes) {
        Ok(doc) => doc,
        Err(_) => return Err("its claims ledger is not an object".to_owned()),
    };
    let mut counts = BTreeMap::new();
    for (key, row) in doc {
        if key != "_fence" && fleetd_infra::claimsbook::live(&row, now) {
            if let Some(holder) = row.get("holder").and_then(Value::as_str) {
                *counts.entry(holder.to_lowercase()).or_default() += 1;
            }
        }
    }
    Ok(counts)
}
