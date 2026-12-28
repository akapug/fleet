//! One `SettingSpec` per key holds name, product (`fleet` | `fab`), kind/bounds/default,
//! read cadence (`Live` | `AtStart`), one-sentence doc, `was` aliases, and scope.
//! Both `fleetd` and `fabd` read through `SpecReader`, whose getters accept ONLY
//! `&'static SettingSpec` (never a raw `&str`), and `fleetd-store`'s `Catalog` folds
//! every registered spec into its shipped catalogs so `settings get/set/explain` serve
//! every spec offline even when no server runs.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Map, Value};

/// Which settings product owns a key (`fleet` or `fab`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Product {
    Fleet,
    Fab,
}

impl Product {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Fleet => "fleet",
            Self::Fab => "fab",
        }
    }
}

/// When a reader observes changes to a key: live at each use, or once at process start.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ReadCadence {
    Live,
    AtStart,
}

impl ReadCadence {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Live => "live",
            Self::AtStart => "start",
        }
    }

    pub const fn is_at_start(self) -> bool {
        matches!(self, Self::AtStart)
    }
}

/// Override scope a key accepts.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SpecScope {
    Host,
    Project,
}

impl SpecScope {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Host => "host",
            Self::Project => "project",
        }
    }
}

/// Type, bounds/choices, and shipped default for one setting.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum SpecKind {
    Int {
        default: i64,
        min: Option<i64>,
        max: Option<i64>,
    },
    Number {
        default: f64,
        min: Option<f64>,
        max: Option<f64>,
    },
    Bool {
        default: bool,
    },
    Text {
        default: &'static str,
        empty_ok: bool,
    },
    Choice {
        default: &'static str,
        choices: &'static [&'static str],
    },
    Words {
        default: &'static [&'static str],
        empty_ok: bool,
    },
    Ranks {
        default: &'static [(&'static str, i64)],
    },
}

impl SpecKind {
    pub const fn int(default: i64, min: i64, max: i64) -> Self {
        Self::Int {
            default,
            min: Some(min),
            max: Some(max),
        }
    }

    pub const fn number(default: f64, min: f64, max: f64) -> Self {
        Self::Number {
            default,
            min: Some(min),
            max: Some(max),
        }
    }

    pub const fn bool(default: bool) -> Self {
        Self::Bool { default }
    }

    pub const fn text(default: &'static str) -> Self {
        Self::Text {
            default,
            empty_ok: default.is_empty(),
        }
    }

