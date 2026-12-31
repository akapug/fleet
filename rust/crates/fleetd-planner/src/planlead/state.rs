use super::planlead::*;

/// `seats_room`'s seats as [`SeatRoom`]s, or why the read did not answer ok. `traits` is [`fleetd_seats::duty::role_trait_rows`].
pub(super) fn seat_rooms(doc: &Value, traits: &[String]) -> Result<Vec<SeatRoom>, String> {
    use fleetd_infra::role_traits::{Traits, OFFERS};
    if doc["state"] != "ok" {
        return Err(doc["why"].as_str().filter(|w| !w.is_empty())
            .map_or_else(|| "the seat rooms did not read".to_owned(), str::to_owned));
    }
    Ok(doc["seats"].as_array().into_iter().flatten().filter_map(|r| {
        let name = r["name"].as_str()?;
        let t = Traits::new(traits, name, r["role"].as_str());
        Some(SeatRoom {
            name: name.to_owned(),
            project: r["project"].as_str().filter(|p| !p.is_empty()).map(str::to_owned),
            room: r["room"].as_i64(),
            running: r["running"].as_i64(),
            parked: r["parked"].as_i64(),
            cap: r["cap"].as_i64(),
            live: r["live"].as_bool(),
            family: r["family"].as_str().filter(|f| !f.is_empty()).map(str::to_owned),
            no_offers: !t.on(OFFERS),
            posture: crate::board::posture_of(&t),
        })
    }).collect())
}

pub(super) fn row_title(row: &Value, work_default: &str) -> String {
    let prefix = fleetd_infra::intent::prefix(row, work_default);
    let title = row["title"].as_str().unwrap_or_default().chars().take(60).collect::<String>();
    format!("{prefix}{title}")
}

pub(super) fn num(v: Option<i64>) -> String {
    v.map_or("unread".to_owned(), |n| n.to_string())
}

