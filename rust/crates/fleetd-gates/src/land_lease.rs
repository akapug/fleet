//! Duty 4 `fleet land lease pass SEAT [--fix TEXT] [--because TEXT]` and
//! `fleet land lease release [--because TEXT]` (gen3 `fleetd/landlease.py` + `land/pushhook/bnwlease.py`,
//! `cli_landlease.rs`, task/13229).
//!
//! Guards preserved verbatim:
//! - `-h` / `--help` before `--` prints `USAGE` (exit 0) and reads nothing;
//! - argument parsing matches gen3 `_parse` (exit 2 + `USAGE`);
//! - target seat enrollment is checked through the live `Roster` (fail closed on unknown roster);
//! - pre-lock `dropped_skips` is re-checked under the lease write lock (concurrent `skips=` drift refuses);
//! - holder judgement, idempotent `_passed_already` retry (live unexpired lease passed by `seat` to `to`),
//!   `;`/newline-in-`--fix` refusal, and `skips=` drop all run under an exclusive `LockGuard`;
//! - writes go exclusively through `fleetd_store::settings::products::Product::{set_key, revert_keys}`
//!   so `settings-changes.jsonl` intent rows, atomic override writes, and version bumps are preserved.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::{Duration, Instant};

use fleetd_infra::argv::asks_help;
use fleetd_infra::duty::{CliAnswer, Roster};
use fleetd_infra::fs::LockGuard;
use fleetd_infra::text::repr;
use fleetd_infra::time::UtcTimestamp;
use fleetd_store::settings::catalog::Catalog;
use fleetd_store::settings::products::Product;
use fleetd_store::settings::products_write::{RevertOpts, SetOpts, WriteResult};
use fleetd_store::settings::val::Value as SValue;

const HEAD: &str = "fleet land lease";
const KEY: &str = "land.bnw_lease";
const LOCK: &str = "land-lease.lock";
const GRANT_PATH: &str = "a holder of identity.add rewrites it: fleet settings set land.bnw_lease 'seat=SEAT; fix=FIX; granted_by=WHO; expires=2026-11-21T08:00Z' --because '<why>'";
pub const USAGE: &str = "usage: fleet land lease pass SEAT [--fix TEXT] [--because TEXT]\n       fleet land lease release [--because TEXT]\nThe live holder of the BNW lease (land.bnw_lease) hands it to one enrolled seat, or ends it. A pass rewrites seat= (and fix= with --fix), keeps granted_by and expires, drops skips= (only identity.add grants a skip again), and adds who passed it to whom and when to the fix; a release clears the lease. A seat that does not hold the live lease is refused, naming the holder; a lease that has expired or does not read is refused. Anything else is a holder of identity.add's write: fleet settings set land.bnw_lease 'seat=SEAT; fix=FIX; granted_by=WHO; expires=2026-11-21T08:00Z' --because '<why>'. Help reads nothing.";

const FIELDS: &[&str] = &["seat", "fix", "granted_by", "expires"];
const SKIPS_FIELD: &str = "skips";
const SKIPS: &[&str] = &[
    "FAB_HOSTPATH_SKIP", "FAB_SECRET_SKIP", "FAB_CONFLICT_MARKER_SKIP",
    "FAB_NEVER_TRACK_SKIP", "FAB_IDENTITY_SKIP", "FLEET_REVERT_TREE_OVERRIDE",
];

