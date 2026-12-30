
use super::rule::{self, Reading};
use super::{Pass, Relaunch};
use crate::agymeter::{weekly_identity, Identity, OrcaAccount, OrcaListing};
use serde_json::{json, Map, Value};
use std::cell::RefCell;
use std::path::{Path, PathBuf};

mod pick;

/// Seconds after a failed Orca login move/proof before selecting that login again.
const AGY_PROOF_RETRY_S: f64 = 3600.0;

/// One registry account: its name and the env words a seat on it runs with (none: the ambient login).
#[derive(Clone, Debug, PartialEq)]
pub struct Account {
    pub name: String,
    pub env: Vec<(String, String)>,
}

impl Account {
    pub fn home(&self) -> Option<&str> {
        self.env.iter().find(|(k, _)| k == "HOME").map(|(_, v)| v.as_str())
    }
}

fn is_name(k: &str) -> bool {
    let mut c = k.chars();
    c.next().is_some_and(|f| f.is_ascii_alphabetic() || f == '_') && c.all(|x| x.is_ascii_alphanumeric() || x == '_')
}

/// autoswitch.agy_accounts: one name=ENV words per account, in fallback order; a word that does not parse is skipped.
pub fn accounts(words: &[String]) -> Vec<Account> {
    words.iter().filter_map(|w| {
        let (name, rest) = w.split_once('=')?;
        let parts = fleetd_seats::recipe::split_words(rest).ok()?;
        let env = parts.iter().filter_map(|p| p.split_once('=')).filter(|(k, _)| is_name(k))
            .map(|(k, v)| (k.to_owned(), crate::meters::expand(v).display().to_string())).collect();
        (!name.trim().is_empty()).then(|| Account { name: name.trim().to_owned(), env })
    }).collect()
}

/// A command line's leading env words and the rest.
type Words = (Vec<(String, String)>, Vec<String>);

fn leading(cmd: &str) -> Result<Words, String> {
    let words = fleetd_seats::recipe::split_words(cmd).map_err(|e| format!("agent_cmd does not parse ({e})"))?;
    let mut env = Vec::new();
    let mut i = 0;
    while i < words.len() {
        match words[i].split_once('=') {
            _ if words[i] == "env" => {}
            Some((k, v)) if is_name(k) => env.push((k.to_owned(), v.to_owned())),
            _ => break,
        }
        i += 1;
    }
    Ok((env, words[i..].to_vec()))
}

/// A path as typed, ~ expanded and its.
fn norm(p: &str) -> String {
    let mut out = PathBuf::new();
    for c in crate::meters::expand(p).components() {
        match c {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::CurDir => {}
            other => out.push(other),
        }
    }
    out.display().to_string()
}

fn base(w: &str) -> &str {
    w.rsplit('/').next().unwrap_or(w)
}

/// Leading env and command tokens of an agy invocation, peering past a `cd <dir> && [exec]` shell wrapper
/// while keeping plain commands (even with `&&` inside quoted arguments) parsed intact.
fn invoked(cmd: &str) -> Result<Words, String> {
    if let Ok(parsed) = leading(cmd) {
        if parsed.1.first().is_some_and(|b| base(b) == "agy") {
            return Ok(parsed);
        }
    }
    let tail = cmd.rsplit_once("&&").map_or(cmd, |(_, rhs)| rhs).trim();
    let unwrapped = tail
        .strip_prefix("exec")
        .filter(|rest| rest.starts_with(char::is_whitespace))
        .map_or(tail, str::trim_start);
    leading(unwrapped)
}

/// The account a seat's agent_cmd runs on: the one whose HOME its leading env names, else the ambient one. A HOME no
/// account names is None: UNKNOWN, never a guess.
pub fn account_of<'a>(accts: &'a [Account], cmd: &str) -> Option<&'a Account> {
    let (env, _) = invoked(cmd).ok()?;
    let named = env.iter().find(|(k, _)| k == "HOME").map(|(_, v)| norm(v));
    accts.iter().find(|a| a.home().map(norm) == named)
}

/// Whether `cmd` runs in the ambient home (parses cleanly and sets no leading `HOME=` env override).
pub(crate) fn runs_ambient(cmd: &str) -> bool {
    invoked(cmd).is_ok_and(|(env, _)| !env.iter().any(|(k, _)| k == "HOME"))
}

pub(super) fn seat_bucket(s: &crate::settings::Settings, rec: &Value) -> String {
    let group = rec
        .as_object()
        .and_then(|obj| fleetd_infra::seatfamily::antigravity_model_group(obj, &[]));
    match group.as_deref() {
        Some("claude and gpt models") => crate::agymeter::THIRD_PARTY_WEEKLY_BUCKET.to_owned(),
        _ => s.text("autoswitch.agy_weekly_bucket"),
    }
}

/// Human-readable label for a seat's weekly meter in autoswitch log lines: `"Claude and GPT weekly"` for `3p-weekly`,
/// `"weekly"` for the primary bucket.
fn week_label(bucket: &str) -> &'static str {
    if bucket == crate::agymeter::THIRD_PARTY_WEEKLY_BUCKET {
        "Claude and GPT weekly"
    } else {
        "weekly"
    }
}

/// Whether `rec` is an Antigravity (`agy`) seat record, reusing `reading::antigravity_binding`.
fn is_agy_record(s: &crate::settings::Settings, rec: &Value) -> bool {
    rec.is_object()
        && rec.get("error").is_none()
        && crate::reading::antigravity_binding(rec, None, s).0
}

/// Which configured home an agy seat record runs in: the account matching `agent_cmd`'s leading `HOME=`,
/// or `default_home` when `agent_cmd` is absent/empty or sets no leading `HOME=`.
fn record_home<'a>(homes: &'a [Account], default_home: &'a Account, rec: &Value) -> Option<&'a Account> {
    let cmd = rec["agent_cmd"].as_str().unwrap_or_default().trim();
    if cmd.is_empty() {
        return Some(default_home);
    }
    account_of(homes, cmd)
}

fn is_desired_down(rec: &Value) -> bool {
    rec.get("desired_down").is_some_and(|d| d.as_bool().unwrap_or(!d.is_null()))
}

/// Whether `seat` has a standing rest of the kind `fleet seat relaunch` refuses on (`wake::policy::standing_rest`:
/// a standing non-`any_word` rest record, or an unreadable rest record). Returns `(hold_phrase, is_pace_rest)` where
/// `hold_phrase` is `"rests until <until>, held"` (or `"rests until ended, held"` for an open-ended rest, or
/// `"rests until ? (rest record unreadable: ...), held"` when unreadable).
fn standing_rest_hold(p: &Pass, seat: &str) -> Option<(String, bool)> {
    match fleetd_seats::lifecycle::read_rest(&p.root, seat) {
        fleetd_seats::lifecycle::RestReading::Read(Some(rec))
            if !fleetd_seats::wake::rest::over(&rec, p.now)
                && !fleetd_seats::wake::rest::any_word(&rec) =>
        {
            let until = match rec.until {
                Some(t) => rule::short(Some(t)),
                None => "ended".to_owned(),
            };
            let is_pace = rec.because.starts_with(&super::pace::head("agy"))
                && rec.until.is_some()
                && rec.until == p.get(super::pace::REST_KEY)[seat]["until"].as_f64();
            Some((format!("rests until {until}, held"), is_pace))
        }
        fleetd_seats::lifecycle::RestReading::Read(_) => None,
        fleetd_seats::lifecycle::RestReading::Unreadable(why) => {
            Some((format!("rests until ? (rest record unreadable: {why}), held"), false))
        }
    }
}

fn join_names(names: &[&str]) -> String {
    match names {
        [] => String::new(),
        [a] => (*a).to_owned(),
        [a, b] => format!("{a} and {b}"),
        [rest @ .., last] => format!("{}, and {last}", rest.join(", ")),
    }
}

/// Result of checking other agy seats sharing a target home against a candidate login `to`, each by its own model's bucket.
#[derive(Default)]
struct SharedHomeCheck {
    /// Working co-residents that would have no room on `to`: `(seat, status_label, resets_at)`.
    blocked: Vec<(String, String, Option<f64>)>,
    /// Resting co-residents that would wake onto an empty part on `to`: `(seat, status_label)`.
    resting_empty: Vec<(String, String)>,
}

impl SharedHomeCheck {
    fn is_blocked(&self) -> bool {
        !self.blocked.is_empty()
    }

    fn blocked_reason(&self) -> Option<String> {
        if self.blocked.is_empty() {
            return None;
        }
        let first_status = self.blocked[0].1.as_str();
        if self.blocked.iter().all(|(_, st, _)| st == first_status) {
            let names: Vec<&str> = self.blocked.iter().map(|(s, _, _)| s.as_str()).collect();
            Some(format!("{} would stand at {first_status}", join_names(&names)))
        } else {
            let parts: Vec<String> = self.blocked.iter().map(|(s, st, _)| format!("{s} ({st})")).collect();
            let refs: Vec<&str> = parts.iter().map(String::as_str).collect();
            Some(format!("{} would have no room", join_names(&refs)))
        }
    }

    fn resting_note(&self) -> Option<String> {
        if self.resting_empty.is_empty() {
            return None;
        }
        let first_status = self.resting_empty[0].1.as_str();
        if self.resting_empty.iter().all(|(_, st)| st == first_status) {
            let names: Vec<&str> = self.resting_empty.iter().map(|(s, _)| s.as_str()).collect();
            Some(format!("note: resting {} would wake onto an empty part ({first_status})", join_names(&names)))
        } else {
            let parts: Vec<String> = self.resting_empty.iter().map(|(s, st)| format!("{s} ({st})")).collect();
            let refs: Vec<&str> = parts.iter().map(String::as_str).collect();
            Some(format!("note: resting {} would wake onto an empty part", join_names(&refs)))
        }
    }

    fn earliest_reset(&self) -> Option<f64> {
        self.blocked.iter().filter_map(|(_, _, r)| *r).reduce(f64::min)
    }
}

/// Inspect every other agy seat assigned to `target_home` (from seat records / `agent_cmd`, never `/proc/*/environ`)
/// against candidate login `to` using each seat's own model bucket. Selecting `to` only changes `target_home`'s login
/// when `to.id` differs from the currently selected login.
fn shared_home_check(
    p: &Pass,
    o: &Orca,
    records: &[(String, Value)],
    seat: &str,
    target_home: &Account,
    to: &OrcaAccount,
) -> SharedHomeCheck {
    let mut out = SharedHomeCheck::default();
    if *o.selected.borrow() == to.id {
        return out;
    }
    let floor = p.num("autoswitch.agy_weekly_floor");
    let mut others: Vec<(&str, &Value)> = records
        .iter()
        .filter(|(s, rec)| s != seat && is_agy_record(&p.s, rec) && record_home(&o.homes, &o.default_home, rec) == Some(target_home))
        .map(|(s, rec)| (s.as_str(), rec))
        .collect();
    others.sort_by_key(|(s, _)| *s);
    for (other_seat, other_rec) in others {
        // Archived seats no longer live on the home.
        let archived = fleetd_seats::record::archive_live(&p.root, other_seat);
        if matches!(archived, Ok((Some(_), _)) | Ok((_, Some(_)))) {
            continue;
        }
        let rest_reading = fleetd_seats::lifecycle::read_rest(&p.root, other_seat);
        let is_resting = matches!(rest_reading, fleetd_seats::lifecycle::RestReading::Unreadable(_))
            || rest_reading.standing(p.now).is_some()
            || is_desired_down(other_rec)
            || archived.is_err()
            || matches!(p.seams.agy_live(other_seat, other_rec), Ok(None));
        let other_bucket = seat_bucket(&p.s, other_rec);
        let no_room: Option<(String, Option<f64>)> = match orca_reading(p, o, to, &other_bucket) {
            Ok(r) if left(&r) <= floor => Some((pct(&r), r.resets_at)),
            Ok(r) if five_hour_spent(&r) == Some(true) => Some(("5h 0%".to_owned(), r.session_resets_at.or(r.resets_at))),
            Ok(_) => None,
            Err(e) => match o.spent_until_reset(p, to, &other_bucket) {
                Some(r) => Some((pct(&r), r.resets_at)),
                None if o.refilled(p, to, &other_bucket).is_some() => None,
                None => Some((format!("UNKNOWN ({e})"), None)),
            },
        };
        if let Some((status, reset)) = no_room {
            if is_resting {
                out.resting_empty.push((other_seat.to_owned(), status));
            } else {
                out.blocked.push((other_seat.to_owned(), status, reset));
            }
        }
    }
    out
}

pub fn binary_of(cmd: &str) -> Option<String> {
    let (_, tail) = invoked(cmd).ok()?;
    tail.first().filter(|b| base(b) == "agy").cloned()
}

/// The agy CLI binary for a seat record: extracted from `agent_cmd` when present (including `cd ... && exec agy`),
/// or `autoswitch.agy_binary` when `agent_cmd` is absent/empty on a recognized agy seat (e.g. `cli = "agy"`).
pub(crate) fn record_binary(s: &crate::settings::Settings, rec: &Value) -> Option<String> {
    let cmd = rec["agent_cmd"].as_str().unwrap_or_default().trim();
    if !cmd.is_empty() {
        return binary_of(cmd);
    }
    is_agy_record(s, rec)
        .then(|| s.text("autoswitch.agy_binary"))
        .filter(|b| !b.trim().is_empty())
}

/// The command with its leading env words for the registry's names replaced by the target's. A shell line is refused.
pub fn with_account(cmd: &str, accts: &[Account], target: &Account) -> Result<String, String> {
    if cmd.trim().is_empty() {
        return Err("the record names no agent_cmd".into());
    }
    if ["&&", "||", ";", "\n"].iter().any(|t| cmd.contains(t)) {
        return Err(format!("agent_cmd is a shell line ({:?}); the switch rewrites only a plain command", cmd.chars().take(80).collect::<String>()));
    }
    let (env, tail) = leading(cmd)?;
    if tail.first().is_none_or(|b| base(b) != "agy") {
        return Err(format!("agent_cmd does not run agy ({:?})", cmd.chars().take(80).collect::<String>()));
    }
    let managed: Vec<&str> = accts.iter().flat_map(|a| a.env.iter().map(|(k, _)| k.as_str())).collect();
    let mut words: Vec<(String, String)> = env.into_iter().filter(|(k, _)| !managed.contains(&k.as_str())).collect();
    words.extend(target.env.iter().cloned());
    let head = if words.is_empty() { vec![] } else { std::iter::once("env".to_owned()).chain(words.iter().map(|(k, v)| format!("{k}={v}"))).collect() };
    Ok(head.iter().chain(tail.iter()).map(|w| fleetd_seats::recipe::quote(w)).collect::<Vec<_>>().join(" "))
}

/// One agy usage --json answer -> the bucket's reading (used % from remaining_fraction; the 5h bucket as the session).
pub fn parse_usage(doc: &Value, bucket: &str) -> Result<Reading, String> {
    if doc["status"] != "SUCCESS" {
        let status = doc["status"].as_str().unwrap_or("no status");
        let detail = doc["error"]
            .as_str()
            .or_else(|| doc["error"]["message"].as_str())
            .or_else(|| doc["message"].as_str())
            .or_else(|| doc["command"]["error"].as_str())
            .map(fleetd_seats::agy_signin::sanitize_refusal)
            .filter(|s| !s.is_empty());
        return Err(match detail {
            Some(msg) => format!("agy usage answered {status}: {msg}"),
            None => format!("agy usage answered {status}"),
        });
    }
    let groups = doc["command"]["data"]["groups"].as_array().ok_or("agy usage named no groups")?;
    for buckets in groups.iter().filter_map(|g| g["buckets"].as_array()) {
        if let Some(b) = buckets.iter().find(|b| b["id"] == bucket) {
            let frac = b["remaining_fraction"].as_f64().filter(|f| (0.0..=1.0).contains(f)).ok_or(format!("bucket {bucket} has no remaining fraction"))?;
            let five_bucket = buckets.iter().find(|x| x["window"] == "5h");
            let five = five_bucket.and_then(|x| x["remaining_fraction"].as_f64());
            let iso = |v: &Value| v["reset_time"].as_str().and_then(fleetd_infra::time::UtcTimestamp::parse_iso_utc).map(|t| t.as_unix_f64());
            return Ok(Reading { percent: Some(100.0 * (1.0 - frac)), remaining: Some(frac), resets_at: iso(b), session_percent: five.map(|f| 100.0 * (1.0 - f)),
                                session_resets_at: five_bucket.and_then(iso), ..Reading::default() });
        }
    }
    Err(format!("agy usage named no bucket {bucket}"))
}

pub fn bucket_group(doc: &Value, bucket: &str) -> (Option<String>, Option<f64>) {
    for g in doc["command"]["data"]["groups"].as_array().into_iter().flatten() {
        let Some(buckets) = g["buckets"].as_array() else { continue };
        if buckets.iter().any(|b| b["id"] == bucket) {
            let five = buckets.iter().find(|x| x["window"] == "5h").and_then(|x| x["remaining_fraction"].as_f64());
            return (g["name"].as_str().map(str::to_owned), five);
        }
    }
    (None, None)
}