    pub const fn words(default: &'static [&'static str]) -> Self {
        Self::Words {
            default,
            empty_ok: default.is_empty(),
        }
    }

    pub const fn type_name(self) -> &'static str {
        match self {
            Self::Int { .. } => "int",
            Self::Number { .. } => "number",
            Self::Bool { .. } => "bool",
            Self::Text { .. } => "text",
            Self::Choice { .. } => "choice",
            Self::Words { .. } => "words",
            Self::Ranks { .. } => "ranks",
        }
    }

    pub fn default_json(self) -> Value {
        match self {
            Self::Int { default, .. } => Value::from(default),
            Self::Number { default, .. } => Value::from(default),
            Self::Bool { default } => Value::from(default),
            Self::Text { default, .. } | Self::Choice { default, .. } => Value::from(default),
            Self::Words { default, .. } => {
                Value::Array(default.iter().map(|w| Value::from(*w)).collect())
            }
            Self::Ranks { default } => {
                let mut m = Map::new();
                for (k, v) in default {
                    m.insert((*k).to_owned(), Value::from(*v));
                }
                Value::Object(m)
            }
        }
    }

    /// True when this spec's shipped default reads off under `off_census::is_falsy`.
    #[cfg(test)]
    fn is_falsy_default(self) -> bool {
        match self {
            Self::Bool { default } => !default,
            Self::Int { default, .. } => default == 0,
            Self::Number { default, .. } => default == 0.0,
            Self::Text { default, .. } => default.is_empty(),
            Self::Words { default, .. } => default.is_empty(),
            Self::Choice { default, .. } => matches!(
                default.trim().to_ascii_lowercase().as_str(),
                "off" | "none" | "disabled" | "never" | "no"
            ),
            Self::Ranks { .. } => false,
        }
    }

    /// Whether `v` satisfies this spec's type, finiteness, integrality, bounds, and choices.
    pub fn admissible(self, v: &Value) -> bool {
        match self {
            Self::Int { min, max, .. } => exact_i64(v)
                .is_some_and(|n| min.is_none_or(|lo| n >= lo) && max.is_none_or(|hi| n <= hi)),
            Self::Number { min, max, .. } => {
                !v.is_boolean()
                    && v.as_f64().is_some_and(|n| {
                        n.is_finite()
                            && min.is_none_or(|lo| n >= lo)
                            && max.is_none_or(|hi| n <= hi)
                    })
            }
            Self::Bool { .. } => v.is_boolean(),
            Self::Text {
                default, empty_ok, ..
            } => v
                .as_str()
                .is_some_and(|s| !s.trim().is_empty() || empty_ok || default.is_empty()),
            Self::Choice { choices, .. } => v.as_str().is_some_and(|s| choices.contains(&s)),
            Self::Words {
                default, empty_ok, ..
            } => v.as_array().is_some_and(|xs| {
                (!xs.is_empty() || empty_ok || default.is_empty())
                    && xs
                        .iter()
                        .all(|x| x.as_str().is_some_and(|s| !s.trim().is_empty()))
            }),
            Self::Ranks { .. } => v.as_object().is_some_and(|m| {
                m.iter()
                    .all(|(k, val)| !k.trim().is_empty() && exact_i64(val).is_some_and(|n| n >= 0))
            }),
        }
    }

    pub fn default_valid(self, key: &str) -> Result<(), String> {
        if let Self::Int {
            min: Some(lo),
            max: Some(hi),
            ..
        } = self
        {
            if lo > hi {
                return Err(format!("{key}: min {lo} exceeds max {hi}"));
            }
        }
        if let Self::Number {
            min: Some(lo),
            max: Some(hi),
            ..
        } = self
        {
            if !lo.is_finite() || !hi.is_finite() || lo > hi {
                return Err(format!("{key}: invalid number bounds [{lo}, {hi}]"));
            }
        }
        let def = self.default_json();
        if !self.admissible(&def) {
            return Err(format!("{key}: default {def} violates its own spec"));
        }
        Ok(())
    }
}

fn exact_i64(v: &Value) -> Option<i64> {
    if v.is_boolean() {
        return None;
    }
    if let Some(i) = v.as_i64() {
        return Some(i);
    }
    if let Some(u) = v.as_u64() {
        return i64::try_from(u).ok();
    }
    None
}

/// Canonical dotted settings key: `[a-z][a-z0-9_]*(\.[a-z][a-z0-9_]*)+`.
pub fn key_shape_ok(key: &str) -> bool {
    let mut parts = key.split('.');
    let Some(first) = parts.next() else {
        return false;
    };
    let segment = |s: &str| {
        let mut cs = s.chars();
        matches!(cs.next(), Some(c) if c.is_ascii_lowercase())
            && cs.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
    };
    if !segment(first) {
        return false;
    }
    let mut rest = 0usize;
    for p in parts {
        if !segment(p) {
            return false;
        }
        rest += 1;
    }
    rest >= 1
}

/// Declarative specification of one setting key.
#[derive(Clone, Copy, Debug)]
pub struct SettingSpec {
    pub key: &'static str,
    pub product: Product,
    pub kind: SpecKind,
    pub cadence: ReadCadence,
    pub doc: &'static str,
    pub was: &'static [&'static str],
    pub scope: SpecScope,
}

