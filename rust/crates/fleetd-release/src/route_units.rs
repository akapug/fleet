
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use serde::Serialize;
use serde_json::{Map, Value};

use crate::{release_follower::LIVE_LINK, units, ReleaseError};

/// The first line of every fragment the installers write.
pub(crate) const UNIT_MARK: &str = "# fleet route unit: ";
pub(crate) const OLD_UNIT_MARK: &str = "# fleet route unit: ";

const SCHEDULER_ARGV: &str = "fabd_node.argv";
const SCHEDULER_EVERY: &str = "fabd_node.every";

/// Canonical built-in timer defaults (matches `go/kept-client/routes.json` `timers`).
/// When a timer row omits `argv`, `at`/`every`, or `timeout_s`, its canonical default is used.
fn canonical_timer_keys(id: &str) -> Option<(&'static str, Cadence<'static>, TimeoutSpec<'static>)> {
    match id {
        "burndown" => Some(("burndown.argv", Cadence::Daily(TextSpec::Key("burndown.at")), TimeoutSpec::Literal(600))),
        "calibrate" => Some(("calibrate.argv", Cadence::Interval(TextSpec::Key("calibrate.every")), TimeoutSpec::Literal(1800))),
        "console_follow" => Some(("consolefollow.argv", Cadence::Interval(TextSpec::Key("consolefollow.every")), TimeoutSpec::Literal(3600))),
        "corpus" => Some(("corpus.argv", Cadence::Daily(TextSpec::Key("corpus.at")), TimeoutSpec::Literal(3600))),
        _ => None,
    }
}

/// `release` always names the selected immutable artifact, even when the units run through
/// a literal `live` link. Use `Pinned` with the validated estate scope for staging/bed;
/// the caller also certifies the named artifact before a pinned production install.
#[derive(Clone, Copy, Debug)]
pub enum RenderTarget<'a> {
    Live {
        estate_root: &'a Path,
        release: &'a Path,
    },
    Pinned {
        release: &'a Path,
        scope: Option<&'a str>,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RouteUnitKind {
    Service,
    Timer,
    Path,
}

#[derive(Debug, Eq, PartialEq, Serialize)]
pub struct RouteUnitFile {
    pub name: String,
    pub kind: RouteUnitKind,
    pub body: String,
}

#[derive(Debug, Eq, PartialEq, Serialize)]
pub struct RouteUnitPlan {
    /// In filename order, independent of the route identifiers or input order.
    pub files: Vec<RouteUnitFile>,
}

