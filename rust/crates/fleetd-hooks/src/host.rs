//! The hosted rule host's seam.
//!
//! Gen5 keeps gen3's hook rules as TypeScript (`rules/`; PLAN.md "Kept as-is"). This crate is the
//! ENGINE that embeds a JS runtime and the RULE HOST that loads a pinned rule set once and runs it
//! per call. It is not the hooks kernel (`lane/codex-duty06-kernel`) and not the verdict adapter
//! (`lane/codex-duty06-hosted`): this module exports the one boundary between them.
//!
//! Gen3 shape, ported: `rust/crates/fleetd-rulehost/src/host.rs` (`Engine`, `Compiled`,
//! `Descriptor`, `Answer`, `Worker::run_each`'s one-answer-per-rule sink) and `verdict.rs`
//! (`Verdict`'s seven kinds, `Fault`). A rule file is one module exporting `descriptor` and
//! `judge` (`fleetd/hooks/rules/host.d.ts`); nothing here invents a second rule format.
//!
//! The bound adapter supplies an explicit hosted batch in server policy order and checks each
//! [`RuleAnswer`]. The host owns loading (once into a snapshot) and batch execution. [`HostedChain`]
//! exposes the snapshot's phase-ordered convenience path, not the server's decision chain.
//!
//! TWO ANSWERS NEVER SHARE A SHAPE. "No rule matched this call" is `Ok(RunReport { ran: 0, .. })`;
//! "the engine could not run" is `Err(HostError)`. A failed engine never returns a verdict-shaped
//! success, because every caller that reads a shaped-like-success answer with no verdict in it will
//! treat the hook as an allow (duty 14's defect class, 12-03).

use std::collections::BTreeSet;
use std::sync::Arc;

use fleetd_infra::crypto::{blake3_derive_key, blake3_hash, hex_encode};

use crate::Call;

/// A JSON value and object, as the adapter's own `Object` (`serde_json::Map`), so a rule answer
/// crosses the boundary with no second JSON type.
pub type Json = serde_json::Value;
pub type Object = serde_json::Map<String, Json>;

/// One line a brief owes (`judge.Line`, `fleetd/hooks/judge.py:111`): the check's friction-ledger
/// name, the paste line, and one short clause read beside it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Line {
    pub check: String,
    pub paste: String,
    pub why: String,
}

/// An effect a verdict asks for (`host.d.ts` `EffectTable`): a named host op the caller carries out
/// after the verdict, never a write the script makes itself. This crate never runs it.
#[derive(Clone, Debug, PartialEq)]
pub struct Effect {
    pub op: String,
    pub args: Json,
}

/// Why a call has no answer from a rule. `Rule` is the script's own "I cannot tell"; every other
/// class is the host's. Names match gen3 `verdict.rs` `Fault::name`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Fault {
    Rule,
    Threw,
    BadVerdict,
    MissingExport,
    UndeclaredFact,
    FactUnresolved,
    UndeclaredEffect,
    Wall,
    Steps,
    Memory,
    Stack,
    Engine,
    UnknownRule,
}

impl Fault {
    pub fn name(self) -> &'static str {
        match self {
            Self::Rule => "rule",
            Self::Threw => "threw",
            Self::BadVerdict => "bad-verdict",
            Self::MissingExport => "missing-export",
            Self::UndeclaredFact => "undeclared-fact",
            Self::FactUnresolved => "fact-unresolved",
            Self::UndeclaredEffect => "undeclared-effect",
            Self::Wall => "wall",
            Self::Steps => "steps",
            Self::Memory => "memory",
            Self::Stack => "stack",
            Self::Engine => "engine",
            Self::UnknownRule => "unknown-rule",
        }
    }

    /// A bound or the engine itself failed: the call has NO answer and the caller gets `Err`, never
    /// a verdict. Mirrors gen3 `Fault::is_bound` plus `Engine`/`UnknownRule`.
    pub fn is_host_failure(self) -> bool {
        matches!(
            self,
            Self::Wall
                | Self::Steps
                | Self::Memory
                | Self::Stack
                | Self::Engine
                | Self::UnknownRule
        )
    }
}

