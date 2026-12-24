
use crate::resident::Setting;
use fleetd_bones::clock::{Body, Ctx, Mount, Outcome};
use fleetd_bones::kernel::{secs, Held, State};
use fleetd_bones::Bones;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

/// Ledger registration id in `ledger/duty5.jsonl` (interval setting `actuators.recovery.every_s`).
pub const TICK: &str = "timer:kernel:tick:obligation-digest";

const EVERY_S_KEY: &str = "actuators.recovery.every_s";
const ENABLED_KEY: &str = "actuators.recovery.enabled";
const BATCH_KEY: &str = "actuators.recovery.batch";
const DEFAULT_EVERY_S: f64 = 60.0;
const DEFAULT_BATCH: usize = 32;
const MAX_BATCH: usize = 1024;

pub type RecoveryReader = Arc<dyn Fn() -> Result<Vec<Value>, String> + Send + Sync>;

pub type Tell = Arc<dyn Fn(&str, &str, &str) -> Result<(), String> + Send + Sync>;

/// Optional predicate to suppress recovery overdue DMs for obligations already answered or covered
/// elsewhere, given the full obligation JSON row (`id`, `owner`, `why`, `deadline`, `state`) and the
/// tick's clock `now` (`Ok(true)` skips sending the DM).
pub type ObligationFilter = Arc<dyn Fn(&Value, SystemTime) -> Result<bool, String> + Send + Sync>;

#[derive(Clone)]
pub struct QuietDelivery {
    pub already_rung: ObligationFilter,
    pub tell: Tell,
}

fn state_word(state: State) -> &'static str {
    match state {
        State::Open => "Open",
        State::Breached => "Breached",
        State::Discharged => "Discharged",
    }
}

pub fn obligation_rows(held: &[(String, Held)]) -> Vec<Value> {
    let mut rows: Vec<(bool, f64, String, Value)> = held
        .iter()
        .map(|(id, h)| {
            let state = state_word(h.state);
            let cleared = match h.state {
                State::Open | State::Breached => Value::Null,
                State::Discharged => Value::String(h.result.clone().unwrap_or_else(|| state.to_owned())),
            };
            let owner = if h.owner.trim().is_empty() {
                "unowned"
            } else {
                h.owner.as_str()
            };
            let kind = if id.starts_with("fix-red/") {
                "red-fixer"
            } else {
                "overdue"
            };
            let deadline = secs(h.deadline);
            let row = json!({
                "id": id,
                "owner": owner,
                "kind": kind,
                "why": h.why,
                "deadline": deadline,
                "state": state,
                "result": h.result,
                "cleared": cleared,
            });
            let is_cleared = !row["cleared"].is_null();
            (is_cleared, deadline, id.clone(), row)
        })
        .collect();
    rows.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| b.1.total_cmp(&a.1))
            .then_with(|| a.2.cmp(&b.2))
    });
    rows.into_iter().map(|(_, _, _, row)| row).collect()
}

pub fn recovery_view(reader: Option<&RecoveryReader>) -> Value {
    let Some(reader) = reader else {
        return json!({"state": "UNKNOWN", "why": "no recovery oversight is mounted", "obligations": null});
    };
    match reader() {
        Ok(obligations) => json!({"state": "OK", "why": null, "obligations": obligations}),
        Err(why) => json!({
            "state": "UNKNOWN",
            "why": format!("recovery oversight read failed: {why}"),
            "obligations": null,
        }),
    }
}

/// Notice text for one overdue obligation: names the duty and why it is overdue.
pub fn recovery_notice(ob: &Value) -> String {
    let id = ob.get("id").and_then(Value::as_str).unwrap_or("?");
    let why = ob.get("why").and_then(Value::as_str).unwrap_or("");
    if why.is_empty() {
        return format!("recovery: obligation {id} is overdue; the owner owes the duty");
    }
    format!("recovery: obligation {id} is overdue ({why})")
}

/// Keyed DM key for one obligation (`recovery/<id>`), so retried delivery writes nothing new.
fn notice_key(ob: &Value) -> String {
    format!("recovery/{}", ob.get("id").and_then(Value::as_str).unwrap_or("?"))
}

fn unmet(state: &str) -> bool {
    matches!(state.to_ascii_lowercase().as_str(), "open" | "breached")
}