/// Render the `timers` member of a retained routes document. `lookup` returns each
/// effective setting for the supplied immutable artifact (site value over shipped
/// default, with catalog bounds checked before returning). `None` is not a fallback
/// for required row settings; the two service tier keys keep the predecessor defaults
/// for artifacts that predate those keys. No path is opened or canonicalized here.
pub fn render_route_units(
    routes: &Value,
    target: RenderTarget<'_>,
    fleet_home: &Path,
    mut lookup: impl FnMut(&Path, &str) -> Result<Option<Value>, ReleaseError>,
) -> Result<RouteUnitPlan, ReleaseError> {
    let document = routes
        .as_object()
        .ok_or_else(|| invalid("routes.json is not an object"))?;
    let Some(timers) = document.get("timers") else {
        return Ok(RouteUnitPlan { files: Vec::new() });
    };
    let timers = timers
        .as_object()
        .ok_or_else(|| invalid("routes.json timers is not an object"))?;
    let (release, live, scope) = match target {
        RenderTarget::Live {
            estate_root,
            release,
        } => (release, Some(estate_root.join(LIVE_LINK)), None),
        RenderTarget::Pinned { release, scope } => (
            release,
            None,
            scope.map(units::validate_estate_scope).transpose()?,
        ),
    };
    let release_text = artifact_path(release, "selected release")?;
    let live = live
        .as_deref()
        .map(|p| path_text(p, "estate live link"))
        .transpose()?;
    let fleet_home = path_text(fleet_home, "fleet home")?;
    let mut files = Vec::new();
    let mut names = BTreeSet::new();
    for (id, value) in timers {
        let row = TimerRow::parse(id, value)?;
        if !names.insert(row.unit) {
            return Err(invalid(format!("timer {id}: duplicate unit {}", row.unit)));
        }
        let scheduler_row =
            matches!(row.argv, ListSpec::Key(k) if k == SCHEDULER_ARGV) || id == "fabd_node" || row.unit == "fleet-fabd-node";
        let mut settings = |key: &str| lookup(release, key);
        let setting = |value: Option<Value>, key: &str| {
            value.ok_or_else(|| row.bad(format!("missing setting {key}")))
        };
        let argv_label = row.argv.label("argv");
        let raw_argv = match row.argv {
            ListSpec::Key(key) => setting(settings(key)?, key)?,
            ListSpec::Literal(v) => v.clone(),
        };
        let mut argv = raw_argv
            .as_array()
            .filter(|words| !words.is_empty())
            .and_then(|words| words.iter().map(Value::as_str).collect::<Option<Vec<_>>>())
            .ok_or_else(|| {
                row.bad(format!(
                    "{argv_label} must be nonempty plain ExecStart words"
                ))
            })?;
        // Read the explicit scheduler pin as the native pass does, including --release=.
        // For other rows a release option can take a SHA rather than a path; preserve it.
        let scheduler_pin = if scheduler_row {
            scheduler_pin(&row, &argv)?
        } else {
            None
        };
        let explicit_pin = if scheduler_row {
            scheduler_pin.is_some()
        } else {
            argv.iter()
                .skip(1)
                .any(|w| *w == "--release" || w.starts_with("--release="))
        };
        let scheduler_pin_path =
            scheduler_pin.map(|(_, pin)| expand(pin, release_text, fleet_home));
        if let Some(path) = scheduler_pin_path.as_deref() {
            let path = artifact_path(Path::new(path), "explicit scheduler --release")?;
            if live.is_none() && path != release_text {
                return Err(
                    row.bad("scheduler --release does not match the selected pinned artifact")
                );
            }
        }
        // As in the predecessor, --release selects the scheduler payload, not the executable
        // that interprets and checks it. Never turn an argument path into a new ExecStart root.
        let run_root = if explicit_pin {
            release_text
        } else {
            live.unwrap_or(release_text)
        };
        if scheduler_row {
            if !explicit_pin && live.is_none() {
                // The native pass would otherwise select the production live link even when
                // its executable came from a staged or pinned artifact.
                argv.extend(["--release", "{release}"]);
            }
            // Make the guard part of this fragment's contract. An older executable fails on
            // the unfamiliar flag instead of silently running an unguarded scheduler follow.
            argv.push("--require-schema-check");
        }
        let argv: Vec<_> = argv
            .into_iter()
            .enumerate()
            .map(|(i, w)| {
                let root = if scheduler_pin.is_some_and(|(pin_i, _)| pin_i == i) {
                    release_text
                } else {
                    run_root
                };
                expand(w, root, fleet_home)
            })
            .collect();
        if !argv.iter().all(|w| expanded_word(w)) || !command_word(&argv[0]) {
            return Err(row.bad(format!("{argv_label} has unsafe expanded ExecStart words")));
        }
        if scheduler_row && argv[0] != format!("{run_root}/bin/fleetd") {
            return Err(row.bad("scheduler ExecStart must use the chosen artifact's native fleetd"));
        }
        if (live.is_none() || explicit_pin)
            && argv
                .iter()
                .any(|w| live_path(w.split_once('=').map_or(w.as_str(), |(_, v)| v)))
        {
            return Err(row.bad("pinned unit argv refers to a live link"));
        }
        let timeout = match row.timeout {
            TimeoutSpec::Literal(secs) => secs,
            TimeoutSpec::Key(key) => positive(&setting(settings(key)?, key)?)
                .ok_or_else(|| row.bad(format!("{key} must be positive whole seconds")))?,
        };
        const SERVICE_TIER_SLICE: &str = "fleet.slice";
        let slice = SERVICE_TIER_SLICE;
        const PASS_MEMORY_MAX_GB: u64 = 2;
        let memory = PASS_MEMORY_MAX_GB;
        let service = units::scoped_unit_name(scope.as_deref(), &format!("{}.service", row.unit))?;
        let timer = units::scoped_unit_name(scope.as_deref(), &format!("{}.timer", row.unit))?;
        let stem = service
            .strip_suffix(".service")
            .expect("scoped service suffix");
        let mut extra = String::new();
        if let Some(scope) = &scope {
            extra.push_str(&format!("Environment=FLEET_ESTATE_SCOPE={scope}\n"));
        }
        if !row.success.is_empty() {
            extra.push_str(&format!("SuccessExitStatus={}\n", row.success.join(" ")));
        }
        if row.scheduled {
            extra.push_str(&format!("Environment=FLEETD_SCHEDULED={stem}\n"));
        }
        let service_text = format!(
            "{UNIT_MARK}{service}\n[Unit]\nDescription={stem} for release pair {run_root}\n\n[Service]\nType=oneshot\nWorkingDirectory={run_root}\n{extra}Environment=PYTHONDONTWRITEBYTECODE=1\nNice=19\nIOSchedulingClass=idle\nCPUQuota=50%\nSlice={slice}\nMemoryMax={memory}G\nMemorySwapMax=0\nTimeoutStartSec={timeout}\nExecStart={}\n",
            argv.join(" "),
        );
        let cadence_val: String = match row.cadence.spec() {
            TextSpec::Literal(lit) => match settings(lit)? {
                Some(v) => v.as_str().ok_or_else(|| row.bad("cadence is not text"))?.to_owned(),
                None => lit.to_owned(),
            },
            TextSpec::Key(k) => {
                let cadence_key = if scheduler_row && k.is_empty() { SCHEDULER_EVERY } else { k };
                setting(settings(cadence_key)?, cadence_key)?
                    .as_str()
                    .ok_or_else(|| row.bad("cadence is not text"))?
                    .to_owned()
            }
        };
        let cadence = cadence_val.as_str();
        let (description, trigger) = match row.cadence {
            Cadence::Daily(_) if clock(cadence) => (
                format!("daily at {cadence}"),
                format!("OnCalendar=*-*-* {cadence}:00\nPersistent=true\nRandomizedDelaySec=120"),
            ),
            Cadence::Interval(_)
                if span(cadence) && cadence.bytes().any(|b| matches!(b, b'1'..=b'9')) =>
            {
                let mut start = |spec: Option<TextSpec<'_>>, default: &str| -> Result<String, ReleaseError> {
                    match spec {
                        None => Ok(default.to_owned()),
                        Some(TextSpec::Literal(lit)) => {
                            let resolved = match settings(lit)? {
                                Some(v) => v
                                    .as_str()
                                    .ok_or_else(|| row.bad(format!("{lit} must be a systemd time span")))?
                                    .to_owned(),
                                None => lit.to_owned(),
                            };
                            if span(&resolved) { Ok(resolved) } else { Err(row.bad(format!("{lit} must be a systemd time span"))) }
                        }
                        Some(TextSpec::Key(key)) => {
                            let value = setting(settings(key)?, key)?;
                            value
                                .as_str()
                                .filter(|s| span(s))
                                .map(str::to_owned)
                                .ok_or_else(|| row.bad(format!("{key} must be a systemd time span")))
                        }
                    }
                };
                let boot = start(row.boot, "15min")?;
                let spread = start(row.spread, "120")?;
                (
                    format!("every {cadence}"),
                    format!(
                        "OnBootSec={boot}\nRandomizedDelaySec={spread}\nOnUnitActiveSec={cadence}"
                    ),
                )
            }
            _ => {
                return Err(row.bad(format!(
                    "invalid cadence {cadence:?} for {}",
                    row.cadence.label()
                )))
            }
        };
        // AccuracySec: systemd's 1 min default coalesces a short cadence (the land board's 20 s pass ran every
        // ~minute without it), so a row whose clock must hold names the setting that bounds the slack.
        let trigger = match row.accuracy {
            None => trigger,
            Some(key) => {
                let value = setting(settings(key)?, key)?;
                let slack = value
                    .as_str()
                    .filter(|s| span(s))
                    .ok_or_else(|| row.bad(format!("{key} must be a systemd time span")))?;
                format!("{trigger}\nAccuracySec={slack}")
            }
        };
        let timer_text = format!("{UNIT_MARK}{timer}\n[Unit]\nDescription={stem} {description}\n\n[Timer]\n{trigger}\nUnit={service}\n\n[Install]\nWantedBy=timers.target\n");
        if let Some(watch) = row.watch {
            let watch_label = watch.label("watch");
            let watch_value = match watch {
                ListSpec::Key(key) => setting(settings(key)?, key)?,
                ListSpec::Literal(v) => v.clone(),
            };
            let paths = watch_value
                .as_array()
                .filter(|paths| !paths.is_empty())
                .ok_or_else(|| row.bad(format!("{watch_label} must contain watched paths")))?;
            let mut changes = String::new();
            for value in paths {
                let raw = value
                    .as_str()
                    .ok_or_else(|| row.bad(format!("{watch_label} must contain text paths")))?;
                let path = match raw.strip_prefix('~') {
                    Some(s) if s.is_empty() || s.starts_with('/') => {
                        let parent = Path::new(fleet_home)
                            .parent()
                            .ok_or_else(|| row.bad("fleet home has no parent for ~"))?;
                        PathBuf::from(format!("{}{s}", parent.display()))
                    }
                    _ => PathBuf::from(raw),
                };
                changes.push_str(&format!("PathChanged={}\n", path_text(&path, watch_label)?));
            }
            let name = units::scoped_unit_name(scope.as_deref(), &format!("{}.path", row.unit))?;
            let body = format!("{UNIT_MARK}{name}\n[Unit]\nDescription={stem} on a change of a watched path\n\n[Path]\n{changes}Unit={service}\n\n[Install]\nWantedBy=paths.target\n");
            files.push(RouteUnitFile {
                name,
                kind: RouteUnitKind::Path,
                body,
            });
        }
        files.push(RouteUnitFile {
            name: service,
            kind: RouteUnitKind::Service,
            body: service_text,
        });
        files.push(RouteUnitFile {
            name: timer,
            kind: RouteUnitKind::Timer,
            body: timer_text,
        });
    }
    files.sort_unstable_by(|a, b| a.name.cmp(&b.name));
    Ok(RouteUnitPlan { files })
}