/// The env one agy usage --json runs under for account `a`: every registry-managed key but HOME unset (an empty value,
/// the exec's unset), HOME the user's own (the ambient login reads the keyring from it), then the account's own words.
pub fn usage_env(accts: &[Account], a: &Account) -> (Vec<(String, String)>, PathBuf) {
    let unset: Vec<String> = accts.iter().flat_map(|x| x.env.iter().map(|(k, _)| k.clone())).collect();
    let mut env: Vec<(String, String)> = unset.iter().filter(|k| *k != "HOME").map(|k| (k.clone(), String::new())).collect();
    env.push(("HOME".into(), user_home().display().to_string()));
    env.extend(a.env.iter().cloned());
    (env, a.home().map_or_else(user_home, PathBuf::from))
}

/// One external read: (argv, env, cwd, timeout s) -> stdout, or why it did not answer; an empty env value unsets the key.
pub type ExecFn<'a> = dyn Fn(&[String], &[(String, String)], &Path, f64) -> Result<String, String> + 'a;

/// One agy usage --json answer for account `a` through `exec`: the vendor CLI reading its own login. The one read both
/// the switch (its seam) and the usage meter (crate::agymeter) make. No token is read here.
pub fn usage_doc(exec: &ExecFn, accts: &[Account], a: &Account, binary: &str, timeout_s: f64) -> Result<Value, String> {
    let (env, cwd) = usage_env(accts, a);
    let out = exec(&[binary.into(), "usage".into(), "--json".into()], &env, &cwd, timeout_s)?;
    serde_json::from_str(&out).map_err(|_| "agy usage printed no JSON".to_owned())
}

pub(super) fn left(r: &Reading) -> f64 {
    r.remaining.unwrap_or_else(|| 1.0 - r.percent.unwrap_or(100.0) / 100.0)
}

/// Whether a reading's 5-hour bucket is spent (agy's 5h remaining reads none): Some(true) spent, Some(false) room, None
/// unread. A weekly-walled account's 5-hour bucket reads disabled at full, so it says room.
pub(super) fn five_hour_spent(r: &Reading) -> Option<bool> {
    r.session_percent.map(|used| used >= 100.0)
}

/// When the conversation store under `root` last wrote `session` (its .db or its write-ahead log), as epoch seconds; None
/// when neither reads.
fn store_written(root: &str, session: &str) -> Option<f64> {
    if session.is_empty() || session.contains(['/', '\\', '\0']) || session == "." || session == ".." {
        return None;
    }
    let dir = Path::new(root).join("conversations");
    [format!("{session}.db"), format!("{session}.db-wal")].iter()
        .filter_map(|f| dir.join(f).metadata().ok()?.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs_f64()).reduce(f64::max)
}

pub(super) fn pct(r: &Reading) -> String {
    if r.remaining.is_none() && r.percent.is_none() {
        return "UNKNOWN".into();
    }
    format!("{:.1}%", 100.0 * left(r))
}

pub(super) fn user_home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default()
}

/// The record's generation: a digest of what it says, the register's own stamps and the wall park the switch lifts aside.
pub fn generation(rec: &Value) -> String {
    let kept: Map<String, Value> = rec.as_object().into_iter().flatten()
        .filter(|(k, _)| !["updated", "source", "error", "wall_park"].contains(&k.as_str())).map(|(k, v)| (k.clone(), v.clone())).collect();
    fleetd_infra::crypto::sha256_hex(fleetd_infra::json::encode_compact_sorted(&Value::Object(kept)).unwrap_or_default().as_bytes())
}

fn is_safe_shared_name(name: &str) -> bool {
    if name.is_empty() || name.contains(['/', '\\', '\0']) {
        return false;
    }
    let mut comps = Path::new(name).components();
    matches!(
        (comps.next(), comps.next()),
        (Some(std::path::Component::Normal(_)), None)
    )
}

impl Pass<'_> {
    fn data_dir(&self, a: &Account) -> PathBuf {
        a.home().map_or_else(user_home, PathBuf::from).join(self.s.text("autoswitch.agy_data_dir"))
    }

    pub(super) fn holds(&self, a: &Account, session: &str) -> bool {
        if session.is_empty() || session == "." || session == ".." || session.contains(['/', '\\', '\0']) {
            return false;
        }
        self.data_dir(a).join("conversations").join(format!("{session}.db")).is_file()
    }

    /// agy usage --json under the account's env: the vendor CLI reading its own login for `bucket`.
    pub(super) fn agy_usage(&self, accts: &[Account], a: &Account, binary: &str, bucket: &str) -> Result<Reading, String> {
        let exec = |argv: &[String], env: &[(String, String)], cwd: &Path, t: f64| self.seams.exec(argv, env, cwd, t);
        let doc = usage_doc(&exec, accts, a, binary, self.num("autoswitch.agy_usage_timeout_s"))?;
        parse_usage(&doc, bucket)
    }

    /// The pass's own read of the account `seat` runs on; a failure is dated from its first pass, for `tell_unread`.
    fn own_read(&mut self, seat: &str, accts: &[Account], a: &Account, binary: &str, bucket: &str) -> Result<Reading, String> {
        let got = self.agy_usage(accts, a, binary, bucket);
        self.note_read(seat, &a.name, got.as_ref().err().map(String::as_str));
        got
    }

    fn note_read(&mut self, seat: &str, account: &str, failed: Option<&str>) {
        let mut doc = self.get("agy_unread").as_object().cloned().unwrap_or_default();
        match failed {
            None => {
                if doc.remove(seat).is_none() {
                    return;
                }
            }
            Some(why) => {
                let held = doc.get(seat).filter(|e| e["account"] == account);
                let (since, told) = held.map_or((json!(self.now), json!(false)), |e| (e["since"].clone(), e["told"].clone()));
                doc.insert(seat.into(), json!({"account": account, "since": since, "told": told, "why": why}));
            }
        }
        self.set("agy_unread", Value::Object(doc));
    }

    /// Whether two readings' identities are one Google login (crate::agymeter `same_login`, the settings' tolerances).
    fn one_login(&self, a: Option<Identity>, b: Option<Identity>) -> bool {
        a.zip(b).is_some_and(|(a, b)| crate::agymeter::same_login(&a, &b, crate::agymeter::AGY_SAME_ACCOUNT_RESET_S, crate::agymeter::AGY_SAME_ACCOUNT_FRACTION))
    }

    fn agy_wall(&self, seat: &str, rec: &Value) -> (bool, String) {
        match self.wall_evidence(seat, rec) {
            Ok(Some(why)) => (true, why),
            Ok(None) => (false, "no quota banner on its pane".into()),
            Err(e) => (false, format!("pane UNKNOWN ({e})")),
        }
    }

    // An unreadable pane neither establishes a wall nor proves a previous one cleared.
    fn wall_evidence(&self, seat: &str, _rec: &Value) -> Result<Option<String>, String> {
        if let Ok(Some((_, hold, id))) = fleetd_seats::walldoor::Door::new(&self.root).open_wall_at(seat, self.now) {
            return Ok(Some(format!("wall door {} {hold}", fleetd_seats::lifecycle::short_id(&id))));
        }
        Ok(self.seams.pane_wall(seat)?.map(|banner| format!("its pane: {}", banner.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(160).collect::<String>())))
    }

    fn stamp(&self) -> String {
        crate::clock::utc_stamp(self.now).chars().filter(char::is_ascii_digit).skip(4).take(8).collect()
    }

    /// Move what is at path aside to <path>.pre-share-<stamp>: kept, never deleted.
    // writes: fleet's own
    fn aside(&self, path: &Path) -> std::io::Result<()> {
        match path.symlink_metadata() {
            Ok(_) => std::fs::rename(path, format!("{}.pre-share-{}", path.display(), self.stamp())),
            Err(_) => Ok(()),
        }
    }

    /// Link the target's store entries named by autoswitch.agy_shared to the ambient account's (the ambient is never changed).
    // writes: fleet's own
    fn share(&self, accts: &[Account], a: &Account) -> Vec<String> {
        let Some(ambient) = accts.iter().find(|x| x.home().is_none()).filter(|_| a.home().is_some()) else { return vec![] };
        let (src_root, dst_root) = (self.data_dir(ambient), self.data_dir(a));
        let mut lines = Vec::new();
        for name in self.s.words("autoswitch.agy_shared") {
            if !is_safe_shared_name(&name) {
                lines.push(format!("agy store {}: skipped unsafe shared entry {name:?}", a.name));
                continue;
            }
            let (src, dst) = (src_root.join(&name), dst_root.join(&name));
            if src.symlink_metadata().is_err() || std::fs::read_link(&dst).is_ok_and(|l| l == src) {
                continue;
            }
            if self.dry {
                lines.push(format!("agy store {}: WOULD link {} -> {}", a.name, dst.display(), src.display()));
                continue;
            }
            let done = std::fs::create_dir_all(&dst_root).and_then(|()| self.aside(&dst)).and_then(|()| std::os::unix::fs::symlink(&src, &dst));
            lines.push(match done {
                Ok(()) => format!("agy store {}: linked {} -> {}", a.name, dst.display(), src.display()),
                Err(e) => format!("agy store {}: {} NOT linked ({e})", a.name, dst.display()),
            });
        }
        lines
    }

    /// Make the target's HOME the ambient home everywhere but the entries it keeps as its own (autoswitch.agy_home_own),
    /// so its hooks, fab, git, gh and ssh resolve as the ambient account's do.
    fn furnish(&self, accts: &[Account], a: &Account) -> Vec<String> {
        let (Some(_), Some(home)) = (accts.iter().find(|x| x.home().is_none()), a.home()) else { return vec![] };
        let own: Vec<String> = self.s.words("autoswitch.agy_home_own").iter().map(|p| norm(p).trim_start_matches(&format!("{}/", user_home().display())).to_owned()).collect();
        let mut done = Vec::new();
        self.furnish_in(&user_home(), Path::new(home), "", &own, &mut done);
        if done.is_empty() {
            return vec![];
        }
        let shown: Vec<&str> = done.iter().take(6).map(String::as_str).collect();
        vec![format!("agy home {}: {} {} entr{} of the ambient home ({}{})", a.name, if self.dry { "WOULD link" } else { "linked" }, done.len(),
                     if done.len() == 1 { "y" } else { "ies" }, shown.join(", "), if done.len() > 6 { ", ..." } else { "" })]
    }

    // writes: fleet's own
    fn furnish_in(&self, src_root: &Path, dst_root: &Path, rel: &str, own: &[String], done: &mut Vec<String>) {
        let Ok(names) = std::fs::read_dir(src_root.join(rel)) else { return };
        let mut names: Vec<String> = names.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        names.sort();
        for name in names.into_iter().filter(|n| !rel.is_empty() || n.starts_with('.')) {
            let path = if rel.is_empty() { name } else { format!("{rel}/{name}") };
            if own.contains(&path) {
                continue;
            }
            let (src, dst) = (src_root.join(&path), dst_root.join(&path));
            if own.iter().any(|o| o.starts_with(&format!("{path}/"))) {
                // A parent of an own entry is a directory of the account's: a link here would hand it the ambient's entry.
                let is_dir = dst.symlink_metadata().is_ok_and(|m| m.is_dir());
                if !is_dir {
                    done.push(format!("{path}/"));
                    if self.dry || self.aside(&dst).and_then(|()| std::fs::create_dir_all(&dst)).is_err() {
                        continue;
                    }
                }
                self.furnish_in(src_root, dst_root, &path, own, done);
                continue;
            }
            if std::fs::read_link(&dst).is_ok_and(|l| l == src) {
                continue;
            }
            done.push(path);
            if !self.dry {
                let _ = std::fs::create_dir_all(dst.parent().unwrap_or(dst_root)).and_then(|()| self.aside(&dst)).and_then(|()| std::os::unix::fs::symlink(&src, &dst));
            }
        }
    }

    fn agy_save(&mut self, seat: &str, entry: Value) {
        let mut doc = self.get("agy").as_object().cloned().unwrap_or_default();
        doc.insert(seat.into(), entry);
        self.set("agy", Value::Object(doc));
    }

    fn resume_prompt(&self, was: &str, now_on: &str, at: f64) -> String {
        self.s.text("autoswitch.agy_resume_prompt").replace("{at}", &format!("{} UTC", &crate::clock::utc_stamp(at)[11..16]))
            .replace("{from}", was).replace("{account}", now_on)
    }
}

/// All living `agy` seats in the register plus any seat explicitly listed in `autoswitch.agy_seats`, deduplicated in
/// deterministic sorted order. Dead/stopped unlisted seats (where `agy_live` returns `Ok(None)` or does not prove a live
/// process) are left untouched.
fn discover_seats(p: &Pass, configured: Vec<String>) -> Vec<String> {
    let mut all: std::collections::BTreeSet<String> = configured.into_iter().collect();
    if let Ok(records) = p.pass_records() {
        for (seat, rec) in &records {
            if all.contains(seat) || rec.get("error").is_some() {
                continue;
            }
            if record_binary(&p.s, rec).is_some() && matches!(p.seams.agy_live(seat, rec), Ok(Some(_))) {
                all.insert(seat.clone());
            }
        }
    }
    all.into_iter().collect()
}

/// The agy pass over every living agy seat (plus any listed in autoswitch.agy_seats; an explicitly empty list turns it
/// off), under the Claude pass's lock.
pub fn pass(p: &mut Pass) -> Vec<String> {
    if let Some(key) = p.s.meter_off("autoswitch.agy_enabled") {
        return vec![format!("agy switch: off ({key})")];
    }
    // A listed name a rename has moved on judges the seat it is called now: the list outlives the rename.
    let renamed = fleetd_seats::record::current_names(&p.root);
    let configured: Vec<String> = p.s.words("autoswitch.agy_seats").into_iter().filter(|s| !s.trim().is_empty())
        .map(|s| renamed.get(&s.to_lowercase()).cloned().unwrap_or(s)).collect();
    if configured.is_empty() {
        return vec![];
    }
    let seats = discover_seats(p, configured);
    if let Some((orca_cfg, force_orca)) = crate::agymeter::orca_config(&p.s, fleetd_bones::panehost::orca_used(&p.root)) {
        let orca_exe = p.s.text("seats.orca_exe");
        let timeout = p.num("autoswitch.agy_usage_timeout_s");
        let bucket = p.s.text("autoswitch.agy_weekly_bucket");
        let exec = |argv: &[String], _env: &[(String, String)], cwd: &Path, t: f64| orca_exec(p, force_orca, argv, cwd, t);
        let needed: std::collections::BTreeSet<String> = p
            .pass_records()
            .ok()
            .into_iter()
            .flatten()
            .filter(|(_, rec)| is_agy_record(&p.s, rec))
            .map(|(_, rec)| seat_bucket(&p.s, &rec))
            .filter(|b| b != &bucket)
            .collect();
        let fetched = if needed.is_empty() {
            crate::agymeter::orca_list(&exec, &orca_exe, timeout, &orca_cfg, &bucket).map(|l| (None, l))
        } else {
            crate::agymeter::orca_list_with_doc(&exec, &orca_exe, timeout, &orca_cfg, &bucket).map(|(d, l)| (Some(d), l))
        };
        match fetched {
            Ok((raw_doc, mut listing)) if listing.accounts.len() >= 2 => {
                let mut extras = std::collections::BTreeMap::new();
                if let Some(raw) = raw_doc.as_ref() {
                    for extra in &needed {
                        if let Ok(elisting) = crate::agymeter::parse_orca_list(raw, &orca_cfg, extra) {
                            extras.insert(extra.clone(), elisting);
                        }
                    }
                }
                let exec = |argv: &[String], env: &[(String, String)], cwd: &Path, t: f64| p.seams.exec(argv, env, cwd, t);
                let kept = crate::agymeter::load(&p.root, &p.s).ok().flatten();
                let (notes, extra_notes) = if extras.is_empty() {
                    (
                        crate::agymeter::reread_old(&exec, &p.s, kept.as_ref().map(|k| (k, 0.0)), &mut listing, p.now),
                        crate::agymeter::ExtraNotes::new(),
                    )
                } else {
                    let (n, en, _) = crate::agymeter::reread_old_with_extras(
                        &exec,
                        &p.s,
                        kept.as_ref().map(|k| (k, 0.0)),
                        &mut listing,
                        &mut extras,
                        p.now,
                    );
                    (n, en)
                };
                let held = Orca::new(&p.s, &listing, &notes, &extras, &extra_notes, bucket, &orca_exe, force_orca);
                return orca_pass(p, &seats, &held);
            }
            Ok((_, listing)) if force_orca => {
                return vec![format!("agy switch: orca names {} antigravity account(s); a switch needs two", listing.accounts.len())];
            }
            Err(e) if force_orca => {
                super::rehearse::note_reading(p, "gemini", Err(&e));
                let mut lines = vec![format!("agy switch UNKNOWN: orca account list failed ({e}): nothing switched")];
                if super::rehearse::should_rehearse(p, "gemini") {
                    let rlines: Vec<String> = seats
                        .iter()
                        .map(|seat| format!("rehearsal gemini: would not move {seat} from ?: orca account list failed ({e}) (no move)"))
                        .collect();
                    super::rehearse::record_rehearsal(p, "gemini", &rlines);
                    lines.extend(rlines);
                }
                return lines;
            }
            Ok(_) | Err(_) => {
                // Graceful compatibility fallback to legacy autoswitch.agy_accounts when Orca is absent/unbound.
            }
        }
    }
    let accts = accounts(&p.s.words("autoswitch.agy_accounts"));
    if accts.len() < 2 {
        return vec![format!("agy switch: autoswitch.agy_accounts names {} account(s); a switch needs two", accts.len())];
    }
    let records = match p.pass_records() {
        Ok(r) => r,
        Err(e) => return vec![format!("agy switch UNKNOWN: the seat register is {e}: nothing switched")],
    };
    let mut lines = Vec::new();
    let mut any_ok = false;
    let mut first_err: Option<String> = None;
    for seat in &seats {
        if let Some((_, rec)) = records.iter().find(|(s, _)| s == seat) {
            let out = seat_pass(p, &accts, seat, rec);
            if out.iter().any(|l| l.contains("weekly UNKNOWN")) {
                if first_err.is_none() && !super::resting(&p.root, seat, p.now) {
                    first_err = out.iter().find(|l| l.contains("weekly UNKNOWN")).cloned();
                }
            } else {
                any_ok = true;
            }
            lines.extend(out);
        }
    }
    if any_ok {
        super::rehearse::note_reading(p, "gemini", Ok(()));
    } else if let Some(why) = first_err.as_deref() {
        super::rehearse::note_reading(p, "gemini", Err(why));
    }
    if super::rehearse::should_rehearse(p, "gemini") {
        let rlines = super::rehearse::gemini_legacy(p, &seats, &accts, &records);
        super::rehearse::record_rehearsal(p, "gemini", &rlines);
        lines.extend(rlines);
    }
    lines.extend(tell_unread(p));
    lines.extend(super::pace::flush_givers(p));
    lines
}