/// One rule's typed answer: the seven kinds of gen3 `verdict::Verdict`, member for member, so a
/// rule has one meaning whichever engine runs it. Anything else is `CannotDecide`, never an allow.
#[derive(Clone, Debug, PartialEq)]
pub enum RuleVerdict {
    /// The rule did not decide this call: not its business.
    Abstain,
    /// `judge.Refuse`: the call is refused with `reason`; `name` overrides the ledger name.
    Refuse {
        reason: String,
        name: Option<String>,
    },
    /// `judge.Missing`: the call is refused for lines its brief lacks; the adapter composes every
    /// rule's missing lines into one refusal.
    Missing {
        lines: Vec<Line>,
        also: Vec<String>,
        switches: Vec<String>,
        name: Option<String>,
    },
    /// `judge.Note`: the call goes on and the seat reads `text` beside it.
    Note { text: String },
    /// `judge.Prefix`: the call goes on with `text` run ahead of its command.
    Prefix { text: String },
    /// `judge.Rewrite`: the call goes on changed.
    Rewrite {
        fields: Object,
        command: Option<String>,
        prefix: String,
        note: Option<String>,
        prefix_takes_arg: bool,
    },
    /// No answer: the script's own `CANT_TELL`, or the host's reason a rule did not answer.
    CannotDecide { why: String, fault: Fault },
}

impl RuleVerdict {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Refuse { .. } => "refuse",
            Self::Missing { .. } => "missing",
            Self::Note { .. } => "note",
            Self::Prefix { .. } => "prefix",
            Self::Rewrite { .. } => "rewrite",
            Self::Abstain => "abstain",
            Self::CannotDecide { .. } => "cannot_decide",
        }
    }

    /// The call does not go on: a refusal, or lines the brief lacks.
    pub fn refuses(&self) -> bool {
        matches!(self, Self::Refuse { .. } | Self::Missing { .. })
    }
}

/// One rule's whole answer: its id, its verdict, and the effects it carries (none on a
/// `CannotDecide`). The row the adapter's composition reads; its field names are gen3's
/// `Answer { id, verdict, effects }`.
#[derive(Clone, Debug, PartialEq)]
pub struct RuleAnswer {
    pub id: String,
    pub verdict: RuleVerdict,
    pub effects: Vec<Effect>,
}

/// What one batch did: how many rules answered and the rule the sink stopped after (`None` when
/// the batch ran to completion). This report does not establish whole-hook coverage.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RunReport {
    pub ran: usize,
    pub stopped: Option<String>,
}

/// Why the host could not give an answer. The three load answers are distinct: a rule set that is
/// not on disk, one that is there but cannot be read or compiled, and a chain with no rules at all.
/// `Engine` is a run-time failure: the call has no answer and the caller must handle the error.
#[derive(Clone, Debug, PartialEq)]
pub enum HostError {
    /// The rule's file is not on disk.
    NotFound { rule: String, path: String },
    /// The file is there but unreadable, or its engine form would not compile.
    Unreadable {
        rule: String,
        path: String,
        why: String,
    },
    /// The file read at `path` hashes to `actual`, but the caller's pinned manifest expects
    /// `expected`. The refusal names the rule and both digests so a coverage lie is visible.
    DigestMismatch {
        rule: String,
        path: String,
        expected: String,
        actual: String,
    },
    /// The caller's pinned manifest does not name the pinned chain: a different length, a different
    /// order, an id present in one and not the other, or a rule file in `dir` the manifest omits.
    /// The whole load is refused.
    ManifestMismatch { why: String },
    /// The rule directory itself could not be listed.
    DirUnreadable { path: String, why: String },
    /// The engine could not run (a bound was hit, the engine failed): no verdict exists for the call.
    Engine { rule: String, why: String },
    /// The pinned chain is empty: an error, never a successful host with nothing to run.
    NoRules,
}

impl HostError {
    /// The stable name a caller matches on. Never merges not-found, unreadable, a digest or manifest
    /// mismatch, engine failure or an empty chain into one value.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::NotFound { .. } => "rule-not-found",
            Self::Unreadable { .. } => "rule-unreadable",
            Self::DigestMismatch { .. } => "digest-mismatch",
            Self::ManifestMismatch { .. } => "manifest-mismatch",
            Self::DirUnreadable { .. } => "dir-unreadable",
            Self::Engine { .. } => "engine-failed",
            Self::NoRules => "no-rules",
        }
    }
}