#[derive(Clone, Copy)]
enum ListSpec<'a> {
    Key(&'a str),
    Literal(&'a Value),
}

impl<'a> ListSpec<'a> {
    fn label(self, field: &'static str) -> &'a str {
        match self { Self::Key(k) => k, Self::Literal(_) => field }
    }
}

#[derive(Clone, Copy)]
enum TimeoutSpec<'a> {
    Key(&'a str),
    Literal(u64),
}

#[derive(Clone, Copy)]
enum TextSpec<'a> {
    Key(&'a str),
    Literal(&'a str),
}

impl<'a> TextSpec<'a> {
    /// Matches `go/staging/timers.go` and `checks/settingsreaders.go`: a dotted string names a setting key; any other nonempty text is a literal value.
    fn parse(raw: &'a str) -> Self {
        if raw.contains('.') { Self::Key(raw) } else { Self::Literal(raw) }
    }
    fn label(self) -> &'a str {
        match self { Self::Key(s) | Self::Literal(s) => s }
    }
}

struct TimerRow<'a> {
    id: &'a str,
    unit: &'a str,
    argv: ListSpec<'a>,
    timeout: TimeoutSpec<'a>,
    cadence: Cadence<'a>,
    boot: Option<TextSpec<'a>>,
    spread: Option<TextSpec<'a>>,
    accuracy: Option<&'a str>,
    watch: Option<ListSpec<'a>>,
    scheduled: bool,
    success: Vec<String>,
}

#[derive(Clone, Copy)]
enum Cadence<'a> {
    Daily(TextSpec<'a>),
    Interval(TextSpec<'a>),
}

impl<'a> Cadence<'a> {
    fn spec(self) -> TextSpec<'a> {
        match self { Self::Daily(s) | Self::Interval(s) => s }
    }
    fn label(self) -> &'a str { self.spec().label() }
}

impl<'a> TimerRow<'a> {
    fn parse(id: &'a str, value: &'a Value) -> Result<Self, ReleaseError> {
        let bad = |msg: &str| invalid(format!("timer {id}: {msg}"));
        let doc = value
            .as_object()
            .ok_or_else(|| bad("row must be an object"))?;
        fn text<'a>(doc: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
            doc.get(key)?.as_str().filter(|s| !s.is_empty())
        }
        let opt = |key| {
            doc.get(key)
                .map(|_| {
                    text(doc, key)
                        .ok_or_else(|| invalid(format!("timer {id}: {key} must be nonempty text")))
                })
                .transpose()
        };
        let required = |key| opt(key)?.ok_or_else(|| invalid(format!("timer {id}: missing {key}")));
        let unit = required("unit")?;
        let suffix = unit
            .strip_prefix("fleet-")
            .or_else(|| unit.strip_prefix("fab-"));
        if !suffix.is_some_and(|s| {
            !s.is_empty()
                && s.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        }) || unit.ends_with("-front")
            || unit.starts_with("fleet-scope-")
            || unit.starts_with("fab-scope-")
        {
            return Err(bad(
                "unit must name an unscoped fleet-/fab- timer, not a front",
            ));
        }
        let defaults = canonical_timer_keys(id);
        let boot = opt("boot")?.map(TextSpec::parse);
        let spread = opt("spread")?.map(TextSpec::parse);
        let cadence = match (opt("at")?, opt("every")?) {
            (Some(k), None) if boot.is_none() && spread.is_none() => Cadence::Daily(TextSpec::parse(k)),
            (None, Some(k)) => Cadence::Interval(TextSpec::parse(k)),
            (None, None) if boot.is_none() && spread.is_none() => match defaults {
                Some((_, c, _)) => c,
                None => {
                    return Err(bad(
                        "exactly one of at/every is required; boot/spread are interval-only",
                    ))
                }
            },
            _ => {
                return Err(bad(
                    "exactly one of at/every is required; boot/spread are interval-only",
                ))
            }
        };
        let scheduled = match doc.get("scheduled") {
            None => false,
            Some(Value::Bool(true)) => true,
            _ => return Err(bad("scheduled must be true or absent")),
        };
        let mut success = Vec::new();
        if let Some(value) = doc.get("success_exit") {
            let codes = value
                .as_array()
                .map_or_else(|| std::slice::from_ref(value), Vec::as_slice);
            if codes.is_empty() {
                return Err(bad("success_exit must contain whole exit codes 1–255"));
            }
            for code in codes {
                let code = positive(code)
                    .filter(|n| *n <= 255)
                    .ok_or_else(|| bad("success_exit must contain whole exit codes 1–255"))?;
                success.push(code.to_string());
            }
        }
        Ok(Self {
            id,
            unit,
            argv: match doc.get("argv") {
                Some(Value::String(k)) if !k.is_empty() => ListSpec::Key(k.as_str()),
                Some(v @ Value::Array(_)) => ListSpec::Literal(v),
                Some(_) => return Err(invalid(format!("timer {id}: argv must be nonempty text or word list"))),
                None => defaults
                    .map(|(a, _, _)| ListSpec::Key(a))
                    .ok_or_else(|| invalid(format!("timer {id}: missing argv")))?,
            },
            timeout: match doc.get("timeout_s") {
                Some(v) => {
                    if let Some(secs) = positive(v) {
                        TimeoutSpec::Literal(secs)
                    } else if let Some(k) = v.as_str().filter(|s| !s.is_empty()) {
                        TimeoutSpec::Key(k)
                    } else {
                        return Err(invalid(format!("timer {id}: timeout_s must be positive whole seconds or a setting key")));
                    }
                }
                None => defaults
                    .map(|(_, _, t)| t)
                    .ok_or_else(|| invalid(format!("timer {id}: missing timeout_s")))?,
            },
            cadence,
            boot,
            spread,
            accuracy: opt("accuracy")?,
            watch: match doc.get("watch") {
                None => None,
                Some(Value::String(k)) if !k.is_empty() => Some(ListSpec::Key(k.as_str())),
                Some(v @ Value::Array(_)) => Some(ListSpec::Literal(v)),
                Some(_) => return Err(invalid(format!("timer {id}: watch must be nonempty text or path list"))),
            },
            scheduled,
            success,
        })
    }

    fn bad(&self, message: impl std::fmt::Display) -> ReleaseError {
        invalid(format!("timer {} ({}): {message}", self.id, self.unit))
    }
}

