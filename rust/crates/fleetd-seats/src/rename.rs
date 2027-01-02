//! 1. **chat** — the enrolled identity's label, its roster row and the chat files keyed by the name, under the
//!    SEAT's own identity (duty 9). Already done (`chat_done`) when the label is already the new name;
//! 2. **record** — `<state root>/seats/<seat>.json`, moved whole (record half);
//! 3. **lineage** — `<global>/.state/actors.json`: the old name an alias of the new (record half);
//! 4. **key** — the seat's key file linked under the new name in `seats.key_dir`. The old name's link stays for a
//!    live process, whose `FLEETD_KEY_FILE` names it; when the seat rests and the duty's census proves no process
//!    under the old name, nothing will read it again, so it goes once the new link stands. The agent key follows
//!    the same rule;
//!
//! The seat's FACE stays with its key (`<global>/.state/faces.json`, crate::identity). The namespace binds the face with its
//! holder's name (`face.binding` pair), so the plan refuses a new name that looks like another holder's of the same face, and
//! the step after chat asks again under the faces lock and moves the name the claim is read by. It is undone like the rest.
//!
//! State also moves the entries INSIDE the flat seat-keyed files [`keyed`] names (the
//! power-compaction opt-in file); the same undo rule holds.
//!
//! Every project's authored team that names the old name names the new one, in the same role ([`crate::team::relabels`]),
//! after the record and lineage steps.
//!
//! 5. **pane** — the pane host's own retitle, read back from its list. Step 5 never undoes the rename: a pane
//!    that would not retitle is said, and the answer exits 1.
//!
//! ## What is NOT reproduced here, and is named rather than faked

mod keyed;
mod state;

use crate::record::{self, Register, RenameRecordSide};
use crate::Error;
use serde_json::{Map, Value};
use std::path::{Path, PathBuf};

/// `fleet seat rename --migrate-keyed [--apply]`: the seat-keyed state files' step ([`keyed`]) for every rename the lineage
/// already holds, which a rename made before that step kept stale entries for. Lines to say; a dry run unless `apply`.
pub fn migrate_keyed(global_dir: &Path, apply: bool) -> Result<Vec<String>, String> {
    let pairs = record::current_names(global_dir);
    let mut lines = vec![format!("fleet seat rename --migrate-keyed: {} former name(s) in the lineage", pairs.len())];
    lines.extend(keyed::Keyed::backfill(global_dir, &pairs, apply)?);
    Ok(lines)
}

pub const MANAGE: &str = "seats.manage";

pub const USAGE: &str = "usage: fleet seat rename <seat> <new> [--apply]  |  fleet seat rename --migrate-keyed [--apply]";

/// A cross-duty step describes exactly the rows its application will compare and move.
/// Front supplies these at plan time; each successful write supplies its own compensation.
pub struct Move {
    pub place: &'static str,
    pub counts: Vec<String>,
    /// The capabilities this step's apply checks, each answered by that check.
    pub authority: Vec<Authority>,
    pub apply: Box<dyn FnOnce() -> Result<StepUndo, String>>,
}

/// One capability `--apply` checks, answered by the check the apply itself makes, so the dry run and the apply cannot
/// disagree. The preview prints each as an `authority:` line; the apply refuses before any write while one is NOT held.
pub struct Authority {
    pub capability: String,
    /// What the capability is asked for (`fleet settings mood.lead_seat`).
    pub what: String,
    /// Whose grant is asked: the caller's proved name, or the enrolled identity itself for the chat relabel.
    pub holder: String,
    pub held: Held,
}

/// The answer the apply's own check gives a capability, read before the apply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Held {
    /// The check passes.
    Yes,
    /// The apply admits this step without the capability; the text says why.
    NotAsked(String),
    /// The check refuses; the text is its own words, or empty when the line already says them.
    No(String),
    /// This process cannot run the check before the apply; the apply still runs it. Never read as held.
    Unknown(String),
}

impl Authority {
    fn status(&self) -> String {
        let who = if self.holder.is_empty() { "an unnamed caller" } else { self.holder.as_str() };
        match &self.held {
            Held::Yes => format!("held by {who}"),
            Held::NotAsked(why) => format!("not asked - {why}"),
            Held::Unknown(why) => format!("UNKNOWN - {why}; --apply asks it then"),
            Held::No(why) => {
                let why = if why.is_empty() { String::new() } else { format!(" ({why})") };
                let seat = if self.holder.is_empty() { "<seat>" } else { self.holder.as_str() };
                let grant = crate::identity::grant_line(seat, &std::collections::BTreeSet::from([self.capability.clone()]));
                format!(
                    "NOT held by {who}{why}; ask a holder of the capability {} names (identity.add by default): {grant}",
                    crate::identity::PROMOTE_BY
                )
            }
        }
    }

    /// The preview's line.
    pub fn line(&self) -> String {
        format!("authority: {} ({}): {}", self.capability, self.what, self.status())
    }

    /// The apply's refusal, the same words as the preview's line, or `None` when the check does not refuse.
    pub fn refusal(&self) -> Option<String> {
        matches!(self.held, Held::No(_)).then(|| format!("{} ({}): {}", self.capability, self.what, self.status()))
    }
}

pub type PlanMoves = dyn Fn(&str, &str, &Value) -> Result<Vec<Move>, String> + Send + Sync;

/// The seams the composing verb calls: the other duties' halves and the naming canon.
///
/// `Arc`, not `&`, because the FRONT composes them after both duties exist (duty 9's chat is built after duty 2's
/// seats in `duties_at`) and hands this verb `Arc::clone`s; see [`crate::duty::SeatsDuty::with_rename_seams`].
#[derive(Default, Clone)]
pub struct RenameSeams {
    pub moves: Option<std::sync::Arc<PlanMoves>>,
    /// DUTY 9's chat rename: the enrolled identity's label, roster row and keyed files, plus the read the plan makes before any write.
    pub chat: Option<std::sync::Arc<dyn record::seams::ChatIdentityRename + Send + Sync>>,
    /// DUTY 2's pane retitle (host + read-back), or `None` when this front has no host to retitle in.
    pub pane: Option<std::sync::Arc<dyn record::seams::PaneRetitle + Send + Sync>>,
    pub canon: Option<std::sync::Arc<dyn record::seams::CanonCheck + Send + Sync>>,
    pub tell: Option<fleetd_bones::bnw::Tell>,
    /// The same notice typed into the renamed seat's pane — the `fleet seat type` door (`seat_type_as`), bound by the front.
    pub note: Option<PaneNote>,
}

/// `(seat, text)` typed into the seat's pane, `Ok` when the line went in ([`crate::duty::seat_type_as`]'s door).
pub type PaneNote = std::sync::Arc<dyn Fn(&str, &str) -> Result<(), String> + Send + Sync>;

/// IT LIVES IN `rename` RATHER THAN `record::seams` BECAUSE IT READS THE HOST. `record` is the light module
/// (`duty2_naming_canon.rs` case 14 refuses a host-module or duty-module reference there), and resolving a host needs
/// the settings reader; `rename` is the composing verb's own module and may read both. `record::seams::HostRetitle`
/// re-exports this type, so the seam's public path is unchanged.
pub struct HostRetitle {
    pub global_dir: PathBuf,
    pub state_root: PathBuf,
}