/// One Orca account verb through the front's Orca door; a source forced to Orca falls to the plain exec where none is bound.
fn orca_exec(p: &Pass, force: bool, argv: &[String], cwd: &Path, timeout_s: f64) -> Result<String, String> {
    match p.seams.orca_exec(argv, timeout_s) {
        Err(e) if force && e == super::NOT_BOUND => p.seams.exec(argv, &[], cwd, timeout_s),
        got => got,
    }
}

fn orca_pass(p: &mut Pass, seats: &[String], o: &Orca) -> Vec<String> {
    let records = match p.pass_records() {
        Ok(r) => r,
        Err(e) => return vec![format!("agy switch UNKNOWN: the seat register is {e}: nothing switched")],
    };
    if let Some(id) = o.listing.active_id.as_deref() {
        note_selection(p, id);
    }
    let mut lines = Vec::new();
    let mut snaps: Vec<super::rehearse::OrcaRehearsalSeat> = Vec::new();
    let mut any_ok = false;
    let mut first_err: Option<String> = None;
    for seat in seats {
        // All seats share this listing. A successful restore makes it usable again; otherwise wait for a fresh pass.
        if o.listing.active_id.as_deref().is_some_and(|id| id != o.selected.borrow().as_str()) {
            lines.push(format!("agy {seat}: Orca's selection changed this pass; judged at the next one"));
            continue;
        }
        if let Some((_, rec)) = records.iter().find(|(s, _)| *s == *seat) {
            let (out, snap) = orca_seat_pass_with_snap(p, o, &records, seat, rec);
            if let Some(sn) = snap {
                match &sn.reading {
                    Ok(_) => any_ok = true,
                    Err(e) if first_err.is_none() && !super::resting(&p.root, seat, p.now) => first_err = Some(e.clone()),
                    Err(_) => {}
                }
                snaps.push(sn);
            }
            lines.extend(out);
        }
    }
    if any_ok {
        super::rehearse::note_reading(p, "gemini", Ok(()));
    } else if let Some(why) = first_err.as_deref() {
        super::rehearse::note_reading(p, "gemini", Err(why));
    }
    if super::rehearse::should_rehearse(p, "gemini") && !snaps.is_empty() {
        let rlines = super::rehearse::gemini_orca(p, o, &snaps, &records);
        super::rehearse::record_rehearsal(p, "gemini", &rlines);
        lines.extend(rlines);
    }
    lines.extend(tell_unread(p));
    lines.extend(super::pace::flush_givers(p));
    lines
}

/// The notes `reread_old` left on each Orca account it could not re-read: why its reading is old.
type Notes = std::collections::BTreeMap<String, crate::agymeter::RowNote>;

pub(super) fn orca_reading(p: &Pass, o: &Orca, a: &OrcaAccount, bucket: &str) -> Result<Reading, String> {
    let bound = 1200.0;
    let (Some(listing), notes) = o.listing_for(bucket) else {
        return Err(format!("orca returned no listing for bucket {bucket}"));
    };
    match listing.readings.get(&a.id) {
        Some(Ok(r)) => match crate::agymeter::orca_old(a, r, p.now, bound) {
            None => Ok(r.to_reading()),
            Some(old) => Err(notes.and_then(|n| n.get(&a.id)).and_then(|n| n.why.clone()).unwrap_or(old)),
        },
        Some(Err(e)) => Err(e.clone()),
        None => Err("orca returned no per-account usage".into()),
    }
}

/// The most selections of Orca's kept (`agy_selected`): enough for a process that outlives a few of them.
const SELECTIONS_KEPT: usize = 8;

/// Keep when each login was seen selected in Orca, as `[id, first seen, last seen]`, the newest last.
fn note_selection(p: &mut Pass, id: &str) {
    let mut kept: Vec<Value> = p.get("agy_selected").as_array().cloned().unwrap_or_default();
    match kept.last_mut().filter(|e| e[0] == id) {
        Some(now_on) => now_on[2] = json!(p.now),
        None => kept.push(json!([id, p.now, p.now])),
    }
    kept.drain(..kept.len().saturating_sub(SELECTIONS_KEPT));
    p.set("agy_selected", Value::Array(kept));
}

/// When `active` was first seen selected in `agy_selected` (the newest entry when it names `active`).
fn active_first_seen(p: &Pass, active: &str) -> Option<f64> {
    let kept = p.get("agy_selected").as_array()?;
    let last = kept.last().filter(|e| e[0] == active)?;
    last[1].as_f64()
}

/// Evidence that a default-home process started before Orca selected the currently active login.
struct Earlier {
    was: Option<OrcaAccount>,
    since: f64,
    /// True when `started_at` fell in the ambiguous polling gap right before `active` was first observed;
    /// only live default-home processes follow along on it, leaving non-running reporting unchanged.
    gap: bool,
}

/// A recorded Orca account switch requires at least two entries in `agy_selected`: the prior login and the active one.
const MIN_SELECTIONS_FOR_SWITCH: usize = 2;

/// Whether a process of the default home started before Orca selected `active`, the earlier login when known, and when
/// `active` was first seen: agy reads its login once, at start. Handles processes started inside an earlier `agy_selected`
/// window, before `kept[0][1]`, or in the polling gap between selections. None when it started on `active` or no switch
/// has been observed in `agy_selected`.
fn started_on_earlier(p: &Pass, o: &Orca, rec: &Value, active: &str) -> Option<Earlier> {
    let (at, kept) = (rec["started_at"].as_f64()?, p.get("agy_selected").as_array()?);
    if let Some(seen) = kept.iter().rposition(|e| e[1].as_f64().is_some_and(|t| t <= at) && e[2].as_f64().is_some_and(|t| at <= t)) {
        let id = kept[seen][0].as_str().filter(|id| *id != active)?;
        let next = kept.get(seen + 1)?[1].as_f64()?;
        let was = o.listing.accounts.iter().find(|a| a.id == id).cloned();
        return Some(Earlier { was, since: next, gap: false });
    }
    if kept.len() < MIN_SELECTIONS_FOR_SWITCH {
        return None;
    }
    let last = kept.last().filter(|e| e[0] == active)?;
    let active_first = last[1].as_f64()?;
    if at >= active_first {
        return None;
    }
    let prev = &kept[kept.len() - 2];
    let prev_last = prev[2].as_f64()?;
    let was_id = kept[..kept.len() - 1]
        .iter()
        .rfind(|e| e[1].as_f64().is_some_and(|t| t <= at))
        .or_else(|| kept.first())
        .and_then(|e| e[0].as_str())
        .filter(|id| *id != active);
    let was = was_id.and_then(|id| o.listing.accounts.iter().find(|a| a.id == id).cloned());
    Some(Earlier { was, since: active_first, gap: at > prev_last })
}

/// The Orca-held logins one pass works with: the listing it read, the registry's homes, and which login Orca has selected
/// now (one selection, shared by every seat of the pass).
pub(super) struct Orca<'a> {
    pub(super) listing: &'a OrcaListing,
    notes: &'a Notes,
    extras: &'a std::collections::BTreeMap<String, OrcaListing>,
    extra_notes: &'a crate::agymeter::ExtraNotes,
    primary_bucket: String,
    exe: &'a str,
    force: bool,
    /// autoswitch.agy_accounts, with the default home (no HOME word) among them even where the setting names none.
    pub(super) homes: Vec<Account>,
    pub(super) default_home: Account,
    selected: RefCell<String>,
}

impl<'a> Orca<'a> {
    #[allow(clippy::too_many_arguments)]
    fn new(
        s: &crate::settings::Settings,
        listing: &'a OrcaListing,
        notes: &'a Notes,
        extras: &'a std::collections::BTreeMap<String, OrcaListing>,
        extra_notes: &'a crate::agymeter::ExtraNotes,
        primary_bucket: String,
        exe: &'a str,
        force: bool,
    ) -> Self {
        let mut homes = accounts(&s.words("autoswitch.agy_accounts"));
        let default_home = homes.iter().find(|a| a.home().is_none()).cloned().unwrap_or_else(|| {
            homes.push(Account { name: "the default home".into(), env: vec![] });
            homes[homes.len() - 1].clone()
        });
        Orca {
            listing,
            notes,
            extras,
            extra_notes,
            primary_bucket,
            exe,
            force,
            homes,
            default_home,
            selected: RefCell::new(listing.active_id.clone().unwrap_or_default()),
        }
    }

    fn listing_for(&self, bucket: &str) -> (Option<&OrcaListing>, Option<&Notes>) {
        if bucket == self.primary_bucket {
            (Some(self.listing), Some(self.notes))
        } else {
            (self.extras.get(bucket), self.extra_notes.get(bucket))
        }
    }

    /// Ask Orca to select `id`. A refused or unanswered select may still have taken, so `selected` is what was asked last.
    fn select(&self, p: &Pass, id: &str) -> Result<(), String> {
        self.selected.replace(id.to_owned());
        let exec = |argv: &[String], _env: &[(String, String)], cwd: &Path, t: f64| orca_exec(p, self.force, argv, cwd, t);
        crate::agymeter::orca_select(&exec, self.exe, id, p.num("autoswitch.agy_usage_timeout_s"))
    }

    /// Put the selection back on `was`, saying so; None when it never left. One that fails is RED and names the login left.
    fn restore(&self, p: &Pass, was: &str) -> Option<String> {
        let left = self.selected.borrow().clone();
        if left == was {
            return None;
        }
        Some(match self.select(p, was) {
            Ok(()) => format!("Orca's antigravity selection is back on {was}"),
            Err(e) => {
                self.selected.replace(left.clone());
                let red = format!("fleet-autoswitch RED: Orca's antigravity selection was NOT put back on {was} ({e}); it is left on {left}");
                p.say(&red);
                red
            }
        })
    }

    /// Keep when and why a move to the unread login `id` failed: no pass selects it again inside the proof retry window.
    fn wait_to_prove(&self, p: &mut Pass, id: &str, why: &str) {
        let mut doc = p.get("agy_proof").as_object().cloned().unwrap_or_default();
        doc.insert(id.to_owned(), json!({"at": p.now, "why": why}));
        p.set("agy_proof", Value::Object(doc));
    }

    /// The Orca login a private home's own reading is, by the weekly reset both name (where logins share one, by every
    /// fact of the reading). Orca's reading of an unselected login is old, but its reset stands until it passes.
    fn login_of(&self, p: &Pass, r: &Reading, bucket: &str) -> Result<OrcaAccount, String> {
        let listing = self.listing_for(bucket).0.unwrap_or(self.listing);
        let same = |id: &dyn Fn(&Reading) -> Option<Identity>| {
            let hits: Vec<&OrcaAccount> = listing.accounts.iter().filter(|a| {
                let theirs = listing.readings.get(&a.id).and_then(|g| g.as_ref().ok()).map(crate::agymeter::OrcaReading::to_reading);
                theirs.is_some_and(|t| t.resets_at.is_some_and(|at| at > p.now) && p.one_login(id(r), id(&t)))
            }).collect();
            hits.first().filter(|f| hits.iter().all(|h| h.id == f.id)).map(|f| (*f).clone())
        };
        same(&weekly_identity).or_else(|| same(&|r| crate::agymeter::identity_from_reading(r, None)))
            .ok_or_else(|| format!("no Orca login is known by its weekly reset {}", rule::short(r.resets_at)))
    }

    /// When `a`'s recorded weekly reset passed, for a login Orca's last reading of it predates: it has refilled since, and
    /// only a selection can read it.
    fn refilled(&self, p: &Pass, a: &OrcaAccount, bucket: &str) -> Option<f64> {
        self.listing_for(bucket).0?.readings.get(&a.id)?.as_ref().ok()?.resets_at.filter(|at| *at <= p.now)
    }

    /// The wait a failed move to login `id` still owes, as words; None when none stands.
    pub(super) fn waits(&self, p: &Pass, id: &str) -> Option<String> {
        let (failed, wait) = (&p.get("agy_proof")[id], AGY_PROOF_RETRY_S);
        let at = failed["at"].as_f64().filter(|at| p.now - at < wait)?;
        Some(format!("the move to it at {} failed ({}); tried again from {} (proof retry window {}s)", rule::short(Some(at)),
                     failed["why"].as_str().unwrap_or("no reason kept"), rule::short(Some(at + wait)), rule::g(wait)))
    }

    /// Orca's old reading of `a` where it still tells its level: at the floor with its weekly reset ahead, since a week's use
    /// only grows until then.
    fn spent_until_reset(&self, p: &Pass, a: &OrcaAccount, bucket: &str) -> Option<Reading> {
        let r = self.listing_for(bucket).0?.readings.get(&a.id)?.as_ref().ok()?.to_reading();
        (left(&r) <= p.num("autoswitch.agy_weekly_floor") && r.resets_at.is_some_and(|at| at > p.now)).then_some(r)
    }

    /// Why a seat could not be moved to the default home, asked before anything is selected for it.
    #[allow(clippy::too_many_arguments)]
    fn refuses(&self, p: &Pass, home: &Account, rec: &Value, session: &str, was: &Reading, bucket: &str, active_id: &str) -> Option<String> {
        let moves = home != &self.default_home;
        let has_primary_reset = bucket != self.primary_bucket
            && self.listing.readings.get(active_id).and_then(|g| g.as_ref().ok()).is_some_and(|r| r.resets_at.is_some_and(|t| t > 0.0));
        moves.then(|| with_account(rec["agent_cmd"].as_str().unwrap_or_default(), &self.homes, &self.default_home).err()).flatten()
            .or_else(|| (moves && !session.is_empty() && !p.holds(&self.default_home, session)).then(|| no_conversation(session)))
            .or_else(|| (was.resets_at.is_none_or(|t| t <= 0.0) && !has_primary_reset).then(|| "the seat's own reading names no weekly reset, so a proof could not tell the two logins apart".into()))
    }

    /// Select `to` and prove it by the default home (`prove`), saying so. A failed proof is kept (`wait_to_prove`), the
    /// selection put back, and its lines are the Err.
    #[allow(clippy::too_many_arguments)]
    fn take(
        &self,
        p: &mut Pass,
        seat: &str,
        binary: &str,
        to: &OrcaAccount,
        known: &[Reading],
        listed: Option<&Reading>,
        bucket: &str,
        records: &[(String, Value)],
    ) -> Result<(Reading, String), Vec<String>> {
        let before = self.selected.borrow().clone();
        let selected = if before == to.id { Ok(()) } else { self.select(p, &to.id).map_err(|e| format!("Orca did not select it ({e})")) };
        match selected.and_then(|()| self.prove(p, seat, binary, known, listed, bucket, &before, records)) {
            Ok(r) => {
                let said = format!("agy {seat}: {} is proven: selected, the default home reads {} {} left, resets {}", to.name, week_label(bucket), pct(&r), rule::short(r.resets_at));
                Ok((r, said))
            }
            Err(why) => {
                // Only cool down the login globally when this pass actually changed Orca's selection to prove it;
                // a seat-local proof failure on an already-selected login must not lock out sibling seats for 3600s.
                if before != to.id {
                    self.wait_to_prove(p, &to.id, &why);
                }
                Err(std::iter::once(format!("agy {seat}: {} is not proven: {why}; nothing moved", to.name))
                    .chain(self.restore(p, &before).map(|said| format!("agy {seat}: {said}"))).collect())
            }
        }
    }