fn invalid(message: impl Into<String>) -> ReleaseError {
    ReleaseError::Usage(message.into())
}

fn positive(value: &Value) -> Option<u64> {
    value.as_u64().filter(|n| *n > 0)
}

fn plain(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'/' | b'-')
}

fn path_text<'a>(path: &'a Path, label: &str) -> Result<&'a str, ReleaseError> {
    path.to_str()
        .filter(|p| {
            p.starts_with('/')
                && p.bytes().all(plain)
                && !p.split('/').any(|s| matches!(s, "." | ".."))
        })
        .ok_or_else(|| {
            invalid(format!(
                "{label} must be an absolute plain systemd path: {path:?}"
            ))
        })
}

fn live_path(word: &str) -> bool {
    word.starts_with('/') && word.split('/').any(|s| s == LIVE_LINK)
}

fn artifact_path<'a>(path: &'a Path, label: &str) -> Result<&'a str, ReleaseError> {
    let text = path_text(path, label)?;
    if live_path(text) || text.ends_with('/') {
        return Err(invalid(format!(
            "{label} must name an immutable artifact, not a live link or directory prefix"
        )));
    }
    Ok(text)
}

fn expanded_word(word: &str) -> bool {
    // Validate the string systemd will receive. Unexpanded placeholders and systemd
    // quoting, specifiers and environment substitutions are not plain argv words.
    !word.is_empty() && word.bytes().all(|b| plain(b) || b == b'=')
}

