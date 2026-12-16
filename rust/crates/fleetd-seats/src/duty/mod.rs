//! Duty 2 on the front's seam (`fleetd_infra::duty`): the `fleet seat …` verbs this crate can serve today, and the
//! classifier the words router uses to tell a write from a read.
//!
//! ## Only the verbs whose answer this crate fully determines
//!
//! A registered verb that returns a seam refusal, or that answers UNKNOWN for every input because the reader it needs
//! is not built, is worse than one that is absent: the caller cannot tell "not ready" from "nothing to say". So this
//! duty claims exactly two verbs, each backed end to end by real code and ported from gen3's own body:
//!
//! - **`seat catalog`** (gen3 `fleetd/seats/verbs.py` `catalog`, 1056-1075): the families and harnesses the register
//!   actually holds, grouped from [`crate::record::Register::names`]/[`Register::get_map`]. No model registry, cost or
//!   window table — exactly gen3's "basic" catalog.
//! - **`seat rename <seat> <new> [--apply]`** (gen3 `fleetd/seats/rename.py`): one seat's name moved everywhere
//!   fleet binds it — chat, record, lineage, key, pane — or nothing moved (see [`crate::rename`]). A bare rename is the
//!   preview; `--apply` moves. The cross-duty chat step and pane retitle arrive as [`crate::rename::RenameSeams`],
//!   bound by the front; with a chat seam unbound the rename still moves the record, lineage and key for a seat whose
//!   enrolled identity needs no relabel, and refuses before any write when one does.
//! - **`seat face [--rechoose]`** (gen3 `verbs.py` 369-415 over `fleetd/face.py` `claim`/`rechoose`): a calling seat
//!   claims its one face by its enrolled key, or replants one it planted under the old rule. The whole write contract
//!   gen3 uses lives in this crate — [`crate::identity::claim`]/[`rechoose`] take the faces lock and write atomically,
//!   and the record mirror rides [`crate::record::put_map`], which takes the seat's custody fence.
//! - **`seat add <seat> --harness …`** (gen3 `fleetd/seats/verbs.py` `add`, 1936-2088): a NEW seat's record. This is the
//!   invariant slice — the verb, its authority, and the record write — not the mint, adoption or MCP-inventory branches
//!   (those are named back as not built rather than faked). The write itself is the crate's one existing writer,
//!   [`crate::record::admit_new_seat`] (already refuses an existing record, refuses an off-canon name, and writes
//!   through `put_map`); this verb adds only the reachable door and gen3's authority check in front of it.
//!
//! - **`seat freeze` / `seat thaw`** (gen3 `fleetd/seats/seatwords.py` 140-217 over `freezeverb.py`): the cgroup v2 freezer
//!   and its record, through [`crate::freezer`], the one writer the wall front uses too.
//! - **`seat set`** (gen3 `verbs.py` `set_project` and its legs, 1530-1940): one bounded field of a record, read and put
//!   back whole through [`crate::record::put_map`] inside the seat's custody fence (`seatset.rs`).
//! - **`seat stop`** (gen3 `verbs.py` `stop`, 3220-3238): the seat's own pane closed and its process waited out through
//!   relaunch's stop-first ([`crate::relaunchstop::stop_first`]).
//! - **`handoff write`** (gen3 `sessions/verbs.py` 66-94 over `handoff.py`): the DONE/REMAINING/NEXT journal entry on the
//!   project's shelf and its experts-registry row (`handoff.rs`).
//! - **`seat check <seat> [--json]`** (gen3 `doctor.py:1096` `check_verb` -> `console_roster.py` `seat_check`/`row_green`):
//!   the console roster's one reader, reached through [`SeatCheckFn`] — fleetd-console depends on this crate, so the
//!   front binds the reader (`bind_seat_check`) once the console exists, the `seat rename` seams' own shape. Unbound,
//!   the verb refuses naming the missing reader.
//!
//! ## Withheld, and why (never faked)
//!
//! - **`seat status`** (lane/gen5-d2-seat-pane-1207 merged forward): gen3's basic status over the same one-read views as
//!   `seat list`; the per-seat request reading (gen3 cli_seat_live.rs `act_reading` over a sidecar's proxy.log) is not
//!   ported yet, so each row's `requests` is NOT MEASURED with that reason, never a zero.
//! - **`seat who`** ([`crate::who`]), **`seat boot-brief`** and every gen3 MOVED word (`seat show`, `seat pane`, `seat
//!   shout`, ...) with gen3's not-a-verb refusal: [`crate::seatwords`].
//! - **`seat archive`** (gen3 verbs.py `archive` over archive.py `mark_ordered`/`end_ordered`) is served under the archive
//!   book's own lock ([`crate::record::archive_lock`], the one the console's owner door and the gc seat-archive sweep take)
//!   with gen3's live rename check; gen3's delivery and roster locks (duty 9's `fleetd.chatread.domain`) are not taken,
//!   the same contract `seat rest` is served under.
//! - **`seat names`**: gen3 HEAD uses the `<project>-<family>` canon (`seats/names.py`); the Rust port in
//!   [`crate::record`] is still the older `<provider>-<account>-<model>` canon, so serving it would print drift.
//! - **the session / identity verbs**: they need the SQLite identity store (`session.open`, `identity.*`), gated at
//!   OPEN 16, or the external `cv` session catalog (`sessions`), neither of which this crate reads.
//! - **`carry`**: [`crate::carry`] is a design comment with no bodies ("BUILT LAST"); nothing here serves it.
//!
//! A words call the router does not hand here (anything under `fleet seat` other than these verbs) is answered by
//! the front as `not_implemented` naming duty 2, because no claimed verb begins it — that is the honest answer for a
//! verb this crate does not serve yet.

#[path = "../start/args.rs"]
pub mod start_args;
pub mod adopt;
/// The start env gen3's `_start_for` composed beside the identity words: unset names, role, family model, plugin folders,
/// LSP cap and workspace placement (gen3 harnesses.py, workspace.py, seatlsp.py, storage_roots.py).
#[path = "../start/env.rs"]
pub mod start_env;
/// `fleet seat model` and its compact-boundary consumer (gen3 fleetd/seats/model.py); a child of this module so it reads
/// the duty's roots, host and turn readers directly.
#[path = "../model.rs"]
pub mod model;
#[path = "../seatreads.rs"]
mod seatreads;
#[path = "../restorelaunch.rs"]
pub(crate) mod restorelaunch;
#[path = "../nodedoor.rs"]
mod nodedoor;
#[path = "../seatset.rs"]
mod seatset;
#[path = "../handoff.rs"]
mod handoff;

#[path = "../duty.rs"]
mod runtime_seam;

mod enrolment;
mod composers;
mod downup;
mod helpers;
mod silentdrop;
mod folding;
mod identity_admin;
mod lifecycle;
mod observations;
mod pane_typing;
mod presence;
mod rehome;
mod noderelaunch;
mod relaunch;
mod roster;
mod seattable;
mod settings;
mod start;
mod teams;
mod wall;
mod windows;

pub(crate) use fleetd_infra::argv::asks_help;
use crate::identity::store::scope;
use crate::identity::{self, FaceError, FacesRead};
use std::sync::Arc;
use crate::record::{self, Register};
use fleetd_infra::duty::{Call, CliAnswer, Duty, Refusal, Writes, WORDS_OP};
use fleetd_infra::time::UtcTimestamp;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use enrolment::seat_add;
#[cfg(test)]
use folding::switch_resume;
pub use folding::{HostOf, seat_fold_undo_on};
pub use composers::seat_composers_on;
pub use downup::{seat_down_on, seat_up_on};
use folding::{handoff_recover, seat_autocompact, seat_fold, seat_fold_undo};
pub use identity_admin::may_act_on_seat;
use identity_admin::{add_may_act, may_act, require_manage, seat_identity_status, seat_key, seat_promote};
pub use lifecycle::{rearm_gap_in, RestEndOutcome, RestEnded, ROWS_TO_DEFAULT, ROWS_TO_KEY};
use lifecycle::{
    BEACONLESS_GRACE_DEFAULT_S, end_seat_pane, live_panes_from_host, seat_archive, seat_close, seat_freeze, seat_rebind, seat_rest, seat_rerender, seat_state, seat_stop, seat_supervise, seat_thaw, skills_verb
};
#[cfg(test)]
use observations::fact_pane;
pub use observations::{BeaconFacts, BeaconFactsPass, PANE_LIST_MAX_AGE_KEY, apply_interrupted_tail};
use observations::{FactPass, SeatView, facts_of_with_proc, launch_tree_root, named_seat_facts, views};
pub use pane_typing::{
    AnswerKey, FENCE_DIR, FENCE_SPENT, FenceWindow, FenceWrite, Fenced, PaneBinding, PaneSight, HOLDS_TEXT, TYPE_BUDGET_S, caller_seat, controls, holds_text_fallback, seat_prompt_answer, seat_type_as, seat_type_on, type_as, type_line_for
};
pub use pane_typing::FENCE_PRESENT;
use pane_typing::{DutyHolds, WatchWake, pane_freeze_hold, seat_gate, seat_type, seat_type_line, type_line};
use presence::{agentmint_on_add, face, seat_agent_mint, seat_mood};
use rehome::{carry_session, seat_rehome, seat_rename};
use relaunch::{
    RELAUNCH_USAGE, RelaunchAnswer, answer_by_deadline, arm_prompt_answer, arm_typed_turn, between_turns, build_relaunch_start, first_turn_plan, queue_relaunch, relaunch_seat, seat_relaunch
};
use roster::{
    ROSTER_QUIET_DEFAULT_S, catalog, live_sets, seat_list, seat_names, seat_sessions, seat_status, seat_where, seats_list_op, shape_of
};
pub use settings::{converge_harness_keys, converge_hook_homes, converge_seat_config, pane_census};
pub(crate) use settings::{DutyHostSettings, expert_knobs, read_settings_map, shipped_defaults, start_settings_map};
pub(crate) use settings::hook_settings;
use settings::{
    FileSettings, fab_setting, fleet_setting, pane_host_setting, positive_int_val, read_setting, read_settings_cached, read_settings_file, seat_env_words, setting_words, setting_words_of, skills_hub_dir
};
pub use start::{
    FIRST_TURN_LINES, RESTART_FIRST_TURN_DEFAULT, SPAWN_FIRST_TURN_DEFAULT, VENDOR_CLI_DISMISS_KEY_DEFAULT, VENDOR_CLI_DISMISS_SETTLE_S_DEFAULT, start_writes
};
pub(crate) use start::{project_key_from_global, project_mcp};
use start::{
    DutyRecipeSettings, HomePrep, StartMode, StartReq, build_start, catalog_record, claude_harness, confirm_start, fab_home, into_its_pane, pane_quota_line, placed, prepare_home, published_session, registry_json, seat_recipe, seat_start_verb, standing_card, start_role
};
pub use teams::project_lead;
pub(crate) use teams::authored_teams;
use teams::team_read;
#[cfg(test)]
use wall::forget_gone_seats;
use windows::seat_window;

/// The `cli.run` verbs this duty answers: the exact ledger verb strings (words after `fleet`) whose rows name duty 2
/// (`ledger/rows.jsonl`, `gen5_duty: "02-seats-sessions"`). The words router gives a call to the plugged duty whose
/// claimed verb its words begin with, longest first.
///
/// `seat` itself is claimed because that is the row gen3 routes (`routes.json` holds `fleet seat` TABLE, which
/// dispatches `rename` and every other sub-verb); unserved sub-verbs defer via `Err(unserved(other))`.
///
/// `seats.list` (gen3 96e3edc7..d1267cbe) is the socket op beside the words path: it answers `seat list` and
/// `chat seats` from one resident read; [`OPS`] holds it with the identity writes, `team.read` and the claude shim's
/// keyless `seat.restore` (crate::duty::restorelaunch).
pub const LIST_OP: &str = "seats.list";

pub const VERBS: [&str; 33] = [
    "identity free-slots",
    "seat", "seat add", "seat catalog", "seat check", "seat face", "seat list", "seat where", "seat who", "seat state", "seat names",
    "seat recipe", "seat launch", "seat spawn", "seat resume", "seat rest",
    "seat rebind", "seat supervise", "seat window", "handoff", "handoff recover", "sessions",
    "seat relaunch", "seat model", "seat set", "seat stop", "handoff write",
    // The expert library (crate::experts): `fleet expert` and `fleet session experts`, each a row of duty 2's map
    // (ledger/duty2.jsonl; the generated ledger gave `session experts` to duty 14, gen3 served it in fleetd/sessions).
    "expert", "session experts",
    // `fleet session` (`session`, `session ls`, `session ask`, cut verbs; gen3 `cli_session.rs` / `sessions/verbs.py`).
    "session", "session ls",
    // `fleet team set` (gen 1 teams_cli._cmd_set, crate::team::serve): the one team writer's seat door, a row of duty 2's map.
    "team set",
    // `fleet skills` (gen3 fleetd/seatconfig.py `serve`, e6f74f3ef1): the bare census and `dupes` (crate::home::skills_census),
    // and `sync [--apply]` linking every Claude and vendor skills home to the hub (crate::home::sync_skills_homes), a row of
    // duty 2's map (ledger/duty2.jsonl).
    "skills",
];
/// The help words gen3 accepts (`fleetd/helpask.py` HELP): a word before any `--`. A bare `help` is a positional seat
/// name, not a help ask, exactly as gen3 treats it.
const HELP: [&str; 2] = ["--help", "-h"];

/// gen3 `fleetd/sessions/handoff.py` USAGE: what bare `fleet handoff` and an unknown subverb print, exit 2.
const HANDOFF_USAGE: &str = "usage: fleet handoff check [--hook-json] [--session S]\n       fleet handoff write [--project P] [--session S]   (stdin: DONE/REMAINING/NEXT prose)\n       fleet handoff recover <sid> [--seam N]   (default: the newest non-empty pre-compaction span; N is cv's 1-based seam)";
/// gen3 `verbs.py:1060`.
const CATALOG_USAGE: &str = "usage: fleet seat catalog [--json]";
const NAMES_USAGE: &str = "usage: fleet seat names [--check] [--json]";
pub type CensusFn = std::sync::Arc<dyn Fn(&Path) -> crate::census::Census + Send + Sync>;
/// One pane list: its rows, and each live pane's lasting key by handle.
pub(crate) type KeyedPanes = (Vec<crate::wake::rebind::PaneInfo>, BTreeMap<String, String>);
pub type PanesFn = std::sync::Arc<dyn Fn() -> Result<Vec<crate::wake::rebind::PaneInfo>, String> + Send + Sync>;
/// The estate's fresh-enrolment policy (`seats.default_grants` through the settings fold), read at each `identity.add`
/// with no capability list (gen3 `store.default_capabilities`, bound by `capabilitypolicy.bind`). The front binds it:
/// the settings catalog is duty 11's.
pub type DefaultGrantsFn = std::sync::Arc<dyn Fn() -> identity::DefaultsRead + Send + Sync>;
/// The capacity family words `fleet who` folds each live row's `provider` through: `(capacity.provider_families,
/// seats.native_family)`, read through the settings fold (shipped default, culture, host override) so an unconfigured box
/// still folds `claude` -> `anthropic` as gen3's `Home.setting` does. The front binds it (the settings catalog is duty
/// 11's); unbound reads the raw settings.json, where an absent key folds a family to its own word.
pub type CapacityFoldFn = std::sync::Arc<dyn Fn() -> (Vec<String>, Option<String>) + Send + Sync>;

/// The route ops duty 2 answers: [`LIST_OP`] (`seats.list`, the roster read op), the identity ops on the store
/// (`seatauth.py` `build` and `Gate.handlers` `identity.stats`) and `team.read`'s staging-gate refusals.
/// `session.open` stays `not_implemented` (crate::identity::STORE_GATED).
pub const OPS: [&str; 10] = [LIST_OP, "identity.add", "identity.grant", "identity.reconcile", "identity.revoke", "identity.stats", "team.read", restorelaunch::OP, scope::ISSUE, scope::RETIRE];

type BoundRecord = (String, Map<String, Value>);

/// One seat as [`SeatsDuty::seat_reads`] reads it: its record, verdict and facts, or why they did not read.
pub struct SeatReading {
    pub seat: String,
    pub read: Result<(Map<String, Value>, crate::state::Verdict, crate::state::Facts), String>,
}
pub type ProxyEnsureFn = std::sync::Arc<dyn Fn(&Map<String, Value>) -> Result<PathBuf, String> + Send + Sync>;
/// The `systemctl --user set-property --runtime` writer a pane seat's CPU quota goes through
/// (gen3 `boxweight.set_unit`); a test binds a recorder, production leaves it unbound for
/// [`crate::panequota::systemctl`].
pub type QuotaRunFn = std::sync::Arc<dyn Fn(&[String]) -> Result<(), String> + Send + Sync>;
/// The STANDING GRANTS card renderer (fleetd-store `grants::card`, gen3 standinggrants.py cf5730477f62): global dir,
/// the settings map the verb read, the seat. The front binds it (`with_grants_card`), as it binds the proxy config's
/// ensure: fleetd-seats stays light and never depends on fleetd-store (duty2_naming_canon case 14).
pub type GrantsCardFn = std::sync::Arc<dyn Fn(&Path, &BTreeMap<String, Value>, &str) -> String + Send + Sync>;
/// `seat learn`'s body over duty 14's owner-actuator store (gen3 `verbs.py` 432 `learn`), bound by the front (the store's
/// owner, fleetd-actuators, sits above this crate): `(caller's capabilities, words after learn) -> answer`.
pub type LearnFn = std::sync::Arc<dyn Fn(Option<&std::collections::BTreeSet<String>>, &[String]) -> CliAnswer + Send + Sync>;

/// `fleet seat silent-drop`'s chat alert poster: gen3 `silentdrop._post` over the chat store's `machine_row`; bound by the
/// front (fleetd-chat sits above this crate) and read here as `DropPoster` from `silentdrop::seat_silent_drop_on`.
pub use silentdrop::{seat_silent_drop_on, DropPoster};
/// `fleet seat helper done`'s chat ack seam (gen3 `helpers.py` `done` over `chatread/ack.ack_many`): `(row, seat,
/// session, note, evidence) -> Ok(()) | Err(why)`. Bound by the front (fleetd-chat sits above this crate); unbound,
/// `done` without `--open` still records the row as done but does not ack it (it names no delivery).
pub use helpers::{seat_helper_on, HelperAckFn};
/// `seat check`'s roster reader (gen3 `doctor.py` `check_reading` -> `console_roster.seat_check`): the console's own
/// `/roster` read narrowed to one seat, `{"state","seat","row","dots","green","bad"}`. The reader lives in
/// fleetd-console, which depends on this crate, so the FRONT binds it (`bind_seat_check`) after the console exists —
/// the same cross-duty seam shape as `seat rename`'s. Unbound, the verb refuses naming the missing reader.
pub type SeatCheckFn = std::sync::Arc<dyn Fn(&str) -> Value + Send + Sync>;
/// The late-bound cell a `seat check` reader arrives in: the front binds it after the console is built, and every
/// sibling shares the one binding.
type SeatCheckCell = std::sync::Arc<std::sync::OnceLock<SeatCheckFn>>;

/// `seat toggle`'s body over the fleet settings product (gen3 `verbs.py:416 toggle` over `alive_toggles.api`), bound by the
/// front (the settings writer, fleetd-store, sits above this crate): `(caller's capabilities, caller, words after toggle)`.
pub type ToggleFn = std::sync::Arc<dyn Fn(Option<&std::collections::BTreeSet<String>>, &str, &[String]) -> CliAnswer + Send + Sync>;

/// Duty 2 on the front's seam: serves gen3's seat files out of the global dir and the routed state root.
pub struct SeatsDuty {
    global_dir: PathBuf,
    state_root: PathBuf,
    /// The chat store's dir (`<state root>/<fleetd.chat_dir>`), so the seat register takes each write's custody fence
    /// (gen3 `register.put`'s fence, `register.py:442`). `None` composes no fence, as a chat-unbound home does.
    chat_dir: Option<PathBuf>,
    /// `seat rename`'s cross-duty seams (chat, pane, naming canon), bound by the FRONT after both duties exist.
    /// Unbound, `seat rename` refuses before any write when an enrolled identity needs the chat step, exactly as gen3
    /// refuses a verb process beside a store it cannot rename in (`rename.py:161-167`). A rename of a seat with no key
    /// file, no keyed roster row and no pane still runs: the record and lineage are this crate's own.
    seams: crate::rename::RenameSeams,
    proc_root: PathBuf,
    census_fn: Option<CensusFn>,
    panes_fn: Option<PanesFn>,
    proxy_aside: std::sync::Mutex<crate::home::ProxyFollowLatch>,
    proxy_ensure: Option<ProxyEnsureFn>,
    grants_card: Option<GrantsCardFn>,
    /// The user manager a claude-proxy seat's proxy is started through before its start (gen3 start_refusal's proxy leg,
    /// [`crate::proxy::ensure_for_start`]); bound by the front. Unbound, no proxy is probed or started (a test estate).
    proxy_units: Option<std::sync::Arc<dyn crate::proxy::Units + Send + Sync>>,
    /// The PATH a spawn looks its agent program up on, bound by the front to its own. Unbound, no program is looked up (a
    /// test estate, whose machine may hold none of them).
    program_path: Option<std::ffi::OsString>,
    /// The wall-turn pass's memory across ticks: each vendor seat's told wall and the turns stated walls owe (gen3
    /// `DevinAutoContinue.notified`/`owed`, held by its mount).
    walls: std::sync::Mutex<(crate::health::WallWatcher, crate::wallturn::Owing)>,
    /// Stat-keyed, register-pruned cache of settled `<records>/<seat>.json` documents for `wall_turns`, avoiding
    /// re-reading and re-parsing every seat record from disk on each 5s tick.
    seat_records: std::sync::Mutex<wall::SeatRecordCache>,
    /// Bounded `(pid, starttime, comm) -> Option<FLEET_CHAT_NAME>` cache for [`crate::census::named_processes_cached`],
    /// avoiding re-reading `/proc/<pid>/environ` (~5.8 MB) for every owned process on each `programs()` pass.
    named_env: std::sync::Mutex<crate::census::NamedEnvCache>,
    /// Short-TTL bounded cache of read-only `/proc` process census walks shared across standing passes.
    census_cache: Arc<std::sync::Mutex<crate::census_cache::CensusCache>>,
    /// Each pane's tail as last read, and the host's pane list that says which panes wrote since (crate::panetail): the
    /// seat-health Tick and the wall turns share it, so a pane that did not write costs no host call.
    pane_tails: std::sync::Mutex<crate::panetail::PaneTails>,
    default_grants: Option<DefaultGrantsFn>,
    // Only the front binds the public half of its own administrator identity.
    scope_admin: Option<Arc<dyn Fn() -> Option<String> + Send + Sync>>,
    /// The pane host a verb acts through when a test binds its double (`relaunch_tests` below); unbound, a verb builds the
    /// host its record or `seats.pane_host` names ([`resolve_host`]).
    host_fn: Option<HostFn>,
    /// The fleet settings fold (duty 11: shipped catalog, culture, host override) the seat facts read by key, bound by the
    /// front. Unbound, a fact reads `<global>/settings.json` alone and a key it does not carry is unread (`Unknown`, named).
    fact_settings: Option<std::sync::Arc<dyn crate::host::Settings + Send + Sync>>,
    /// What runs a fold job (crate::foldjob::Runner). Unbound, the front's own: `fleetd fold-child` under its memory bound.
    fold_runner: Option<crate::foldjob::Runner>,
    /// `fleet who`'s capacity family fold (`capacity.provider_families`, `seats.native_family`), bound by the front so an
    /// unconfigured box folds through the shipped catalog as gen3's `Home.setting` does. Unbound reads raw settings.json.
    capacity_fold: Option<CapacityFoldFn>,
    live_subagents: Option<crate::atrest::LiveSubagents>,
    /// The alive and settle censuses `running_background` asks (crate::foldswitch::Censuses), bound by the front from duty
    /// 10's census. Unbound, a folded seat's relaunch and fold switch read its running work UNKNOWN.
    background_census: Option<crate::foldswitch::Censuses>,
    /// `fleet seat learn` (duty 14's owner-actuator store), bound by the front; unbound, the word refuses.
    learn: Option<LearnFn>,
    /// `fleet seat toggle` (the fleet settings product), bound by the front; unbound, the word refuses.
    toggle: Option<ToggleFn>,
    /// `fleet seat silent-drop`'s chat alert poster, bound by the front; unbound, a post fails and stays owed.
    drop_poster: Option<DropPoster>,
    /// `fleet seat helper done`'s chat ack seam, bound by the front; unbound, `done` records without acking.
    helper_ack: Option<HelperAckFn>,
    /// A test's `systemctl` recorder for the pane CPU quota (production runs [`crate::panequota::systemctl`]).
    panequota_run: Option<QuotaRunFn>,
    /// `fleet seat check`'s console roster reader, bound by the front once the console exists; unbound, the word refuses.
    seat_check: SeatCheckCell,
    review_view: std::sync::OnceLock<roster::ReviewView>,
    /// The one per-pane queue of bounded first-turn and nag watches (crate::panewake_watches): the seat waker's boot pass
    /// and a start's typed first turn share it, so at most one observer types into a seat's pane at a time.
    watches: Arc<crate::panewake_watches::WatchQueue>,
    /// The seats whose relaunch is underway, each with who asked and when ([`SeatsDuty::hold_relaunch`]); shared with every
    /// sibling, so a relaunch running on past its request still holds its seat.
    relaunching: Arc<std::sync::Mutex<BTreeMap<String, String>>>,
    /// A mass crash seat-health raised and the seat waker has not yet taken (crate::healthtick::CrashWatch ->
    /// crate::waketick): each rise's onset and seats. Shared with every sibling. A slot, not an event input, so the waker
    /// adds no reader at rest (fleetd-front bones_blackbox's at-rest budget) and hears it at its next look.
    mass_crash: MassCrashes,
    /// One keyed machine row into a seat's own inbox (the chat door the wall door pages through), bound by the front.
    /// Unbound, a verb that owes a seat a row says the seat was not told.
    seat_tell: Option<fleetd_bones::bnw::Tell>,
    /// One keyed machine row into a ROOM (task/13889: a lead's failed boot start is said in its project's room, not
    /// one seat's inbox). Bound by the front from the same bones sender; unbound, no room notice is made.
    pub(crate) room_post: Option<crate::duty::RoomNotice>,
    /// Host-side T3 waiters, one per seat. `fleet seat supervise --apply` arms them (12-07 herdr lane): T3 ends
    /// the in-pane waiter with the agent, so the waiter lives on this duty.
    t3_waiters: std::sync::Mutex<BTreeMap<String, crate::host::t3_waiter::HostWaiterHandle>>,
}

/// A keyed machine row into a room the fleet chat door carries: (room, text, key).
pub type RoomNotice = Arc<dyn Fn(&str, &str, &str) -> Result<(), String> + Send + Sync>;
/// Each mass crash seat-health raised and the seat waker has not taken: its onset and seats.
type MassCrashes = Arc<std::sync::Mutex<Vec<(f64, Vec<String>)>>>;

/// Builds the pane host a seat's record names (its `pane_host`, or `None` for the detected one).
type HostFn = std::sync::Arc<dyn Fn(Option<&str>) -> Result<Box<dyn crate::host::PaneHost>, String> + Send + Sync>;

impl SeatsDuty {
    /// A duty over `global` (gen3 `Home.global_dir`), the routed `state_root` (gen3 `Home.records` is
    /// `<state_root>/seats`), and the chat store at `chat_dir` (`None` when this front serves no chat store).
    pub fn new(global_dir: &Path, state_root: &Path, chat_dir: Option<PathBuf>) -> SeatsDuty {
        SeatsDuty {
            global_dir: global_dir.to_path_buf(),
            state_root: state_root.to_path_buf(),
            chat_dir,
            seams: crate::rename::RenameSeams::default(),
            proc_root: PathBuf::from("/proc"),
            census_fn: None,
            panes_fn: None,
            proxy_aside: std::sync::Mutex::new(crate::home::ProxyFollowLatch::default()),
            proxy_ensure: None,
            grants_card: None,
            proxy_units: None,
            program_path: None,
            walls: std::sync::Mutex::default(),
            seat_records: std::sync::Mutex::default(),
            named_env: std::sync::Mutex::default(),
            census_cache: Arc::default(),
            pane_tails: std::sync::Mutex::default(),
            default_grants: None,
            scope_admin: None,
            host_fn: None,
            fact_settings: None,
            fold_runner: None,
            capacity_fold: None,
            live_subagents: None,
            learn: None,
            toggle: None,
            drop_poster: None,
            helper_ack: None,
            panequota_run: None,
            background_census: None,
            watches: crate::panewake_watches::WatchQueue::new(),
            relaunching: Arc::default(),
            mass_crash: Arc::default(),
            seat_check: Arc::new(std::sync::OnceLock::new()),
            review_view: std::sync::OnceLock::default(),
            seat_tell: None,
            room_post: None,
            t3_waiters: std::sync::Mutex::default(),
        }
    }
    /// Bind what runs a fold job (a test's in-process runner); unbound, [`crate::foldjob::child_runner`].
    pub fn with_fold_runner(mut self, runner: crate::foldjob::Runner) -> Self { self.fold_runner = Some(runner); self }
    /// Bind the planner's live-subagent census for the Rest door.
    pub fn with_live_subagents(mut self, live: crate::atrest::LiveSubagents) -> Self { self.live_subagents = Some(live); self }
    /// Bind the alive and settle censuses `running_background` asks (the front binds duty 10's).
    pub fn with_background_census(mut self, censuses: crate::foldswitch::Censuses) -> Self { self.background_census = Some(censuses); self }
    /// The bound alive and settle censuses, None when unbound.
    pub fn background_census(&self) -> Option<&crate::foldswitch::Censuses> { self.background_census.as_ref() }
    /// The same estate and bindings for a job that outlives its request (the fold switch's move runs in its fold job,
    /// gen3 seats/recut.py `_cut` inside `folds.start`): every seam is shared, and the per-tick memories (walls, pane
    /// tails, the proxy latch) start empty, as no tick runs through it.
    fn sibling(&self) -> SeatsDuty {
        SeatsDuty {
            global_dir: self.global_dir.clone(),
            state_root: self.state_root.clone(),
            chat_dir: self.chat_dir.clone(),
            seams: self.seams.clone(),
            proc_root: self.proc_root.clone(),
            census_fn: self.census_fn.clone(),
            panes_fn: self.panes_fn.clone(),
            proxy_aside: std::sync::Mutex::default(),
            proxy_ensure: self.proxy_ensure.clone(),
            proxy_units: self.proxy_units.clone(),
            program_path: self.program_path.clone(),
            walls: std::sync::Mutex::default(),
            seat_records: std::sync::Mutex::default(),
            named_env: std::sync::Mutex::default(),
            census_cache: Arc::clone(&self.census_cache),
            pane_tails: std::sync::Mutex::default(),
            default_grants: self.default_grants.clone(),
            scope_admin: self.scope_admin.clone(),
            host_fn: self.host_fn.clone(),
            fact_settings: self.fact_settings.clone(),
            fold_runner: self.fold_runner.clone(),
            capacity_fold: self.capacity_fold.clone(),
            live_subagents: self.live_subagents.clone(),
            grants_card: self.grants_card.clone(),
            learn: self.learn.clone(),
            toggle: self.toggle.clone(),
            drop_poster: self.drop_poster.clone(),
            helper_ack: self.helper_ack.clone(),
            background_census: self.background_census.clone(),
            watches: Arc::clone(&self.watches),
            seat_check: Arc::clone(&self.seat_check),
            review_view: self.review_view.clone(),
            relaunching: Arc::clone(&self.relaunching),
            mass_crash: Arc::clone(&self.mass_crash),
            seat_tell: self.seat_tell.clone(),
            room_post: self.room_post.clone(),
            panequota_run: self.panequota_run.clone(),
            t3_waiters: std::sync::Mutex::default(),
        }
    }
    /// The duty's one pane watch queue (the seat waker's boot pass shares it).
    pub(crate) fn watches(&self) -> Arc<crate::panewake_watches::WatchQueue> { Arc::clone(&self.watches) }
    /// Seat-health's mass crash, handed to the seat waker ([`Self::take_mass_crashes`]).
    pub(crate) fn raise_mass_crash(&self, since: f64, seats: Vec<String>) {
        self.mass_crash.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push((since, seats));
    }
    /// Every mass crash raised since the last take, oldest first.
    pub(crate) fn take_mass_crashes(&self) -> Vec<(f64, Vec<String>)> {
        std::mem::take(&mut *self.mass_crash.lock().unwrap_or_else(std::sync::PoisonError::into_inner))
    }
    /// Bind the settings fold the seat facts read (the front binds duty 11's; see [`SeatsDuty::fact_settings`]).
    pub fn with_fact_settings(mut self, settings: std::sync::Arc<dyn crate::host::Settings + Send + Sync>) -> Self { self.fact_settings = Some(settings); self }

    /// One setting through the bound fold ([`Self::with_fact_settings`], duty 11's), None when unbound or unresolved: the
    /// reader `fleet seat boot-brief` uses (gen3 `home.setting`).
    pub fn fold_setting(&self, key: &str) -> Option<Value> {
        self.fact_settings.as_ref().and_then(|s| s.get(key).ok())
    }

    /// The same duty with the estate's fresh-enrolment policy bound. Unbound, an `identity.add` with no capability list
    /// refuses `INVALID_CONFIGURATION`, never enrols with a guessed default.
    pub fn with_default_grants(mut self, policy: DefaultGrantsFn) -> Self {
        self.default_grants = Some(policy);
        self
    }

    /// Bind the front's administrator public-key reader. An unbound duty refuses scope writes.
    pub fn with_scope_admin(mut self, read: Arc<dyn Fn() -> Option<String> + Send + Sync>) -> Self {
        self.scope_admin = Some(read);
        self
    }

    /// The same duty with `fleet who`'s capacity family fold bound (the settings catalog is duty 11's). Unbound, a family
    /// the box's raw settings.json does not map reads as its own word.
    pub fn with_capacity_fold(mut self, fold: CapacityFoldFn) -> Self {
        self.capacity_fold = Some(fold);
        self
    }

    pub fn with_rename_seams(mut self, seams: crate::rename::RenameSeams) -> Self { self.seams = seams; self }
    pub fn with_proxy_ensure(mut self, ensure: ProxyEnsureFn) -> Self { self.proxy_ensure = Some(ensure); self }
    /// A test's `systemctl` recorder for the pane CPU quota (production runs [`crate::panequota::systemctl`]).
    pub fn with_panequota_run(mut self, run: QuotaRunFn) -> Self { self.panequota_run = Some(run); self }

    /// The proxy renderer a tick wires (the same seam `fleet seat supervise --rerender` uses).
    pub(crate) fn proxy_ensure_ref(&self) -> Option<crate::home::ProxyRenderer<'_>> { self.proxy_ensure.as_deref() }