    /// The default home read fresh after a select: the reading, once it is none of the `known` logins (the seat's own
    /// first) and has the weekly and 5-hour room a move needs — and every other working agy seat on the default home
    /// still has room for its own model's bucket in the same fresh answer; else why it proves nothing.
    #[allow(clippy::too_many_arguments)]
    fn prove(
        &self,
        p: &Pass,
        seat: &str,
        binary: &str,
        known: &[Reading],
        listed: Option<&Reading>,
        bucket: &str,
        before_id: &str,
        records: &[(String, Value)],
    ) -> Result<Reading, String> {
        let exec = |argv: &[String], env: &[(String, String)], cwd: &Path, t: f64| p.seams.exec(argv, env, cwd, t);
        let doc = usage_doc(&exec, &self.homes, &self.default_home, binary, p.num("autoswitch.agy_usage_timeout_s"))
            .map_err(|e| format!("the default home did not read ({e})"))?;
        let got = parse_usage(&doc, bucket).map_err(|e| format!("the default home did not read ({e})"))?;
        let own = known.first().cloned().unwrap_or_default();
        if got.resets_at.is_none_or(|t| t <= 0.0) {
            if bucket == self.primary_bucket {
                return Err("the default home names no weekly reset, so whose login it holds is UNKNOWN".into());
            }
            // An untouched non-primary bucket (e.g. 3p-weekly at 100%) may carry no reset or epoch 0; prove identity via
            // the primary bucket in the same response, or via own's dated reset differing from untouched 100%.
            let primary_got = parse_usage(&doc, &self.primary_bucket).ok().filter(|r| r.resets_at.is_some_and(|t| t > 0.0));
            if let Some(pg) = primary_got {
                if let Some(before_primary) = self.listing.readings.get(before_id).and_then(|g| g.as_ref().ok()).map(crate::agymeter::OrcaReading::to_reading) {
                    if p.one_login(weekly_identity(&before_primary), weekly_identity(&pg)) {
                        return Err("the default home still reads the seat's own login".into());
                    }
                }
            } else if own.resets_at.is_none_or(|t| t <= 0.0) {
                return Err("the default home names no weekly reset, so whose login it holds is UNKNOWN".into());
            }
        } else if let Some(i) = known.iter().position(|k| p.one_login(weekly_identity(k), weekly_identity(&got))) {
            return Err(format!("the default home still reads {} login", if i == 0 { "the seat's own" } else { "another known" }));
        }
        let floor = p.num("autoswitch.agy_weekly_floor");
        if left(&got) <= floor || (five_hour_spent(&own) != Some(true) && left(&got) <= left(&own)) {
            return Err(format!("it has no weekly room to move to ({} left)", pct(&got)));
        }
        match five_hour_spent(&got) {
            Some(false) => {}
            Some(true) => return Err("its 5-hour bucket is spent".into()),
            None if listed.is_some_and(|l| five_hour_spent(l).is_none()) => {}
            None => return Err("its 5-hour bucket did not read".into()),
        }
        // Verify every working co-resident on the default home has room for its own model when changing Orca's
        // selection (matches `shared_home_check`); a same-selection follow-along restart changes no co-resident's login.
        if before_id != *self.selected.borrow() {
            let mut blocked = Vec::new();
            for (other_seat, other_rec) in records {
                if other_seat == seat
                    || !is_agy_record(&p.s, other_rec)
                    || record_home(&self.homes, &self.default_home, other_rec) != Some(&self.default_home)
                    || matches!(fleetd_seats::record::archive_live(&p.root, other_seat), Ok((Some(_), _)) | Ok((_, Some(_))))
                    || super::resting(&p.root, other_seat, p.now)
                    || is_desired_down(other_rec)
                    || matches!(p.seams.agy_live(other_seat, other_rec), Ok(None))
                {
                    continue;
                }
                let ob = seat_bucket(&p.s, other_rec);
                let r = parse_usage(&doc, &ob).map_err(|e| format!("working co-resident {other_seat}: {e}"))?;
                if left(&r) <= floor {
                    blocked.push(format!("{other_seat} ({})", pct(&r)));
                } else if five_hour_spent(&r) == Some(true) {
                    blocked.push(format!("{other_seat} (5h 0%)"));
                } else if five_hour_spent(&r).is_none() {
                    // As for the moving seat, a five-hour meter can be absent from both readings, not disappear at proof.
                    let listed = self.listing_for(&ob).0.and_then(|l| l.readings.get(&*self.selected.borrow()))
                        .and_then(|r| r.as_ref().ok()).map(crate::agymeter::OrcaReading::to_reading);
                    if !listed.is_some_and(|l| five_hour_spent(&l).is_none()) {
                        return Err(format!("working co-resident {other_seat}: its 5-hour bucket did not read"));
                    }
                }
            }
            if !blocked.is_empty() {
                blocked.sort();
                return Err(format!("working co-resident(s) on the default home would have no room: {}", blocked.join(", ")));
            }
        }
        Ok(got)
    }
}

/// A fresh usage read can take long enough for another turn to start. Do not rely on the earlier idle verdict.
fn hold_after_proof(p: &Pass, seat: &str) -> Option<String> {
    p.invalidate_pass_reads();
    let why = match p.seams.working(seat) {
        Ok(reason) => reason?,
        Err(e) => format!("seat activity UNKNOWN ({e})"),
    };
    Some(format!("agy {seat}: hold after proof: {why}; no relaunch"))
}

/// What holds a CHOICE move, one no refusal asks: `hold_after_proof`, else helpers of the agent's own. They run
/// inside the agy process, so with no tool process it reads as at rest. Read from the one count (seatlive), less
/// those fleet started, which live outside; a count that does not read or is old holds too. A wall's move asks
/// `hold_after_proof` alone: refused, the helpers stop anyhow.
fn hold_choice(p: &Pass, seat: &str) -> Option<String> {
    hold_after_proof(p, seat).or_else(|| {
        let path = crate::reading::memo_path(&p.s.path(&p.root, "planner.slots_dir"), seat);
        let memo = crate::reading::memo_at(&path, p.num("planner.slots_memo_max_bytes") as u64).ok().flatten();
        let fresh = memo.filter(|m| p.now - m.at < p.num("stopguard.slots_memo_s"));
        let why = match fresh.and_then(|m| Some(m.running? - m.helpers)) {
            Some(n) if n <= 0 => return None,
            Some(n) => format!("{n} helpers of its own run"),
            None => "its helpers are UNKNOWN (no fresh count of them in stopguard-slots)".to_owned(),
        };
        Some(format!("agy {seat}: holds: {why}; no relaunch"))
    })
}

fn orca_seat_pass_with_snap(
    p: &mut Pass,
    o: &Orca,
    records: &[(String, Value)],
    seat: &str,
    rec: &Value,
) -> (Vec<String>, Option<super::rehearse::OrcaRehearsalSeat>) {
    let mut snap = None;
    let lines = orca_seat_pass(p, o, records, seat, rec, &mut snap);
    (lines, snap)
}