fn command_word(word: &str) -> bool {
    !word.starts_with('-')
        && !word.contains('=')
        && (!word.contains('/') || word.starts_with('/'))
        && !word.split('/').any(|s| matches!(s, "." | ".."))
}

fn expand(word: &str, release: &str, fleet_home: &str) -> String {
    word.replace("{release}", release)
        .replace("{fleet_home}", fleet_home)
}

/// Locate the scheduler pin operand without changing flag spelling or order.
/// Only the native follow command accepts the pin we add for scoped/pinned output.
fn scheduler_pin<'a>(
    row: &TimerRow<'_>,
    argv: &[&'a str],
) -> Result<Option<(usize, &'a str)>, ReleaseError> {
    if argv.get(1..4) != Some(&["tick", "fabd_node", "follow"][..]) {
        return Err(row.bad("scheduler argv must run fleetd tick fabd_node follow"));
    }
    let mut tail = argv.iter().copied().enumerate().skip(4);
    let mut pin = None;
    let mut home = None;
    while let Some((i, word)) = tail.next() {
        if word == "--plan" {
            continue;
        }
        let (key, inline) = word
            .split_once('=')
            .map_or((word, None), |(k, v)| (k, Some((i, v))));
        let slot = match key {
            "--release" => &mut pin,
            "--fleet-home" => &mut home,
            _ => return Err(row.bad(format!("unknown scheduler argument {word}"))),
        };
        let value = inline
            .or_else(|| tail.next())
            .filter(|(_, v)| !v.is_empty() && !v.starts_with('-'))
            .ok_or_else(|| row.bad(format!("scheduler {key} requires a path")))?;
        if slot.replace(value).is_some() {
            return Err(row.bad(format!("duplicate scheduler argument {key}")));
        }
    }
    if home.is_none() {
        return Err(row.bad("scheduler --fleet-home is required"));
    }
    Ok(pin)
}

fn clock(value: &str) -> bool {
    matches!(value.as_bytes(), [a @ b'0'..=b'2', b @ b'0'..=b'9', b':', b'0'..=b'5', b'0'..=b'9'] if *a != b'2' || *b <= b'3')
}