impl SettingSpec {
    /// Convert this spec into a catalog JSON object compatible with `fleetd-store`'s `Catalog`.
    pub fn to_catalog_entry(&self) -> Value {
        let mut obj = Map::new();
        obj.insert("type".to_owned(), Value::from(self.kind.type_name()));
        obj.insert("default".to_owned(), self.kind.default_json());
        match self.kind {
            SpecKind::Int { min, max, .. } => {
                if let Some(lo) = min {
                    obj.insert("min".to_owned(), Value::from(lo));
                }
                if let Some(hi) = max {
                    obj.insert("max".to_owned(), Value::from(hi));
                }
            }
            SpecKind::Number { min, max, .. } => {
                if let Some(lo) = min {
                    obj.insert("min".to_owned(), Value::from(lo));
                }
                if let Some(hi) = max {
                    obj.insert("max".to_owned(), Value::from(hi));
                }
            }
            SpecKind::Choice { choices, .. } => {
                obj.insert(
                    "choices".to_owned(),
                    Value::Array(choices.iter().map(|c| Value::from(*c)).collect()),
                );
            }
            SpecKind::Text {
                default, empty_ok, ..
            } if empty_ok && !default.is_empty() => {
                obj.insert("empty_ok".to_owned(), Value::Bool(true));
            }
            SpecKind::Words {
                default, empty_ok, ..
            } if empty_ok && !default.is_empty() => {
                obj.insert("empty_ok".to_owned(), Value::Bool(true));
            }
            _ => {}
        }
        if !self.doc.is_empty() {
            obj.insert("doc".to_owned(), Value::from(self.doc));
        }
        if !self.was.is_empty() {
            let was = if self.was.len() == 1 {
                Value::from(self.was[0])
            } else {
                Value::Array(self.was.iter().map(|w| Value::from(*w)).collect())
            };
            obj.insert("was".to_owned(), was);
        }
        if self.scope == SpecScope::Project {
            obj.insert("scope".to_owned(), Value::from("project"));
        }
        if self.cadence.is_at_start() {
            obj.insert("reads".to_owned(), Value::from("start"));
        }
        if let Some(why) = not_a_switch_reason(self.key) {
            obj.insert("not_a_switch".to_owned(), Value::from(why));
        }
        Value::Object(obj)
    }
}

/// Shipped `SettingSpec` entries whose falsy default (`0`, `0.0`, `""`, `[]`, `"none"`, `false`) is a normal value
/// rather than a feature switch awaiting flip, emitted as `"not_a_switch"` in `to_catalog_entry()`.
const NOT_A_SWITCH: &[(&str, &str)] = &[
    (
        "autoswitch.agy_weekly_floor",
        "quota floor percentage; 0.0 means an account counts as spent when remaining weekly quota reaches 0%",
    ),
    (
        "capacity.owing_retell_s",
        "repeat-suppression cadence in seconds; 0 tells each owed task pair once instead of repeating",
    ),
    (
        "chat.repeat_ask_shadow",
        "optional shadow-only soak mode; false posts earned repeat-ask [ACT]s live (soak passed, task/24923)",
    ),
    (
        "ci.shell_compiler_use",
        "conservative choice for shell-wrapped jobs; ci.compiler_use_default=auto detects Cargo workspaces by default while none avoids guessing from arbitrary shell commands unless opted in",
    ),
    (
        "culture.roles",
        "fallback role list used only when the selected culture directory has no role catalog",
    ),
    (
        "modules.core",
        "extra core piece list alongside declared foundation pieces; empty leaves foundation pieces as declared",
    ),
    (
        "modules.presets",
        "optional named module toggle presets for the console Modules page; empty defines no custom presets",
    ),
    (
        "owner.timezone",
        "optional IANA timezone override; empty falls back to TZ or UTC",
    ),
    (
        "planner.meters_catalog",
        "optional override file path; empty uses the built-in provider meter catalog",
    ),
    (
        "proxywatch.stale_slack_s",
        "extra slack seconds added on top of two periods; 0 enforces the strict two-period freshness bound",
    ),
    (
        "seats.headless_state_root",
        "optional state root path override for headless panes; empty falls back to seats.state_root or FLEETD_STATE_ROOT",
    ),
    (
        "seats.state_root",
        "optional fallback state root path for seat panes; empty uses the front state root or FLEETD_STATE_ROOT",
    ),
    (
        "spawn.roles",
        "secondary fallback role list used only when neither a culture catalog nor culture.roles is set",
    ),
    (
        "tasks.fab_home",
        "optional fab home path override for routed task ledgers; empty falls back to FAB_HOME or the host default",
    ),
];

/// Reason why `key`'s falsy default is a value (not a default-off switch), if declared in [`NOT_A_SWITCH`].
fn not_a_switch_reason(key: &str) -> Option<&'static str> {
    NOT_A_SWITCH
        .iter()
        .find_map(|&(k, why)| (k == key && !why.trim().is_empty()).then_some(why))
}