fn orca_seat_pass(
    p: &mut Pass,
    o: &Orca,
    records: &[(String, Value)],
    seat: &str,
    rec: &Value,
    snap: &mut Option<super::rehearse::OrcaRehearsalSeat>,
) -> Vec<String> {
    if let Some(e) = rec.get("error") {
        return vec![format!("agy {seat}: its record does not read ({e}): UNKNOWN, nothing switched")];
    }
    let Some(binary) = record_binary(&p.s, rec) else {
        return vec![format!("agy {seat}: its agent_cmd runs no agy: UNKNOWN, nothing switched")];
    };
    let Some(home) = record_home(&o.homes, &o.default_home, rec).cloned() else {
        return vec![format!("agy {seat}: its agent_cmd names a HOME that is no account in autoswitch.agy_accounts, so its login is UNKNOWN: nothing switched")];
    };
    let Some(active_id) = o.listing.active_id.as_deref() else {
        return vec![format!("agy {seat}: orca names no active antigravity account id: UNKNOWN, nothing switched")];
    };
    let Some(active) = o.listing.accounts.iter().find(|a| a.id == active_id).cloned() else {
        return vec![format!("agy {seat}: orca active account id {active_id} is not in the configured Orca account list: UNKNOWN, nothing switched")];
    };
    let held = p.get("agy")[seat].clone();
    let live = Live::read(p, &o.homes, seat, rec);
    let in_default = home == o.default_home;
    if held["recovery_pending"] == true {
        if held["same_home"] == true {
            // A stopped agy leaves its pane at a shell, which shows no quota banner: a clear pane says nothing of a seat
            // whose process is proved absent.
            if live.root.is_none() && live.why.is_none() {
                return vec![format!("agy {seat}: RED: recovery pending and no agy process of it runs: no automatic restart, it needs a hand relaunch")];
            }
            // Activity can settle the stop, but the shared store cannot establish which login started the process.
            let running = live.holds(&home, &held) && matches!(p.seams.working(seat), Ok(Some(_)));
            if running || matches!(p.wall_evidence(seat, rec), Ok(None)) {
                let mut entry = held;
                entry["recovery_pending"] = json!(false);
                entry["relaunch"] = json!("stop settled; login unproved");
                p.agy_save(seat, entry);
                return vec![format!("agy {seat}: stop settled; login unproved, no relaunch")];
            }
        } else if in_default && held["to"].as_str() == Some(&active.id) {
            return vec![still_pending(p, seat, held, &active.name, &home, &live)];
        } else if !in_default && held["home"].as_str() == Some(&home.name) {
            // A private home holds its own login whatever Orca selects, so the store its process holds proves the move.
            return vec![still_pending(p, seat, held, &home.name, &home, &live)];
        }
        return vec![format!("agy {seat}: RED: recovery pending; the process cannot prove the move, no automatic restart")];
    }
    if let Some(elsewhere) = live.account.as_ref().filter(|a| a.name != home.name) {
        return vec![format!("agy {seat}: its record names {} and its process still runs {}: which login to judge is UNKNOWN, nothing switched", home.name, elsewhere.name)];
    }
    let Live { account: runs_on, session: live_session, root: live_root, .. } = live;
    let session = live_session.clone().or_else(|| rec["session"].as_str().map(str::to_owned)).unwrap_or_default();
    let bucket = seat_bucket(&p.s, rec);
    let wlabel = week_label(&bucket);
    // A login's name and key to the choice (`pick`): the default home holds the one Orca has selected, a private home the one
    // its weekly reset names, else it is told by the home.
    let name_of = |p: &Pass, a: &Account, r: &Reading| {
        let login = if *a == o.default_home { Some(active.clone()) } else { o.login_of(p, r, &bucket).ok() };
        login.map_or_else(|| (a.name.clone(), a.name.clone()), |l| (l.name, l.id))
    };
    let choose = |p: &mut Pass, name: &str, key: &str, reading: &Reading| {
        let on = Side { home: &home, name, key };
        pick::pick(p, &o.homes, &pick::Seat { name: seat, rec, binary: &binary, bucket: &bucket, session: &session, runs: runs_on.as_ref() == Some(&home), on: &on, reading }, false, &name_of)
    };
    // The default home runs on the login Orca has selected; a private home on its own, whatever Orca selects.
    let orcas = if in_default { orca_reading(p, o, &active, &bucket).ok() } else { None };
    let read = match orcas {
        Some(r) => {
            p.note_read(seat, &active.name, None);
            Ok(r)
        }
        None => p.own_read(seat, &o.homes, &home, &binary, &bucket),
    };
    let (reading, stood_in) = match read {
        Ok(r) => (r, String::new()),
        Err(e) => match held_reading(p, Some(o), &home.name, &bucket) {
            Some((r, at)) => (r, held_note(p, &e, at)),
            None => {
                if let Some((rest_hold, _)) = standing_rest_hold(p, seat) {
                    return vec![format!("agy {seat} on {}: {rest_hold}", if in_default { &active.name } else { &home.name })];
                }
                match refused_reading(p, seat, rec, &home.name, &bucket) {
                    Some(r) => (r, format!("; it was refused at its limit and its read failed ({e}), so it counts as spent")),
                    None => {
                        *snap = Some(super::rehearse::OrcaRehearsalSeat {
                            seat: seat.to_owned(),
                            from_name: if in_default { active.name.clone() } else { home.name.clone() },
                            from_id: if in_default { active.id.clone() } else { home.name.clone() },
                            home: home.clone(),
                            reading: Err(e.clone()),
                        });
                        return vec![format!("agy {seat} on {}: {wlabel} UNKNOWN ({e}): nothing switched or rested", if in_default { &active.name } else { &home.name })];
                    }
                }
            }
        },
    };
    let active = if in_default { active.clone() } else {
        match o.login_of(p, &reading, &bucket) {
            Ok(login) => login,
            // The wall's move needs the Orca login; the choice goes by the homes' own readings, so it alone can leave here.
            Err(why) => {
                if let Some((rest_hold, _)) = standing_rest_hold(p, seat) {
                    return vec![format!("agy {seat} on {}: {wlabel} {} left -> {rest_hold}", home.name, pct(&reading))];
                }
                *snap = Some(super::rehearse::OrcaRehearsalSeat {
                    seat: seat.to_owned(),
                    from_name: home.name.clone(),
                    from_id: home.name.clone(),
                    home: home.clone(),
                    reading: Err(why.clone()),
                });
                let mut lines = vec![format!("agy {seat} on {}: {wlabel} {} left, but {why}: its login is UNKNOWN, nothing rested and no wall judged", home.name, pct(&reading))];
                lines.extend(choose(p, &home.name, &home.name, &reading).lines);
                return lines;
            }
        }
    };
    *snap = Some(super::rehearse::OrcaRehearsalSeat {
        seat: seat.to_owned(),
        from_name: active.name.clone(),
        from_id: active.id.clone(),
        home: home.clone(),
        reading: Ok(reading.clone()),
    });
    let floor = p.num("autoswitch.agy_weekly_floor");
    let gauge = format!("agy {seat} on {}: {wlabel} {} left, resets {} (5h {}){stood_in}", active.name, pct(&reading), rule::short(reading.resets_at),
                        reading.session_percent.map_or("?".into(), |s| format!("{:.0}%", 100.0 - s)));
    if let Some((rest_hold, is_pace)) = standing_rest_hold(p, seat) {
        let mut lines = vec![format!("{gauge} -> {rest_hold}")];
        if left(&reading) > floor && (is_pace || !p.agy_wall(seat, rec).0) {
            lines.extend(pace_named(p, seat, &active.name, Some(&active.id), Some(&own_of(&active.name, &reading, floor))));
        }
        return lines;
    }
    let (walled, hit_why) = p.agy_wall(seat, rec);
    let quiet_s = p.num("autoswitch.agy_wall_quiet_s");
    let wrote = walled.then(|| live_root.as_deref().zip(live_session.as_deref()).and_then(|(root, s)| store_written(root, s)))
        .flatten().map(|at| p.now - at).filter(|age| *age < quiet_s);
    let busy = match walled.then(|| p.seams.working(seat)) {
        Some(Err(e)) => return vec![format!("{gauge} -> hold: seat activity UNKNOWN ({e}); nothing switched or rested")],
        Some(Ok(why)) => why,
        None => None,
    };
    let working = busy.or_else(|| wrote.map(|age| format!("its conversation was written {}s ago (autoswitch.agy_wall_quiet_s {})", age.max(0.0) as i64,
                                                           rule::g(quiet_s))));
    let hit = walled && working.is_none();
    let hit_why = match working {
        Some(why) => format!("{hit_why} is not in force: {why}"),
        None => hit_why,
    };
    // agy reads its token once, at start, and the default home is shared: a seat walled there, which fleet did not start on
    // the login the home now holds (since that login was selected), runs on an earlier one. With room in the home, a
    // relaunch in place (`no_drain: true`, zero keys pressed) is its whole move.
    let active_first = active_first_seen(p, &active.id);
    let started_on_it = held["ok"] == true
        && held["to"].as_str() == Some(&active.id)
        && !session.is_empty()
        && held["session"].as_str() == Some(&session)
        && active_first.is_none_or(|since| held["at"].as_f64().is_some_and(|at| at >= since));
    if in_default && hit && !started_on_it && left(&reading) > floor && five_hour_spent(&reading) != Some(true) {
        match p.agy_usage(&o.homes, &home, &binary, &bucket) {
            Ok(now_in) if left(&now_in) > floor && five_hour_spent(&now_in) != Some(true) => {
                if let Some(hold) = hold_after_proof(p, seat) {
                    return vec![hold];
                }
                let from = Side { home: &home, name: "an earlier login of the default home", key: "" };
                let to = Side { home: &home, name: &active.name, key: &active.id };
                let mut lines = vec![format!("{gauge} -> WALLED ({hit_why}) while that login has room: it runs on an earlier one, so it is relaunched in place")];
                lines.extend(switch(p, &o.homes, seat, rec, &from, &to, &session, &Reading::default(), &now_in, &Cause::Wall, &|_| None));
                return lines;
            }
            Ok(_) => {}
            Err(e) if started_on_earlier(p, o, rec, &active.id).is_some() => {
                return vec![format!("{gauge} -> WALLED ({hit_why}) on an earlier login, but the default home did not read ({e}): hold, nothing switched or rested")];
            }
            Err(_) => {}
        }
    }
    let runs = runs_on.as_ref() == Some(&home);
    if let Some(earlier) = started_on_earlier(p, o, rec, &active.id).filter(|e| in_default && !hit && (!e.gap || (runs && !session.is_empty()))) {
        let was_r = earlier.was.as_ref().map(|w| orca_reading(p, o, w, &bucket));
        let was_name = earlier.was.as_ref().map_or("an earlier login of the default home", |w| w.name.as_str());
        let was_id = earlier.was.as_ref().map_or("", |w| w.id.as_str());
        let level = match &was_r {
            Some(Ok(r)) => format!("{wlabel} {} left, resets {}", pct(r), rule::short(r.resets_at)),
            Some(Err(e)) => format!("{wlabel} UNKNOWN ({e})"),
            None => format!("{wlabel} UNKNOWN (predates agy_selected)"),
        };
        let mut lines = vec![
            format!("agy {seat} on {was_name}: {level} -> hold: its process started on that login, and agy reads its login once, at start"),
        ];
        if let Some((was, r)) = earlier.was.as_ref().and_then(|w| {
            let r = was_r.as_ref().and_then(|g| g.as_ref().ok()).filter(|r| left(r) <= floor).cloned()
                .or_else(|| o.spent_until_reset(p, w, &bucket))?;
            Some((w, r))
        }) {
            lines.push(format!("agy {seat} choice: to {} at its next start: Orca has it selected since {}, {}; no turn is cut for it", active.name, rule::short(Some(earlier.since)),
                gauge.split_once(": ").map_or(gauge.as_str(), |(_, level)| level)));
            lines.extend(at_the_floor(p, o, records, &Floored { seat, rec, home: &home, session: &session, runs, on: was, reading: &r, bucket: &bucket }));
            return lines;
        }
        let active_has_room = left(&reading) > floor && five_hour_spent(&reading) != Some(true);
        let already_moved = held["ok"] == true
            && held["to"].as_str() == Some(&active.id)
            && !session.is_empty()
            && held["session"].as_str() == Some(&session)
            && held["at"].as_f64().is_some_and(|at| at >= earlier.since);
        if active_has_room && runs && !session.is_empty() && !already_moved && !super::resting(&p.root, seat, p.now) {
            let failed_recently = held["ok"] == false
                && held["to"].as_str() == Some(&active.id)
                && held["at"].as_f64().is_some_and(|t| p.now - t < AGY_PROOF_RETRY_S);
            if failed_recently {
                lines.push(format!("agy {seat} choice: to {} once quiet: previous move failed; waiting proof retry window", active.name));
            } else if p.dry {
                lines.push(format!("agy {seat} choice: WOULD move to {} once quiet: Orca has it selected since {}", active.name, rule::short(Some(earlier.since))));
            } else if let Some(hold) = hold_choice(p, seat) {
                lines.push(format!("agy {seat} choice: to {} once quiet: Orca has it selected since {}, {}; no turn is cut for it", active.name, rule::short(Some(earlier.since)),
                    gauge.split_once(": ").map_or(gauge.as_str(), |(_, level)| level)));
                lines.push(hold);
            } else {
                let from = Side { home: &home, name: was_name, key: was_id };
                let to = Side { home: &home, name: &active.name, key: &active.id };
                let was_reading = was_r.as_ref().and_then(|g| g.as_ref().ok()).cloned().unwrap_or_default();
                let cause = Cause::Choice { why: format!("Orca selected {} since {}", active.name, rule::short(Some(earlier.since))), finish: None };
                lines.push(format!("agy {seat} choice: to {} (quiet): Orca has it selected since {}", active.name, rule::short(Some(earlier.since))));
                lines.extend(switch(p, &o.homes, seat, rec, &from, &to, &session, &was_reading, &reading, &cause, &|_| None));
                return lines;
            }
        } else {
            lines.push(format!("agy {seat} choice: to {} at its next start: Orca has it selected since {}, {}; no turn is cut for it", active.name, rule::short(Some(earlier.since)),
                gauge.split_once(": ").map_or(gauge.as_str(), |(_, level)| level)));
        }
        if let Some(was) = &earlier.was {
            let own = was_r.as_ref().and_then(|g| g.as_ref().ok()).map(|r| own_of(&was.name, r, floor));
            lines.extend(pace_named(p, seat, &was.name, Some(&was.id), own.as_ref()));
        }
        return lines;
    }
    let mut lines = if left(&reading) > floor {
        if !hit {
            let mut lines = vec![format!("{gauge} -> hold{}", if walled { format!(" ({hit_why})") } else { String::new() })];
            let picked = choose(p, &active.name, &active.id, &reading);
            lines.extend(picked.lines);
            if !picked.acted {
                // A login with no private home is reached by Orca's selection alone, which only a wall turns.
                for a in o.listing.accounts.iter().filter(|a| in_default && a.id != active.id && o.homes.iter().find(|h| h.name == a.name).is_none_or(|h| *h == o.default_home)) {
                    let shared = shared_home_check(p, o, records, seat, &o.default_home, a);
                    if let Some(why) = shared.blocked_reason() {
                        lines.push(format!("agy {seat} choice: {} not taken, because {why}", a.name));
                    } else {
                        let mut line = pick::unhomed(p, seat, &active.name, &reading, &a.name, &orca_reading(p, o, a, &bucket));
                        if let Some(note) = shared.resting_note() {
                            line.push_str(&format!("; {note}"));
                        }
                        lines.push(line);
                    }
                }
                lines.extend(pace_named(p, seat, &active.name, Some(&active.id), Some(&own_of(&active.name, &reading, floor))));
            }
            return lines;
        }
        match five_hour_spent(&reading) {
            None => return vec![format!("{gauge} -> hold: walled with weekly left and its 5-hour bucket UNKNOWN ({hit_why}); no switch")],
            Some(false) => vec![format!("{gauge} -> WALLED with {} weekly left and its 5-hour bucket not spent ({hit_why}): it moves as at the floor", pct(&reading))],
            Some(true) => match reading.session_resets_at.zip(reading.resets_at) {
                Some((five, week)) if five >= week => vec![format!("{gauge} -> WALLED at its 5-hour wall ({hit_why}), which refills no sooner than its weekly \
reset: it moves as at the floor")],
                _ => return vec![format!("{gauge} -> hold: its 5-hour wall ({hit_why}); no switch: its weekly left is used once the 5-hour refills{}",
                                         reading.session_resets_at.map_or(String::new(), |at| format!(" at {}", rule::short(Some(at)))))],
            },
        }
    } else if !hit {
        let mut lines = vec![format!("{gauge} -> at the floor (autoswitch.agy_weekly_floor {}), no wall yet ({hit_why}): it works on until agy refuses", rule::g(floor))];
        lines.extend(at_the_floor(p, o, records, &Floored { seat, rec, home: &home, session: &session, runs: runs_on.as_ref() == Some(&home), on: &active, reading: &reading, bucket: &bucket }));
        return lines;
    } else {
        vec![format!("{gauge} -> WALLED at the floor (autoswitch.agy_weekly_floor {}; {hit_why})", rule::g(floor))]
    };

    let reset_s = crate::agymeter::AGY_SAME_ACCOUNT_RESET_S;
    let frac = crate::agymeter::AGY_SAME_ACCOUNT_FRACTION;
    let active_ident = crate::agymeter::identity_from_reading(&reading, Some(active.id.clone()));
    let from = Side { home: &home, name: &active.name, key: &active.id };
    let mut same_group = vec![active.name.clone()];
    let stranded = five_hour_spent(&reading) == Some(true);
    let roomier = |r: &Reading| stranded || left(r) > left(&reading);
    let mut seen: Vec<(OrcaAccount, Result<Reading, String>, SharedHomeCheck)> = Vec::new();
    let mut blocked_candidates: Vec<(OrcaAccount, Result<Reading, String>, SharedHomeCheck)> = Vec::new();
    let (mut target, mut waiting) = (None, Vec::new());

    for a in &o.listing.accounts {
        if a.name == active.name && a.id == active.id {
            continue;
        }
        if a.id == active.id {
            same_group.push(a.name.clone());
            continue;
        }
        let got = orca_reading(p, o, a, &bucket);
        let is_same = active_ident.as_ref().zip(
            got.as_ref().ok().and_then(|r| crate::agymeter::identity_from_reading(r, Some(a.id.clone())))
        ).is_some_and(|(l, r)| crate::agymeter::same_login(l, &r, reset_s, frac));
        if is_same {
            same_group.push(a.name.clone());
            continue;
        }
        let shared = shared_home_check(p, o, records, seat, &o.default_home, a);
        if shared.is_blocked() {
            blocked_candidates.push((a.clone(), got, shared));
            continue;
        }
        let room = got.as_ref().is_ok_and(|r| left(r) > floor && roomier(r) && five_hour_spent(r) == Some(false));
        let waits = o.waits(p, &a.id);
        seen.push((a.clone(), got, shared));
        if room && waits.is_none() {
            target = Some(seen.len() - 1);
            break;
        }
        waiting.extend(waits.filter(|_| room).map(|why| format!("agy {seat}: {} has room, but {why}: hold, nothing rested", a.name)));
    }
    if let Some(note) = crate::agymeter::same_account_note_at(&same_group, reading.resets_at) {
        lines.push(format!("  {note}"));
    }
    let unmeasured = seen.iter().position(|(_, g, _)| g.as_ref().is_ok_and(|r| left(r) > floor && roomier(r) && five_hour_spent(r).is_none()));
    for (a, got, _) in &seen {
        lines.push(format!("  {}: {}", a.name, got.as_ref().map_or_else(|e| format!("UNKNOWN ({e})"), |r| format!("{wlabel} {} left, resets {} (5h {})", pct(r),
            rule::short(r.resets_at), r.session_percent.map_or("UNKNOWN".into(), |s| format!("{:.0}%", 100.0 - s))))));
    }
    for (a, got, shared) in &blocked_candidates {
        lines.push(format!("  {}: {}", a.name, got.as_ref().map_or_else(|e| format!("UNKNOWN ({e})"), |r| format!("{wlabel} {} left, resets {} (5h {})", pct(r),
            rule::short(r.resets_at), r.session_percent.map_or("UNKNOWN".into(), |s| format!("{:.0}%", 100.0 - s))))));
        if let Some(why) = shared.blocked_reason() {
            lines.push(format!("agy {seat} choice: {} not taken, because {why}", a.name));
        }
    }
    if let Some(i) = target {
        let (to, onto) = (seen[i].0.clone(), seen[i].1.clone().unwrap_or_default());
        if let Some(note) = seen[i].2.resting_note() {
            lines.push(format!("agy {seat}: {}: {note}", to.name));
        }
        lines.extend(orca_switch(p, o, records, seat, rec, &from, &to, &session, std::slice::from_ref(&reading), Some(&onto), &bucket));
        return lines;
    }
    // No fresh reading has room. A login Orca last read before a weekly reset that has passed has refilled unread: one is
    // proved a pass, never one whose last proof failed inside the proof retry window.
    let known: Vec<Reading> = std::iter::once(&reading).chain(seen.iter().filter_map(|(_, g, _)| g.as_ref().ok())).cloned().collect();
    for (a, _, shared) in seen.iter().filter(|(_, g, _)| g.is_err()) {
        let Some(reset) = o.refilled(p, a, &bucket) else { continue };
        if let Some(why) = o.waits(p, &a.id) {
            lines.push(format!("  {}: its weekly reset passed at {}, but {why}", a.name, rule::short(Some(reset))));
            continue;
        }
        lines.push(format!("  {}: its weekly reset passed at {}, after Orca last read it: to prove by selecting it", a.name, rule::short(Some(reset))));
        if let Some(note) = shared.resting_note() {
            lines.push(format!("agy {seat}: {}: {note}", a.name));
        }
        lines.extend(orca_switch(p, o, records, seat, rec, &from, a, &session, &known, None, &bucket));
        return lines;
    }
    if !waiting.is_empty() {
        lines.append(&mut waiting);
        return lines;
    }
    let unknown: Vec<&str> = seen.iter().filter(|(_, g, _)| g.is_err()).map(|(a, _, _)| a.name.as_str()).collect();
    if !unknown.is_empty() {
        lines.push(format!("agy {seat}: {} UNKNOWN, so nothing switched and nothing rested (never on a guess)", unknown.join(", ")));
        return lines;
    }
    if let Some(why) = unmeasured.and_then(|i| o.waits(p, &seen[i].0.id)) {
        lines.push(format!("agy {seat}: {} has weekly room, but {why}: hold, nothing rested", unmeasured.map_or("", |i| &seen[i].0.name)));
        return lines;
    }
    if let Some(i) = unmeasured {
        lines.push(format!("agy {seat}: no account measured 5-hour room; {} has weekly room and its 5-hour bucket UNKNOWN, so it is taken", seen[i].0.name));
        let (to, onto) = (seen[i].0.clone(), seen[i].1.clone().unwrap_or_default());
        if let Some(note) = seen[i].2.resting_note() {
            lines.push(format!("agy {seat}: {}: {note}", to.name));
        }
        lines.extend(orca_switch(p, o, records, seat, rec, &from, &to, &session, std::slice::from_ref(&reading), Some(&onto), &bucket));
        return lines;
    }
    let five_walled: Vec<&str> = seen.iter().filter(|(_, g, _)| g.as_ref().is_ok_and(|r| left(r) > floor && roomier(r) && five_hour_spent(r) == Some(true)))
        .map(|(a, _, _)| a.name.as_str()).collect();
    if !five_walled.is_empty() {
        lines.push(format!("agy {seat}: {} {} weekly left but {} 5-hour wall: hold, nothing rested; the pass after it refills switches",
            five_walled.join(", "), if five_walled.len() == 1 { "has" } else { "have" }, if five_walled.len() == 1 { "is at its" } else { "are at their" }));
        return lines;
    }
    let less: Vec<String> = seen.iter().filter_map(|(a, g, _)| g.as_ref().ok().filter(|r| left(r) > floor).map(|r| format!("{} ({})", a.name, pct(r)))).collect();
    if !less.is_empty() {
        lines.push(format!("agy {seat}: {} {} no more weekly room than {}'s {}: hold, nothing moved and nothing rested (a move never lands on less room)",
            less.join(", "), if less.len() == 1 { "has" } else { "have" }, active.name, pct(&reading)));
        return lines;
    }
    let Some(until) = std::iter::once(&reading)
        .chain(seen.iter().filter_map(|(_, g, _)| g.as_ref().ok()))
        .filter_map(|r| r.resets_at)
        .chain(blocked_candidates.iter().filter_map(|(_, _, sh)| sh.earliest_reset()))
        .reduce(f64::min)
    else {
        lines.push(format!("agy {seat}: every account is at the floor and none names a reset: nothing rested"));
        return lines;
    };
    let why = if !blocked_candidates.is_empty() {
        let reasons: Vec<String> = blocked_candidates
            .iter()
            .filter_map(|(a, _, sh)| sh.blocked_reason().map(|r| format!("{} not taken, because {r}", a.name)))
            .collect();
        format!("{} is walled ({} left) and no other agy account can be taken ({}); the earliest reset is {}",
            active.name, pct(&reading), reasons.join("; "), rule::short(Some(until)))
    } else if left(&reading) > floor {
        format!("{} is walled with {} weekly left and every other agy account is at its weekly floor; the earliest reset is {}", active.name, pct(&reading), rule::short(Some(until)))
    } else {
        format!("every agy account is at its weekly floor; the earliest reset is {}", rule::short(Some(until)))
    };
    if held["rested_until"].as_f64() == Some(until) {
        lines.push(format!("agy {seat}: {why}; resting until then (recorded: {})", held["rest"].as_str().unwrap_or_default()));
    } else if p.dry {
        lines.push(format!("agy {seat}: {why}: WOULD rest it until then"));
    } else {
        let detail = p.seams.park(seat, until, &why, false).unwrap_or_else(|e| format!("park REFUSED ({e})"));
        p.invalidate_pass_reads();
        let mut entry = held.as_object().cloned().unwrap_or_default();
        entry.extend([("rested_until".into(), json!(until)), ("rested_at".into(), json!(p.now)), ("rest".into(), json!(detail))]);
        p.agy_save(seat, Value::Object(entry));
        p.say(&format!("fleet-autoswitch: {seat}: {why}; it rests until then ({detail})."));
        lines.push(format!("agy {seat}: {why}: rest {detail}"));
    }
    lines
}