    /// The follow latch, for the tick's own pass over proxied seats (`proxy.rerender_follow`). A poisoned lock is an
    /// error rather than a silent fresh latch: a latch that lost its set-asides would re-say every skip.
    pub(crate) fn proxy_follow_latch(&self) -> Result<std::sync::MutexGuard<'_, crate::home::ProxyFollowLatch>, ()> {
        self.proxy_aside.lock().map_err(|_| ())
    }
    pub fn with_grants_card(mut self, card: GrantsCardFn) -> Self { self.grants_card = Some(card); self }
    /// Bind the keyed row into a seat's own inbox ([`SeatsDuty::seat_tell`]).
    pub fn with_seat_tell(mut self, tell: fleetd_bones::bnw::Tell) -> Self { self.seat_tell = Some(tell); self }
    /// Bind the keyed row into a room ([`SeatsDuty::room_post`]).
    pub fn with_room_post(mut self, post: RoomNotice) -> Self { self.room_post = Some(post); self }
    /// `seat learn` bound to duty 14's owner-actuator store (the front's composition); unbound, it refuses.
    pub fn with_learn(mut self, learn: LearnFn) -> Self { self.learn = Some(learn); self }
    /// `seat toggle` bound to the fleet settings product (the front's composition); unbound, it refuses.
    pub fn with_toggle(mut self, toggle: ToggleFn) -> Self { self.toggle = Some(toggle); self }
    /// `seat silent-drop` bound to the chat store's keyed machine row (the front's composition); unbound, a post fails
    /// and stays owed (never latches).
    pub fn with_drop_poster(mut self, poster: DropPoster) -> Self { self.drop_poster = Some(poster); self }
    /// `seat helper done` bound to the chat ack op (the front's composition); unbound, `done` records without acking.
    pub fn with_helper_ack(mut self, ack: HelperAckFn) -> Self { self.helper_ack = Some(ack); self }
    /// Bind `seat check`'s console roster reader on a duty already composed (the front, once its console exists; a
    /// test binds its canned doc the same way). First binding wins; a second is ignored, as the reader is one per front.
    pub fn bind_seat_check(&self, check: SeatCheckFn) { let _ = self.seat_check.set(check); }
    /// The bound `seat check` reader, None while the console side is unbound.
    pub(crate) fn seat_check_reader(&self) -> Option<&SeatCheckFn> { self.seat_check.get() }
    /// Bind the user manager a proxy seat's proxy is started through ([`crate::proxy::SystemUnits`] in production).
    pub fn with_proxy_units(mut self, units: std::sync::Arc<dyn crate::proxy::Units + Send + Sync>) -> Self { self.proxy_units = Some(units); self }
    /// Bind the PATH a spawn looks its agent program up on (`None`, the environment names none: what execvp searches then).
    pub fn with_program_path(mut self, path: Option<std::ffi::OsString>) -> Self {
        self.program_path = Some(path.unwrap_or_else(|| "/bin:/usr/bin".into()));
        self
    }

    /// All process comms named by registered seats (gen3 `procs.vendor_comms(register)`).
    pub fn vendor_comms(&self) -> std::collections::BTreeSet<String> {
        let register = self.register();
        let Ok(names) = register.names() else { return std::collections::BTreeSet::new(); };
        let mut out = std::collections::BTreeSet::new();
        for name in names {
            if let Ok(Some(rec)) = self.cached_seat_record(&register, &name) {
                out.extend(crate::census::vendor_names(&rec));
            }
        }
        out
    }
    /// The mode `seats.orca_prune_missing_projects` names for the host-project sweep, with why when it did not read.
    pub fn host_projects_mode(&self) -> (crate::hostprojects::Mode, Option<String>) {
        use crate::host::Settings as _;
        let settings = settings::DutyHostSettings { global: &self.global_dir, state_root: &self.state_root };
        crate::hostprojects::mode_of(settings.text(crate::hostprojects::MODE_KEY).map_err(|e| e.to_string()))
    }

    /// The pane host's projects whose folder is gone (`crate::hostprojects::sweep`), over the host `seats.pane_host`
    /// names; each removed through the host's own remove call when `remove`.
    pub fn host_projects(&self, remove: bool) -> crate::hostprojects::Swept {
        let settings = settings::DutyHostSettings { global: &self.global_dir, state_root: &self.state_root };
        match crate::host::detect(&settings) {
            Ok(Some((_, host))) => crate::hostprojects::sweep(host.as_ref(), remove, &crate::hostprojects::folder_gone),
            Ok(None) => crate::hostprojects::Swept::nothing("orca-projects: no pane host is present here"),
            Err(err) => crate::hostprojects::host_unread(&err),
        }
    }

    /// One process census walk over this duty's /proc and state root (a test's injected census under `with_runtime`).
    pub fn walk_census(&self) -> crate::census::Census {
        self.census_fn.as_ref().map_or_else(|| crate::census::walk(&crate::census::RealProc { root: self.proc_root.clone() }, &self.walk_options()), |f| f(&self.state_root))
    }
    /// Short-TTL (10 s) cached process census walk for periodic read-only callers; always bypassed when a
    /// custom `census_fn` is bound.
    pub fn walk_census_cached(&self) -> crate::census::Census {
        if let Some(f) = &self.census_fn {
            return f(&self.state_root);
        }
        let opts = self.walk_options();
        self.walk_census_cached_with_options(&opts)
    }
    /// Short-TTL (10 s) cached process census walk reusing caller-computed `WalkOptions`.
    /// Uses the process-global `/proc` cache when `proc_root == /proc` so separate `SeatsDuty` / console
    /// readers on the same estate share one walk per 10 s, and uses the duty's own bounded cache otherwise.
    pub fn walk_census_cached_with_options(&self, opts: &crate::census::WalkOptions) -> crate::census::Census {
        if let Some(f) = &self.census_fn {
            return f(&self.state_root);
        }
        if self.proc_root == Path::new("/proc") {
            return crate::census_cache::walk_cached_proc(opts);
        }
        crate::census_cache::walk_with_cache(
            &self.census_cache,
            &self.proc_root,
            opts,
            crate::census_cache::CENSUS_CACHE_TTL,
            || crate::census::walk(&crate::census::RealProc { root: self.proc_root.clone() }, opts),
        )
    }
    /// Short-TTL (10 s) cached process census walk reusing already-read seat records for `vendor_comms`.
    pub fn walk_census_cached_with_records(&self, records: &BTreeMap<String, serde_json::Map<String, Value>>) -> crate::census::Census {
        if let Some(f) = &self.census_fn {
            return f(&self.state_root);
        }
        let opts = self.walk_options_from_records(records.values());
        self.walk_census_cached_with_options(&opts)
    }
    /// Drop cached process census snapshots for this duty's roots after a seat start/stop/relaunch/rebind/etc.
    pub fn invalidate_census_cache(&self) {
        if let Ok(mut cache) = self.census_cache.lock() {
            cache.clear();
        }
        crate::census_cache::invalidate_shared_proc_census(&self.state_root);
        crate::census_cache::invalidate_shared_proc_census(&self.global_dir);
    }
    pub(super) fn walk_options_from_records<'a>(&self, records: impl Iterator<Item = &'a serde_json::Map<String, Value>>) -> crate::census::WalkOptions {
        let vendored = records
            .flat_map(crate::census::vendor_names)
            .collect();
        crate::census::WalkOptions {
            vendored,
            state_dir: Some(self.state_root.clone()),
            global_dir: Some(self.global_dir.clone()),
            ..Default::default()
        }
    }
    /// The walk's bindings (gen3 `procs.vendor_comms(register)`): the comm every registered vendor-cli seat runs, so an
    /// agy, devin or other vendor process is a harness row named by its own environ. Without them a vendor process is
    /// "other" and never a row, and every vendor seat read Gone while it ran (12-07: `seat where fleet-rebuild-neon`
    /// said "not running; state Gone" while its agy, FLEET_CHAT_NAME=fleet-rebuild-neon, posted rows).
    pub fn walk_options(&self) -> crate::census::WalkOptions {
        crate::census::WalkOptions { vendored: self.vendor_comms(), state_dir: Some(self.state_root.clone()), global_dir: Some(self.global_dir.clone()), ..Default::default() }
    }

    /// `fleet who [--json [--census-metadata]]` (gen3 `verbs.py:1173` `census_rows`): the held local census, one walk
    /// over this duty's process table plus the register's seat names, printed as a fixed-width table or its JSON. Duty 1
    /// owns the verb (its ledger rows name `01-front-router`), so its `FrontDuty` calls this and returns the answer; the
    /// census, the register and the settings this reads live here, beside the code that maintains them.
    pub fn who(&self, rest: &[String]) -> CliAnswer {
        crate::who::serve(self, rest)
    }

    /// `fleet fleet [--json]` (gen3 `verbs.py` `composition`): each live top-level agent as seat, session, home and pane, over
    /// one census walk and the pane host. Duty 1 owns the verb, as `fleet who`, and returns this.
    pub fn fleet(&self, rest: &[String]) -> CliAnswer {
        crate::fleet::serve(self, rest)
    }

    /// The capacity family fold for `fleet who`: the front-bound fold when one is bound (shipped default, culture, host
    /// override), else the raw `settings.json` words. `(provider_families, native_family)`.
    pub(crate) fn capacity_fold(&self) -> (Vec<String>, Option<String>) {
        if let Some(fold) = &self.capacity_fold {
            return fold();
        }
        let settings = read_settings_map(&self.global_dir).unwrap_or_default();
        let families = settings
            .get("capacity.provider_families")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect())
            .unwrap_or_default();
        let native = settings.get("seats.native_family").and_then(Value::as_str).map(str::to_owned);
        (families, native)
    }
    pub(crate) fn read_panes(&self) -> Result<Vec<crate::wake::rebind::PaneInfo>, String> {
        self.read_keyed_panes().map(|(panes, _)| panes)
    }
    /// [`Self::read_panes`] with each live pane's lasting key (a bound panes seam names none).
    pub(crate) fn read_keyed_panes(&self) -> Result<KeyedPanes, String> {
        self.panes_fn.as_ref().map_or_else(|| live_panes_from_host(&self.global_dir, &self.state_root), |f| f().map(|panes| (panes, BTreeMap::new())))
    }
    /// `<fleet global>` this duty reads (the proxy-usage ledger, the archive tree, the hook records live under it).
    pub(crate) fn global(&self) -> &Path { &self.global_dir }
    pub(crate) fn state_root(&self) -> &Path { &self.state_root }

    /// The /proc root the seat sensors read (a test's fake one under `with_runtime`).
    pub(crate) fn proc_root(&self) -> &Path { &self.proc_root }
    pub(crate) fn register(&self) -> Register {
        let mut r = register_at(&self.global_dir, &self.state_root);
        if self.chat_dir.is_some() { r = r.with_chat(self.chat_dir.clone()); }
        r
    }

    /// Every registered seat's record, by name, as the register reads it (duty 8's idle-seat reading: project and role).
    /// Uses the duty's stat-validated per-file seat record cache (2 s racy-write settle guard, bounded to 1024 entries)
    /// and prunes deleted seats so unchanged register files cost zero file reads.
    pub fn records(&self) -> Result<BTreeMap<String, serde_json::Map<String, Value>>, String> {
        let register = self.register();
        let names = register.names().map_err(|e| format!("the register did not read: {e}"))?;
        if let Ok(mut cache) = self.seat_records.lock() {
            cache.retain_names(&register, &names);
        }
        Ok(names
            .into_iter()
            .filter_map(|seat| self.cached_seat_record(&register, &seat).ok().flatten().map(|m| (seat, (*m).clone())))
            .collect())
    }

    pub fn claude_sessions(&self) -> BTreeMap<String, (std::collections::BTreeSet<String>, Option<String>)> {
        let register = self.register();
        let mut out: BTreeMap<String, (std::collections::BTreeSet<String>, Option<String>)> = BTreeMap::new();
        for seat in register.names().unwrap_or_default() {
            let Ok(Some(record)) = self.cached_seat_record(&register, &seat) else { continue };
            let text = |k: &str| record.get(k).and_then(Value::as_str).filter(|t| !t.is_empty()).map(str::to_owned);
            let entry = out.entry(seat).or_default();
            entry.0.extend(text("session"));
            entry.1 = text("config_home");
        }
        for (seat, rows) in self.live_rows() {
            out.entry(seat).or_default().0.extend(rows.iter().filter_map(|r| r.get("session").and_then(Value::as_str)).filter(|s| !s.is_empty()).map(str::to_owned));
        }
        out
    }

    pub fn live_rows(&self) -> BTreeMap<String, Vec<Value>> {
        Self::rows_of(&self.walk_census_cached(), None)
    }

    /// [`Self::live_rows`], or None when this pass's proc listing or a harness's environ did not read: a reader that takes
    /// a seat's absence to mean nothing runs there (the usage reader's unused accounts) must not read an unread census as
    /// an empty one. Each row also carries its token `provider` (`fleet who`'s fold, [`crate::who::provider`]): a Claude
    /// process a proxy seat runs spends its own provider's tokens, so its login-less home names no Claude account to miss.
    pub fn live_rows_read(&self) -> Option<BTreeMap<String, Vec<Value>>> {
        let records = self.records().unwrap_or_default();
        let census = self.walk_census_cached_with_records(&records);
        let read = matches!(census.seats(), crate::census::Seats::Known(_))
            && census.sources.get(&crate::census::Source::Environ).is_none_or(crate::census::SourceState::answered);
        read.then(|| {
            let (provider_families, native_family) = self.capacity_fold();
            let identity = crate::who::Identity {
                records,
                provider_families,
                native_family: native_family.or_else(|| Some("claude".to_owned())),
                proc_root: Some(self.proc_root.clone()),
            };
            Self::rows_of(&census, Some(&identity))
        })
    }

    /// The releases one live seat runs fleet code from now (crate::record::seat_release_surfaces), read for `fleet q stack`
    /// layer 4: its hook pin or the estate's live client, its seat PATH `fleet`, and every release path its harness
    /// processes' (`pids`) launch env and args and its hook config file (`<config_home>/settings.json` for a Claude-shaped
    /// home, `config.json` for devin's) name outright. `record` is its launch record: its `release_commit` answers only for
    /// a pin that no longer resolves. A blob that does not read names nothing (the census read the same environs).
    pub fn seat_release_surfaces(
        &self,
        seat: &str,
        record: Option<&serde_json::Map<String, Value>>,
        pids: &[i64],
    ) -> Result<Vec<crate::record::ReleaseSurface>, String> {
        const CONFIG_MAX: u64 = 1 << 20;
        let (estate_root, artifact_root) = settings::release_roots(&self.global_dir)
            .ok_or_else(|| format!("{} does not name the release estate", crate::seathooks::ESTATE_ROOT_KEY))?;
        let read_small = |p: &Path| fleetd_infra::fs::read_head(p, CONFIG_MAX).ok();
        let mut blobs: Vec<(&str, Vec<u8>)> = Vec::new();
        for pid in pids {
            let dir = self.proc_root.join(pid.to_string());
            blobs.extend(read_small(&dir.join("environ")).map(|b| ("launch env", b)));
            blobs.extend(read_small(&dir.join("cmdline")).map(|b| ("launch args", b)));
        }
        if let Some(home) = record.and_then(|r| r.get("config_home")).and_then(Value::as_str).filter(|h| !h.trim().is_empty()) {
            for (name, label) in [("settings.json", "hook config settings.json"), ("config.json", "hook config config.json")] {
                blobs.extend(read_small(&Path::new(home.trim()).join(name)).map(|b| (label, b)));
            }
        }
        let texts: Vec<(&str, &[u8])> = blobs.iter().map(|(l, b)| (*l, b.as_slice())).collect();
        let recorded = record.and_then(crate::record::release_commit_from_map);
        crate::record::seat_release_surfaces(&estate_root, artifact_root.as_deref(), seat, &texts, recorded)
    }

    /// The census rows by seat; with `identity`, each row's token `provider` besides (the records read once per call).
    fn rows_of(census: &crate::census::Census, identity: Option<&crate::who::Identity>) -> BTreeMap<String, Vec<Value>> {
        census.by_seat.iter().map(|(seat, pids)| {
            let rows = census.rows.iter().filter(|r| pids.contains(&r.pid) && !r.child).map(|r| {
                let mut row = json!({"pid": r.pid, "starttime": r.starttime.to_string(), "session": r.session, "home": r.home, "cli": r.cli, "child": r.child});
                if let Some(identity) = identity {
                    row["provider"] = json!(crate::who::provider(r, identity));
                }
                row
            }).collect();
            (seat.clone(), rows)
        }).collect()
    }

    pub fn run_boot_pass(&self, boot: &str, by: &str, cfg: &crate::wake::boot::PassConfig, members: &[String], hooks: &mut impl crate::wake::boot::PassHooks) -> Vec<crate::wake::boot::PassRow> {
        crate::wake::boot::run_pass(&self.global_dir, boot, by, cfg, members, hooks)
    }
    pub fn rebind_seat(&self, seat: &str, census: &crate::census::Census, panes: &[crate::wake::rebind::PaneInfo], proc_root: &Path, apply: bool, before_write: impl FnOnce()) -> crate::wake::rebind::RebindOutcome {
        let out = crate::wake::rebind::rebind_seat(&self.register(), seat, census, panes, proc_root, apply, before_write);
        if apply && matches!(out, crate::wake::rebind::RebindOutcome::Rebound(_) | crate::wake::rebind::RebindOutcome::Adopted(_)) {
            self.invalidate_census_cache();
        }
        out
    }
    pub fn holder_liveness_board(&self, claims: &[(String, String, Option<String>)]) -> Result<Vec<(String, &'static str, String)>, String> {
        if let Some(Value::Bool(false)) = read_setting(&self.global_dir, "seats.native_live_state") { return Err("seats.native_live_state is off".to_owned()); }
        let (census, register) = (self.walk_census_cached(), self.register());
        let pass = std::cell::RefCell::new(FactPass::new(&self.global_dir, &self.state_root));
        crate::census::holder_liveness_board(&census, claims, |holder| match self.resolve_record(&register, holder) {
            Ok(None) => Ok(None),
            Ok(Some((bound, rec))) => Ok(Some(facts_of_with_proc(holder, &bound, &rec, &census, self.sources(), &mut pass.borrow_mut()))),
            Err(err) => Err(format!("the register did not read: {err}")),
        })
    }
    /// The fleet's global dir (gen3 `Home.global_dir`), where the kernel bodies (`crate::bodies`) keep their records.
    pub fn fleet_global(&self) -> &Path {
        &self.global_dir
    }

    /// The seat register, for the kernel bodies.
    pub(crate) fn seat_register(&self) -> Register {
        self.register()
    }

    /// A fresh census, through the bound runtime when the front bound one.
    pub(crate) fn census_now(&self) -> crate::census::Census {
        self.walk_census()
    }

    /// The process table this duty reads (`/proc`, or a test's tree).
    pub(crate) fn proc_dir(&self) -> &Path {
        &self.proc_root
    }

    /// One `fleet seat <word> …` call: the word's row of the one table ([`seattable`]) runs it. A word with no row is
    /// answered as gen3 answers it (moved, or not a seat verb), else deferred by name.
    fn seat(&self, call: &Call<'_>, words: &[String], which: &str) -> Result<Value, Refusal> {
        let rest = &words[2..];
        let answer = match seattable::find(which).map(|verb| &verb.run) {
            Some(seattable::Run::Answer(run)) => run(self, call, rest)?,
            Some(seattable::Run::Start(mode)) => return Ok(seat_start_verb(self, call, words, rest, *mode)),
            Some(seattable::Run::Elsewhere) => return Err(unserved(which)),
            None => crate::seatwords::moved(which)
                .or_else(|| crate::seatwords::not_a_verb(which, &seattable::usage()))
                .ok_or_else(|| unserved(which))?,
        };
        Ok(as_help(words, answer).to_value())
    }

    /// Write `now` as `seat`'s record when, under its custody fence, it still reads `was` (compare-and-swap; the
    /// register's own view fields and stamps, `seat`, `source`, `error` and `updated`, do not count). A record that
    /// changed or is gone writes nothing and says so.
    pub fn put_record_if(&self, seat: &str, was: &Map<String, Value>, now: &Map<String, Value>) -> Result<(), String> {
        fn bare(m: &Map<String, Value>) -> Vec<(&String, &Value)> {
            m.iter().filter(|(k, _)| !["seat", "source", "error", "updated"].contains(&k.as_str())).collect()
        }
        let mut swapped = false;
        self.register().update_map(seat, |current| {
            swapped = bare(current) == bare(was);
            if swapped { current.clone_from(now); }
            swapped
        }).map_err(|e| format!("the register did not write: {e}"))?;
        if swapped { Ok(()) } else { Err("its record changed since it was read, or is gone; nothing was written".to_owned()) }
    }

    /// Duty 2's pane-host Claude account select door (`7e45993e`): always sends `movesRunningSessions: true`.
    pub fn host_select_claude(&self, account_id: &str, remote_env: Option<&str>, on_exposure: Option<&mut dyn FnMut(&str)>) -> Result<Value, crate::host::HostError> {
        use crate::host::Settings;
        let hs = DutyHostSettings { global: &self.global_dir, state_root: &self.state_root };
        let orca = crate::host::orca::Orca::new(&hs)?;
        orca.select_claude_account(account_id, &hs.text("seats.orca_switch_guard").unwrap_or_else(|_| "warn".into()), remote_env, on_exposure)
    }

    /// Duty 2's pane-host Claude account list (gen3 autoswitch.py `host_accounts` over orca.py `accounts`).
    pub fn host_claude_accounts(&self) -> Result<Vec<crate::host::ratelimits::ClaudeAccount>, crate::host::HostError> {
        crate::host::orca::Orca::new(&DutyHostSettings { global: &self.global_dir, state_root: &self.state_root })?.claude_accounts()
    }

    /// Why the pane host's account switch would disturb running panes, or None (gen3 autoswitch.py `switch_ready`).
    pub fn host_switch_exposure(&self) -> Result<Option<String>, crate::host::HostError> {
        let (ready, why) = crate::host::orca::Orca::new(&DutyHostSettings { global: &self.global_dir, state_root: &self.state_root })?.switch_ready();
        Ok((!ready).then_some(why))
    }

    /// The pane host's live rate-limit state (duty 10's longtail usage pass reads it; gen3 `hosts.rate_limits`).
    pub fn rate_limits(&self, timeout: Option<f64>, refresh: bool) -> Result<Value, crate::host::HostError> {
        let hs = DutyHostSettings { global: &self.global_dir, state_root: &self.state_root };
        crate::host::ratelimits::rate_limits(&hs, timeout, refresh)
    }

    /// What `orca account list --json` prints, over Orca's running unix runtime socket only (never spawns the Electron CLI).
    /// Returns `None` when no runtime socket metadata exists here.
    pub fn orca_runtime_account_list(&self, timeout: Option<f64>, refresh: bool) -> Option<Result<Value, crate::host::HostError>> {
        let hs = DutyHostSettings { global: &self.global_dir, state_root: &self.state_root };
        let orca = crate::host::orca::Orca::new(&hs).ok()?;
        orca.runtime_account_list_joined(timeout, refresh)
    }

    /// One `fleet expert` / `fleet session experts` call's context: the fleet global dir, its settings, the caller's cwd.
    fn expert_ctx(&self, call: &Call<'_>) -> crate::experts::Ctx<'_> {
        crate::experts::Ctx {
            global: &self.global_dir,
            knobs: expert_knobs(&self.global_dir, &self.state_root),
            cwd: call.request.get("cwd").and_then(Value::as_str).map(str::to_owned),
            now: UtcTimestamp::now().map_or(0.0, UtcTimestamp::as_unix_f64),
        }
    }

    /// Each Claude config copy a pane host keeps (duty 10's native usage census reads it; gen3 `hosts.kept_copies`).
    pub fn kept_copies(&self, user_home: &Path) -> Vec<std::path::PathBuf> {
        let hs = DutyHostSettings { global: &self.global_dir, state_root: &self.state_root };
        crate::host::ratelimits::kept_copies(&hs, user_home)
    }
}

/// Duty 2's binding of the wall-park actuator's effects ([`crate::wallpark::Seams`]): the register and custody fence this
/// duty owns, the native census and facts, the cgroup freezer ([`crate::wallfront::NativeFreezer`]), the stop set
/// ([`crate::lifecycle::stop_plan`]) over the pane host, `fleet seat relaunch` as the wake's relaunch, and the wall
/// turn's waker and pager. The whole-fleet hold is the drain custody's own read ([`crate::admission::fleet_held`] over
/// this duty's global dir), which fails closed; `fleet_held` replaces that read only where a caller must observe the
/// moment it is asked (a test of what is held across it).
pub(crate) struct ParkSeams<'a> {
    duty: &'a SeatsDuty,
    register: &'a Register,
    fleet_held: Option<&'a dyn Fn() -> Option<bool>>,
    waker: Option<DutyWaker<'a>>,
    pager: Option<&'a crate::wallturn::Pager<'a>>,
    now: f64,
}

/// The wall turns' pane waker (gen3 `panewake.resume`): the pane waker's guarded continue over this tree's pane host, the
/// seat's typed-row ledger at gen3's path (read leniently, written after a send), its holds, and its turn as the state
/// facts read it (an unread turn answers `busy`, never a typed line).
#[derive(Clone, Copy)]
pub(crate) struct DutyWaker<'a> {
    duty: &'a SeatsDuty,
    register: &'a Register,
    host_name: &'a str,
    host: &'a dyn crate::host::PaneHost,
    settings: &'a DutyRecipeSettings<'a>,
    now: f64,
    waking: Option<&'a WatchWake<'a>>,
}

/// The refusal for a duty-2 `fleet seat` sub-verb this crate claims but does not serve: the router's own
/// `not_implemented`, naming duty 2 and its ledger row, so a caller reads the same words whichever duty it asks.
fn unserved(word: &str) -> Refusal {
    Refusal::with(
        "not_implemented",
        format!(
            "fleet seat {word} is not available in fleet 0.1 ({}); nothing ran",
            crate::DUTY
        ),
    )
}

impl Duty for SeatsDuty {
    fn number(&self) -> u8 { 2 }

    /// Duty 2's resident memory: the wall turns' told walls and owed turns, and the proxy-follow latch.
    fn census(&self) -> Vec<fleetd_infra::heap::Reading> {
        use fleetd_infra::heap::Reading;
        // A wall turn holding its lock is not waited on (12-07: duty 2 cost a census pass 4.5 s).
        let mut out = Vec::new();
        out.push(Reading::new("seats.walls", "duty.rs:SeatsDuty::walls", "seat register").read(&self.walls, |r, walls| {
            r.entries(walls.0.notified.len() + walls.1.owed.len())
                .bytes(fleetd_infra::heap::bytes_of(&walls.0.notified) + walls.1.owed.keys().map(|k| k.capacity() as u64 + 64).sum::<u64>())
        }));
        out.push(Reading::new("seats.record_cache", "duty.rs:SeatsDuty::seat_records", "seat register")
            .bound(wall::RECORD_CACHE_CAP)
            .read(&self.seat_records, |r, cache| cache.fill_reading(r)));
        out.push(Reading::new("seats.named_env_cache", "duty.rs:SeatsDuty::named_env", "owned /proc pids")
            .bound(crate::census::NAMED_ENV_CACHE_CAP)
            .read(&self.named_env, |r, cache| cache.fill_reading(r)));
        let census_reading = Reading::new("seats.census_cache", "duty.rs:SeatsDuty::census_cache", "short-TTL /proc census")
            .bound(crate::census_cache::CENSUS_CACHE_CAP);
        out.push(if self.proc_root == Path::new("/proc") {
            crate::census_cache::shared_proc_reading(census_reading)
        } else {
            census_reading.read(&self.census_cache, |r, cache| cache.fill_reading(r))
        });
        out.push(Reading::new("seats.proxy_aside", "home.rs:ProxyFollowLatch::aside", "seats").read(&self.proxy_aside, |_, latch| latch.census()));
        out
    }
    /// [`OPS`]: `seats.list`, the identity writes, `team.read` and `seat.restore`; every other route op duty 2 owns is
    /// still `serve: not_implemented`.
    fn ops(&self) -> &[&'static str] { &OPS }
    fn verbs(&self) -> &[&'static str] { &VERBS }
    /// The concrete duty, so the front can bind `seat check`'s console roster reader into it once the console exists
    /// (fleetd-console depends on this crate, never the reverse — the `seat rename` seams' own shape).
    fn as_any(&self) -> Option<&dyn std::any::Any> { Some(self) }
    /// `seat boot-brief` reads the caller's launch role and room ([`crate::seatwords::CALLER_ENV`]), `seat who` its own
    /// config home ([`crate::who::SEAT_WHO_ENV`]), and `seat restore-launch` and its keyless op `seat.restore` the asking
    /// shell's config home ([`restorelaunch::CALLER_ENV`]; for the op, the env's presence is the front's same-uid proof).
    /// Static names for the two in-place launch grammars; `caller_env_filter` adds the setting-selected non-secret
    /// factory inputs. build_start consumes them only when req.exec is true; a pane's destination shell stays UNKNOWN.
    fn caller_env(&self, request: &Map<String, Value>) -> &'static [&'static str] {
        if let Some(names) = crate::seatwords::caller_env_names(request) { return names; }
        if restorelaunch::reads_caller_env(request) { return &restorelaunch::CALLER_ENV; }
        if start_env::reads_launch_caller_env(request) { return &[start_env::PLUGIN_DIRS_ENV]; }
        let words = fleetd_infra::duty::words(request).unwrap_or_default();
        if words.first().map(String::as_str) == Some("seat") && words.get(1).map(String::as_str) == Some("who") { &crate::who::SEAT_WHO_ENV } else { &[] }
    }
    fn caller_env_filter(&self, request: &Map<String, Value>) -> fleetd_infra::duty::CallerEnv {
        if start_env::reads_launch_caller_env(request) {
            start_env::launch_caller_env(&start_settings_map(&self.global_dir).unwrap_or_default())
        } else { fleetd_infra::duty::CallerEnv::exact(self.caller_env(request)) }
    }
    /// `seat boot-brief` reads the caller's launch role and room ([`crate::seatwords::CALLER_ENV`]) and `seat who` its own
    /// config home ([`crate::who::SEAT_WHO_ENV`]); no other words read the caller's environment.
    fn call(&self, call: &Call<'_>) -> Result<Value, Refusal> {
        if call.op == LIST_OP {
            let _ = self.deny_gate()?;
            return seats_list_op(self, call);
        }
        if call.op == "team.read" { return team_read(self, call); }
        if call.op == "identity.stats" { return self.identity_stats(); }
        if call.op == restorelaunch::OP { return restorelaunch::serve_op(self, call.request); }
        if call.op != LIST_OP && OPS.contains(&call.op) { return self.identity_op(call); }
        if call.op != WORDS_OP { return Err(Refusal::new("unsupported_operation")); }
        let _ = self.deny_gate()?;
        let mutating = seat_writes(call.request);
        let words = call.words();
        let res = match (words.first().map(String::as_str), words.get(1).map(String::as_str)) {
            (Some("identity"), Some("free-slots")) => {
                let next = "Use fleet seat board --json for the current roster; no free-slot count is inferred here.";
                let answer = if fleetd_infra::argv::asks_help(&words[2..]) {
                    CliAnswer::out(0, vec!["usage: fleet identity free-slots <seat> [--json]".into(), next.into()])
                } else { CliAnswer::refuse(2, format!("fleet identity free-slots: {next}")) };
                Ok(answer.to_value())
            }
            // Bare `fleet handoff`, help words, and unknown subverbs print usage (exit 2; `as_help` flips -h/--help to stdout rc 0).
            (Some("handoff"), Some("recover")) => Ok(as_help(&words, handoff_recover(self, &words[2..])).to_value()),
            (Some("handoff"), Some("check")) => Ok(as_help(&words, handoff::check(self, call, &words[2..])).to_value()),
            (Some("handoff"), Some("write")) => Ok(as_help(&words, handoff::write(self, call, &words[2..])).to_value()),
            (Some("handoff"), _) => Ok(as_help(&words, CliAnswer::refuse(2, HANDOFF_USAGE.to_owned())).to_value()),
            (Some("sessions"), _) => Ok(as_help(&words, seat_sessions(self, &words[1..])).to_value()),
            (Some("expert"), _) => Ok(as_help(&words, crate::experts::serve(&self.expert_ctx(call), &words[1..])).to_value()),
            (Some("team"), Some("set")) => Ok(crate::team::serve(&self.global_dir, &words, call.caller, crate::team::LOCK_WAIT)),
            (Some("skills"), _) => Ok(skills_verb(self, &words[1..]).to_value()),
            (Some("session"), Some("experts")) => {
                Ok(as_help(&words, crate::experts::serve_session(&self.expert_ctx(call), &words[2..], &crate::experts::resolve_claude)).to_value())
            }
            (Some("session"), _) => {
                Ok(as_help(&words, crate::session_cli::serve(&self.global_dir, &self.state_root, &words[1..])).to_value())
            }
            // `seat wake` and `seat handoff` are gen 1 words gen3 answers by their 0.1 verbs' names (seatwords.py MOVED,
            // c37f73d3fb): crate::seatwords::moved.
            (Some("seat"), Some(which)) if !HELP.contains(&which) => self.seat(call, &words, which),
            (Some("seat"), _) => Ok(as_help(&words, CliAnswer::refuse(2, seattable::usage())).to_value()),
            _ => Err(Refusal::new("unsupported_operation")),
        };
        if mutating {
            self.invalidate_census_cache();
        }
        res
    }
    fn writes(&self, op: &str) -> Option<Writes> { (op == WORDS_OP).then_some(seat_writes as Writes) }
}

fn seat_writes(request: &Map<String, Value>) -> bool {
    let words = fleetd_infra::duty::words(request).unwrap_or_default();
    match (words.first().map(String::as_str), words.get(1).map(String::as_str)) {
        (Some("seat"), Some("face" | "rest" | "rebind" | "supervise")) => true,
        (Some("seat"), Some("archive")) => !asks_help(&words[2..]),
        (Some("seat"), Some("close")) => !asks_help(&words[2..]),
        (Some("seat"), Some("set")) | (Some("handoff"), Some("write")) => !asks_help(&words[2..]),
        (Some("seat"), Some("stop")) => !asks_help(&words[2..]) && !words[2..].iter().any(|w| w == "--dry-run"),
        (Some("seat"), Some("freeze" | "thaw")) => !asks_help(&words[2..]),
        (Some("seat"), Some("add")) => !asks_help(&words) && !words.iter().any(|w| w == "--dry-run"),
        (Some("seat"), Some("agent-mint")) => !asks_help(&words[2..]) && !words[2..].iter().any(|w| w == "--dry-run"),
        (Some("seat"), Some("drain" | "return")) => nodedoor::writes(&words[2..]),
        (Some("seat"), Some("rename")) => words.iter().any(|w| w == "--apply") && !words.iter().any(|w| w == "--dry-run"),
        (Some("seat"), Some("rerender")) => !asks_help(&words[2..]) && words[2..].iter().any(|w| w == "--apply") && !words[2..].iter().any(|w| w == "--dry-run"),
        // gen3 role.py: `role` previews until --apply; `grant` applies unless --dry-run.
        (Some("seat"), Some("role")) => !asks_help(&words) && words.iter().any(|w| w == "--apply") && !words.iter().any(|w| w == "--dry-run"),
        (Some("seat"), Some("grant")) => !asks_help(&words) && !words.iter().any(|w| w == "--dry-run"),
        (Some("seat"), Some("rehome")) => !asks_help(&words[2..]) && !words[2..].iter().any(|w| w == "--dry-run"),
        (Some("seat"), Some("window")) => !asks_help(&words[2..]) && words[2..].iter().filter(|w| !w.starts_with("--")).count() >= 2,
        (Some("seat"), Some("type")) => !asks_help(&words[2..]),
        (Some("seat"), Some("model")) => model::writes(&words[2..]),
        (Some("expert"), _) => crate::experts::writes(&words[1..]),
        (Some("team"), Some("set")) => !asks_help(&words[2..]) && words[2..].iter().any(|w| w == "--apply"),
        (Some("skills"), Some("sync")) => !asks_help(&words[2..]) && words[2..].iter().any(|w| w == "--apply"),
        (Some("session"), Some("experts")) => crate::experts::session_writes(&words[2..]),
        (Some("session"), _) => crate::session_cli::writes(&words[1..]),
        // gen3 ops.py writes(): `seat key SEAT KEY` types into a live pane; the one-word read and `--apply` write nothing.
        (Some("seat"), Some("key")) => {
            !asks_help(&words[2..])
                && !words[2..].iter().any(|w| w == "--apply")
                && words[2..].iter().filter(|w| !w.starts_with("--")).count() >= 2
        }
        (Some("seat"), Some("mood")) => matches!(words.get(2).map(String::as_str), Some("set" | "kudos")),
        (Some("seat"), Some("fold")) => words.get(2).map(String::as_str) == Some("undo") && !asks_help(&words[3..]),
        (Some("seat"), Some("start" | "launch" | "spawn" | "wake" | "resume" | "relaunch")) => start_writes(&words[2..]),
        _ => false,
    }
}

/// The power-compaction opt-in file the hooks read (fleetd-hooks `powercompact::OPTIN_FILE`, under the global dir).
const OPTIN_SEATS: &str = ".state/powercompact/optin-seats.json";

/// The family-keyed carry bound a new Claude seat is opted into power compaction with, `<family>=<bytes>` words with `*`
/// for any family (shipped_fleet.json). Read by `fleet seat add`, so no seat misses power compaction by omission.
const OPTIN_BYTES_KEY: &str = "powercompact.optin_default_bytes";

/// The opt-in `fleet seat add` makes for `seat`: `Ok(Some(bytes))` to write, `Ok(None)` when the seat is no Claude seat,
/// no word names its family, or the file already names it (a hand-kept entry is never overwritten); `Err` when the file
/// or the setting does not read, which refuses the add before anything is recorded.
fn powercompact_optin(global: &Path, settings: &Map<String, Value>, seat: &str, record: &Map<String, Value>) -> Result<Option<i64>, String> {
    if !matches!(record.get("harness").and_then(Value::as_str), Some(crate::recipe::CLAUDE_NATIVE | crate::recipe::CLAUDE_PROXY)) { return Ok(None); }
    let native = record.get("harness").and_then(Value::as_str) == Some(crate::recipe::CLAUDE_NATIVE);
    let family = record.get("family").and_then(Value::as_str).filter(|s| !s.is_empty())
        .or_else(|| native.then(|| settings.get("seats.native_family").and_then(Value::as_str)).flatten()).unwrap_or("");
    let (mut own, mut any): (Option<i64>, Option<i64>) = (None, None);
    for word in setting_words(settings, OPTIN_BYTES_KEY) {
        let parsed = word.split_once('=').and_then(|(f, n)| Some((f, n.parse::<i64>().ok().filter(|n| *n > 0)?)));
        let Some((name, bytes)) = parsed.filter(|(f, _)| !f.is_empty()) else {
            return Err(format!("{OPTIN_BYTES_KEY} word {word:?} is not <family>=<bytes>"));
        };
        if name == family { own = Some(bytes); }
        if name == "*" { any = Some(bytes); }
    }
    let Some(bytes) = own.or(any) else { return Ok(None) };
    match read_optin(global)? {
        Value::Array(names) if names.iter().any(|v| v.as_str() == Some(seat)) => Ok(None),
        Value::Object(map) if map.contains_key(seat) => Ok(None),
        _ => Ok(Some(bytes)),
    }
}

/// The opt-in file as written: absent is an empty map; a document that is not a list or a map does not read.
fn read_optin(global: &Path) -> Result<Value, String> {
    let path = global.join(OPTIN_SEATS);
    match crate::wake::read::read_regular(&path) {
        Ok(None) => Ok(Value::Object(Map::new())),
        Ok(Some(bytes)) => match fleetd_infra::json::decode::<Value>(&bytes) {
            Ok(doc @ (Value::Array(_) | Value::Object(_))) => Ok(doc),
            _ => Err(format!("{} is not a seat list or map", path.display())),
        },
        Err(why) => Err(format!("{} did not read: {why}", path.display())),
    }
}

/// Write `seat`'s opt-in with its carry bound beside every entry already there (one atomic replace).
fn write_optin(global: &Path, seat: &str, bytes: i64) -> Result<(), String> {
    let mut doc = read_optin(global)?;
    match &mut doc {
        Value::Array(names) => names.push(json!(seat)),
        Value::Object(map) => { map.insert(seat.to_owned(), json!({"max_carry_bytes": bytes})); }
        _ => return Err("the opt-in file is not a seat list or map".to_owned()),
    }
    let path = global.join(OPTIN_SEATS);
    if let Some(parent) = path.parent() { std::fs::create_dir_all(parent).map_err(|e| e.to_string())?; }
    let mut body = serde_json::to_vec_pretty(&doc).map_err(|e| e.to_string())?;
    body.push(b'\n');
    fleetd_infra::fs::replace_atomic(&path, &body, fleetd_infra::fs::ReplaceOptions { mode: 0o600 }).map_err(|e| e.to_string())
}

fn carries_power_compact(global: &Path, seat: &str) -> bool {
    let Ok(Some(bytes)) = crate::wake::read::read_regular(&global.join(OPTIN_SEATS)) else { return false; };
    match fleetd_infra::json::decode::<Value>(&bytes) {
        Ok(Value::Array(arr)) => arr.iter().any(|v| v.as_str() == Some(seat)),
        Ok(Value::Object(map)) => map.get(seat).is_some_and(|v| !matches!(v, Value::Bool(false) | Value::Null)),
        _ => false,
    }
}

fn precompute_opted_in(seat: &str, family: Option<&str>, proxy: bool, settings: &Map<String, Value>) -> bool {
    let w = |k: &str, def: &[&str]| settings.get(k).and_then(Value::as_array)
        .map_or_else(|| def.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>(), |a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect());
    let (seats, proxy_seats, excl) = (w("precompute.seats", &["all"]), w("precompute.proxy_seats", &["all"]), w("precompute.exclude_seats", &["none"]));
    if seat.is_empty() || excl.iter().any(|x| x == seat) || family.is_some_and(|f| !f.is_empty() && excl.iter().any(|x| x == f)) { return false; }
    seats.iter().any(|x| x == seat) || (!proxy && seats.iter().any(|x| x == "all"))
        || (proxy && (proxy_seats.iter().any(|x| x == "all" || x == seat) || family.is_some_and(|f| !f.is_empty() && proxy_seats.iter().any(|x| x == f))))
}

/// gen3 `as_help` (fleetd_infra::duty::CliAnswer::as_help, the router's own).
pub(crate) fn as_help(words: &[String], answer: CliAnswer) -> CliAnswer { answer.as_help(words) }

enum Scan { Help, Words(Vec<String>, BTreeSet<String>), Unknown(String) }

fn parse(rest: &[String], flags: &[&str]) -> Scan {
    let (mut words, mut seen) = (Vec::new(), BTreeSet::new());
    for (i, arg) in rest.iter().enumerate() {
        let w = arg.as_str();
        if HELP.contains(&w) { return Scan::Help; }
        if flags.contains(&w) { seen.insert(w.to_owned()); }
        else if w.starts_with("--") { return if asks_help(&rest[i + 1..]) { Scan::Help } else { Scan::Unknown(w.to_owned()) }; }
        else { words.push(w.to_owned()); }
    }
    Scan::Words(words, seen)
}

#[cfg(test)]
mod carry_teeth {
    use super::*;