fn span(value: &str) -> bool {
    value.split(' ').all(|part| {
        let whole = part.bytes().take_while(u8::is_ascii_digit).count();
        if whole == 0 {
            return false;
        }
        let mut suffix = &part[whole..];
        if let Some(fraction) = suffix.strip_prefix('.') {
            let digits = fraction.bytes().take_while(u8::is_ascii_digit).count();
            if digits == 0 {
                return false;
            }
            suffix = &fraction[digits..];
        }
        matches!(
            suffix,
            "" | "us"
                | "usec"
                | "ms"
                | "msec"
                | "s"
                | "sec"
                | "second"
                | "seconds"
                | "m"
                | "min"
                | "minute"
                | "minutes"
                | "h"
                | "hr"
                | "hour"
                | "hours"
                | "d"
                | "day"
                | "days"
                | "w"
                | "week"
                | "weeks"
                | "M"
                | "month"
                | "months"
                | "y"
                | "year"
                | "years"
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const ESTATE: &str = "/private/estate";
    const RELEASE: &str = "/private/estate/releases/selected";
    const HELD: &str = "/private/estate/releases/held";
    const STAGING: &str = "/private/estate/releases-staging/candidate";
    const HOME: &str = "/private/user/.fleet";

    fn live(release: &str) -> RenderTarget<'_> {
        RenderTarget::Live {
            estate_root: Path::new(ESTATE),
            release: Path::new(release),
        }
    }

    fn stage() -> RenderTarget<'static> {
        RenderTarget::Pinned {
            release: Path::new(STAGING),
            scope: Some("try-it"),
        }
    }

    fn render(
        routes: &Value,
        target: RenderTarget<'_>,
        settings: &Value,
    ) -> Result<RouteUnitPlan, ReleaseError> {
        render_route_units(routes, target, Path::new(HOME), |_, key| {
            Ok(settings.get(key).cloned())
        })
    }

    fn text<'a>(plan: &'a RouteUnitPlan, name: &str) -> &'a str {
        &plan
            .files
            .iter()
            .find(|f| f.name == name)
            .unwrap_or_else(|| panic!("{name} was not rendered"))
            .body
    }

    fn scheduler() -> (Value, Value) {
        (
            json!({"timers":{"fabd_node":{"unit":"fleet-fabd-node", "argv":SCHEDULER_ARGV, "every":"period", "timeout_s":"timeout"}}}),
            json!({"fabd_node.argv":["{release}/bin/fleetd", "tick", "fabd_node", "follow", "--fleet-home", "{fleet_home}"], "period":"10min", "timeout":600}),
        )
    }

    #[test]
    fn scheduler_follows_live_or_keeps_deliberate_pin_and_binds_staging() {
        let (routes, mut settings) = scheduler();
        let default = render(&routes, live(RELEASE), &settings).unwrap();
        assert_eq!(default, render(&routes, live(HELD), &settings).unwrap());
        let body = text(&default, "fleet-fabd-node.service");
        assert!(
            body.contains(&format!(
                "\nExecStart={ESTATE}/live/bin/fleetd tick fabd_node follow --fleet-home {HOME} --require-schema-check\n"
            )),
            "{body}"
        );
        assert!(body.starts_with(&format!("# fleet route unit: fleet-fabd-node.service\n[Unit]\nDescription=fleet-fabd-node for release pair {ESTATE}/live\n")));
        assert!(body.contains(&format!("\nWorkingDirectory={ESTATE}/live\n")));
        assert!(!body.contains(RELEASE));
        let staged = render(&routes, stage(), &settings).unwrap();
        let body = text(&staged, "fleet-scope-try-it--fabd-node.service");
        assert!(body.contains(&format!("\nExecStart={STAGING}/bin/fleetd tick fabd_node follow --fleet-home {HOME} --release {STAGING} --require-schema-check\n")), "{body}");
        assert!(!body.contains("/live/"));
        assert!(text(&staged, "fleet-scope-try-it--fabd-node.timer")
            .contains("\nUnit=fleet-scope-try-it--fabd-node.service\n"));

        let argv = settings[SCHEDULER_ARGV].as_array_mut().unwrap();
        argv.push(json!(format!("--release={HELD}")));
        argv.push(json!("--plan"));
        let pinned = render(&routes, live(RELEASE), &settings).unwrap();
        let body = text(&pinned, "fleet-fabd-node.service");
        assert!(body.contains(&format!("\nExecStart={RELEASE}/bin/fleetd tick fabd_node follow --fleet-home {HOME} --release={HELD} --plan --require-schema-check\n")), "{body}");
        assert!(!body.contains("/live/"));
        assert!(render(&routes, stage(), &settings)
            .unwrap_err()
            .to_string()
            .contains("selected pinned artifact"));

        settings[SCHEDULER_ARGV][6] = json!(format!("--release={ESTATE}/live"));
        assert!(render(&routes, live(RELEASE), &settings)
            .unwrap_err()
            .to_string()
            .contains("immutable artifact"));
        settings[SCHEDULER_ARGV][6] = json!("--release={release}/pinned");
        let nested = render(&routes, live(RELEASE), &settings).unwrap();
        assert!(text(&nested, "fleet-fabd-node.service").contains(&format!(
            "--release={RELEASE}/pinned --plan --require-schema-check\n"
        )));
    }

    fn other_routes() -> (Value, Value) {
        (
            json!({"timers":{
                "a_daily":{"unit":"fleet-z-daily", "argv":"daily.argv", "at":"daily.at", "timeout_s":"time", "scheduled":true, "success_exit":[3,7]},
                "z_path":{"unit":"fab-a-watching", "argv":"path.argv", "every":"path.every", "boot":"path.boot", "spread":"path.spread", "watch":"path.watch", "timeout_s":"time"}
            }}),
            json!({
                "daily.argv":["{release}/bin/fleetd", "tick", "daily"], "daily.at":"05:52",
                "path.argv":["{release}/entry-points/fab", "watch", "--home={fleet_home}"], "path.every":"1h 30.5min", "path.boot":"3min", "path.spread":"0", "path.watch":["~/.settings/selected", "/tmp/clock"],
                "time":47
            }),
        )
    }

    #[test]
    fn rendered_text_keeps_cadence_paths_scope_order_and_effective_settings() {
        let (routes, settings) = other_routes();
        let plan = render_route_units(&routes, stage(), Path::new(HOME), |artifact, key| {
            assert_eq!(artifact, Path::new(STAGING));
            Ok(settings.get(key).cloned())
        })
        .unwrap();
        let names: Vec<_> = plan
            .files
            .iter()
            .map(|f| (f.name.as_str(), f.kind))
            .collect();
        assert_eq!(
            names,
            [
                ("fab-scope-try-it--a-watching.path", RouteUnitKind::Path),
                (
                    "fab-scope-try-it--a-watching.service",
                    RouteUnitKind::Service
                ),
                ("fab-scope-try-it--a-watching.timer", RouteUnitKind::Timer),
                ("fleet-scope-try-it--z-daily.service", RouteUnitKind::Service),
                ("fleet-scope-try-it--z-daily.timer", RouteUnitKind::Timer),
            ]
        );
        for (name, kind) in &names {
            let body = text(&plan, name);
            match kind {
                RouteUnitKind::Path => {
                    assert!(body.contains("\n[Install]\nWantedBy=paths.target\n"))
                }
                RouteUnitKind::Timer => {
                    assert!(body.contains("\n[Install]\nWantedBy=timers.target\n"))
                }
                RouteUnitKind::Service => assert!(!body.contains("\n[Install]\n")),
            }
        }
        assert!(text(&plan, names[0].0).contains("\nPathChanged=/private/user/.settings/selected\nPathChanged=/tmp/clock\nUnit=fab-scope-try-it--a-watching.service\n"));
        assert!(text(&plan, names[1].0).contains(&format!(
            "\nExecStart={STAGING}/entry-points/fab watch --home={HOME}\n"
        )));
        assert!(text(&plan, names[2].0).contains("\nOnBootSec=3min\nRandomizedDelaySec=0\nOnUnitActiveSec=1h 30.5min\nUnit=fab-scope-try-it--a-watching.service\n"));
        let daily = text(&plan, names[3].0);
        for line in [
            "Environment=FLEET_ESTATE_SCOPE=try-it",
            "Environment=FLEETD_SCHEDULED=fleet-scope-try-it--z-daily",
            "SuccessExitStatus=3 7",
            "Slice=fleet.slice",
            "MemoryMax=2G",
            "TimeoutStartSec=47",
        ] {
            assert!(daily.lines().any(|l| l == line), "{line}: {daily}");
        }
        assert!(text(&plan, names[4].0)
            .contains("\nOnCalendar=*-*-* 05:52:00\nPersistent=true\nRandomizedDelaySec=120\n"));
    }

    #[test]
    fn rejects_bad_route_and_systemd_words_without_a_partial_plan() {
        let (routes, settings) = other_routes();
        for (key, bad) in [
            ("daily.argv", json!(["-/bin/fleetd"])),
            ("daily.argv", json!(["{release}/../bin/fleetd"])),
            ("daily.argv", json!(["{release}/bin/fleetd", "%h"])),
            ("daily.argv", json!(["{release}/bin/fleetd", "{unknown}"])),
            ("daily.argv", json!(["{release}/bin/fleetd", "two words"])),
            ("daily.argv", json!(["{release}/bin/fleetd", "line\nbreak"])),
            ("daily.at", json!("24:00")),
            ("path.every", json!("0.0s")),
            ("path.every", json!("1h  nonsense")),
            ("path.watch", json!(["/tmp/file\nUnit=anything.service"])),
            ("path.watch", json!(["relative/file"])),
            ("time", json!(0)),
            ("time", json!(null)),
        ] {
            let mut effective = settings.clone();
            effective[key] = bad;
            assert!(
                render(&routes, stage(), &effective).is_err(),
                "accepted {key}={}",
                effective[key]
            );
        }
        for (field, bad) in [
            ("unit", json!("fab-a-watching")),
            ("scheduled", json!(false)),
            ("success_exit", json!([0])),
            ("success_exit", json!(null)),
            ("every", json!("path.every")),
        ] {
            let mut malformed = routes.clone();
            malformed["timers"]["a_daily"][field] = bad;
            assert!(
                render(&malformed, live(RELEASE), &settings).is_err(),
                "accepted invalid {field}"
            );
        }
    }

    #[test]
    fn retained_routes_render_against_shipped_catalogs() {
        let routes: Value =
            serde_json::from_str(include_str!("../../../../go/kept-client/routes.json")).unwrap();
        let fleet: Value = serde_json::from_str(fleetd_infra::tree_text!(include_str!("../../fleetd-store/src/settings/shipped_fleet.json")))
        .unwrap();
        let fab: Value = serde_json::from_str(fleetd_infra::tree_text!(include_str!("../../fleetd-store/src/settings/shipped_fab.json")))
        .unwrap();
        let plan = render_route_units(&routes, live(RELEASE), Path::new(HOME), |path, key| {
            assert_eq!(path, Path::new(RELEASE));
            Ok([&fleet, &fab]
                .iter()
                .find_map(|p| p["keys"].get(key)?.get("default").cloned()))
        })
        .unwrap();
        assert_eq!(
            plan.files
                .iter()
                .filter(|f| f.kind == RouteUnitKind::Service)
                .count(),
            routes["timers"].as_object().unwrap().len()
        );
        assert!(text(&plan, "fleet-autoswitch.path")
            .contains("\nPathChanged=/private/user/.config/orca/claude-profiles/selected-host\n"));
        assert!(text(&plan, "fleet-upstream-watch.service")
            .contains("\nEnvironment=FLEETD_SCHEDULED=fleet-upstream-watch\n"));
    }

    #[test]
    fn canonical_timers_resolve_default_settings() {
        let routes = json!({
            "timers": {
                "burndown": { "unit": "fleet-burndown" },
                "calibrate": { "unit": "fleet-calibrate" },
                "console_follow": { "unit": "fab-console-follow" },
                "corpus": { "unit": "fleet-corpus-backup" }
            }
        });
        let settings = json!({
            "burndown.argv": ["{release}/bin/fleetd", "tick", "burndown", "run"],
            "burndown.at": "23:45",
            "calibrate.argv": ["{release}/bin/fleetd", "tick", "calibrate", "run"],
            "calibrate.every": "2h",
            "consolefollow.argv": ["{release}/bin/fleetd", "tick", "console_follow", "run"],
            "consolefollow.every": "90s",
            "corpus.argv": ["{release}/bin/fleetd", "tick", "corpus", "backup"],
            "corpus.at": "01:15"
        });
        let plan_on = render_route_units(&routes, live(RELEASE), Path::new(HOME), |_, k| {
            Ok(settings.get(k).cloned())
        }).unwrap();
        assert!(text(&plan_on, "fleet-burndown.timer").contains("OnCalendar=*-*-* 23:45:00"));
        assert!(text(&plan_on, "fleet-burndown.service").contains("TimeoutStartSec=600"));
        assert!(text(&plan_on, "fleet-calibrate.timer").contains("OnUnitActiveSec=2h"));
        assert!(text(&plan_on, "fleet-calibrate.service").contains("TimeoutStartSec=1800"));
        assert!(text(&plan_on, "fab-console-follow.timer").contains("OnUnitActiveSec=90s"));
        assert!(text(&plan_on, "fab-console-follow.service").contains("TimeoutStartSec=3600"));
        assert!(text(&plan_on, "fleet-corpus-backup.timer").contains("OnCalendar=*-*-* 01:15:00"));
        assert!(text(&plan_on, "fleet-corpus-backup.service").contains("TimeoutStartSec=3600"));
    }

    #[test]
    fn fabd_node_settings_drive_rendered_units() {
        let routes = json!({
            "timers": {
                "fabd_node": {
                    "unit": "fleet-fabd-node",
                    "argv": SCHEDULER_ARGV,
                    "every": SCHEDULER_EVERY,
                    "timeout_s": 600
                }
            }
        });
        let plan = render(
            &routes,
            live(RELEASE),
            &json!({
                "fabd_node.argv": ["{release}/bin/fleetd", "tick", "fabd_node", "follow", "--fleet-home", "{fleet_home}"],
                "fabd_node.every": "7min"
            }),
        )
        .unwrap();
        assert!(text(&plan, "fleet-fabd-node.timer").contains("\nOnUnitActiveSec=7min\n"));
        assert!(text(&plan, "fleet-fabd-node.service").contains("\nTimeoutStartSec=600\n"));
    }

    #[test]
    fn the_shipped_fabd_node_pass_runs_within_a_minute_of_boot_and_of_the_last_one() {
        let all: Value = serde_json::from_str(include_str!("../../../../go/kept-client/routes.json")).unwrap();
        let routes = json!({ "timers": { "fabd_node": all["timers"]["fabd_node"] } });
        let plan = render(&routes, live(RELEASE), &json!({"fabd_node.argv": ["{release}/bin/fleetd", "tick", "fabd_node", "follow", "--fleet-home", "{fleet_home}"]})).unwrap();
        let timer = text(&plan, "fleet-fabd-node.timer");
        // systemd may hold a timer 1 min past due (AccuracySec), so 30 s is at most 90 s.
        assert!(timer.contains("\nOnBootSec=30s\nRandomizedDelaySec=0\nOnUnitActiveSec=30s\n"), "{timer}");
    }

    #[test]
    fn the_shipped_testsize_pass_runs_once_a_day_and_never_on_an_interval() {
        let all: Value = serde_json::from_str(include_str!("../../../../go/kept-client/routes.json")).unwrap();
        let routes = json!({ "timers": { "testsize": all["timers"]["testsize"] } });
        let plan = render(&routes, live(RELEASE), &json!({})).unwrap();
        let timer = text(&plan, "fleet-testsize.timer");
        assert!(timer.contains("\nOnCalendar=*-*-* "), "one run a day must be a clock hour, not an interval: {timer}");
        assert!(!timer.contains("OnUnitActiveSec"), "an interval fires the once-a-day pass again inside the day: {timer}");
    }

    #[test]
    fn mirror_refresh_settings_drive_rendered_unit_files() {
        let all_routes: Value =
            serde_json::from_str(include_str!("../../../../go/kept-client/routes.json")).unwrap();
        let routes = json!({ "timers": { "mirror_refresh": all_routes["timers"]["mirror_refresh"] } });
        let plan = render(&routes, live(RELEASE), &json!({})).unwrap();
        let svc = text(&plan, "fab-mirror-refresh.service");
        let tmr = text(&plan, "fab-mirror-refresh.timer");
        assert!(
            svc.contains(&format!("\nExecStart={ESTATE}/live/entry-points/fab mirror ensure --all\n")),
            "literal argv must control ExecStart: {svc}"
        );
        assert!(
            svc.contains("\nTimeoutStartSec=1800\n"),
            "literal timeout_s must control TimeoutStartSec: {svc}"
        );
        assert!(
            tmr.contains("\nOnUnitActiveSec=300s\n"),
            "literal every must control OnUnitActiveSec: {tmr}"
        );
        assert!(
            tmr.contains("\nOnBootSec=300s\n"),
            "literal boot must control OnBootSec: {tmr}"
        );
        // Legacy routes.json rows carrying dotted setting keys still resolve through lookup.
        let legacy = json!({ "timers": { "mirror_refresh": {
            "unit": "fab-mirror-refresh", "argv": "legacy.argv", "every": "legacy.every",
            "boot": "legacy.boot", "timeout_s": "legacy.timeout_s"
        }}});
        let legacy_plan = render(&legacy, live(RELEASE), &json!({
            "legacy.argv": ["{release}/entry-points/fab", "mirror", "ensure", "--all", "--quiet"],
            "legacy.every": "15min", "legacy.boot": "90s", "legacy.timeout_s": 420
        })).unwrap();
        assert!(text(&legacy_plan, "fab-mirror-refresh.service").contains("ensure --all --quiet\n"));
        assert!(text(&legacy_plan, "fab-mirror-refresh.timer").contains("\nOnUnitActiveSec=15min\n"));
        assert!(text(&legacy_plan, "fab-mirror-refresh.service").contains("\nTimeoutStartSec=420\n"));
        assert!(text(&legacy_plan, "fab-mirror-refresh.timer").contains("\nOnBootSec=90s\n"));
    }
}