/// Move a seat onto the Orca login `to`: Orca selects it, and the seat runs in the default home the selection governs, its
/// recipe moved there by `switch` where it names a private one. `onto` is the target's own fresh reading; None is a login
/// nobody can read until it is selected, proved first. `known` is every login read this pass, the seat's own first. Whatever
/// fails puts the selection back, but a relaunch whose process is UNKNOWN.
#[allow(clippy::too_many_arguments)]
fn orca_switch(
    p: &mut Pass,
    o: &Orca,
    records: &[(String, Value)],
    seat: &str,
    rec: &Value,
    from: &Side,
    to: &OrcaAccount,
    session: &str,
    known: &[Reading],
    onto: Option<&Reading>,
    bucket: &str,
) -> Vec<String> {
    let was = known.first().cloned().unwrap_or_default();
    let target = Side { home: &o.default_home, name: &to.name, key: &to.id };
    // What would refuse the move after a selection is asked before one.
    if let Some(why) = o.refuses(p, from.home, rec, session, &was, bucket, from.key) {
        return vec![format!("agy {seat}: switch to {} REFUSED: {why}; nothing selected", to.name)];
    }
    let before = o.selected.borrow().clone();
    let select = format!("`orca account select --agent antigravity --account {}`", to.id);
    if p.dry {
        let mut lines = match onto {
            None => vec![format!("agy {seat}: WOULD prove {} ({select}, then the default home read fresh) and, unless it reads another login with weekly and 5-hour \
room, put the selection back on {before}; proven:", to.name)],
            Some(_) if before != to.id => vec![format!("agy {seat}: WOULD select Orca antigravity account {} ({}) via {select}", to.id, to.name)],
            Some(_) => vec![],
        };
        lines.extend(switch(p, &o.homes, seat, rec, from, &target, session, &was, onto.unwrap_or(&Reading::default()), &Cause::Wall, &|_| None));
        return lines;
    }
    let mut lines = Vec::new();
    let onto = match o.take(p, seat, &record_binary(&p.s, rec).unwrap_or_default(), to, known, onto, bucket, records) {
        Ok((r, said)) => {
            lines.push(said);
            r
        }
        Err(said) => return said,
    };
    if let Some(hold) = hold_after_proof(p, seat) {
        lines.push(hold);
        lines.extend(o.restore(p, &before));
    } else {
        lines.extend(switch(p, &o.homes, seat, rec, from, &target, session, &was, &onto, &Cause::Wall, &|p| o.restore(p, &before)));
    }
    if before != to.id && *o.selected.borrow() == before {
        // A refusal that stands would otherwise turn Orca's selection there and back every pass.
        o.wait_to_prove(p, &to.id, NOT_MOVED);
    } else if before != to.id {
        note_selection(p, &to.id);
    }
    lines
}

/// Why a proven login waits: the move onto it was refused or did not start.
const NOT_MOVED: &str = "it was proven, and the seat did not move";

/// A seat at its weekly floor and at no wall: where its record runs it, whether its own process was read there, and the login
/// it runs on with that login's reading.
struct Floored<'a> {
    seat: &'a str,
    rec: &'a Value,
    home: &'a Account,
    session: &'a str,
    runs: bool,
    on: &'a OrcaAccount,
    reading: &'a Reading,
    bucket: &'a str,
}

/// A login a seat at its floor would move to: its reading, or none where only its passed weekly reset speaks for it,
/// why, and an optional note if any resting co-resident would wake onto an empty part there.
pub(super) type Roomy<'a> = (&'a OrcaAccount, Option<Reading>, String, Option<String>);

/// The one choice of another login for a seat on login `on`, as the floor's move and its daily rehearsal both make it: the
/// login, the ones that are UNKNOWN, every reading known by login, and any skipped due to working shared-home co-residents.
/// It selects and starts nothing.
#[allow(clippy::type_complexity)]
pub(super) fn roomy_login<'a>(
    p: &Pass,
    o: &'a Orca,
    records: &[(String, Value)],
    seat: &str,
    on: &'a str,
    reading: &Reading,
    bucket: &str,
) -> (Option<Roomy<'a>>, Vec<String>, Vec<(&'a str, Reading)>, Vec<(String, String)>) {
    let floor = p.num("autoswitch.agy_weekly_floor");
    let (mut unread, mut known, mut blocked) = (Vec::new(), vec![(on, reading.clone())], Vec::new());
    let mut ready: Option<Roomy> = None;
    for a in o.listing.accounts.iter().filter(|a| a.id != on) {
        let got = orca_reading(p, o, a, bucket);
        if let Ok(r) = &got {
            if p.one_login(weekly_identity(reading), weekly_identity(r)) {
                continue;
            }
            known.push((&a.id, r.clone()));
        }
        let why = match &got {
            Ok(r) if left(r) <= floor || five_hour_spent(r) == Some(true) => continue,
            Ok(r) if five_hour_spent(r).is_none() && *o.selected.borrow() != a.id => {
                unread.push(format!("{} has {} weekly left and its 5-hour bucket UNKNOWN", a.name, pct(r)));
                continue;
            }
            Ok(r) => format!("it reads {} {} left", week_label(bucket), pct(r)),
            Err(e) => match o.refilled(p, a, bucket) {
                Some(reset) => format!("its weekly reset passed at {}, after Orca last read it", rule::short(Some(reset))),
                None if o.spent_until_reset(p, a, bucket).is_some() => continue,
                None => {
                    unread.push(format!("{} UNKNOWN ({e})", a.name));
                    continue;
                }
            },
        };
        let shared = shared_home_check(p, o, records, seat, &o.default_home, a);
        if let Some(reason) = shared.blocked_reason() {
            blocked.push((a.name.clone(), reason));
            continue;
        }
        if let Some(waits) = o.waits(p, &a.id) {
            unread.push(format!("{} UNKNOWN: {why}, but {waits}", a.name));
        } else if ready.as_ref().is_none_or(|(_, had, _, _)| had.is_none() && got.is_ok()) {
            ready = Some((a, got.ok(), why, shared.resting_note()));
        }
    }
    (ready, unread, known, blocked)
}

/// At the floor and at no wall: another login with room, or one refilled since Orca last read it, is selected and read at
/// once, stays selected when it proves room, and takes the seat at its next rest. Until then the seat works on and drains
/// (super::drain). A login that did not read is not one at its floor: it is said, tried again as `agy_proof` allows, and with
/// no move lined up the seat's lanes are not cut.
fn at_the_floor(p: &mut Pass, o: &Orca, records: &[(String, Value)], at: &Floored) -> Vec<String> {
    let (seat, floor) = (at.seat, p.num("autoswitch.agy_weekly_floor"));
    let (ready, mut unread, mut known, blocked) = roomy_login(p, o, records, seat, &at.on.id, at.reading, at.bucket);
    let mut lines = Vec::new();
    for (name, reason) in &blocked {
        lines.push(format!("agy {seat} choice: {name} not taken, because {reason}"));
    }
    // The next cut: the wall's own move, or the one owed now; none while the only other logins are UNKNOWN or blocked.
    let mut cut = (ready.is_some() || (unread.is_empty() && blocked.is_empty())).then(|| at_floor_cut(&at.on.name, at.reading, floor, p.now));
    if let Some((to, listed, why, resting_note)) = ready {
        known.retain(|(id, _)| *id != to.id);
        let known: Vec<Reading> = known.into_iter().map(|(_, r)| r).collect();
        if let Some(note) = resting_note {
            lines.push(format!("agy {seat}: {}: {note}", to.name));
        }
        match floor_move(p, o, records, at, to, &known, listed.as_ref(), &why, &mut lines) {
            FloorMove::Asked => return lines,
            FloorMove::Held => {}
            FloorMove::Owed => cut = Some(super::drain::Cause {
                at: p.now,
                why: format!("account {} is at its weekly floor ({} left) and {} has room: autoswitch moves it there at its next rest, a relaunch \
that stops this process", at.on.name, pct(at.reading), to.name),
                pool: None,
            }),
            FloorMove::Unproven => {
                cut = None;
                unread.push(format!("{} UNKNOWN: its proof failed; tried again after proof retry window {}s", to.name, rule::g(AGY_PROOF_RETRY_S)));
            }
        }
    }
    if cut.is_none() && !unread.is_empty() {
        lines.push(format!("agy {seat}: {}. UNKNOWN is not full: no move is lined up, and its lanes are not cut for it", unread.join("; ")));
    }
    lines.extend(super::drain::judge(p, "agy", seat, cut));
    lines
}

/// What one pass did for a seat at its floor towards another login.
enum FloorMove {
    /// The relaunch was asked for.
    Asked,
    /// The login is proven and selected; the seat goes at its next rest.
    Owed,
    /// The login did not prove room.
    Unproven,
    /// Nothing was asked: a dry run, a resting seat, or a move that cannot be made.
    Held,
}

/// Select and read `to` at once, whatever the seat does (a running agy keeps the login it started on), and move the seat
/// there if it is at rest. A login selected already is read again only for the move itself.
#[allow(clippy::too_many_arguments)]
fn floor_move(
    p: &mut Pass,
    o: &Orca,
    records: &[(String, Value)],
    at: &Floored,
    to: &OrcaAccount,
    known: &[Reading],
    listed: Option<&Reading>,
    why: &str,
    lines: &mut Vec<String>,
) -> FloorMove {
    let seat = at.seat;
    if super::resting(&p.root, seat, p.now) {
        lines.push(format!("agy {seat}: {}: {why}; the seat rests or is archived, so nothing is selected for it", to.name));
        return FloorMove::Held;
    }
    if let Some(no) = o.refuses(p, at.home, at.rec, at.session, at.reading, at.bucket, &at.on.id) {
        lines.push(format!("agy {seat}: move to {} REFUSED: {no}; nothing selected", to.name));
        return FloorMove::Held;
    }
    let there = *o.selected.borrow() == to.id;
    let held_prev = p.get("agy")[seat].clone();
    if held_prev["ok"] == false
        && held_prev["to"].as_str() == Some(&to.id)
        && held_prev["at"].as_f64().is_some_and(|t| p.now - t < AGY_PROOF_RETRY_S)
    {
        lines.push(format!(
            "agy {seat} choice: to {} once quiet: previous move failed; waiting proof retry window ({}s)",
            to.name,
            rule::g(AGY_PROOF_RETRY_S)
        ));
        return FloorMove::Held;
    }
    if p.dry {
        lines.push(format!("agy {seat}: {}: {why}: WOULD {}read the default home and, with weekly and 5-hour room there, move the seat at its next rest", to.name,
            if there { "" } else { "select it, " }));
        return FloorMove::Held;
    }
    let busy = |p: &Pass| {
        if !at.runs || at.session.is_empty() {
            return Some(format!("agy {seat}: no process of it is read on its record's home and conversation; no relaunch"));
        }
        // Its own relaunch may be under way still.
        let held = &p.get("agy")[seat];
        let asked = held["at"].as_f64().filter(|t| held["ok"] == true && held["to"].as_str() == Some(&to.id) && p.now - t < p.num("autoswitch.agy_settle_s"));
        asked.map(|t| format!("agy {seat}: its move there was asked at {} (autoswitch.agy_settle_s {})", rule::short(Some(t)), rule::g(p.num("autoswitch.agy_settle_s"))))
            .or_else(|| hold_choice(p, seat))
    };
    let owed = format!("agy {seat} choice: to {} at its next rest: {why}, and {} is at its weekly floor; no turn is cut for it", to.name, at.on.name);
    if let Some(hold) = there.then(|| busy(p)).flatten() {
        lines.extend([owed, hold]);
        return FloorMove::Owed;
    }
    let binary = record_binary(&p.s, at.rec).unwrap_or_default();
    let onto = match o.take(p, seat, &binary, to, known, listed, at.bucket, records) {
        Ok((r, said)) => {
            lines.push(said);
            r
        }
        Err(said) => {
            lines.push(format!("  {}: {why}", to.name));
            lines.extend(said);
            return FloorMove::Unproven;
        }
    };
    note_selection(p, &to.id);
    if let Some(hold) = busy(p) {
        lines.extend([owed, hold]);
        return FloorMove::Owed;
    }
    let (from, target) = (Side { home: at.home, name: &at.on.name, key: &at.on.id }, Side { home: &o.default_home, name: &to.name, key: &to.id });
    let cause = Cause::Choice { why: format!("{why}, and {} is at its weekly floor", at.on.name), finish: None };
    lines.extend(switch(p, &o.homes, seat, at.rec, &from, &target, at.session, at.reading, &onto, &cause, &|_| None));
    FloorMove::Asked
}

/// What duty 2 reads of the seat's own process: the registry account whose store it holds, its conversation and store
/// root, and why the read did not answer.
struct Live {
    account: Option<Account>,
    session: Option<String>,
    why: Option<String>,
    root: Option<String>,
}

impl Live {
    fn holds(&self, home: &Account, held: &Value) -> bool {
        self.account.as_ref() == Some(home) && self.session.as_deref().is_some_and(|s| !s.is_empty() && held["session"] == s)
    }

    fn read(p: &Pass, accts: &[Account], seat: &str, rec: &Value) -> Live {
        let (found, why) = match p.seams.agy_live(seat, rec) {
            Ok(found) => (found, None),
            Err(e) => (None, Some(e)),
        };
        let (root, session) = found.unzip();
        let account = root.as_ref().and_then(|root| accts.iter().find(|a| norm(&p.data_dir(a).display().to_string()) == norm(root)).cloned());
        Live { account, session, why, root }
    }
}

/// A relaunch left unproved after a queued stop (`recover`'s Pending), on a later pass: closed once the seat's process is
/// read on the target home with the same conversation, else left alone.
fn still_pending(p: &mut Pass, seat: &str, held: Value, name: &str, home: &Account, live: &Live) -> String {
    if live.holds(home, &held) {
        let mut entry = held;
        entry["ok"] = json!(true);
        entry["recovery_pending"] = json!(false);
        entry["relaunch"] = json!("a later read proved the target process holds the same conversation");
        p.agy_save(seat, entry);
        return format!("agy {seat}: later read proved the relaunch onto {name} holds the same conversation");
    }
    // This pass has no custody of the original recipe CAS or stop. A later absence is not a new switch's go-ahead.
    format!("agy {seat}: RED: recovery onto {name} still pending after a queued stop; no recipe change or restart without switch custody")
}

/// Cached reading for `acct` and `bucket` from `.state/agy-usage.json` when the record and row are fresh
/// (`0 <= now - at <= 1200s`), carry no error `why`, match `bucket` (via `agymeter::bucket_doc`),
/// and hold a valid `remaining` fraction. For `"3p-weekly"`, enriches `five_hour` from sibling `"3p-5h"` when omitted.
pub(super) fn cached_reading(p: &Pass, acct: &str, bucket: &str) -> Option<(Reading, f64)> {
    let max_age = 1200.0;
    let doc = crate::agymeter::load(&p.root, &p.s).ok().flatten()?;
    let sub = crate::agymeter::bucket_doc(&doc, bucket)?;
    let at = sub["at"].as_f64().filter(|f| f.is_finite())?;
    if !(0.0..=max_age).contains(&(p.now - at)) {
        return None;
    }
    let row = sub["accounts"]
        .as_array()?
        .iter()
        .find(|r| r["name"].as_str() == Some(acct))?;
    // A row carried for a home that holds another account's login says nothing of what that home runs on.
    if row["why"].as_str().is_some_and(|w| !w.is_empty()) || row["source"].as_str().is_some_and(crate::agymeter::is_shared_home) {
        return None;
    }
    let read_at = crate::agymeter::read_at(row, sub)?;
    if !(0.0..=max_age).contains(&(p.now - read_at)) {
        return None;
    }
    let rem = row["remaining"].as_f64().filter(|f| f.is_finite() && (0.0..=1.0).contains(f))?;
    let resets_at = row["resets_at"].as_f64().filter(|f| f.is_finite());
    let mut five_hour = row["five_hour"].as_f64().filter(|f| f.is_finite() && (0.0..=1.0).contains(f));
    let mut session_resets_at = row["five_resets_at"].as_f64().filter(|f| f.is_finite());
    if five_hour.is_none() && bucket == crate::agymeter::THIRD_PARTY_WEEKLY_BUCKET {
        if let Some(five_sub) = crate::agymeter::bucket_doc(&doc, crate::agymeter::THIRD_PARTY_FIVE_HOUR_BUCKET) {
            if let Some(frow) = five_sub["accounts"].as_array().and_then(|a| a.iter().find(|r| r["name"].as_str() == Some(acct))) {
                if frow["why"].as_str().is_none_or(str::is_empty)
                    && !frow["source"].as_str().is_some_and(crate::agymeter::is_shared_home)
                    && crate::agymeter::read_at(frow, five_sub).is_some_and(|t| (0.0..=max_age).contains(&(p.now - t)))
                {
                    five_hour = frow["remaining"].as_f64().filter(|f| f.is_finite() && (0.0..=1.0).contains(f));
                    session_resets_at = session_resets_at.or_else(|| frow["resets_at"].as_f64().filter(|f| f.is_finite()));
                }
            }
        }
    }
    Some((Reading {
        percent: Some(100.0 * (1.0 - rem)),
        remaining: Some(rem),
        resets_at,
        session_percent: five_hour.map(|f| 100.0 * (1.0 - f)),
        session_resets_at,
        ..Reading::default()
    }, read_at))
}