impl std::fmt::Display for HostError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound { rule, path } => {
                write!(f, "rule {rule:?} has no file at {path}")
            }
            Self::Unreadable { rule, path, why } => {
                write!(f, "rule {rule:?} at {path} is unreadable: {why}")
            }
            Self::DigestMismatch {
                rule,
                path,
                expected,
                actual,
            } => write!(
                f,
                "rule {rule:?} at {path} has digest {actual}, the pinned manifest expects {expected}"
            ),
            Self::ManifestMismatch { why } => {
                write!(f, "the pinned manifest does not match the pinned chain: {why}")
            }
            Self::DirUnreadable { path, why } => {
                write!(f, "the rule directory {path} could not be listed: {why}")
            }
            Self::Engine { rule, why } => {
                write!(f, "rule {rule:?} could not be run: {why}")
            }
            Self::NoRules => write!(f, "the pinned rule chain is empty"),
        }
    }
}

impl std::error::Error for HostError {}

/// What a rule file says about itself: its id, the events it reads, its phase and cost, the facts
/// and effects it declares. Read once at load; a wrong descriptor is not accepted (gen3
/// `Descriptor::from_json`, host.rs:154).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Descriptor {
    pub id: String,
    pub events: Vec<String>,
    pub phase: String,
    pub cost: String,
    pub facts: Vec<String>,
    pub effects: Vec<String>,
}

impl Descriptor {
    /// The two event spellings a rule may name: `Event`, or `Event:Tool`.
    pub fn reads(&self, event: &str, tool: Option<&str>) -> bool {
        let whole = match tool {
            Some(tool) => format!("{event}:{tool}"),
            None => event.to_string(),
        };
        self.events.iter().any(|on| on == event || *on == whole)
    }
}

/// One rule as an engine compiled it. The descriptor is read at load; the artifact is the engine's
/// own form and only that engine reads it.
#[derive(Clone, Debug)]
pub struct Compiled {
    pub descriptor: Descriptor,
}

/// The content digest a [`PinnedRule`] pins: lowercase hex of the BLAKE3 256-bit hash of a rule's
/// source bytes. The trusted caller computes it over the bytes it expects the engine to compile; the
/// host computes the same function over the bytes it read, and [`HostedHost::load`] refuses any rule
/// where the two differ. One function, so the adapter and the host agree by construction.
pub fn content_digest(bytes: &[u8]) -> String {
    hex_encode(&blake3_hash(bytes))
}

/// One rule of a [`PinnedManifest`]: the rule's id and the BLAKE3 digest of the exact bytes the
/// engine compiled for it. Both are supplied by the trusted caller; neither is read from disk here.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PinnedRule {
    pub id: String,
    /// The rule's [`content_digest`]: lowercase hex of the BLAKE3 256-bit hash of its source bytes.
    pub digest: String,
}

/// One ordered `(rule id, content digest)` list the configuration hands to both the loader and
/// the verdict adapter. It pins the loaded snapshot and limits membership; the per-call batch's
/// order comes separately from the server's resolved policy, never from the host's reply.
///
/// NOTHING HERE IS DERIVED FROM THE DIRECTORY IT CHECKS. A manifest the host built by scanning
/// `dir` would feed the guard its own answer. The only constructor takes a caller-supplied list;
/// there is no `from_dir`, and none is wanted.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PinnedManifest {
    rules: Vec<PinnedRule>,
}

impl PinnedManifest {
    /// Build a pin from a caller-supplied ordered list. An empty list is refused: a manifest with
    /// no rules cannot pin coverage, and the host treats an empty chain as an error anyway.
    pub fn new(rules: Vec<PinnedRule>) -> Result<Self, HostError> {
        if rules.is_empty() {
            return Err(HostError::NoRules);
        }
        let mut seen = BTreeSet::new();
        for rule in &rules {
            if !seen.insert(rule.id.as_str()) {
                return Err(HostError::ManifestMismatch {
                    why: format!("rule {:?} is pinned twice", rule.id),
                });
            }
        }
        Ok(Self { rules })
    }