    fn estate(tag: &str) -> (PathBuf, PathBuf, PathBuf, Map<String, Value>) {
        let base = std::env::temp_dir().join(format!("g5carry-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let (old, new) = (base.join("old"), base.join("new"));
        let rec = serde_json::json!({"worktree": "/w/p"}).as_object().cloned().unwrap();
        std::fs::create_dir_all(new.join("projects/-w-p")).unwrap();
        std::fs::create_dir_all(old.join("projects/-w-p")).unwrap();
        (base, old, new, rec)
    }

    /// Codex 4960f0d256b8: a copy on the new home is no proof it is final when the old home's source is gone.
    #[test]
    fn a_missing_final_source_is_no_carry_even_when_the_new_home_holds_a_copy() {
        let (base, old, new, rec) = estate("nosrc");
        std::fs::write(new.join("projects/-w-p/s.jsonl"), "a\n").unwrap();
        let got = carry_session(&rec, Some(old.to_str().unwrap()), &new, "s");
        assert!(got.as_ref().is_err_and(|e| e.contains("cannot be proved final")), "{got:?}");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Codex ce0ec14c844e: a shorter copy that is no prefix of the source is another history, never replaced by length.
    #[test]
    fn diverging_histories_are_refused_and_both_kept() {
        let (base, old, new, rec) = estate("div");
        std::fs::write(old.join("projects/-w-p/s.jsonl"), "a\nb\n").unwrap();
        std::fs::write(new.join("projects/-w-p/s.jsonl"), "x\n").unwrap();
        let got = carry_session(&rec, Some(old.to_str().unwrap()), &new, "s");
        assert!(got.as_ref().is_err_and(|e| e.contains("diverging histories")), "{got:?}");
        assert_eq!(std::fs::read_to_string(new.join("projects/-w-p/s.jsonl")).unwrap(), "x\n");
        std::fs::write(new.join("projects/-w-p/s.jsonl"), "a\n").unwrap();
        assert!(carry_session(&rec, Some(old.to_str().unwrap()), &new, "s").is_ok(), "a prefix is topped up");
        assert_eq!(std::fs::read_to_string(new.join("projects/-w-p/s.jsonl")).unwrap(), "a\nb\n");
        let _ = std::fs::remove_dir_all(&base);
    }
}

fn str_field(map: &Map<String, Value>, key: &str) -> Option<String> { map.get(key).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned) }
fn join_strings(value: &Value) -> String { value.as_array().map(|items| items.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(", ")).unwrap_or_default() }
fn pretty_lines(value: &Value) -> Vec<String> { serde_json::to_string_pretty(value).map(|text| text.split('\n').map(str::to_owned).collect()).unwrap_or_default() }

/// The seat register under `state_root`, over the launch tree `global` names: the duty's own, and a pass's outside the front.
pub(crate) fn register_at(global: &Path, state_root: &Path) -> Register {
    Register::new(state_root.join("seats"), global.join(launch_tree_root(global))).with_global_dir(global)
}

/// The word that runs this server in a message: its own executable's full path, else `fleetd` (the binary is not always
/// on a seat's PATH, and a refusal naming a command that cannot be found sends the agent looking again).
pub fn fleetd_word() -> String {
    std::env::current_exe().map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|_| "fleetd".to_owned())
}

fn resolve_host(duty: &SeatsDuty, name: Option<&str>, verb: &str) -> Result<Box<dyn crate::host::PaneHost>, String> {
    if let Some(build) = &duty.host_fn {
        return build(name).map_err(|e| format!("fleet seat {verb}: pane host: {e}"));
    }
    let hs = DutyHostSettings { global: &duty.global_dir, state_root: &duty.state_root };
    match name.filter(|s| !s.is_empty()) {
        Some(n) => crate::host::host_of(&hs, n).map_err(|e| format!("fleet seat {verb}: pane host {n}: {e}")),
        None => match crate::host::detect(&hs) {
            Ok(Some((_, h))) => Ok(h),
            Ok(None) => Err(format!("fleet seat {verb}: no pane host available")),
            Err(e) => Err(format!("fleet seat {verb}: pane host error: {e}")),
        },
    }
}

/// `act` run as the kernel's own call by `by`, holding seats.manage (gen3 `seatwake.kernel_caller`): a resident pass has
/// no request to answer.
fn as_kernel<R>(by: &str, act: impl FnOnce(&Call<'_>) -> R) -> R {
    struct Nobody;
    impl fleetd_infra::duty::Roster for Nobody { fn known(&self, _name: &str) -> Option<bool> { None } }
    let (request, caller, deadline) = (Map::new(), json!({"name": by, "capabilities": ["seats.manage"]}), std::time::Instant::now() + std::time::Duration::from_secs(300));
    act(&Call { op: "cli.run", request: &request, caller: Some(&caller), roster: &Nobody, deadline })
}

/// What one `fleet seat type` send came to, for a caller that is not the CLI (the beacon pass's DEAF wake,
/// fleetd-chat deafwake.rs): the door's own words, without its exit code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TypeAs {
    /// The line went in; the door's receipt line.
    Sent(String),
    /// No text to type (the CLI's usage refusal).
    Usage,
    /// A held seat (frozen, resting): nothing typed, and why.
    Held(String),
    /// Nothing typed, and why (an unknown seat, no pane, a box that holds text, past the budget).
    Refused(String),
}

/// gen3 `refused(text, rc)`: one stderr note per line of the text.
fn refuse_lines(rc: i32, text: &str) -> CliAnswer {
    CliAnswer { lines: Vec::new(), notes: text.split('\n').map(str::to_owned).collect(), rc }
}

/// gen3 `verbs.py` `json_answer`: `json.dumps(value, indent=2, sort_keys=True)`, one line per line.
pub(crate) fn json_answer(value: &Value) -> CliAnswer {
    CliAnswer::out(0, fleetd_infra::pyjson::dumps_value(value, Some(2), true).split('\n').map(str::to_owned).collect())
}

/// gen3 `parse`'s unknown flag is NotMoved (`<flag> is not served here`), a word for an older release; gen5 has none, so
/// it refuses with that text, exit 2.
pub(crate) fn not_served_flag(flag: &str) -> CliAnswer { CliAnswer::refuse(2, format!("{flag} is not served here")) }

fn seat_account_select(duty: &SeatsDuty, call: &Call<'_>, rest: &[String]) -> CliAnswer {
    let Some(account_id) = rest.first().map(String::as_str).filter(|s| !s.is_empty()) else { return CliAnswer::refuse(2, "usage: fleet seat account-select <account-id>".into()); };
    if let Err(ans) = require_manage(duty, call, "fleet seat account-select", None) { return ans; }
    match duty.host_select_claude(account_id, None, None) {
        Ok(_) => CliAnswer::out(0, vec![format!("selected Claude account {account_id} (movesRunningSessions=true)")]),
        Err(err) => CliAnswer::refuse(1, format!("fleet seat account-select: {err}")),
    }
}

#[cfg(test)]
#[path = "wall_wake_tests.rs"]
mod wall_wake_tests;
#[cfg(test)]
#[path = "devin_wall_tests.rs"]
mod devin_wall_tests;
#[cfg(test)]
#[path = "launch_smoke_tests.rs"]
mod launch_smoke_tests;
#[cfg(test)]
#[path = "rest_end_tests.rs"]
mod rest_end_tests;
#[cfg(test)]
#[path = "wall_door_meter_tests.rs"]
mod wall_door_meter_tests;

#[cfg(test)]
mod wall_memory {
    use super::forget_gone_seats;
    use crate::wallturn::Owed;
    use std::collections::BTreeSet;

    /// 12-07 heap census: the wall memory held one told wall and one owed turn per seat ever walled. A pass keeps only the
    /// seats the register names, so the register bounds it.
    #[test]
    fn the_wall_memory_forgets_a_seat_the_register_no_longer_names() {
        let mut walls = <(crate::health::WallWatcher, crate::wallturn::Owing)>::default();
        for seat in ["kept", "gone"] {
            walls.0.notified.insert(seat.into(), "1|2|d".into());
            walls.1.owed.insert(seat.into(), Owed { key: "wall|2|d".into(), reset_at: 2.0, next_at: 2.0, misses: 0, done: false });
        }
        forget_gone_seats(&mut walls, &BTreeSet::from(["kept".to_string()]));
        assert_eq!(walls.0.notified.keys().collect::<Vec<_>>(), vec!["kept"]);
        assert_eq!(walls.1.owed.keys().collect::<Vec<_>>(), vec!["kept"]);
    }
}

#[cfg(test)]
mod vendor_cli_dismiss_defaults {
    use super::{DutyRecipeSettings, VENDOR_CLI_DISMISS_KEY_DEFAULT, VENDOR_CLI_DISMISS_SETTLE_S_DEFAULT};
    use crate::recipe::{Lookup, Settings};