/// What stands in for a read of `home` that failed: the newest reading inside 1200s that the usage meter's record
/// or the pane host's listing holds of the account of its name. Never a proof of which login a home holds: that
/// stays a read of it.
fn held_reading(p: &Pass, host: Option<&Orca>, home: &str, bucket: &str) -> Option<(Reading, f64)> {
    let record = crate::agymeter::load(&p.root, &p.s).ok().flatten();
    let carried = record
        .as_ref()
        .and_then(|d| crate::agymeter::bucket_doc(d, bucket))
        .and_then(|d| d["accounts"].as_array())
        .into_iter()
        .flatten()
        .any(|r| r["name"] == home && r["source"].as_str().is_some_and(crate::agymeter::is_shared_home));
    if carried {
        return None;
    }
    let hosted = host.and_then(|o| {
        let a = o.listing.accounts.iter().find(|a| a.name == home)?;
        let at = o.listing_for(bucket).0?.readings.get(&a.id)?.as_ref().ok()?.updated_at?;
        orca_reading(p, o, a, bucket).ok().map(|r| (r, at))
    });
    cached_reading(p, home, bucket).into_iter().chain(hosted).max_by(|a, b| a.1.total_cmp(&b.1))
}

fn refused_reading(p: &Pass, seat: &str, rec: &Value, home: &str, bucket: &str) -> Option<Reading> {
    if !p.agy_wall(seat, rec).0 || !matches!(p.seams.working(seat), Ok(None)) {
        return None;
    }
    let doc = crate::agymeter::load(&p.root, &p.s).ok().flatten()?;
    let sub = crate::agymeter::bucket_doc(&doc, bucket)?;
    let row = sub["accounts"].as_array()?.iter()
        .find(|r| r["name"] == home && !r["source"].as_str().is_some_and(crate::agymeter::is_shared_home))?;
    let resets_at = row["resets_at"].as_f64().filter(|at| *at > p.now)?;
    Some(Reading { percent: Some(100.0), remaining: Some(0.0), resets_at: Some(resets_at), ..Reading::default() })
}

/// The words a gauge line adds when it stands on a held reading.
fn held_note(p: &Pass, why: &str, at: f64) -> String {
    format!("; its own read failed ({why}), so this is the held reading {}s old", (p.now - at).max(0.0) as i64)
}

/// Tell the keeper, once a stretch, of each seat whose account the pass has not read for usageread.stale_alarm_s: the
/// bound and the one-line way of the unread Claude accounts. A held reading does not end the stretch: a move is proved by
/// a read.
fn tell_unread(p: &mut Pass) -> Vec<String> {
    let bound = 2700.0_f64;
    let mut doc = p.get("agy_unread").as_object().cloned().unwrap_or_default();
    let mut lines = Vec::new();
    for (seat, e) in doc.iter_mut() {
        let since = e["since"].as_f64().unwrap_or(p.now);
        if e["told"] == true || p.now - since < bound || crate::autoswitch::resting(&p.root, seat, p.now) {
            continue;
        }
        if p.dry {
            lines.push(format!("agy {seat}: WOULD tell the keeper its account has not read since {}", rule::short(Some(since))));
            continue;
        }
        let keeper = fleetd_seats::realms::keeper_of(&p.root, None, &["autoswitch", fleetd_seats::here!()])
            .or_else(|| Some(p.s.text("seats.integrator_seat")).filter(|l| !l.trim().is_empty()));
        let body = format!("fleet-autoswitch: {seat}'s agy account {} has not read since {} ({}): the switch goes by held readings while \
one is fresh and can prove no move until a read works.", e["account"].as_str().unwrap_or("?"), rule::short(Some(since)), e["why"].as_str().unwrap_or("?"));
        let told = p.page_to(Ok(keeper), &body, &format!("autoswitch/agy-unread/{seat}/{}", since as i64));
        e["told"] = json!(!told.contains("failed"));
        lines.push(format!("agy {seat}: unread past usageread.stale_alarm_s; {told}"));
    }
    p.set("agy_unread", Value::Object(doc));
    lines
}

fn seat_pass(p: &mut Pass, accts: &[Account], seat: &str, rec: &Value) -> Vec<String> {
    if let Some(e) = rec.get("error") {
        return vec![format!("agy {seat}: its record does not read ({e}): UNKNOWN, nothing switched")];
    }
    let cmd = rec["agent_cmd"].as_str().unwrap_or_default();
    let (Some(active), Some(binary)) = (account_of(accts, cmd).cloned(), record_binary(&p.s, rec)) else {
        return vec![format!("agy {seat}: its agent_cmd names no account in autoswitch.agy_accounts or runs no agy: UNKNOWN, nothing switched")];
    };
    let held = p.get("agy")[seat].clone();
    let live = Live::read(p, accts, seat, rec);
    if held["recovery_pending"] == true && held["to"].as_str() == Some(&active.name) {
        return vec![still_pending(p, seat, held, &active.name, &active, &live)];
    }
    let Live { account: running, session: live_session, why: live_why, root: live_root } = live;
    let session = live_session.clone().or_else(|| rec["session"].as_str().map(str::to_owned)).unwrap_or_default();
    let bucket = seat_bucket(&p.s, rec);
    let wlabel = week_label(&bucket);
    let on = Side::of(&active);
    // The seat stands at no wall: the choice between the homes, else the pace of the login it stays on.
    let stands = |p: &mut Pass, reading: &Reading| {
        let at = pick::Seat { name: seat, rec, binary: &binary, bucket: &bucket, session: &session, runs: running.as_ref() == Some(&active), on: &on, reading };
        let mut picked = pick::pick(p, accts, &at, true, &|_, a, _| (a.name.clone(), a.name.clone()));
        if !picked.acted {
            picked.lines.extend(pace_named(p, seat, &active.name, None, Some(&own_of(&active.name, reading, p.num("autoswitch.agy_weekly_floor")))));
        }
        picked.lines
    };
    let (settle, age) = (p.num("autoswitch.agy_settle_s"), p.now - held["at"].as_f64().unwrap_or_default());
    let elsewhere = running.as_ref().is_some_and(|r| r.name != active.name);
    if held["to"].as_str() == Some(&active.name) && (live_why.is_some() || elsewhere) {
        let observed = running.as_ref().map_or_else(|| "its process observation is UNKNOWN".into(), |r| format!("its process still runs {}", r.name));
        if age < settle {
            return vec![format!("agy {seat}: relaunch onto {} pending (asked {}s ago; autoswitch.agy_settle_s {}s); {observed}", active.name, age as i64, settle as i64)];
        }
        return vec![format!("agy {seat}: relaunch retry REFUSED: its record names {} and {observed}; a retry needs custody of the old process, which \
fleet 0.1 does not carry: relaunch it by hand; old pane left alone", active.name)];
    }
    if elsewhere {
        return vec![format!("agy {seat}: relaunch retry REFUSED: no switch custody for this old process and conversation; old pane left alone")];
    }
    let floor = p.num("autoswitch.agy_weekly_floor");
    let wall_check = |p: &Pass| {
        let (walled, hit_why) = p.agy_wall(seat, rec);
        let quiet_s = p.num("autoswitch.agy_wall_quiet_s");
        let wrote = walled
            .then(|| live_root.as_deref().zip(live_session.as_deref()).and_then(|(root, s)| store_written(root, s)))
            .flatten()
            .map(|at| p.now - at)
            .filter(|age| *age < quiet_s);
        let busy = walled.then(|| p.seams.working(seat)).and_then(Result::ok).flatten();
        let working = busy.or_else(|| {
            wrote.map(|age| {
                format!(
                    "its conversation was written {}s ago (autoswitch.agy_wall_quiet_s {})",
                    age.max(0.0) as i64,
                    rule::g(quiet_s)
                )
            })
        });
        let hit = walled && working.is_none();
        let hit_why = match working {
            Some(why) => format!("{hit_why} is not in force: {why}"),
            None => hit_why,
        };
        (walled, hit, hit_why)
    };
    let mut cached_wall = None;
    if let Some(cached) = cached_reading(p, &active.name, &bucket).map(|c| c.0).filter(|r| left(r) > floor) {
        p.note_read(seat, &active.name, None);
        let gauge = format!(
            "agy {seat} on {}: {wlabel} {} left, resets {} (5h {})",
            active.name,
            pct(&cached),
            rule::short(cached.resets_at),
            cached.session_percent.map_or("?".into(), |s| format!("{:.0}%", 100.0 - s))
        );
        if let Some((rest_hold, is_pace)) = standing_rest_hold(p, seat) {
            let mut lines = vec![format!("{gauge} -> {rest_hold}")];
            if is_pace || !p.agy_wall(seat, rec).0 {
                lines.extend(pace_named(p, seat, &active.name, None, Some(&own_of(&active.name, &cached, floor))));
            }
            return lines;
        }
        let (walled, hit, hit_why) = wall_check(p);
        if !hit {
            let mut lines = vec![format!("{gauge} -> hold{}", if walled { format!(" ({hit_why})") } else { String::new() })];
            lines.extend(stands(p, &cached));
            return lines;
        }
        cached_wall = Some((walled, hit, hit_why));
    }
    let (reading, stood_in) = match p.own_read(seat, accts, &active, &binary, &bucket) {
        Ok(r) => (r, String::new()),
        Err(e) => match held_reading(p, None, &active.name, &bucket) {
            Some((r, at)) => (r, held_note(p, &e, at)),
            None => {
                if let Some((rest_hold, _)) = standing_rest_hold(p, seat) {
                    return vec![format!("agy {seat} on {}: {rest_hold}", active.name)];
                }
                return vec![format!("agy {seat} on {}: {wlabel} UNKNOWN ({e}): nothing switched or rested", active.name)];
            }
        },
    };
    let gauge = format!("agy {seat} on {}: {wlabel} {} left, resets {} (5h {}){stood_in}", active.name, pct(&reading), rule::short(reading.resets_at),
                        reading.session_percent.map_or("?".into(), |s| format!("{:.0}%", 100.0 - s)));
    if let Some((rest_hold, is_pace)) = standing_rest_hold(p, seat) {
        let mut lines = vec![format!("{gauge} -> {rest_hold}")];
        if left(&reading) > floor && (is_pace || !p.agy_wall(seat, rec).0) {
            lines.extend(pace_named(p, seat, &active.name, None, Some(&own_of(&active.name, &reading, floor))));
        }
        return lines;
    }
    let (walled, hit, hit_why) = cached_wall.unwrap_or_else(|| wall_check(p));
    let mut lines = if left(&reading) > floor {
        if !hit {
            let mut lines = vec![format!("{gauge} -> hold{}", if walled { format!(" ({hit_why})") } else { String::new() })];
            lines.extend(stands(p, &reading));
            return lines;
        }
        match five_hour_spent(&reading) {
            None => return vec![format!("{gauge} -> hold: walled with weekly left and its 5-hour bucket UNKNOWN ({hit_why}); no switch")],
            // Walled while both buckets read room: a measured wall at a remainder, never a floor constant.
            Some(false) => vec![format!("{gauge} -> WALLED with {} weekly left and its 5-hour bucket not spent ({hit_why}): it moves as at the floor", pct(&reading))],
            Some(true) => match reading.session_resets_at.zip(reading.resets_at) {
                Some((five, week)) if five >= week => vec![format!("{gauge} -> WALLED at its 5-hour wall ({hit_why}), which refills no sooner than its weekly \
reset: it moves as at the floor")],
                _ => return vec![format!("{gauge} -> hold: its 5-hour wall ({hit_why}); no switch: its weekly left is used once the 5-hour refills{}",
                                         reading.session_resets_at.map_or(String::new(), |at| format!(" at {}", rule::short(Some(at)))))],
            },
        }
    } else if !hit {
        let mut lines = vec![format!("{gauge} -> at the floor (autoswitch.agy_weekly_floor {}), no wall yet ({hit_why}): it works on until agy refuses", rule::g(floor))];
        lines.extend(super::drain::judge(p, "agy", seat, Some(at_floor_cut(&active.name, &reading, floor, p.now))));
        return lines;
    } else {
        vec![format!("{gauge} -> WALLED at the floor (autoswitch.agy_weekly_floor {}; {hit_why})", rule::g(floor))]
    };
    let reset_s = crate::agymeter::AGY_SAME_ACCOUNT_RESET_S;
    let frac = crate::agymeter::AGY_SAME_ACCOUNT_FRACTION;
    let active_ident = crate::agymeter::identity_from_reading(&reading, None);
    let mut same_group = vec![active.name.clone()];
    let stranded = five_hour_spent(&reading) == Some(true);
    let roomier = |r: &Reading| stranded || left(r) > left(&reading);
    let mut seen: Vec<(Account, Result<Reading, String>)> = Vec::new();
    let mut target = None;
    for a in accts.iter().filter(|a| a.name != active.name) {
        let got = p.agy_usage(accts, a, &binary, &bucket);
        let is_same = active_ident.as_ref().zip(
            got.as_ref().ok().and_then(|r| crate::agymeter::identity_from_reading(r, None))
        ).is_some_and(|(l, r)| crate::agymeter::same_login(l, &r, reset_s, frac));
        if is_same {
            same_group.push(a.name.clone());
            continue;
        }
        let room = got.as_ref().is_ok_and(|r| left(r) > floor && roomier(r) && five_hour_spent(r) == Some(false));
        seen.push((a.clone(), got));
        if room {
            target = Some(seen.len() - 1);
            break;
        }
    }
    if let Some(note) = crate::agymeter::same_account_note_at(&same_group, reading.resets_at) {
        lines.push(format!("  {note}"));
    }
    let unmeasured = seen.iter().position(|(_, g)| g.as_ref().is_ok_and(|r| left(r) > floor && roomier(r) && five_hour_spent(r).is_none()));
    for (a, got) in &seen {
        lines.push(format!("  {}: {}", a.name, got.as_ref().map_or_else(|e| format!("UNKNOWN ({e})"), |r| format!("{wlabel} {} left, resets {} (5h {})", pct(r),
            rule::short(r.resets_at), r.session_percent.map_or("UNKNOWN".into(), |s| format!("{:.0}%", 100.0 - s))))));
    }
    if let Some(i) = target {
        let (to, onto) = (seen[i].0.clone(), seen[i].1.clone().unwrap_or_default());
        lines.extend(switch(p, accts, seat, rec, &Side::of(&active), &Side::of(&to), &session, &reading, &onto, &Cause::Wall, &|_| None));
        return lines;
    }
    let unknown: Vec<&str> = seen.iter().filter(|(_, g)| g.is_err()).map(|(a, _)| a.name.as_str()).collect();
    if !unknown.is_empty() {
        lines.push(format!("agy {seat}: {} UNKNOWN, so nothing switched and nothing rested (never on a guess)", unknown.join(", ")));
        return lines;
    }
    if let Some(i) = unmeasured {
        lines.push(format!("agy {seat}: no account measured 5-hour room; {} has weekly room and its 5-hour bucket UNKNOWN, so it is taken", seen[i].0.name));
        let (to, onto) = (seen[i].0.clone(), seen[i].1.clone().unwrap_or_default());
        lines.extend(switch(p, accts, seat, rec, &Side::of(&active), &Side::of(&to), &session, &reading, &onto, &Cause::Wall, &|_| None));
        return lines;
    }
    let five_walled: Vec<&str> = seen.iter().filter(|(_, g)| g.as_ref().is_ok_and(|r| left(r) > floor && roomier(r) && five_hour_spent(r) == Some(true)))
        .map(|(a, _)| a.name.as_str()).collect();
    if !five_walled.is_empty() {
        lines.push(format!("agy {seat}: {} {} weekly left but {} 5-hour wall: hold, nothing rested; the pass after it refills switches",
            five_walled.join(", "), if five_walled.len() == 1 { "has" } else { "have" }, if five_walled.len() == 1 { "is at its" } else { "are at their" }));
        return lines;
    }
    // Every other account with weekly room has no more of it than the seat's own: a move would land on less room, so the
    // seat holds on its own remainder; nothing is rested, since the seat is not at its floor.
    let less: Vec<String> = seen.iter().filter_map(|(a, g)| g.as_ref().ok().filter(|r| left(r) > floor).map(|r| format!("{} ({})", a.name, pct(r)))).collect();
    if !less.is_empty() {
        lines.push(format!("agy {seat}: {} {} no more weekly room than {}'s {}: hold, nothing moved and nothing rested (a move never lands on less room)",
            less.join(", "), if less.len() == 1 { "has" } else { "have" }, active.name, pct(&reading)));
        return lines;
    }
    let Some(until) = std::iter::once(&reading).chain(seen.iter().filter_map(|(_, g)| g.as_ref().ok())).filter_map(|r| r.resets_at).reduce(f64::min) else {
        lines.push(format!("agy {seat}: every account is at the floor and none names a reset: nothing rested"));
        return lines;
    };
    let why = if left(&reading) > floor {
        format!("{} is walled with {} weekly left and every other agy account is at its weekly floor; the earliest reset is {}", active.name, pct(&reading), rule::short(Some(until)))
    } else {
        format!("every agy account is at its weekly floor; the earliest reset is {}", rule::short(Some(until)))
    };
    if held["rested_until"].as_f64() == Some(until) {
        lines.push(format!("agy {seat}: {why}; resting until then (recorded: {})", held["rest"].as_str().unwrap_or_default()));
    } else if p.dry {
        lines.push(format!("agy {seat}: {why}: WOULD rest it until then"));
    } else {
        let detail = p.seams.park(seat, until, &why, false).unwrap_or_else(|e| format!("park REFUSED ({e})"));
        p.invalidate_pass_reads();
        let mut entry = held.as_object().cloned().unwrap_or_default();
        entry.extend([("rested_until".into(), json!(until)), ("rested_at".into(), json!(p.now)), ("rest".into(), json!(detail))]);
        p.agy_save(seat, Value::Object(entry));
        p.say(&format!("fleet-autoswitch: {seat}: {why}; it rests until then ({detail})."));
        lines.push(format!("agy {seat}: {why}: rest {detail}"));
    }
    lines
}