    /// The pinned rules in pinned order.
    pub fn rules(&self) -> &[PinnedRule] {
        &self.rules
    }

    /// The pinned ids in pinned order. This is what the adapter compares against the request's
    /// expected membership; it is the manifest's own view, never the host's `chain()`.
    pub fn ids(&self) -> Vec<&str> {
        self.rules.iter().map(|rule| rule.id.as_str()).collect()
    }

    /// The expected digest for a pinned id, if the manifest names it.
    pub fn digest(&self, id: &str) -> Option<&str> {
        self.rules
            .iter()
            .find(|rule| rule.id == id)
            .map(|rule| rule.digest.as_str())
    }

    /// The [`SnapshotId`] these pinned rules imply under `engine`. The adapter derives its
    /// expectation here and compares it with [`HostedHost::snapshot_id`]; equality proves the host
    /// compiled exactly these bytes under this engine. This is a derivation from the manifest (the
    /// trusted input), not an echo of the host's answer: the host derives its own id over the bytes
    /// it read, and the two agree only when those bytes are the pinned ones.
    pub fn snapshot_id(&self, engine: &str) -> SnapshotId {
        SnapshotId::derive(engine, &self.rules)
    }
}

/// The host's immutable identity for the exact bytes it compiled. Computed over the engine's name
/// and the ordered `(id, digest-of-compiled-bytes)` pairs, so two bundles with the same rule IDs
/// but different bodies (or the same bodies under a different engine) have different ids. It cannot
/// be reconstructed from the rule IDs alone, which is why it proves coverage rather than echoing the
/// caller's pin.
///
/// The adapter checks this id against the manifest and then checks the exact answers against
/// the per-call server selection. Equal IDs attest the loaded bundle, not the order of a batch
/// or whole-hook coverage.
///
/// A reload that changes any compiled byte MUST produce a new `SnapshotId`; reload is not part of
/// this slice, and any future `reload` owes a new id rather than mutating one in place.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SnapshotId(String);

impl SnapshotId {
    /// The hex identity string an adapter compares against its own expectation.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Compute the identity over the engine name and the ordered `(id, digest)` pairs. Domain
    /// separated with `blake3::derive_key` so a snapshot id can never collide with a plain content
    /// hash of the same bytes.
    fn derive(engine: &str, rules: &[PinnedRule]) -> Self {
        let mut material = Vec::new();
        put_field(&mut material, engine.as_bytes());
        material.extend_from_slice(&(rules.len() as u64).to_le_bytes());
        for rule in rules {
            put_field(&mut material, rule.id.as_bytes());
            put_field(&mut material, rule.digest.as_bytes());
        }
        let key = blake3_derive_key("fleetd-hooks snapshot identity v1", &material);
        Self(hex_encode(&key))
    }
}

/// Length-prefix one field so two different `(id, digest)` splits cannot share a byte string.
fn put_field(out: &mut Vec<u8>, field: &[u8]) {
    out.extend_from_slice(&(field.len() as u64).to_le_bytes());
    out.extend_from_slice(field);
}

/// Refuse a rule directory that holds a rule file the manifest omits. Only files with the engine's
/// extension count; other files (READMEs, sources) are ignored. A manifest the host checked against
/// a directory that carry extra rules would certify a subset, not the bundle on disk.
fn refuse_stray_files(
    dir: &std::path::Path,
    extension: &str,
    manifest: &PinnedManifest,
) -> Result<(), HostError> {
    let expected: BTreeSet<String> = manifest
        .rules()
        .iter()
        .map(|rule| format!("{}.{}", rule.id.replace('-', "_"), extension))
        .collect();
    let suffix = format!(".{extension}");
    let entries = std::fs::read_dir(dir).map_err(|err| HostError::DirUnreadable {
        path: dir.display().to_string(),
        why: err.to_string(),
    })?;
    for entry in entries {
        let entry = entry.map_err(|err| HostError::DirUnreadable {
            path: dir.display().to_string(),
            why: err.to_string(),
        })?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        // A declaration file (rules/host.d.ts, the rule contract) is no rule: the loader never pins one.
        if name.ends_with(&format!(".d{suffix}")) {
            continue;
        }
        if name.ends_with(&suffix) && !expected.contains(name) {
            return Err(HostError::ManifestMismatch {
                why: format!("rule file {name:?} is not named by the pinned manifest"),
            });
        }
    }
    Ok(())
}