impl record::seams::PaneRetitle for HostRetitle {
    fn retitle(&self, host_name: Option<&str>, handle: &str, label: &str) -> Result<(), Error> {
        let settings = crate::duty::DutyHostSettings { global: &self.global_dir, state_root: &self.state_root };
        let named = host_name.filter(|name| !name.is_empty());
        let host = match named {
            Some(name) => crate::host::host_of(&settings, name).map_err(|err| {
                Error::refused(format!("the record names pane host {name}: {err} ({handle} keeps its old title)"))
            })?,
            None => match crate::host::detect(&settings).map_err(|err| Error::unreadable(err.to_string()))? {
                Some((_name, host)) => host,
                None => {
                    return Err(Error::refused(format!(
                        "no pane host named by seats.pane_host is reachable from this box ({handle} keeps its old title)"
                    )))
                }
            },
        };
        host.title(handle, label).map_err(|err| Error::refused(err.to_string()))?;
        let shown = host
            .list(Some(5.0))
            .map_err(|err| Error::refused(format!("{handle}: the host would not list its panes ({err})")))?
            .into_iter()
            .find(|pane| pane.handle == handle)
            .and_then(|pane| pane.tab_title.or(pane.title));
        if shown.as_deref() != Some(label) {
            return Err(Error::refused(format!(
                "retitle of {handle} asked, but the host reads {shown:?}, not {label:?}"
            )));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlanStop {
    /// A check before any write found the rename cannot go ahead.
    Refused(String),
    /// The old record is gone and the lineage already names the new name: nothing to do, exit 0.
    Unchanged,
}

/// What a plan found, kept so `apply` does not read it twice.
pub struct Plan {
    state: state::Books,
    /// The seat-keyed state files ([`keyed`]) that name the old name inside.
    keyed: keyed::Keyed,
    wall: Option<Value>,
    moves: Vec<Move>,
    /// The project teams that name the old name.
    teams: Vec<crate::team::Relabel>,
    record: Map<String, Value>,
    /// Where the seat's conversation is looked for after the rename.
    conversation: Option<String>,
    /// The proxy folder to write into the moved record: one found by the old name alone, which a new name would lose.
    folder: Option<String>,
    /// The key binding, when a key dir and a key file exist.
    key: Option<KeyPlan>,
    /// The seat's agent-service key (crate::agentmint), when the old name holds one.
    agent_key: Option<AgentKeyPlan>,
    /// The face the seat's key wears, when it wears one, and the rules its pair is checked by.
    face: Option<(String, crate::identity::FaceRules)>,
    /// The enrolled identity's current label, when the chat half knows one (`self.identity`'s `name`).
    identity: Option<String>,
    /// Whether the chat rename already ran (`label.casefold() == new`).
    chat_done: bool,
    /// Every capability the apply checks, in step order, each answered by the apply's own check.
    authority: Vec<Authority>,
    title: String,
    /// Whether the old name's key links go once the new ones stand: the seat rests (its rest book, as `state` read it)
    /// and the caller's census proves no process under the old name. Otherwise they stay for the live process.
    old_links_go: bool,
}

/// Why the old name's key links go: nothing will read them again.
const OLD_LINK_GOES: &str = "the seat rests or was never started, and no live process runs under the old name";

/// What happens to the old name's link, said beside the link the key steps make.
fn old_link_word(goes: bool) -> String {
    if goes { format!("the old name's link goes: {OLD_LINK_GOES}") } else { "the old name's link stays for the live process".to_owned() }
}

struct KeyPlan {
    public: String,
    old_key: PathBuf,
    new_key: PathBuf,
    linked: bool,
}

/// The seat's agent-service key file (`<global>/seats/<seat>/<agentmint.key_file>`, crate::agentmint): linked under the
/// new name, as the seat key is, so a launch and a face mirror under the new name find the key the agent was minted
/// with; and the agent id the old name derives, kept in the moved record when the record stores none, so the renamed
/// seat stays that agent rather than one its new name would derive.
struct AgentKeyPlan {
    old_key: PathBuf,
    new_key: PathBuf,
    linked: bool,
    keep: Option<String>,
}

/// One rename: the plan, then (with `--apply`) the move.
pub struct Rename<'a> {
    register: &'a Register,
    global_dir: &'a Path,
    old: String,
    new: String,
    /// The caller's name as the front proved it (`ctx.name`), the rename's one authority word.
    who: String,
    /// Whether the caller holds `seats.manage` (`seatauth.has_capability(ctx, MANAGE)`).
    manage: bool,
    seams: RenameSeams,
    caller: Value,
    /// The hard link the key step makes. The real one is [`std::fs::hard_link`]; a tooth that needs the link to FAIL
    /// (the step a rename must put back) sets its own. One seam, not an env flag read inside the verb.
    link: FnLink,
    /// Whether a live process still runs under the old name, as the caller's census read it
    /// ([`crate::wake::relaunch::process_gone`], through [`crate::duty::SeatsDuty`]'s own reading). UNKNOWN until a caller
    /// says: the old name's key links then stay, as they always did.
    process: crate::wake::relaunch::ProcessGone,
}

/// `os.link(old, new)`.
pub type FnLink = Box<dyn Fn(&Path, &Path) -> std::io::Result<()> + Send + Sync>;

/// One done step's undo. `record`'s undos own everything they restore; the chat step's borrows the seam it
/// reverses through, so this list carries the rename's own lifetime.
pub type StepUndo = Box<dyn FnOnce() -> Result<(), Error>>;

/// The answer a plan or an apply gives: the lines to print, and the exit code (1 only for a pane that would not
/// retitle after a rename that stands).
pub struct Answer {
    pub lines: Vec<String>,
    pub rc: i32,
}

impl Plan {
    fn counts(&self) -> Vec<String> {
        let mut lines = self.state.counts();
        if self.keyed.len() > 0 { lines.push(format!("  seat-keyed files: {}", self.keyed.len())); }
        lines.push(format!("  wall-door: {}", usize::from(self.wall.is_some())));
        lines.extend(self.conversation.iter().map(|line| format!("  conversation: {line}")));
        lines.extend(self.folder.iter().map(|dir| format!("  proxy folder: the record names {dir}")));
        lines.extend(self.teams.iter().map(|team| format!("  {}", team.line())));
        for step in &self.moves { lines.extend(step.counts.iter().map(|line| format!("  {line}"))); }
        lines
    }
}

impl<'a> Rename<'a> {
    #[allow(clippy::too_many_arguments)]
    // writes: the seat's key links; named seats.key_dir
    pub fn new(
        register: &'a Register,
        global_dir: &'a Path,
        old: impl Into<String>,
        new: impl Into<String>,
        who: impl Into<String>,
        manage: bool,
        seams: RenameSeams,
    ) -> Self {
        Self {
            register,
            global_dir,
            old: old.into(),
            new: new.into(),
            who: who.into(),
            manage,
            seams,
            caller: Value::Null,
            process: crate::wake::relaunch::ProcessGone::Unknown,
            // A refusing placeholder, as this crate's host slots default: the real link is installed by [`Self::with_link`]
            // on the next line, so the default step and a tooth's fault are set in exactly one place.
            link: Box::new(|_: &Path, _: &Path| {
                Err(std::io::Error::new(std::io::ErrorKind::Unsupported, "no key-link seam is installed"))
            }),
        }
        .with_link(Box::new(|old: &Path, new: &Path| std::fs::hard_link(old, new)))
    }

    pub(crate) fn with_caller(mut self, caller: Option<&Value>) -> Self {
        if let Some(caller) = caller { self.caller = caller.clone(); }
        self
    }

    /// The same rename, told whether a live process still runs under the old name (the duty's census reading).
    pub fn with_process(mut self, process: crate::wake::relaunch::ProcessGone) -> Self {
        self.process = process;
        self
    }

    /// The same rename with a different key-link: the real `os.link` by default (installed by [`Self::new`]), or a tooth's
    /// fault, or a filesystem without hard links.
    pub fn with_link(mut self, link: FnLink) -> Self {
        self.link = link;
        self
    }

    pub fn plan(&self) -> Result<Plan, PlanStop> {
        let (old, new) = (self.old.as_str(), self.new.as_str());
        if old.to_lowercase() == new.to_lowercase() {
            return Err(PlanStop::Refused("the new name is the old one".to_owned()));
        }
        if !record::valid_name(new) {
            return Err(PlanStop::Refused(format!(
                "{new} is no seat name: the seat record and key dir take 1-64 of [A-Za-z0-9._-], never . or .. (record::valid_name)"
            )));
        }
        if !crate::identity::valid_label(new) {
            return Err(PlanStop::Refused(format!(
                "{new} can never be an enrolled identity's label: the identity store takes a letter or digit first, then up to 127 of [A-Za-z0-9._:/@-] (identity::valid_label, seatauth.py:64)"
            )));
        }
        if let Some(why) = record::owner_name_refusal(self.global_dir, new) { return Err(PlanStop::Refused(why)); }
        if !self.manage
            && self.who.to_lowercase() != old.to_lowercase()
            && self.who.to_lowercase() != new.to_lowercase()
        {
            return Err(PlanStop::Refused(format!(
                "{} may not rename {}: a seat renames itself, and another seat's rename needs {}",
                self.who, old, MANAGE
            )));
        }
        let mut authority = vec![Authority {
            capability: MANAGE.to_owned(),
            what: format!("rename {old}, another seat's name"),
            holder: self.who.clone(),
            held: if self.manage { Held::Yes } else { Held::NotAsked(format!("the caller is {} itself", self.who)) },
        }];
        // A NAME EARNS CAPABILITIES: the seat-key check gives a key what its name earns (the integrator's verbs for
        // `seats.integrator_seat`, an authored lead's `settings.scoped_set`), with the administrator's key, at its next pass.
        // A rename onto a name that earns more is that grant, held to `fleet seat grant`'s rule whoever asks it.
        let gain = crate::duty::name_gain(self.global_dir, old, new).map_err(|why| PlanStop::Refused(format!("what {new} earns does not read: {why}")))?;
        if !gain.is_empty() {
            let gives: Vec<&str> = gain.iter().map(String::as_str).collect();
            let (by, held) = crate::duty::may_promote(self.global_dir, Some(&self.caller), &gives).map_err(PlanStop::Refused)?;
            authority.push(Authority {
                capability: by.to_owned(),
                what: format!("rename onto {new}, a name whose key is given {} that {old}'s is not", gain.join(", ")),
                holder: self.who.clone(),
                held: if held { Held::Yes } else { Held::No(String::new()) },
            });
        }
        let record = match self.register.get_map(old) {
            Ok(Some(record)) => record,
            Ok(None) => {
                let renamed = match self.register.get_map(new) {
                    Ok(present) => present.is_some(),
                    Err(err) => {
                        return Err(PlanStop::Refused(format!("no seat record names {old} ({err})")))
                    }
                };
                if let Some(names) = self.lineage_names(old) {
                    if names.contains(&new.to_lowercase()) && renamed {
                        return Err(PlanStop::Unchanged);
                    }
                }
                return Err(PlanStop::Refused(format!("no seat record names {old}")));
            }
            Err(err) => return Err(PlanStop::Refused(format!("no seat record names {old} ({err})"))),
        };
        match self.register.get_map(new) {
            Ok(None) => {}
            Ok(Some(_)) => return Err(PlanStop::Refused(format!("a seat record already names {new}"))),
            Err(err) => return Err(PlanStop::Refused(format!("no seat record names {new} ({err})"))),
        }
        // Settings and chat readers match a seat name whatever its case, so a record naming the new name in another case
        // holds it too.
        let names = self.register.names().map_err(|err| PlanStop::Refused(format!("the seat records did not list ({err})")))?;
        if let Some(held) = names.iter().find(|name| name.as_str() != old && name.eq_ignore_ascii_case(new)) {
            return Err(PlanStop::Refused(format!("a seat record already names {held}, which {new} matches whatever the case")));
        }
        if let Some(canon) = self.seams.canon.as_ref() {
            if let Some(why) = canon.refusal(old, new) {
                return Err(PlanStop::Refused(why));
            }
        }
        let state = state::Books::plan(self.global_dir, old, new).map_err(PlanStop::Refused)?;
        let keyed = keyed::Keyed::plan(self.global_dir, old, new).map_err(PlanStop::Refused)?;
        if let Some(why) = record::lineage_refusal(self.global_dir, old, new).map_err(|err| PlanStop::Refused(err.to_string()))? {
            return Err(PlanStop::Refused(why));
        }
        let key = match self.key_dir() {
            None => None,
            Some(dir) => {
                let old_key = dir.join(format!("{old}.json"));
                let new_key = dir.join(format!("{new}.json"));
                let public = public_key(&old_key)?;
                let mut linked = false;
                if std::fs::symlink_metadata(&new_key).is_ok() {
                    if public.is_none() || !same_path(&old_key, &new_key) {
                        return Err(PlanStop::Refused(format!(
                            "a key file already holds the name {new} ({})",
                            new_key.display()
                        )));
                    }
                    linked = true;
                }
                public.map(|public| KeyPlan { public, old_key, new_key, linked })
            }
        };
        let mut enrolled: Option<String> = None;
        let mut chat_done = false;
        if let Some(public) = key.as_ref().map(|k| k.public.clone()) {
            let Some(chat) = self.seams.chat.as_ref() else {
                return Err(PlanStop::Refused(format!(
                    "this process holds no identity store to rename {old}'s enrolled identity in (duty 9's chat \
                     rename is not bound to this front)"
                )));
            };
            match match chat.enrolled(&public) {
                Ok(found) => found,
                Err(err) => return Err(PlanStop::Refused(err.to_string())),
            } {
                None => {}
                Some((label, _project)) => {
                    if label.to_lowercase() == new.to_lowercase() {
                        chat_done = true;
                    } else if label.to_lowercase() != old.to_lowercase() {
                        return Err(PlanStop::Refused(format!(
                            "{old}'s key is enrolled as {label}, neither {old} nor {new}"
                        )));
                    }
                    enrolled = Some(label);
                }
            }
            if let Some(label) = enrolled.as_ref().filter(|_| !chat_done) {
                authority.push(Authority {
                    capability: crate::identity::store::rename::VERB.to_owned(),
                    what: format!("chat: relabel the enrolled identity {label} as {new}, as that identity"),
                    holder: label.clone(),
                    held: chat.relabel_authority(&public),
                });
            }
            if enrolled.is_some() && !chat_done && self.seams.chat.is_none() {
                return Err(PlanStop::Refused(format!(
                    "{old}'s enrolled identity needs duty 9's chat rename, and this front binds none \
                     (ledger socket_op:fleetd:chat.rename)"
                )));
            }
        }
        if let Some(chat) = self.seams.chat.as_ref() {
            let own = key.as_ref().map(|k| k.public.as_str());
            for (other_key, _project, label) in chat.others().map_err(|err| PlanStop::Refused(err.to_string()))? {
                if !own.is_some_and(|own| own.eq_ignore_ascii_case(&other_key)) && label.eq_ignore_ascii_case(new) {
                    return Err(PlanStop::Refused(format!("another enrolled identity is named {new}")));
                }
            }
        }
        let conversation = conversation_after(self.global_dir, &record, old, new)?;
        let folder = unnamed_proxy_folder(self.global_dir, &record, old);
        let agent_key = self.agent_key_plan(&record)?;
        let face = match key.as_ref() {
            Some(key) => self.face_plan(&key.public)?,
            None => None,
        };
        let title = title_of(&record, old, new, self.global_dir);
        if self.seams.moves.is_some() {
            for (_, facts) in record::register_facts(self.register).map_err(|err| PlanStop::Refused(err.to_string()))? {
                // Either name: a setting's seat reference renamed TO a family word would select the whole family.
                let words: Vec<_> = [facts.family, facts.provider].into_iter().flatten().collect();
                if let Some(seat) = [old, new].into_iter().find(|seat| words.iter().any(|word| word.eq_ignore_ascii_case(seat))) {
                    return Err(PlanStop::Refused(format!("{seat} is also a registered family or provider; cannot distinguish seat references")));
                }
            }
        }
        let wall = crate::walldoor::Door::new(self.global_dir).rename_entry(old, new).map_err(PlanStop::Refused)?;
        let mut moves = match &self.seams.moves {
            Some(plan) => plan(old, new, &self.caller).map_err(PlanStop::Refused)?,
            None => Vec::new(),
        };
        for step in &mut moves { authority.append(&mut step.authority); }
        let teams = crate::team::relabels(self.global_dir, old, new, &self.who).map_err(PlanStop::Refused)?;
        // The rest is the plan's own read of the rest book; the process is the caller's census, never a second reader here.
        let now = fleetd_infra::time::UtcTimestamp::now().map(|t| t.as_unix_f64()).unwrap_or(0.0);
        // A seat nobody has started has no process to keep them for, and the next seat given the old name would find them.
        let unstarted = record.contains_key("ts") && record::never_started(&record) && ["handle", "pid"].iter().all(|k| record.get(*k).is_none_or(Value::is_null));
        let old_links_go = unstarted && self.process != crate::wake::relaunch::ProcessGone::Live
            || self.process == crate::wake::relaunch::ProcessGone::Gone && state.rests(now);
        Ok(Plan { state, keyed, wall, moves, teams, record, conversation, folder, key, agent_key, face, identity: enrolled, chat_done, authority, title, old_links_go })
    }

    pub fn preview(&self, plan: &Plan) -> Answer {
        let (old, new) = (self.old.as_str(), self.new.as_str());
        let chat = if plan.chat_done {
            format!("already {new} (its chat rename ran before)")
        } else if plan.identity.is_some() {
            format!("relabel {old}'s enrolled identity and roster row as {new}, carrying its chat files")
        } else {
            format!("no enrolled identity holds {old}'s key; nothing in chat moves")
        };
        let goes = plan.old_links_go;
        let key = match plan.key.as_ref() {
            Some(k) if k.linked && goes => format!("already linked as {} ({})", k.new_key.display(), old_link_word(goes)),
            Some(k) if k.linked => format!("already linked as {}", k.new_key.display()),
            Some(k) => format!("link {} as {} ({})", k.old_key.display(), k.new_key.display(), old_link_word(goes)),
            None => "no key file to link".to_owned(),
        };
        let handle = plan.record.get("handle").and_then(Value::as_str);
        let pane = match handle {
            Some(handle) => format!("retitle {handle} as {:?}", plan.title),
            None => "no pane recorded; nothing to retitle".to_owned(),
        };
        let mut lines = vec![format!("dry-run: fleet seat rename {old} {new} would:"), format!("  {}", plan.state.summary())];
        lines.extend(plan.counts());
        lines.extend([
                format!("  chat: {chat}"),
                format!(
                    "  record: move {} to {}",
                    self.register.own_path(old).display(),
                    self.register.own_path(new).display()
                ),
                format!(
                    "  lineage: record {old} as a former name of {new} in {}",
                    record::lineage_path(self.global_dir).display()
                ),
                format!("  key: {key}"),
        ]);
        if let Some(agent) = plan.agent_key.as_ref() {
            let link = if agent.linked {
                format!("already linked as {}", agent.new_key.display())
            } else {
                format!("link {} as {}", agent.old_key.display(), agent.new_key.display())
            };
            let link = if goes { format!("{link} ({})", old_link_word(goes)) } else { link };
            let keep = agent.keep.as_ref().map(|id| format!("; keep {id} in the record")).unwrap_or_default();
            lines.push(format!("  agent key: {link}{keep}"));
        }
        if let Some((face, _)) = plan.face.as_ref() {
            lines.push(format!("  face: {face} stays worn, under {new}"));
        }
        lines.push(format!("  pane: {pane}"));
        let inbox = if self.seams.tell.is_some() {
            format!("one inbox row telling {new} its new name")
        } else {
            "no inbox door is bound; the seat is not told".to_owned()
        };
        let pane_note = if self.seams.note.is_some() { ", and the same notice typed into its pane" } else { "" };
        lines.push(format!("  seat: {inbox}{pane_note}"));
        lines.extend(plan.authority.iter().map(|a| format!("  {}", a.line())));
        lines.push("nothing was written; --apply renames".to_owned());
        Answer { lines, rc: 0 }
    }

    pub fn apply(&mut self, mut plan: Plan) -> Answer {
        // The authority the preview said, refused here before any write: the same answer, the same words.
        let refusals: Vec<String> = plan.authority.iter().filter_map(Authority::refusal).collect();
        if !refusals.is_empty() {
            let why = refusals.join("; ");
            return Answer { lines: vec![format!("fleet seat rename {} {}: refused - {why}; nothing was written", self.old, self.new)], rc: 1 };
        }
        let mut said: Vec<String> = Vec::new();
        let mut done: Vec<(&'static str, StepUndo)> = Vec::new();
        // Hold an admitted identity-store lease across Steps 1-4 and any rollback so handover
        // waits for a chat-step compensation write before closing SQLite. Dropped (along with
        // `done`'s undo closures) before Step 5: pane retitle never undoes the rename.
        let identity_lease = if plan.identity.is_some() && !plan.chat_done {
            match self.seams.chat.as_ref() {
                Some(chat) => match chat.hold_identity_store() {
                    Ok(lease) => lease.map(std::sync::Arc::new),
                    Err(err) => return rolled_back(&self.old, &self.new, "chat", &err.to_string(), done, said),
                },
                None => None,
            }
        } else {
            None
        };
        let door = crate::walldoor::Door::new(self.global_dir);
        let wall_lock = match door.lock_rename(&self.old, &self.new, &plan.wall) {
            Ok(lock) => lock,
            Err(why) => return rolled_back(&self.old, &self.new, "wall-door", &why, done, said),
        };
        let counts = plan.counts();
        // Even the first observer of the new chat label must see its rest.
        if let Err(err) = plan.state.install(self.global_dir, &self.old, &self.new, false, &mut done) {
            return rolled_back(&self.old, &self.new, "state", &err, done, said);
        }
        if let Err(err) = plan.keyed.install(&mut done) {
            return rolled_back(&self.old, &self.new, "keyed state", &err, done, said);
        }
        if let Some(entry) = plan.wall.take() {
            if let Err(why) = door.move_entry_locked(&self.old, &self.new, &entry) {
                return rolled_back(&self.old, &self.new, "wall-door", &why, done, said);
            }
            let (old, new) = (self.old.clone(), self.new.clone());
            done.push(("wall-door", Box::new(move || door.move_entry_locked(&new, &old, &entry).map_err(Error::refused))));
        }
        // Step 1: chat. Its undo is the chat rename reversed, as the seat's NEW identity.
        match self.chat_step(&plan, identity_lease.as_ref(), &mut said) {
            Ok(undo) => {
                if let Some(undo) = undo {
                    done.push(("chat", undo));
                }
            }
            Err(err) => return rolled_back(&self.old, &self.new, "chat", &err.to_string(), done, said),
        }
        // The face's name, once the store answers the new label: a claim made since the plan is seen under the faces lock.
        match self.face_step(&plan, &mut said) {
            Ok(undo) => {
                if let Some(undo) = undo {
                    done.push(("face", undo));
                }
            }
            Err(why) => return rolled_back(&self.old, &self.new, "face", &why, done, said),
        }
        // Steps 2 and 3: record, then lineage, through the record half, which hands back named undos.
        let side = RenameRecordSide::new(self.register, self.global_dir, self.old.clone(), self.new.clone());
        match side.step_undos(&mut said) {
            Ok(undos) => done.extend(undos),
            Err(err) => return rolled_back(&self.old, &self.new, "record", &err.to_string(), done, said),
        }
        if let Err(err) = plan.state.install(self.global_dir, &self.old, &self.new, true, &mut done) {
            return rolled_back(&self.old, &self.new, "state", &err, done, said);
        }
        // A rename moves no folder, so the record says where the proxy's is (the record step's undo takes it back).
        if let Some(dir) = plan.folder.as_ref() {
            let named = self.register.get_map(&self.new).and_then(|moved| {
                let mut moved = moved.ok_or_else(|| Error::refused(format!("no seat record names {} after the record step", self.new)))?;
                moved.insert("directory".into(), Value::from(dir.as_str()));
                record::put_map(self.register, &self.new, &mut moved)
            });
            if let Err(err) = named {
                return rolled_back(&self.old, &self.new, "proxy folder", &err.to_string(), done, said);
            }
        }
        // The teams: a list names the seat by its name alone, so it moves with the name.
        for team in std::mem::take(&mut plan.teams) {
            if let Err(why) = team.apply(self.global_dir, &self.who) {
                return rolled_back(&self.old, &self.new, "team", &why, done, said);
            }
            let (global, who) = (self.global_dir.to_path_buf(), self.who.clone());
            done.push(("team", Box::new(move || team.undo(&global, &who).map_err(Error::refused))));
        }
        // The new record exists, and both names still have their rest. Retire neither until
        // every duty has accepted the same move. Roll back only the rows each one actually wrote.
        for step in std::mem::take(&mut plan.moves) {
            match (step.apply)() {
                Ok(undo) => done.push((step.place, undo)),
                Err(why) => return rolled_back(&self.old, &self.new, step.place, &why, done, said),
            }
        }
        // Step 4: key.
        match self.key_step(&plan, &mut said) {
            Ok(undo) => {
                if let Some(undo) = undo {
                    done.push(("key", undo));
                }
            }
            Err(err) => return rolled_back(&self.old, &self.new, "key", &err.to_string(), done, said),
        }
        // Step 4b: the agent-service key, and the agent id the moved record keeps.
        match self.agent_key_step(&plan, &mut said) {
            Ok(undo) => {
                if let Some(undo) = undo {
                    done.push(("agent-key", undo));
                }
            }
            Err(err) => return rolled_back(&self.old, &self.new, "agent-key", &err.to_string(), done, said),
        }
        // Last reversible step: retain the original books until the new identity is complete.
        if let Err(err) = plan.state.retire(&mut done) {
            return rolled_back(&self.old, &self.new, "state", &err, done, said);
        }
        said.push(plan.state.summary());
        said.extend(counts);
        drop(wall_lock);
        drop(done);
        drop(identity_lease);
        // Step 5: the pane. Never undoes the rename; a failure exits 1.
        let pane_rc = self.pane_step(&plan, &mut said);
        said.extend(self.tell(plan.old_links_go));
        let mut lines = vec![format!("fleet seat rename {} {}: renamed", self.old, self.new)];
        lines.extend(said);
        Answer { lines, rc: pane_rc }
    }

    // ---- the five steps ----

    fn chat_step(
        &self,
        plan: &Plan,
        lease: Option<&std::sync::Arc<crate::identity::store::shared::StoreLease>>,
        said: &mut Vec<String>,
    ) -> Result<Option<StepUndo>, Error> {
        if plan.identity.is_none() || plan.chat_done {
            said.push(format!(
                "chat: {}",
                if plan.chat_done { format!("already {}", self.new) } else { "no enrolled identity to relabel".to_owned() }
            ));
            return Ok(None);
        }
        let Some(chat) = self.seams.chat.clone() else {
            // The plan already refused this; a caller that skipped the plan gets the same refusal here.
            return Err(Error::refused(
                "the chat step needs duty 9's rename, and this front binds none",
            ));
        };
        let Some(public) = plan.key.as_ref().map(|k| k.public.clone()) else {
            return Err(Error::refused(
                "the plan named an enrolled identity but no key to resolve it by",
            ));
        };
        let key = format!("seat-rename-{}", record::hex_token_pub(8));
        match lease {
            Some(lease) => chat.rename_identity_under(lease, &public, &self.old, &self.new, &key)?,
            None => chat.rename_identity(&public, &self.old, &self.new, &key)?,
        }
        said.push(format!(
            "chat: relabelled {}'s enrolled identity and roster row as {}",
            self.old, self.new
        ));
        let (old, new) = (self.old.clone(), self.new.clone());
        let undo_lease = lease.cloned();
        Ok(Some(Box::new(move || chat.undo_rename(undo_lease.as_deref(), &public, &old, &new, &key))))
    }

    /// The new name, beside the name each enrolled key has now, as the chat half reads the identity store.
    fn with_names<T>(&self, ask: impl FnOnce(&crate::identity::Names<'_>) -> T) -> T {
        let now = || -> Result<std::collections::BTreeMap<String, String>, String> {
            let Some(chat) = self.seams.chat.as_ref() else { return Ok(Default::default()) };
            Ok(chat.others().map_err(|err| err.to_string())?.into_iter().map(|(key, _project, label)| (key, label)).collect())
        };
        ask(&crate::identity::Names { mine: &self.new, now: &now })
    }

    /// Why the face the seat wears stops the rename, in words.
    fn face_refusal(&self, err: &crate::identity::FaceError) -> String {
        use crate::identity::FaceError;
        match err {
            FaceError::Taken { holder, .. } => format!(
                "{} looks like the name of {}, which wears the same face (kaomoji_taken); two seats share a face only under names that do not look alike, so take another name",
                self.new,
                holder.as_deref().unwrap_or("another seat")
            ),
            FaceError::NamesUnread(why) => format!("another seat wears the same face, and whether {} looks like its name is not known ({why})", self.new),
            other => format!("whether {} may wear {}'s face is not known ({other})", self.new, self.old),
        }
    }

    /// The face the seat's key wears, checked with the new name before any write ([`crate::identity::rename_check`]).
    fn face_plan(&self, public: &str) -> Result<Option<(String, crate::identity::FaceRules)>, PlanStop> {
        let state_root = self.register.records_dir().parent().unwrap_or(self.global_dir);
        let rules = crate::duty::face_rules(self.global_dir, state_root).map_err(|why| PlanStop::Refused(format!("the face settings do not read ({why})")))?;
        let state = crate::identity::state_dir_of(self.global_dir);
        match self.with_names(|names| crate::identity::rename_check(&state, public, names, &rules)) {
            Ok(row) => Ok(row.and_then(|row| row.face).map(|face| (face, rules))),
            Err(err) => Err(PlanStop::Refused(self.face_refusal(&err))),
        }
    }

    /// The face's step: the pair asked again under the faces lock, then the claim's name moved.
    fn face_step(&self, plan: &Plan, said: &mut Vec<String>) -> Result<Option<StepUndo>, String> {
        let (Some((face, rules)), Some(key)) = (plan.face.as_ref(), plan.key.as_ref()) else { return Ok(None) };
        let state = crate::identity::state_dir_of(self.global_dir);
        let Some(was) = self.with_names(|names| crate::identity::rename(&state, &key.public, names, rules)).map_err(|err| self.face_refusal(&err))? else {
            return Ok(None);
        };
        said.push(format!("face: {face} stays worn, under {}", self.new));
        let public = key.public.clone();
        Ok(Some(Box::new(move || crate::identity::put_name(&state, &public, was.name).map_err(|err| Error::refused(format!("the face's name was not put back ({err})"))))))
    }

    // writes: the seat's key links; named seats.key_dir
    fn key_step(&self, plan: &Plan, said: &mut Vec<String>) -> Result<Option<StepUndo>, Error> {
        let Some(key) = plan.key.as_ref() else {
            said.push(format!("key: no key file names {}; nothing to link", self.old));
            return Ok(None);
        };
        let made: Option<StepUndo> = if key.linked {
            said.push(format!("key: already linked as {}", key.new_key.display()));
            None
        } else {
            match (self.link)(&key.old_key, &key.new_key) {
                Ok(()) => {
                    said.push(format!(
                        "key: {}'s key is bound to {} ({}; {})",
                        self.old,
                        self.new,
                        key.new_key.display(),
                        old_link_word(plan.old_links_go)
                    ));
                    let new_key = key.new_key.clone();
                    Some(Box::new(move || match std::fs::remove_file(&new_key) {
                        Ok(()) => Ok(()),
                        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
                        Err(err) => Err(Error::unreadable(format!("{} not removed ({err})", new_key.display()))),
                    }))
                }
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists && same_path(&key.old_key, &key.new_key) => {
                    // Not there at plan time, there now: this rename's chat step made it. A rollback puts the estate
                    // back as the plan found it, so its undo removes the link while it is still that same file.
                    said.push(format!("key: already linked as {} (linked since the plan)", key.new_key.display()));
                    let (old_key, new_key) = (key.old_key.clone(), key.new_key.clone());
                    Some(Box::new(move || {
                        if !same_path(&old_key, &new_key) {
                            return Ok(());
                        }
                        std::fs::remove_file(&new_key)
                            .map_err(|err| Error::unreadable(format!("{} not removed ({err})", new_key.display())))
                    }))
                }
                Err(err) => return Err(Error::refused(format!("{}: {err}", key.new_key.display()))),
            }
        };
        Ok(retire_old_link("key", &key.old_key, &key.new_key, plan.old_links_go, made, said))
    }

    /// The seat's agent-service key under the old name, read before any write: its file under both names, whether the
    /// new name already links the very same file, and the agent id to keep (crate::agentmint::agent_of) when the record
    /// stores none. A different file under the new name refuses, as the seat key's does.
    fn agent_key_plan(&self, record: &Map<String, Value>) -> Result<Option<AgentKeyPlan>, PlanStop> {
        const KEY_FILE: &str = "agentmint.key_file";
        let refused = |why: String| PlanStop::Refused(why);
        let file = crate::duty::settings::read_settings_map(self.global_dir)
            .map_err(|why| refused(format!("the settings file does not read, so the seat's agent key file ({KEY_FILE}) is unknown ({why})")))?;
        let leaf = file.get(KEY_FILE).or_else(|| crate::duty::settings::shipped_defaults().get(KEY_FILE)).and_then(Value::as_str).unwrap_or("");
        let old_key = crate::agentmint::key_path_at(self.global_dir, &self.old, leaf).map_err(refused)?;
        match std::fs::symlink_metadata(&old_key) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(refused(format!("{} does not read ({err})", old_key.display()))),
            Ok(meta) if !meta.is_file() => return Err(refused(format!("{} is not a regular file", old_key.display()))),
            Ok(_) => {}
        }
        let new_key = crate::agentmint::key_path_at(self.global_dir, &self.new, leaf).map_err(refused)?;
        let linked = match std::fs::symlink_metadata(&new_key) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => false,
            Err(err) => return Err(refused(format!("{} does not read ({err})", new_key.display()))),
            Ok(_) if same_path(&old_key, &new_key) => true,
            Ok(_) => return Err(refused(format!("an agent key file already holds the name {} ({})", self.new, new_key.display()))),
        };
        let keep = match record.get(crate::agentmint::AGENT_ID_FIELD) {
            None | Some(Value::Null) => crate::agentmint::agent_of(&self.old, record).ok(),
            Some(_) => None,
        };
        Ok(Some(AgentKeyPlan { old_key, new_key, linked, keep }))
    }

    /// The agent-service key's step: the agent id kept in the moved record first (the record step's undo takes the whole
    /// new record back), then the key linked under the new name, its folder made when there was none. The undo removes
    /// the link and a folder this step made. The old name's link stays for a live process and goes as the seat key's does
    /// ([`retire_old_link`]); the old name's folder stays either way.
    // writes: fleet's own
    fn agent_key_step(&self, plan: &Plan, said: &mut Vec<String>) -> Result<Option<StepUndo>, Error> {
        let Some(agent) = plan.agent_key.as_ref() else { return Ok(None) };
        if let Some(id) = agent.keep.as_ref() {
            let mut moved = self.register.get_map(&self.new)?.ok_or_else(|| Error::refused(format!("no seat record names {} after the record step", self.new)))?;
            if !moved.contains_key(crate::agentmint::AGENT_ID_FIELD) {
                moved.insert(crate::agentmint::AGENT_ID_FIELD.into(), Value::from(id.as_str()));
                record::put_map(self.register, &self.new, &mut moved)?;
                said.push(format!("agent key: {} stays {id}", self.new));
            }
        }
        if agent.linked {
            said.push(format!("agent key: already linked as {}", agent.new_key.display()));
            return Ok(retire_old_link("agent key", &agent.old_key, &agent.new_key, plan.old_links_go, None, said));
        }
        let dir = agent.new_key.parent().ok_or_else(|| Error::refused("the agent key path has no folder"))?.to_path_buf();
        let made = match std::fs::symlink_metadata(&dir) {
            Ok(_) => false,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                fleetd_infra::fs::create_private_dirs(&dir).map_err(|err| Error::unreadable(format!("{} not made ({err})", dir.display())))?;
                true
            }
            Err(err) => return Err(Error::unreadable(format!("{} does not read ({err})", dir.display()))),
        };
        if let Err(err) = std::fs::hard_link(&agent.old_key, &agent.new_key) {
            if made { let _ = std::fs::remove_dir(&dir); }
            return Err(Error::refused(format!("{}: {err}", agent.new_key.display())));
        }
        said.push(format!("agent key: {}'s agent key is bound to {} ({}; {})", self.old, self.new, agent.new_key.display(), old_link_word(plan.old_links_go)));
        let new_key = agent.new_key.clone();
        let unlink: StepUndo = Box::new(move || {
            match std::fs::remove_file(&new_key) {
                Ok(()) => {}
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => return Err(Error::unreadable(format!("{} not removed ({err})", new_key.display()))),
            }
            if made {
                std::fs::remove_dir(&dir).map_err(|err| Error::unreadable(format!("{} not removed ({err})", dir.display())))?;
            }
            Ok(())
        });
        Ok(retire_old_link("agent key", &agent.old_key, &agent.new_key, plan.old_links_go, Some(unlink), said))
    }

    fn pane_step(&self, plan: &Plan, said: &mut Vec<String>) -> i32 {
        let Some(handle) = plan.record.get("handle").and_then(Value::as_str) else {
            said.push("pane: no pane recorded; nothing to retitle".to_owned());
            return 0;
        };
        let label = plan.title.as_str();
        let Some(pane) = self.seams.pane.as_ref() else {
            said.push(
                "pane: NOT retitled - no pane host is bound to this front; its next start titles it from the record"
                    .to_owned(),
            );
            return 1;
        };
        let host_name = plan.record.get("pane_host").and_then(Value::as_str);
        match pane.retitle(host_name, handle, label) {
            Ok(()) => {
                said.push(format!("pane: {handle} reads {label:?}"));
                0
            }
            Err(err) => {
                said.push(format!(
                    "pane: NOT retitled - {handle}: {err}; its next start titles it from the record"
                ));
                1
            }
        }
    }

    fn tell(&self, gone: bool) -> Vec<String> {
        let keys = if gone {
            format!("its key file now stands under {} alone, since no process runs under {}", self.new, self.old)
        } else {
            "its key file is linked under both names".to_owned()
        };
        let line = format!(
            "your seat was renamed {} -> {}. Re-arm your beacon now under the new name (`fleet chat wait --seat {}`, in the \
             background): the one running waits under the name its start froze. Your environment still names {}; {keys}, \
             and your next relaunch starts as {}.",
            self.old, self.new, self.new, self.old, self.new
        );
        let mut said = vec![format!("beacon: {line}")];
        let body = format!(
            "@{} your seat was renamed {} -> {}: you are @{} now — answer the lines that begin @{}. Your environment \
             still names {}; {keys}; your next relaunch starts as {}. If you run `fleet chat wait`, re-arm it under \
             the new name: the one running waits under the name its start froze.",
            self.new, self.old, self.new, self.new, self.new, self.old, self.new
        );
        match &self.seams.tell {
            Some(tell) => {
                let key = format!("seats/rename/{}/{}", self.old, self.new);
                match tell(&self.new, &body, &key) {
                    Ok(()) => said.push(format!("seat: {} was told its new name in its inbox", self.new)),
                    Err(why) => said.push(format!("seat: {} was not told its new name in its inbox ({why})", self.new)),
                }
            }
            None => said.push(format!("seat: no inbox door is bound; {} was not told its new name", self.new)),
        }
        if let Some(note) = &self.seams.note {
            match note(&self.new, &body) {
                Ok(()) => said.push(format!("pane: the rename notice was typed into {}'s pane", self.new)),
                Err(why) => said.push(format!("pane: the rename notice was not typed into {}'s pane ({why}); its inbox row stands", self.new)),
            }
        }
        said
    }

    // ---- the plan's supporting reads ----

    fn lineage_names(&self, name: &str) -> Option<std::collections::BTreeSet<String>> {
        let (doc, _raw) = record::read_lineage_pub(&record::lineage_path(self.global_dir)).ok()?;
        let aid = doc.get("by_name")?.as_object()?.get(&name.to_lowercase())?.as_str()?;
        let actor = doc.get("actors")?.as_object()?.get(aid)?.as_object()?;
        let mut names = std::collections::BTreeSet::new();
        if let Some(canon) = actor.get("canonical_name").and_then(Value::as_str) {
            names.insert(canon.to_lowercase());
        }
        if let Some(aliases) = actor.get("aliases").and_then(Value::as_array) {
            for alias in aliases.iter().filter_map(Value::as_str) {
                names.insert(alias.to_lowercase());
            }
        }
        Some(names)
    }

    fn key_dir(&self) -> Option<PathBuf> {
        let path = self.global_dir.join("settings.json");
        let doc = fleetd_infra::fs::read_regular(&path)
            .ok()
            .and_then(|bytes| fleetd_infra::json::decode::<Value>(&bytes).ok());
        // Distinguish ABSENT from PRESENT: `None` key -> the shipped default `keys`; a present string -> itself,
        // where an empty string is the operator's "no key dir" and yields no key step; a present non-string is
        // outside the text law and falls back to the shipped default.
        let dir = match doc.as_ref().and_then(|doc| doc.get("seats.key_dir")) {
            Some(Value::String(raw)) if raw.is_empty() => return None,
            Some(Value::String(raw)) => raw.clone(),
            Some(_) => "keys".to_owned(),
            None => "keys".to_owned(),
        };
        let dir = Path::new(&dir);
        Some(if dir.is_absolute() { dir.to_path_buf() } else { self.global_dir.join(dir) })
    }
}

/// Where `record`'s program will look for its conversation once it is called `new`; refused when one stands under `old`
/// and the new name would read another.
fn conversation_after(global_dir: &Path, record: &Map<String, Value>, old: &str, new: &str) -> Result<Option<String>, PlanStop> {
    if let Some(before) = crate::opencodestore::store_of(global_dir, old, record) {
        // No lineage joins the names yet: this reads what `new` holds of its own.
        let own = crate::opencodestore::store_of(global_dir, new, record).filter(|path| path.is_file() && *path != before);
        if let Some(other) = own.as_ref().filter(|_| before.is_file()) {
            return Err(PlanStop::Refused(format!(
                "{old}'s OpenCode conversation is {}, and as {new} it would read {}; nothing was written",
                before.display(), other.display()
            )));
        }
        let looked = own.unwrap_or(before);
        let there = if looked.is_file() { "" } else { " (none there yet)" };
        return Ok(Some(format!("OpenCode store {}{there}", looked.display())));
    }
    if let Some(store) = crate::devinstore::store_of(record) {
        return Ok(Some(format!("Devin store {}, by its record", store.display())));
    }
    if let Some(session) = crate::recipe::own_session_file(record) {
        return Ok(Some(session.map_or_else(|why| why, |path| format!("session file {}, by its launch line", path.display()))));
    }
    Ok(record.get("config_home").and_then(Value::as_str).filter(|home| !home.is_empty()).map(|home| format!("home {home}, by its record")))
}

/// The folder of a proxy seat whose record names none, while `old` still finds it.
fn unnamed_proxy_folder(global_dir: &Path, record: &Map<String, Value>, old: &str) -> Option<String> {
    let named = record.get("directory").and_then(Value::as_str).is_some_and(|dir| !dir.is_empty());
    if named || record.get("harness").and_then(Value::as_str) != Some(crate::recipe::CLAUDE_PROXY) {
        return None;
    }
    let dir = record::kept_dir(global_dir, &global_dir.join("seats"), old, "config.yaml");
    dir.join("config.yaml").is_file().then(|| dir.display().to_string())
}

pub fn unchanged_line(old: &str, new: &str) -> String {
    format!("fleet seat rename {old} {new}: already renamed: nothing was written and nobody was told")
}

fn rolled_back(
    old: &str,
    new: &str,
    failed: &str,
    err: &str,
    done: Vec<(&'static str, StepUndo)>,
    mut said: Vec<String>,
) -> Answer {
    let mut put_back: Vec<&'static str> = Vec::new();
    let mut stuck: Vec<String> = Vec::new();
    let mut identity_stuck = false;
    for (name, undo) in done.into_iter().rev() {
        // Never strip rest from a name a failed compensation may still expose.
        if name == "destination rest" && identity_stuck {
            stuck.push("destination rest retained".to_owned());
            continue;
        }
        match undo() {
            Ok(()) => put_back.push(name),
            Err(again) => {
                identity_stuck |= matches!(name, "chat" | "record" | "lineage" | "wall-door");
                stuck.push(format!("{name} ({again})"));
            }
        }
    }
    let mut line = format!(
        "fleet seat rename {old} {new}: REFUSED - the {failed} step failed ({err}); put back: {}",
        if put_back.is_empty() { "nothing had moved".to_owned() } else { put_back.join(", ") }
    );
    if !stuck.is_empty() {
        line.push_str(&format!("; NOT put back, by hand: {}", stuck.join("; ")));
    }
    said.push(line);
    Answer { lines: said, rc: 1 }
}

fn public_key(path: &Path) -> Result<Option<String>, PlanStop> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(PlanStop::Refused(format!("key file {} is unreadable ({err})", path.display())))
        }
    };
    use std::os::unix::fs::MetadataExt;
    if !meta.is_file() || meta.mode() & 0o077 != 0 {
        return Err(PlanStop::Refused(format!(
            "key file {} is not a private regular file",
            path.display()
        )));
    }
    let doc = fleetd_infra::fs::read_regular(path)
        .ok()
        .and_then(|bytes| fleetd_infra::json::decode::<Value>(&bytes).ok());
    let key = doc
        .as_ref()
        .and_then(|doc| doc.get("public_key_hex").and_then(Value::as_str))
        .filter(|key| !key.is_empty());
    match key {
        Some(key) => Ok(Some(key.to_lowercase())),
        None => Err(PlanStop::Refused(format!(
            "key file {} names no public key",
            path.display()
        ))),
    }
}