/// Signature of the duty tuple `(id, owner, deadline_ms)` so unchanged obligations are told once,
/// while a reowned duty notifies the new owner.
fn duty_signature(id: &str, owner: &str, deadline: f64) -> String {
    let deadline_ms = (deadline * 1000.0).round() as i64;
    format!("{id}\0{owner}\0{deadline_ms}")
}

/// Pure per-pass decision: read the obligations store through `reader`, prune stale `told` keys, and
/// message the owner of up to `batch` overdue unmet obligations not yet told. Returns how many notices
/// went out. Ownerless (`""` / `"unowned"`) duties remain visible in `recovery_view` and are skipped
/// for DM. A failed DM stays out of `told` so the next tick retries it.
pub fn tick(
    reader: &RecoveryReader,
    tell: &Tell,
    told: &mut HashSet<String>,
    now: SystemTime,
    batch: usize,
) -> Result<usize, String> {
    tick_with_filter(reader, tell, told, now, batch, None)
}

fn non_seat_owner(owner: &str) -> bool {
    owner.is_empty()
        || owner.eq_ignore_ascii_case("unowned")
        || owner.eq_ignore_ascii_case("seat-manager")
        || owner.eq_ignore_ascii_case("placer")
        || owner.eq_ignore_ascii_case("fleetd")
}

/// As [`tick`], with an optional `skip` predicate (`Ok(true)` suppresses sending the overdue DM without
/// marking the obligation `told` or consuming batch budget).
pub fn tick_with_filter(
    reader: &RecoveryReader,
    tell: &Tell,
    told: &mut HashSet<String>,
    now: SystemTime,
    batch: usize,
    skip: Option<&ObligationFilter>,
) -> Result<usize, String> {
    tick_with_options(reader, tell, told, now, batch, skip, None)
}

/// As [`tick_with_filter`], with an optional [`QuietDelivery`] seam to write the recovery row
/// without a wake when the owner was already rung for the same obligation within the last hour.
pub fn tick_with_options(
    reader: &RecoveryReader,
    tell: &Tell,
    told: &mut HashSet<String>,
    now: SystemTime,
    batch: usize,
    skip: Option<&ObligationFilter>,
    quiet: Option<&QuietDelivery>,
) -> Result<usize, String> {
    let rows = reader()?;
    let now_secs = secs(now);
    let limit = batch.max(1);
    let mut live_sigs = HashSet::with_capacity(rows.len());
    for ob in &rows {
        let id = ob.get("id").and_then(Value::as_str).unwrap_or("");
        let owner = ob.get("owner").and_then(Value::as_str).unwrap_or("");
        let deadline = ob.get("deadline").and_then(Value::as_f64).unwrap_or(f64::INFINITY);
        if !id.is_empty() {
            live_sigs.insert(duty_signature(id, owner, deadline));
        }
    }
    told.retain(|sig| live_sigs.contains(sig));

    let mut sent = 0usize;
    let mut attempted = 0usize;
    let mut failed = Vec::new();
    for ob in &rows {
        if attempted >= limit {
            break;
        }
        let id = ob.get("id").and_then(Value::as_str).unwrap_or("");
        if id.is_empty() || !unmet(ob.get("state").and_then(Value::as_str).unwrap_or("")) {
            continue;
        }
        let deadline = ob.get("deadline").and_then(Value::as_f64).unwrap_or(f64::INFINITY);
        if deadline > now_secs {
            continue;
        }
        let owner = ob.get("owner").and_then(Value::as_str).unwrap_or("").trim();
        if non_seat_owner(owner) {
            continue;
        }
        if let Some(skip_fn) = skip {
            if matches!(skip_fn(ob, now), Ok(true)) {
                continue;
            }
        }
        let sig = duty_signature(id, owner, deadline);
        if !told.insert(sig.clone()) {
            continue;
        }
        attempted += 1;
        let text = recovery_notice(ob);
        let key = notice_key(ob);
        let deliver = match quiet {
            Some(q) if matches!((q.already_rung)(ob, now), Ok(true)) => &q.tell,
            _ => tell,
        };
        match deliver(owner, &text, &key) {
            Ok(()) => sent += 1,
            Err(why) => {
                told.remove(&sig);
                failed.push(format!("{id}: {why}"));
            }
        }
    }
    if failed.is_empty() {
        return Ok(sent);
    }
    Err(failed.join("; "))
}

