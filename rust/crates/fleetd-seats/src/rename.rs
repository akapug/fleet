//! `fleet seat rename <seat> <new> [--apply]` (gen3 `fleetd/seats/rename.py`): one seat's name, moved
//! everywhere fleet binds it, or nothing moved.
//!
//! THE ONE COMPOSING VERB of the rename transaction. [`crate::record::RenameRecordSide`] owns the record and
//! lineage half; this module owns gen3's ORDER (rename.py:218-230), the chat step before it (duty 9's
//! [`crate::record::seams::ChatIdentityRename`]), the key link after it, the pane retitle last (duty 2
//! [`crate::record::seams::PaneRetitle`]), and the rollback that puts the four moving steps back in reverse when
//! one fails (rename.py:232-244). Every check runs before anything is written (rename.py:119-190).
//!
//! A seat's name is held in five places; a rename that moves fewer splits the seat in two (12-03:
//! `fleet chat seat rename gemini-agy fleet-rebuild-neon` moved only the first). The five, in the order moved:
//!
//! 1. **chat** — the enrolled identity's label, its roster row and the chat files keyed by the name, under the
//!    SEAT's own identity (duty 9). Already done (`chat_done`) when the label is already the new name;
//! 2. **record** — `<state root>/seats/<seat>.json`, moved whole (record half);
//! 3. **lineage** — `<global>/.state/actors.json`: the old name an alias of the new (record half);
//! 4. **key** — the seat's key file linked under the new name in `seats.key_dir`, the old link kept for the live
//!    process;
//! 5. **pane** — the pane host's own retitle, read back from its list. Step 5 never undoes the rename: a pane
//!    that would not retitle is said, and the answer exits 1.
//!
//! Steps 1-4 are ONE MOVE. A failure in any of them puts back what moved, in reverse, and the answer names the
//! step that failed and what was put back (rename.py:232-244): chat's undo is the chat rename reversed, the
//! record half hands back named undos for record and lineage, and the key step's undo unlinks the new link.
//!
//! ## What is NOT reproduced here, and is named rather than faked
//!
//! * THE ENROLLED IDENTITY'S LABEL (step 1's store half). gen3's chat rename relabels `identity_keys.label`
//!   through `seatauth.rename_identity` and moves chat's by-name projections (roster row, `.dm-redirect`,
//!   `renames.jsonl`, keyed state files). That is DUTY 9's, gated at OPEN 16 in [`crate::identity`] (the store
//!   reader this crate has is read-only `identities()`, and the write half is `identity.add` alone). The chat
//!   step here takes [`crate::record::seams::ChatIdentityRename`]; a caller that can serve it is a duty-9 seam
//!   (ledger rows `socket_op:fleetd:chat.rename` and `py_file:fleetd/chatread/parts/joinrename.py`, DUTY 9). No cycle
//!   blocks the front (it owns both crates); but binding it before the identity store is populated would move the
//!   roster and key while the label and lineage stayed behind, so the verb refuses when the seam is unbound.
//!   The front binds it (`fleetd_front::rename_seams::production`, the only crate that owns both duties) at the store
//!   gen3 itself writes — see `fleetd_front::rename_seams::identity_store_root` for the one live consequence.
//! * THE KEY FILE'S SEED. This module never reads, prints or fixtures a seed: it lstats the key file, reads only
//!   `public_key_hex`, and links the file. Tests use synthetic key material, never a credential.
//! * `_tell`'s DM. gen3 DMs the renamed seat when the CALLER is another seat; the self-rename answers the
//!   beacon line on stdout, which is what the tooth asserts.

use crate::record::{self, Register, RenameRecordSide};
use crate::Error;
use serde_json::{Map, Value};
use std::path::{Path, PathBuf};

/// The capability a caller that is not the seat itself must hold (rename.py:39 `MANAGE`).
pub const MANAGE: &str = "seats.manage";

/// The verb's usage line (rename.py:42 `USAGE`).
pub const USAGE: &str = "usage: fleet seat rename <seat> <new> [--apply]";