/// What one rule's run produced. `Verdict` is a real answer (including the rule's own
/// `CannotDecide`) with the effects it carries; `Threw` is a script that raised, which the host
/// reports as `cannot_decide(threw)` — an unresolved evaluation, never an allow; `Unavailable` is
/// the engine failing to run at all, which the host turns into `HostError::Engine`, never a verdict.
#[derive(Clone, Debug, PartialEq)]
pub enum ScriptOutcome {
    Verdict {
        verdict: RuleVerdict,
        effects: Vec<Effect>,
    },
    Threw(String),
    Unavailable(String),
}

/// Asks the host for a fact a rule declares (`host.fact`). The host answers from the call's scalars,
/// its settings and the shell reader; a rule may ask only what its descriptor lists. An `Err` is a
/// fact the host cannot answer now (never a guessed value).
///
/// `Send`: a call's fact host is lent to the worker thread that runs its chain (`crate::apart::Facts::Owned`), so the
/// facts are read where the rules run, never one round trip to the caller's thread per read.
pub trait FactHost: Send {
    fn read(&mut self, name: &str, args: &Json) -> Result<Json, String>;
}

/// The outcomes after which an engine that runs a chain apart from its caller waits for the caller's word before the
/// next rule ([`Engine::run_chain`]): every outcome the caller's sink may end the chain on, or change into one. Any
/// other answer the worker sends up and goes on, so the call does not pay a handoff per rule.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Hold {
    /// After every answer: a sink whose stops are not known.
    pub every: bool,
    /// After every `CannotDecide` (a run that settles no effects ends on any), not only a host failure's.
    pub any_cannot_decide: bool,
    /// After an answer carrying effects (a run that may settle none ends on one).
    pub effects: bool,
}

impl Hold {
    /// The sink is unknown: wait for its word after each answer.
    pub const EVERY: Hold = Hold { every: true, any_cannot_decide: true, effects: true };
    /// A run that settles effects: it ends on a refusal or a host failure (a rule's own `CannotDecide` and a throw go on).
    pub const SETTLEMENT: Hold = Hold { every: false, any_cannot_decide: false, effects: false };
    /// A run that settles no effects: it also ends on any `CannotDecide` and on any effect.
    pub const STRICT: Hold = Hold { every: false, any_cannot_decide: true, effects: true };

    /// The worker waits for the caller's word after `outcome`. An engine that cannot run is always held.
    pub fn holds(&self, outcome: &ScriptOutcome) -> bool {
        match outcome {
            ScriptOutcome::Unavailable(_) => true,
            ScriptOutcome::Threw(_) => self.every || self.any_cannot_decide,
            ScriptOutcome::Verdict { verdict, effects } => {
                self.every
                    || verdict.refuses()
                    || match verdict {
                        RuleVerdict::CannotDecide { fault, .. } => {
                            self.any_cannot_decide || !matches!(fault, Fault::Rule | Fault::Threw)
                        }
                        _ => self.effects && !effects.is_empty(),
                    }
            }
        }
    }
}

