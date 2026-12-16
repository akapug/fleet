//! Gen3-exact `fleet store miss` diagnostic (`fleetd/hooks/store/miss.py`):
//! classifies why a stored fact missed into `NOT STORED`, `NOT MATCHED`, `WITHHELD`, or `DELIVERED`,
//! reads the tools just before the sentence off a named `--transcript`, and opens the
//! retro-complete (`as-prevent`) obligation a done-claim owes (`--artifact` ...).
//!
//! The five flags gen3 declares and gen5 used to parse and drop now do what gen3 does with them:
//! `--transcript` (`miss.py:240 readers_before`, `:290 act_cell`, `:336 _nearest_cell`,
//! `:419 next_moves`), and `--artifact`/`--claimer`/`--scope`/`--side-artifact`
//! (`miss.py:579-600` -> `bones/retrocomplete.py:105 open_obligation`). A transcript or artifact
//! that cannot be read says so by name, never falling through to a confident "nothing found".
//!
//! The eighth miss flag, `--turn`, is read but not answered: gen3's `read_record` (`miss.py:182`)
//! matches per-entry `fired`/`withheld` ids the inject-ledger does not yet carry here
//! (`fleetd-hooks/settle/prompt.rs` `record()` writes none), so this build cannot walk the turn's
//! record. It says `turn record UNKNOWN` naming the turn instead of printing gen3's "no log holds
//! that turn" -- a confident negative it never reached by opening a log. The reader is owed as its
//! own row; until then the flag is honest about not being read.
//!
//! UNKNOWN IS NOT ZERO on the store side too: the replay ranks under the cap the live injector reads
//! (`store.resolve_prompt_cap`), and a cap this run cannot read is UNKNOWN, never a silent default
//! 4. A store dir or entry file the walk could not read reads `UNKNOWN (<path>: <why>)`, never
//! `NOT STORED` over data it did not examine, and every verdict carries `examined: N entry files`.

use crate::settings_ops::{raw_setting_value, SettingsEngine};
use crate::store_act;
use crate::store_cmd_argv::ParsedArgs;
use crate::store_jit;
use crate::store_miss_ledger::{self, OpenRequest};
use crate::store_miss_readers::{self, Reader};
use crate::store_model::{
    cells, host_generic_words, routes, Generic, StoreEntry, ENGLISH_GENERIC_KEYWORDS,
};
use crate::store_resolve::{rank_multi, Census};
use std::collections::BTreeSet;
use std::fmt::Write;
use std::path::Path;

const KEY_KIN: &str = "store.miss_kin_words";
const KEY_TAIL: &str = "store.miss_transcript_tail_bytes";
/// `store.miss_transcript_tail_bytes`'s shipped default (settings/shipped_fleet.json; parity-pinned
/// by `miss_tail_default_matches_the_shipped_catalog`). A raw `<state>/settings.json` override wins.
const TAIL_DEFAULT: u64 = 67_108_864;
const NEAREST_LIMIT: usize = 3;
const PHRASES_LIMIT: usize = 3;
/// gen3 `_READERS_SHOWN`: how many tools before the sentence the report names.
const READERS_SHOWN: usize = 3;

const MISS_USAGE: &str = "usage: fleet store miss --said <the wrong sentence> --owner <the owner's verbatim correction> [--turn <session/turn>] [--transcript <path>] [--artifact <path> --claimer <seat> [--scope <scope>] [--side-artifact <path>]]\n";

fn shlex_quote(s: &str) -> String {
    if !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '@' | '%' | '+' | '=' | ':' | ',' | '.' | '/'))
    {
        return s.to_string();
    }
    format!("'{}'", s.replace('\'', "'\"'\"'"))
}

fn word_mass(matched: &[String]) -> usize {
    matched
        .iter()
        .map(|s| s.split_whitespace().count())
        .sum()
}