    #[test]
    fn an_unset_key_reads_the_shipped_fallback_byte_for_byte() {
        // The behaviour before the catalog carry: a home with no settings.json reads the shipped default.
        let global = std::env::temp_dir().join(format!("fleetd-dismiss-defaults-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&global);
        std::fs::create_dir_all(&global).expect("temp global");
        let settings = DutyRecipeSettings { global: &global };
        assert_eq!(
            settings.setting("seats.vendor_cli_dismiss_key"),
            Lookup::Value(serde_json::json!(["opencode=esc"])),
            "an unset seats.vendor_cli_dismiss_key must read exactly the shipped default"
        );
        assert_eq!(
            settings.setting("seats.vendor_cli_dismiss_settle_s"),
            Lookup::Value(serde_json::json!(3.0)),
            "an unset seats.vendor_cli_dismiss_settle_s must read exactly 3.0 s"
        );
        // The named constants are what the match arm answers, so they are the value read above.
        assert_eq!(VENDOR_CLI_DISMISS_KEY_DEFAULT, &["opencode=esc"]);
        assert_eq!(VENDOR_CLI_DISMISS_SETTLE_S_DEFAULT, 3.0);
        let _ = std::fs::remove_dir_all(&global);
    }

    #[test]
    fn a_house_override_wins_over_the_shipped_fallback() {
        let global = std::env::temp_dir().join(format!("fleetd-dismiss-override-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&global);
        std::fs::create_dir_all(&global).expect("temp global");
        std::fs::write(
            global.join("settings.json"),
            r#"{"seats.vendor_cli_dismiss_key":["opencode=ctrl+x"],"seats.vendor_cli_dismiss_settle_s":1.5}"#,
        )
        .expect("write settings.json");
        let settings = DutyRecipeSettings { global: &global };
        assert_eq!(
            settings.setting("seats.vendor_cli_dismiss_key"),
            Lookup::Value(serde_json::json!(["opencode=ctrl+x"]))
        );
        assert_eq!(
            settings.setting("seats.vendor_cli_dismiss_settle_s"),
            Lookup::Value(serde_json::json!(1.5))
        );
        let _ = std::fs::remove_dir_all(&global);
    }
}

#[cfg(test)]
mod relaunch_tests {
    //! task/13643: `fleet seat relaunch` ends the old process before it starts the new one, and waits out a person's draft.
    //!
    //! The gen3 oracle is fleetd/seats/verbs.py `_interrupt_and_start` (:4429-4488, at 44710a080e): the input box is proved
    //! empty (presence.py `wait_empty`, :196-260) before the Escape and again before the exit, the exit is typed, the
    //! process is waited on for `seats.relaunch_now_exit_s`, and only then is the seat started. A box still holding a
    //! person's draft past `seats.relaunch_draft_wait_s` is refused naming it, with nothing typed over it (no Ctrl+U) and
    //! nothing stopped or started; a process still alive past the exit bound is refused naming its pid, nothing started.
    //! The `--no-drain` replace closes the old pane first (`_relaunch_run` :4740-4762 -> `_launch` stop-first, :2707),
    //! and a drain over a live vendor process waits for its turn end (crate::relaunchqueue `turn_end`), typing nothing into
    //! the turn, then ends it by its family's exit; a pi seat's first turn is typed into its new pane (TurnRide::Typed).
    //!
    //! Every pane here is the host double below, bound through the duty's private host seam (so the seam is no public item
    //! only a test reaches); no live pane is touched.

    use super::SeatsDuty;
    use crate::census::{Census, Kind, Row};
    use crate::host::{Draft, DraftState, HostError, Pane, PaneHost, Start};
    use crate::wake::rebind::PaneInfo;
    use fleetd_infra::duty::{Call, Duty, Roster, WORDS_OP};
    use serde_json::{json, Map, Value};
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    static SEQ: AtomicU64 = AtomicU64::new(0);
    const SID: &str = "3fe7bf91-1111-4222-8333-444455556666";
    const OLD_PID: i32 = 888;
    const LEADER: i32 = 100;
    const DRAFT: &str = "half-typed owner message";
    const WAITER_PID: i32 = 999;

    struct NoRoster;
    impl Roster for NoRoster {
        fn known(&self, _name: &str) -> Option<bool> {
            Some(false)
        }
    }

    /// What the double saw, in order, and the box it holds.
    #[derive(Default)]
    struct Seen {
        /// Each act: `send <text> enter=<bool>`, `stop <handle>`, `start old_alive=<bool>`.
        events: Vec<String>,
        /// The pane's input box.
        draft: String,
        /// The host cannot place a new pane (Orca's `selector_not_found`, 12-09 07:50Z).
        refuse_place: bool,
        /// Walk the real Orca placement (`host::orca::place`) over the settings of this global dir, else answer none.
        walk: Option<PathBuf>,
        proof: Option<Arc<ProofRunner>>,
        /// Each placement asked: (the start's project folder, the prior filing, the recorded host worktree).
        asked: Vec<(Option<String>, Option<String>, Option<String>)>,
        /// Each start the host was handed.
        starts: Vec<Start>,
        /// What the pane shows (its tail).
        screen: String,
        /// The pane the host lists in place of the live one led by the old process's leader.
        pane: Option<Pane>,
        /// The host does not answer its pane list.
        list_fails: bool,
        /// A handle Orca answers `terminal_handle_stale` for: a send to it is refused, typing nothing.
        stale: Option<String>,
        /// The handle of each send that went in.
        sent_to: Vec<String>,
        /// Each handle `send` was asked to type into, including stale refusals.
        send_attempts: Vec<String>,
        /// A send whose text holds this is refused, typing nothing (a pane that took one line and not the next).
        refuse_text: Option<String>,
        /// The exit word that ends the old process when typed with Enter (its family's; None: `/exit`).
        exit_word: Option<String>,
        /// The census a typed `fleet seat boot-brief --rearm` arms the seat's waiter in (the seat running its first turn).
        arm: Option<Arc<Mutex<Census>>>,
        /// What happens while the host places the new pane: after a relaunch's first checks, before its stop.
        at_place: Option<Box<dyn Fn() + Send>>,
    }

    #[derive(Default)]
    struct ProofRunner {
        calls: Mutex<Vec<Vec<String>>>,
        refusal: Option<&'static str>,
    }

    impl crate::host::orca::Runner for ProofRunner {
        fn run(&self, _exe: &str, args: &[&str], _cwd: Option<&str>, _cap: f64) -> Result<std::process::Output, String> {
            use std::os::unix::process::ExitStatusExt;
            assert!(matches!(args, ["worktree", "show", "--worktree", _, "--json"]), "only placement proof may reach this fixture: {args:?}");
            self.calls.lock().unwrap().push(args.iter().map(|s| (*s).to_owned()).collect());
            let reply = match self.refusal {
                Some(code) => json!({"ok": false, "error": {"code": code, "message": "fixture proof refused"}}),
                None => json!({"result": {}}),
            };
            Ok(std::process::Output { status: std::process::ExitStatus::from_raw(0), stdout: reply.to_string().into_bytes(), stderr: vec![] })
        }
    }

    /// A pane host double holding one live pane, `pane-1`, led by the old process's session leader. The old process is a
    /// fake /proc entry: the double removes it when the harness's exit lands (`exits`) or its pane is closed (`closes`).
    #[derive(Clone)]
    struct Double {
        seen: Arc<Mutex<Seen>>,
        old_proc: PathBuf,
        exits: bool,
        closes: bool,
    }

    impl PaneHost for Double {
        fn name(&self) -> &str {
            "double"
        }
        fn present(&self) -> bool {
            true
        }
        fn list(&self, _timeout: Option<f64>) -> Result<Vec<Pane>, HostError> {
            if self.seen.lock().unwrap().list_fails { return Err(HostError::unreadable("the host did not answer")); }
            let listed = self.seen.lock().unwrap().pane.clone();
            Ok(vec![listed.unwrap_or_else(|| Pane { handle: "pane-1".into(), alive: true, leader: Some(i64::from(LEADER)), ..Pane::default() })])
        }
        fn start(&self, start: &Start) -> Result<String, HostError> {
            let alive = self.old_proc.exists();
            let mut seen = self.seen.lock().unwrap();
            seen.events.push(format!("start old_alive={alive}"));
            seen.starts.push(start.clone());
            Ok("pane-new".into())
        }
        fn tail(&self, _handle: &str, _lines: usize) -> Result<String, HostError> {
            Ok(self.seen.lock().unwrap().screen.clone())
        }
        fn send(&self, handle: &str, text: &str, enter: bool) -> Result<(), HostError> {
            let mut seen = self.seen.lock().unwrap();
            seen.send_attempts.push(handle.to_owned());
            if seen.stale.as_deref() == Some(handle) {
                return Err(HostError::coded("orca terminal send: terminal_handle_stale", "terminal_handle_stale"));
            }
            if seen.refuse_text.as_deref().is_some_and(|t| text.contains(t)) {
                return Err(HostError::coded("orca terminal send: fixture refused", "fixture_refused"));
            }
            seen.sent_to.push(handle.to_owned());
            seen.events.push(format!("send {text:?} enter={enter}"));
            if text.contains("boot-brief --rearm") {
                if let Some(census) = &seen.arm { census.lock().unwrap().waiters.insert("me".into(), vec![WAITER_PID]); }
            }
            if text.chars().all(|c| c == '\u{7f}') {
                let keep = seen.draft.chars().count().saturating_sub(text.chars().count());
                seen.draft = seen.draft.chars().take(keep).collect();
            } else if text == "\u{15}" {
                seen.draft.clear();
            } else if text == "\u{1b}" || text == "\r" {
            } else if enter {
                if self.exits && text == seen.exit_word.as_deref().unwrap_or("/exit") {
                    let _ = fs::remove_dir_all(&self.old_proc);
                }
                seen.draft.clear();
            } else {
                seen.draft.push_str(text);
            }
            Ok(())
        }
        fn stop(&self, handle: &str) -> Result<(), HostError> {
            self.seen.lock().unwrap().events.push(format!("stop {handle}"));
            if self.closes {
                let _ = fs::remove_dir_all(&self.old_proc);
            }
            Ok(())
        }
        fn place(&self, start: &Start, prior: Option<&str>, recorded: Option<&str>) -> Result<Option<String>, HostError> {
            let mut seen = self.seen.lock().unwrap();
            if let Some(act) = &seen.at_place { act(); }
            if seen.refuse_place {
                return Err(HostError::coded("orca terminal create: no worktree Orca knows holds the seat's folder", "selector_not_found"));
            }
            seen.asked.push((start.folder.clone(), prior.map(str::to_owned), recorded.map(str::to_owned)));
            let Some(global) = seen.walk.clone() else { return Ok(None) };
            let proof = seen.proof.clone().unwrap_or_else(|| Arc::new(ProofRunner::default()));
            let orca = crate::host::orca::Orca::new_with_runner(&super::DutyHostSettings { global: &global, state_root: &global }, Some(proof))?;
            crate::host::orca::place(&orca, start, prior, recorded)
        }
        fn draft(&self, _handle: &str) -> Option<Draft> {
            Some(Ok((self.seen.lock().unwrap().draft.clone(), DraftState::String)))
        }
    }

    struct Env {
        root: PathBuf,
        duty: SeatsDuty,
        host: Double,
        /// The process census the duty reads, shared so a test can end the seat's process.
        census: Arc<Mutex<Census>>,
        /// The live pane list the duty's rebind reads (empty unless a test names one).
        panes: Arc<Mutex<Vec<PaneInfo>>>,
    }

    impl Env {
        /// A devin seat `me` whose old process (pid 888, leader 100) runs in `pane-1`, with `draft` in its box.
        fn new(tag: &str, draft: &str, exits: bool, closes: bool, settings: Value) -> Env {
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let root = std::env::temp_dir().join(format!("gen5-d2-relstop-{tag}-{}-{n}", std::process::id()));
            let _ = fs::remove_dir_all(&root);
            let global = root.join("_global");
            let state_root = global.join("fleetd-front");
            let proc_root = root.join("proc");
            let work = root.join("repo");
            for dir in [state_root.join("seats"), global.join(".state/seat-rest"), proc_root.clone(), work.clone()] {
                fs::create_dir_all(dir).unwrap();
            }
            let mut map = json!({
                "seats.relaunch_draft_wait_s": 0.5, "seats.relaunch_now_settle_s": 0, "seats.relaunch_now_exit_s": 1,
                "seats.relaunch_now_look_s": 0.1, "seats.presence_settle_s": 0.1,
                "seats.start_confirm_s": 0, "seats.pane_cpu_quota_pct": []
            });
            for (k, v) in settings.as_object().unwrap() {
                map[k] = v.clone();
            }
            fs::write(global.join("settings.json"), serde_json::to_vec(&map).unwrap()).unwrap();
            let seat = json!({"seat": "me", "harness": "vendor-cli", "cli": "devin", "pane_host": "double", "handle": "pane-1",
                              "worktree": work.to_string_lossy(), "session": SID, "agent_cmd": "devin"});
            fs::write(state_root.join("seats/me.json"), serde_json::to_vec(&seat).unwrap()).unwrap();
            let old_proc = proc_root.join(OLD_PID.to_string());
            fs::create_dir_all(&old_proc).unwrap();
            let mut stat = vec!["S".to_owned(), "1".to_owned()];
            stat.extend((0..17).map(|_| "0".to_owned()));
            stat.extend(["50".to_owned(), "0".to_owned(), "0".to_owned()]);
            fs::write(old_proc.join("stat"), format!("{OLD_PID} (devin) {}", stat.join(" "))).unwrap();
            let mut census = Census::default();
            census.rows.push(Row {
                pid: OLD_PID, ppid: LEADER, starttime: 50, comm: "devin".into(), kind: Kind::Vendor, cli: "vendor",
                seat: Some("me".into()), home: None, session: None, session_via: None, attribution: "env", family_env: None, session_shared: false, harness_pid: None,
                cwd: None, pane: Some("pane-1".into()), leader: Some(LEADER), parent_pid: None, headless: false, child: false,
            });
            census.by_seat.insert("me".into(), vec![OLD_PID]);
            let host = Double { seen: Arc::new(Mutex::new(Seen { draft: draft.to_owned(), ..Seen::default() })), old_proc, exits, closes };
            let built = host.clone();
            let census = Arc::new(Mutex::new(census));
            let read = Arc::clone(&census);
            let panes: Arc<Mutex<Vec<PaneInfo>>> = Arc::new(Mutex::new(Vec::new()));
            let listed = Arc::clone(&panes);
            let mut duty = SeatsDuty::new(&global, &state_root, None)
                .with_runtime(proc_root, Arc::new(move |_| read.lock().unwrap().clone()), Arc::new(move || Ok(listed.lock().unwrap().clone())));
            duty.host_fn = Some(Arc::new(move |_| Ok(Box::new(built.clone()) as Box<dyn PaneHost>)));
            Env { root, duty, host, census, panes }
        }

        fn relaunch(&self, words: &[&str]) -> (i64, String) {
            let mut all = vec!["seat", "relaunch", "me"];
            all.extend_from_slice(words);
            self.words(&all)
        }

        fn words(&self, all: &[&str]) -> (i64, String) {
            self.words_from(all, None)
        }

        fn words_from(&self, all: &[&str], cwd: Option<&str>) -> (i64, String) {
            self.words_by(all, cwd, Duration::from_secs(60))
        }

        /// The words asked as a call whose deadline is `within` from now (the front's handler deadline).
        fn words_by(&self, all: &[&str], cwd: Option<&str>, within: Duration) -> (i64, String) {
            let mut req = json!({"op": WORDS_OP, "words": all});
            if let Some(path) = cwd { req["cwd"] = json!(path); }
            let caller = json!({"name": "lead", "capabilities": ["seats.manage"]});
            let call = Call { op: WORDS_OP, request: req.as_object().unwrap(), caller: Some(&caller), roster: &NoRoster,
                              deadline: Instant::now() + within };
            let ans = self.duty.call(&call).expect("SeatsDuty::call answered");
            let text = ["lines", "notes"].iter().filter_map(|k| ans.get(*k).and_then(Value::as_array)).flatten()
                .filter_map(Value::as_str).collect::<Vec<_>>().join("\n");
            (ans["rc"].as_i64().unwrap_or(-1), text)
        }

        fn events(&self) -> Vec<String> {
            self.host.seen.lock().unwrap().events.clone()
        }

        /// Any `fleet seat ...` call on this estate, as the lead.
        fn seat(&self, words: &[&str]) -> (i64, String) {
            let mut all = vec!["seat"];
            all.extend_from_slice(words);
            let req = json!({"op": WORDS_OP, "words": all});
            let caller = json!({"name": "lead", "capabilities": ["seats.manage"]});
            let call = Call { op: WORDS_OP, request: req.as_object().unwrap(), caller: Some(&caller), roster: &NoRoster,
                              deadline: Instant::now() + Duration::from_secs(60) };
            let ans = self.duty.call(&call).expect("SeatsDuty::call answered");
            let text = ["lines", "notes"].iter().filter_map(|k| ans.get(*k).and_then(Value::as_array)).flatten()
                .filter_map(Value::as_str).collect::<Vec<_>>().join("\n");
            (ans["rc"].as_i64().unwrap_or(-1), text)
        }

        fn draft(&self) -> String {
            self.host.seen.lock().unwrap().draft.clone()
        }

        fn old_alive(&self) -> bool {
            self.host.old_proc.exists()
        }
    }

    impl Drop for Env {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    fn index(events: &[String], want: &str) -> Option<usize> {
        events.iter().position(|e| e.starts_with(want))
    }

    // The hub-drain drill resumes a stopped seat from a different project's checkout.
    fn stopped(tag: &str) -> Env {
        let env = Env::new(tag, "", false, true, json!({}));
        fs::remove_dir_all(&env.host.old_proc).unwrap();
        *env.census.lock().unwrap() = Census::default();
        env
    }

    /// THE MCP LAUNCH PROJECTION RIDES EVERY PANE START (gen3 verbs.py `_launch` → `_prepare_mcp`; lost in the gen5 port,
    /// 12-11: qwen-2's live argv had no `--mcp-config`). A Claude seat that carries no server of its own comes up on the
    /// declared standard set through `fleet seat resume` and `fleet seat relaunch`, the line the pane host is handed
    /// ending in the strict flag and the private file, with the seat's own key in that file and nowhere on the line.
    #[test]
    fn resume_and_relaunch_of_a_claude_seat_carry_the_standard_mcp_set_and_its_own_key() {
        use std::os::unix::fs::PermissionsExt;
        let env = Env::new("mcp-proj", "", false, true, json!({"seats.start_confirm_s": 20.0}));
        fs::remove_dir_all(&env.host.old_proc).unwrap();
        *env.census.lock().unwrap() = Census::default();
        let global = env.root.join("_global");
        let (work, cfg) = (env.root.join("repo"), env.root.join("cfg-home"));
        fs::create_dir_all(&cfg).unwrap();
        fs::write(cfg.join(".claude.json"), json!({"projects": {work.to_string_lossy(): {"hasTrustDialogAccepted": true}}}).to_string()).unwrap();
        let standard = global.join("mcp").join("standard.json");
        fs::create_dir_all(standard.parent().unwrap()).unwrap();
        fs::write(&standard, json!({"mcpServers": {"agent-service": {"type": "http", "url": "https://agentmint.invalid/mcp", "headers": {"Authorization": "shared-synthetic-header"}}}}).to_string()).unwrap();
        let mut settings: Value = serde_json::from_slice(&fs::read(global.join("settings.json")).unwrap()).unwrap();
        settings["mcp.standard_inventory"] = json!(standard.to_string_lossy());
        settings["mcp.seat_header_server"] = json!("agent-service");
        fs::write(global.join("settings.json"), settings.to_string()).unwrap();
        let key_dir = global.join("seats").join("cl");
        fs::create_dir_all(&key_dir).unwrap();
        fs::write(key_dir.join("agent-mcp-key"), b"synthetic-seat-key\n").unwrap();
        fs::set_permissions(key_dir.join("agent-mcp-key"), fs::Permissions::from_mode(0o600)).unwrap();
        let seat = json!({"seat": "cl", "harness": "claude-native", "pane_host": "double", "worktree": work.to_string_lossy(),
                          "config_home": cfg.to_string_lossy(), "session": SID});
        fs::write(global.join("fleetd-front/seats/cl.json"), serde_json::to_vec(&seat).unwrap()).unwrap();
        let published = global.join(crate::projection::LAUNCHES_DIR).join("cl").join("servers.json");
        // The harness the start makes: one claude process in the new pane, on the seat's session, born as /proc says.
        let proc_dir = env.root.join("proc").join("999");
        fs::create_dir_all(&proc_dir).unwrap();
        let mut stat = vec!["S".to_owned(), "1".to_owned()];
        stat.extend((0..17).map(|_| "0".to_owned()));
        stat.extend(["77".to_owned(), "0".to_owned(), "0".to_owned()]);
        fs::write(proc_dir.join("stat"), format!("999 (claude) {}", stat.join(" "))).unwrap();
        let mut census = Census::default();
        census.rows.push(Row {
            pid: 999, ppid: LEADER, starttime: 77, comm: "claude".into(), kind: Kind::Anthropic, cli: "claude",
            seat: Some("cl".into()), home: None, session: Some(SID.into()), session_via: None, attribution: "env", family_env: None, session_shared: false, harness_pid: None,
            cwd: None, pane: Some("pane-new".into()), leader: Some(LEADER), parent_pid: None, headless: false, child: false,
        });
        census.by_seat.insert("cl".into(), vec![999]);
        for (words, by) in [(&["seat", "resume", "cl", "--no-first-turn"][..], "resume"), (&["seat", "relaunch", "cl", "--no-drain", "--no-first-turn"][..], "relaunch")] {
            let _ = fs::remove_file(&published);
            // Before the start no process runs (a resume and a relaunch of a gone seat); the start's census then finds it.
            *env.census.lock().unwrap() = Census::default();
            let census_after = census.clone();
            let shared = Arc::clone(&env.census);
            let seen = Arc::clone(&env.host.seen);
            std::thread::spawn(move || {
                let deadline = Instant::now() + Duration::from_secs(10);
                while seen.lock().unwrap().starts.is_empty() && Instant::now() < deadline { std::thread::sleep(Duration::from_millis(20)); }
                *shared.lock().unwrap() = census_after;
            });
            let (rc, text) = env.words(words);
            assert_eq!(rc, 0, "{words:?}: {text}");
            let rec = env.duty.register().get_map("cl").unwrap().unwrap();
            assert_eq!(rec.get("session_pid"), Some(&json!(999)), "{words:?}: the proven harness is published: {rec:?}");
            assert_eq!(rec.get("session_pid_identity"), Some(&json!("proc:77")), "{words:?}: {rec:?}");
            assert_eq!(rec.get("session"), Some(&json!(SID)), "{words:?}: {rec:?}");
            assert_eq!(rec.get("started_by"), Some(&json!(by)), "{words:?}: {rec:?}");
            let line = env.host.seen.lock().unwrap().starts.last().unwrap().line.clone();
            let tail = format!(" --strict-mcp-config --mcp-config {}", crate::recipe::quote(&published.to_string_lossy()));
            assert!(line.ends_with(&tail), "{words:?}: the pane line ends with the projection: {line}");
            assert!(!line.contains("synthetic-seat-key"), "{words:?}: the seat key never rides the line: {line}");
            let doc: Value = serde_json::from_slice(&fs::read(&published).unwrap()).unwrap();
            let key = "synthetic-seat-key";
            assert_eq!(doc["mcpServers"]["agent-service"]["headers"]["Authorization"], json!(format!("Bearer {key}")), "{words:?}");
            assert_eq!(fs::metadata(&published).unwrap().permissions().mode() & 0o777, 0o600, "{words:?}");
            env.host.seen.lock().unwrap().starts.clear();
        }
    }

    /// EVERY HARNESS'S START PUBLISHES WHO IT IS (12-11, local-ai 57180bf7: after `fleet seat relaunch --now` the pi seat
    /// fleet-rebuild-qwen read role, session and started_by null in `fleet seat where --json`). A vendor CLI's resume and
    /// relaunch write the verb and the session it resumed; a pi seat's relaunch writes the session its launcher's own file
    /// names; a seat whose record names no role takes its project's authored team role.
    #[test]
    fn vendor_and_pi_starts_publish_their_session_started_by_and_team_role() {
        let env = Env::new("vendor-publish", "", false, true, json!({"seats.start_confirm_s": 0.2, "seats.start_confirm_poll_s": 0.05}));
        fs::remove_dir_all(&env.host.old_proc).unwrap();
        *env.census.lock().unwrap() = Census::default();
        let global = env.root.join("_global");
        fs::write(global.join("registry.json"), json!({"version": 1, "projects": {"alpha": {"name": "alpha", "path": "/x/alpha"}}}).to_string()).unwrap();
        fs::write(global.join("registry-authored.json"), json!({"version": 1, "projects": {"alpha": {"path": "/x/alpha", "team": {"v": 1, "members": [
            {"seat": "me", "family": "devin", "role": "builder"}, {"seat": "pq", "family": "pi", "role": "reviewer"}]}}}}).to_string()).unwrap();
        let seats = global.join("fleetd-front/seats");
        let mut me: Value = serde_json::from_slice(&fs::read(seats.join("me.json")).unwrap()).unwrap();
        me["project"] = json!("alpha");
        fs::write(seats.join("me.json"), me.to_string()).unwrap();
        let (cfg, run, work) = (env.root.join("pi-cfg"), env.root.join("pi-run"), env.root.join("repo"));
        fs::create_dir_all(run.join("session")).unwrap();
        fs::create_dir_all(&cfg).unwrap();
        fs::write(run.join("session/session.jsonl"), format!("{}\n", json!({"type": "session", "id": "pi-sess-1"}))).unwrap();
        let cmd = format!("python3 /opt/pi-local/pi_local.py seat --config-dir {} recipe.json {}", cfg.display(), run.display());
        fs::write(seats.join("pq.json"), json!({"seat": "pq", "harness": "vendor-cli", "agent_cmd": cmd, "config_home": cfg.to_string_lossy(),
            "pane_host": "double", "worktree": work.to_string_lossy(), "project": "alpha"}).to_string()).unwrap();
        for (words, seat, by, session, role) in [
            (&["seat", "resume", "me", "--no-first-turn"][..], "me", "resume", SID, "builder"),
            (&["seat", "relaunch", "me", "--no-drain", "--no-first-turn"][..], "me", "relaunch", SID, "builder"),
            (&["seat", "relaunch", "pq", "--no-drain", "--no-first-turn"][..], "pq", "relaunch", "pi-sess-1", "reviewer"),
        ] {
            *env.census.lock().unwrap() = Census::default();
            let (rc, text) = env.words(words);
            assert_eq!(rc, 0, "{words:?}: {text}");
            let rec = env.duty.register().get_map(seat).unwrap().unwrap();
            assert_eq!(rec.get("started_by"), Some(&json!(by)), "{words:?}: {rec:?}");
            assert_eq!(rec.get("session"), Some(&json!(session)), "{words:?}: {rec:?}");
            assert_eq!(rec.get("role"), Some(&json!(role)), "{words:?}: {rec:?}");
        }
    }

    /// THE RECORD FOLLOWS THE PROCESS (12-11, meta 8f6bc073: `fleet seat where seat-a` named dead pid 142563, written
    /// at its start and never again). One live-set pass reads a dead recorded pid's live replacement, by the seat its
    /// environ names or by its config home and worktree, and a complete census that finds no process clears the pair.
    #[test]
    fn a_dead_recorded_pid_reads_the_live_process_after_one_pass_and_a_gone_one_clears() {
        let env = Env::new("refresh-pid", "", false, true, json!({}));
        fs::remove_dir_all(&env.host.old_proc).unwrap();
        let global = env.root.join("_global");
        let (cfg, work) = (env.root.join("cfg-r"), env.root.join("repo"));
        fs::create_dir_all(&cfg).unwrap();
        let seats = global.join("fleetd-front/seats");
        for (seat, home) in [("me", None), ("cl2", Some(&cfg))] {
            let path = seats.join(format!("{seat}.json"));
            let mut doc: Value = if path.exists() { serde_json::from_slice(&fs::read(&path).unwrap()).unwrap() }
                else { json!({"seat": seat, "harness": "claude-native", "worktree": work.to_string_lossy(), "pane_host": "double"}) };
            if let Some(h) = home { doc["config_home"] = json!(h.to_string_lossy()); }
            doc["session_pid"] = json!(4242);
            doc["session_pid_identity"] = json!("proc:1");
            fs::write(&path, doc.to_string()).unwrap();
        }
        let proc_of = |pid: i32, start: u64| {
            let dir = env.root.join("proc").join(pid.to_string());
            fs::create_dir_all(&dir).unwrap();
            let mut stat = vec!["S".to_owned(), "1".to_owned()];
            stat.extend((0..17).map(|_| "0".to_owned()));
            stat.extend([start.to_string(), "0".to_owned(), "0".to_owned()]);
            fs::write(dir.join("stat"), format!("{pid} (claude) {}", stat.join(" "))).unwrap();
        };
        proc_of(999, 77);
        proc_of(998, 78);
        let row = |pid: i32, start: u64, seat: Option<&str>, home: Option<String>, cwd: Option<String>, session: &str| Row {
            pid, ppid: LEADER, starttime: start, comm: "claude".into(), kind: Kind::Anthropic, cli: "claude",
            seat: seat.map(str::to_owned), home, session: Some(session.into()), session_via: None, attribution: "env", family_env: None, session_shared: false, harness_pid: None,
            cwd, pane: None, leader: Some(LEADER), parent_pid: None, headless: false, child: false,
        };
        let mut census = Census::default();
        census.rows.push(row(999, 77, Some("me"), None, None, SID));
        census.rows.push(row(998, 78, None, Some(cfg.to_string_lossy().into()), Some(work.to_string_lossy().into()), "cl2-sess"));
        let said = env.duty.refresh_processes(&census, &Default::default());
        assert!(said.contains("2 bound"), "{said}");
        let me = env.duty.register().get_map("me").unwrap().unwrap();
        assert_eq!((me.get("session_pid"), me.get("session_pid_identity")), (Some(&json!(999)), Some(&json!("proc:77"))), "by its environ's seat: {me:?}");
        let cl2 = env.duty.register().get_map("cl2").unwrap().unwrap();
        assert_eq!(cl2.get("session_pid"), Some(&json!(998)), "by its config home and worktree: {cl2:?}");
        assert_eq!(cl2.get("session"), Some(&json!("cl2-sess")), "the live process's session: {cl2:?}");
        // A second pass changes nothing; a complete census with no process clears the pair and keeps the session.
        assert!(env.duty.refresh_processes(&census, &Default::default()).contains("0 bound, 0 cleared"));
        fs::remove_dir_all(env.root.join("proc/999")).unwrap();
        fs::remove_dir_all(env.root.join("proc/998")).unwrap();
        let said = env.duty.refresh_processes(&Census::default(), &Default::default());
        assert!(said.contains("2 cleared"), "{said}");
        let me = env.duty.register().get_map("me").unwrap().unwrap();
        assert!(me.get("session_pid").is_some_and(Value::is_null), "{me:?}");
        assert_eq!(me.get("session"), Some(&json!(SID)), "the session stays for a resume: {me:?}");
    }

    #[test]
    fn drain_recipe_and_resume_use_the_seats_worktree_unless_overridden() {
        let env = stopped("drain-cwd");
        let work = env.root.join("repo");
        let recipe = |args: &[&str]| {
            let (rc, text) = env.words_from(args, Some("/"));
            assert_eq!(rc, 0, "{text}");
            serde_json::from_str::<Value>(&text).unwrap()["cwd"].clone()
        };
        let planned = recipe(&["seat", "recipe", "me", "--json"]);
        assert_eq!(recipe(&["seat", "recipe", "me", "--json", "--cwd", "/tmp"]), json!("/tmp"));
        let (rc, text) = env.words_from(&["seat", "resume", "me", "--no-first-turn"], Some("/"));
        assert_eq!(rc, 0, "{text}");
        let actual = env.host.seen.lock().unwrap().starts[0].cwd.clone();
        assert_eq!((planned, json!(actual)), (json!(work), json!(work)));
        env.duty.register().update_map("me", |rec| { rec.remove("worktree"); true }).unwrap();
        assert_eq!(recipe(&["seat", "recipe", "me", "--json"]), json!("/"));
    }

    /// G4 POWER-CUT DRILL (12-13 02:08Z, a seat SIGKILLed with no warning): `fleet seat supervise --boot --apply` brings
    /// a seat back from its record with no hand step. The pass resumes a Crashed member through `fleet seat resume` (it
    /// answered "no pane host bound" before), and a fresh chat beat does not hold it Unknown once the record's own process
    /// is proven gone (it read "seen in chat 149 s ago, so it is not called dead" and the pass skipped it).
    #[test]
    fn supervise_boot_apply_resumes_a_power_cut_seat_from_its_record() {
        // A stat that will not parse proves no death (fleet-codex 26af461e): the beat stands and nothing starts.
        for (tag, beat, unread, manual) in [
            ("boot-cut", false, false, ""), ("boot-cut-beat", true, false, ""), ("boot-cut-unread", true, true, ""),
            ("boot-cut-reused", true, false, ""),
            ("boot-manual-supervise", true, false, "supervise"), ("boot-manual-resident", true, false, "resident"),
        ] {
            let settings = if manual.is_empty() { json!({}) } else {
                json!({"seats.boot_resume_mode":"manual", "fleet_wake.boot_settle_s":0, "bones.seat_wake.look_s":1})
            };
            let mut env = Env::new(tag, "", false, true, settings);
            fs::remove_dir_all(&env.host.old_proc).unwrap();
            if unread {
                fs::create_dir_all(&env.host.old_proc).unwrap();
                fs::write(env.host.old_proc.join("stat"), "garbage without its comm").unwrap();
            }
            let global = env.root.join("_global");
            let (work, cfg) = (env.root.join("repo"), env.root.join("cfg-home"));
            let transcripts = cfg.join("projects").join(work.to_string_lossy().replace(['/', '.'], "-"));
            fs::create_dir_all(&transcripts).unwrap();
            let transcript = transcripts.join(format!("{SID}.jsonl"));
            fs::write(&transcript, "{}\n").unwrap();
            fs::write(cfg.join(".claude.json"), json!({"projects": {work.to_string_lossy(): {"hasTrustDialogAccepted": true}}}).to_string()).unwrap();
            if tag == "boot-cut-reused" {
                // The old PID now belongs to a transcript reader, not the recorded harness incarnation.
                let fd = env.host.old_proc.join("fd");
                fs::create_dir_all(&fd).unwrap();
                let mut stat = vec!["S".to_owned(), "1".to_owned()];
                stat.extend((0..17).map(|_| "0".to_owned()));
                stat.extend(["80".to_owned(), "0".to_owned()]);
                fs::write(env.host.old_proc.join("stat"), format!("{OLD_PID} (reader) {}", stat.join(" "))).unwrap();
                std::os::unix::fs::symlink(&transcript, fd.join("3")).unwrap();
            }
            // The killed harness: its record still names pid OLD_PID born as proc:50, but that incarnation has ended.
            let seat = json!({"seat": "cl", "harness": "claude-native", "pane_host": "double", "handle": "pane-1", "worktree": work.to_string_lossy(),
                              "config_home": cfg.to_string_lossy(), "session": SID, "session_pid": OLD_PID, "session_pid_identity": "proc:50"});
            fs::write(global.join("fleetd-front/seats/cl.json"), serde_json::to_vec(&seat).unwrap()).unwrap();
            // The pre-cut live set names it, so its absence reads Crashed (expected), not Asleep.
            let live_dir = global.join(".state").join("resume-live-set");
            fs::create_dir_all(&live_dir).unwrap();
            fs::write(live_dir.join("before-the-cut.json"), json!({"seats": {"cl": {"session": SID, "via": "live"}}}).to_string()).unwrap();
            if beat {
                let chat = env.root.join("chat");
                let seen = chat.join("state").join("seen");
                fs::create_dir_all(&seen).unwrap();
                fs::write(seen.join(format!(".seen.{}", crate::gather::seat_key("cl"))), "").unwrap();
                env.duty.chat_dir = Some(chat);
            }
            // The start's harness: one claude process in the new pane on the seat's session, seen once a start was made.
            let proc_dir = env.root.join("proc").join("999");
            fs::create_dir_all(&proc_dir).unwrap();
            let mut stat = vec!["S".to_owned(), "1".to_owned()];
            stat.extend((0..17).map(|_| "0".to_owned()));
            stat.extend(["77".to_owned(), "0".to_owned(), "0".to_owned()]);
            fs::write(proc_dir.join("stat"), format!("999 (claude) {}", stat.join(" "))).unwrap();
            let mut live = Census::default();
            live.rows.push(Row {
                pid: 999, ppid: LEADER, starttime: 77, comm: "claude".into(), kind: Kind::Anthropic, cli: "claude",
                seat: Some("cl".into()), home: None, session: Some(SID.into()), session_via: None, attribution: "env", family_env: None, session_shared: false, harness_pid: None,
                cwd: None, pane: Some("pane-new".into()), leader: Some(LEADER), parent_pid: None, headless: false, child: false,
            });
            live.by_seat.insert("cl".into(), vec![999]);
            let seen = env.host.seen.clone();
            env.duty.census_fn = Some(Arc::new(move |_| if seen.lock().unwrap().starts.is_empty() { Census::default() } else { live.clone() }));
            if manual == "resident" {
                let duty = Arc::new(std::mem::replace(&mut env.duty, SeatsDuty::new(&global, &global.join("fleetd-front"), None)));
                let bones = fleetd_bones::Bones::start(&global).unwrap();
                crate::waketick::mount(&bones, duty).unwrap();
                let words = ["q".to_owned(), crate::waketick::PROJECTION.to_owned()];
                let deadline = Instant::now() + Duration::from_secs(10);
                let text = loop {
                    let text = bones.cli(&words).lines.join("\n");
                    if text.contains("manual boot return") || Instant::now() >= deadline { break text; }
                    std::thread::sleep(Duration::from_millis(25));
                };
                bones.stop();
                assert!(text.contains("seat cl Planned") && text.contains("fleet seat resume <seat>"), "{tag}: {text}");
                assert!(env.host.seen.lock().unwrap().starts.is_empty(), "manual resident started a seat");
                continue;
            }
            let (rc, text) = env.seat(&["supervise", "--boot", "--apply", "cl"]);
            assert_eq!(rc, 0, "{text}");
            if manual == "supervise" {
                assert!(text.contains("cl: Planned") && text.contains("fleet seat resume <seat>"), "{tag}: {text}");
                let (rc, again) = env.seat(&["supervise", "--boot", "--apply", "cl"]);
                assert!(rc == 0 && !again.contains("cl: Planned"), "manual boot listed the seat twice: {again}");
                assert!(env.host.seen.lock().unwrap().starts.is_empty(), "manual supervise started a seat");
                continue;
            }
            if unread {
                assert!(env.host.seen.lock().unwrap().starts.is_empty() && text.contains("cl: Unknown"), "{tag}: an unread stat started it: {text}");
                continue;
            }
            assert_eq!(env.host.seen.lock().unwrap().starts.len(), 1, "{tag}: the pass started nothing: {text}");
            assert!(text.contains("cl: Resumed"), "{tag}: {text}");
        }
    }


    /// G4 POWER CUT, UNATTENDED (meta 3d6e75a0, 12-13): three seats of three types (claude-native, claude-proxy, devin
    /// vendor-cli) die with the box, and a fourth was closed before it. On the next boot id the seat waker's once-a-boot
    /// pass brings back exactly the three, with no hand step, though each was seen in chat moments before the cut: the
    /// claude seats by their recorded pid gone, the vendor seat (no pid on its record) by its start before this boot.
    /// The closed one stays down.
    #[test]
    fn the_boot_tick_brings_back_exactly_the_pre_boot_seats_a_power_cut_killed() {
        let mut env = Env::new("boot-tick", "", false, true, json!({}));
        fs::remove_dir_all(&env.host.old_proc).unwrap();
        let global = env.root.join("_global");
        let (work, cfg) = (env.root.join("repo"), env.root.join("cfg-home"));
        let transcripts = cfg.join("projects").join(work.to_string_lossy().replace(['/', '.'], "-"));
        fs::create_dir_all(&transcripts).unwrap();
        fs::write(transcripts.join(format!("{SID}.jsonl")), "{}\n").unwrap();
        fs::write(cfg.join(".claude.json"), json!({"projects": {work.to_string_lossy(): {"hasTrustDialogAccepted": true}}}).to_string()).unwrap();
        for (seat, harness) in [("cl", "claude-native"), ("px", "claude-proxy"), ("shut", "claude-native")] {
            let mut rec = json!({"seat": seat, "harness": harness, "pane_host": "double", "handle": format!("pane-{seat}"), "worktree": work.to_string_lossy(),
                             "config_home": cfg.to_string_lossy(), "session": SID, "session_pid": OLD_PID, "session_pid_identity": "proc:50"});
            if harness == "claude-proxy" {
                // It rides a proxy dir whose token holds its bearer (proxytriple::start_triple).
                let dir = env.root.join("proxy-px");
                fs::create_dir_all(&dir).unwrap();
                fs::write(dir.join("token"), "synthetic-bearer\n").unwrap();
                rec["proxy_dir"] = json!(dir.to_string_lossy());
                rec["proxy_port"] = json!(8599);
            }
            fs::write(global.join(format!("fleetd-front/seats/{seat}.json")), serde_json::to_vec(&rec).unwrap()).unwrap();
        }
        env.duty.rest_mark("shut", "hub swap", "lead", "owner", None, 100.0).unwrap();
        // This boot began at 1000; every record started before it, and every seat posted in chat just before the cut.
        fs::write(env.root.join("proc").join("stat"), "cpu  1 2 3\nbtime 1000\n").unwrap();
        for seat in ["cl", "px", "me", "shut"] {
            env.duty.register().update_map(seat, |rec| { rec.insert("started_at".into(), json!(10)); true }).unwrap();
        }
        let chat = env.root.join("chat");
        let beats = chat.join("state").join("seen");
        fs::create_dir_all(&beats).unwrap();
        for seat in ["cl", "px", "me"] { fs::write(beats.join(format!(".seen.{}", crate::gather::seat_key(seat))), "").unwrap(); }
        env.duty.chat_dir = Some(chat);
        let live_dir = global.join(".state").join("resume-live-set");
        fs::create_dir_all(&live_dir).unwrap();
        fs::write(live_dir.join("before-the-cut.json"), json!({"seats": {"cl": {}, "px": {}, "me": {}, "shut": {}}}).to_string()).unwrap();
        // Each start makes one harness for its own seat, seen by the census from then on.
        let mut rows = Vec::new();
        for (i, (seat, kind, cli, comm)) in [("cl", Kind::Anthropic, "claude", "claude"), ("px", Kind::Anthropic, "claude", "claude"), ("me", Kind::Vendor, "vendor", "devin")].into_iter().enumerate() {
            let pid = 901 + i as i32;
            let dir = env.root.join("proc").join(pid.to_string());
            fs::create_dir_all(&dir).unwrap();
            let mut stat = vec!["S".to_owned(), "1".to_owned()];
            stat.extend((0..17).map(|_| "0".to_owned()));
            stat.extend(["77".to_owned(), "0".to_owned(), "0".to_owned()]);
            fs::write(dir.join("stat"), format!("{pid} ({comm}) {}", stat.join(" "))).unwrap();
            rows.push((seat.to_owned(), Row {
                pid, ppid: LEADER, starttime: 77, comm: comm.into(), kind, cli,
                seat: Some(seat.into()), home: None, session: Some(SID.into()), session_via: None, attribution: "env", family_env: None, session_shared: false, harness_pid: None,
                cwd: None, pane: Some("pane-new".into()), leader: Some(LEADER), parent_pid: None, headless: false, child: false,
            }));
        }
        let seen = env.host.seen.clone();
        env.duty.census_fn = Some(Arc::new(move |_| {
            let started: Vec<String> = seen.lock().unwrap().starts.iter().map(|s| s.seat.clone()).collect();
            let mut census = Census::default();
            for (seat, row) in rows.iter().filter(|(s, _)| started.contains(s)) {
                census.rows.push(row.clone());
                census.by_seat.insert(seat.clone(), vec![row.pid]);
            }
            census
        }));
        let members: Vec<String> = ["cl", "px", "me", "shut"].iter().map(|s| (*s).to_owned()).collect();
        let cfgp = crate::wake::boot::PassConfig { btime: Some(1.0e9), now: 1.0e9, resume_tries_per_boot: 2, reattach_orphans: false, held: false, has_drain_manifest: false };
        let mut hooks = crate::waketick::tick_hooks(&env.duty, &members);
        let rows = crate::waketick::boot_acts(&env.duty, "boot-after-the-cut", &cfgp, &members, &mut hooks).unwrap_or_else(|why| panic!("{why}")).rows;
        let mut started: Vec<String> = env.host.seen.lock().unwrap().starts.iter().map(|s| s.seat.clone()).collect();
        started.sort();
        assert_eq!(started, vec!["cl".to_owned(), "me".to_owned(), "px".to_owned()], "{rows:?}");
        let shut = rows.iter().find(|r| r.seat == "shut").unwrap();
        assert_eq!(shut.action, crate::wake::boot::Action::Skip, "{rows:?}");
        for seat in ["cl", "px", "me"] {
            let row = rows.iter().find(|r| r.seat == seat).unwrap();
            assert!(matches!(row.action, crate::wake::boot::Action::Resumed | crate::wake::boot::Action::Unproven), "{seat}: {rows:?}");
        }
    }

    /// THE MASS-CRASH PASS RESUMES A REAL SEAT (neon 87aadd43: the wiring tooth fed only ghost seats, resumed 0): a
    /// claude seat whose pane host died after this boot's pass ran, its recorded process gone, is started once by the pass
    /// the seat waker runs over a mass crash (waketick::mass_crash_acts), and a seat the crash did not name is left alone.
    #[test]
    fn the_mass_crash_pass_resumes_a_crashed_fixture_seat() {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64();
        let mut env = Env::new("mass-crash-real", "", false, true, json!({}));
        fs::remove_dir_all(&env.host.old_proc).unwrap();
        let global = env.root.join("_global");
        let (work, cfg) = (env.root.join("repo"), env.root.join("cfg-home"));
        let transcripts = cfg.join("projects").join(work.to_string_lossy().replace(['/', '.'], "-"));
        fs::create_dir_all(&transcripts).unwrap();
        fs::write(transcripts.join(format!("{SID}.jsonl")), "{}\n").unwrap();
        fs::write(cfg.join(".claude.json"), json!({"projects": {work.to_string_lossy(): {"hasTrustDialogAccepted": true}}}).to_string()).unwrap();
        for seat in ["cl", "other"] {
            let rec = json!({"seat": seat, "harness": "claude-native", "pane_host": "double", "handle": format!("pane-{seat}"), "worktree": work.to_string_lossy(),
                             "config_home": cfg.to_string_lossy(), "session": SID, "session_pid": OLD_PID, "session_pid_identity": "proc:50"});
            fs::write(global.join(format!("fleetd-front/seats/{seat}.json")), serde_json::to_vec(&rec).unwrap()).unwrap();
        }
        let live_dir = global.join(".state").join("resume-live-set");
        fs::create_dir_all(&live_dir).unwrap();
        fs::write(live_dir.join("before-the-cut.json"), json!({"seats": {
            "cl": {"session": SID, "via": "live", "last_live": crate::wake::rest::epoch_ts(now - 60.0)},
            "other": {"session": SID, "via": "live", "last_live": crate::wake::rest::epoch_ts(now - 60.0)},
        }}).to_string()).unwrap();
        let pid = 901;
        let dir = env.root.join("proc").join(pid.to_string());
        fs::create_dir_all(&dir).unwrap();
        let mut stat = vec!["S".to_owned(), "1".to_owned()];
        stat.extend((0..17).map(|_| "0".to_owned()));
        stat.extend(["77".to_owned(), "0".to_owned(), "0".to_owned()]);
        fs::write(dir.join("stat"), format!("{pid} (claude) {}", stat.join(" "))).unwrap();
        let row = Row {
            pid, ppid: LEADER, starttime: 77, comm: "claude".into(), kind: Kind::Anthropic, cli: "claude",
            seat: Some("cl".into()), home: None, session: Some(SID.into()), session_via: None, attribution: "env", family_env: None, session_shared: false, harness_pid: None,
            cwd: None, pane: Some("pane-new".into()), leader: Some(LEADER), parent_pid: None, headless: false, child: false,
        };
        let seen = env.host.seen.clone();
        env.duty.census_fn = Some(Arc::new(move |_| {
            let mut census = Census::default();
            if seen.lock().unwrap().starts.iter().any(|s| s.seat == "cl") {
                census.rows.push(row.clone());
                census.by_seat.insert("cl".into(), vec![row.pid]);
            }
            census
        }));
        let cfgp = crate::wake::boot::PassConfig { btime: Some(now), now, resume_tries_per_boot: 2, reattach_orphans: false, held: false, has_drain_manifest: false };
        let (rows, _) = crate::waketick::mass_crash_acts(&env.duty, "boot-after-the-cut", &cfgp, &["cl".to_owned()], false);
        let started: Vec<String> = env.host.seen.lock().unwrap().starts.iter().map(|s| s.seat.clone()).collect();
        assert_eq!(started, vec!["cl".to_owned()], "the crashed seat is started once, the one the crash did not name is not: {rows:?}");
        assert!(matches!(rows[0].action, crate::wake::boot::Action::Resumed | crate::wake::boot::Action::Unproven), "{rows:?}");
    }

    /// NEON HOLD 13-12 #2: a seat that crashed with its pane host, named by the mass crash, is still resumed by the seat
    /// waker's pass though the live-set look ran during the settle on a complete census that no longer finds it: that look
    /// dropped it from this boot's live set (so it read not expected, not Crashed) and cleared its record's dead pid (so a
    /// fresh chat beat held it Unknown), and the pass skipped it. The pending crash holds both until its pass acts.
    #[test]
    fn a_crashed_seat_the_settle_drops_from_the_census_is_still_resumed_by_the_waker() {
        let boot = fs::read_to_string("/proc/sys/kernel/random/boot_id").unwrap().trim().to_owned();
        for (tag, beat) in [("crash-settle", false), ("crash-settle-beat", true)] {
            let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64();
            let mut env = Env::new(tag, "", false, true, json!({"bones.seat_wake.look_s": 1, "seats.seat_wake": true, "fleet_wake.boot_settle_s": 3,
                "seats.live_set_every_s": 1, "seats.reattach_orphans": false}));
            fs::remove_dir_all(&env.host.old_proc).unwrap();
            let global = env.root.join("_global");
            let (work, cfg) = (env.root.join("repo"), env.root.join("cfg-home"));
            let transcripts = cfg.join("projects").join(work.to_string_lossy().replace(['/', '.'], "-"));
            fs::create_dir_all(&transcripts).unwrap();
            fs::write(transcripts.join(format!("{SID}.jsonl")), "{}\n").unwrap();
            fs::write(cfg.join(".claude.json"), json!({"projects": {work.to_string_lossy(): {"hasTrustDialogAccepted": true}}}).to_string()).unwrap();
            let rec = json!({"seat": "cl", "harness": "claude-native", "pane_host": "double", "handle": "pane-cl", "worktree": work.to_string_lossy(),
                             "config_home": cfg.to_string_lossy(), "session": SID, "session_pid": OLD_PID, "session_pid_identity": "proc:50"});
            fs::write(global.join("fleetd-front/seats/cl.json"), serde_json::to_vec(&rec).unwrap()).unwrap();
            // Live this boot until the host died a minute ago.
            let live_dir = global.join(".state").join("resume-live-set");
            fs::create_dir_all(&live_dir).unwrap();
            fs::write(live_dir.join(format!("{boot}.json")), json!({"v": 1, "boot_id": boot, "seats": {
                "cl": {"session": SID, "via": "live", "last_live": crate::wake::rest::epoch_ts(now - 60.0)},
            }}).to_string()).unwrap();
            if beat {
                let chat = env.root.join("chat");
                let seen = chat.join("state").join("seen");
                fs::create_dir_all(&seen).unwrap();
                fs::write(seen.join(format!(".seen.{}", crate::gather::seat_key("cl"))), "").unwrap();
                env.duty.chat_dir = Some(chat);
            }
            let pid = 901;
            let dir = env.root.join("proc").join(pid.to_string());
            fs::create_dir_all(&dir).unwrap();
            let mut stat = vec!["S".to_owned(), "1".to_owned()];
            stat.extend((0..17).map(|_| "0".to_owned()));
            stat.extend(["77".to_owned(), "0".to_owned(), "0".to_owned()]);
            fs::write(dir.join("stat"), format!("{pid} (claude) {}", stat.join(" "))).unwrap();
            let row = Row {
                pid, ppid: LEADER, starttime: 77, comm: "claude".into(), kind: Kind::Anthropic, cli: "claude",
                seat: Some("cl".into()), home: None, session: Some(SID.into()), session_via: None, attribution: "env", family_env: None, session_shared: false, harness_pid: None,
                cwd: None, pane: Some("pane-new".into()), leader: Some(LEADER), parent_pid: None, headless: false, child: false,
            };
            let seen = env.host.seen.clone();
            env.duty.census_fn = Some(Arc::new(move |_| {
                let mut census = Census::default();
                if seen.lock().unwrap().starts.iter().any(|s| s.seat == "cl") {
                    census.rows.push(row.clone());
                    census.by_seat.insert("cl".into(), vec![row.pid]);
                }
                census
            }));
            let duty = Arc::new(std::mem::replace(&mut env.duty, SeatsDuty::new(&global, &global.join("fleetd-front"), None)));
            let bones = fleetd_bones::Bones::start(&global).unwrap();
            crate::waketick::mount(&bones, Arc::clone(&duty)).unwrap();
            duty.raise_mass_crash(now - 60.0, vec!["cl".to_owned()]);
            let words: Vec<String> = ["q", crate::waketick::PROJECTION].iter().map(|w| (*w).to_string()).collect();
            let deadline = Instant::now() + Duration::from_secs(30);
            let said = loop {
                let said = bones.cli(&words).lines.join("\n");
                if said.contains("crashed together; the pass resumed") || said.contains("none resumed") || Instant::now() > deadline { break said; }
                std::thread::sleep(Duration::from_millis(50));
            };
            bones.stop();
            let started: Vec<String> = env.host.seen.lock().unwrap().starts.iter().map(|s| s.seat.clone()).collect();
            assert!(said.contains("live set"), "{tag}: the live-set look ran during the settle: {said}");
            assert_eq!(started, vec!["cl".to_owned()], "{tag}: the crashed seat is resumed once: {said}");
        }
    }

    /// GEN5 PARITY CASE for ledger/divergences.jsonl `mass-crash-raises-a-seat-health-row-and-the-waker-resumes`: the case
    /// fleet-codex ran on gen3 (job_0bc473def938c5f2dbc52794): three seats on a pane host the supervisor does not scope crash
    /// together after this boot's pass ran, every crash and resume setting at its shipped default (the clocks below are only
    /// shortened: each tick's look, and the waker's settle). Gen5's real path end to end: seat-health's Tick reads the three
    /// live, then Crashed; its CrashWatch raises the row and hands the crash to the seat waker, whose look runs the mass-crash
    /// pass over them. The outcome has gen3's keys, each filled from what gen5 says: `fleet q seat-health` while the row is
    /// up (its HH:MM normalized), the sensors it reads, the waker's boot reading and what the once-a-boot pass resumed, and,
    /// where gen3 read its supervisor (gen5 has none: the mass-crash pass is the path that resumes a crash after the boot
    /// pass), the waker's mass-crash reading and what that pass resumed. Hashed as ledger/check.py --outcome-digest hashes
    /// (ledger/generate.py outcome_digest: sorted keys, no whitespace, UTF-8); the row's gen5_outcome_digest is this pin.
    #[test]
    fn the_mass_crash_parity_case_pins_its_gen5_outcome_digest() {
        use std::sync::atomic::AtomicBool;
        let boot = fs::read_to_string("/proc/sys/kernel/random/boot_id").unwrap().trim().to_owned();
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64();
        let mut env = Env::new("mass-crash-parity", "", false, true, json!({"bones.seathealth.look_s": 1, "bones.seat_wake.look_s": 1,
            "fleet_wake.boot_settle_s": 2}));
        fs::remove_dir_all(&env.host.old_proc).unwrap();
        let global = env.root.join("_global");
        fs::remove_file(global.join("fleetd-front/seats/me.json")).unwrap();
        let (work, cfg) = (env.root.join("repo"), env.root.join("cfg-home"));
        let transcripts = cfg.join("projects").join(work.to_string_lossy().replace(['/', '.'], "-"));
        fs::create_dir_all(&transcripts).unwrap();
        fs::write(cfg.join(".claude.json"), json!({"projects": {work.to_string_lossy(): {"hasTrustDialogAccepted": true}}}).to_string()).unwrap();
        let seats = ["crash-a", "crash-b", "crash-c"];
        let sid = |i: usize| format!("3fe7bf91-1111-4222-8333-44445555666{i}");
        let mut live_set = Map::new();
        for (i, seat) in seats.iter().enumerate() {
            fs::write(transcripts.join(format!("{}.jsonl", sid(i))), "{}\n").unwrap();
            let rec = json!({"seat": seat, "harness": "claude-native", "pane_host": "double", "handle": format!("pane-{seat}"), "worktree": work.to_string_lossy(),
                             "config_home": cfg.to_string_lossy(), "session": sid(i), "session_pid": OLD_PID, "session_pid_identity": "proc:50"});
            fs::write(global.join(format!("fleetd-front/seats/{seat}.json")), serde_json::to_vec(&rec).unwrap()).unwrap();
            live_set.insert((*seat).to_owned(), json!({"session": sid(i), "via": "live", "last_live": crate::wake::rest::epoch_ts(now - 60.0)}));
        }
        let live_dir = global.join(".state").join("resume-live-set");
        fs::create_dir_all(&live_dir).unwrap();
        fs::write(live_dir.join(format!("{boot}.json")), json!({"v": 1, "boot_id": boot, "seats": live_set}).to_string()).unwrap();
        // This boot's once-a-boot pass already ran (gen3's fixture stamp).
        fs::write(global.join(".state").join(crate::wake::live_set::RECORD), json!({"v": 1, "boot_id": boot, "done_at": "2026-11-10T01:00:00Z"}).to_string()).unwrap();
        // Each seat's harness: live until the host dies, then the one its resume starts, seen by the census from then on.
        let row = move |i: usize, pid: i32, pane: String| Row {
            pid, ppid: LEADER, starttime: 77, comm: "claude".into(), kind: Kind::Anthropic, cli: "claude",
            seat: Some(seats[i].into()), home: None, session: Some(sid(i)), session_via: None, attribution: "env", family_env: None, session_shared: false, harness_pid: None,
            cwd: None, pane: Some(pane), leader: Some(LEADER), parent_pid: None, headless: false, child: false,
        };
        for i in 0..seats.len() {
            let pid = 901 + i as i32;
            let dir = env.root.join("proc").join(pid.to_string());
            fs::create_dir_all(&dir).unwrap();
            let mut stat = vec!["S".to_owned(), "1".to_owned()];
            stat.extend((0..17).map(|_| "0".to_owned()));
            stat.extend(["77".to_owned(), "0".to_owned(), "0".to_owned()]);
            fs::write(dir.join("stat"), format!("{pid} (claude) {}", stat.join(" "))).unwrap();
        }
        let host_died = Arc::new(AtomicBool::new(false));
        let (seen, died) = (env.host.seen.clone(), Arc::clone(&host_died));
        env.duty.census_fn = Some(Arc::new(move |_| {
            let started: Vec<String> = seen.lock().unwrap().starts.iter().map(|s| s.seat.clone()).collect();
            let mut census = Census::default();
            for (i, seat) in seats.iter().enumerate() {
                // The double starts every seat into `pane-new`.
                let (pid, pane) = if started.iter().any(|s| s == seat) { (901 + i as i32, "pane-new".to_owned()) }
                    else if died.load(Ordering::SeqCst) { continue } else { (801 + i as i32, format!("pane-{seat}")) };
                census.rows.push(row(i, pid, pane));
                census.by_seat.insert((*seat).into(), vec![pid]);
            }
            census
        }));
        let duty = Arc::new(std::mem::replace(&mut env.duty, SeatsDuty::new(&global, &global.join("fleetd-front"), None)));
        let bones = fleetd_bones::Bones::start(&global).unwrap();
        crate::healthtick::mount(&bones, Arc::clone(&duty), crate::healthtick::Bindings::default()).unwrap();
        crate::waketick::mount(&bones, Arc::clone(&duty)).unwrap();
        let ask = |projection: &str, want: &str| {
            let words: Vec<String> = ["q", projection].iter().map(|w| (*w).to_string()).collect();
            let deadline = Instant::now() + Duration::from_secs(90);
            loop {
                let said = bones.cli(&words).lines;
                if said.iter().any(|l| l.contains(want)) || Instant::now() > deadline { break said; }
                std::thread::sleep(Duration::from_millis(20));
            }
        };
        let deadline = Instant::now() + Duration::from_secs(10);
        while bones.job(crate::healthtick::TICK).is_none_or(|j| j.runs < 1) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        // The pane host dies: every seat's process is gone at once.
        host_died.store(true, Ordering::SeqCst);
        let health = ask(crate::healthtick::PROJECTION, "MASS CRASH");
        let wake = ask(crate::waketick::PROJECTION, "crashed together; the pass resumed");
        bones.stop();
        let started: Vec<String> = env.host.seen.lock().unwrap().starts.iter().map(|s| s.seat.clone()).collect();
        let _ = fs::remove_dir_all(&env.root);

        let seat_health: Vec<String> = health.iter().map(|l| match l.find(" from ").filter(|_| l.contains("MASS CRASH")) {
            Some(at) => format!("{} from HH:MM{}", &l[..at], &l[at + " from ".len() + "HH:MM".len()..]),
            None => l.clone(),
        }).collect();
        let reading = |prefix: &str| wake.iter().find_map(|l| l.strip_prefix(prefix)).map(str::to_owned);
        let resumed_by = |by: &str| wake.iter().filter(|l| l.starts_with(&format!("  event {by} ")) && l.ends_with(" resumed")).count();
        let crashed = health.iter().find(|l| l.contains("MASS CRASH")).and_then(|_| health.get(1)).map_or(0, |l| l.trim().split(", ").count());
        let outcome = json!({
            "boot_pass": reading("  boot "),
            "boot_resumed": resumed_by(crate::waketick::BOOT_BY),
            "crashed": crashed,
            "seat_health": seat_health,
            "sensors": fleetd_bones::seat_passes::SENSORS,
            "supervise": reading("  mass crash "),
            "supervise_resumed": resumed_by(crate::waketick::MASS_CRASH_BY),
        });
        let normalized = fleetd_infra::pyjson::dumps_value_compact_utf8(&outcome, true);
        let digest = fleetd_infra::crypto::sha256_hex(normalized.as_bytes());
        println!("{normalized}\nsha256:{digest}");
        let mut started_sorted = started.clone();
        started_sorted.sort();
        assert_eq!(started_sorted, seats.map(str::to_owned).to_vec(), "each crashed seat is started once: {wake:?}");
        assert_eq!(normalized, r#"{"boot_pass":"ran this boot at 2026-11-10T01:00:00Z","boot_resumed":0,"crashed":3,"seat_health":["seat-health: MASS CRASH: 3 seat(s) read Crashed together from HH:MMZ (3 still Crashed; seats.mass_crash_min; the seat waker's pass: fleet q seat-wake)","  crash-a, crash-b, crash-c","seat-health: no seat reads broken on any of its three sensors"],"sensors":["api","pane","fold","hang","write"],"supervise":"3 seat(s) crashed together; the pass resumed 3: crash-a, crash-b, crash-c","supervise_resumed":3}"#, "health {health:?} wake {wake:?}");
        assert_eq!(digest, "6fb625027ec59461a61e24c1cfe673828602b3f1ff3c7e5d69bb76e97cf4659d");
        assert_ne!(format!("sha256:{digest}"), "sha256:4aee048f0076ed8bacf6f734cf8e90ff74f6428486a2dc780f45bfe6b0f43177", "gen5's outcome is gen3's: no divergence");
    }

    /// A STALE CARRIED MEMBER IS NOT WOKEN (meta 1dbe3688, 12-13: the boot's live set held 33 members, 11 of them only
    /// carried, last live 12-07: a cancelled family's seats and an expert folded into another). A member the set read live
    /// comes back however long the box was down; a member it only carried, last live past `seats.live_set_carry_s`, reads
    /// not expected, so it is never Crashed, and both passes (the waker's once-a-boot tick and `fleet seat supervise --boot
    /// --apply` over every seat) list it as skipped with why, never resumed.
    #[test]
    fn both_boot_passes_skip_a_member_carried_past_the_bound_and_resume_the_live_one() {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64();
        let six_days_ago = crate::wake::rest::epoch_ts(now - 6.0 * 86_400.0);
        for pass in ["tick", "supervise"] {
            let mut env = Env::new(&format!("boot-stale-{pass}"), "", false, true, json!({}));
            fs::remove_dir_all(&env.host.old_proc).unwrap();
            let global = env.root.join("_global");
            let (work, cfg) = (env.root.join("repo"), env.root.join("cfg-home"));
            let transcripts = cfg.join("projects").join(work.to_string_lossy().replace(['/', '.'], "-"));
            fs::create_dir_all(&transcripts).unwrap();
            fs::write(transcripts.join(format!("{SID}.jsonl")), "{}\n").unwrap();
            fs::write(cfg.join(".claude.json"), json!({"projects": {work.to_string_lossy(): {"hasTrustDialogAccepted": true}}}).to_string()).unwrap();
            for seat in ["cl", "old"] {
                let rec = json!({"seat": seat, "harness": "claude-native", "pane_host": "double", "handle": format!("pane-{seat}"), "worktree": work.to_string_lossy(),
                                 "config_home": cfg.to_string_lossy(), "session": SID, "session_pid": OLD_PID, "session_pid_identity": "proc:50"});
                fs::write(global.join(format!("fleetd-front/seats/{seat}.json")), serde_json::to_vec(&rec).unwrap()).unwrap();
            }
            // Both last live six days ago: `cl` read live before the cut (a long outage), `old` only carried by that set.
            let live_dir = global.join(".state").join("resume-live-set");
            fs::create_dir_all(&live_dir).unwrap();
            fs::write(live_dir.join("before-the-cut.json"), json!({"seats": {
                "cl": {"session": SID, "via": "live", "last_live": six_days_ago},
                "old": {"session": SID, "via": "carried", "last_live": six_days_ago},
            }}).to_string()).unwrap();
            let mut rows = Vec::new();
            for (i, seat) in ["cl", "old"].into_iter().enumerate() {
                let pid = 901 + i as i32;
                let dir = env.root.join("proc").join(pid.to_string());
                fs::create_dir_all(&dir).unwrap();
                let mut stat = vec!["S".to_owned(), "1".to_owned()];
                stat.extend((0..17).map(|_| "0".to_owned()));
                stat.extend(["77".to_owned(), "0".to_owned(), "0".to_owned()]);
                fs::write(dir.join("stat"), format!("{pid} (claude) {}", stat.join(" "))).unwrap();
                rows.push((seat.to_owned(), Row {
                    pid, ppid: LEADER, starttime: 77, comm: "claude".into(), kind: Kind::Anthropic, cli: "claude",
                    seat: Some(seat.into()), home: None, session: Some(SID.into()), session_via: None, attribution: "env", family_env: None, session_shared: false, harness_pid: None,
                    cwd: None, pane: Some("pane-new".into()), leader: Some(LEADER), parent_pid: None, headless: false, child: false,
                }));
            }
            let seen = env.host.seen.clone();
            env.duty.census_fn = Some(Arc::new(move |_| {
                let started: Vec<String> = seen.lock().unwrap().starts.iter().map(|s| s.seat.clone()).collect();
                let mut census = Census::default();
                for (seat, row) in rows.iter().filter(|(s, _)| started.contains(s)) {
                    census.rows.push(row.clone());
                    census.by_seat.insert(seat.clone(), vec![row.pid]);
                }
                census
            }));
            let said = if pass == "tick" {
                let members: Vec<String> = ["cl", "old"].iter().map(|s| (*s).to_owned()).collect();
                let cfgp = crate::wake::boot::PassConfig { btime: Some(now), now, resume_tries_per_boot: 2, reattach_orphans: false, held: false, has_drain_manifest: false };
                let mut hooks = crate::waketick::tick_hooks(&env.duty, &members);
                let rows = crate::waketick::boot_acts(&env.duty, "boot-after-the-cut", &cfgp, &members, &mut hooks).unwrap_or_else(|why| panic!("{why}")).rows;
                let old = rows.iter().find(|r| r.seat == "old").unwrap();
                assert_eq!(old.action, crate::wake::boot::Action::Skip, "{rows:?}");
                format!("old: {:?} - {}", old.action, old.why)
            } else {
                let (rc, text) = env.seat(&["supervise", "--boot", "--apply"]);
                assert_eq!(rc, 0, "{text}");
                text
            };
            let started: Vec<String> = env.host.seen.lock().unwrap().starts.iter().map(|s| s.seat.clone()).collect();
            assert_eq!(started, vec!["cl".to_owned()], "{pass}: only the member read live comes back: {said}");
            let line = said.lines().find(|l| l.starts_with("old: ")).unwrap_or_else(|| panic!("{pass}: no line for old: {said}"));
            assert!(line.starts_with("old: Skip - ") && line.contains(&format!("carried forward, last live {six_days_ago}, past seats.live_set_carry_s (86400 s)")),
                    "{pass}: the stale member is listed as skipped with why: {line}");
        }
    }

    /// The HAND boot pass obeys `seats.reattach_orphans` as that setting's own shipped doc says it does: the doc names
    /// "`fleet seat rebind --apply`, the boot pass and the live-set look". The waker's once-a-boot pass reads the setting
    /// (waketick.rs Settings::read); the hand pass hardcoded `false` into its PassConfig, so the setting moved nothing:
    /// an operator who turned it off still had the hand pass rebind after its resumes, and one who turned it on never got
    /// it. The hand pass reads the same key the waker does, default true as the catalog ships it.
    #[test]
    fn the_hand_boot_pass_reads_seats_reattach_orphans_the_way_the_waker_pass_does() {
        // The pass config is what the two passes hand the same `boot_acts`; pin its reattach_orphans to the setting.
        for (tag, off) in [("off", true), ("on", false)] {
            let env = Env::new(&format!("hand-boot-reattach-{tag}"), "", false, true, json!({"seats.reattach_orphans": !off}));
            let smap = super::settings::read_settings_map(&env.duty.global_dir).expect("the fixture's settings map reads");
            let want = smap.get("seats.reattach_orphans").and_then(Value::as_bool).unwrap_or(true);
            assert_eq!(want, !off, "{tag}: the fixture did not carry the setting it set");
            let got = super::lifecycle::boot_pass_reattach_orphans(&env.duty.global_dir);
            assert_eq!(got, want, "{tag}: the hand pass's reattach_orphans is not the setting");
        }
    }

    #[test]
    fn drain_resume_refuses_a_plain_or_unreadable_rest_before_start() {
        let env = stopped("drain-held");
        env.duty.rest_mark("me", "hub swap", "lead", "owner", None, 100.0).unwrap();
        let (rc, text) = env.seat(&["resume", "me", "--no-first-turn"]);
        assert_eq!(rc, 1, "{text}");
        assert!(text.contains("fleet seat rest me --end"), "{text}");
        let path = crate::lifecycle::rest_path(env.duty.global(), "me");
        fs::write(path, "{").unwrap();
        let (rc, text) = env.seat(&["resume", "me", "--no-first-turn"]);
        assert_eq!(rc, 1, "{text}");
        assert!(text.contains("rest") && env.host.seen.lock().unwrap().starts.is_empty(), "{text}");
    }

    #[test]
    fn drain_resume_does_not_overwrite_a_concurrent_launch_or_claim_success() {
        let mut env = stopped("drain-conflict");
        let seen = env.host.seen.clone();
        let register = env.duty.register();
        env.duty.census_fn = Some(Arc::new(move |_| {
            if !seen.lock().unwrap().starts.is_empty() {
                register.update_map("me", |rec| { rec.insert("handle".into(), json!("other")); true }).unwrap();
            }
            Census::default()
        }));
        let (rc, text) = env.seat(&["resume", "me", "--no-first-turn"]);
        assert_eq!(rc, 1, "{text}");
        assert!(text.contains("started handle=pane-new") && text.contains("do not start again"), "{text}");
        assert_eq!(env.duty.register().get_map("me").unwrap().unwrap()["handle"], "other");
    }

    #[test]
    fn drain_resume_refreshes_launch_and_binds_only_a_proven_process() {
        for visible in [false, true] {
            let mut env = Env::new("drain-bind", "", false, true, json!({}));
            env.duty.register().update_map("me", |rec| {
                rec.insert("session_pid".into(), json!(OLD_PID));
                rec.insert("session_pid_identity".into(), json!("proc:50"));
                rec.insert("started_at".into(), json!(10));
                rec.insert("extra".into(), json!("preserved"));
                true
            }).unwrap();
            let mut next = env.duty.walk_census();
            let pid = OLD_PID + 1;
            fs::rename(&env.host.old_proc, env.duty.proc_root().join(pid.to_string())).unwrap();
            next.rows[0].pid = pid;
            next.rows[0].pane = Some("pane-new".into());
            next.by_seat.insert("me".into(), vec![pid]);
            let seen = env.host.seen.clone();
            env.duty.census_fn = Some(Arc::new(move |_| {
                if visible && !seen.lock().unwrap().starts.is_empty() { next.clone() } else { Census::default() }
            }));
            let (rc, text) = env.seat(&["resume", "me", "--no-first-turn"]);
            assert_eq!(rc, 0, "{text}");
            let rec = env.duty.register().get_map("me").unwrap().unwrap();
            assert_eq!(rec["handle"], "pane-new");
            assert!(rec["started_at"].as_f64().unwrap() > 10.0);
            assert_eq!(rec["extra"], "preserved");
            assert_eq!(rec["session_pid"], if visible { json!(pid) } else { Value::Null });
            assert_eq!(rec["session_pid_identity"], if visible { json!("proc:50") } else { Value::Null });
        }
    }

    /// Owner 12-08 1:56pm PT: "expand and contract fleet size based on available agents with ease at will". `fleet seat
    /// close` rests the seat with the reason, records its pane and session on that rest and closes its pane through the
    /// seat's own host; `fleet seat resume` comes back on the recorded session (here the seat record has lost it, so the
    /// close's record is the only source) and ends the rest.
    #[test]
    fn close_then_resume_round_trips_a_seat_on_its_recorded_session() {
        use crate::wake::{read::rest_record, rest, Reader};
        let env = Env::new("close-resume", "", false, true, json!({}));
        let global = env.root.join("_global");
        let path = env.root.join("_global/fleetd-front/seats/me.json");
        let edit = |f: &dyn Fn(&mut Map<String, Value>)| {
            let mut doc: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            f(doc.as_object_mut().unwrap());
            fs::write(&path, serde_json::to_vec(&doc).unwrap()).unwrap();
        };
        // 12-08: two seats had no session recorded. The live process names it in <config home>/sessions/<pid>.json.
        let cfg = env.root.join("cfg");
        fs::create_dir_all(cfg.join("sessions")).unwrap();
        fs::write(cfg.join(format!("sessions/{OLD_PID}.json")), json!({"pid": OLD_PID, "sessionId": SID}).to_string()).unwrap();
        edit(&|m| { m.remove("session"); m.insert("config_home".into(), json!(cfg.to_string_lossy())); });
        // A resume beside the live process is refused: no second copy of the seat starts.
        let (rc, text) = env.seat(&["resume", "me", "--resume", SID, "--no-first-turn"]);
        assert_eq!(rc, 1, "{text}");
        assert!(text.contains("already live") && !env.events().iter().any(|e| e.starts_with("start")), "{text} {:?}", env.events());
        let (rc, text) = env.seat(&["close", "me"]);
        assert_eq!(rc, 2, "a close names its reason: {text}");
        let (rc, text) = env.seat(&["close", "me", "--because", "owner set it down", "--force"]);
        let ev = env.events();
        assert_eq!(rc, 0, "{text} {ev:?}");
        assert!(ev.iter().any(|e| e == "stop pane-1") && !ev.iter().any(|e| e.starts_with("start")), "the close ends its pane through its own host and starts nothing: {ev:?}");
        assert!(!env.old_alive(), "the pane's process is gone");
        let doc: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(doc["session"].as_str(), Some(SID), "the close wrote the live process's session onto the record: {doc}");
        let Reader::Read(held) = rest_record(&global, "me") else { panic!("the close wrote no rest record") };
        assert!(!rest::over(&held, 0.0) && held.because == "owner set it down", "{held:?}");
        let closed = held.rest.get(rest::CLOSED).cloned().unwrap_or_default();
        assert_eq!((closed["pane"].as_str(), closed["session"].as_str(), closed["pane_host"].as_str()), (Some("pane-1"), Some(SID), Some("double")), "{closed}");
        assert!(text.contains(&format!("fleet seat resume me` brings it back on session {SID}")), "{text}");
        // The process is gone from the census; the record loses its session again, so the close's record is the only source.
        { let mut c = env.census.lock().unwrap(); c.by_seat.clear(); c.rows.clear(); }
        edit(&|m| { m.remove("session"); m.remove("config_home"); });
        let (rc, text) = env.seat(&["resume", "me", "--no-first-turn"]);
        let ev = env.events();
        assert_eq!(rc, 0, "{text} {ev:?}");
        assert_eq!(ev.iter().filter(|e| e.starts_with("start")).count(), 1, "{ev:?}");
        assert!(text.contains("started handle=pane-new") && text.contains("its rest ended"), "{text}");
        assert!(matches!(rest_record(&global, "me"), Reader::Read(r) if r.ended.is_some()), "the resume ended the close's rest");
    }

    /// A process that outlives its closed pane is refused naming its pid (gen3 `_stop_pane`: "process N of S did not end").
    #[test]
    fn stop_refuses_naming_a_process_that_outlives_its_closed_pane() {
        let env = Env::new("stop-stuck", "", false, false, json!({}));
        let (rc, text) = env.words(&["seat", "stop", "me"]);
        assert_eq!(rc, 1, "{text}");
        assert!(text.contains("pid 888"), "{text}");
        assert!(env.old_alive());
    }

    /// GUARD (1): a live old process ends before the new one starts: Escape, then the exit, then the start, and the old
    /// process is gone by the time the host is asked to start (main typed nothing and started beside it).
    /// A Claude seat's live switch (owner: "a live fold using /resume"): the fold is placed, then `/resume <fold>` and the
    /// first turn are typed into the seat's own pane. Nothing is ended or started, even with a background shell running:
    /// the process stays, and its work reports into the new session, so no keeper is made.
    #[test]
    fn a_claude_seats_switch_types_resume_into_its_own_pane_and_ends_nothing() {
        use std::os::unix::fs::PermissionsExt;
        let mut env = Env::new("switch-in-place", "", true, false, json!({}));
        let global = env.root.join("_global");
        let home = env.root.join("cfg");
        let project = home.join("projects").join("-w");
        fs::create_dir_all(&project).unwrap();
        let lines = [
            json!({"type":"user","uuid":"u1","sessionId":SID,"cwd":"/w","version":"2.0","timestamp":"2026-12-06T07:00:00.000Z","origin":{"kind":"human"},"message":{"role":"user","content":"the first ask"}}),
            json!({"type":"assistant","uuid":"a1","sessionId":SID,"parentUuid":"u1","timestamp":"2026-12-06T07:00:01.000Z","message":{"role":"assistant","content":[{"type":"text","text":"an answer long enough to be kept as an assistant text reply in the fold"}]}}),
            // A background shell still running: a /resume keeps it (no keeper).
            json!({"type":"assistant","uuid":"a2","sessionId":SID,"parentUuid":"a1","timestamp":"2026-12-06T07:00:02.000Z","message":{"role":"assistant","content":[{"type":"tool_use","id":"toolu_bg","name":"Bash","input":{"command":"sleep 600","description":"a long build"}}]}}),
            json!({"type":"user","uuid":"u2","sessionId":SID,"parentUuid":"a2","timestamp":"2026-12-06T07:00:03.000Z","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_bg","content":"ok"}]},"toolUseResult":{"backgroundTaskId":"bg1"}}),
        ];
        fs::write(project.join(format!("{SID}.jsonl")), lines.iter().map(|l| format!("{l}\n")).collect::<String>()).unwrap();
        // A stand-in cv (tests/duty2_fold_place.rs): `rewind FOLD ... --to NEW --out DIR` restamps every record to NEW.
        let cv = env.root.join("bin/cv");
        fs::create_dir_all(cv.parent().unwrap()).unwrap();
        fs::write(&cv, "#!/bin/sh\n[ \"$1\" = rewind ] || exit 2\nsed -e 's/\"sessionId\":\"[^\"]*\"/\"sessionId\":\"'\"$7\"'\"/g' \"$2\" > \"$9/$7.jsonl\" || exit 1\nprintf '{}\\n'\n").unwrap();
        fs::set_permissions(&cv, fs::Permissions::from_mode(0o755)).unwrap();
        let mut settings: Value = serde_json::from_slice(&fs::read(global.join("settings.json")).unwrap()).unwrap();
        settings["sessions.cv_exe"] = json!(cv.to_string_lossy());
        settings["fleetd.stat_racy_s"] = json!(0);
        fs::write(global.join("settings.json"), settings.to_string()).unwrap();
        let path = global.join("fleetd-front/seats/me.json");
        let mut seat: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        seat["harness"] = json!("claude-native");
        seat["cli"] = json!("claude");
        seat["config_home"] = json!(home.to_string_lossy());
        fs::write(&path, seat.to_string()).unwrap();
        env.duty.fold_runner = Some(Arc::new(|job: &Value, _: &crate::foldjob::Limits| crate::foldchild::answer_for(job.clone())));

        let (rc, text) = env.seat(&["fold", "me", "--switch"]);
        let ev = env.events();
        assert_eq!(rc, 0, "{text} {ev:?}");
        let record = crate::foldswitch::read(&global, "me").expect("the switch is recorded");
        assert_eq!((record["outcome"].as_str(), record["keeper_session"].as_str()), (Some("in-place"), None), "{record:?}");
        assert!(!crate::foldswitch::active(Some(&record)), "a resumed seat leaves no keeper");
        let new = record["lead_session"].as_str().expect("the fold's session").to_owned();
        assert_ne!(new, SID);
        // The fold is called by its seat before it is resumed: a `/rename` typed behind a `/resume` that waits on a turn runs
        // at once, on the old conversation (measured on 2.1.348).
        let fold = fs::read_to_string(project.join(format!("{new}.jsonl"))).expect("the fold is placed beside its source");
        let rows: Vec<Value> = fold.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        let last = |kind: &str| rows.iter().rfind(|r| r["type"] == kind).cloned().unwrap_or_default();
        assert_eq!(last("custom-title"), json!({"type": "custom-title", "customTitle": "me", "sessionId": new}));
        assert_eq!(last("agent-name"), json!({"type": "agent-name", "agentName": "me", "sessionId": new}));
        let resume = index(&ev, &format!("send \"/resume {new}\" enter=true")).unwrap_or_else(|| panic!("/resume <fold> was not typed: {ev:?}"));
        let first = index(&ev, "send \"[fleet switch] You were moved onto").unwrap_or_else(|| panic!("no first turn was typed: {ev:?}"));
        assert!(resume < first, "the resume, then the first turn: {ev:?}");
        assert!(!ev.iter().any(|e| e.contains("/exit") || e.starts_with("start") || e.starts_with("stop")), "nothing is ended or started: {ev:?}");
        assert!(env.old_alive(), "the seat's process still runs");
        assert!(text.contains("1 background call(s) keep running") && text.contains(&format!("fleet seat where me` names session {new}")), "{text}");
    }

    /// `fleet seat fold <seat> --from-session <id>` (crate::foldcarry): the earlier conversation is read through cv in a fold
    /// job and one line naming its carry file is typed into the seat's own pane; nothing is resumed, ended or started.
    #[test]
    fn a_carry_types_one_line_naming_its_carry_file_into_the_seats_pane() {
        use std::os::unix::fs::PermissionsExt;
        const PREV: &str = "22222222-2222-4222-8222-222222222222";
        let env = Env::new("carry-typed", "", true, false, json!({}));
        let global = env.root.join("_global");
        let cv = env.root.join("bin/cv");
        fs::create_dir_all(cv.parent().unwrap()).unwrap();
        fs::write(&cv, format!("#!/bin/sh\n[ \"$1 $2 $3\" = \"distill --frozen {PREV}\" ] || exit 3\nprintf '## 0. Hand-off\\nHANDOFF\\n\\n## 3. Timeline\\nNEWEST\\n'\n")).unwrap();
        fs::set_permissions(&cv, fs::Permissions::from_mode(0o755)).unwrap();
        let mut settings: Value = serde_json::from_slice(&fs::read(global.join("settings.json")).unwrap()).unwrap();
        settings["sessions.cv_exe"] = json!(cv.to_string_lossy());
        fs::write(global.join("settings.json"), settings.to_string()).unwrap();

        let (rc, text) = env.seat(&["fold", "me", "--from-session", PREV]);
        assert_eq!(rc, 0, "{text}");
        let ev = env.events();
        let typed: Vec<&String> = ev.iter().filter(|e| e.contains("[fleet carry] Your earlier conversation")).collect();
        assert_eq!(typed.len(), 1, "one line, typed once: {ev:?}");
        assert!(typed[0].contains(&format!("carry-{PREV}.md")), "{typed:?}");
        assert!(!ev.iter().any(|e| e.contains("/resume") || e.contains("/exit") || e.starts_with("start") || e.starts_with("stop")), "nothing is resumed, ended or started: {ev:?}");
        assert!(env.old_alive() && text.contains("typed:"), "{text}");
    }


    #[test]
    fn relaunch_now_ends_the_old_process_before_it_starts_the_new_one() {
        let env = Env::new("now-live", "", true, false, json!({}));
        let (rc, text) = env.relaunch(&["--now", "stale tree"]);
        let ev = env.events();
        assert_eq!(rc, 0, "{text} {ev:?}");
        let escape = index(&ev, "send \"\\u{1b}\"").unwrap_or_else(|| panic!("no Escape was typed: {ev:?}"));
        let exit = index(&ev, "send \"/exit\" enter=true").unwrap_or_else(|| panic!("no exit was typed: {ev:?}"));
        let start = index(&ev, "start").unwrap_or_else(|| panic!("nothing was started: {ev:?}"));
        assert!(escape < exit && exit < start, "Escape, exit, then start: {ev:?}");
        assert_eq!(ev[start], "start old_alive=false", "the old process must be gone before the start: {ev:?}");
        assert_eq!(ev.iter().filter(|e| e.starts_with("start")).count(), 1, "{ev:?}");
        assert!(!ev.iter().any(|e| e.contains("\\u{15}")), "Ctrl+U is never typed: {ev:?}");
    }

    /// A WRITE ANSWERS BEFORE ITS HANDLER DEADLINE (12-12 18:50Z, meta 9443fef4: `fleet seat relaunch fleet-rebuild-qwen --now`
    /// answered `handler_deadline`, "its outcome may be unknown", while the seat came back). A `--now` whose old process
    /// outlives the call's deadline answers before it, naming what it started, the pid it waits on and where its outcome
    /// goes; the stop and start run on, the seat starts once its old process has ended, and the outcome is in its relaunch
    /// log. A second relaunch asked while the first runs is refused with nothing typed.
    #[test]
    fn relaunch_now_answers_before_its_deadline_and_starts_the_seat_after() {
        let env = Env::new("bydeadline", "", false, false, json!({"seats.relaunch_now_exit_s": 30}));
        let old = env.host.old_proc.clone();
        let ender = std::thread::spawn(move || { std::thread::sleep(Duration::from_millis(1500)); let _ = fs::remove_dir_all(old); });
        let asked = Instant::now();
        let (rc, text) = env.words_by(&["seat", "relaunch", "me", "--now", "slow stop"], None, Duration::from_secs(1));
        let took = asked.elapsed();
        assert!(took < Duration::from_secs(1), "answered past its 1s deadline ({took:?}): {text}");
        assert_eq!(rc, 0, "{text}");
        assert!(text.contains("relaunch started") && text.contains(&format!("pid {OLD_PID}")) && text.contains("me.relaunch.log"), "{text}");
        assert!(!env.events().iter().any(|e| e.starts_with("start")), "a start before the old process ended: {:?}", env.events());
        let typed = env.events().len();
        let (rc2, again) = env.relaunch(&["--now", "twice"]);
        assert_eq!(rc2, 1, "{again}");
        assert!(again.contains("still running") && again.contains("lead at"), "{again}");
        assert_eq!(env.events().len(), typed, "the second relaunch typed into the pane: {:?}", env.events());
        ender.join().unwrap();
        let log_path = env.root.join("_global/fleetd-front/seats/me.relaunch.log");
        let until = Instant::now() + Duration::from_secs(20);
        let mut log = String::new();
        while Instant::now() < until && !log.contains("relaunched now onto pane-new") {
            std::thread::sleep(Duration::from_millis(50));
            log = fs::read_to_string(&log_path).unwrap_or_default();
        }
        assert!(log.contains("still running when its answer was due") && log.contains("relaunched now onto pane-new"), "{log}");
        assert_eq!(env.events().iter().filter(|e| e.starts_with("start")).collect::<Vec<_>>(), ["start old_alive=false"], "{:?}", env.events());
        let until = Instant::now() + Duration::from_secs(5);
        while Instant::now() < until && !log.contains("ended after its request was answered") {
            std::thread::sleep(Duration::from_millis(50));
            log = fs::read_to_string(&log_path).unwrap_or_default();
        }
        assert!(log.contains("fleet seat relaunch: ended after its request was answered: rc 0"), "{log}");
        assert!(env.duty.relaunching.lock().unwrap().is_empty(), "the seat stays held after its relaunch ended");
    }

    /// GUARD (2): a box holding a person's draft is waited out for `seats.relaunch_draft_wait_s`, then refused naming
    /// the draft; no Escape, no exit, no Ctrl+U, no start, the draft left exactly as it was and the old process running.
    #[test]
    fn relaunch_now_refuses_a_held_draft_after_the_wait_and_types_nothing_over_it() {
        let env = Env::new("now-draft", DRAFT, true, false, json!({}));
        let (rc, text) = env.relaunch(&["--now"]);
        let ev = env.events();
        assert_eq!(rc, 1, "{text} {ev:?}");
        assert!(text.contains(DRAFT) && text.contains("seats.relaunch_draft_wait_s"), "the refusal names the draft and its bound: {text}");
        assert!(index(&ev, "send \"\\u{1b}\"").is_none(), "no Escape: {ev:?}");
        assert!(!ev.iter().any(|e| e.contains("/exit")), "no exit: {ev:?}");
        assert!(!ev.iter().any(|e| e.contains("\\u{15}")), "no Ctrl+U: {ev:?}");
        assert!(index(&ev, "start").is_none() && index(&ev, "stop").is_none(), "nothing stopped or started: {ev:?}");
        assert_eq!(env.draft(), DRAFT, "the draft is left exactly as it was: {ev:?}");
        assert!(env.old_alive(), "the old process still runs");
    }

    /// GUARD (3): an empty box relaunches normally (the control for (2)).
    #[test]
    fn relaunch_now_with_an_empty_box_relaunches_normally() {
        let env = Env::new("now-empty", "", true, false, json!({"seats.relaunch_draft_wait_s": 120}));
        let began = Instant::now();
        let (rc, text) = env.relaunch(&["--now"]);
        assert_eq!(rc, 0, "{text} {:?}", env.events());
        assert!(began.elapsed() < Duration::from_secs(30), "an empty box is not waited on");
        assert!(text.contains("relaunched now"), "{text}");
        assert!(env.events().contains(&"start old_alive=false".to_owned()), "{:?}", env.events());
    }

    /// A process that does not end within `seats.relaunch_now_exit_s` is refused naming its pid; nothing is started.
    #[test]
    fn relaunch_now_refuses_naming_the_pid_when_the_old_process_will_not_exit() {
        let env = Env::new("now-stuck", "", false, false, json!({}));
        let (rc, text) = env.relaunch(&["--now"]);
        let ev = env.events();
        assert_eq!(rc, 1, "{text} {ev:?}");
        assert!(text.contains(&format!("pid {OLD_PID}")) && text.contains("seats.relaunch_now_exit_s"), "{text}");
        assert!(index(&ev, "start").is_none(), "never a second process: {ev:?}");
    }

    /// `--no-drain` closes the old pane first and starts only once its process is gone.
    #[test]
    fn relaunch_no_drain_closes_the_old_pane_before_it_starts() {
        let env = Env::new("nodrain", "", false, true, json!({}));
        let (rc, text) = env.relaunch(&["--no-drain"]);
        let ev = env.events();
        assert_eq!(rc, 0, "{text} {ev:?}");
        let stop = index(&ev, "stop pane-1").unwrap_or_else(|| panic!("the old pane was not closed: {ev:?}"));
        let start = index(&ev, "start").unwrap_or_else(|| panic!("nothing was started: {ev:?}"));
        assert!(stop < start && ev[start] == "start old_alive=false", "{ev:?}");
    }

    /// 12-16: a seat's folder had been removed. The relaunch said it had replaced the seat, and the pane stood at a bare shell:
    /// its `cd` had failed. A seat whose folder is gone is refused by name before anything stops, in a plan too; a folder
    /// named with --cwd, or the recorded one made again, starts (a spawn: launch_smoke_tests).
    #[test]
    fn a_seat_whose_folder_is_gone_is_not_stopped_and_gets_no_pane() {
        let env = Env::new("folder-gone", "", false, true, json!({}));
        let work = env.root.join("repo");
        fs::remove_dir(&work).unwrap();
        for (what, (rc, text)) in [
            ("plan", env.relaunch(&["--dry-run"])), ("relaunch", env.relaunch(&["--no-drain"])),
            ("--cwd", env.relaunch(&["--no-drain", "--cwd", work.join("other").to_str().unwrap()])),
        ] {
            assert_eq!(rc, 1, "{what}: {text}");
            for word in [work.to_str().unwrap(), "is not there", "git worktree add", "--cwd"] {
                assert!(text.contains(word), "{what}: the refusal must say {word}: {text}");
            }
        }
        assert!(env.events().is_empty(), "nothing was stopped or started: {:?}", env.events());

        fs::create_dir(&work).unwrap();
        let (rc, text) = env.relaunch(&["--no-drain"]);
        assert_eq!(rc, 0, "{text}");
        assert!(index(&env.events(), "start").is_some(), "{:?}", env.events());
    }

    /// The owner's pane folder and the real walk, entirely inside this fixture's temp estate.
    fn placing(tag: &str, folders: &[&str], project: &str) -> Env {
        let env = Env::new(tag, "", false, true, json!({}));
        let home = env.root.join("user").to_string_lossy().into_owned();
        let settings_path = env.root.join("_global/settings.json");
        let mut settings: Value = serde_json::from_slice(&fs::read(&settings_path).unwrap()).unwrap();
        settings["seats.pane_project_folders"] = json!(folders.iter().map(|s| s.replace("/home/u", &home)).collect::<Vec<_>>());
        settings["seats.orca_place_order"] = json!(["home", "folder"]);
        settings["seats.orca_pane_folder"] = json!(env.root.join("user/.fleet/orca-panes"));
        fs::write(settings_path, serde_json::to_vec(&settings).unwrap()).unwrap();
        let path = env.root.join("_global/fleetd-front/seats/me.json");
        let mut doc: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        doc["project"] = json!(project);
        doc["worktree_id"] = json!("repo-1::/home/u/dev/fleet-wt/seats/me");
        fs::write(&path, serde_json::to_vec(&doc).unwrap()).unwrap();
        env.host.seen.lock().unwrap().walk = Some(env.root.join("_global"));
        { let mut c = env.census.lock().unwrap(); c.by_seat.clear(); c.rows.clear(); }
        env
    }

    /// Where each start the host was handed is filed (`place`), and the folder its pane enters (`cwd`).
    fn filings(env: &Env) -> Vec<(Option<String>, String)> {
        env.host.seen.lock().unwrap().starts.iter().map(|s| (s.place.clone(), s.cwd.clone())).collect()
    }

    /// 12-09: fleet-codex (project fleet) and fleet-rebuild-neon (project fleet-rebuild) came back filed by their cwd under
    /// the gen3 checkout's Orca project, not under ~/.fleet/orca-panes, where `seats.pane_project_folders` files both
    /// projects (the resident that relaunched them built its start with no folder). A start and a relaunch each ask the
    /// pane host's placement walk (gen3 verbs.py `_placed`, :3044) with the project's pane folder (gen3 identity.py
    /// `pane_folder`, :163) and the record's host worktree; the pane is filed under the project folder and enters the
    /// seat's own folder, so the writer keeps its worktree.
    #[test]
    fn start_and_relaunch_file_a_project_pane_under_its_project_folder() {
        let env = placing("pane-folder", &["fleet-rebuild=/home/u/.fleet/orca-panes", "fleet=/home/u/.fleet/orca-panes"], "fleet");
        let work = env.root.join("repo").to_string_lossy().into_owned();
        let (rc, text) = env.seat(&["resume", "me", "--no-first-turn"]);
        assert_eq!(rc, 0, "{text} {:?}", env.events());
        let (rc, text) = env.relaunch(&[]);
        assert_eq!(rc, 0, "{text} {:?}", env.events());
        let panes = Some(env.root.join("user/.fleet/orca-panes").to_string_lossy().into_owned());
        assert_eq!(filings(&env), vec![(panes.clone(), work.clone()), (panes.clone(), work)], "the start, then the relaunch");
        let asked = env.host.seen.lock().unwrap().asked.clone();
        let recorded = Some("repo-1::/home/u/dev/fleet-wt/seats/me".to_owned());
        assert_eq!(asked, vec![(panes.clone(), None, recorded.clone()), (panes, None, recorded)],
            "each asks the host's walk with its project folder and its recorded host worktree");
    }

    /// A start is filed where the walk proves, never by a folder the walk would refuse: a project that names no pane folder,
    /// and one whose folder is no checkout and not the host's pane folder (Orca would watch every folder under it, 11-16),
    /// both go to `seats.orca_pane_folder` by the `folder` rung, never under their cwd or the bare folder (gen3 `place`).
    #[test]
    fn a_start_is_filed_by_the_place_order_not_by_its_cwd_or_an_unproven_folder() {
        for (tag, project) in [("no-word", "proj-a"), ("bare-folder", "proj-b")] {
            let env = placing(tag, &["fleet=/home/u/.fleet/orca-panes", "proj-b=/home/u/dev/proj-b-none"], project);
            let (rc, text) = env.seat(&["resume", "me", "--no-first-turn"]);
            assert_eq!(rc, 0, "{project}: {text} {:?}", env.events());
            let work = env.root.join("repo").to_string_lossy().into_owned();
            assert_eq!(filings(&env), vec![(Some(env.root.join("user/.fleet/orca-panes").to_string_lossy().into_owned()), work)], "{project}");
        }
    }

    /// 12-09 07:50Z: a `--now` relaunch whose host cannot place the new pane refuses BEFORE it touches the old one: no
    /// Escape, no exit, no stop, no start, and the old process still runs (main ended it first, then the create was refused).
    #[test]
    fn relaunch_now_refuses_before_stopping_when_the_host_cannot_place_the_new_pane() {
        let env = Env::new("noplace", "", true, true, json!({}));
        env.host.seen.lock().unwrap().refuse_place = true;
        let (rc, text) = env.relaunch(&["--now", "stale tree"]);
        let ev = env.events();
        assert_eq!(rc, 1, "{text} {ev:?}");
        assert!(text.contains("cannot place a new pane") && text.contains("selector_not_found") && text.contains("nothing was typed, stopped or started"), "{text}");
        assert!(ev.is_empty(), "nothing typed, stopped or started: {ev:?}");
        assert!(env.old_alive(), "the old process still runs");
    }

    /// A real adapter refusal, not a synthetic PaneHost::place error, must stop both destructive arms.
    #[test]
    fn relaunch_proof_refusal_stops_before_the_old_pane_is_touched() {
        for flags in [&["--now", "proof refusal"][..], &["--no-drain"][..]] {
            let env = Env::new("proof-refusal", "", true, true, json!({"seats.orca_place_order": ["cwd", "folder"]}));
            fs::create_dir_all(env.root.join("repo/.git")).unwrap();
            let proof = Arc::new(ProofRunner { refusal: Some("permission_denied"), ..ProofRunner::default() });
            {
                let mut seen = env.host.seen.lock().unwrap();
                seen.walk = Some(env.root.join("_global"));
                seen.proof = Some(proof.clone());
            }
            let (rc, text) = env.relaunch(flags);
            assert_eq!(rc, 1, "proof refusal must reach the product relaunch door: {text}; events={:?}", env.events());
            assert!(text.contains("permission_denied") && text.contains("nothing was typed, stopped or started"), "{text}");
            assert!(env.events().is_empty(), "refusal must precede Escape, exit, close and start: {:?}", env.events());
            assert!(env.old_alive(), "the fixture's old process must survive");
            assert_eq!(proof.calls.lock().unwrap().len(), 1, "exactly one real candidate, no fallback on non-selector refusal");
            println!("relaunch receipt: {flags:?}; one permission_denied proof; zero destructive events; old fixture process present");
        }
    }

    /// 12-09: a vendor-CLI seat's relaunch carries the seat's identity as every start does (fleet-rebuild-neon came back
    /// from `fleet seat relaunch` with an empty env: no name, key, socket or fleet home).
    #[test]
    fn relaunch_of_a_vendor_seat_carries_its_name_key_socket_and_home() {
        let env = Env::new("vendor-env", "", true, true, json!({}));
        let keys = env.root.join("_global/keys");
        fs::create_dir_all(&keys).unwrap();
        fs::write(keys.join("me.json"), "{}").unwrap();
        let (rc, text) = env.relaunch(&["--now", "--dry-run"]);
        assert_eq!(rc, 0, "{text}");
        for want in ["FLEET_CHAT_NAME=me", "FLEETD_SOCK=", "FLEET_HOME=", "FLEETD_KEY_FILE=", "FLEET_STATE_ROOT=", "FLEET_SEAT_HARNESS=vendor-cli"] {
            assert!(text.contains(want), "the vendor relaunch line carries {want}: {text}");
        }
        assert!(env.events().is_empty(), "a dry run types, stops and starts nothing: {:?}", env.events());
    }

    /// Ported from gen3 tests/fleetd/test_first_turn_families.py `test_a_resumed_vendor_start_carries_the_turn_after_its_resume_words`:
    /// a resumed vendor start carries the first turn after its resume words, inside its shell line (gen3 harnesses.py
    /// `_start_for`: `command += " " + quoted(tail + prompt)`, then `/bin/sh -c command`), never as the shell's $0.
    #[test]
    fn a_resumed_vendor_relaunch_carries_the_turn_after_its_resume_words_inside_its_shell_line() {
        let env = Env::new("vendor-turn", "", true, true, json!({}));
        let (rc, text) = env.relaunch(&["--now", "--dry-run", "--first-turn", "BACK-REARM"]);
        assert_eq!(rc, 0, "{text}");
        assert!(text.contains(&format!("devin -r {SID} -- BACK-REARM'")), "the turn rides the shell line after the resume words: {text}");
    }

    /// The seat's own hook record says its turn ended (IDLE: its turn end after its last call), as fleet's hooks write it.
    fn turn_ended(env: &Env) {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64();
        let dir = env.root.join("_global/.state/reflex-state").join(SID);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("counters.json"), json!({"call-at": now - 50.0, "turn-opened-at": now - 60.0, "turn-ended-at": now - 20.0}).to_string()).unwrap();
    }

    /// A turn of `me` starts while the relaunch prepares (its hooks write the open).
    fn a_turn_starts_meanwhile(env: &Env) {
        let dir = env.root.join("_global/.state/reflex-state").join(SID);
        env.host.seen.lock().unwrap().at_place = Some(Box::new(move || {
            let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64();
            fs::write(dir.join("counters.json"), json!({"call-at": now, "turn-opened-at": now, "turn-ended-at": now - 20.0, "opened": "meanwhile"}).to_string()).unwrap();
        }));
    }

    /// A turn that starts after a relaunch's first look is not cut: a move worth making only between turns asks again right
    /// before the stop. A move off a wall does not ask.
    #[test]
    fn a_turn_that_starts_before_the_stop_keeps_its_process_unless_the_move_is_off_a_wall() {
        let args = ["me", "--no-drain", "--no-first-turn"].map(str::to_owned);
        for (tag, between, starts) in [("turn-starts", true, true), ("turn-ended", true, false), ("off-a-wall", false, true)] {
            let env = Env::new(tag, "", false, true, json!({}));
            turn_ended(&env);
            if starts { a_turn_starts_meanwhile(&env); }
            let (ans, runs) = if between { env.duty.relaunch_between_turns_as_kernel("mover", &args) } else { env.duty.relaunch_as_kernel("mover", &args) };
            let said = ans.lines.iter().chain(&ans.notes).cloned().collect::<Vec<_>>().join("\n");
            let ev = env.events();
            if between && starts {
                assert_eq!((ans.rc, &ev, env.old_alive(), runs), (1, &vec![], true, Some(true)), "{tag}: {said}");
                assert!(said.contains("a turn started") && said.contains("nothing was typed, stopped or started"), "{tag}: {said}");
                let left = fs::read_dir(env.root.join("_global/fleetd-front/seats")).unwrap().flatten().any(|e| e.file_name().to_string_lossy().ends_with(".pending"));
                assert!(!left, "{tag}: a refused move leaves no relaunch to replay");
            } else {
                assert_eq!((ans.rc, &ev[..]), (0, &["stop pane-1".to_owned(), "start old_alive=false".to_owned()][..]), "{tag}: {said}");
            }
        }
    }

    #[test]
    fn the_last_stop_check_reads_past_a_hookless_seats_cached_quiet_pane() {
        use std::os::unix::fs::PermissionsExt;
        let env = Env::new("quiet-cache-at-stop", "", false, true, json!({"seats.pane_list_max_age_s": 300,
            "fleetd.request_spawn": false}));
        let global = env.root.join("_global");
        let (exe, listed) = (env.root.join("orca"), env.root.join("listed"));
        let screen = env.root.join("screen");
        fs::write(&screen, json!({"ok": true, "result": {"terminal": {"tail": ["busy"]}}}).to_string()).unwrap();
        fs::write(&exe, format!("#!/bin/sh\nif [ \"$2\" = list ]; then cat '{}'; else cat '{}'; fi\n", listed.display(), screen.display())).unwrap();
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o755)).unwrap();
        let settings = global.join("settings.json");
        let mut words: Value = serde_json::from_slice(&fs::read(&settings).unwrap()).unwrap();
        words["seats.orca_exe"] = json!(exe);
        words["seats.orca_user_data"] = json!(env.root.join("no-orca"));
        fs::write(&settings, words.to_string()).unwrap();
        env.duty.register().update_map("me", |record| { record.insert("pane_host".into(), json!("orca")); true }).unwrap();
        let write_list = move |age: f64| fs::write(&listed, json!({"ok": true, "result": {"terminals": [{"handle": "pane-1",
            "connected": true, "lastOutputAt": (crate::record::now_epoch() - age) * 1000.0}]}}).to_string()).unwrap();
        write_list(60.0);
        let (_, before) = env.duty.verdict("me").unwrap();
        assert_eq!(before.turn.as_word(), Some(crate::state::TURN_BETWEEN), "{:?}", before.details);
        env.host.seen.lock().unwrap().at_place = Some(Box::new(move || write_list(0.0)));
        let args = ["me", "--no-drain", "--no-first-turn"].map(str::to_owned);
        let (ans, _) = env.duty.relaunch_between_turns_as_kernel("mover", &args);
        assert_eq!((ans.rc, env.old_alive(), env.events()), (1, true, vec![]), "{:?} {:?}", ans.lines, ans.notes);
        assert!(ans.lines.iter().chain(&ans.notes).any(|l| l.contains("a turn started")), "{:?} {:?}", ans.lines, ans.notes);
    }