/// What a JS engine must provide to the host. `compile` reads one rule file into the engine's own
/// form and its descriptor; `run` executes one compiled rule for one call. The QuickJS embed
/// (`rquickjs-sys`, gen3 `quickjs.rs`) is the shipping engine and lands in the next slice; the host
/// is written and tested against this trait, so an engine that fails is an `Err` at the seam.
pub trait Engine: Send + Sync {
    fn name(&self) -> &'static str;
    /// The rule file extension this engine reads, without the dot (e.g. `js`).
    fn extension(&self) -> &'static str;
    fn compile(&self, file: &str, source: &str) -> Result<Compiled, String>;
    fn run(&self, rule: &Compiled, call: &Call, facts: &mut dyn FactHost) -> ScriptOutcome;
    /// Run one call's chain `rules` in order over the call's fact host `facts`, handing each outcome to `sink` as it
    /// lands; `sink` returning false ends the chain before the next rule. `hold` names every outcome `sink` may end on:
    /// an engine that runs the chain apart from its caller waits for the caller's word only after those. This default
    /// runs each rule here, on the caller's thread. Each outcome comes with the wall its rule took where it ran.
    fn run_chain(&self, rules: &[&Compiled], call: &Call, facts: &mut Box<dyn FactHost>, _hold: Hold, sink: &mut dyn FnMut(ScriptOutcome, std::time::Duration) -> bool) {
        for rule in rules {
            let began = std::time::Instant::now();
            let outcome = self.run(rule, call, facts.as_mut());
            if !sink(outcome, began.elapsed()) {
                return;
            }
        }
    }
    /// The fact host for one whole hook call, made ONCE per call by whoever runs its chain and handed to every rule's
    /// `run`, so the chain reads one memoized snapshot (gen3 `CallFacts`): never one per rule (12-06, a fact host built
    /// and every fact re-read for each of a call's rules). None: the caller's own.
    fn call_facts(&self, _call: &Call) -> Option<Box<dyn FactHost>> {
        None
    }
    /// What the engine has made while serving (runtimes, worlds, module instances): `hook.stats` `rulehost_made`.
    fn counts(&self) -> crate::quickjs::EngineCounts {
        crate::quickjs::EngineCounts::default()
    }
    /// Live heap accounting of the engine's runtimes and compiled bytecode (`hook.stats` `heap_census`).
    fn heap_census(&self) -> crate::quickjs::QuickJsHeapCensus {
        crate::quickjs::QuickJsHeapCensus::default()
    }
}

/// One accepted rule: its id, the digest of the bytes compiled for it, its descriptor, and the
/// engine's form of it.
#[derive(Clone, Debug)]
struct Rule {
    id: String,
    digest: String,
    descriptor: Descriptor,
    compiled: Compiled,
}

/// The shipping host: loads a pinned rule set once into a snapshot and runs it per call. The verdict
/// adapter holds one and drives it through [`HostedChain`].
///
/// The rule files are read once, at `load`; a call walks no directory and parses no file. The whole
/// set is accepted or the load is refused, so a half-loaded host never serves a call (gen3
/// `Host::load`, host.rs:368). Reload is a later slice; when it lands it owes a new [`SnapshotId`].
pub struct HostedHost {
    engine: Arc<dyn Engine>,
    rules: Vec<Rule>,
    snapshot: SnapshotId,
}

impl std::fmt::Debug for HostedHost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostedHost")
            .field("engine", &self.engine.name())
            .field(
                "rules",
                &self.rules.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
            )
            .field("snapshot", &self.snapshot.as_str())
            .finish()
    }
}