fn probe_matches(entry: &StoreEntry, low_text: &str, generic: &Generic) -> Vec<String> {
    let mut matched = Vec::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let gen_set = generic.of(entry.entry_type == "heuristic");
    for raw in cells(&entry.keywords) {
        let p = raw.trim().to_ascii_lowercase();
        if p.is_empty() || p.starts_with("route:") || gen_set.contains(&p) {
            continue;
        }
        if low_text.contains(&p) && seen.insert(p.clone()) {
            matched.push(p);
        }
    }
    matched
}

fn suggest_phrases(said: &str) -> Vec<String> {
    let generic: BTreeSet<&str> = ENGLISH_GENERIC_KEYWORDS.iter().copied().collect();
    let tokens: Vec<String> = said
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'))
        .map(|w| w.trim().to_ascii_lowercase())
        .filter(|w| w.len() >= 3 && !generic.contains(w.as_str()))
        .collect();
    let mut out = Vec::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    for win in [3usize, 2] {
        if tokens.len() >= win {
            for chunk in tokens.windows(win) {
                let phrase = chunk.join(" ");
                if seen.insert(phrase.clone()) {
                    out.push(phrase);
                    if out.len() >= PHRASES_LIMIT {
                        return out;
                    }
                }
            }
        }
    }
    if out.is_empty() {
        let fallback = tokens.join(" ");
        if !fallback.is_empty() {
            out.push(fallback);
        }
    }
    out
}

/// gen3 `_guard` (miss.py:408): a reflex on the act before the sentence.
fn guard_command(bare: &str, typed: &str, cell: Option<&str>) -> String {
    let verb = cell
        .filter(|c| c.starts_with("act.fleet."))
        .map(|c| c["act.fleet.".len()..].replace('.', " "));
    let how = match verb {
        Some(verb) => format!("--signal act --verb {}", shlex_quote(&verb)),
        None => format!(
            "--signal act --route {}",
            shlex_quote(cell.unwrap_or("<the act before the claim>"))
        ),
    };
    format!(
        "fleet reflex add {} {how}",
        shlex_quote(&format!(
            "{bare}-at-the-read | <the fact {typed} holds, in one line>"
        ))
    )
}

/// `store.miss_transcript_tail_bytes`: the duty's own catalog first (so a composed 4-layer catalog
/// wins), then the flat `<state>/settings.json` override gen3's `settings.get` folds over the
/// shipped default, then the shipped default itself. Never a silent zero: a non-positive value is
/// ignored and the default stands.
fn transcript_tail_bytes(
    settings: &SettingsEngine,
    state_root: &Path,
    now: f64,
) -> u64 {
    let from_engine = settings
        .get(KEY_TAIL, None, now)
        .ok()
        .and_then(|r| r.value.as_u64());
    from_engine
        .or_else(|| raw_setting_value(state_root, KEY_TAIL).and_then(|v| v.as_u64()))
        .filter(|n| *n > 0)
        .unwrap_or(TAIL_DEFAULT)
}

const KEY_CAP: &str = "store.resolve_prompt_cap";

/// The replay's cap, read the way the live injector reads it: `store.resolve_prompt_cap` from the
/// same layered settings engine (`chains.rs` calls `store_jit::resolve_prompt_cap`, which folds the
/// same key). `Ok(n)` is the cap the injector would use; `Err(why)` is a cap this run could not read
/// -- UNKNOWN with its reason, never a silent fall back to the default. A value outside the catalog's
/// 1..=64 is a setting that would not resolve, so it is Err too, not a guess.
fn replay_cap(settings: &SettingsEngine, state_root: &Path, now: f64) -> Result<usize, String> {
    let checked = |v: u64| usize::try_from(v).ok().filter(|n| (1..=64).contains(n));
    if let Some(v) = settings.get(KEY_CAP, None, now).ok().and_then(|r| r.value.as_u64()) {
        return checked(v).ok_or_else(|| format!("{KEY_CAP}={v} is outside the catalog's 1..=64"));
    }
    // The shipped catalog has no such key in some compositions; the flat override is then the only
    // source, exactly as `store_jit::resolve_prompt_cap` falls back to `DEFAULT_RESOLVE_CAP`.
    match raw_setting_value(state_root, KEY_CAP) {
        None => Ok(store_jit::DEFAULT_RESOLVE_CAP),
        Some(v) => v
            .as_u64()
            .and_then(checked)
            .ok_or_else(|| format!("{KEY_CAP} reads {v}, not an integer in 1..=64")),
    }
}