    /// The plain relaunch of a vendor seat stops it for the same reason, so it asks again at the same place.
    #[test]
    fn a_vendor_drain_types_nothing_into_a_turn_that_started_before_its_stop() {
        let env = Env::new("drain-race", "", true, false, json!({}));
        turn_ended(&env);
        a_turn_starts_meanwhile(&env);
        let (rc, text) = env.relaunch(&[]);
        assert_eq!((rc, env.events(), env.old_alive()), (1, vec![], true), "{text}");
        assert!(text.contains("a turn started"), "{text}");
    }

    /// 12-12 (local-ai 57180bf7): a plain relaunch of a live vendor seat mid-turn types nothing into the turn (no vendor CLI
    /// is measured to hold a typed exit to its turn end) and starts nothing beside it: it queues to the turn end.
    #[test]
    fn relaunch_drain_over_a_live_process_starts_nothing() {
        let env = Env::new("drain", "", true, true, json!({}));
        let (rc, text) = env.relaunch(&[]);
        let ev = env.events();
        assert_eq!(rc, 0, "{text} {ev:?}");
        assert!(text.contains("queued") && text.contains("nothing was typed") && text.contains("seats.relaunch_drain_s"), "{text}");
        assert!(ev.is_empty(), "nothing typed, stopped or started: {ev:?}");
        assert!(env.old_alive());
        let doc = crate::relaunchqueue::read(&env.root.join("_global/fleetd-front/seats"), "me").expect("the drain is queued");
        assert_eq!(doc.get(crate::relaunchqueue::TURN_END), Some(&json!(true)), "{doc:?}");
        assert!(crate::relaunchqueue::phrase(&doc).contains("nothing typed"), "{doc:?}");
    }

    /// Between turns the plain relaunch of a vendor seat ends it by its family's own exit (devin's `/exit`, its catalog row)
    /// and starts it, in that order, with no queue.
    #[test]
    fn relaunch_drain_of_a_vendor_seat_between_turns_types_its_family_exit_then_starts() {
        let env = Env::new("drain-idle", "", true, false, json!({}));
        turn_ended(&env);
        let (rc, text) = env.relaunch(&[]);
        let ev = env.events();
        assert_eq!(rc, 0, "{text} {ev:?}");
        assert!(text.contains("its turn had ended"), "{text}");
        let exit = index(&ev, "send \"/exit\" enter=true").unwrap_or_else(|| panic!("no exit was typed: {ev:?}"));
        let start = index(&ev, "start").unwrap_or_else(|| panic!("nothing was started: {ev:?}"));
        assert!(exit < start && ev[start] == "start old_alive=false", "{ev:?}");
        assert!(crate::relaunchqueue::read(&env.root.join("_global/fleetd-front/seats"), "me").is_none(), "no queue is left");
    }