impl HostedHost {
    /// Load the rule set `dir` against the caller's [`PinnedManifest`], reading each rule file
    /// exactly once. The whole set is accepted or the load is refused; there is no partial load.
    ///
    /// The manifest is authoritative, and the directory must match it: every pinned file present and
    /// compiling (else `NotFound`/`Unreadable`), no rule file in `dir` the manifest omits (else
    /// `ManifestMismatch`), and every file hashing to its pinned digest (else `DigestMismatch` naming
    /// the rule and both digests). `NoRules` refuses an empty chain.
    ///
    /// ONE READ, ONE BYTE STRING PER RULE. Each file is read once into a `String`; the SAME bytes are
    /// hashed (`blake3_hash`) and handed to `Engine::compile`. The digest therefore certifies the
    /// exact bytes the engine compiled — a second read, a cached copy or a re-decoded form would let
    /// the digest attest bytes nobody compiled.
    pub fn load(
        engine: Arc<dyn Engine>,
        dir: &std::path::Path,
        manifest: &PinnedManifest,
    ) -> Result<Self, HostError> {
        let pinned = manifest.rules();
        if pinned.is_empty() {
            return Err(HostError::NoRules);
        }
        let extension = engine.extension();
        refuse_stray_files(dir, extension, manifest)?;

        let mut rules = Vec::with_capacity(pinned.len());
        for pin in pinned {
            let path = dir.join(format!("{}.{}", pin.id.replace('-', "_"), extension));
            let path_text = path.display().to_string();
            // ONE read. `source` is the only byte string this rule's digest and its compile both see.
            let source = match std::fs::read_to_string(&path) {
                Ok(text) => text,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    return Err(HostError::NotFound {
                        rule: pin.id.clone(),
                        path: path_text,
                    })
                }
                Err(err) => {
                    return Err(HostError::Unreadable {
                        rule: pin.id.clone(),
                        path: path_text,
                        why: err.to_string(),
                    })
                }
            };
            // The digest is over these exact bytes, taken before the engine ever decodes them.
            let actual = content_digest(source.as_bytes());
            if actual != pin.digest {
                return Err(HostError::DigestMismatch {
                    rule: pin.id.clone(),
                    path: path_text,
                    expected: pin.digest.clone(),
                    actual,
                });
            }
            // The SAME `source` is compiled: no second read, no re-derived copy.
            let compiled =
                engine
                    .compile(&path_text, &source)
                    .map_err(|why| HostError::Unreadable {
                        rule: pin.id.clone(),
                        path: path_text,
                        why,
                    })?;
            rules.push(Rule {
                id: pin.id.clone(),
                digest: actual,
                descriptor: compiled.descriptor.clone(),
                compiled,
            });
        }
        // The snapshot is derived from what THIS host compiled — the digests it computed over the
        // bytes it read — never from the caller's manifest. It equals the manifest-derived id only
        // because every digest was verified above; that equality is the point, not an echo.
        let compiled_pin: Vec<PinnedRule> = rules
            .iter()
            .map(|rule| PinnedRule {
                id: rule.id.clone(),
                digest: rule.digest.clone(),
            })
            .collect();
        let snapshot = SnapshotId::derive(engine.name(), &compiled_pin);
        Ok(Self {
            engine,
            rules,
            snapshot,
        })
    }

    /// The host-computed identity of the exact bytes this host compiled. The adapter compares it
    /// against the id derived from its shared [`PinnedManifest`]; the two agree only when the host
    /// compiled the pinned bytes under the pinned engine.
    pub fn snapshot_id(&self) -> &SnapshotId {
        &self.snapshot
    }

    /// What this host's engine has made while serving ([`Engine::counts`]).
    pub fn engine_counts(&self) -> crate::quickjs::EngineCounts {
        self.engine.counts()
    }

    /// Live heap accounting of the underlying rule engine's runtimes and compiled bytecode.
    pub fn engine_heap_census(&self) -> crate::quickjs::QuickJsHeapCensus {
        self.engine.heap_census()
    }

    /// The fact host for one whole hook call ([`Engine::call_facts`], else the call's payload and the built-ins): its caller builds it
    /// once and hands it to every run of the call, the chain and its settle packs alike.
    pub fn call_facts(&self, call: &Call) -> Box<dyn FactHost> {
        self.engine.call_facts(call).unwrap_or_else(|| {
            // An engine with no fact provider: the call's own payload and the built-ins, no setting and no live reader.
            let scalars = crate::facts::Scalars::of_call(call);
            let (environ, settings) = (std::collections::BTreeMap::new(), std::collections::BTreeMap::new());
            Box::new(crate::facts::CallFactHost::new(scalars, call.payload().clone(), environ, settings, crate::facts::FactCaps::default()))
        })
    }

    /// The descriptor of a loaded rule, or `None`. The adapter reads phases and declared facts here.
    pub fn descriptor(&self, id: &str) -> Option<&Descriptor> {
        self.rules
            .iter()
            .find(|rule| rule.id == id)
            .map(|rule| &rule.descriptor)
    }
}