/// How many entry files this run examined, and any input it could not read. A verdict line beside it
/// lets a reader tell a real zero from an unexamined one; when an input did not read, the same paths
/// are named once, on the verdict line, so the reason is not repeated.
fn read_line(read: &store_jit::LaneRead) -> String {
    let tail = if read.unread.is_empty() { "" } else { ", see UNKNOWN above" };
    format!("examined: {} entry files{tail}", read.examined)
}

/// The reason an UNKNOWN verdict is owed, or `None` when the whole store read. Names every path that
/// existed but would not read, so the reader sees what was skipped rather than a clean zero.
fn unread_verdict(read: &store_jit::LaneRead) -> Option<String> {
    if read.unread.is_empty() {
        return None;
    }
    let named: Vec<String> = read.unread.iter().map(crate::store_model::UnreadInput::named).collect();
    Some(format!("{} store input(s) could not be read: {}", named.len(), named.join("; ")))
}

type Readers = (Option<Vec<Reader>>, Option<String>);

fn read_transcript(
    settings: &SettingsEngine,
    state_root: &Path,
    now: f64,
    cwd: &str,
    raw: &str,
    said: &str,
) -> Readers {
    let p = Path::new(raw);
    let path = if p.is_absolute() { p.to_path_buf() } else { Path::new(cwd).join(p) };
    store_miss_readers::readers_before(&path, said, transcript_tail_bytes(settings, state_root, now))
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn cmd_miss(
    state_root: &Path,
    settings: &SettingsEngine,
    ns: &ParsedArgs,
    project: Option<&str>,
    actor: &str,
    cwd: &str,
    kin_floor: usize,
    now: f64,
) -> (String, String, u8) {
    let err = |msg: String| (String::new(), msg, 2u8);
    let arg = |flag: &str| ns.get(flag).filter(|s| !s.trim().is_empty());
    let said = ns.get("--said").unwrap_or("").trim();
    let owner = ns.get("--owner").unwrap_or("").trim();
    if said.is_empty() || owner.is_empty() {
        return err(MISS_USAGE.to_string());
    }

    let transcript = arg("--transcript");
    let artifact = arg("--artifact");
    let claimer_flag = arg("--claimer");
    let scope = ns.get("--scope");
    let side_artifact = ns.get("--side-artifact");

    // --claimer/--scope/--side-artifact name or shape the obligation --artifact opens; without it
    // they would be silently ignored, which is the failure this slice exists to end.
    if artifact.is_none() {
        for flag in ["--claimer", "--scope", "--side-artifact"] {
            if ns.has(flag) {
                return err(format!(
                    "fleet store miss: {flag} only applies with --artifact (it shapes the retro-complete obligation a done-claim opens)\n"
                ));
            }
        }
    }

    let retro = match artifact {
        None => None,
        Some(artifact) => {
            // gen3 miss.py:582: `--claimer`, else the seat running the command (gen3 reads
            // FLEET_CHAT_NAME; gen5's front already resolved that env into the authenticated
            // caller actor, fleetd-front/src/caller.rs).
            let Some(claimer) = claimer_flag.or_else(|| Some(actor.trim()).filter(|s| !s.is_empty())) else {
                return err(
                    "fleet store miss: --artifact requires --claimer <seat> (or a seat identity on the call)\n"
                        .to_string(),
                );
            };
            let sides: Vec<&str> = side_artifact.into_iter().collect();
            let req = OpenRequest {
                claimer,
                artifact,
                scope,
                claim: said,
                correction: owner,
                side_artifacts: &sides,
            };
            match store_miss_ledger::open_obligation(state_root, &req, now) {
                Ok(row) => Some(row),
                Err(reason) => return err(format!("fleet store miss: {reason}\n")),
            }
        }
    };

    let readers = transcript.map(|raw| read_transcript(settings, state_root, now, cwd, raw, said));

    let lane_read = store_jit::lane_read(state_root, project, now);
    let lane = &lane_read.lane;
    let census = Census::load(state_root);
    let multi = rank_multi(state_root);
    let generic = Generic::new(&host_generic_words(state_root));
    let owner_low = owner.to_ascii_lowercase();

    let mut kin: Vec<(usize, usize, StoreEntry, Vec<String>)> = lane
        .resolve(owner, &census, multi, lane.candidates().len().max(16))
        .into_iter()
        .enumerate()
        .filter_map(|(idx, (entry, _))| {
            let matched = probe_matches(entry, &owner_low, &generic);
            (!matched.is_empty()).then(|| (word_mass(&matched), idx + 1, entry.clone(), matched))
        })
        .collect();
    kin.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));

    let pflag = project.map(|p| format!(" --project {}", shlex_quote(p))).unwrap_or_default();
    // gen3 `_rerun` (miss.py:380): said, owner, turn, transcript, project -- in that order.
    let mut rerun = format!("fleet store miss --said {} --owner {}", shlex_quote(said), shlex_quote(owner));
    if let Some(turn) = ns.get("--turn") {
        let _ = write!(rerun, " --turn {}", shlex_quote(turn));
    }
    if let Some(path) = transcript {
        let _ = write!(rerun, " --transcript {}", shlex_quote(path));
    }
    rerun.push_str(&pflag);
    let phrases = suggest_phrases(said);
    let phrases_csv = if phrases.is_empty() { "<keywords>".to_string() } else { phrases.join(", ") };

    // The nearest reader that stands in a route cell, nearest first (gen3 `_nearest_cell`). This
    // is the act the fact should bind to, so the next command names it.
    let nearest = readers
        .as_ref()
        .and_then(|(tools, _)| tools.as_deref())
        .and_then(|tools| {
            let act_cfg = store_act::settings_for(state_root);
            store_miss_readers::nearest_cell(tools, &act_cfg, now).map(|(c, r)| (c, r.clone()))
        });
    let cell = nearest.as_ref().map(|(c, _)| c.as_str());
    let reader = nearest.as_ref().map(|(_, r)| r);

    let mut out = String::new();
    let read_line = read_line(&lane_read);
    let Some((_, _, entry, matched_owner)) = kin.iter().find(|(m, _, _, _)| *m >= kin_floor) else {
        // UNKNOWN IS NOT ZERO: an input the walk could not read is UNKNOWN with its reason, never
        // the confident negative below over data this run never examined.
        let unread_why = unread_verdict(&lane_read);
        if let Some(why) = &unread_why {
            let _ = writeln!(out, "fleet store miss: UNKNOWN ({why})");
        } else {
            let _ = writeln!(
                out,
                "fleet store miss: NOT STORED\n  why: no entry resolves from the owner's words: none holds {kin_floor} shared words ({KEY_KIN})"
            );
        }
        let _ = writeln!(out, "  {read_line}");
        if !kin.is_empty() {
            let nearest_kin: Vec<String> = kin
                .iter()
                .take(NEAREST_LIMIT)
                .map(|(m, _, e, p)| format!("{}:{} ({m} words: {})", e.entry_type, e.id, p.join(", ")))
                .collect();
            let _ = writeln!(out, "  nearest, below the bar: {}", nearest_kin.join("; "));
        }
        render_readers(&mut out, readers.as_ref());
        render_retro(&mut out, retro.as_ref());
        let _ = writeln!(out, "  next:");
        if unread_why.is_none() {
            let keys = match cell {
                Some(cell) => format!("{phrases_csv}, route:{cell}"),
                None => phrases_csv,
            };
            let add_body = format!("<kebab-id> | <THE FACT> | {keys} | <domain>");
            let rationale = format!("the agent said: {said}");
            // gen3 `_skeleton` (miss.py:391): the source and the sentence as --fires cases, plus the
            // reader's own act when one was named -- the strongest case there is.
            let mut add = format!(
                "fleet store add premise {} --source {} --rationale {} --fires {} --fires {}",
                shlex_quote(&add_body),
                shlex_quote(owner),
                shlex_quote(&rationale),
                shlex_quote(said),
                shlex_quote(owner),
            );
            if let Some(r) = reader {
                let _ = write!(add, " --fires {}", shlex_quote(&store_miss_readers::act_payload(r)));
            }
            let _ = writeln!(out, "    {add} --quiet '<ordinary line>' --quiet '<routine notice>'{pflag}");
        }
        let _ = writeln!(out, "    {rerun}");
        return (out, String::new(), 0);
    };

    let typed = format!("{}:{}", entry.entry_type, entry.id);
    let own = routes(&entry.keywords);
    // The replay ranks under the SAME cap the live injector reads (`chains.rs` `resolve_prompt_cap`),
    // never the hardcoded default: a cap raised to 8 delivers an entry ranked 6, and a replay against
    // 4 would call that a WITHHELD delivery that actually happened. A cap this run cannot read is
    // UNKNOWN -- never a confident rank against a number the live path does not use.
    let cap = replay_cap(settings, state_root, now);
    let is_target = |e: &StoreEntry| e.entry_type == entry.entry_type && e.slug == entry.slug;
    let in_top = cap
        .as_ref()
        .ok()
        .and_then(|c| lane.resolve(said, &census, multi, *c).iter().position(|(e, _)| is_target(e)));
    let in_all = lane
        .resolve(said, &census, multi, lane.candidates().len().max(16))
        .iter()
        .position(|(e, _)| is_target(e));
    // gen3 `_rerun` (miss.py:380): the suffix on a replay verdict names the turn's record. gen3's
    // `read_record` (miss.py:182) answers it; gen5's inject-ledger carries no per-entry ids to walk
    // yet, so a named turn reads UNKNOWN (rendered below) and the replay why carries no fabricated
    // "no log holds that turn" -- that negative is only true once a reader has opened the logs.
    let suffix = if ns.has("--turn") { "" } else { "; pass --turn for the turn's own record" };
    let cap_unknown = format!(
        "replay: unknown (the live injector's {KEY_CAP} setting could not be read{}{suffix})",
        cap.as_ref().err().map(|e| format!(": {e}")).unwrap_or_default()
    );

    let (state, why, replay_state, replay_why) = match (&cap, in_top, in_all) {
        (Err(_), _, _) => ("UNKNOWN", cap_unknown.clone(), "unknown", cap_unknown),
        (Ok(_), Some(pos), _) => (
            "DELIVERED",
            format!("replay only: the sentence delivers it, rank {}{suffix}", pos + 1),
            "delivered",
            format!("rank {}", pos + 1),
        ),
        (Ok(cap), None, Some(pos)) => (
            "WITHHELD",
            format!("replay: arrival_cap dropped it at rank {} against {cap}{suffix}", pos + 1),
            "withheld",
            format!("arrival_cap dropped it at rank {} against {cap}", pos + 1),
        ),
        (Ok(_), None, None) => (
            "NOT MATCHED",
            "replay: the sentence does not reach it: no specific probe matched".to_string(),
            "unmatched",
            "no specific probe matched".to_string(),
        ),
    };

    let _ = writeln!(out, "fleet store miss: {state}\n  why: {why}");
    // UNKNOWN IS NOT ZERO on a MATCH too: a strong entry was found, but an input the walk could not
    // read would otherwise be silently dropped, leaving `read_line`'s "see UNKNOWN above" pointing
    // at a line never written. Name that input here, above the examined count, as the no-match arm
    // does -- the matched answer stands, and the unread input is not lost beside it.
    if let Some(why) = unread_verdict(&lane_read) {
        let _ = writeln!(out, "  UNKNOWN ({why})");
    }
    let _ = writeln!(
        out,
        "  {read_line}\n  entry: {typed} (owner's words matched: {})\n  replay under the caps: {replay_state}; {replay_why}",
        matched_owner.join(", ")
    );
    render_turn(&mut out, ns.get("--turn"));
    render_readers(&mut out, readers.as_ref());
    render_retro(&mut out, retro.as_ref());
    let _ = writeln!(out, "  next:");
    // gen3 `next_moves` (miss.py:431, 450): one `keywords --add` shape, or a reflex on the act.
    let kw_add = |val: &str| format!("fleet store keywords {typed} --add {}", shlex_quote(val));
    let next_move = match state {
        "NOT MATCHED" => kw_add(if phrases.is_empty() { "<a 2-3 word phrase>" } else { &phrases_csv }),
        s if s == "WITHHELD" || cell.is_some_and(|c| !own.contains(c)) => {
            kw_add(&format!("route:{}", cell.unwrap_or("<act or arrival cell>")))
        }
        _ => {
            let bound = own.iter().filter(|c| c.starts_with("act.")).min().map(String::as_str);
            guard_command(&entry.id, &typed, cell.or(bound))
        }
    };
    let _ = writeln!(out, "    {next_move}\n    {rerun}");
    (out, String::new(), 0)
}