/// `<root>/.state/planlead.json`: `{"last_sent": <epoch seconds>, "offered": {<row id>: <epoch seconds>}}`, the kept
/// memory of the lead row's last send and of when each row was last offered in a row that went out.
pub(super) fn last_sent_path(root: &Path) -> PathBuf {
    root.join(".state").join("planlead.json")
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct LookTry {
    pub(super) last_at: f64,
    pub(super) seats: Vec<String>,
    pub(super) escalated: bool,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct OwnTold {
    pub(super) at: f64,
    pub(super) left_pct: f64,
    pub(super) refill_at: f64,
    pub(super) idle_said: bool,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct MorningNote {
    pub(super) day: String,
    pub(super) lead: String,
    pub(super) asked_at: Option<f64>,
    pub(super) skipped_logged: bool,
}

/// What the tick keeps across restarts.
#[derive(Default)]
pub(super) struct Kept {
    pub(super) last_sent: Option<f64>,
    /// When each row was last offered in a row that went out: not offered again inside `runnext.pair_repeat_s`.
    pub(super) offered: BTreeMap<String, f64>,
    pub(super) starved: BTreeMap<String, f64>,
    /// When each lead's row (by project group) and each `brief:SEAT` row last went out.
    pub(super) rows_told: BTreeMap<String, f64>,
    /// When a lead was last told of each such seat: not again inside `runnext.starved_again_s`.
    pub(super) asked: BTreeMap<String, f64>,
    /// The rows this tick moved to a seat with room, and when a lead last heard how many.
    pub(super) moved: crate::rowmove::Moves,
    pub(super) moved_told: f64,
    /// Donor rows the last mover look left with their holder because they waited on settle time or a live lane.
    pub(super) move_waited: Vec<crate::rowmove::Waited>,
    pub(super) look_tries: BTreeMap<String, LookTry>,
    pub(super) own: BTreeMap<String, OwnTold>,
    pub(super) held_lanes: BTreeMap<String, String>,
    pub(super) morning_notes: BTreeMap<String, MorningNote>,
}

pub(super) fn read_state(root: &Path) -> Result<Kept, String> {
    let path = last_sent_path(root);
    let bytes = match fleetd_infra::fs::read_regular(&path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Kept::default()),
        Err(e) => return Err(format!("planlead state unread ({}): {e}", path.display())),
    };
    let doc = fleetd_infra::json::decode::<Value>(&bytes)
        .map_err(|e| format!("planlead state unread ({}): {e}", path.display()))?;
    if !doc.is_object() {
        return Err(format!("planlead state unread ({}): expected JSON object", path.display()));
    }
    let times = |key: &str| -> BTreeMap<String, f64> {
        doc.get(key).and_then(Value::as_object).into_iter().flatten()
            .filter_map(|(id, at)| Some((id.clone(), at.as_f64().filter(|v| v.is_finite())?)))
            .collect()
    };
    let strings = |key: &str| -> BTreeMap<String, String> {
        doc.get(key).and_then(Value::as_object).into_iter().flatten()
            .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_owned())))
            .collect()
    };
    let look_tries = doc.get("look_tries").and_then(Value::as_object).into_iter().flatten()
        .filter_map(|(id, entry)| {
            let last_at = entry.get("last_at").and_then(Value::as_f64).filter(|v| v.is_finite())?;
            let seats = entry.get("seats").and_then(Value::as_array).into_iter().flatten()
                .filter_map(Value::as_str).map(str::to_owned).collect();
            let escalated = entry.get("escalated").and_then(Value::as_bool).unwrap_or(false);
            Some((id.clone(), LookTry { last_at, seats, escalated }))
        })
        .collect();
    Ok(Kept {
        last_sent: doc.get("last_sent").and_then(Value::as_f64).filter(|v| v.is_finite()),
        offered: times("offered"),
        starved: times("starved"),
        rows_told: times("rows_told"),
        asked: times("asked"),
        moved: crate::rowmove::read_moves(&doc),
        moved_told: doc["moved_told"].as_f64().unwrap_or_default(),
        move_waited: crate::rowmove::read_waited(&doc),
        look_tries,
        own: doc["own"].as_object().into_iter().flatten().filter_map(|(pool, t)| {
            let num = |k: &str| t[k].as_f64().filter(|v| v.is_finite());
            Some((pool.clone(), OwnTold { at: num("at")?, left_pct: num("left_pct")?, refill_at: num("refill_at")?,
                                          idle_said: t["idle_said"] == true }))
        }).collect(),
        held_lanes: strings("held_lanes"),
        morning_notes: doc["morning_notes"].as_object().into_iter().flatten().filter_map(|(proj, m)| {
            let day = m["day"].as_str()?.to_owned();
            let lead = m["lead"].as_str().unwrap_or_default().to_owned();
            let asked_at = m["asked_at"].as_f64().filter(|v| v.is_finite());
            let skipped_logged = m["skipped_logged"].as_bool().unwrap_or(false);
            Some((proj.clone(), MorningNote { day, lead, asked_at, skipped_logged }))
        }).collect(),
    })
}

pub(super) fn write_state(root: &Path, kept: &Kept) {
    let path = last_sent_path(root);
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let look_tries: Map<String, Value> = kept.look_tries.iter().map(|(id, t)| {
        (id.clone(), json!({"last_at": t.last_at, "seats": t.seats, "escalated": t.escalated}))
    }).collect();
    let own: Map<String, Value> = kept.own.iter().map(|(pool, t)| {
        (pool.clone(), json!({"at": t.at, "left_pct": t.left_pct, "refill_at": t.refill_at, "idle_said": t.idle_said}))
    }).collect();
    let morning_notes: Map<String, Value> = kept.morning_notes.iter().map(|(proj, m)| {
        (proj.clone(), json!({"day": m.day, "lead": m.lead, "asked_at": m.asked_at, "skipped_logged": m.skipped_logged}))
    }).collect();
    let doc = json!({"v": 1, "own": own, "last_sent": kept.last_sent, "offered": kept.offered, "starved": kept.starved, "asked": kept.asked,
                     "rows_told": kept.rows_told, "moved": crate::rowmove::moves_doc(&kept.moved), "moved_told": kept.moved_told,
                     "move_waited": crate::rowmove::waited_doc(&kept.move_waited),
                     "look_tries": look_tries, "held_lanes": kept.held_lanes, "morning_notes": morning_notes});
    let _ = fleetd_infra::fs::replace_atomic(&path, doc.to_string().as_bytes(), fleetd_infra::fs::ReplaceOptions { mode: 0o600 });
}