/// `os.path.samestat`: two stats name the same inode on the same device.
fn same_file(a: &std::fs::Metadata, b: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    a.dev() == b.dev() && a.ino() == b.ino()
}

/// `os.path.samestat(os.lstat(a), os.lstat(b))`: both paths stand and are one file. A symlink is its own inode, never
/// its target's: a key file reached through a link refuses (`_public_key`).
fn same_path(a: &Path, b: &Path) -> bool {
    match (std::fs::symlink_metadata(a), std::fs::symlink_metadata(b)) {
        (Ok(a), Ok(b)) => same_file(&a, &b),
        _ => false,
    }
}

/// THE OLD NAME'S LINK, once the new one stands (`made`: the undo of the link this step made, if any). Kept unless the plan
/// read the seat at rest with no live process (`goes`); then removed while it is still the very file the new name holds,
/// as the link undo checks. A link that no longer is that file, or will not go, stays and is said: the rename stands
/// either way. The undo links the old name again BEFORE the new link is undone, so a rollback never leaves the key under
/// neither name, and puts the estate back as the plan found it.
// writes: the old name's key links; named seats.key_dir
fn retire_old_link(what: &str, old_key: &Path, new_key: &Path, goes: bool, made: Option<StepUndo>, said: &mut Vec<String>) -> Option<StepUndo> {
    // A writer may replace either name before rollback. Only undo a link while
    // the other name still holds the same file, even when retirement was skipped.
    let made = made.map(|unlink| -> StepUndo {
        let (old, new) = (old_key.to_path_buf(), new_key.to_path_buf());
        Box::new(move || {
            if !same_path(&old, &new) {
                return Err(Error::unreadable(format!("{} not removed: {} no longer links the same file", new.display(), old.display())));
            }
            unlink()
        })
    });
    if !goes {
        return made;
    }
    if !same_path(old_key, new_key) {
        said.push(format!("{what}: {} is no longer the same file as {}, so it stays", old_key.display(), new_key.display()));
        return made;
    }
    if let Err(err) = std::fs::remove_file(old_key) {
        said.push(format!("{what}: the old name's link {} stays ({err})", old_key.display()));
        return made;
    }
    said.push(format!("{what}: the old name's link removed ({}): {OLD_LINK_GOES}", old_key.display()));
    let (old_key, new_key) = (old_key.to_path_buf(), new_key.to_path_buf());
    Some(Box::new(move || {
        match std::fs::hard_link(&new_key, &old_key) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists && same_path(&old_key, &new_key) => {}
            Err(err) => return Err(Error::unreadable(format!("{} not linked again ({err})", old_key.display()))),
        }
        made.map_or(Ok(()), |undo| undo())
    }))
}

fn title_of(record: &Map<String, Value>, old: &str, new: &str, global_dir: &Path) -> String {
    if let Some(title) = record.get("title").and_then(Value::as_str).filter(|t| !t.is_empty()) {
        return if title == old { new.to_owned() } else { title.to_owned() };
    }
    let mut moved = record.clone();
    moved.insert("seat".into(), new.into());
    let mut settings = crate::identity::MapSettings::new();
    if let Ok(bytes) = fleetd_infra::fs::read_regular(&global_dir.join("settings.json")) {
        if let Ok(Value::Object(map)) = fleetd_infra::json::decode::<Value>(&bytes) {
            for (key, value) in map {
                settings.set(&key, value);
            }
        }
    }
    crate::identity::pane_name(Some(global_dir), &Value::Object(moved), Some(&settings))
}