#[derive(Debug, Clone, PartialEq)]
struct Lease {
    seat: String,
    fix: String,
    granted_by: String,
    until: String,
    expires: f64,
    skips: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Sub {
    Pass { to: String, fix: Option<String>, because: Option<String> },
    Release { because: Option<String> },
}

/// Whether `fleet land lease ...` writes: help, bare usage, and unknown subverbs read nothing;
/// `pass` and `release` mutate `land.bnw_lease`.
pub(crate) fn writes(args: &[String]) -> bool {
    !asks_help(args) && matches!(args.first().map(String::as_str), Some("pass" | "release"))
}

fn unchanged_line(subject: &str, state: &str) -> String {
    format!("{subject}: already {state}: nothing was written and nobody was told")
}

fn now_epoch() -> f64 { UtcTimestamp::now().map_or(0.0, UtcTimestamp::as_unix_f64) }

/// `land/landrow.py` `_SEAT = re.compile(r"\A[A-Za-z0-9._-]{1,128}\Z")`.
fn seat_name_ok(s: &str) -> bool {
    (1..=128).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// `datetime.fromtimestamp(now, timezone.utc).strftime("%Y-%m-%dT%H:%MZ")`.
fn format_utc_minute(now: f64) -> String {
    let s = UtcTimestamp::from_unix_parts(now.floor() as i64, 0).map_or_else(String::new, UtcTimestamp::format_utc_seconds);
    s.get(..16).map_or(s.clone(), |head| format!("{head}Z"))
}

/// Parse an ISO-8601 instant with an explicit timezone (`Z`/`z` or `±HH...`), matching gen3 `bnwlease.parse`.
fn parse_iso_instant_with_tz(raw: &str) -> Option<f64> {
    let s = raw.trim();
    let (_, time) = s.split_once(['T', 't', ' '])?;
    (time.ends_with(['Z', 'z']) || time.contains(['+', '-']))
        .then(|| UtcTimestamp::parse_iso_utc(s).map(UtcTimestamp::as_unix_f64))?
}

/// `bnwlease.parse(text)`: `(Some(lease), None)` when readable, `(None, None)` when empty,
/// `(None, Some(why))` when unreadable.
fn parse_lease(text: &str) -> (Option<Lease>, Option<String>) {
    let text = text.trim();
    if text.is_empty() { return (None, None); }
    if text.contains(['\n', '\r']) { return (None, Some("lease text must be one line (no newline)".into())); }
    let mut map: BTreeMap<&str, &str> = BTreeMap::new();
    let all_fields = "seat, fix, granted_by, expires, skips";
    for part in text.split(';').map(str::trim).filter(|p| !p.is_empty()) {
        let bad = || (None, Some(format!("{} is not one of {all_fields}, each named once with a value", repr(part))));
        let Some((lhs, rhs)) = part.split_once('=') else { return bad(); };
        let (name, value) = (lhs.trim(), rhs.trim());
        if !(FIELDS.contains(&name) || name == SKIPS_FIELD) || map.contains_key(name) || value.is_empty() { return bad(); }
        map.insert(name, value);
    }
    let missing: Vec<&str> = FIELDS.iter().copied().filter(|n| !map.contains_key(n)).collect();
    if !missing.is_empty() { return (None, Some(format!("it names no {}", missing.join(", ")))); }
    let (seat, fix, granted_by, raw_expires) = (map["seat"], map["fix"], map["granted_by"], map["expires"]);
    if !seat_name_ok(seat) { return (None, Some(format!("seat {} is not one seat's name", repr(seat)))); }
    let Some(expires) = parse_iso_instant_with_tz(raw_expires) else {
        return (None, Some(format!("expires {} is not an ISO-8601 instant with its zone (e.g. 2026-11-21T08:00Z)", repr(raw_expires))));
    };
    let skips: Vec<String> = map.get(SKIPS_FIELD).copied().unwrap_or("").replace(',', " ").split_whitespace().map(String::from).collect();
    let unknown: Vec<&str> = skips.iter().map(String::as_str).filter(|w| !SKIPS.contains(w)).collect();
    if !unknown.is_empty() {
        return (None, Some(format!("skips names {}, not one of {}", unknown.join(", "), SKIPS.join(", "))));
    }
    (Some(Lease { seat: seat.into(), fix: fix.into(), granted_by: granted_by.into(), until: raw_expires.into(), expires, skips }), None)
}

fn render_lease(l: &Lease) -> String {
    let base = format!("seat={}; fix={}; granted_by={}; expires={}", l.seat, l.fix, l.granted_by, l.until);
    if l.skips.is_empty() { base } else { format!("{base}; {SKIPS_FIELD}={}", l.skips.join(",")) }
}

fn judge(seat: &str, lease: Option<&Lease>, why: Option<&str>, now: f64) -> Option<String> {
    if let Some(why) = why { return Some(format!("the BNW lease ({KEY}) does not read: {why}, so it holds no seat")); }
    let Some(l) = lease else { return Some(format!("no seat holds the BNW lease ({KEY} is empty)")); };
    if !l.expires.is_finite() || !now.is_finite() || l.expires <= now {
        return Some(format!("the BNW lease expired at {} (it was {}'s, for {})", l.until, l.seat, l.fix));
    }
    (seat != l.seat).then(|| format!("the BNW lease is {}'s, for {}, granted by {} until {}", l.seat, l.fix, l.granted_by, l.until))
}

fn holder_refusal(seat: &str, text: &str, now: f64) -> Result<Lease, String> {
    let (lease, why) = parse_lease(text);
    if let Some(refused) = judge(seat, lease.as_ref(), why.as_deref(), now) {
        return Err(format!("{refused}; only the live holder passes or releases it, else {GRANT_PATH}"));
    }
    lease.ok_or_else(|| format!("no seat holds the BNW lease ({KEY} is empty); only the live holder passes or releases it, else {GRANT_PATH}"))
}

fn handed(text: &str, seat: &str, to: &str, fix: Option<&str>, now: f64) -> Result<String, String> {
    if !seat_name_ok(to) { return Err(format!("{} is not one seat's name", repr(to))); }
    let lease = holder_refusal(seat, text, now)?;
    if to == seat { return Err(format!("{seat} already holds the BNW lease; a pass names another seat")); }
    let base = fix.map(str::trim).filter(|s| !s.is_empty()).unwrap_or(lease.fix.as_str());
    let new_fix = format!("{base}, passed by {seat} to {to} at {}", format_utc_minute(now));
    let new_text = render_lease(&Lease { seat: to.into(), fix: new_fix.clone(), skips: Vec::new(), ..lease });
    let (reread, why) = parse_lease(&new_text);
    if why.is_some() || reread.as_ref().map(|r| r.fix.as_str()) != Some(new_fix.as_str()) {
        return Err(format!("the passed lease would not read back ({}); a fix may not hold ';' or a newline", why.unwrap_or_else(|| "fix= changed".into())));
    }
    Ok(new_text)
}

fn dropped_skips(text: &str) -> Vec<String> { parse_lease(text).0.map(|l| l.skips).unwrap_or_default() }
fn released(text: &str, seat: &str, now: f64) -> Option<String> { holder_refusal(seat, text, now).err() }

fn passed_already(lease: Option<&Lease>, seat: &str, to: &str, now: f64) -> bool {
    lease.is_some_and(|l| l.seat == to && seat != to && l.expires > now && l.fix.contains(&format!("passed by {seat} to {to} at ")))
}

fn parse_args(args: &[String]) -> Result<Sub, String> {
    let Some(sub) = args.first().map(String::as_str) else { return Err("name pass SEAT or release".into()); };
    if sub != "pass" && sub != "release" { return Err(format!("unknown subverb {}", repr(sub))); }
    let mut idx = 1usize;
    let seat = if sub == "pass" {
        let Some(s) = args.get(idx).filter(|s| !s.starts_with('-')) else {
            return Err("pass names the seat it hands the lease to".into());
        };
        idx += 1;
        Some(s.clone())
    } else { None };
    let allowed: &[&str] = if sub == "pass" { &["--fix", "--because"] } else { &["--because"] };
    let mut flags: BTreeMap<String, String> = BTreeMap::new();
    while let Some(flag) = args.get(idx) {
        idx += 1;
        if !allowed.contains(&flag.as_str()) || idx >= args.len() || flags.contains_key(flag) {
            return Err(format!("unknown or incomplete argument {}", repr(flag)));
        }
        flags.insert(flag.clone(), args[idx].clone());
        idx += 1;
    }
    Ok(if sub == "pass" {
        Sub::Pass { to: seat.unwrap_or_default(), fix: flags.remove("--fix"), because: flags.remove("--because") }
    } else {
        Sub::Release { because: flags.remove("--because") }
    })
}

fn lookup_lease(product: &Product, now: f64) -> String {
    product.lookup_at(KEY, None, now).and_then(|(v, _)| v.as_str().map(str::to_owned)).unwrap_or_default()
}

/// Serve `fleet land lease pass SEAT [--fix TEXT] [--because TEXT]` and
/// `fleet land lease release [--because TEXT]` over the fleet settings product.
pub(crate) fn serve(args: &[String], fleet_home: &Path, fab_home: &Path, seat: &str, roster: &dyn Roster) -> CliAnswer {
    if asks_help(args) { return CliAnswer::out(0, USAGE.split('\n').map(String::from).collect()); }
    let sub = match parse_args(args) {
        Ok(sub) => sub,
        Err(why) => return CliAnswer { lines: Vec::new(), notes: vec![format!("{HEAD}: {why}"), USAGE.into()], rc: 2 },
    };
    let (sub_word, extra) = match &sub {
        Sub::Pass { because, .. } => ("pass", because.as_deref().map(str::trim).unwrap_or("")),
        Sub::Release { because } => ("release", because.as_deref().map(str::trim).unwrap_or("")),
    };
    let refused = |msg: String| CliAnswer::refuse(1, format!("{HEAD} {sub_word}: REFUSED; nothing written: {msg}"));
    let store_refused = |why: &str| CliAnswer::refuse(1, format!("{HEAD} {sub_word}: the store refused it ({why}); nothing written"));
    let suffix = if extra.is_empty() { String::new() } else { format!(": {extra}") };

    let global = fleet_home.join("_global");
    let product = Product::fleet(&global, Some(fab_home), Catalog::shipped_fleet());
    let (said, because, dropped_pre) = match &sub {
        Sub::Pass { to, .. } => {
            match roster.known(to) {
                Some(true) => {}
                Some(false) => return refused(format!("{to} is not an enrolled seat here, and a lease passed to a name no key answers to could not be passed back")),
                None => return store_refused("roster UNKNOWN"),
            }
            let dropped = dropped_skips(&lookup_lease(&product, now_epoch()));
            let said: Vec<String> = (!dropped.is_empty())
                .then(|| format!("skips dropped: {} (only identity.add grants a skip again)", dropped.join(",")))
                .into_iter().collect();
            let note = said.first().map(|s| format!("; {s}")).unwrap_or_default();
            (said, format!("{seat} passes the BNW lease to {to}{note}{suffix}"), dropped)
        }
        Sub::Release { .. } => (Vec::new(), format!("{seat} releases the BNW lease{suffix}"), Vec::new()),
    };

    let _ = std::fs::create_dir_all(&global);
    let _guard = match LockGuard::exclusive_until(&global.join(LOCK), Instant::now() + Duration::from_secs(10), Duration::from_millis(10)) {
        Ok(g) => g,
        Err(e) => return store_refused(&format!("lock failed: {e}")),
    };

    let now = now_epoch();
    let old_str = lookup_lease(&product, now);
    let allow = |_: &str| Ok(());
    let write_res = match &sub {
        Sub::Pass { to, fix, .. } => {
            let (lease, _) = parse_lease(&old_str);
            if passed_already(lease.as_ref(), seat, to, now) {
                let until = lease.as_ref().map_or("", |l| l.until.as_str());
                return CliAnswer::out(0, vec![unchanged_line(&format!("{HEAD} pass {to}"), &format!("{to}'s lease, passed by {seat}, until {until}"))]);
            }
            if lease.as_ref().is_some_and(|l| l.seat == seat) && dropped_skips(&old_str) != dropped_pre {
                return refused("the lease's skips changed while this pass read it; run it again".into());
            }
            let new_text = match handed(&old_str, seat, to, fix.as_deref(), now) { Ok(t) => t, Err(why) => return refused(why) };
            let opts = SetOpts { because: &because, ends_elsewhere: true, ..SetOpts::default() };
            product.set_key(KEY, SValue::Str(new_text), seat, &opts, &allow)
        }
        Sub::Release { .. } => {
            if old_str.trim().is_empty() {
                return CliAnswer::out(0, vec![unchanged_line(&format!("{HEAD} release"), "clear: no seat holds the BNW lease")]);
            }
            if let Some(why) = released(&old_str, seat, now) { return refused(why); }
            let opts = RevertOpts { because: &because, ..RevertOpts::default() };
            product.revert_keys(Some(&[KEY.to_owned()]), false, seat, &opts, &allow)
        }
    };

    match write_res {
        WriteResult::Unchanged(line) => CliAnswer::out(0, vec![line]),
        WriteResult::Wrote { rc: 0, out, .. } => {
            let headline = match &sub {
                Sub::Pass { to, .. } => format!("{HEAD} pass: {to} now holds the BNW lease"),
                Sub::Release { .. } => format!("{HEAD} release: the BNW lease is cleared"),
            };
            let lines = std::iter::once(headline).chain(said.iter().chain(&out).map(|l| format!("  {l}"))).collect();
            CliAnswer::out(0, lines)
        }
        WriteResult::Wrote { out, err, .. } => CliAnswer::refuse(1, out.into_iter().chain(err).collect::<Vec<_>>().join("\n")),
        WriteResult::Refused(why) | WriteResult::AdmitDenied(why) => refused(why),
        WriteResult::VersionConflict => store_refused("version conflict"),
        WriteResult::UnknownKey(k) => refused(format!("{k} is not a settings key")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: f64 = 1_800_000_000.0;
    const EXPIRES: &str = "2999-01-01T00:00Z";

    fn lease_text(seat: &str, expires: &str, skips: Option<&str>) -> String {
        match skips {
            Some(s) => format!("seat={seat}; fix=task/1 batch; granted_by=the-owner; expires={expires}; skips={s}"),
            None => format!("seat={seat}; fix=task/1 batch; granted_by=the-owner; expires={expires}"),
        }
    }

    fn w(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn parse_args_matches_gen3() {
        assert_eq!(parse_args(&w(&[])), Err("name pass SEAT or release".to_owned()));
        assert_eq!(parse_args(&w(&["bogus"])), Err("unknown subverb 'bogus'".to_owned()));
        assert_eq!(parse_args(&w(&["pass"])), Err("pass names the seat it hands the lease to".to_owned()));
        assert_eq!(parse_args(&w(&["pass", "--fix", "x"])), Err("pass names the seat it hands the lease to".to_owned()));
        assert_eq!(parse_args(&w(&["pass", "next", "--bogus", "x"])), Err("unknown or incomplete argument '--bogus'".to_owned()));
        assert_eq!(parse_args(&w(&["pass", "next", "--fix"])), Err("unknown or incomplete argument '--fix'".to_owned()));
        assert_eq!(parse_args(&w(&["pass", "next", "--fix", "a", "--fix", "b"])), Err("unknown or incomplete argument '--fix'".to_owned()));
        assert_eq!(parse_args(&w(&["release", "--fix", "x"])), Err("unknown or incomplete argument '--fix'".to_owned()));
        assert_eq!(
            parse_args(&w(&["pass", "next", "--fix", "new fix", "--because", "done"])),
            Ok(Sub::Pass { to: "next".into(), fix: Some("new fix".into()), because: Some("done".into()) })
        );
        assert_eq!(
            parse_args(&w(&["release", "--because", "done"])),
            Ok(Sub::Release { because: Some("done".into()) })
        );
    }

    #[test]
    fn handed_passes_seat_and_drops_skips() {
        let text = lease_text("holder-seat", EXPIRES, Some("FAB_SECRET_SKIP,FAB_IDENTITY_SKIP"));
        let new = handed(&text, "holder-seat", "next-seat", None, NOW).expect("handed");
        let (got, why) = parse_lease(&new);
        assert!(why.is_none());
        let got = got.expect("parsed");
        let old = parse_lease(&text).0.expect("old");
        assert_eq!(got.seat, "next-seat");
        assert_eq!((got.granted_by, got.until, got.expires), (old.granted_by, old.until, old.expires));
        assert!(got.skips.is_empty());
        assert!(!new.contains("skips="));
        assert_eq!(dropped_skips(&text), vec!["FAB_SECRET_SKIP", "FAB_IDENTITY_SKIP"]);
        assert!(dropped_skips(&lease_text("holder-seat", EXPIRES, None)).is_empty());
        assert_eq!(got.fix, "task/1 batch, passed by holder-seat to next-seat at 2027-01-15T08:00Z");
    }

    #[test]
    fn fix_override_refuses_semicolon_and_newline() {
        let text = lease_text("holder-seat", EXPIRES, None);
        let new = handed(&text, "holder-seat", "next-seat", Some("task/2 next batch"), NOW).expect("handed");
        let got = parse_lease(&new).0.expect("parsed");
        assert!(got.fix.starts_with("task/2 next batch, passed by"));
        let err = handed(&text, "holder-seat", "next-seat", Some("a; seat=me"), NOW).unwrap_err();
        assert!(err.contains("';'"), "{err}");
        let err_nl = handed(&text, "holder-seat", "next-seat", Some("a\nseat=me"), NOW).unwrap_err();
        assert!(err_nl.contains("newline"), "{err_nl}");
    }

    #[test]
    fn refusals_name_holder_and_grant_path() {
        let cases = [
            (lease_text("holder-seat", EXPIRES, None), "other-seat", "holder-seat's"),
            (lease_text("holder-seat", "2019-01-01T00:00Z", None), "holder-seat", "expired"),
            ("seat=holder-seat; nonsense".to_owned(), "holder-seat", "does not read"),
            (String::new(), "holder-seat", "no seat holds"),
        ];
        for (text, seat, said) in cases {
            let err = handed(&text, seat, "next-seat", None, NOW).unwrap_err();
            assert!(err.contains(said) && err.contains("identity.add"), "{err}");
            let rel = released(&text, seat, NOW).expect("released refusal");
            assert!(rel.contains(said), "{rel}");
        }
        assert!(released(&lease_text("holder-seat", EXPIRES, None), "holder-seat", NOW).is_none());
        assert!(handed(&lease_text("holder-seat", EXPIRES, None), "holder-seat", "holder-seat", None, NOW).unwrap_err().contains("already holds"));
        assert!(handed(&lease_text("holder-seat", EXPIRES, None), "holder-seat", "a b", None, NOW).unwrap_err().contains("not one seat's name"));
    }

    #[test]
    fn iso_instant_parses_zones_and_rejects_naive() {
        assert_eq!(parse_iso_instant_with_tz("2027-01-15T08:00Z"), Some(1_800_000_000.0));
        assert_eq!(parse_iso_instant_with_tz("2027-01-15T08:00:00+00:00"), Some(1_800_000_000.0));
        assert_eq!(parse_iso_instant_with_tz("2027-01-15T10:00+02:00"), Some(1_800_000_000.0));
        assert_eq!(parse_iso_instant_with_tz("2027-01-15T08:00"), None);
        assert_eq!(parse_iso_instant_with_tz("not-a-date"), None);
        for raw in [
            "2027-01-15T08:00+5:30",
            "2027-01-15T08:00+05:3",
            "2027-01-15T08:00+005:30",
            "2027-01-15T08:00+05:30:5",
            "2027-01-15T08:00.5Z",
        ] {
            assert_eq!(parse_iso_instant_with_tz(raw), None, "{raw}");
        }
        assert_eq!(parse_iso_instant_with_tz("2027-01-15T08:00:00.5Z"), Some(1_800_000_000.5));
    }

    #[test]
    fn passed_already_is_passer_only_and_live_only() {
        let text = handed(&lease_text("holder-seat", EXPIRES, None), "holder-seat", "next-seat", None, NOW).expect("handed");
        let parsed = parse_lease(&text).0;
        assert!(passed_already(parsed.as_ref(), "holder-seat", "next-seat", NOW));
        assert!(!passed_already(parsed.as_ref(), "other-seat", "next-seat", NOW));
        assert!(!passed_already(parsed.as_ref(), "next-seat", "next-seat", NOW));
        let parsed_exp = parse_lease(&lease_text("next-seat", "2019-01-01T00:00Z", None)).0;
        assert!(!passed_already(parsed_exp.as_ref(), "holder-seat", "next-seat", NOW));
    }

    #[test]
    fn writes_classifier_matches_pass_release_only() {
        assert!(!writes(&w(&[])));
        assert!(!writes(&w(&["--help"])));
        assert!(!writes(&w(&["-h"])));
        assert!(!writes(&w(&["bogus"])));
        assert!(!writes(&w(&["pass", "--help"])));
        assert!(writes(&w(&["pass", "next-seat"])));
        assert!(writes(&w(&["release"])));
    }
}