    /// The queued drain fires at the turn end on the seat waker's look: mid-turn it waits, typing nothing; once the turn
    /// ended it types the family's exit and starts the seat.
    #[test]
    fn a_queued_vendor_drain_fires_on_the_wakers_look_once_its_turn_ends() {
        let env = Env::new("drain-fire", "", true, false, json!({}));
        let (rc, text) = env.relaunch(&[]);
        assert_eq!(rc, 0, "{text}");
        let said = env.duty.queued_relaunches_as_kernel();
        assert!(env.events().is_empty() && said.iter().any(|l| l.contains("its turn has not ended")), "{said:?} {:?}", env.events());
        turn_ended(&env);
        let said = env.duty.queued_relaunches_as_kernel();
        let ev = env.events();
        assert!(said.iter().any(|l| l.contains("fired at its turn end")), "{said:?} {ev:?}");
        let exit = index(&ev, "send \"/exit\" enter=true").unwrap_or_else(|| panic!("no exit was typed: {ev:?}"));
        assert!(index(&ev, "start").is_some_and(|s| exit < s), "{ev:?}");
        assert!(crate::relaunchqueue::read(&env.root.join("_global/fleetd-front/seats"), "me").is_none(), "the queue is done");
    }

    /// 12-12 14:13Z (fleet-rebuild-qwen): past `seats.relaunch_drain_s` the vendor drain removed its record while pi pid
    /// 4017808 ran on, so `fleet seat status` showed no queue and the relaunch read as done. Past the bound the drain stops
    /// nothing, STAYS QUEUED, and its status names the surviving pid; only a real restart (exit typed, old pid ended, new
    /// program started) clears it.
    #[test]
    fn a_queued_vendor_drain_past_its_bound_stays_queued_naming_its_surviving_pid_until_a_real_restart() {
        let env = Env::new("drain-bound", "", true, false, json!({"seats.relaunch_drain_s": 0}));
        let (rc, text) = env.relaunch(&[]);
        assert_eq!(rc, 0, "{text}");
        std::thread::sleep(Duration::from_millis(20));
        let said = env.duty.queued_relaunches_as_kernel();
        let pid = format!("pid {OLD_PID} still runs");
        assert!(said.iter().any(|l| l.contains(&pid) && l.contains("stays queued")), "{said:?}");
        assert!(!said.iter().any(|l| l.contains("gave up") || l.contains("fired")), "{said:?}");
        assert!(env.events().is_empty() && env.old_alive(), "nothing typed, stopped or started: {:?}", env.events());
        let records = env.root.join("_global/fleetd-front/seats");
        let doc = crate::relaunchqueue::read(&records, "me").expect("a drain whose pid survives stays queued");
        let status = crate::relaunchqueue::phrase(&doc);
        assert!(status.contains(&pid) && status.contains(&format!("pid {OLD_PID} runs")), "{status}");
        assert!(env.duty.queued_relaunches_as_kernel().is_empty(), "the overdue drain is said once");
        // The turn ends: the family's exit is typed, the old pid ends, a new program starts, and only then is it done.
        turn_ended(&env);
        let said = env.duty.queued_relaunches_as_kernel();
        let ev = env.events();
        assert!(said.iter().any(|l| l.contains("fired at its turn end")), "{said:?} {ev:?}");
        assert!(!env.old_alive() && index(&ev, "start").is_some(), "{ev:?}");
        assert!(crate::relaunchqueue::read(&records, "me").is_none(), "a real restart clears the queue");
    }

    /// 12-12 19:50Z (local-ai, fleet-rebuild-qwen): the pi process under a queued vendor drain was ended by hand mid-turn
    /// and the seat read Crashed. The seat waker's next look starts it (its queued pid ended and no process of the seat
    /// runs), with no turn end to wait for, typing nothing into the dead pane, and the start clears the queue. A look comes
    /// every `bones.seat_wake.look_s` (120 s on the hub), so the start waits at most that long.
    #[test]
    fn a_queued_vendor_drain_whose_process_was_ended_by_hand_starts_on_the_next_look() {
        let env = Env::new("drain-killed", "", true, false, json!({}));
        let (rc, text) = env.relaunch(&[]);
        assert_eq!(rc, 0, "{text}");
        let said = env.duty.queued_relaunches_as_kernel();
        assert!(said.iter().any(|l| l.contains("its turn has not ended")), "{said:?}");
        fs::remove_dir_all(&env.host.old_proc).unwrap();
        { let mut census = env.census.lock().unwrap(); census.rows.clear(); census.by_seat.clear(); }
        let said = env.duty.queued_relaunches_as_kernel();
        let ev = env.events();
        assert!(said.iter().any(|l| l.contains("queued relaunch fired")), "{said:?} {ev:?}");
        assert_eq!(ev.iter().filter(|e| e.starts_with("start")).collect::<Vec<_>>(), ["start old_alive=false"], "{ev:?}");
        assert!(!ev.iter().any(|e| e.starts_with("send")), "nothing typed into the dead pane: {ev:?}");
        assert!(crate::relaunchqueue::read(&env.root.join("_global/fleetd-front/seats"), "me").is_none(), "the start clears the queue");
    }

    /// `me` as a pi seat (the pi-local launcher, its catalog row: exit `/quit`, no first-turn argv), its waiter armed in the
    /// census when its pane is typed `fleet seat boot-brief --rearm`.
    fn pi(tag: &str, settings: Value) -> Env {
        let env = Env::new(tag, "", true, false, settings);
        let path = env.root.join("_global/fleetd-front/seats/me.json");
        let mut seat: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        let run = env.root.join("pi-run");
        fs::create_dir_all(run.join("session")).unwrap();
        fs::write(run.join("session/session.jsonl"), format!("{}\n", json!({"type": "session", "id": SID}))).unwrap();
        // As fleet-rebuild-qwen's record reads (12-12): its model's family, no `cli`; the launcher names the pi row.
        seat["family"] = json!("qwen4");
        seat["model"] = json!("qwen4-35b-a3b");
        seat.as_object_mut().unwrap().remove("cli");
        seat["agent_cmd"] = json!(format!("python3 -I /opt/pi-local/pi_local.py seat --config-dir {} /opt/pi-local/recipe.json {}",
            env.root.join("pi-config").display(), run.display()));
        fs::write(&path, seat.to_string()).unwrap();
        let mut seen = env.host.seen.lock().unwrap();
        seen.exit_word = Some("/quit".into());
        seen.arm = Some(Arc::clone(&env.census));
        drop(seen);
        env
    }

    /// What seat-events reads of this estate, mapped as the front maps it, and the rows it posts.
    struct Rows<'a> { duty: &'a SeatsDuty, posts: std::cell::RefCell<Vec<String>> }

    impl crate::seatevents::Seams for &Rows<'_> {
        fn names(&self) -> Vec<String> { vec!["me".into()] }
        fn record(&self, seat: &str) -> Option<Map<String, Value>> { self.duty.register().get_map(seat).ok().flatten() }
        fn verdict(&self, seat: &str, _now: f64) -> Result<crate::seatevents::SeatRead, String> {
            let (v, f) = self.duty.verdict(seat)?;
            Ok(crate::seatevents::SeatRead { state: v.state.into(), reason: v.reason, saved_false: f.saved == crate::Fact::Bool(false), ..Default::default() })
        }
        fn stalled_since(&self, _seat: &str) -> Option<f64> { None }
        fn archived(&self, _seat: &str) -> bool { false }
        fn leads(&self, _seat: &str, _record: &Map<String, Value>) -> Vec<String> { vec!["boss".into()] }
        fn post(&self, _room: &str, text: &str, _key: &str) -> Result<bool, String> { self.posts.borrow_mut().push(text.into()); Ok(true) }
        fn push(&self, _body: &str, _title: &str, _r: &str) -> Option<Result<bool, String>> { None }
    }

    /// One process of the fake /proc: its name and its parent.
    fn proc_entry(env: &Env, pid: i32, comm: &str, ppid: i32) {
        let dir = env.root.join("proc").join(pid.to_string());
        fs::create_dir_all(&dir).unwrap();
        let mut stat = vec!["S".to_owned(), ppid.to_string()];
        stat.extend((0..17).map(|_| "0".to_owned()));
        stat.extend(["60".to_owned(), "0".to_owned(), "0".to_owned()]);
        fs::write(dir.join("stat"), format!("{pid} ({comm}) {}", stat.join(" "))).unwrap();
    }

    /// A pi seat whose person closed its tab: its recorded process is gone, the waiter its bridge had started detached runs
    /// on under the service manager, and it was seen in chat a moment before. The live set still names it.
    fn pi_closed(tag: &str) -> Env {
        let mut env = pi(tag, json!({}));
        let now = crate::record::now_epoch();
        env.duty.register().update_map("me", |rec| {
            rec.insert("session_pid".into(), json!(OLD_PID));
            rec.insert("session_pid_identity".into(), json!("proc:50"));
            rec.insert("started_at".into(), json!(now - 3600.0));
            true
        }).unwrap();
        let live = env.root.join("_global/.state/resume-live-set");
        fs::create_dir_all(&live).unwrap();
        fs::write(live.join("this-boot.json"), json!({"seats": {"me": {"session": SID, "via": "live", "last_live": crate::wake::rest::epoch_ts(now - 60.0)}}}).to_string()).unwrap();
        let chat = env.root.join("chat");
        fs::create_dir_all(chat.join("state/seen")).unwrap();
        fs::write(chat.join("state/seen").join(format!(".seen.{}", crate::gather::seat_key("me"))), "").unwrap();
        env.duty.chat_dir = Some(chat);
        fs::remove_dir_all(&env.host.old_proc).unwrap();
        proc_entry(&env, WAITER_PID, "fleet", 700);
        proc_entry(&env, 700, "bash", 600);
        proc_entry(&env, 600, "systemd", 1);
        let mut census = Census::default();
        census.waiters.insert("me".into(), vec![WAITER_PID]);
        *env.census.lock().unwrap() = census;
        env
    }

    /// THE 40 MINUTES (12-16): a pi seat's tab was closed at 12:29am and it read "not called dead" until 1:09am, because the
    /// waiter its bridge had started detached outlived it and stood as proof of life; then its row said "nothing is saved"
    /// and named a spawn, while its launcher's session file held the whole conversation. It reads Crashed and saved on the
    /// first look, still does once the live-set look has cleared its dead pid, and has one row naming the resume.
    #[test]
    fn a_pi_seat_whose_program_ended_reads_crashed_and_saved_past_the_waiter_it_left() {
        let env = pi_closed("pi-closed");
        let rows = Rows { duty: &env.duty, posts: Default::default() };
        let cfg = crate::seatevents::Config { room: "seats".into(), deaf_turn_s: 1800.0, teammates: Some(true) };
        let global = env.root.join("_global");
        for (look, at) in [("before the live-set look", 1000.0), ("after it", 1300.0)] {
            let (v, f) = env.duty.verdict("me").unwrap();
            assert_eq!(v.state, crate::state::CRASHED, "{look}: {} {:?}", v.reason, f.details);
            assert_eq!(f.saved, crate::Fact::Bool(true), "{look}: {:?}", f.details);
            assert!(v.reason.contains("a wake restores it exactly"), "{look}: {}", v.reason);
            crate::seatevents::Owner::new(&global, &rows).pass_once(at, &cfg).unwrap();
            let census = env.duty.walk_census();
            env.duty.refresh_processes(&census, &Default::default());
        }
        assert!(env.duty.register().get_map("me").unwrap().unwrap()["session_pid"].is_null(), "the look cleared the dead pid");
        let posts = rows.posts.borrow();
        assert_eq!(posts.len(), 1, "one crash, one row: {posts:?}");
        assert!(posts[0].ends_with("Relaunch: fleet seat resume me"), "{posts:?}");
    }

    /// What still keeps such a seat from being called dead: a waiter under a program the census has no name for (12-07: a
    /// live agy read Gone), and a chat beat newer than the look that found its process gone.
    #[test]
    fn a_waiter_under_a_live_program_or_a_later_chat_beat_still_holds_a_seat_off_dead() {
        let env = pi_closed("pi-held");
        proc_entry(&env, 600, "some-agent", 1);
        assert_eq!(env.duty.verdict("me").unwrap().0.state, crate::state::UNKNOWN, "its waiter's parent may be the seat");
        *env.census.lock().unwrap() = Census::default();
        assert_eq!(env.duty.verdict("me").unwrap().0.state, crate::state::CRASHED, "control: nothing of it is left");
        env.duty.refresh_processes(&Census::default(), &Default::default());
        let beat = env.root.join("chat/state/seen").join(format!(".seen.{}", crate::gather::seat_key("me")));
        fs::File::options().write(true).open(beat).unwrap().set_modified(std::time::SystemTime::now() + Duration::from_secs(5)).unwrap();
        let (v, _) = env.duty.verdict("me").unwrap();
        assert!(v.state == crate::state::UNKNOWN && v.reason.contains("seen in chat"), "{}: {}", v.state, v.reason);
    }

    /// The waker's crash pass brings a closed pi seat back once, on its launcher's own line, though its waiter runs on.
    #[test]
    fn the_crash_pass_resumes_a_pi_seat_whose_program_ended() {
        let env = pi_closed("pi-crash-pass");
        let now = crate::record::now_epoch();
        let cfg = crate::wake::boot::PassConfig { btime: Some(now), now, resume_tries_per_boot: 2, reattach_orphans: false, held: false, has_drain_manifest: false };
        let (rows, _) = crate::waketick::mass_crash_acts(&env.duty, "a-boot", &cfg, &["me".to_owned()], false);
        let seen = env.host.seen.lock().unwrap();
        assert_eq!(seen.starts.len(), 1, "{rows:?}");
        assert!(seen.starts[0].line.contains("pi_local.py seat"), "{}", seen.starts[0].line);
    }

    /// TOOTH: a pi relaunch's plan names its drain (its family's `/quit`) and its first turn typed into the new pane, and
    /// `--first-turn` is taken for a family whose argv carries none: it is typed, never put on argv.
    #[test]
    fn a_pi_relaunch_plan_names_its_drain_and_its_typed_first_turn() {
        let env = pi("pi-plan", json!({}));
        let (rc, text) = env.relaunch(&["--dry-run"]);
        assert_eq!(rc, 0, "{text}");
        assert!(text.contains("drain: a live process waits for its turn to end") && text.contains("/quit"), "{text}");
        assert!(text.contains("first turn (typed into its new pane") && text.contains("boot-brief --rearm"), "{text}");
        let (rc, text) = env.relaunch(&["--dry-run", "--first-turn", "HELLO-PI"]);
        assert_eq!(rc, 0, "--first-turn is taken for pi: {text}");
        let mut lines = text.lines();
        assert!(!lines.next().unwrap_or("").contains("HELLO-PI"), "the typed turn never rides argv: {text}");
        assert!(text.contains("first turn (typed into its new pane") && text.contains("HELLO-PI"), "{text}");
        let (rc, text) = env.relaunch(&["--dry-run", "--now"]);
        assert_eq!(rc, 0, "{text}");
        assert!(text.contains("drain: none (--now): Escape, then /quit"), "{text}");
        assert!(env.events().is_empty(), "a plan types nothing: {:?}", env.events());
    }

    /// TOOTH (12-12 04:18Z, local-ai 57180bf7): `fleet seat relaunch --now` on a pi seat ends it by `/quit`, starts it, and
    /// types its first turn into the new pane once it reads between turns, so the seat comes up Listening with its waiter
    /// armed, with no hand at its pane.
    #[test]
    fn a_relaunched_pi_seat_gets_its_first_turn_typed_and_ends_listening() {
        let env = pi("pi-listen", json!({"seats.pane_busy_s": 0.05, "beacons.rearm_verify_s": 20}));
        turn_ended(&env);
        let (rc, text) = env.relaunch(&["--now"]);
        assert_eq!(rc, 0, "{text} {:?}", env.events());
        assert!(text.contains("first turn: typed into pane pane-new once it reads between turns"), "{text}");
        let until = Instant::now() + Duration::from_secs(15);
        while Instant::now() < until && !env.census.lock().unwrap().waiters.contains_key("me") {
            std::thread::sleep(Duration::from_millis(50));
        }
        let ev = env.events();
        let quit = index(&ev, "send \"/quit\" enter=true").unwrap_or_else(|| panic!("pi's exit was not typed: {ev:?}"));
        let start = index(&ev, "start").unwrap_or_else(|| panic!("nothing was started: {ev:?}"));
        let typed = ev.iter().position(|e| e.contains("Back after a restart") && e.contains("boot-brief --rearm"))
            .unwrap_or_else(|| panic!("its first turn was not typed: {ev:?}"));
        assert!(quit < start && start < typed, "exit, start, then the typed first turn: {ev:?}");
        assert_eq!(env.host.seen.lock().unwrap().sent_to.last().map(String::as_str), Some("pane-new"), "typed into the new pane");
        let (verdict, facts) = env.duty.verdict("me").expect("the verdict reads");
        assert_eq!(verdict.state, crate::state::LISTENING, "{:?}", facts.details);
    }

/// TOOTH (12-12 06:22Z-09:52Z, fleet-rebuild-devin-swe21): a Devin seat resumed in its rehomed worktree, whose session
    /// recorded the old one, came up at "Resume this session from which directory?" and sat 3h31m until a hand answered
    /// `3` Enter. A resume and a relaunch now watch the new pane and answer a `seats.blocking_prompts` question once; a
    /// pane that asks nothing gets nothing.
    #[test]
    fn a_start_answers_its_clis_resume_directory_question_once() {
        let asks = " Resume this session from which directory?\n \u{276d} 1 Session's original directory\n   2 Use current directory once\n   3 Remember current directory\n \u{2191}\u{2193} select \u{b7} \u{21b5} confirm \u{b7} esc cancel\n";
        let knobs = json!({"seats.pane_busy_s": 0.05, "seats.blocking_prompt_watch_s": 1,
                           "seats.blocking_prompts": ["Resume this session from which directory? => 3 enter"]});
        for (words, screen, answered) in [
            (&["resume", "me", "--no-first-turn"][..], asks, true),
            (&["relaunch", "me", "--no-drain", "--no-first-turn"][..], asks, true),
            (&["resume", "me", "--no-first-turn"][..], "devin> ready\n", false),
        ] {
            let env = Env::new("cli-prompt", "", false, true, knobs.clone());
            fs::remove_dir_all(&env.host.old_proc).unwrap();
            *env.census.lock().unwrap() = Census::default();
            env.host.seen.lock().unwrap().screen = screen.to_owned();
            let (rc, text) = env.seat(words);
            assert_eq!(rc, 0, "{words:?}: {text}");
            assert!(text.contains("CLI prompts: pane pane-new is watched"), "{words:?}: {text}");
            let answer = "send \"3\\r\" enter=false";
            let until = Instant::now() + Duration::from_secs(5);
            while Instant::now() < until && !env.events().iter().any(|e| e == answer) { std::thread::sleep(Duration::from_millis(20)); }
            std::thread::sleep(Duration::from_millis(if answered { 200 } else { 1200 }));
            let sent = env.events().iter().filter(|e| *e == answer).count();
            assert_eq!(sent, usize::from(answered), "{words:?}: {:?}", env.events());
            if answered {
                assert_eq!(env.host.seen.lock().unwrap().sent_to.last().map(String::as_str), Some("pane-new"), "answered in the new pane");
                let log = fs::read_to_string(env.root.join("_global/fleetd-front/seats/me.relaunch.log")).unwrap_or_default();
                assert!(log.contains("answered `3 enter`"), "{words:?}: its outcome is logged: {log}");
            }
        }
    }

    // ---- the queued turn-end relaunch (crate::relaunchqueue; owner 12-01 and 12-09) ----

    const DIALOG: &str = "Exit and stop tasks";

    fn tline(rec: Value) -> String {
        format!("{rec}\n")
    }

    /// An assistant tool_use and the user record carrying its toolUseResult (gen3 `launch`, as tests/duty2_fold_switch.rs).
    fn launched(tool_id: &str, name: &str, given: Value, result: Value) -> String {
        tline(json!({"type": "assistant", "message": {"content": [{"type": "tool_use", "id": tool_id, "name": name, "input": given}]}}))
            + &tline(json!({"type": "user", "message": {"content": [{"type": "tool_result", "tool_use_id": tool_id, "content": "ok"}]}, "toolUseResult": result}))
    }

    fn ended_notice(tool_id: &str) -> String {
        let prompt = format!("<task-notification>\n<task-id>x</task-id>\n<tool-use-id>{tool_id}</tool-use-id>\n<status>completed</status>\n<summary></summary>\n</task-notification>");
        tline(json!({"type": "attachment", "attachment": {"type": "queued_command", "prompt": prompt, "commandMode": "task-notification"}}))
    }

    /// The seat's own waiter and a finished call: nothing an exit would cut.
    fn quiet_session() -> String {
        launched("toolu_waiter", "Bash", json!({"command": "fleet chat wait --seat me"}), json!({"backgroundTaskId": "b1"}))
            + &launched("toolu_ls", "Bash", json!({"command": "ls"}), json!({"stdout": "x"}))
    }

    fn agent_running() -> String {
        launched("toolu_lane", "Agent", json!({"description": "a builder lane"}), json!({"isAsync": true, "status": "async_launched"}))
    }

    impl Env {
        /// `me` as a claude seat whose session transcript holds `transcript`, its turn running (its exit does not end it).
        fn claude(tag: &str, transcript: &str) -> Env {
            let env = Env::new(tag, "", false, false, json!({"seats.box_grace_s": 0, "seats.box_cap_s": 0, "seats.relaunch_now_dialog": DIALOG}));
            let cfg = env.root.join("cfg");
            fs::create_dir_all(cfg.join("projects/p")).unwrap();
            let path = env.root.join("_global/fleetd-front/seats/me.json");
            let mut doc: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            let m = doc.as_object_mut().unwrap();
            for k in ["cli", "agent_cmd"] { m.remove(k); }
            m.insert("harness".into(), json!("claude-native"));
            m.insert("family".into(), json!("claude"));
            m.insert("config_home".into(), json!(cfg.to_string_lossy()));
            fs::write(&path, serde_json::to_vec(&doc).unwrap()).unwrap();
            env.transcript(transcript);
            env
        }
        fn transcript(&self, text: &str) {
            fs::write(self.root.join("cfg/projects/p").join(format!("{SID}.jsonl")), text).unwrap();
        }
        fn screen(&self, text: &str) {
            self.host.seen.lock().unwrap().screen = text.to_owned();
        }
        fn queued(&self) -> bool {
            self.root.join("_global/fleetd-front/seats/me.relaunch.queued").exists()
        }
        fn tick(&self) -> Vec<String> {
            self.duty.queued_relaunches_as_kernel()
        }
        /// The queued exit ran: the seat's process is gone and the pane is back at a shell.
        fn exit(&self) {
            let _ = fs::remove_dir_all(&self.host.old_proc);
            *self.census.lock().unwrap() = Census::default();
            self.screen("");
        }
    }

    /// Divergence relaunch-prepares-the-home-before-it-stops-the-old-process (ledger/divergences.jsonl; gen3 probe
    /// docs/gen3-runs/relaunch-prepares-the-home-before-it-stops-the-old-process.py): a `--now` relaunch of a running claude
    /// seat whose home refuses its prompt-hook install refuses before anything is typed or stopped, so the old process runs
    /// on. gen3's `--now` arm typed Escape and /exit, waited for the process to end, and only then met the refusal in
    /// `_launch`, leaving the seat down. The outcome below is the divergence row's gen5_outcome_digest input.
    #[test]
    fn a_now_relaunch_whose_home_refuses_its_hook_install_stops_nothing() {
        let env = Env::new("now-hooks-refuse", "", true, true, json!({}));
        let cfg = env.root.join("cfg");
        fs::create_dir_all(&cfg).unwrap();
        fs::write(cfg.join("settings.json"), r#"{"hooks": "not rows", "model": "opus"}"#).unwrap();
        let path = env.root.join("_global/fleetd-front/seats/me.json");
        let mut doc: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        let m = doc.as_object_mut().unwrap();
        for k in ["cli", "agent_cmd"] { m.remove(k); }
        m.insert("harness".into(), json!("claude-native"));
        m.insert("family".into(), json!("claude"));
        m.insert("config_home".into(), json!(cfg.to_string_lossy()));
        fs::write(&path, serde_json::to_vec(&doc).unwrap()).unwrap();
        let (rc, text) = env.relaunch(&["--now", "probe"]);
        let ev = env.events();
        let outcome = json!({
            "rc": rc,
            "refused_by_hook_install": text.contains("hooks field is not an object"),
            "exit_typed": ev.iter().any(|e| e.contains("\"/exit\"")),
            "old_process_stopped": !env.old_alive(),
            "panes_started": ev.iter().filter(|e| e.starts_with("start")).count(),
        });
        assert_eq!(outcome, json!({"rc": 1, "refused_by_hook_install": true, "exit_typed": false, "old_process_stopped": false, "panes_started": 0}), "{text} {ev:?}");
        assert!(text.contains("no session was started"), "{text}");
    }

    /// RED ON MAIN (12-09 18:43Z, `fleet seat relaunch local-ai-claude`: "this front carries no drain queue"): a plain
    /// relaunch of a running claude seat types its exit, with no Escape, and queues; it stays queued and visible while the
    /// turn runs, confirms the exit dialog the ended turn shows, and starts the seat again once its process is gone.
    #[test]
    fn a_plain_relaunch_of_a_running_claude_seat_queues_its_exit_and_fires_at_the_turn_end() {
        let env = Env::claude("queue", &quiet_session());
        let (rc, text) = env.relaunch(&[]);
        let ev = env.events();
        assert_eq!(rc, 0, "{text} {ev:?}");
        assert!(text.contains("queued") && text.contains("/exit"), "{text}");
        assert_eq!(ev, vec!["send \"/exit\" enter=true".to_owned()], "only the exit is typed, no Escape, no stop, no start: {ev:?}");
        assert!(env.queued());
        let (_, status) = env.seat(&["status", "me"]);
        assert!(status.contains("[relaunch queued at"), "status shows the queue until it fires: {status}");

        // The turn still runs: the look does nothing, and says nothing.
        assert!(env.tick().is_empty());
        assert_eq!(env.events().len(), 1, "{:?}", env.events());

        // The turn ends into Claude Code's exit dialog (the waiter shell runs): confirmed with Enter, nothing started yet.
        env.screen(&format!("  {DIALOG}\n  Cancel"));
        let said = env.tick();
        assert!(said.iter().any(|s| s.contains("confirmed")), "{said:?}");
        assert!(env.events().iter().any(|e| e == "send \"\\r\" enter=false"), "{:?}", env.events());
        assert!(!env.events().iter().any(|e| e.starts_with("start")), "{:?}", env.events());
        assert!(env.queued());

        // The process ends: the next look starts the seat once, and the queue is gone.
        env.exit();
        let said = env.tick();
        let ev = env.events();
        assert!(said.iter().any(|s| s.contains("queued relaunch fired")), "{said:?} {ev:?}");
        assert_eq!(ev.iter().filter(|e| e.starts_with("start")).count(), 1, "{ev:?}");
        assert!(ev.iter().any(|e| e == "start old_alive=false"), "{ev:?}");
        assert!(!env.queued());
        assert!(env.tick().is_empty());
    }

    /// /exit ends every in-process background agent. A live one (by the transcript, or its row under the pane's footer)
    /// refuses the queue with nothing typed unless --force; and a queue whose seat started one after it was typed keeps the
    /// exit dialog up, unconfirmed, until the work ends.
    #[test]
    fn live_background_work_refuses_the_queue_and_holds_the_exit_dialog_until_it_ends() {
        let env = Env::claude("busy", &(quiet_session() + &agent_running()));
        let (rc, text) = env.relaunch(&[]);
        assert_eq!(rc, 1, "{text}");
        assert!(text.contains("live background work") && text.contains("agent a builder lane") && text.contains("--force"), "{text}");
        assert!(env.events().is_empty() && !env.queued(), "{:?}", env.events());

        // The footer's agent row alone refuses too; the waiter's shell count does not.
        env.transcript(&quiet_session());
        env.screen("  ⏵⏵ bypass permissions on · 2 background tasks\n  ● main\n  ◯ builder  Polling the gate  2h 38m 27s");
        let (rc, text) = env.relaunch(&[]);
        assert_eq!(rc, 1, "{text}");
        assert!(text.contains("agent row \"◯ builder Polling the gate"), "{text}");
        env.screen("  ⏵⏵ bypass permissions on · 1 shell · ↓ to manage");

        // Queued clear; then the seat starts an agent before its turn ends: the dialog is held, said once.
        let (rc, text) = env.relaunch(&[]);
        assert_eq!(rc, 0, "{text}");
        env.transcript(&(quiet_session() + &agent_running()));
        env.screen(DIALOG);
        let said = env.tick();
        assert!(said.iter().any(|s| s.contains("waits") && s.contains("agent a builder lane")), "{said:?}");
        assert!(env.tick().is_empty(), "a hold is said once");
        assert!(!env.events().iter().any(|e| e.contains("\\r")), "the dialog is not confirmed while the agent runs: {:?}", env.events());
        let (_, status) = env.seat(&["status", "me"]);
        assert!(status.contains("held: its turn ended into the exit dialog"), "{status}");

        // The agent ends: the dialog is confirmed.
        env.transcript(&(quiet_session() + &agent_running() + &ended_notice("toolu_lane")));
        let said = env.tick();
        assert!(said.iter().any(|s| s.contains("confirmed")), "{said:?}");
    }

    /// `--force` queues over live work and confirms the dialog without waiting on it.
    #[test]
    fn force_queues_over_live_background_work() {
        let env = Env::claude("force", &(quiet_session() + &agent_running()));
        let (rc, text) = env.relaunch(&["--force"]);
        assert_eq!(rc, 0, "{text}");
        env.screen(DIALOG);
        let said = env.tick();
        assert!(said.iter().any(|s| s.contains("confirmed")), "{said:?}");
    }

    /// A queue another start overtook (the seat already runs a new process) is dropped, never fired over it.
    #[test]
    fn a_queue_overtaken_by_another_start_is_dropped() {
        let env = Env::claude("overtaken", &quiet_session());
        assert_eq!(env.relaunch(&[]).0, 0);
        let _ = fs::remove_dir_all(&env.host.old_proc);
        let mut census = Census::default();
        let mut row = env.census.lock().unwrap().rows[0].clone();
        row.pid = 999;
        census.rows.push(row);
        census.by_seat.insert("me".into(), vec![999]);
        *env.census.lock().unwrap() = census;
        let said = env.tick();
        assert!(said.iter().any(|s| s.contains("already runs again")), "{said:?}");
        assert!(!env.queued());
        assert!(!env.events().iter().any(|e| e.starts_with("start")), "{:?}", env.events());
    }

    /// RED ON MAIN (12-09 19:41Z: ten seats rebound by hand after relaunches): a relaunch's record names the pane its start
    /// made, by `--now` and by the queued fire alike, so `seat where` names the new handle, never the closed one.
    #[test]
    fn a_relaunch_binds_the_record_to_the_new_pane() {
        let handle_of = |env: &Env| {
            let (rc, text) = env.seat(&["where", "me", "--json"]);
            assert_eq!(rc, 0, "{text}");
            serde_json::from_str::<Value>(&text).unwrap()["handle"].as_str().unwrap_or_default().to_owned()
        };
        let env = Env::new("bind-now", "", true, false, json!({}));
        assert_eq!(handle_of(&env), "pane-1");
        let (rc, text) = env.relaunch(&["--now", "plugin dirs"]);
        assert_eq!(rc, 0, "{text}");
        assert_eq!(handle_of(&env), "pane-new", "--now binds the new pane");

        let env = Env::claude("bind-queued", &quiet_session());
        assert_eq!(env.relaunch(&[]).0, 0);
        env.exit();
        assert!(env.tick().iter().any(|s| s.contains("fired")));
        assert_eq!(handle_of(&env), "pane-new", "the queued fire binds the new pane");
    }

    /// RED ON MAIN (12-09 20:16Z, a lead seat paged DEAF mid-turn): a seat whose record names a process that is gone,
    /// while the census proves its program running and its own hooks saw a call a minute ago, reads mid-turn, not between.
    #[test]
    fn a_stale_recorded_pid_does_not_close_a_live_seats_turn() {
        let env = Env::claude("stale-pid", &quiet_session());
        let path = env.root.join("_global/fleetd-front/seats/me.json");
        let mut doc: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        doc["session_pid"] = json!(133062);
        doc["session_pid_identity"] = json!("proc:1");
        fs::write(&path, serde_json::to_vec(&doc).unwrap()).unwrap();
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64();
        let hooks = env.root.join("_global/.state/reflex-state").join(SID);
        fs::create_dir_all(&hooks).unwrap();
        fs::write(hooks.join("counters.json"), json!({"turn-opened-at": now - 1000.0, "call-at": now - 60.0, "turn-ended-at": now - 2200.0}).to_string()).unwrap();
        let (rc, text) = env.seat(&["state", "me", "--json"]);
        assert_eq!(rc, 0, "{text}");
        let seen: Value = serde_json::from_str(&text).unwrap();
        let seen = seen["seen"].as_array().unwrap().iter().filter_map(Value::as_str).collect::<Vec<_>>();
        assert!(seen.contains(&"program=running"), "the census proves it running: {seen:?}");
        assert!(seen.contains(&"turn=mid"), "a gone recorded pid must not close a live seat's turn: {seen:?}");
    }
    /// neon 6c6b1500 P1 (switch_resume): once `/resume <new>` is typed the seat moves at its turn end, so a first turn the
    /// pane then refuses must still write the switch record and must never say "Nothing else changed", which invites a
    /// second `/resume`.
    #[test]
    fn a_typed_resume_whose_first_turn_is_refused_records_the_switch_and_says_do_not_resume_again() {
        let env = Env::claude("resume-first-refused", &quiet_session());
        env.host.seen.lock().unwrap().refuse_text = Some("[fleet switch]".into());
        let placed = super::CliAnswer { lines: Vec::new(), notes: Vec::new(), rc: 0 };
        let ans = super::switch_resume(&env.duty, "lead", "me", "old-sid", "new-sid", &Ok(None), placed, false);
        let text = format!("{:?} {:?}", ans.lines, ans.notes);
        assert!(env.host.seen.lock().unwrap().events.iter().any(|e| e.contains("/resume new-sid")), "the resume went in: {text}");
        assert!(!text.contains("Nothing else changed"), "a typed resume never says nothing changed: {text}");
        assert!(text.contains("do not resume again"), "{text}");
        let doc = crate::foldswitch::read(&env.duty.global_dir, "me").expect("the switch record is written once /resume is typed");
        assert_eq!(doc.get("lead_session").and_then(Value::as_str), Some("new-sid"));
    }

    /// RED ON MAIN (12-09 22:58Z, a worker seat): a wake into a pane Orca calls `terminal_handle_stale` rebinds the seat
    /// once (`fleet seat rebind --apply`'s path) and types the line once more into the pane its process holds: one typed
    /// line, no refusal for the lead.
    #[test]
    fn a_stale_handle_is_rebound_once_and_the_wake_goes_in() {
        let env = Env::claude("stale-wake", &quiet_session());
        env.host.seen.lock().unwrap().stale = Some("pane-1".into());
        *env.panes.lock().unwrap() = vec![PaneInfo { handle: "pane-2".into(), alive: true, leader: Some(LEADER), title: None }];
        let typed = super::seat_type_as(&env.duty, "me", "beacons", "re-arm your wait");
        assert!(matches!(typed, super::TypeAs::Sent(ref s) if s.contains("rebound -> pane-2")), "{typed:?}");
        assert_eq!(env.host.seen.lock().unwrap().sent_to, vec!["pane-2".to_owned()], "exactly one line, into the live pane");
        let (_, text) = env.seat(&["where", "me", "--json"]);
        assert_eq!(serde_json::from_str::<Value>(&text).unwrap()["handle"], json!("pane-2"));

        // A stale refusal no rebind can cure (no live pane holds the seat) is answered as it was, typed nowhere.
        let env = Env::claude("stale-nowhere", &quiet_session());
        env.host.seen.lock().unwrap().stale = Some("pane-1".into());
        let typed = super::seat_type_as(&env.duty, "me", "beacons", "re-arm your wait");
        assert!(matches!(typed, super::TypeAs::Refused(ref w) if w.contains("terminal_handle_stale") && w.contains("a rebind did not move it")), "{typed:?}");
        assert!(env.host.seen.lock().unwrap().sent_to.is_empty());
    }

    /// THE DOOR (12-15 05:19Z, 05:27Z, 05:32Z, 05:37Z: beacon lines typed into panes at the account question). `fleet seat
    /// type` and every resident pass behind it type nothing while the question shows and answer HELD, the answer a pass
    /// spends nothing on, so the line goes in once the question is gone. `fleet seat key` is a person's own answer, and works.
    #[test]
    fn a_line_for_a_seat_at_its_clis_question_is_held_and_goes_in_once_it_is_answered() {
        let mut env = Env::claude("asking", &quiet_session());
        let (double, global) = (env.host.clone(), env.duty.global_dir.clone());
        env.duty.host_fn = Some(Arc::new(move |_| {
            let settings = super::DutyHostSettings { global: &global, state_root: &global };
            Ok(Box::new(crate::host::Typing::over(Box::new(double.clone()), global.clone(), &settings)) as Box<dyn PaneHost>)
        }));
        env.screen(crate::cliprompt::tests::CLAUDE_ACCOUNT);
        let typed = super::seat_type_as(&env.duty, "me", "beacons", "re-arm your wait");
        assert_eq!(env.events(), Vec::<String>::new(), "{typed:?}");
        assert!(matches!(&typed, super::TypeAs::Held(why) if why.contains("This session belongs to another account")), "{typed:?}");
        let (rc, said) = env.seat(&["key", "me", "enter"]);
        assert_eq!((rc, env.events()), (0, vec!["send \"\\r\" enter=false".to_owned()]), "{said}");
        env.screen(crate::cliprompt::tests::CLAUDE_BOX);
        let typed = super::seat_type_as(&env.duty, "me", "beacons", "re-arm your wait");
        assert!(matches!(typed, super::TypeAs::Sent(_)), "{typed:?}");
        assert!(env.events().last().is_some_and(|e| e.contains("re-arm your wait") && e.ends_with("enter=true")), "{:?}", env.events());
    }

    /// RED ON MAIN (b8b260148): when `rebind_seat` returns `RebindOutcome::Adopted` for a seatless process whose pane is
    /// not in `panes`, it preserves the record's existing stale `handle` (`wake.rs` `rebind_seat`). `seat_type_as` must
    /// not retry `once()` against that unchanged stale handle; it retries only when the handle actually moved to another
    /// non-empty pane.
    #[test]
    fn a_stale_handle_adopted_without_moving_panes_is_not_retried() {
        let env = Env::claude("stale-adopted-same", &quiet_session());
        env.host.seen.lock().unwrap().stale = Some("pane-1".into());
        {
            let mut census = env.census.lock().unwrap();
            census.by_seat.clear();
            let row = &mut census.rows[0];
            row.seat = None;
            row.session = Some(SID.into());
            row.pane = None;
            row.leader = None;
        }
        let typed = super::seat_type_as(&env.duty, "me", "beacons", "re-arm your wait");
        assert!(
            matches!(typed, super::TypeAs::Refused(ref w) if w.contains("terminal_handle_stale") && w.contains("a rebind did not move it") && w.contains("adopted process")),
            "{typed:?}"
        );
        assert_eq!(
            env.host.seen.lock().unwrap().send_attempts,
            vec!["pane-1".to_owned()],
            "unchanged stale handle after R::Adopted must not trigger a second send attempt"
        );
        assert!(env.host.seen.lock().unwrap().sent_to.is_empty());
        let (_, text) = env.seat(&["where", "me", "--json"]);
        assert_eq!(serde_json::from_str::<Value>(&text).unwrap()["handle"], json!("pane-1"));

        // When R::Adopted moves the record to a different live pane, `seat_type_as` retries once into the new pane.
        let env = Env::claude("stale-adopted-moved", &quiet_session());
        env.host.seen.lock().unwrap().stale = Some("pane-1".into());
        {
            let mut census = env.census.lock().unwrap();
            census.by_seat.clear();
            let row = &mut census.rows[0];
            row.seat = None;
            row.session = Some(SID.into());
            row.pane = None;
            row.leader = Some(LEADER);
        }
        *env.panes.lock().unwrap() = vec![PaneInfo { handle: "pane-2".into(), alive: true, leader: Some(LEADER), title: None }];
        let typed = super::seat_type_as(&env.duty, "me", "beacons", "re-arm your wait");
        assert!(matches!(typed, super::TypeAs::Sent(ref s) if s.contains("adopted process")), "{typed:?}");
        assert_eq!(env.host.seen.lock().unwrap().send_attempts, vec!["pane-1".to_owned(), "pane-2".to_owned()]);
        assert_eq!(env.host.seen.lock().unwrap().sent_to, vec!["pane-2".to_owned()]);
        let (_, text) = env.seat(&["where", "me", "--json"]);
        assert_eq!(serde_json::from_str::<Value>(&text).unwrap()["handle"], json!("pane-2"));
    }

    /// P1-1 (5f2acf13b): persistent `"Exit and stop tasks"` scrollback on a 2nd tick must not resend Enter (`\r`).
    #[test]
    fn queued_dialog_confirms_exit_dialog_only_once_when_scrollback_persists() {
        let env = Env::claude("dialog-once", &quiet_session());
        assert_eq!(env.relaunch(&[]).0, 0);
        env.screen(&format!("  {DIALOG}\n  Cancel"));
        let first = env.tick();
        assert!(first.iter().any(|s| s.contains("confirmed")), "{first:?}");
        assert_eq!(env.events().iter().filter(|e| *e == "send \"\\r\" enter=false").count(), 1, "{:?}", env.events());

        let second = env.tick();
        assert!(second.is_empty(), "a 2nd tick over persistent dialog scrollback must stay quiet: {second:?}");
        assert_eq!(env.events().iter().filter(|e| *e == "send \"\\r\" enter=false").count(), 1, "Enter must not be resent: {:?}", env.events());
    }

    /// P1-2 (5f2acf13b): a start's publication (`rebind::record_start`) with an unchanged `handle` must still clear stale `session_pid` and
    /// `session_pid_identity` instead of early-returning `Current`.
    #[test]
    fn rebind_started_with_unchanged_handle_clears_stale_session_pid() {
        use crate::wake::rebind::{record_start, Launch};
        let env = Env::claude("rebind-same-handle", &quiet_session());
        let path = env.root.join("_global/fleetd-front/seats/me.json");
        let mut doc: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        doc["session_pid"] = json!(133062);
        doc["session_pid_identity"] = json!("proc:1");
        fs::write(&path, serde_json::to_vec(&doc).unwrap()).unwrap();

        let prior = env.duty.register().get_map("me").unwrap().unwrap();
        let launch = Launch { handle: "pane-1", pane_key: None, by: "relaunch", session: Some(SID), role: None };
        record_start(&env.duty.register(), "me", &prior, &launch, None).expect("an unchanged handle still publishes the start");
        let after = env.duty.register().get_map("me").unwrap().unwrap();
        assert_eq!(after.get("handle").and_then(Value::as_str), Some("pane-1"), "{after:?}");
        assert!(after.get("session_pid").is_none_or(Value::is_null), "stale session_pid must be cleared: {after:?}");
        assert!(after.get("session_pid_identity").is_none_or(Value::is_null), "stale session_pid_identity must be cleared: {after:?}");
        assert_eq!(after.get("session").and_then(Value::as_str), Some(SID), "the start's session is published: {after:?}");
        assert_eq!(after.get("started_by").and_then(Value::as_str), Some("relaunch"), "{after:?}");
        // A competing start that moved the record in between is never rolled back.
        let err = record_start(&env.duty.register(), "me", &prior, &launch, None).unwrap_err();
        assert!(err.contains("changed"), "{err}");
    }

    /// P1-3 (5f2acf13b): a `.relaunch.queued` record whose `pids` is empty is invalid and must be removed on tick
    /// instead of spinning forever in `queued_dialog`.
    #[test]
    fn queued_relaunch_with_empty_pids_is_removed_instead_of_spinning() {
        let env = Env::claude("empty-pids", &quiet_session());
        assert_eq!(env.relaunch(&[]).0, 0);
        let qpath = env.root.join("_global/fleetd-front/seats/me.relaunch.queued");
        let mut doc: Value = serde_json::from_slice(&fs::read(&qpath).unwrap()).unwrap();
        doc["pids"] = json!([]);
        fs::write(&qpath, serde_json::to_vec(&doc).unwrap()).unwrap();
        assert!(env.queued());

        let said = env.tick();
        assert!(!env.queued(), "an empty-pids queue file must be removed on tick: {said:?}");
        assert!(said.iter().any(|s| s.contains("named no process") && s.contains("removed")), "{said:?}");
        assert!(!env.events().iter().any(|e| e.starts_with("start")), "{:?}", env.events());
        assert!(env.tick().is_empty(), "subsequent ticks stay quiet once removed");
    }

    // ---- what a relaunch proves before it ends anything (12-15, the 130-route comparison with gen3 b0f0e5a8) ----

    const OTHER: &str = "0b0b0b0b-2222-4333-8444-555566667777";

    /// Another live process of this box, which is not the seat's.
    fn stranger(env: &Env, pid: i32) {
        let dir = env.root.join("proc").join(pid.to_string());
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("stat"), fs::read_to_string(env.host.old_proc.join("stat")).unwrap().replace(&OLD_PID.to_string(), &pid.to_string())).unwrap();
    }