/// Validate a slice of `SettingSpec`s. Refuses malformed keys, invalid defaults, and duplicate
/// registrations — especially any key declared twice with differing defaults or kinds.
pub fn validate_specs(specs: &[&'static SettingSpec]) -> Result<(), Vec<String>> {
    let mut errs = Vec::new();
    let mut seen: BTreeMap<(u8, &'static str), &'static SettingSpec> = BTreeMap::new();
    let mut aliases: BTreeSet<(u8, &'static str)> = BTreeSet::new();
    for &spec in specs {
        if !key_shape_ok(spec.key) {
            errs.push(format!("{}: invalid dotted key name", spec.key));
        }
        if spec.doc.trim().is_empty() {
            errs.push(format!("{}: doc must be non-empty", spec.key));
        }
        if let Err(why) = spec.kind.default_valid(spec.key) {
            errs.push(why);
        }
        let tag = match spec.product {
            Product::Fleet => 0,
            Product::Fab => 1,
        };
        if let Some(prev) = seen.insert((tag, spec.key), spec) {
            let prev_def = prev.kind.default_json();
            let curr_def = spec.kind.default_json();
            if !crate::settings_until::same_value(&prev_def, &curr_def) || prev.kind != spec.kind {
                errs.push(format!(
                    "{} ({}): conflicting spec definitions (default {prev_def} vs {curr_def})",
                    spec.key,
                    spec.product.as_str()
                ));
            } else {
                errs.push(format!(
                    "{} ({}): duplicate spec registration",
                    spec.key,
                    spec.product.as_str()
                ));
            }
        }
        for &old in spec.was {
            if !key_shape_ok(old) {
                errs.push(format!("{}: invalid alias {old:?}", spec.key));
            }
            if !aliases.insert((tag, old)) {
                errs.push(format!(
                    "{} ({}): duplicate alias {old:?}",
                    spec.key,
                    spec.product.as_str()
                ));
            }
        }
    }
    if errs.is_empty() {
        Ok(())
    } else {
        Err(errs)
    }
}

/// Typed settings reader accepting ONLY `&'static SettingSpec` (never raw `&str` keys).
/// Evaluates `_settings_until` timed overrides and `was` aliases offline with no server.
#[derive(Clone, Copy, Debug)]
pub struct SpecReader<'a> {
    map: Option<&'a Map<String, Value>>,
    now: f64,
}

impl<'a> SpecReader<'a> {
    pub fn from_map(map: &'a Map<String, Value>, now: f64) -> Self {
        Self {
            map: Some(map),
            now,
        }
    }

    /// Read the effective JSON value for `spec`: override (or `was` alias) if admissible, else default.
    pub fn value(&self, spec: &'static SettingSpec) -> Value {
        if let Some(map) = self.map {
            for name in std::iter::once(spec.key).chain(spec.was.iter().copied()) {
                if let Some(v) = crate::settings_until::over(map, name, self.now) {
                    if let SpecKind::Words { default, .. } = spec.kind {
                        let base: Vec<String> = default.iter().map(|s| (*s).to_owned()).collect();
                        if let Some(merged) = crate::settings_keyed::resolve_delta(&base, v) {
                            let resolved = Value::Array(merged.into_iter().map(Value::String).collect());
                            if spec.kind.admissible(&resolved) {
                                return resolved;
                            }
                        }
                    }
                    if spec.kind.admissible(v) {
                        return v.clone();
                    }
                }
            }
        }
        spec.kind.default_json()
    }

    pub fn bool(&self, spec: &'static SettingSpec) -> bool {
        let SpecKind::Bool { default } = spec.kind else {
            panic!("SpecReader::bool called on non-bool spec {}", spec.key);
        };
        self.value(spec).as_bool().unwrap_or(default)
    }

    pub fn int(&self, spec: &'static SettingSpec) -> i64 {
        let SpecKind::Int { default, .. } = spec.kind else {
            panic!("SpecReader::int called on non-int spec {}", spec.key);
        };
        exact_i64(&self.value(spec)).unwrap_or(default)
    }

    pub fn usize(&self, spec: &'static SettingSpec) -> usize {
        usize::try_from(self.int(spec).max(0)).unwrap_or(usize::MAX)
    }

    pub fn number(&self, spec: &'static SettingSpec) -> f64 {
        let SpecKind::Number { default, .. } = spec.kind else {
            panic!("SpecReader::number called on non-number spec {}", spec.key);
        };
        self.value(spec).as_f64().unwrap_or(default)
    }

    pub fn text(&self, spec: &'static SettingSpec) -> String {
        let default = match spec.kind {
            SpecKind::Text { default, .. } | SpecKind::Choice { default, .. } => default,
            _ => panic!("SpecReader::text called on non-text/choice spec {}", spec.key),
        };
        self.value(spec).as_str().unwrap_or(default).to_owned()
    }

    pub fn words(&self, spec: &'static SettingSpec) -> Vec<String> {
        let SpecKind::Words { .. } = spec.kind else {
            panic!("SpecReader::words called on non-words spec {}", spec.key);
        };
        self.value(spec)
            .as_array()
            .map(|xs| {
                xs.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default()
    }
}

/// First migrated consumer (`fleetd-chat/src/repeatask.rs`): all `chat.repeat_ask_*` specs.
pub mod repeat_ask {
    use super::{Product, ReadCadence, SettingSpec, SpecKind, SpecScope};

    pub const ENABLED: SettingSpec = SettingSpec {
        key: "chat.repeat_ask_enabled",
        product: Product::Fleet,
        kind: SpecKind::bool(true),
        cadence: ReadCadence::Live,
        doc: "Whether the resident's beacon pass runs the repeat-ask clock (fleetd-chat repeatask.rs): a program's same unanswered bad-news row posted a second time earns one [ACT] row to the area's owner naming the program and both row ids, latched in <state root>/.state/repeat-ask.json. Off counts nothing and asks nothing.",
        was: &[],
        scope: SpecScope::Host,
    };

    pub const N: SettingSpec = SettingSpec {
        key: "chat.repeat_ask_n",
        product: Product::Fleet,
        kind: SpecKind::int(2, 1, 100),
        cadence: ReadCadence::Live,
        doc: "Unanswered bad-news rows of one (program, kind, subject) streak that earn its one [ACT]: at this count the streak's ids are checked against the answers seen so far (an answered streak resets instead of asking), else the owner is asked once and the streak latches asked until a clear marker, an answer or chat.repeat_ask_window_s ends it.",
        was: &[],
        scope: SpecScope::Host,
    };

    pub const WINDOW_S: SettingSpec = SettingSpec {
        key: "chat.repeat_ask_window_s",
        product: Product::Fleet,
        kind: SpecKind::int(604_800, 60, 31_536_000),
        cadence: ReadCadence::Live,
        doc: "Seconds a (program, kind, subject) streak may span: a bad row further than this past the streak's last one starts a new episode (count 1, never asked), so last week's outage is not this week's. A row older than this when the pass reaches it never counts at all, however it got there. Also the age past which an unanswered streak's ids stop being kept for the answered check.",
        was: &[],
        scope: SpecScope::Host,
    };

    pub const FRESH_S: SettingSpec = SettingSpec {
        key: "chat.repeat_ask_fresh_s",
        product: Product::Fleet,
        kind: SpecKind::int(21_600, 0, 604_800),
        cadence: ReadCadence::Live,
        doc: "Seconds a streak's newest bad row may be old for its [ACT] to post: live rows fold seconds after they land, so an older trigger means a backlog replay or news that has had its chance — the streak keeps counting but nothing pages until a fresh row arrives. 0 lifts the gate. Added after the 12-25 replay asked seats about 1-6-day-old rows.",
        was: &[],
        scope: SpecScope::Host,
    };

    pub const REARM_S: SettingSpec = SettingSpec {
        key: "chat.repeat_ask_rearm_s",
        product: Product::Fleet,
        kind: SpecKind::int(86_400, 0, 31_536_000),
        cadence: ReadCadence::Live,
        doc: "Seconds after an [ACT] before a clear marker or an answer re-arms its streak: a clear inside this window resets the count but keeps the ask latched, so one episode pages once however often the program re-posts; past it the next repeat asks again. 0 re-arms at once.",
        was: &[],
        scope: SpecScope::Host,
    };

    pub const SKIP: SettingSpec = SettingSpec {
        key: "chat.repeat_ask_skip",
        product: Product::Fleet,
        kind: SpecKind::words(&["voice-front"]),
        cadence: ReadCadence::Live,
        doc: "Sender names the repeat-ask clock never counts (lowercase match): voice-front relays the owner's own voice, whose repeated bad news is the owner's to repeat. Programs, roster seats, owner names and addressed rows are already out by construction.",
        was: &[],
        scope: SpecScope::Host,
    };

    pub const SHADOW: SettingSpec = SettingSpec {
        key: "chat.repeat_ask_shadow",
        product: Product::Fleet,
        kind: SpecKind::bool(false),
        cadence: ReadCadence::Live,
        doc: "Whether a streak that earns the [ACT] writes it to <state root>/.state/repeat-ask-shadow.jsonl instead of posting it: the latch, the once-per-episode rule and the record are the same, only the ask is held for counting. Default off.",
        was: &[],
        scope: SpecScope::Host,
    };

    pub const COOLDOWN_S: SettingSpec = SettingSpec {
        key: "chat.repeat_ask_cooldown_s",
        product: Product::Fleet,
        kind: SpecKind::int(86_400, 0, 31_536_000),
        cadence: ReadCadence::Live,
        doc: "Seconds one program may not page the same keeper again: a streak that earns its [ACT] inside this span of the program's last ask to that keeper latches asked without posting or recording — the keeper was already told, and a program whose subjects keep churning cannot page it all window. 0 lifts the bound.",
        was: &[],
        scope: SpecScope::Host,
    };

    pub const ALL: &[&SettingSpec] = &[&ENABLED, &N, &WINDOW_S, &FRESH_S, &REARM_S, &SKIP, &SHADOW, &COOLDOWN_S];
}

#[path = "settings_spec_planner.rs"]
pub mod planner;
#[path = "settings_spec_fab.rs"]
pub mod fab;

/// Non-planner, non-fab fleet settings migrated from the uncatalogued-read baseline.
mod fleet_uncatalogued {
    use super::{Product, ReadCadence, SettingSpec, SpecKind, SpecScope};

    const INJECT_FRONTIER_PROSE_MAX_TOKENS: SettingSpec = SettingSpec {
        key: "inject.frontier_prose_max_tokens",
        product: Product::Fleet,
        kind: SpecKind::int(200, 0, 100_000),
        cadence: ReadCadence::Live,
        doc: "Maximum estimated tokens of dynamic store prose injected into a single frontier turn; 0 suppresses dynamic prose while keeping rules intact.",
        was: &[],
        scope: SpecScope::Host,
    };

    const MODULES_CORE: SettingSpec = SettingSpec {
        key: "modules.core",
        product: Product::Fleet,
        kind: SpecKind::words(&[]),
        cadence: ReadCadence::Live,
        doc: "Extra piece names treated as core and always on in the console Modules page alongside declared foundation pieces.",
        was: &[],
        scope: SpecScope::Host,
    };

    const MODULES_PRESETS: SettingSpec = SettingSpec {
        key: "modules.presets",
        product: Product::Fleet,
        kind: SpecKind::words(&[]),
        cadence: ReadCadence::Live,
        doc: "Named module toggle presets shown on the console Modules page, each formatted as name=piece:on|off|default with comma-separated targets.",
        was: &[],
        scope: SpecScope::Host,
    };

    const PROXYWATCH_PASS_PERIOD_S: SettingSpec = SettingSpec {
        key: "proxywatch.pass_period_s",
        product: Product::Fleet,
        kind: SpecKind::int(60, 60, 86_400),
        cadence: ReadCadence::Live,
        doc: "Posting pass period in seconds used by proxywatch staleness checks to compute the two-cycle freshness bound.",
        was: &[],
        scope: SpecScope::Host,
    };

    const PROXYWATCH_STALE_SLACK_S: SettingSpec = SettingSpec {
        key: "proxywatch.stale_slack_s",
        product: Product::Fleet,
        kind: SpecKind::int(0, 0, 86_400),
        cadence: ReadCadence::Live,
        doc: "Extra slack in seconds added on top of two proxywatch or proxy-drift periods before a record reads stale.",
        was: &[],
        scope: SpecScope::Host,
    };

    const STACK_HUB_RESIDENT_GROWTH_BOUNDED: SettingSpec = SettingSpec {
        key: "stack.hub.resident_growth_bounded",
        product: Product::Fleet,
        kind: SpecKind::Words {
            default: &["fleetd.queue_pull._READ.__self__.git_watch._roles=work.git_watch_max"],
            empty_ok: true,
        },
        cadence: ReadCadence::Live,
        doc: "Bounded resident cache holder=cap_setting pairs exempted from hub resident memory-growth alerts while filling up to their configured cap.",
        was: &[],
        scope: SpecScope::Host,
    };

    const STORE_FILE_MODE: SettingSpec = SettingSpec {
        key: "store.file_mode",
        product: Product::Fleet,
        kind: SpecKind::int(0o644, 0, 0o777),
        cadence: ReadCadence::Live,
        doc: "POSIX permission bits (0 to 511, default 420 for 0644) applied to published store and settings files.",
        was: &[],
        scope: SpecScope::Host,
    };

    const STORE_RESOLVE_PROMPT_CAP: SettingSpec = SettingSpec {
        key: "store.resolve_prompt_cap",
        product: Product::Fleet,
        kind: SpecKind::int(4, 1, 64),
        cadence: ReadCadence::Live,
        doc: "Maximum store entries returned by a single prompt resolution pass before prose budgeting.",
        was: &[],
        scope: SpecScope::Host,
    };

    const TASKS_FAB_HOME: SettingSpec = SettingSpec {
        key: "tasks.fab_home",
        product: Product::Fleet,
        kind: SpecKind::text(""),
        cadence: ReadCadence::Live,
        doc: "Override path for the fab home holding routed task ledgers and extra project checkouts; empty falls back to FAB_HOME or the host default.",
        was: &[],
        scope: SpecScope::Host,
    };

    const CULTURE_ROLES: SettingSpec = SettingSpec {
        key: "culture.roles",
        product: Product::Fleet,
        kind: SpecKind::words(&[]),
        cadence: ReadCadence::Live,
        doc: "Fallback list of role names used by the spawn.roles fact when the selected culture directory has no role catalog.",
        was: &[],
        scope: SpecScope::Host,
    };

    const OWNER_TIMEZONE: SettingSpec = SettingSpec {
        key: "owner.timezone",
        product: Product::Fleet,
        kind: SpecKind::text(""),
        cadence: ReadCadence::Live,
        doc: "IANA timezone name for owner-local date facts such as clock.owner_tomorrow; empty falls back to TZ or UTC.",
        was: &[],
        scope: SpecScope::Host,
    };

    const SPAWN_ROLES: SettingSpec = SettingSpec {
        key: "spawn.roles",
        product: Product::Fleet,
        kind: SpecKind::words(&[]),
        cadence: ReadCadence::Live,
        doc: "Secondary fallback list of role names used by the spawn.roles fact when neither a culture catalog nor culture.roles is set.",
        was: &[],
        scope: SpecScope::Host,
    };

    const TASKS_LEDGER_FILE: SettingSpec = SettingSpec {
        key: "tasks.ledger_file",
        product: Product::Fleet,
        kind: SpecKind::text("follow.jsonl"),
        cadence: ReadCadence::Live,
        doc: "Relative filename under the fleet global directory read by compaction carry to gather open delegated task rows.",
        was: &[],
        scope: SpecScope::Host,
    };

    const POWERCOMPACT_ENABLED: SettingSpec = SettingSpec {
        key: "powercompact.enabled",
        product: Product::Fleet,
        kind: SpecKind::bool(true),
        cadence: ReadCadence::Live,
        doc: "Global switch for power-compaction carry; setting false disables carry for every seat regardless of harness defaults or opt-in entries.",
        was: &[],
        scope: SpecScope::Host,
    };

    const SEATS_HEADLESS_STATE_ROOT: SettingSpec = SettingSpec {
        key: "seats.headless_state_root",
        product: Product::Fleet,
        kind: SpecKind::text(""),
        cadence: ReadCadence::Live,
        doc: "Override state root directory where the headless pane host stores its panes; empty falls back to seats.state_root or FLEETD_STATE_ROOT.",
        was: &[],
        scope: SpecScope::Host,
    };

    const SEATS_STATE_ROOT: SettingSpec = SettingSpec {
        key: "seats.state_root",
        product: Product::Fleet,
        kind: SpecKind::text(""),
        cadence: ReadCadence::Live,
        doc: "Fallback state root directory for seat pane storage when seats.headless_state_root is unset; empty uses the front state root or FLEETD_STATE_ROOT.",
        was: &[],
        scope: SpecScope::Host,
    };

    pub(super) const ALL: &[&SettingSpec] = &[
        &INJECT_FRONTIER_PROSE_MAX_TOKENS,
        &MODULES_CORE,
        &MODULES_PRESETS,
        &PROXYWATCH_PASS_PERIOD_S,
        &PROXYWATCH_STALE_SLACK_S,
        &STACK_HUB_RESIDENT_GROWTH_BOUNDED,
        &STORE_FILE_MODE,
        &STORE_RESOLVE_PROMPT_CAP,
        &TASKS_FAB_HOME,
        &CULTURE_ROLES,
        &OWNER_TIMEZONE,
        &SPAWN_ROLES,
        &TASKS_LEDGER_FILE,
        &POWERCOMPACT_ENABLED,
        &SEATS_HEADLESS_STATE_ROOT,
        &SEATS_STATE_ROOT,
    ];
}

/// Every shipped declarative `SettingSpec` for `product` (folded into `fleetd-store` catalogs offline).
pub fn shipped_specs(product: Product) -> Vec<&'static SettingSpec> {
    match product {
        Product::Fleet => repeat_ask::ALL
            .iter()
            .chain(planner::ALL.iter())
            .chain(fleet_uncatalogued::ALL.iter())
            .copied()
            .collect(),
        Product::Fab => fab::ALL.to_vec(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // danger: refusal: conflicting defaults for one key must fail loudly, never choose silently
    #[test]
    fn duplicate_specs_with_conflicting_defaults_are_refused() {
        static A: SettingSpec = SettingSpec {
            key: "demo.bound",
            product: Product::Fab,
            kind: SpecKind::int(10, 1, 100),
            cadence: ReadCadence::Live,
            doc: "first copy",
            was: &[],
            scope: SpecScope::Host,
        };
        static B: SettingSpec = SettingSpec {
            key: "demo.bound",
            product: Product::Fab,
            kind: SpecKind::int(20, 1, 100),
            cadence: ReadCadence::Live,
            doc: "second copy",
            was: &[],
            scope: SpecScope::Host,
        };
        let errs = validate_specs(&[&A, &B]).expect_err("conflicting defaults must fail");
        assert!(errs[0].contains("demo.bound") && errs[0].contains("10") && errs[0].contains("20"), "{errs:?}");
    }

    // danger: refusal: SpecReader enforces bounds, timed expiry, aliases, and offline reads
    #[test]
    fn spec_reader_enforces_bounds_aliases_and_until_expiry() {
        static DEMO: SettingSpec = SettingSpec {
            key: "demo.limit",
            product: Product::Fleet,
            kind: SpecKind::int(5, 1, 10),
            cadence: ReadCadence::AtStart,
            doc: "limit read at start",
            was: &["demo.old_limit"],
            scope: SpecScope::Host,
        };
        assert_eq!(DEMO.to_catalog_entry()["reads"], json!("start"));
        let empty = Map::new();
        assert_eq!(SpecReader::from_map(&empty, 0.0).int(&DEMO), 5);

        let mut map: Map<String, Value> = serde_json::from_value(json!({
            "demo.limit": 99,
            "demo.old_limit": 7
        }))
        .unwrap();
        // Out-of-bounds primary falls through to admissible alias; alias in bounds wins.
        assert_eq!(SpecReader::from_map(&map, 100.0).int(&DEMO), 7);

        // Timed override expires back to default.
        map.insert("demo.limit".to_owned(), json!(8));
        map.remove("demo.old_limit");
        crate::settings_until::record_map(&mut map, "demo.limit", &json!(8), None, Some(200.0));
        assert_eq!(SpecReader::from_map(&map, 150.0).int(&DEMO), 8);
        assert_eq!(SpecReader::from_map(&map, 250.0).int(&DEMO), 5);
    }

    #[test]
    fn shipped_specs_are_valid() {
        let fleet = shipped_specs(Product::Fleet);
        let fab = shipped_specs(Product::Fab);
        validate_specs(&fleet).expect("fleet specs valid");
        validate_specs(&fab).expect("fab specs valid");
        let missing: Vec<&str> = fleet
            .iter()
            .chain(fab.iter())
            .filter(|s| s.kind.is_falsy_default() && not_a_switch_reason(s.key).is_none())
            .map(|s| s.key)
            .collect();
        assert!(
            missing.is_empty(),
            "falsy-default SettingSpecs must explain why they are not a switch in NOT_A_SWITCH: {missing:?}"
        );
    }
}