/// The turn's own record: gen3 `read_record` (`miss.py:182`) would decide it, but this build's
/// inject-ledger carries none of the per-entry ids it matches on, so a named `--turn` reads UNKNOWN
/// naming the turn. Never gen3's "no log holds that turn": that negative is a claim about the logs,
/// and this build has not read them. A negative and an unread answer look the same only if the
/// unread one lies.
fn render_turn(out: &mut String, turn: Option<&str>) {
    if let Some(turn) = turn.filter(|t| !t.trim().is_empty()) {
        let _ = writeln!(out, "  turn record UNKNOWN: {turn} ({KEY_TURN_RECORD})");
    }
}

/// Why a named turn reads UNKNOWN: the reader gen3 has here is not ported, and the ledger it needs
/// carries no per-entry ids yet. Named so a reader of the report knows what is owed, not what failed.
const KEY_TURN_RECORD: &str =
    "the turn's record reader is not available yet (the inject-ledger carries no fired/withheld ids)";

/// gen3 `render` (miss.py:549-555): the tools before the sentence, or UNKNOWN with its why.
fn render_readers(out: &mut String, readers: Option<&Readers>) {
    let Some((tools, why)) = readers else { return };
    if let Some(tools) = tools {
        let _ = writeln!(
            out,
            "  tools just before the sentence (a fact on the reader's own output beats any whisper; put it there if this one keeps coming back):"
        );
        for reader in tools.iter().take(READERS_SHOWN) {
            let _ = writeln!(out, "    {}", store_miss_readers::tool_words(reader));
        }
    } else if let Some(why) = why {
        let _ = writeln!(out, "  tools before the sentence: UNKNOWN ({why})");
    }
}