    /// TOOTH: `--expect-pid` names the one process the ask is about (the memory bound and the stale-binary pass send it).
    /// gen5 parsed the word and read it nowhere, so a relaunch asked about a process that had ended stopped whatever the seat
    /// ran by then. Every way to a relaunch holds it before a key is typed, a pane closed or an exit queued.
    #[test]
    fn expect_pid_that_is_not_the_seats_live_process_stops_nothing() {
        for (kind, words) in [("claude", &["--now", "why"][..]), ("claude", &["--no-drain"]), ("claude", &[]), ("claude", &["--force"]),
                              ("vendor", &["--now", "why"]), ("vendor", &["--no-drain"]), ("vendor", &[])] {
            for (pid, want) in [("4242", "me runs as pid 888 now, not the process 4242 that was asked about"), ("777", "process 777 is not running")] {
                let env = if kind == "claude" { Env::claude("expect-other", &quiet_session()) } else { Env::new("expect-other", "", true, true, json!({})) };
                stranger(&env, 4242);
                let (rc, text) = env.relaunch(&[words, &["--expect-pid", pid]].concat());
                assert_eq!(rc, 1, "{kind} {words:?} {pid}: {text}");
                assert!(text.contains(want), "{kind} {words:?} {pid}: {text}");
                assert!(env.events().is_empty() && !env.queued() && env.old_alive(), "{kind} {words:?} {pid}: {:?}", env.events());
            }
        }
    }

    /// Divergence relaunch-holds-expect-pid-on-every-path (ledger/divergences.jsonl; gen3 probe docs/gen3-runs/): gen3's
    /// `--now` returned before it read the word. The outcome below is the row's gen5_outcome_digest input.
    #[test]
    fn a_now_relaunch_holds_expect_pid_where_gen3_dropped_it() {
        let mut outcome = Map::new();
        for (case, value) in [("another_pid", "2147480000"), ("not_a_pid", "abc")] {
            let env = Env::new("expect-digest", "", true, true, json!({}));
            let (rc, _) = env.relaunch(&["--now", "probe", "--expect-pid", value]);
            let typed = env.events().iter().any(|e| e.contains("\"/exit\""));
            outcome.insert(case.into(), json!({"rc": rc, "exit_typed": typed, "old_process_stopped": !env.old_alive()}));
        }
        assert_eq!(Value::Object(outcome), json!({"another_pid": {"rc": 1, "exit_typed": false, "old_process_stopped": false},
                                                  "not_a_pid": {"rc": 2, "exit_typed": false, "old_process_stopped": false}}));
    }

    /// TOOTH: a value that is no process id is refused as usage, on a plan too, before the seat is read.
    #[test]
    fn expect_pid_wants_a_process_id() {
        let env = Env::claude("expect-word", &quiet_session());
        for bad in ["abc", "", "0", "-5", "1.5", "99999999999999"] {
            for words in [&["--now"][..], &["--dry-run"], &[]] {
                let (rc, text) = env.relaunch(&[words, &["--expect-pid", bad]].concat());
                assert_eq!(rc, 2, "{words:?} {bad:?}: {text}");
                assert!(text.contains("--expect-pid wants a process id, not "), "{words:?} {bad:?}: {text}");
            }
        }
        assert!(env.events().is_empty() && !env.queued(), "{:?}", env.events());
    }

    /// The process that was asked about is replaced, at once and through the queue: the queued exit ends it, and the fire
    /// that finds it gone starts the seat instead of refusing the process its own exit ended.
    #[test]
    fn expect_pid_that_is_the_seats_live_process_is_replaced() {
        let env = Env::new("expect-now", "", true, true, json!({}));
        let (rc, text) = env.relaunch(&["--now", "why", "--expect-pid", "888"]);
        assert_eq!(rc, 0, "{text}");
        assert!(env.events().iter().any(|e| e.starts_with("start")), "{:?}", env.events());

        let env = Env::claude("expect-queue", &quiet_session());
        let (rc, text) = env.relaunch(&["--expect-pid", "888", "--why", "stale binary"]);
        assert_eq!(rc, 0, "{text}");
        assert!(env.queued(), "{text}");
        env.exit();
        let said = env.tick();
        assert!(said.iter().any(|s| s.contains("queued relaunch fired")), "{said:?}");
        assert!(env.events().iter().any(|e| e.starts_with("start")) && !env.queued(), "{:?}", env.events());
    }

    /// A relaunch lost with its resident after its stop is finished on replay: its `--expect-pid` was held before the stop,
    /// and that process is the one the lost relaunch ended.
    #[test]
    fn a_lost_relaunch_with_expect_pid_is_finished_once_its_process_is_gone() {
        let env = Env::claude("expect-lost", &quiet_session());
        let doc = json!({"seat": "me", "args": ["me", "--now", "why", "--expect-pid", "888"], "by": "lead", "at": "2026-12-15T12:00:00Z", "how": "now",
                         "resident": {"pid": 2_147_480_000_i64, "born": 1}});
        fs::write(env.root.join("_global/fleetd-front/seats/me.aabbcc.relaunch.pending"), serde_json::to_vec(&doc).unwrap()).unwrap();
        env.exit();
        let said = env.duty.lost_relaunches_as_kernel();
        assert!(said.iter().any(|s| s.contains("relaunched again (rc 0)")), "{said:?}");
        assert!(env.events().iter().any(|e| e.starts_with("start")), "{:?}", env.events());
    }

    /// TOOTH (gen3 verbs.py _relaunch, the vendor twin of the claude refusal): a seat on a conversation its start would not
    /// resume is not relaunched onto a fresh one.
    #[test]
    fn a_vendor_seat_whose_start_would_drop_its_session_is_refused() {
        let env = Env::new("no-resume", "", true, true, json!({}));
        let path = env.root.join("_global/fleetd-front/seats/me.json");
        let mut doc: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        doc.as_object_mut().unwrap().remove("cli");
        doc["agent_cmd"] = json!("some-agent --tui");
        fs::write(&path, doc.to_string()).unwrap();
        for words in [&["--no-drain"][..], &[], &["--dry-run"]] {
            let (rc, text) = env.relaunch(words);
            assert_eq!(rc, 1, "{words:?}: {text}");
            assert!(text.contains(&format!("me holds session {SID} and its start would not resume it")) && text.contains("nothing was queued"), "{words:?}: {text}");
        }
        assert!(env.events().is_empty() && !env.queued(), "{:?}", env.events());
    }

    /// TOOTH (gen3 verbs.py _relaunch `--session`): the session must be one this seat can resume: an id, with a transcript under
    /// its home, under the size at which Claude Code refuses every turn.
    #[test]
    fn a_session_with_no_transcript_is_refused_before_anything_is_stopped() {
        let env = Env::claude("session-none", &quiet_session());
        for words in [&["--no-drain"][..], &["--now"], &[], &["--dry-run"]] {
            let (rc, text) = env.relaunch(&[words, &["--session", OTHER]].concat());
            assert_eq!(rc, 1, "{words:?}: {text}");
            assert!(text.contains(&format!("no transcript for session {OTHER} under me's config home; nothing was queued")), "{words:?}: {text}");
            let (rc, text) = env.relaunch(&[words, &["--session", "not-an-id"]].concat());
            assert_eq!(rc, 2, "{words:?}: {text}");
            assert!(text.contains("--session wants a session id (a uuid), not "), "{words:?}: {text}");
        }
        let full = json!({"type": "assistant", "uuid": "a", "message": {"id": "m", "role": "assistant", "model": "claude-opus-4-1", "content": [{"type": "text", "text": "x"}],
                          "usage": {"input_tokens": 5, "cache_read_input_tokens": 990_000, "cache_creation_input_tokens": 0, "output_tokens": 10}}});
        fs::write(env.root.join("cfg/projects/p").join(format!("{OTHER}.jsonl")), tline(full)).unwrap();
        let (rc, text) = env.relaunch(&["--dry-run", "--session", OTHER]);
        assert_eq!(rc, 1, "{text}");
        assert!(text.contains("where Claude Code refuses every turn"), "{text}");
        fs::write(env.root.join("cfg/projects/p").join(format!("{OTHER}.jsonl")), quiet_session()).unwrap();
        let (rc, text) = env.relaunch(&["--dry-run", "--session", OTHER]);
        assert_eq!(rc, 0, "{text}");
        assert!(env.events().is_empty() && !env.queued(), "{:?}", env.events());
    }

    /// TOOTH (gen3 verbs.py _relaunch, `_live_session`): a claude seat whose record names no session comes back on the one its
    /// live process holds, at once and through the queue, which fires after that process has ended; with neither it refuses,
    /// since it would come back on a fresh conversation and call it a relaunch.
    #[test]
    fn a_claude_seat_with_no_recorded_session_resumes_its_live_one_or_is_refused() {
        let unnamed = |tag: &str| {
            let env = Env::claude(tag, &quiet_session());
            let path = env.root.join("_global/fleetd-front/seats/me.json");
            let mut doc: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            doc.as_object_mut().unwrap().remove("session");
            fs::write(&path, doc.to_string()).unwrap();
            env
        };
        let env = unnamed("session-unnamed");
        for words in [&["--no-drain"][..], &["--now"], &["--dry-run"], &[]] {
            let (rc, text) = env.relaunch(words);
            assert_eq!(rc, 1, "{words:?}: {text}");
            assert!(text.contains("me has no session on its record and no live process naming one") && text.contains("would start a fresh session"), "{words:?}: {text}");
        }
        assert!(env.events().is_empty() && !env.queued(), "{:?}", env.events());

        let env = unnamed("session-live");
        {
            let mut census = env.census.lock().unwrap();
            let row = &mut census.rows[0];
            (row.cli, row.kind, row.session, row.session_via) = ("claude", Kind::Anthropic, Some(SID.into()), Some("harness"));
        }
        let (rc, text) = env.relaunch(&["--dry-run"]);
        assert_eq!(rc, 0, "{text}");
        assert!(text.contains(&format!("--resume {SID}")), "{text}");
        let (rc, text) = env.relaunch(&["--force"]);
        assert_eq!(rc, 0, "{text}");
        env.exit();
        let said = env.tick();
        assert!(said.iter().any(|s| s.contains("queued relaunch fired")), "{said:?}");
        let line = env.host.seen.lock().unwrap().starts.last().map(|s| format!("{s:?}")).unwrap_or_default();
        assert!(line.contains(SID), "the fire resumes the session its process held: {line}");
    }

    /// TOOTH: `--dry-run --json` is one document with gen3's keys; its env is names, never a value.
    #[test]
    fn a_json_plan_is_json() {
        let env = Env::claude("plan-json", &quiet_session());
        let (rc, text) = env.relaunch(&["--dry-run", "--json", "--now", "stale tree"]);
        assert_eq!(rc, 0, "{text}");
        let doc: Value = serde_json::from_str(&text).unwrap_or_else(|e| panic!("{e}: {text}"));
        let keys: Vec<&str> = doc.as_object().unwrap().keys().map(String::as_str).collect();
        for key in ["seat", "session", "moved_from", "how", "cwd", "env", "seat_env", "first_turn", "drain", "now", "why", "harness", "fab_jobs"] {
            assert!(keys.contains(&key), "{key}: {text}");
        }
        assert_eq!((&doc["seat"], &doc["session"], &doc["now"], &doc["drain"], &doc["why"]), (&json!("me"), &json!(SID), &json!(true), &json!(false), &json!("stale tree")), "{text}");
        assert!(doc["env"].as_array().is_some_and(|names| !names.is_empty() && names.iter().all(|n| n.as_str().is_some_and(crate::recipe::valid_env_name))), "{text}");
        assert!(env.events().is_empty(), "{:?}", env.events());
    }
    // ---- fleet chooses the session id of a family that cannot report one (opencode2) ----

    /// The session id shape opencode2 takes: `ses` then hex, 24 or more characters after the prefix.
    fn is_opencode_session(id: &str) -> bool {
        id.strip_prefix("ses_").is_some_and(|hex| hex.len() >= 24 && hex.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()))
    }

    /// The opencode seat `seat` on this estate: the vendor CLI row with its own launch line, and a recorded session
    /// when `session` names one. Its seat-scoped store lives under `<global>/seats`, which a start's config render wants, and
    /// it holds its own key file: without one a hookless seat's spawn is refused.
    fn opencode_seat(env: &Env, seat: &str, session: Option<&str>) -> Value {
        let global = env.root.join("_global");
        fs::create_dir_all(global.join("seats")).unwrap();
        fs::create_dir_all(global.join("keys")).unwrap();
        fs::write(global.join("keys").join(format!("{seat}.json")), "{\"public_key_hex\":\"0011223344556677\"}\n").unwrap();
        let work = env.root.join("repo");
        let mut rec = json!({"v": 2, "seat": seat, "harness": "vendor-cli", "cli": "opencode", "family": "opencode",
            "pane_host": "double", "handle": "pane-1", "worktree": work.to_string_lossy(),
            "agent_cmd": format!("cd {} && exec opencode --standalone --auto", work.display()),
            "model": "m1-free"});
        if let Some(s) = session { rec["session"] = json!(s); }
        fs::write(global.join("fleetd-front/seats").join(format!("{seat}.json")), rec.to_string()).unwrap();
        rec
    }

    fn recorded_session(env: &Env, seat: &str) -> Option<String> {
        env.duty.register().get_map(seat).unwrap().unwrap().get("session").and_then(Value::as_str).map(str::to_owned)
    }

    /// The line of each start the double was handed, in order.
    fn start_lines(env: &Env) -> Vec<String> {
        env.host.seen.lock().unwrap().starts.iter().map(|s| s.line.clone()).collect()
    }

    /// A FRESH start of a shaped family mints one id and names it BOTH on the line the pane runs and in the record's
    /// one start write: before this, an opencode seat's record named no session, so it could never come back by itself.
    #[test]
    fn opencode_a_fresh_start_mints_the_id_its_line_and_record_share() {
        let env = Env::new("oc-mint", "", false, true, json!({}));
        *env.census.lock().unwrap() = Census::default();
        opencode_seat(&env, "oc", None);
        let (rc, text) = env.seat(&["spawn", "oc", "--no-first-turn"]);
        assert_eq!(rc, 0, "{text}");
        let id = recorded_session(&env, "oc").expect("the record names the minted session");
        assert!(is_opencode_session(&id), "the row's shape with random hex: {id}");
        let line = start_lines(&env).remove(0);
        assert!(line.contains(&format!("--session {id}")), "the line resumes the id the record names ({id}): {line}");
    }

    /// The SECOND start of that seat resumes the id the first recorded, on its own line and with no other id.
    #[test]
    fn opencode_a_second_start_resumes_the_id_the_first_recorded() {
        let env = Env::new("oc-resume", "", false, true, json!({}));
        *env.census.lock().unwrap() = Census::default();
        opencode_seat(&env, "oc", None);
        let (rc, text) = env.seat(&["spawn", "oc", "--no-first-turn"]);
        assert_eq!(rc, 0, "{text}");
        let id = recorded_session(&env, "oc").expect("the first start recorded its minted session");
        let (rc, text) = env.seat(&["resume", "oc", "--no-first-turn"]);
        assert_eq!(rc, 0, "{text}");
        let lines = start_lines(&env);
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(lines[1].contains(&format!("--session {id}")), "the second start resumes {id}: {}", lines[1]);
        assert_eq!(recorded_session(&env, "oc").as_deref(), Some(id.as_str()), "the record keeps the one id");
    }

    /// The mint is row data: only the opencode row names a shape. A family that names none renders its line byte for
    /// byte as it did before (a devin fresh start is pinned here), and gets no session words.
    #[test]
    fn opencode_only_the_shaped_family_mints_and_another_family_renders_byte_for_byte() {
        // Seats started with no key, the operator's choice, so the pinned line names no key file.
        let env = Env::new("oc-shape", "", false, true, json!({"seats.key_dir": ""}));
        *env.census.lock().unwrap() = Census::default();
        opencode_seat(&env, "oc", None);
        let (rc, text) = env.seat(&["spawn", "oc", "--no-first-turn"]);
        assert_eq!(rc, 0, "{text}");
        let line = start_lines(&env).remove(0);
        let id = line.split("--session ").nth(1).and_then(|w| w.split_whitespace().next()).unwrap_or_default();
        assert!(is_opencode_session(id), "the shaped family's fresh line carries a minted id: {line}");
        let (rc, text) = env.seat(&["spawn", "me", "--no-first-turn"]);
        assert_eq!(rc, 0, "{text}");
        let line = start_lines(&env).remove(1);
        assert_eq!(with_paths_normalized(&line), DEVIN_FRESH_START_LINE, "the devin line is unchanged, byte for byte");
        assert!(!line.contains("--session") && !line.contains("ses_"), "a family with no shape gets no session words: {line}");
    }

    /// `line` with every absolute path replaced by `{path}`: the estate root, fab's home and the job's gh home differ
    /// per run, and none of them is something the mint could change.
    fn with_paths_normalized(line: &str) -> String {
        line.split(' ').map(|word| match word.split_once('=') {
            Some((key, value)) if value.starts_with('/') => format!("{key}={{path}}"),
            _ if word.starts_with('/') => "{path}".to_owned(),
            _ => word.to_owned(),
        }).collect::<Vec<_>>().join(" ")
    }

    /// A family without the shape renders exactly this line (captured before the mint existed; paths normalized).
    const DEVIN_FRESH_START_LINE: &str = r#"exec env -u CLAUDE_CODE_CHILD_SESSION -u CLAUDE_CODE_SESSION_ID -u CLAUDE_CODE_BRIDGE_SESSION_ID -u ANTHROPIC_BASE_URL -u ANTHROPIC_AUTH_TOKEN -u ANTHROPIC_API_KEY -u FLEET_FOLLOW_ACCOUNT -u FLEET_WORK_INTEGRATOR -u FAB_WORK_INTEGRATOR -u MELD_WORK_INTEGRATOR -u DEEPSEEK_API_KEY -u GROK_API_KEY -u XAI_API_KEY -u BUILDERS_MCP_KEY_CLAUDE -u BUILDERS_MCP_KEY -u BUILDERS_MCP_KEY_CODEX -u FLEET_INHERITED_PROFILE -u MELD_AGENT_PROFILE -u FLEET_CHAT_ROOM -u FLEET_CHAT_ROOM_SOURCE -u MELD_CHAT_ROOM -u MELD_CHAT_ROOM_SOURCE -u FLEET_EVAL_CONFIG_DIR -u FLEET_SEAT_ROLE FAB_HOME={path} FLEETD_SOCK={path} FLEET_AGENT_HARNESS=devin FLEET_CELL_PROFILE=me FLEET_CHAT_NAME=me FLEET_HOME={path} FLEET_LSP_LEDGER={path} FLEET_LSP_MEMORY_MAX_MB=2048 FLEET_MODEL_BACKEND=vendor-cli FLEET_MODEL_ID=swe-2-flash FLEET_SEAT_HARNESS=vendor-cli FLEET_STATE_ROOT={path} GH_CONFIG_DIR={path} {path} -c devin"#;

    /// The boot pass brings a dead opencode seat back: its record names the id its fresh start minted, so the member
    /// reads Crashed and resumes on that id like every other family.
    #[test]
    fn opencode_the_boot_pass_resumes_a_dead_seat() {
        let mut env = Env::new("oc-boot", "", false, true, json!({}));
        *env.census.lock().unwrap() = Census::default();
        opencode_seat(&env, "oc", None);
        let (rc, text) = env.seat(&["spawn", "oc", "--no-first-turn"]);
        assert_eq!(rc, 0, "{text}");
        let id = recorded_session(&env, "oc").expect("the fresh start recorded the id");
        // The seat the boot pass starts: one opencode process in the new pane, seen only once a start was handed over.
        let proc_dir = env.root.join("proc").join("999");
        fs::create_dir_all(&proc_dir).unwrap();
        let mut stat = vec!["S".to_owned(), "1".to_owned()];
        stat.extend((0..17).map(|_| "0".to_owned()));
        stat.extend(["77".to_owned(), "0".to_owned(), "0".to_owned()]);
        fs::write(proc_dir.join("stat"), format!("999 (opencode) {}", stat.join(" "))).unwrap();
        let row = Row {
            pid: 999, ppid: LEADER, starttime: 77, comm: "opencode".into(), kind: Kind::Vendor, cli: "vendor",
            seat: Some("oc".into()), home: None, session: None, session_via: None, attribution: "env", family_env: None, session_shared: false, harness_pid: None,
            cwd: None, pane: Some("pane-new".into()), leader: Some(LEADER), parent_pid: None, headless: false, child: false,
        };
        let seen = env.host.seen.clone();
        env.duty.census_fn = Some(Arc::new(move |_| {
            if seen.lock().unwrap().starts.len() < 2 { return Census::default(); }
            let mut census = Census::default();
            census.rows.push(row.clone());
            census.by_seat.insert("oc".into(), vec![row.pid]);
            census
        }));
        // The pre-boot live set names it, so its absence is expected and reads Crashed, not Asleep.
        let live_dir = env.root.join("_global/.state/resume-live-set");
        fs::create_dir_all(&live_dir).unwrap();
        fs::write(live_dir.join("before-the-cut.json"), json!({"seats": {"oc": {}}}).to_string()).unwrap();
        let cfgp = crate::wake::boot::PassConfig { btime: Some(1.0e9), now: 1.0e9, resume_tries_per_boot: 2, reattach_orphans: false, held: false, has_drain_manifest: false };
        let members = vec!["oc".to_owned()];
        let mut hooks = crate::waketick::tick_hooks(&env.duty, &members);
        let step = crate::waketick::boot_acts(&env.duty, "boot-after-the-cut", &cfgp, &members, &mut hooks).unwrap_or_else(|why| panic!("{why}"));
        let row = step.rows.iter().find(|r| r.seat == "oc").unwrap_or_else(|| panic!("no row for oc: {:?}", step.rows));
        assert_eq!(row.action, crate::wake::boot::Action::Resumed, "{:?}", step.rows);
        let lines = start_lines(&env);
        assert!(lines.len() >= 2 && lines.last().unwrap().contains(&format!("--session {id}")), "the boot resume carries {id}: {lines:?}");
    }

    /// An opencode seat `oc` on its recorded session, whose process table is the real walk over this estate's /proc.
    fn opencode_on_a_real_walk(tag: &str) -> Env {
        let mut env = Env::new(tag, "", false, true, json!({"seats.start_confirm_s": 0.2, "seats.start_confirm_poll_s": 0.05}));
        opencode_seat(&env, "oc", Some("ses_0123456789abcdef01234567"));
        fs::remove_dir_all(&env.host.old_proc).unwrap();
        env.duty.census_fn = None;
        env
    }

    /// One process as /proc shows it, in the session `LEADER` leads, on a terminal with `front` in front.
    fn process(env: &Env, pid: i32, ppid: i32, front: i32, words: &[&str], stdin: &str) {
        let dir = env.root.join("proc").join(pid.to_string());
        fs::create_dir_all(dir.join("fd")).unwrap();
        let comm = words[0].rsplit('/').next().unwrap();
        fs::write(dir.join("stat"), format!("{pid} ({comm}) S {ppid} {pid} {LEADER} 34839 {front} {}50 0 0", "0 ".repeat(13))).unwrap();
        fs::write(dir.join("cmdline"), words.join("\0") + "\0").unwrap();
        fs::write(dir.join("environ"), "FLEET_CHAT_NAME=oc\0").unwrap();
        for (name, target) in [("cwd", "/"), ("exe", words[0]), ("fd/0", stdin)] { std::os::unix::fs::symlink(target, dir.join(name)).unwrap(); }
    }

    /// RED ON MAIN (12-15): the record's cli says opencode, and the program it starts runs as `opencode2` with a headless
    /// `opencode serve` under it. A relaunch read the seat gone and started a second one beside it.
    #[test]
    fn a_relaunch_ends_a_live_cli_that_runs_under_its_familys_other_name() {
        let env = opencode_on_a_real_walk("oc-second-name");
        process(&env, OLD_PID, 1, OLD_PID, &["/opt/bin/opencode2", "--standalone"], "/dev/pts/9");
        process(&env, 890, OLD_PID, OLD_PID, &["/opt/opencode", "serve", "--stdio"], "pipe:[1]");
        let census = env.duty.walk_census();
        assert_eq!(census.by_seat.get("oc"), Some(&vec![OLD_PID]), "the walk names the seat's one main: {:?}", census.rows);
        let record = env.duty.register().get_map("oc").unwrap().unwrap();
        assert_eq!(crate::wake::relaunch::process_gone("oc", &record, &census, env.duty.proc_root()), crate::wake::relaunch::ProcessGone::Live);
        let (rc, text) = env.words(&["seat", "relaunch", "oc", "--no-drain", "--no-first-turn"]);
        assert_eq!((rc, env.events()), (0, vec!["stop pane-1".to_owned(), "start old_alive=false".to_owned()]), "{text}");
    }

    /// 12-15: the queue told a seat whose family names no exit text to use `--now`, and `--now` then refused it. Every
    /// answer names the form that works for the family, and a family with an exit text is still told `--now`.
    #[test]
    fn every_answer_names_the_relaunch_its_family_takes() {
        let env = opencode_on_a_real_walk("oc-advice");
        let path = env.root.join("_global/settings.json");
        let mut settings: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        settings["seats.relaunch_drain_s"] = json!(0);
        fs::write(&path, settings.to_string()).unwrap();
        process(&env, OLD_PID, 1, OLD_PID, &["/opt/bin/opencode2", "--standalone"], "/dev/pts/9");
        let works = "fleet seat relaunch oc --no-drain";
        let (rc, queued) = env.words(&["seat", "relaunch", "oc", "--no-first-turn"]);
        assert!(rc == 0 && queued.contains("queued") && queued.contains(works) && !queued.contains("--now"), "{queued}");
        std::thread::sleep(Duration::from_millis(20));
        let overdue = env.duty.queued_relaunches_as_kernel().join("\n");
        assert!(overdue.contains("stays queued") && overdue.contains(works) && !overdue.contains("--now"), "{overdue}");
        let (rc, refused) = env.words(&["seat", "relaunch", "oc", "--now", "why"]);
        assert!(rc == 1 && refused.contains("names no exit text") && refused.contains(works), "{refused}");
        assert!(env.events().is_empty(), "{:?}", env.events());

        let env = Env::new("dv-advice", "", true, true, json!({}));
        let (rc, queued) = env.relaunch(&[]);
        assert!(rc == 0 && queued.contains("fleet seat relaunch me --now \"WHY\"") && !queued.contains("--no-drain"), "{queued}");
    }

    /// The same CLI brought back with no seat name on it may be the seat, under either name: nothing starts beside it.
    #[test]
    fn a_relaunch_beside_a_nameless_cli_of_its_family_starts_nothing() {
        for cli in ["/opt/bin/opencode", "/opt/bin/opencode2"] {
            let env = opencode_on_a_real_walk("oc-nameless");
            process(&env, OLD_PID, 1, OLD_PID, &[cli, "--standalone"], "/dev/pts/9");
            fs::write(env.root.join("proc").join(OLD_PID.to_string()).join("environ"), "TERM=x\0").unwrap();
            let (rc, text) = env.words(&["seat", "relaunch", "oc", "--no-drain", "--no-first-turn"]);
            assert_eq!((rc, env.events()), (1, vec![]), "{cli}: {text}");
            assert!(text.contains("a process no seat names may be this seat"), "{cli}: {text}");
        }
    }

    /// A live pane that runs a program fleet has no name for may be the seat: the relaunch says so and starts nothing, and
    /// the way out it names works.
    #[test]
    fn a_relaunch_over_an_unknown_program_in_the_seats_pane_starts_nothing() {
        for case in ["it leads the pane", "a shell started it", "only the host names it"] {
            let env = opencode_on_a_real_walk("oc-unknown-name");
            match case {
                "it leads the pane" => process(&env, LEADER, 1, LEADER, &["/opt/bin/newcli"], "/dev/pts/9"),
                "a shell started it" => {
                    process(&env, LEADER, 1, OLD_PID, &["/bin/bash"], "/dev/pts/9");
                    process(&env, OLD_PID, LEADER, OLD_PID, &["/opt/bin/newcli"], "/dev/pts/9");
                }
                _ => env.host.seen.lock().unwrap().pane = Some(Pane { handle: "pane-1".into(), alive: true, agent: Some("newcli".into()), ..Pane::default() }),
            }
            let (rc, text) = env.words(&["seat", "relaunch", "oc", "--no-drain", "--no-first-turn"]);
            assert_eq!((rc, env.events()), (1, vec![]), "{case}: {text}");
            assert!(text.contains("pane-1 is live on double, running newcli") && text.contains("UNKNOWN") && text.contains("fleet seat stop oc"), "{case}: {text}");
            let (rc, text) = env.words(&["seat", "stop", "oc"]);
            assert_eq!((rc, env.events()), (0, vec!["stop pane-1".to_owned()]), "{case}: {text}");
        }
    }

    /// A pane that could not be read is no pane proved empty: the relaunch names the read that failed and starts nothing.
    /// Each case hides the same live program, which the census has no name for.
    #[test]
    fn a_relaunch_over_a_pane_that_did_not_read_starts_nothing() {
        let mut wrong = Vec::new();
        for (case, says) in [("the list failed", "did not list its panes"), ("its foreground did not read", "what runs in front of it did not read"),
                             ("its host names no leader", "names no leader process")] {
            let env = opencode_on_a_real_walk("oc-unread");
            match case {
                "the list failed" => env.host.seen.lock().unwrap().list_fails = true,
                // The program in front is a pid /proc does not show.
                "its foreground did not read" => process(&env, LEADER, 1, OLD_PID, &["/bin/bash"], "/dev/pts/9"),
                _ => env.host.seen.lock().unwrap().pane = Some(Pane { handle: "pane-1".into(), alive: true, shell: true, ..Pane::default() }),
            }
            for words in [&["--no-drain"][..], &[]] {
                let all = [&["seat", "relaunch", "oc", "--no-first-turn"], words].concat();
                let (rc, text) = env.words(&all);
                let refused = rc == 1 && env.events().is_empty() && text.contains(says) && text.contains("UNKNOWN") && text.contains("ask again");
                if !refused { wrong.push(format!("{case} {words:?}: rc {rc} {:?}: {}", env.events(), text.chars().take(120).collect::<String>())); }
            }
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }

    #[test]
    fn a_session_move_over_an_unreadable_pane_starts_nothing() {
        let env = Env::claude("session-unread-pane", &quiet_session());
        fs::write(env.root.join("cfg/projects/p").join(format!("{OTHER}.jsonl")), quiet_session()).unwrap();
        env.exit();
        env.host.seen.lock().unwrap().pane = Some(Pane { handle: "pane-1".into(), alive: true, shell: true, ..Pane::default() });
        let (rc, text) = env.relaunch(&["--session", OTHER, "--no-first-turn"]);
        assert!(rc == 1 && env.events().is_empty() && text.contains("names no leader process") && text.contains("UNKNOWN"),
                "rc={rc} text={text} events={:?}", env.events());
    }

    /// The host gives a pane a new handle when it restarts; the record's lasting pane key still finds it.
    #[test]
    fn a_relaunch_finds_the_seats_pane_by_its_key_under_a_new_handle() {
        for (front, starts) in [("/opt/bin/newcli", 0), ("/bin/bash", 1)] {
            let env = opencode_on_a_real_walk("oc-new-handle");
            env.duty.register().update_map("oc", |rec| { rec.insert("pane_key".into(), json!("tab:leaf")); true }).unwrap();
            process(&env, LEADER, 1, LEADER, &[front], "/dev/pts/9");
            env.host.seen.lock().unwrap().pane = Some(Pane { handle: "pane-9".into(), alive: true, leader: Some(i64::from(LEADER)), pane_key: Some("tab:leaf".into()), ..Pane::default() });
            let (rc, text) = env.words(&["seat", "relaunch", "oc", "--no-drain", "--no-first-turn"]);
            assert_eq!((rc, env.events().len()), (1 - starts as i64, starts), "{front}: {text}");
            assert!(starts == 1 || text.contains("pane-9 is live on double, running newcli"), "{front}: {text}");
        }
    }

    /// A pane that is dead, or holds only a shell at its prompt (whatever agent its host last named there) or the very
    /// `fleet` that asks, runs no seat: the relaunch starts it.
    #[test]
    fn a_relaunch_over_a_dead_pane_or_a_bare_shell_starts_the_seat() {
        for case in ["dead", "its host lists it no more", "its process ended", "a shell at its prompt", "fleet itself"] {
            let env = opencode_on_a_real_walk("oc-gone");
            let handle = if case == "its host lists it no more" { "pane-7" } else { "pane-1" };
            let pane = Pane { handle: handle.into(), alive: case != "dead", agent: Some("opencode2".into()), leader: Some(i64::from(LEADER)), ..Pane::default() };
            match case {
                "a shell at its prompt" => process(&env, LEADER, 1, LEADER, &["/bin/bash"], "/dev/pts/9"),
                "fleet itself" => {
                    process(&env, LEADER, 1, OLD_PID, &["/bin/bash"], "/dev/pts/9");
                    process(&env, OLD_PID, LEADER, OLD_PID, &["/opt/bin/fleet", "seat", "relaunch", "oc"], "/dev/pts/9");
                }
                _ => {}
            }
            env.host.seen.lock().unwrap().pane = Some(pane);
            let (rc, text) = env.words(&["seat", "relaunch", "oc", "--no-drain", "--no-first-turn"]);
            assert_eq!(rc, 0, "{case}: {text}");
            assert_eq!(env.events().iter().filter(|e| e.starts_with("start")).count(), 1, "{case}: {text}");
        }
    }

    /// A `fleet seat launch` execs in the caller's shell, so its one record write (the release note) carries the
    /// minted id its exec argv resumes: a later resume of that seat finds it.
    #[test]
    fn opencode_a_launch_records_the_id_its_exec_carries() {
        let env = Env::new("oc-launch", "", false, true, json!({}));
        *env.census.lock().unwrap() = Census::default();
        opencode_seat(&env, "oc", None);
        let (rc, text) = env.seat(&["launch", "oc", "--no-first-turn"]);
        assert_eq!(rc, 0, "{text}");
        let id = recorded_session(&env, "oc").expect("a launch records the id it execs");
        assert!(is_opencode_session(&id), "the row's shape with random hex: {id}");
    }

    /// A `--print` run shows a line but writes nothing into the record: the id it would mint never replaces a recorded one.
    #[test]
    fn opencode_a_print_run_mints_nothing_into_the_record() {
        let env = Env::new("oc-print", "", false, true, json!({}));
        opencode_seat(&env, "oc", Some(SID));
        let (rc, text) = env.seat(&["spawn", "oc", "--print"]);
        assert_eq!(rc, 0, "{text}");
        let line = text.lines().next().unwrap_or_default();
        assert!(!line.contains("--session"), "a print run mints nothing, so its line shows no session: {line}");
        assert_eq!(recorded_session(&env, "oc").as_deref(), Some(SID), "a print run leaves the recorded session");
        assert!(env.host.seen.lock().unwrap().starts.is_empty(), "a print run starts nothing");
    }

    /// A caller's own session word beside the minted id refuses: one session per start, as the claude passthrough does.
    #[test]
    fn opencode_a_callers_session_word_beside_a_minted_id_refuses() {
        let env = Env::new("oc-extra", "", false, true, json!({}));
        *env.census.lock().unwrap() = Census::default();
        opencode_seat(&env, "oc", None);
        const T: &str = "ses_other000000000000000000000000000";
        for extra in [vec!["--session", T], vec!["--continue"]] {
            let mut words = vec!["spawn", "oc", "--no-first-turn", "--"];
            words.extend(extra.iter().copied());
            let (rc, text) = env.seat(&words);
            assert_eq!(rc, 1, "{words:?} refuses: {text}");
            assert!(text.contains("one session per start"), "{words:?} names the rule: {text}");
        }
    }

}