impl HostedChain for HostedHost {
    /// The ids whose descriptor reads this call, preflights before judge, each phase in the pinned
    /// order (Gen3 `Snapshot::chain`, host.rs:252). This is not the bound adapter's policy order.
    fn chain(&self, call: &Call) -> Vec<String> {
        let event = call.event().as_str();
        let tool = call
            .payload()
            .get("tool_name")
            .and_then(serde_json::Value::as_str);
        let mut ids = Vec::new();
        for phase in ["preflight", "judge"] {
            for rule in &self.rules {
                if rule.descriptor.phase == phase && rule.descriptor.reads(event, tool) {
                    ids.push(rule.id.clone());
                }
            }
        }
        ids
    }

    fn run(
        &mut self,
        call: &Call,
        sink: &mut dyn FnMut(RuleAnswer) -> bool,
    ) -> Result<RunReport, HostError> {
        let mut facts = self.call_facts(call);
        self.run_selected(call, self.chain(call), &mut facts, Hold::EVERY, &mut |answer, _| sink(answer))
    }
}

impl HostedHost {
    /// The bound adapter has already selected and checked these IDs. Do not
    /// recompute a phase-ordered snapshot chain from the call here. `facts` is the call's one fact host
    /// ([`Self::call_facts`]), whatever else of the call reads it. `sink` sees each answer with the wall its rule took
    /// where it ran; `hold` names every answer it may end the run on ([`Engine::run_chain`]).
    pub(crate) fn run_selected(
        &self,
        call: &Call,
        ids: impl IntoIterator<Item = impl AsRef<str>>,
        facts: &mut Box<dyn FactHost>,
        hold: Hold,
        sink: &mut dyn FnMut(RuleAnswer, std::time::Duration) -> bool,
    ) -> Result<RunReport, HostError> {
        let mut rules = Vec::new();
        for id in ids {
            let rule = self
                .rules
                .iter()
                .find(|rule| rule.id == id.as_ref())
                .ok_or_else(|| HostError::NotFound {
                    rule: id.as_ref().into(),
                    path: String::new(),
                })?;
            rules.push(rule);
        }
        let compiled: Vec<&Compiled> = rules.iter().map(|rule| &rule.compiled).collect();
        let mut ran = 0usize;
        let mut stopped = None;
        let mut failed = None;
        // One chain, one job: the engine answers each rule in order and waits for this sink's word only after an
        // answer `hold` names.
        self.engine.run_chain(&compiled, call, facts, hold, &mut |outcome, wall| {
            let Some(rule) = rules.get(ran) else { return false };
            let (verdict, effects) = match outcome {
                ScriptOutcome::Verdict { verdict, effects } => (verdict, effects),
                ScriptOutcome::Threw(why) => (
                    RuleVerdict::CannotDecide {
                        why: format!("the rule threw: {why}"),
                        fault: Fault::Threw,
                    },
                    Vec::new(),
                ),
                ScriptOutcome::Unavailable(why) => {
                    failed = Some(HostError::Engine {
                        rule: rule.id.clone(),
                        why,
                    });
                    return false;
                }
            };
            // A CannotDecide never carries an effect (gen3: none on a cannot_decide).
            let effects = if matches!(verdict, RuleVerdict::CannotDecide { .. }) {
                Vec::new()
            } else {
                effects
            };
            ran += 1;
            let answer = RuleAnswer {
                id: rule.id.clone(),
                verdict,
                effects,
            };
            if !sink(answer, wall) {
                stopped = Some(rule.id.clone());
                return false;
            }
            true
        });
        if let Some(failed) = failed {
            return Err(failed);
        }
        Ok(RunReport { ran, stopped })
    }
}

/// The snapshot's phase-ordered convenience path, not configured policy dispatch.
///
/// One [`RuleAnswer`] is pushed per rule; returning `false` from the sink stops the
/// chain before the rest run (Gen3 `Worker::run_each`, host.rs:298). `Err` means no
/// authoritative answer exists for the batch.
pub trait HostedChain {
    /// The ids that read this call, in the pinned order, preflights before judge.
    fn chain(&self, call: &Call) -> Vec<String>;

    /// Run the pinned chain for one call, pushing one answer per rule. Returning `false` from
    /// `sink` stops before the remaining rules run; the report names the rule it stopped after.
    fn run(
        &mut self,
        call: &Call,
        sink: &mut dyn FnMut(RuleAnswer) -> bool,
    ) -> Result<RunReport, HostError>;
}