fn pace_named(p: &mut Pass, seat: &str, active_name: &str, active_id: Option<&str>, own: Option<&super::drain::Own>) -> Vec<String> {
    // Ahead of the modes read: a rest judged by another login ends though this one's pool is not judged yet.
    if let Some(ended) = super::pace::switched(p, "agy", seat, active_name, &[]) {
        return ended;
    }
    let modes = match p.pass_switch_modes() {
        Ok(m) => m,
        Err(e) => return vec![format!("agy {seat} pace UNKNOWN (the modes did not read: {e}): nothing rested")],
    };
    let matches_acct = |x: &crate::modes::MainPace| {
        x.account.as_deref() == Some(active_name)
            || x.members.iter().any(|m| m == active_name)
            || active_id.is_some_and(|id| x.account.as_deref() == Some(id) || x.members.iter().any(|m| m == id))
    };
    let Some(mp) = modes.values().flat_map(|m| m.paces.iter()).find(|x| matches_acct(x)) else {
        return vec![format!("agy {seat} pace UNKNOWN: no judged pool reads account {active_name}: nothing rested")];
    };
    super::pace::seat(p, "agy", seat, mp, own, Some(active_name))
}

/// The room the seat's own account holds above the weekly floor, in points of one account, for the pre-wall drain's forecast:
/// the wall that cuts an agy seat's process is its account's, not its pool's (the switch moves it at that wall).
fn own_of<'a>(account: &'a str, r: &Reading, floor: f64) -> super::drain::Own<'a> {
    super::drain::Own { account, room_pct: (left(r) - floor).max(0.0) * 100.0, refill: r.resets_at }
}

/// The cut this pass has lined up for a seat at its weekly floor and not yet walled: at its wall it is moved onto another
/// account, a relaunch that stops its process and every helper it runs (super::drain).
fn at_floor_cut(account: &str, r: &Reading, floor: f64, now: f64) -> super::drain::Cause {
    super::drain::Cause {
        at: now,
        why: format!("account {account} is at its weekly floor ({} left, autoswitch.agy_weekly_floor {}): at its wall \
autoswitch moves it onto another account, a relaunch that stops this process", pct(r), rule::g(floor)),
        pool: None,
    }
}

/// One end of a move: the home whose env words the recipe carries, and the login's name and record key (the registry's name
/// for both, or Orca's account and id).
struct Side<'a> {
    home: &'a Account,
    name: &'a str,
    key: &'a str,
}

impl<'a> Side<'a> {
    fn of(a: &'a Account) -> Self {
        Side { home: a, name: &a.name, key: &a.name }
    }
}

pub(super) fn no_conversation(session: &str) -> String {
    format!("its store does not hold conversation {session}, so a resume would open a fresh one")
}

/// Why a seat is moved, for its record, its first turn and the room.
enum Cause {
    /// It stands at a wall.
    Wall,
    /// Both logins have room, and `why` the other is used first; `finish`: the reset it is to be used up before.
    Choice { why: String, finish: Option<f64> },
}

/// What puts back a selection made for a move that did not happen, and says so (None: nothing to put back).
type Undo<'a> = dyn Fn(&Pass) -> Option<String> + 'a;

/// Stop the seat and start it on `to`, resuming `session`: its recipe moved by compare-and-swap (a seat already in the
/// target's home keeps it), and both the recipe and `undo`'s selection put back when the relaunch does not start.
#[allow(clippy::too_many_arguments)]
fn switch(p: &mut Pass, accts: &[Account], seat: &str, rec: &Value, from: &Side, to: &Side, session: &str, was: &Reading, onto: &Reading, cause: &Cause, undo: &Undo) -> Vec<String> {
    let stays = from.home == to.home;
    let recorded = rec["agent_cmd"].as_str().unwrap_or_default();
    let command = match if stays { Ok(recorded.to_owned()) } else { with_account(recorded, accts, to.home) } {
        Ok(c) => c,
        Err(why) => return std::iter::once(format!("agy {seat}: switch to {} REFUSED: {why}", to.name)).chain(undo(p)).collect(),
    };
    let (why, prompt, finish) = match cause {
        Cause::Wall => (format!("agy account switch: {} walled at its weekly floor ({} left); {} has {}", from.name, pct(was), to.name, pct(onto)),
                        p.resume_prompt(from.name, to.name, p.now), None),
        Cause::Choice { why, finish } => (format!("agy account choice: {} ({} left) before {} ({} left): {why}", to.name, pct(onto), from.name, pct(was)),
            format!("Fleet moved you between turns from agy account {} to account {}, whose week is to be used first, on this same conversation. \
No turn was interrupted. Re-arm your beacon; if a turn's work is open, continue it, else there is nothing to do.", from.name, to.name), *finish),
    };
    let mut lines = p.furnish(accts, to.home);
    if p.dry {
        lines.extend(p.share(accts, to.home));
        let act = if stays { "keep its record, " } else { "move its record onto " };
        lines.push(format!("agy {seat}: WOULD {act}{}stop it now and relaunch it resuming {}: {command}", if stays { String::new() } else { format!("{}, ", to.name) },
                           if session.is_empty() { "(no session)" } else { session }));
        lines.push(format!("agy {seat}: its first turn WOULD be: {prompt}"));
        return lines;
    }
    let moved = match take_recipe(p, accts, seat, rec, to, stays, &command, session, &why, &mut lines) {
        Ok(moved) => moved,
        Err(why) => {
            lines.push(format!("agy {seat}: {why}"));
            lines.extend(undo(p).map(|said| format!("agy {seat}: {said}")));
            return lines;
        }
    };
    let ask = Relaunch { why: why.clone(), first_turn: Some(prompt), no_drain: true, turn_end: matches!(cause, Cause::Choice { .. }), session: Some(session.to_owned()) };
    let st = p.seams.relaunch(seat, &ask).unwrap_or_else(|e| super::Started { ok: false, queued: false, detail: e, old_gone: None });
    p.invalidate_pass_reads();
    let turn_started = st.detail.find(super::TURN_STARTED).filter(|_| !st.ok);
    let (outcome, detail) = if st.ok { (Recovery::Started, st.detail) } else { recover(p, seat, rec, &moved, from, to, session, &st, undo) };
    if let Some(at) = turn_started.filter(|_| detail.ends_with(PUT_BACK) || detail.ends_with(KEPT)) {
        // Nothing was stopped and the record is as it was, so this is no move and no failure: the next pass asks again.
        lines.push(format!("agy {seat} choice: stays: {}; a later pass asks again", &detail[at..]));
        return lines;
    }
    let ok = outcome == Recovery::Started;
    let before = p.get("agy")[seat].clone();
    // A later read can prove a pending start only where the home tells the new process from the old one.
    p.agy_save(seat, json!({"at": p.now, "from": from.key, "to": to.key, "why": why, "session": session, "relaunch": detail, "ok": ok,
                          "home": to.home.name, "finish": finish, "recovery_pending": outcome == Recovery::Pending, "same_home": stays}));
    if ok && !p.get(super::drain::KEY)[seat].is_null() {
        p.set_entry(super::drain::KEY, seat, Value::Null);
    }
    let said = match outcome {
        Recovery::Started => format!("fleet-autoswitch: {seat} moved from agy account {} ({} weekly left) to {} ({} left); it was stopped and relaunched on conversation {session} \
with the resumption prompt requested ({detail})", from.name, pct(was), to.name, pct(onto)),
        Recovery::Dark => format!("fleet-autoswitch RED: {seat} is DARK: the switch from agy account {} to {} stopped its pane and no start followed ({detail}); it needs a hand relaunch", from.name, to.name),
        Recovery::Pending => format!("fleet-autoswitch RED: {seat}'s relaunch onto agy account {} is unproved ({detail})", to.name),
        Recovery::Failed => format!("fleet-autoswitch RED: {seat} {} agy account {} and {} has {} left, but the relaunch did not start it ({detail}){}",
                if matches!(cause, Cause::Wall) { "is at its weekly floor on" } else { "was to leave" }, from.name, to.name, pct(onto), if detail.contains(PUT_BACK) || detail.contains(KEPT) { "; a later pass tries again" } else { "" }),
    };
    if ok || before["ok"] != false || before["relaunch"].as_str() != Some(&detail) {
        p.say(&said); // a refusal repeated pass after pass is one row, not one per tick
    }
    lines.push(format!("agy {said}"));
    lines
}

/// What a failed relaunch's detail says of the recipe: put back, or (a seat that stayed in its home) never moved.
const PUT_BACK: &str = "its record was put back";
const KEPT: &str = "its record kept its recipe";

/// What a move does to the seat before its relaunch: the target's store proved to hold the conversation, its wall park
/// lifted, its record read again unchanged, and its recipe written by compare-and-swap (where its home `stays`, so does the
/// recipe). -> the record as the relaunch finds it, or why nothing was written.
#[allow(clippy::too_many_arguments)]
fn take_recipe(p: &Pass, accts: &[Account], seat: &str, rec: &Value, to: &Side, stays: bool, command: &str, session: &str, why: &str, lines: &mut Vec<String>) -> Result<Value, String> {
    if !stays && !session.is_empty() && !p.holds(to.home, session) {
        lines.extend(p.share(accts, to.home));
        if !p.holds(to.home, session) {
            return Err(format!("switch to {} REFUSED: {}", to.name, no_conversation(session)));
        }
    }
    if let Ok(Some((_, _, id))) = fleetd_seats::walldoor::Door::new(&p.root).open_wall_at(seat, p.now) {
        let short = fleetd_seats::lifecycle::short_id(&id);
        lines.push(match p.seams.lift(seat, &id, why) {
            Ok(how) => {
                p.invalidate_pass_reads();
                format!("agy {seat}: wall park {short} lifted ({how})")
            }
            Err(e) => format!("agy {seat}: wall park {short} NOT lifted ({e})"),
        });
    }
    let current = match p.seams.records().map(|r| r.into_iter().find(|(s, _)| s == seat)) {
        Ok(Some((_, c))) if c.get("error").is_none() => c,
        _ => return Err("its record stopped reading; nothing was written".into()),
    };
    if generation(&current) != generation(rec) {
        return Err(format!("switch to {} REFUSED: its record changed since this pass read it; nothing was written", to.name));
    }
    if stays {
        return Ok(current);
    }
    let mut moved = current.clone();
    moved["agent_cmd"] = json!(command);
    match to.home.env.iter().find(|(k, _)| k == "XDG_CONFIG_HOME") {
        Some((_, x)) => moved["config_home"] = json!(x),
        None => {
            moved.as_object_mut().map(|m| m.remove("config_home"));
        }
    }
    p.seams.put_record(seat, &current, &moved).map_err(|e| format!("switch to {} REFUSED: {e}; nothing was written", to.name))?;
    p.invalidate_pass_reads();
    Ok(moved)
}

#[derive(PartialEq, Eq)]
enum Recovery {
    Started,
    Failed,
    Dark,
    Pending,
}

#[allow(clippy::too_many_arguments)]
fn recover(p: &Pass, seat: &str, rec: &Value, moved: &Value, old: &Side, to: &Side, session: &str,
           st: &super::Started, undo: &Undo) -> (Recovery, String) {
    let detail = &st.detail;
    let stays = old.home == to.home;
    if st.queued {
        match p.seams.agy_live(seat, moved) {
            // In one home the old process reads as the new one does: only a proved end of the old one tells them apart.
            Ok(Some((root, live))) if !session.is_empty() && live == session && norm(&p.data_dir(to.home).display().to_string()) == norm(&root)
                && (!stays || st.old_gone == Some(true)) => {
                return (Recovery::Started, format!("{detail}; but a process on {} holds its conversation now: it started late", to.name));
            }
            Ok(None) => {} // proved absent
            other => {
                let why = match other {
                    Err(e) => format!("process presence UNKNOWN ({e})"),
                    _ => "a process exists but its store or conversation does not prove this switch".into(),
                };
                return (Recovery::Pending, format!("{detail}; {why} after a queued stop; kept the target recipe, no restart"));
            }
        }
    }
    let recipe = |r: &Value| (r["agent_cmd"].clone(), r["config_home"].clone());
    let put = match p.seams.records().map(|r| r.into_iter().find(|(s, _)| s == seat)) {
        Ok(Some((_, cur))) if cur.get("error").is_none() => {
            if recipe(&cur) != recipe(moved) {
                Err("another writer changed its recipe since the switch wrote it".into())
            } else if stays {
                Ok(KEPT)
            } else {
                let mut back = cur.clone();
                back["agent_cmd"] = rec["agent_cmd"].clone();
                match rec.get("config_home") {
                    Some(c) => back["config_home"] = c.clone(),
                    None => {
                        back.as_object_mut().map(|m| m.remove("config_home"));
                    }
                }
                p.seams.put_record(seat, &cur, &back).map(|()| {
                    p.invalidate_pass_reads();
                    PUT_BACK
                })
            }
        }
        Ok(_) => Err("its record stopped reading".into()),
        Err(e) => Err(format!("its record stopped reading ({e})")),
    };
    // The selection goes back before any restart: the default home starts on whatever login is selected.
    let undone = undo(p).map_or(String::new(), |said| format!("; {said}"));
    let recipe = match put {
        Ok(recipe) => recipe,
        Err(e) => return (if st.queued { Recovery::Dark } else { Recovery::Failed }, format!("{detail}; {e}, so it was NOT put back{undone}")),
    };
    let detail = format!("{detail}; {recipe}{undone}");
    if !st.queued {
        return (Recovery::Failed, detail);
    }
    let ask = Relaunch { why: format!("agy account switch to {} did not start; back on {}", to.name, old.name),
        first_turn: Some(format!("An agy account switch to {} did not start, so you were relaunched on account {}, on this same conversation. \
Re-read your last turn and your in-flight lanes, re-arm your beacon, then continue.", to.name, old.name)),
        no_drain: true, turn_end: false, session: Some(session.to_owned()) };
    let back = p.seams.relaunch(seat, &ask).unwrap_or_else(|e| super::Started { detail: e, ..super::Started::default() });
    p.invalidate_pass_reads();
    (if back.ok { Recovery::Failed } else { Recovery::Dark },
     format!("{detail}; its old pane was stopped; {} {}: {}", if back.ok { "relaunched on" } else { "recovery did not start on" }, old.name, back.detail))
}

#[cfg(test)]
mod audit16_tests {
    use super::*;

    #[test]
    fn audit16_agy_holds_rejects_traversal_session() {
        let dir = std::env::temp_dir().join(format!("g5agy-holds-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let home = dir.join("home");
        let s = crate::settings::Settings::empty();
        let data_dir = home.join(s.text("autoswitch.agy_data_dir"));
        std::fs::create_dir_all(data_dir.join("conversations")).unwrap();
        std::fs::write(data_dir.join("outside.db"), b"x").unwrap();
        let acct = Account {
            name: "a1".into(),
            env: vec![("HOME".into(), home.display().to_string())],
        };
        let pass = Pass::new(&dir, s, &super::super::NoDoors, 1000.0, true);
        let got = pass.holds(&acct, "../outside");
        let _ = std::fs::remove_dir_all(&dir);
        assert!(!got, "agy Pass::holds must reject traversal session");
    }
}

#[cfg(test)]
mod hardening_w2_tests {
    use super::*;

    #[test]
    fn agy_shared_names_are_one_normal_component() {
        assert!(is_safe_shared_name("browser-data"));
        assert!(!is_safe_shared_name(""));
        assert!(!is_safe_shared_name("."));
        assert!(!is_safe_shared_name("store/item"));
    }
}