#[cfg(test)]
mod park_seams_tests {
    use super::*;
    use crate::census::Census;
    use crate::lifecycle::{episode_id, park_binding};
    use crate::wake::rebind::PaneInfo;
    use crate::wallpark::Seams;
    use std::fs;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::Arc;

    static SEQ: AtomicU64 = AtomicU64::new(0);
    const RESET: f64 = 1_764_777_600.0; // 2025-12-03T16:00:00Z

    fn scratch(tag: &str) -> (PathBuf, PathBuf, PathBuf, PathBuf) {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!("gen5-d2-parkseams-{tag}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let global = root.join("_global");
        let state_root = global.join("fleetd-front");
        let chat_dir = state_root.join("chat");
        for d in [&global, &state_root.join("seats"), &chat_dir] {
            fs::create_dir_all(d).unwrap();
        }
        (root, global, state_root, chat_dir)
    }

    #[test]
    fn park_seams_lease_free_reads_global_and_chat_books_and_fails_closed() {
        let (root, global, state_root, chat_dir) = scratch("lease");
        let now = RESET;
        let live_book = json!({
            "repo:lane": {"holder": "s1", "session": "sess-1", "lease": "l1", "fence": 1, "exp_wall": now + 3600.0, "ts": "2025-12-03T16:00:00Z"},
            "_fence": 1
        });
        let duty = SeatsDuty::new(&global, &state_root, Some(chat_dir.clone()));
        let register = duty.register();
        let seams = ParkSeams::new(&duty, &register, None, None, None, now);
        let book = global.join("chat/.claims.json");
        fs::create_dir_all(book.parent().unwrap()).unwrap();
        let put = |at: &Path, bytes: &[u8]| fs::write(at, bytes).unwrap();

        // 1. The book `fab work claim` writes holds the seat; a file of that name in another folder is no book.
        for other in [global.join(".claims.json"), chat_dir.join(".claims.json"), state_root.join(".claims.json")] {
            put(&other, &serde_json::to_vec(&live_book).unwrap());
        }
        assert_eq!(seams.lease_free("s1", &Map::new()), Some(true), "no custody book -> free");
        put(&book, &serde_json::to_vec(&live_book).unwrap());
        assert_eq!(seams.lease_free("s1", &Map::new()), Some(false), "a live lease in the custody book must hold");
        // 2. A lapsed grant holds nothing.
        put(&book, json!({"repo:lane": {"holder": "s1", "lease": "l1", "fence": 1, "exp_wall": now - 1.0, "exp_mono": 1e12}, "_fence": 1}).to_string().as_bytes());
        assert_eq!(seams.lease_free("s1", &Map::new()), Some(true), "a lapsed lease -> free");

        // 3. Path-traversal custody.claims_file -> None (fail-closed).
        fs::write(global.join("settings.json"), serde_json::to_vec(&json!({"custody.claims_file": "../evil.json"})).unwrap()).unwrap();
        assert_eq!(seams.lease_free("s1", &Map::new()), None, "path-traversal claims_file must fail closed");
        fs::remove_file(global.join("settings.json")).unwrap();

        // 4. Duplicate JSON member in the book -> None (decode_strict fail-closed).
        put(&book, br#"{"repo:lane":{"holder":"s1","exp_wall":1764781200},"repo:lane":{"holder":"other","exp_wall":1764781200},"_fence":1}"#);
        assert_eq!(seams.lease_free("s1", &Map::new()), None, "duplicate keys in claims book must fail closed");
        fs::remove_file(&book).unwrap();

        // 5. Unreadable old seats_root (symlink to regular file -> ENOTDIR) -> None (fail-closed).
        fs::write(global.join("not-a-dir"), b"not a dir").unwrap();
        std::os::unix::fs::symlink(global.join("not-a-dir"), global.join("seats")).unwrap();
        assert_eq!(seams.lease_free("s1", &Map::new()), None, "register.index I/O error must fail closed");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn park_seams_stop_pane_fails_closed_when_pane_inventory_errors() {
        let (root, global, state_root, chat_dir) = scratch("stop-pane");
        let duty = SeatsDuty::new(&global, &state_root, Some(chat_dir))
            .with_runtime(root.join("proc"), Arc::new(|_| Census::default()), Arc::new(|| Err("pane host unreachable".into())));
        let register = duty.register();
        let seams = ParkSeams::new(&duty, &register, None, None, None, RESET);
        let record: Map<String, Value> = json!({
            "seat": "s1", "harness": "claude-native", "session": "sess-1",
            "config_home": "/h/s1", "worktree": "/w", "pane_host": "orca", "handle": "pane-1"
        }).as_object().unwrap().clone();
        let err = seams.stop_pane("s1", &record).expect_err("read_panes Err must fail closed, never Ok(())");
        assert!(err.contains("pane inventory is UNKNOWN") && err.contains("pane host unreachable"), "unexpected error: {err}");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn wall_turns_releases_walls_lock_and_rereads_record_after_due_wake() {
        let (root, global, state_root, chat_dir) = scratch("wall-turns-f3");
        let now = RESET + 10.0;
        fs::write(global.join("settings.json"), serde_json::to_vec(&json!({
            "seats.wall_park_enabled": true,
            "seats.integrator_seat": "boss",
            "seats.pane_host": "headless",
            "seats.wall_continue_max_misses": 1
        })).unwrap()).unwrap();
        let panes_dir = state_root.join("panes");
        fs::create_dir_all(&panes_dir).unwrap();
        let log_path = panes_dir.join("pane_1.log");
        fs::write(&log_path, "Free usage limit reached · resets 6pm (UTC)\n").unwrap();
        fs::write(panes_dir.join("pane_1.json"), serde_json::to_vec(&json!({
            "handle": "pane_1", "pid": 4242, "start": 777, "log": log_path.to_string_lossy()
        })).unwrap()).unwrap();
        let mut record = json!({
            "seat": "s1", "harness": "vendor-cli", "cli": "opencode", "agent_cmd": "opencode",
            "worktree": "/w", "pane_host": "headless", "handle": "pane_1"
        });
        let binding = Value::Object(park_binding(&record));
        let process = json!({"pid": 4242, "starttime": 777});
        let id = episode_id(&binding, &process, &json!(RESET)).unwrap();
        record["wall_park"] = json!({"phase": "parked", "id": id, "binding": binding, "process": process, "reset_at": RESET, "hold": "watch"});
        fs::create_dir_all(root.join("proc/4242")).unwrap();
        fs::write(root.join("proc/4242/stat"), "4242 (opencode) S 1 1 1 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 777 0 0").unwrap();
        let mut census = Census::default();
        census.by_seat.insert("s1".into(), vec![4242]);
        let pane = PaneInfo { handle: "pane_1".into(), alive: true, leader: Some(100), title: None };
        let duty = SeatsDuty::new(&global, &state_root, Some(chat_dir))
            .with_runtime(root.join("proc"), Arc::new(move |_| census.clone()), Arc::new(move || Ok(vec![pane.clone()])));
        crate::record::put_map(&duty.register(), "s1", record.as_object_mut().unwrap()).unwrap();

        let held_during_io = AtomicBool::new(false);
        let fleet_held = || {
            if duty.walls.try_lock().is_err() {
                held_during_io.store(true, Ordering::SeqCst);
            }
            Some(false)
        };
        let lines = duty.wall_turns(now, None, Some(&fleet_held));
        assert!(!held_during_io.load(Ordering::SeqCst), "self.walls mutex must NOT be held across wall_park_due/observe I/O: {lines:?}");
        assert!(lines.iter().any(|l| l.contains("-> woken")), "due watch park must wake first: {lines:?}");
        assert!(lines.iter().any(|l| l.contains("a stated wall owes its turn")), "watcher must observe the new wall banner: {lines:?}");
        assert!(
            !lines.iter().any(|l| l.contains("only a retained parked/pending hold can take a longer reset")),
            "wall_park_observe must see the post-wake record, not call defer_reset on the stale pre-wake episode: {lines:?}"
        );
        let _ = fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod authored_teams_tests {
    //! gen3's `registry.json` reaches a front's global dir as a file link (gen3 deploy.py `lay_front_state`). The authored
    //! teams read the registry the link names; one that is present and does not read (a link loop) is an error the
    //! enrolment refuses on, never an empty roster.
    use super::authored_teams;
    use std::fs;
    use std::os::unix::fs::symlink;

    fn base(tag: &str) -> std::path::PathBuf {
        let n = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let b = std::env::temp_dir().join(format!("g5-authored-teams-{tag}-{}-{n}", std::process::id()));
        fs::create_dir_all(b.join("global")).unwrap();
        fs::create_dir_all(b.join("fab")).unwrap();
        b
    }

    #[test]
    fn a_fronts_registry_link_reads_its_teams_and_a_loop_is_never_an_empty_roster() {
        let b = base("link");
        let (global, fab) = (b.join("global"), b.join("fab"));
        fs::write(b.join("gen3-registry.json"), br#"{"version": 1, "projects": {"alpha": {"name": "alpha", "path": "/x/alpha"}}}"#).unwrap();
        fs::write(fab.join("registry-authored.json"),
            br#"{"version": 1, "projects": {"alpha": {"path": "/x/alpha", "team": {"v": 1, "members": [{"seat": "lead-1", "family": "claude", "role": "lead"}]}}}}"#).unwrap();
        symlink(b.join("gen3-registry.json"), global.join("registry.json")).unwrap();
        let got = format!("{:?}", authored_teams(&global, &fab));
        assert!(got.contains("lead-1"), "the linked registry's authored team reads: {got}");

        fs::remove_file(global.join("registry.json")).unwrap();
        symlink(global.join("loop-b"), global.join("registry.json")).unwrap();
        symlink(global.join("registry.json"), global.join("loop-b")).unwrap();
        let got = format!("{:?}", authored_teams(&global, &fab));
        assert!(got.starts_with("Err("), "a registry that does not read is an error, never an empty roster: {got}");
        let _ = fs::remove_dir_all(&b);
    }
}

#[cfg(test)]
mod settings_cache_rchar_tests {
    use super::*;
    use crate::host::Settings as HostSettings;
    use crate::recipe::Settings as RecipeSettings;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    static SEQ: AtomicUsize = AtomicUsize::new(0);

    struct CleanDir {
        root: PathBuf,
        settings: PathBuf,
    }

    impl Drop for CleanDir {
        fn drop(&mut self) {
            let _ = fs::set_permissions(&self.settings, fs::Permissions::from_mode(0o600));
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    fn thread_rchar() -> u64 {
        let text = fs::read_to_string("/proc/thread-self/io").expect("read /proc/thread-self/io");
        text.lines()
            .find_map(|l| l.strip_prefix("rchar:").and_then(|v| v.trim().parse::<u64>().ok()))
            .expect("rchar line in /proc/thread-self/io")
    }

    #[test]
    fn warm_verdicts_and_wall_turns_bound_settings_rchar_and_invalidate_on_edit_and_chmod() {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!("g5-settings-rchar-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("seats")).unwrap();
        fs::create_dir_all(root.join("chat")).unwrap();
        fs::create_dir_all(root.join("proc")).unwrap();
        let settings_path = root.join("settings.json");
        let _guard = CleanDir { root: root.clone(), settings: settings_path.clone() };

        let pad = "a".repeat(45_000);
        let initial = json!({
            "seats.hook_recent_s": 300,
            "seats.idle_owing_s": 600,
            "seats.beaconless_grace_s": 180,
            "seats.pane_tail_lines": 40,
            "seats.vendor_cli_model": ["agy=gemini-pro"],
            "_pad": pad,
        });
        fs::write(&settings_path, serde_json::to_vec(&initial).unwrap()).unwrap();

        let reg = crate::record::Register::new(root.join("seats"), root.join("seats")).with_global_dir(root.clone());
        let mut names = Vec::with_capacity(100);
        let mut live_census = crate::census::Census::default();
        for i in 0..100usize {
            let seat = format!("seat-{i:03}");
            let rec = if i < 50 {
                let pid = 50_000 + i as i32;
                live_census.by_seat.insert(seat.clone(), vec![pid]);
                live_census.rows.push(crate::census::Row {
                    pid,
                    ppid: 1,
                    starttime: 100 + i as u64,
                    comm: "claude".to_owned(),
                    kind: crate::census::Kind::Anthropic,
                    cli: "claude",
                    seat: Some(seat.clone()),
                    home: None,
                    session: Some(format!("sess-{i:03}")),
                    session_via: Some("harness"),
                    attribution: "env",
                    family_env: None,
                    session_shared: false,
                    harness_pid: None,
                    cwd: None,
                    pane: None,
                    leader: Some(pid),
                    parent_pid: None,
                    headless: false,
                    child: false,
                });
                json!({
                    "seat": seat,
                    "harness": "claude-native",
                    "session": format!("sess-{i:03}"),
                    "started_at": 1_700_000_000.0_f64,
                })
            } else {
                json!({
                    "seat": seat,
                    "harness": "vendor-cli",
                    "pane_host": "headless",
                    "handle": format!("h-{i:03}"),
                })
            };
            let Value::Object(mut map) = rec else { unreachable!() };
            crate::record::put_map(&reg, &seat, &mut map).unwrap();
            names.push(seat);
        }

        // Advance the test clock past the 2.0s racy_s settle window so settings.json is eligible for caching.
        let clk = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(3));

        let census_arc = Arc::new(live_census);
        let duty = SeatsDuty::new(&root, &root, Some(root.join("chat"))).with_runtime(
            root.join("proc"),
            Arc::new(move |_| (*census_arc).clone()),
            Arc::new(|| Ok(Vec::new())),
        );

        // Warm-up pass populates the stat-keyed cache.
        let warm = duty.verdicts(&names);
        assert_eq!(warm.len(), 100);
        let _ = duty.wall_turns(1_700_000_500.0, None, None);

        // Measured warm pass: verdicts + wall_turns over 100 seats must stay <= 256 KiB rchar.
        let before = thread_rchar();
        let got = duty.verdicts(&names);
        let _ = duty.wall_turns(1_700_000_500.0, None, None);
        let delta = thread_rchar().saturating_sub(before);
        eprintln!("SETTINGS_CACHE_RCHAR_AFTER={delta}");
        assert_eq!(got.len(), 100);
        assert!(
            delta <= 256 * 1024,
            "warm verdicts+wall_turns over 100 seats read {delta} bytes rchar (limit 262144 bytes)"
        );

        // Drop the test-clock shift before testing live invalidation inside the racy window.
        drop(clk);

        // Chmod 0000 on the cached settings.json must invalidate immediately (no stale positive cache).
        fs::set_permissions(&settings_path, fs::Permissions::from_mode(0o000)).unwrap();
        assert!(read_settings_map(&root).is_err(), "chmod 0000 settings.json must error, not return stale cache");
        assert!(
            (DutyHostSettings { global: &root, state_root: &root }).get("seats.pane_tail_lines").is_err(),
            "DutyHostSettings must error on chmod 0000 settings.json"
        );
        assert!(
            matches!(
                (DutyRecipeSettings { global: &root }).setting("seats.vendor_cli_model"),
                crate::recipe::Lookup::Unreadable(_)
            ),
            "DutyRecipeSettings must return Unreadable on chmod 0000 settings.json"
        );

        // Restore permissions and edit settings.json: new values must be visible immediately.
        fs::set_permissions(&settings_path, fs::Permissions::from_mode(0o600)).unwrap();
        let updated = json!({
            "seats.hook_recent_s": 777,
            "seats.pane_tail_lines": 99,
            "seats.vendor_cli_model": ["agy=gemini-next"],
            "_pad": pad,
        });
        fs::write(&settings_path, serde_json::to_vec(&updated).unwrap()).unwrap();
        assert_eq!(read_setting(&root, "seats.hook_recent_s"), Some(json!(777)));
        assert_eq!(
            (DutyHostSettings { global: &root, state_root: &root }).get("seats.pane_tail_lines").unwrap(),
            json!(99)
        );
        assert_eq!(
            (DutyRecipeSettings { global: &root }).setting("seats.vendor_cli_model"),
            crate::recipe::Lookup::Value(json!(["agy=gemini-next"]))
        );
    }
}

#[cfg(test)]
mod duty_host_settings_tests {
    use super::*;
    use crate::host::Settings as _;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static SEQ: AtomicUsize = AtomicUsize::new(0);

    /// A fresh global dir holding `settings` as its settings.json, removed when dropped.
    struct Home(PathBuf);
    impl Home {
        fn new(settings: Value) -> Self {
            let root = std::env::temp_dir().join(format!("duty-host-settings-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
            std::fs::create_dir_all(&root).unwrap();
            std::fs::write(root.join("settings.json"), serde_json::to_vec(&settings).unwrap()).unwrap();
            Home(root)
        }
    }
    impl Drop for Home {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// 12-08: duty 2's settings answered `seats.orca_user_data` with "", so the Orca adapter a duty builds read its
    /// runtime metadata at `/orca-runtime.json` and its daemon log at `logs/daemon.log` (cwd-relative). Both resolve
    /// under the configured user-data dir, and with none configured under the shipped one, never at the root.
    #[test]
    fn duty_orca_runtime_and_daemon_log_resolve_under_the_orca_user_data_dir() {
        let configured = Home::new(json!({}));
        let user_data = configured.0.join("orca-data");
        std::fs::write(configured.0.join("settings.json"), serde_json::to_vec(&json!({"seats.orca_user_data": user_data.to_string_lossy()})).unwrap()).unwrap();
        let shipped = Home::new(json!({}));
        let home_default = PathBuf::from(crate::host::orca::expand_home("~/.config/orca"));
        assert!(home_default.is_absolute() && home_default != Path::new("/.config/orca"), "the test needs a HOME: {home_default:?}");
        for (home, dir) in [(&configured, &user_data), (&shipped, &home_default)] {
            let orca = crate::host::orca::Orca::new(&DutyHostSettings { global: &home.0, state_root: &home.0 }).unwrap();
            // Debug spellings, so this reads the same on an adapter whose paths are a String or an Option<PathBuf>.
            let runtime = format!("{:?}", orca.runtime_path());
            let log = format!("{:?}", orca.daemon_log());
            let want_runtime = dir.join("orca-runtime.json").display().to_string();
            let want_log = dir.join("logs").join("daemon.log").display().to_string();
            assert!(runtime.contains(&want_runtime), "runtime metadata {runtime} is not {want_runtime}");
            assert!(log.contains(&want_log), "daemon log {log} is not {want_log}");
            assert!(!runtime.contains("\"/orca-runtime.json\""), "runtime metadata at the root: {runtime}");
        }
    }

    /// Every `seats.*` key the shipped catalog carries reads, through duty 2's own adapter on a home that sets none,
    /// exactly the catalog's shipped default (fleetd-store `shipped_fleet.json`, read here from disk): no second hand-kept
    /// default table (12-08 it answered seats.orca_user_data and seats.orca_pane_folder with "", seats.orca_place_order
    /// with gen3's [tab, worktree, folder], seats.tmux_session_prefix with fleet-, seats.host_timeout_s with 10).
    #[test]
    fn duty_host_settings_read_every_seats_key_as_the_shipped_catalog_ships_it() {
        let home = Home::new(json!({}));
        let duty = DutyHostSettings { global: &home.0, state_root: &home.0 };
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../fleetd-store/src/settings/shipped_fleet.json");
        let catalog: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        let keys: Vec<(&String, &Value)> = catalog["keys"].as_object().unwrap().iter().filter(|(k, _)| k.starts_with("seats.")).collect();
        assert!(keys.len() > 100, "the catalog read {} seats keys", keys.len());
        let drift: Vec<String> = keys
            .iter()
            .filter_map(|(k, entry)| {
                let (want, got) = (entry.get("default").cloned(), duty.get(k).ok());
                (got != want).then(|| format!("{k}: duty {got:?}, catalog {want:?}"))
            })
            .collect();
        assert!(drift.is_empty(), "{} of {} seats keys drift from the catalog:\n{}", drift.len(), keys.len(), drift.join("\n"));
    }
}

#[cfg(test)]
mod relaunch_leader_tests {
    use super::*;

    /// The live shape of 12-08 9:55am PT: `fleet seat relaunch fleet-rebuild-grok --now` refused "its pane term_a6175300-...
    /// names no leader process" while Orca's daemon log named the pane's pty led by the seat's own pid (3983304, born
    /// 0.98 s before its `session-created` stamp). The hub's settings.json names only `seats.orca_exe`, so the adapter
    /// duty 2 builds took `seats.orca_user_data` from its own default table (""), read `logs/daemon.log` against the
    /// front's cwd, and every Orca pane led nothing. Here: the same settings, a parked orphan row like the live one, and a
    /// daemon log under `$HOME/.config/orca` naming this process, so the relaunch finds its pane by leader; a pane led by
    /// a process that is not the seat's still refuses. `HOME` is the child's own (this test re-runs itself), so no other
    /// test's home moves.
    #[test]
    fn relaunch_finds_a_live_parked_orca_panes_leader_through_duty_settings() {
        const CHILD: &str = "FLEETD_SEATS_RELAUNCH_LEADER_CHILD";
        const NAME: &str = "duty::relaunch_leader_tests::relaunch_finds_a_live_parked_orca_panes_leader_through_duty_settings";
        if std::env::var_os(CHILD).is_none() {
            let home = std::env::temp_dir().join(format!("duty-relaunch-leader-{}-{}", std::process::id(), crate::record::now_epoch() as u64));
            std::fs::create_dir_all(&home).unwrap();
            let out = std::process::Command::new(std::env::current_exe().unwrap())
                .args([NAME, "--exact", "--nocapture", "--test-threads=1"])
                .env("HOME", &home).env(CHILD, "1")
                .env_remove("ORCA_ENVIRONMENT").env_remove("ORCA_PAIRING_CODE")
                .stdin(std::process::Stdio::null()).output().unwrap();
            let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
            assert!(out.status.success() && text.contains("1 passed"), "the child run (HOME={}) did not pass:\n{text}", home.display());
            let _ = std::fs::remove_dir_all(&home);
            return;
        }
        let home = PathBuf::from(std::env::var("HOME").unwrap());
        let (pid, ticks, born) = {
            let raw = std::fs::read("/proc/self/stat").unwrap();
            let right = raw.iter().rposition(|b| *b == b')').unwrap();
            let fields: Vec<&[u8]> = raw[right + 2..].split(u8::is_ascii_whitespace).filter(|f| !f.is_empty()).collect();
            let ticks: u64 = std::str::from_utf8(fields[19]).unwrap().parse().unwrap();
            let stat = std::fs::read_to_string("/proc/stat").unwrap();
            let btime: f64 = stat.lines().find_map(|l| l.strip_prefix("btime ")).unwrap().trim().parse().unwrap();
            (std::process::id() as i32, ticks, btime + ticks as f64 / 100.0)
        };
        let pty = "c247513d-c1ea-4357-ad50-aa68bf705bd6::/home/u/.fleet/orca-panes@@70b14e6a";
        let logs = home.join(".config/orca/logs");
        std::fs::create_dir_all(&logs).unwrap();
        let (secs, ms) = (born.floor() as i64, ((born - born.floor()) * 1000.0) as i64);
        let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
        let (y, m, d) = fleetd_infra::time::civil_from_days(days);
        let stamp = format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.{ms:03}Z", rem / 3600, rem % 3600 / 60, rem % 60);
        std::fs::write(logs.join("daemon.log"), format!("{}\n", json!({"src": "daemon", "ts": stamp, "pid": pid, "event": "session-created", "sessionId": pty}))).unwrap();
        // The live grok row (orca-ide terminal show, 12-08 18:53Z): orphaned, yet connected and still naming its tab.
        let row = json!({"handle": "term_live", "ptyId": pty, "orphaned": true, "recordedPaneKey": "3126ac87:b0f76176",
            "worktreePath": "/home/u/.fleet/orca-panes", "tabId": "3126ac87", "title": "s", "connected": true, "writable": true,
            "lastOutputAt": 1796755975789u64, "executionHostId": "local", "agentIdentity": "grok", "paneRuntimeId": -1});
        let reply = home.join("reply.json");
        std::fs::write(&reply, json!({"ok": true, "result": {"terminals": [row]}}).to_string()).unwrap();
        let (source, exe) = (home.join("orca.src"), home.join("orca"));
        std::fs::write(&source, format!("#!/bin/sh\ncat '{}'\n", reply.display())).unwrap();
        // cp writes the script in its own process (no ETXTBSY from a sibling's fork, as tests/orca_leader_teeth.rs says).
        assert!(std::process::Command::new("cp").arg("--").arg(&source).arg(&exe).status().unwrap().success());
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        let global = home.join("_global");
        std::fs::create_dir_all(&global).unwrap();
        // The fake CLI answers with no running Orca runtime here; fleetd.request_spawn=false allows the CLI path
        // while keeping seats.orca_user_data absent so it resolves from the shipped catalog default.
        std::fs::write(global.join("settings.json"), json!({"fleetd.request_spawn": false, "seats.orca_exe": exe.to_string_lossy()}).to_string()).unwrap();
        let host = crate::host::host_of(&DutyHostSettings { global: &global, state_root: &global }, "orca").unwrap();
        let panes = host.list(None).unwrap();
        assert_eq!(panes.iter().map(|p| (p.handle.as_str(), p.live(), p.leader)).collect::<Vec<_>>(), vec![("term_live", true, Some(i64::from(pid)))],
            "duty 2's Orca adapter names the live parked pane's leader from the daemon log under the shipped user-data dir");
        let census_of = |owner: i32, owner_ticks: u64| {
            let mut census = crate::census::Census::default();
            census.rows.push(crate::census::Row {
                pid: owner, ppid: 1, starttime: owner_ticks, comm: "grok".into(), kind: crate::census::Kind::Vendor, cli: "vendor",
                seat: Some("s".into()), home: None, attribution: "n/a", session: None, session_via: None, family_env: None, session_shared: false, harness_pid: None,
                cwd: None, pane: None, leader: Some(owner), parent_pid: None, headless: false, child: false,
            });
            census.by_seat.insert("s".into(), vec![owner]);
            census
        };
        let record = json!({"seat": "s", "harness": "vendor-cli", "pane_host": "orca", "handle": "term_live"});
        let bounds = crate::relaunchstop::Bounds { draft_wait_s: 0.0, settle_s: 0.0, exit_s: 0.0, look_s: 0.01, dialog: String::new(), tail_lines: 1, presence_settle_s: 0.0 };
        let stop = |census: &crate::census::Census| {
            let (mut sleep, mut now) = (|_s: f64| {}, || 0.0);
            let mut clock = crate::host::BoxClock { sleep: &mut sleep, now: &mut now };
            crate::relaunchstop::stop_first(host.as_ref(), "s", record.as_object().unwrap(), census, Path::new("/proc"),
                &crate::relaunchstop::Stop::Close, &|| Ok(()), &bounds, "fleet seat relaunch", &mut clock)
        };
        // The seat's own process leads the pane: it is closed, and this process (never ending) is waited on past the bound.
        let why = stop(&census_of(pid, ticks)).unwrap_err();
        assert!(why.contains("is still running after") && why.contains("its pane term_live closed"), "the seat's own pane is its target: {why}");
        // The pane is led by a process that is not the seat's (pid 1 stands for another seat's): nothing is closed.
        let why = stop(&census_of(1, 0)).unwrap_err();
        assert!(why.contains(&format!("its pane term_live is now held by another process (leader {pid}, not one of s's own)")), "a foreign leader refuses: {why}");
    }
}

#[cfg(test)]
mod fact_pane_tests {
    use super::*;

    struct NoKeys;
    impl crate::host::Settings for NoKeys {
        fn get(&self, key: &str) -> Result<Value, String> {
            Err(format!("{key} is not set"))
        }
    }

    fn pane(handle: &str, alive: bool) -> crate::host::Pane {
        crate::host::Pane { handle: handle.into(), alive, ..Default::default() }
    }

    /// fleet-codex 520d6d31 arm 2 (gen3 state.py 807-823): a coordinator-run seat whose recorded handle is a dead pane is
    /// read through the pane its coordinator names now, as the walk binds it; this pass sampled only the recorded handle,
    /// so the seat's turn and line were read from no pane. A live recorded pane stays bound, and a list that does not read
    /// leaves the recorded handle.
    #[test]
    fn a_stale_recorded_handle_is_rebound_through_the_current_coordinator() {
        let dir = std::env::temp_dir().join(format!("fact-pane-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("state.json"), r#"{"handle": "term_new"}"#).unwrap();
        let record = serde_json::json!({"seat": "s", "harness": "vendor-cli", "pane_host": "orca", "handle": "term_old",
            "driver_state": dir.to_string_lossy()}).as_object().cloned().unwrap();
        let census = crate::census::Census::default();
        let got = fact_pane("s", "s", &record, Ok(vec![pane("term_old", false), pane("term_new", true)]), &census, &NoKeys);
        assert_eq!(got.map(|p| p.handle), Some("term_new".to_owned()), "the coordinator's current pane, not the dead recorded one");
        let got = fact_pane("s", "s", &record, Ok(vec![pane("term_old", true), pane("term_new", true)]), &census, &NoKeys);
        assert_eq!(got.map(|p| p.handle), Some("term_old".to_owned()), "a live recorded pane stays bound");
        let got = fact_pane("s", "s", &record, Err("the host did not answer".into()), &census, &NoKeys);
        assert_eq!(got.map(|p| p.handle), Some("term_old".to_owned()), "an unread list leaves the recorded handle");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod orca_screen_cache_on_the_duty_path {
    /// Duty 2's own settings (DutyHostSettings) left `seats.pane_tail_ttl_s` unset, so every adapter a tick built read its
    /// TTL as 0 and every look read its pane anew (12-08: 1.4 Orca CLI boots a second from the live front). Four hang-sensor
    /// looks at one pane, each through a new adapter as `host_for` builds it, start ONE `terminal read`. The list reads and
    /// names no lastOutputAt for the pane: that is the look the screen cache answers (a list that does not read reads now).
    #[test]
    fn four_looks_through_four_adapters_read_the_pane_once() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("g5-duty-screens-{}-{}", std::process::id(), crate::record::now_epoch() as u64));
        let _ = std::fs::remove_dir_all(&root);
        let (global, state_root) = (root.join("_global"), root.join("_global/fleetd-front"));
        std::fs::create_dir_all(&state_root).unwrap();
        let (exe, calls) = (root.join("orca"), root.join("calls"));
        let reply = serde_json::json!({"ok": true, "result": {"terminal": {"tail": ["a", "held-9"]}}}).to_string();
        let listed = serde_json::json!({"ok": true, "result": {"terminals": [{"handle": "p-duty", "connected": true}]}}).to_string();
        std::fs::write(&exe, format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nif [ \"$2\" = list ]; then printf '%s' '{}'; else printf '%s' '{}'; fi\n",
            calls.display(), listed, reply,
        )).unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        // The fake CLI answers each pane read, with no Orca runtime here: fleetd.request_spawn's rollback lets it.
        std::fs::write(global.join("settings.json"), serde_json::json!({
            "seats.orca_exe": exe.to_string_lossy(),
            "seats.orca_user_data": root.join("no-orca").to_string_lossy(),
            "fleetd.request_spawn": false,
        }).to_string()).unwrap();
        let duty = crate::SeatsDuty::new(&global, &state_root, None);
        let record = serde_json::json!({"seat": "s", "pane_host": "orca", "handle": "p-duty"});
        let record = record.as_object().unwrap();
        for _ in 0..4 {
            assert_eq!(duty.pane_tail(record, 1, crate::record::now_epoch(), false), (Some("held-9".to_owned()), None));
        }
        let reads = std::fs::read_to_string(&calls).unwrap_or_default().lines().filter(|l| l.starts_with("terminal read")).count();
        assert_eq!(reads, 1, "four looks inside seats.pane_tail_ttl_s through four adapters read the pane once");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The pane-tail memory (crate::panetail) keeps a tail under the pane's last output, so a quiet pane is never read
    /// again; the process's Orca screen cache answers a look from a screen up to `seats.pane_tail_ttl_s` old. Composed, a
    /// screen held from BEFORE the pane's output was the look's answer and was kept under that output, so the pane's newest
    /// screen (a wall banner, a dialog) went unread for as long as the pane then stayed quiet. A pane that wrote is read,
    /// and that read answers the process's other looks.
    #[test]
    fn a_pane_that_wrote_is_never_answered_with_its_screen_from_before() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("g5-duty-held-kept-{}-{}", std::process::id(), crate::record::now_epoch() as u64));
        let _ = std::fs::remove_dir_all(&root);
        let (global, state_root) = (root.join("_global"), root.join("_global/fleetd-front"));
        std::fs::create_dir_all(&state_root).unwrap();
        let (exe, calls, list, screen) = (root.join("orca"), root.join("calls"), root.join("list.json"), root.join("screen.json"));
        std::fs::write(&exe, format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nif [ \"$2\" = list ]; then cat '{}'; else cat '{}'; fi\n",
            calls.display(), list.display(), screen.display(),
        )).unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        // The fake CLI answers each pane read, with no Orca runtime here: fleetd.request_spawn's rollback lets it.
        std::fs::write(global.join("settings.json"), serde_json::json!({
            "seats.orca_exe": exe.to_string_lossy(),
            "seats.orca_user_data": root.join("no-orca").to_string_lossy(),
            "seats.pane_list_max_age_s": 0,
            "fleetd.request_spawn": false,
        }).to_string()).unwrap();
        let wrote = |at_s: f64, text: &str| {
            let row = serde_json::json!({"handle": "p-kept", "connected": true, "lastOutputAt": at_s * 1000.0});
            std::fs::write(&list, serde_json::json!({"ok": true, "result": {"terminals": [row]}}).to_string()).unwrap();
            std::fs::write(&screen, serde_json::json!({"ok": true, "result": {"terminal": {"tail": [text]}}}).to_string()).unwrap();
        };
        let reads = || std::fs::read_to_string(&calls).unwrap_or_default().lines().filter(|l| l.starts_with("terminal read")).count();
        let record = serde_json::json!({"seat": "s", "pane_host": "orca", "handle": "p-kept"});
        let record = record.as_object().unwrap();
        let duty = crate::SeatsDuty::new(&global, &state_root, None);
        let look = |duty: &crate::SeatsDuty| duty.pane_tail(record, 1, crate::record::now_epoch(), false);

        wrote(crate::record::now_epoch() - 100.0, "screen-1");
        assert_eq!(look(&duty), (Some("screen-1".to_owned()), None));
        assert_eq!(reads(), 1);
        std::thread::sleep(std::time::Duration::from_millis(20));
        // The pane writes after that read, well inside seats.pane_tail_ttl_s (60 s).
        wrote(crate::record::now_epoch(), "screen-2");
        assert_eq!(look(&duty), (Some("screen-2".to_owned()), None), "a pane that wrote was answered with its screen from before");
        assert_eq!(reads(), 2);
        // Quiet since: the memory answers, no read.
        assert_eq!(look(&duty), (Some("screen-2".to_owned()), None));
        assert_eq!(reads(), 2, "a quiet pane's kept tail answers without a read");
        // The memory's read is the process's: another reader's look inside seats.pane_tail_ttl_s reads nothing.
        let settings = super::DutyHostSettings { global: &global, state_root: &state_root };
        let host = crate::host::host_of(&settings, "orca").unwrap();
        assert_eq!(host.tail_held("p-kept", 1).unwrap(), "screen-2");
        assert_eq!(reads(), 2, "the memory's read answers another reader's look from the process's screen cache");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn harness_for_launch_handles_symlink_and_tilde_config_home() {
        use std::os::unix::fs::symlink;
        let root = std::env::temp_dir().join(format!("g5-duty-harness-sym-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let root = std::fs::canonicalize(&root).unwrap();
        let global = root.join(".fleet/_global");
        let state_root = global.join("fleetd-front");
        let profile = root.join(".config/orca/claude-profiles/shared/home");
        std::fs::create_dir_all(&state_root).unwrap();
        std::fs::create_dir_all(&profile).unwrap();
        std::fs::write(profile.join("settings.json"), "{}").unwrap();
        let link = root.join(".fleet/fleet-claude-home");
        symlink(&profile, &link).unwrap();
        std::fs::write(global.join("settings.json"), serde_json::json!({
            "door.hook_homes": ["{fleet_home}/fleet-claude-home", "~/.config/orca/claude-profiles/*/home"],
            "seatconfig.claude_homes": ["{fleet_home}/fleet-claude-home", "~/.config/orca/claude-profiles/*/home"],
            "seatconfig.auto_compact_enabled": false,
            "seatconfig.auto_compact_window": 500000,
            "owner_web.config_backups_dir": root.join("backups").display().to_string(),
        }).to_string()).unwrap();
        let duty = crate::SeatsDuty::new(&global, &state_root, None);
        let said = super::lifecycle::harness_for_launch(&duty, &link).expect("symlinked cdir must render");
        assert!(said.is_some_and(|v| !v.is_empty()), "first render via symlink writes keys");
        let again = super::lifecycle::harness_for_launch(&duty, std::path::Path::new("~/.fleet/fleet-claude-home"))
            .expect("tilde-prefixed symlinked cdir must resolve and stay current");
        assert_eq!(again, Some(Vec::new()), "second render via ~/ is already current");
        let _ = std::fs::remove_dir_all(&root);
    }

}