fn recovery_enabled(setting: &Setting) -> bool {
    match setting(ENABLED_KEY) {
        Value::Null => true,
        Value::Bool(b) => b,
        Value::Number(n) => n.as_f64() == Some(1.0),
        _ => false,
    }
}

fn recovery_batch(setting: &Setting) -> usize {
    let raw = match setting(BATCH_KEY) {
        Value::Number(n) => n.as_u64(),
        Value::String(s) => s.trim().parse::<u64>().ok(),
        _ => None,
    };
    raw.map(|v| (v as usize).clamp(1, MAX_BATCH)).unwrap_or(DEFAULT_BATCH)
}

fn recovery_every_s(setting: &Setting) -> f64 {
    match setting(EVERY_S_KEY) {
        Value::Number(n) => n.as_f64().unwrap_or(DEFAULT_EVERY_S),
        Value::String(s) => s.trim().parse::<f64>().unwrap_or(DEFAULT_EVERY_S),
        _ => DEFAULT_EVERY_S,
    }
}

struct RecoveryTick {
    reader: RecoveryReader,
    tell: Tell,
    setting: Setting,
    told: HashSet<String>,
    skip: Option<ObligationFilter>,
    quiet: Option<QuietDelivery>,
}

impl Body for RecoveryTick {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        ctx.wake_in(safe_duration(recovery_every_s(&self.setting)));
        if !recovery_enabled(&self.setting) {
            return Outcome::Unchanged;
        }
        let batch = recovery_batch(&self.setting);
        match tick_with_options(
            &self.reader,
            &self.tell,
            &mut self.told,
            ctx.now,
            batch,
            self.skip.as_ref(),
            self.quiet.as_ref(),
        ) {
            Ok(0) => Outcome::Unchanged,
            Ok(_) => Outcome::Changed,
            Err(why) => Outcome::Failed(why),
        }
    }
}

fn safe_duration(seconds: f64) -> Duration {
    let clamped = if seconds.is_finite() {
        seconds.clamp(1.0, 3600.0)
    } else {
        DEFAULT_EVERY_S
    };
    fleetd_infra::time::safe_duration_secs(clamped)
}

pub fn mount(
    bones: &Bones,
    reader: RecoveryReader,
    tell: Tell,
    setting: Setting,
) -> Result<(), String> {
    mount_with_filter(bones, reader, tell, setting, None)
}

/// As [`mount`], with an optional `skip` predicate to suppress overdue recovery DMs for obligations
/// already answered or covered elsewhere (`idle-seat-cap/...` acks or confirmed `lane-owing/...` receipts).
pub fn mount_with_filter(
    bones: &Bones,
    reader: RecoveryReader,
    tell: Tell,
    setting: Setting,
    skip: Option<ObligationFilter>,
) -> Result<(), String> {
    mount_with_options(bones, reader, tell, setting, skip, None)
}

/// As [`mount_with_filter`], with an optional [`QuietDelivery`] seam to write the recovery row
/// without a wake when the owner was already rung for the same obligation within the last hour.
pub fn mount_with_options(
    bones: &Bones,
    reader: RecoveryReader,
    tell: Tell,
    setting: Setting,
    skip: Option<ObligationFilter>,
    quiet: Option<QuietDelivery>,
) -> Result<(), String> {
    let every = bones
        .settings()
        .raw(EVERY_S_KEY)
        .and_then(Value::as_f64)
        .unwrap_or(DEFAULT_EVERY_S);
    bones
        .mount(
            TICK,
            Mount {
                inputs: Vec::new(),
                due_in: Some(safe_duration(every)),
                at_start: false,
                doc: "recovery oversight over retained obligations: message each overdue duty's owner once (fleetd/bones/laneend.py mount_oversight)".into(),
                body: Box::new(RecoveryTick {
                    reader,
                    tell,
                    setting,
                    told: HashSet::new(),
                    skip,
                    quiet,
                }),
            },
        )
        .map_err(|e| format!("duty 8 obligation-digest: {e}"))
}