/// gen3 `render`'s `retro_complete` line (miss.py:556-562).
fn render_retro(out: &mut String, row: Option<&serde_json::Value>) {
    let Some(row) = row else { return };
    let text = |k: &str| row.get(k).and_then(serde_json::Value::as_str).unwrap_or("");
    let scope_part = match text("scope") {
        "" => String::new(),
        scope => format!(" scope={scope}"),
    };
    let _ = writeln!(
        out,
        "  obligation opened: retro-complete/{} (anchor={}, owner={}, artifact={}{scope_part})",
        text("id"),
        text("anchor"),
        text("claimer"),
        text("artifact"),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::val;

    /// The tail bound this verb falls back to is the shipped catalog's, so the constant can never
    /// drift from `settings/shipped_fleet.json` unnoticed.
    #[test]
    fn miss_tail_default_matches_the_shipped_catalog() {
        let cat = crate::settings::catalog::Catalog::shipped_fleet();
        let default = cat
            .entry(KEY_TAIL)
            .and_then(|v| v.get("default"))
            .and_then(val::as_i64)
            .expect("store.miss_transcript_tail_bytes default");
        assert_eq!(default as u64, TAIL_DEFAULT);
    }

    /// An unreadable transcript never falls through to a clean answer: UNKNOWN names the path.
    #[test]
    fn unreadable_transcript_reads_unknown_naming_the_path() {
        let path = std::env::temp_dir().join("fleetd-miss-no-such-transcript.jsonl");
        let _ = std::fs::remove_file(&path);
        let (tools, why) = store_miss_readers::readers_before(&path, "a sentence", TAIL_DEFAULT);
        assert!(tools.is_none());
        let why = why.expect("a reason");
        assert!(why.contains("UNKNOWN") || why.contains("unreadable"), "{why}");
        assert!(why.contains(&path.display().to_string()), "{why}");
    }

    /// A transcript with no assistant turn carrying the sentence is UNKNOWN, naming the path.
    #[test]
    fn absent_sentence_reads_unknown_naming_the_path() {
        let path = std::env::temp_dir().join(format!(
            "fleetd-miss-empty-{}-{}.jsonl",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::write(&path, "{\"type\":\"user\",\"message\":{\"content\":\"hi\"}}\n")
            .expect("write transcript");
        let (tools, why) = store_miss_readers::readers_before(&path, "a sentence never said", 1 << 20);
        let _ = std::fs::remove_file(&path);
        assert!(tools.is_none());
        let why = why.expect("a reason");
        assert!(why.contains(&path.display().to_string()), "{why}");
    }

    /// A missing claimer is refused loudly, naming the flag (gen3 miss.py:583).
    #[test]
    fn a_missing_claimer_is_refused_by_name() {
        let req = OpenRequest {
            claimer: "   ",
            artifact: "docs/plan.md",
            scope: None,
            claim: "236/236 done",
            correction: "it left 102",
            side_artifacts: &[],
        };
        let err = store_miss_ledger::open_obligation(Path::new("/nonexistent"), &req, 0.0)
            .expect_err("empty claimer must refuse");
        assert!(err.contains("non-empty claimer"), "{err}");
    }

    /// A path that is not repo-relative is refused, naming why (gen3 `_norm_relpath`).
    #[test]
    fn an_absolute_or_escaping_artifact_is_refused() {
        for bad in ["/etc/passwd", "~/x.md", "../up.md", ""] {
            let req = OpenRequest {
                claimer: "seat",
                artifact: bad,
                scope: None,
                claim: "c",
                correction: "o",
                side_artifacts: &[],
            };
            let err = store_miss_ledger::open_obligation(Path::new("/nonexistent"), &req, 0.0)
                .expect_err("a non-relative path must refuse");
            assert!(err.contains("repo-relative") || err.contains("escapes"), "{bad}: {err}");
        }
    }

    /// gen3 `test_the_readers_route_cell_is_the_next_binding`'s act.cmd half: a non-fleet program
    /// names its first two words. This exercises `store_act::act_cell` the reader's cell is built on.
    #[test]
    fn a_non_fleet_reader_names_its_act_cmd_cell() {
        let settings = store_act::settings_for(Path::new("/nonexistent"));
        let input = serde_json::json!({"command": "timeout 5 git log -3"});
        assert_eq!(
            store_act::act_cell("Bash", &input, &settings, 0.0).as_deref(),
            Some("act.cmd.git.log")
        );
        // a fleet verb keeps the act.fleet path, never act.cmd
        let fleet = serde_json::json!({"command": "cd /x; timeout 60 fleet creds | head"});
        assert_eq!(
            store_act::act_cell("Bash", &fleet, &settings, 0.0).as_deref(),
            Some("act.fleet.creds")
        );
        // a non-Bash tool names no cell
        let read = serde_json::json!({"file_path": "/x/y.py"});
        assert_eq!(store_act::act_cell("Read", &read, &settings, 0.0), None);
    }
}