/// The seams the composing verb calls: the two other duties' halves, and the naming canon.
///
/// `Arc`, not `&`, because the FRONT composes them after both duties exist (duty 9's chat is built after duty 2's
/// seats in `duties_at`) and hands this verb `Arc::clone`s; see [`crate::duty::SeatsDuty::with_rename_seams`].
#[derive(Default, Clone)]
pub struct RenameSeams {
    /// DUTY 9's chat rename: the enrolled identity's label, roster row and keyed files, plus the read the plan
    /// makes before any write. `None` when this front binds no chat duty (gen3's `verbs.chat_join is None`).
    pub chat: Option<std::sync::Arc<dyn record::seams::ChatIdentityRename + Send + Sync>>,
    /// DUTY 2's pane retitle (host + read-back), or `None` when this front has no host to retitle in.
    pub pane: Option<std::sync::Arc<dyn record::seams::PaneRetitle + Send + Sync>>,
    /// The seat naming canon (`names.rename_refusal`), or `None` on a tree without it (gen3 refuses nothing then).
    pub canon: Option<std::sync::Arc<dyn record::seams::CanonCheck + Send + Sync>>,
}

/// DUTY 2's pane retitle over the configured pane host (`hosts/*.py` `title` + `list`), gen3 `rename.py` `_pane`.
///
/// IT LIVES IN `rename` RATHER THAN `record::seams` BECAUSE IT READS THE HOST. `record` is the light module
/// (`duty2_naming_canon.rs` case 14 refuses a host-module or duty-module reference there), and resolving a host needs
/// the settings reader; `rename` is the composing verb's own module and may read both. `record::seams::HostRetitle`
/// re-exports this type, so the seam's public path is unchanged.
///
/// The host is resolved per retitle, so a setting that changes takes effect without a restart, and the RECORD'S OWN
/// `pane_host` wins over the box-wide setting — gen3's `self.record.get("pane_host") or
/// self.home.setting("seats.pane_host")` (`fleetd/seats/rename.py:320`). A live estate mixes hosts (`tmux@node-a`,
/// `headless`, `held`), so a retitle that always used the setting would ask the wrong host: at best "NOT retitled"
/// where gen3 succeeded, at worst — two hosts sharing a handle space, both `%N` — the WRONG pane retitled and the
/// read-back, from the same wrong host, reporting success.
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
        // gen3 reads the title back from the host's own list and refuses a title the host did not take
        // (`rename.py:326-331`): a retitle the host dropped is said, never assumed.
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

/// Why a plan stopped: a check refused it, or (rename.py:131-136) the rename already ran and is the no-op answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlanStop {
    /// A check before any write found the rename cannot go ahead. The text is gen3's own words.
    Refused(String),
    /// The old record is gone and the lineage already names the new name: nothing to do, exit 0.
    Unchanged,
}

/// What a plan found, kept so `apply` does not read it twice.
pub struct Plan {
    /// The record the old name held (gen3 `self.record`).
    record: Map<String, Value>,
    /// The key binding, when a key dir and a key file exist.
    key: Option<KeyPlan>,
    /// The enrolled identity's current label, when the chat half knows one (`self.identity`'s `name`).
    identity: Option<String>,
    /// Whether the chat rename already ran (`label.casefold() == new`).
    chat_done: bool,
    /// The pane title the moved record gives (rename.py:188-197 `title()`).
    title: String,
}

struct KeyPlan {
    public: String,
    old_key: PathBuf,
    new_key: PathBuf,
    linked: bool,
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
    /// The hard link the key step makes. The real one is [`std::fs::hard_link`]; a tooth that needs the link to FAIL
    /// (the step a rename must put back) sets its own. One seam, not an env flag read inside the verb.
    link: FnLink,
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

impl<'a> Rename<'a> {
    #[allow(clippy::too_many_arguments)]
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
            // A refusing placeholder, as this crate's host slots default: the real link is installed by [`Self::with_link`]
            // on the next line, so the default step and a tooth's fault are set in exactly one place.
            link: Box::new(|_: &Path, _: &Path| {
                Err(std::io::Error::new(std::io::ErrorKind::Unsupported, "no key-link seam is installed"))
            }),
        }
        .with_link(Box::new(|old: &Path, new: &Path| std::fs::hard_link(old, new)))
    }

    /// The same rename with a different key-link: the real `os.link` by default (installed by [`Self::new`]), or a tooth's
    /// fault, or a filesystem without hard links.
    pub fn with_link(mut self, link: FnLink) -> Self {
        self.link = link;
        self
    }

    /// rename.py:119-216 `Plan.__init__`: every check, before anything is written.
    pub fn plan(&self) -> Result<Plan, PlanStop> {
        let (old, new) = (self.old.as_str(), self.new.as_str());
        if old.to_lowercase() == new.to_lowercase() {
            return Err(PlanStop::Refused("the new name is the old one".to_owned()));
        }
        // EVERY DOOR'S NAME RULE, BEFORE THE FIRST WRITE. The new name goes through doors with rules of their own: the
        // record and the key dir take `record::valid_name` (which refuses `.` and `..`), the identity store's label takes
        // `identity::valid_label` (`seatauth.py:64` LABEL: a letter or digit first). A name one door takes and a later one
        // refuses stops the rename part-way, and a seat with no enrolled identity yet would move to a name its next
        // enrolment can never take; so both are judged here, and the refusal names the rule. gen3 checks only
        // `valid_name` (rename.py:53) and its plan (rename.py:119-178) and `seatauth.rename_identity` no
        // label rule, so this is stricter than gen3 on purpose. Only the NEW name is judged: an old name that fails the
        // label rule is exactly the seat a rename should be able to cure.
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
        // rename.py:127-129: the caller is the seat itself (either name) or holds seats.manage.
        if !self.manage
            && self.who.to_lowercase() != old.to_lowercase()
            && self.who.to_lowercase() != new.to_lowercase()
        {
            return Err(PlanStop::Refused(format!(
                "{} may not rename {}: a seat renames itself, and another seat's rename needs {}",
                self.who, old, MANAGE
            )));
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
        if let Some(canon) = self.seams.canon.as_ref() {
            if let Some(why) = canon.refusal(old, new) {
                return Err(PlanStop::Refused(why));
            }
        }
        // rename.py:143-146: no OTHER lineage actor holds the new name as a former name.
        if let Some(why) = record::lineage_refusal(self.global_dir, old, new).map_err(|err| PlanStop::Refused(err.to_string()))? {
            return Err(PlanStop::Refused(why));
        }
        // rename.py:147-157: the key binding.
        let key = match self.key_dir() {
            None => None,
            Some(dir) => {
                let old_key = dir.join(format!("{old}.json"));
                let new_key = dir.join(format!("{new}.json"));
                let public = public_key(&old_key)?;
                let old_meta = std::fs::symlink_metadata(&old_key);
                let new_meta = std::fs::symlink_metadata(&new_key);
                let mut linked = false;
                if new_meta.is_ok() {
                    let same = match (public.is_some(), &old_meta, &new_meta) {
                        (true, Ok(a), Ok(b)) => same_file(a, b),
                        _ => false,
                    };
                    if !same {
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
        // rename.py:158-178: the enrolled identity that key proves, and its collision with another name.
        let mut enrolled: Option<String> = None;
        let mut chat_done = false;
        if let Some(public) = key.as_ref().map(|k| k.public.clone()) {
            // rename.py:161-167: the rename runs IN the identity store, so a front with none refuses it here, before
            // any write, rather than moving the record and leaving the enrolled label behind.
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
                Some((label, project)) => {
                    if label.to_lowercase() == new.to_lowercase() {
                        chat_done = true;
                    } else if label.to_lowercase() != old.to_lowercase() {
                        return Err(PlanStop::Refused(format!(
                            "{old}'s key is enrolled as {label}, neither {old} nor {new}"
                        )));
                    }
                    let others = match chat.others() {
                        Ok(rows) => rows,
                        Err(err) => return Err(PlanStop::Refused(err.to_string())),
                    };
                    for (other_key, other_project, other_label) in others {
                        if other_key != public
                            && other_project == project
                            && other_label.to_lowercase() == new.to_lowercase()
                        {
                            return Err(PlanStop::Refused(format!(
                                "another enrolled identity is named {new}"
                            )));
                        }
                    }
                    enrolled = Some(label);
                }
            }
            if enrolled.is_some() && !chat_done && self.seams.chat.is_none() {
                return Err(PlanStop::Refused(format!(
                    "{old}'s enrolled identity needs duty 9's chat rename, and this front binds none \
                     (ledger socket_op:fleetd:chat.rename)"
                )));
            }
        }
        let title = title_of(&record, old, new, self.global_dir);
        Ok(Plan { record, key, identity: enrolled, chat_done, title })
    }

    /// rename.py:199-214 `preview()`: the dry-run plan, saying what each of the five places would move.
    pub fn preview(&self, plan: &Plan) -> Answer {
        let (old, new) = (self.old.as_str(), self.new.as_str());
        let chat = if plan.chat_done {
            format!("already {new} (its chat rename ran before)")
        } else if plan.identity.is_some() {
            format!("relabel {old}'s enrolled identity and roster row as {new}, carrying its chat files")
        } else {
            format!("no enrolled identity holds {old}'s key; nothing in chat moves")
        };
        let key = match plan.key.as_ref() {
            Some(k) if k.linked => format!("already linked as {}", k.new_key.display()),
            Some(k) => format!(
                "link {} as {} (the old name's link stays for the live process)",
                k.old_key.display(),
                k.new_key.display()
            ),
            None => "no key file to link".to_owned(),
        };
        let handle = plan.record.get("handle").and_then(Value::as_str);
        let pane = match handle {
            Some(handle) => format!("retitle {handle} as {:?}", plan.title),
            None => "no pane recorded; nothing to retitle".to_owned(),
        };
        Answer {
            lines: vec![
                format!("dry-run: fleet seat rename {old} {new} would:"),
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
                format!("  pane: {pane}"),
                "nothing was written; --apply renames".to_owned(),
            ],
            rc: 0,
        }
    }

    /// rename.py:218-230 `apply()`: the four moving steps, the rollback, then the pane and the beacon.
    pub fn apply(&mut self, plan: Plan) -> Answer {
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
        // Step 1: chat. Its undo is the chat rename reversed, as the seat's NEW identity.
        match self.chat_step(&plan, identity_lease.as_ref(), &mut said) {
            Ok(undo) => {
                if let Some(undo) = undo {
                    done.push(("chat", undo));
                }
            }
            Err(err) => return rolled_back(&self.old, &self.new, "chat", &err.to_string(), done, said),
        }
        // Steps 2 and 3: record, then lineage, through the record half, which hands back named undos.
        let side = RenameRecordSide::new(self.register, self.global_dir, self.old.clone(), self.new.clone());
        match side.step_undos(&mut said) {
            Ok(undos) => done.extend(undos),
            Err(err) => return rolled_back(&self.old, &self.new, "record", &err.to_string(), done, said),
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
        drop(done);
        drop(identity_lease);
        // Step 5: the pane. Never undoes the rename; a failure exits 1.
        let pane_rc = self.pane_step(&plan, &mut said);
        said.extend(self.tell());
        let mut lines = vec![format!("fleet seat rename {} {}: renamed", self.old, self.new)];
        lines.extend(said);
        Answer { lines, rc: pane_rc }
    }

    // ---- the five steps ----

    /// rename.py:246-259 `_chat`: the chat rename as the seat's own identity, or the "already" line.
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
        // The row the plan found, by its key: gen3 hands its plan's identity dict to the chat half
        // (rename.py:246-249), so both halves act on one resolution, never two.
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
        let (old, new, back) = (self.old.clone(), self.new.clone(), format!("{key}-back"));
        let undo_lease = lease.cloned();
        Ok(Some(Box::new(move || match undo_lease.as_deref() {
            Some(lease) => chat.rename_identity_under(lease, &public, &new, &old, &back),
            None => chat.rename_identity(&public, &new, &old, &back),
        })))
    }

    /// rename.py:301-311 `_key`: hard-link the seat's key file under the new name; the old link stays.
    fn key_step(&self, plan: &Plan, said: &mut Vec<String>) -> Result<Option<StepUndo>, Error> {
        let Some(key) = plan.key.as_ref() else {
            said.push(format!("key: no key file names {}; nothing to link", self.old));
            return Ok(None);
        };
        if key.linked {
            said.push(format!("key: already linked as {}", key.new_key.display()));
            return Ok(None);
        }
        (self.link)(&key.old_key, &key.new_key)
            .map_err(|err| Error::refused(format!("{}: {err}", key.new_key.display())))?;
        said.push(format!(
            "key: {}'s key is bound to {} ({}; the old name's link stays for the live process)",
            self.old,
            self.new,
            key.new_key.display()
        ));
        let new_key = key.new_key.clone();
        Ok(Some(Box::new(move || match std::fs::remove_file(&new_key) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(Error::unreadable(format!("{} not removed ({err})", new_key.display()))),
        })))
    }

    /// rename.py:313-335 `_pane`: retitle and read the title back -> the answer's exit code.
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
        // gen3 prefers the record's own host over the box-wide setting (`rename.py:320`), so a live estate that mixes
        // hosts (`tmux@node-a`, `headless`, `held`) retitles through the host that actually holds this handle.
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

    /// rename.py:337-350 `_tell`: a running seat keeps the name its start froze, so it must re-arm.
    fn tell(&self) -> Vec<String> {
        let line = format!(
            "your seat was renamed {} -> {}. Re-arm your beacon now under the new name (`fleet chat wait --seat {}`, in the \
             background): the one running waits under the name its start froze. Your environment still names {}; its key \
             file is linked under both names, and your next relaunch starts as {}.",
            self.old, self.new, self.new, self.old, self.new
        );
        // The self-rename answers the line on stdout; another seat's caller would be DMed (duty 9's door, not this
        // crate's to open), and the same line is the honest answer when that path is not bound.
        let _ = &self.who;
        vec![format!("beacon: {line}")]
    }

    // ---- the plan's supporting reads ----

    /// rename.py:180-186 `_lineage_names`: every name the actor lineage gives `name` (canonical + aliases), or
    /// None for an actor the lineage does not hold.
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

    /// rename.py:149-150 `seats.key_dir`, joined under the global dir when relative (absolute stands). The catalog
    /// default is `keys` (`fleetd/defaults.d/seats.json`), so an ABSENT key reads that. A PRESENT key with an empty
    /// value (`"empty_ok": true`) means the operator chose "no key dir": gen3's `if key_dir` sees `""` as falsy and
    /// starts the seat with no key, so this returns None and no key step runs. A present non-string value fails the
    /// catalog's text law and folds back to the shipped `keys` default, as gen3's `shipped()` fallback does.
    fn key_dir(&self) -> Option<PathBuf> {
        let path = self.global_dir.join("settings.json");
        // The composed settings are optional: an absent or unreadable file reads the default key dir (gen3
        // `home.setting` over a missing document), so the error path is deliberately collapsed here.
        // fail-open-allow: an absent or malformed settings file reads the shipped default, never a silent rename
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

/// The "already renamed" no-op's one line (gen3 `unchanged.said`: `<subject>: already <state>: nothing was written
/// and nobody was told`).
pub fn unchanged_line(old: &str, new: &str) -> String {
    format!("fleet seat rename {old} {new}: already renamed: nothing was written and nobody was told")
}

/// A step failure's answer: each done step put back in reverse, then the refusal line naming what was put back
/// (rename.py:232-244).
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
    for (name, undo) in done.into_iter().rev() {
        match undo() {
            Ok(()) => put_back.push(name),
            Err(again) => stuck.push(format!("{name} ({again})")),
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

/// rename.py:86-98 `_public_key`: the public key hex a private regular key file names. A link, a shared file or a
/// file naming no key refuses. The seed is never read.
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

/// rename.py:188-197 `title()`: the moved record's own `title` (the record half already carried an old-name title
/// to the new name),
/// else its pane name (`seat_identity.title` -> `identity.pane_name` over `<global>/settings.json`).
fn title_of(record: &Map<String, Value>, old: &str, new: &str, global_dir: &Path) -> String {
    if let Some(title) = record.get("title").and_then(Value::as_str).filter(|t| !t.is_empty()) {
        return if title == old { new.to_owned() } else { title.to_owned() };
    }
    let mut settings = crate::identity::MapSettings::new();
    // A settings file that will not read leaves the pane-name settings at their defaults (gen3 `home.setting` over
    // the composed document); the title falls back to the pane name, so the collapse is deliberate.
    // fail-open-allow: a missing or malformed settings file reads the shipped pane-name defaults
    if let Ok(bytes) = fleetd_infra::fs::read_regular(&global_dir.join("settings.json")) {
        if let Ok(Value::Object(map)) = fleetd_infra::json::decode::<Value>(&bytes) {
            for (key, value) in map {
                settings.set(&key, value);
            }
        }
    }
    crate::identity::pane_name(&Value::Object(record.clone()), Some(&settings))
}
