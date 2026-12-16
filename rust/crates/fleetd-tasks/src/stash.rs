//! `fab work stash` (gen3 fleetd/workreadops.py routes `work.stash` to fabd/workverb.py `LeaseVerbs.stash`): a lane's
//! work set aside under the lane's OWN ref (`refs/lanes/<lane>/stash/<stamp>`), never the shared `refs/stash`, and
//! addressed by MESSAGE, never by position.
//!
//! The lane-private half is whole here. `push` captures the room's tracked edits AND untracked files by staging them in
//! a throwaway `GIT_INDEX_FILE`, so the live index is never touched (`git stash create` then `update-ref`); it then
//! `reset`/`checkout`/`clean`s the room back to HEAD. `list`/`show`/`apply`/`pop`/`drop` read the lane's refs back and
//! act on the one stash whose message contains the needle; a `stash@{N}` position is refused by name (the stack moves
//! under a drop). A lane room (`<root>-wt/<lane>` or a seat's `<root>-wt/seats/<lane>`) is the only venue: the shared
//! checkout is refused, because this path exists to keep work OFF the shared stack.
//!
//! Like gen3, a foreign holder's lane needs `--force --reason TEXT`: the stash writes inside their worktree, so it is
//! the holder's to run. The shared-stack half (`git stash push|list|apply|pop|drop|show` on `refs/stash`) is also
//! served — gen3 falls back to it whenever `--lane` is absent and the sub is not `push`, so a reader in a shared
//! checkout still gets an answer. Settings are the lease verb's (`work.lease_git_timeout_s`).

use crate::custody::Book;
use crate::git::{Git, How};
use crate::settings::Settings;
use crate::verbs::Say;
use crate::Caller;
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
const USAGE: &str = "usage: fab work stash push <msg> | stash list|apply|pop|drop|show <msg> [--lane] [--force --reason TEXT] [--repo PATH]";

/// The stash verb's flags and whether each takes a value (gen3 FLAGS["stash"]).
const STASH_FLAGS: [(&str, bool); 4] = [
    ("--lane", false),
    ("--force", false),
    ("--reason", true),
    ("--repo", true),
];

/// `refs/lanes/<lane>/stash/<name>` (gen3 `_LANE_STASH`), the lane-private stack beside the shared `refs/stash`.
fn lane_stash_ref(lane: &str, name: &str) -> String {
    format!("refs/lanes/{lane}/stash/{name}")
}

type Opts = BTreeMap<&'static str, String>;

/// Why a stash stopped: a refusal line with its exit code, or an UNKNOWN reading.
#[derive(Debug)]
pub enum Stop {
    Refused(String, i32),
    Unknown(String),
}

impl From<String> for Stop {
    fn from(why: String) -> Stop {
        Stop::Unknown(why)
    }
}

fn refused<T>(line: impl Into<String>, code: i32) -> Result<T, Stop> {
    Err(Stop::Refused(line.into(), code))
}

/// One `work.stash` request. Err is the settings not reading: UNKNOWN, never a default.
pub fn stash(
    tasks: &crate::Tasks,
    args: &[String],
    cwd: &str,
    caller: &Caller,
) -> Result<Say, String> {
    let root = tasks.root();
    let settings = Settings::load(root)?;
    let mut say = Say::default();
    match run(&settings, args, cwd, caller) {
        Ok(lines) => say.out(&lines.join("\n")),
        Err(Stop::Refused(line, 0)) => say.out(&line),
        Err(Stop::Refused(line, code)) => say = say.fail(code, &line),
        Err(Stop::Unknown(why)) => {
            say = say.fail(
                1,
                &format!("fab work stash: UNKNOWN: {why}; nothing past that point is proven"),
            )
        }
    }
    Ok(say)
}

/// gen3 parse_lease_args for `stash`: flags by exact token, each once, a valued one with its value; `--` ends the
/// options (a stash message may start with a dash after it).
fn parse(args: &[String]) -> Result<(Opts, Vec<String>), Stop> {
    let (mut opts, mut pos) = (Opts::new(), Vec::new());
    let mut words = args.iter();
    while let Some(word) = words.next() {
        if word == "--" {
            pos.extend(words.cloned());
            break;
        }
        if word == "-h" || word == "--help" {
            return refused(USAGE, 0);
        }
        if !word.starts_with('-') || word == "-" {
            pos.push(word.clone());
            continue;
        }
        let name = word.split('=').next().unwrap_or_default();
        let Some(&(flag, valued)) = STASH_FLAGS.iter().find(|(f, _)| *f == name) else {
            let mut known: Vec<&str> = STASH_FLAGS.iter().map(|(f, _)| *f).collect();
            known.sort_unstable();
            return refused(
                format!(
                    "fab work stash: unknown flag {word}, REFUSED rather than dropped: this verb reads only {}\n{USAGE}",
                    known.join(", ")
                ),
                2,
            );
        };
        if opts.contains_key(flag) {
            return refused(
                format!("fab work stash: {flag} given twice; nothing changed"),
                2,
            );
        }
        let value = if valued {
            match words.next() {
                Some(v) if !v.starts_with("--") => v.clone(),
                _ => {
                    return refused(
                        format!("fab work stash: {flag} needs a value; nothing changed"),
                        2,
                    )
                }
            }
        } else {
            "true".into()
        };
        opts.insert(flag, value);
    }
    Ok((opts, pos))
}

/// The shared checkout the cwd or --repo is in (gen3 find_root: the checkout `checkout_root` finds, resolved through
/// its realpath so a symlinked lane compares equal to the room `git rev-parse --show-toplevel` names).
fn root_of(opts: &Opts, cwd: &str) -> Result<PathBuf, Stop> {
    let start = Path::new(cwd).join(opts.get("--repo").map_or(cwd, String::as_str));
    let root = crate::work::checkout_root(&start).ok_or_else(|| {
        Stop::Refused(
            format!("fab work stash: {} is not inside a registered git repo", start.display()),
            2,
        )
    })?;
    Ok(std::fs::canonicalize(&root).unwrap_or(root))
}

/// gen3 LeaseVerbs.lane_here: the lane whose room is `where`'s toplevel, i.e. `<root>-wt/<lane>` (or a seat's
/// `<root>-wt/seats/<lane>`), or None. A room is its toplevel, never a nested path inside one.
fn lane_here(git: &Git, root: &Path, where_: Option<&Path>) -> Option<String> {
    let dir = where_.unwrap_or_else(|| Path::new("."));
    let top = git.run(dir, &["rev-parse", "--show-toplevel"]);
    if !top.ok() || top.out.is_empty() {
        return None;
    }
    let top = std::fs::canonicalize(&top.out).ok()?;
    let base = PathBuf::from(format!("{}-wt", root.display()));
    // `<root>-wt/<lane>`, or the seat shape `<root>-wt/seats/<lane>`.
    if top.parent() == Some(base.as_path()) {
        return top.file_name().map(|n| n.to_string_lossy().into_owned());
    }
    let seats = base.join("seats");
    if top.parent() == Some(seats.as_path()) {
        return top.file_name().map(|n| n.to_string_lossy().into_owned());
    }
    None
}

fn run(settings: &Settings, args: &[String], cwd: &str, caller: &Caller) -> Result<Vec<String>, Stop> {
    let (opts, pos) = parse(args)?;
    // gen3 need_actor: a stash tells the holder apart from the caller. No proved seat -> refused before anything moves.
    if actor(caller).is_empty() {
        return refused(
            "fab work stash: no proved acting seat (the seat key named none), so no stash can be yours; nothing changed",
            2,
        );
    }
    let sub = pos.first().map(String::as_str).unwrap_or("list");
    if !["push", "list", "apply", "pop", "drop", "show"].contains(&sub) {
        return refused(USAGE, 2);
    }
    let needle = pos.get(1..).map(|rest| rest.join(" ")).unwrap_or_default();
    let needle = needle.trim();
    if opts.contains_key("--force") && opts.get("--reason").is_none_or(|r| r.trim().is_empty()) {
        return refused(
            "fab work stash: --force needs --reason TEXT; the override is allowed, its reason is not optional",
            2,
        );
    }
    let git = Git {
        timeout: settings.git_timeout,
    };
    let lane_mode = opts.contains_key("--lane") || sub == "push";
    let mut note: Option<String> = None;
    let mut venue = Path::new(cwd).join(opts.get("--repo").map_or(cwd, String::as_str));
    let mut lane = String::new();
    if lane_mode {
        let root = root_of(&opts, cwd)?;
        let top = git.run(&venue, &["rev-parse", "--show-toplevel"]);
        if !top.ok() || top.out.is_empty() {
            return refused(
                format!("fab work stash: cannot read the toplevel of {} ({})", venue.display(), top.err),
                2,
            );
        }
        let top_real = std::fs::canonicalize(&top.out).unwrap_or_else(|_| PathBuf::from(&top.out));
        if top_real == root {
            return refused(
                format!(
                    "fab work stash: {} is the SHARED checkout, not a lane; a stash there is the shared stack this path exists to avoid; use `fab work claim <lane>` for a private room",
                    top.out
                ),
                2,
            );
        }
        let Some(found) = lane_here(&git, &root, Some(Path::new(&top.out))) else {
            return refused(
                format!(
                    "fab work stash: {} is not a lane room (`<root>-wt/<lane>`); the lane-private stash lives only in a lane's own room",
                    top.out
                ),
                2,
            );
        };
        lane = found;
        venue = Path::new(&top.out).to_path_buf();
        if sub != "list" {
            let holder = holder_of(settings, &root, &lane)?;
            if let Some(holder) = holder.filter(|h| h != &actor(caller)) {
                if !opts.contains_key("--force") {
                    return refused(
                        format!(
                            "fab work stash: REFUSED: lane {lane}'s room is leased by {holder}; `fab work stash {sub}` writes inside their worktree, so it is the holder's to run. Routing one anyway takes `--force --reason \"<why>\"`"
                        ),
                        2,
                    );
                }
                note = Some(format!(
                    "lane {lane} lease held by {holder}; this is a forced foreign write (--reason: {})",
                    opts.get("--reason").map(String::as_str).unwrap_or("")
                ));
            }
        }
    }
    let mut lines: Vec<String> = note.into_iter().collect();
    if sub == "push" {
        let pushed = lane_push(&git, &venue, &lane, needle)?;
        lines.extend(pushed);
        return Ok(lines);
    }
    if lane_mode {
        let rows = lane_entries(&git, &venue, &lane)?;
        if sub == "list" {
            if rows.is_none() {
                lines.push(format!("cannot read refs/lanes/{lane}/stash/*: UNKNOWN, not empty"));
                return Ok(lines);
            }
            let rows = rows.unwrap_or_default();
            if rows.is_empty() {
                lines.push(format!(
                    "no lane stashes for {lane} (`fab work stash push <msg>`)"
                ));
            } else {
                lines.push(format!(
                    "{} lane stash(es) for {lane}, private to this room, addressed by MESSAGE:",
                    rows.len()
                ));
                lines.extend(rows.iter().map(|(r, m)| format!("  {m}  [{r}]")));
            }
            return Ok(lines);
        }
        let mut acted = lane_act(&git, &venue, sub, needle, rows, "fab work stash list --lane")?;
        lines.append(&mut acted);
        return Ok(lines);
    }
    // The shared stack: gen3's fallback when `--lane` is absent and the sub is not `push`.
    let rows = shared_entries(&git, &venue)?;
    if sub == "list" {
        if rows.is_none() {
            lines.push("cannot read the stash list: UNKNOWN, not empty".into());
            return Ok(lines);
        }
        let rows = rows.unwrap_or_default();
        if rows.is_empty() {
            lines.push("no stashes".into());
        } else {
            lines.push(format!(
                "{} stash(es); address these by MESSAGE, never by position:",
                rows.len()
            ));
            lines.extend(rows.iter().map(|(_r, m)| format!("  {m}")));
        }
        return Ok(lines);
    }
    let (reference, msg) = resolve(rows, needle, "fab work stash list")?;
    let words: Vec<&str> = if sub == "show" {
        vec!["stash", "show", "-p", &reference]
    } else {
        vec!["stash", sub, &reference]
    };
    let ran = git.call(&venue, &words, How::default());
    if !ran.ok() {
        let detail = if ran.err.is_empty() { &ran.out } else { &ran.err };
        return refused(
            format!(
                "fab work stash: git stash {sub} failed on {reference} ({msg}): {detail}"
            ),
            2,
        );
    }
    lines.push(format!("{sub} {msg}"));
    if !ran.out.is_empty() {
        lines.push(ran.out.clone());
    }
    Ok(lines)
}

/// The acting seat: the name the front proved the key under. A stash of a foreign-held room needs it to tell the
/// holder apart, so a call with no proved name is refused (gen3 need_actor guards the foreign-write arm).
fn actor(caller: &Caller) -> String {
    caller.name.unwrap_or_default().to_owned()
}

/// The live holder of the lane lease (`worktree:<token>:<lane>`), or None when the book carries no live grant. A book
/// that does not read reads as no holder here: a forced/foreign check that cannot see the lease does not invent one, and
/// the stash still only touches this room.
fn holder_of(settings: &Settings, root: &Path, lane: &str) -> Result<Option<String>, Stop> {
    let token = root
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let res = format!("worktree:{token}:{lane}");
    let book = Book::open(root, settings);
    let Ok(grants) = book.read() else {
        return Ok(None);
    };
    Ok(grants
        .live(&res)
        .and_then(|g| g.get("holder"))
        .and_then(Value::as_str)
        .map(str::to_owned))
}

/// gen3 shared_entries: `git stash list --format=%gd\t%gs`, as (revision, message) rows; None when git cannot list.
fn shared_entries(git: &Git, venue: &Path) -> Result<Option<Vec<(String, String)>>, Stop> {
    let ran = git.run(venue, &["stash", "list", "--format=%gd\t%gs"]);
    if !ran.ok() {
        return Ok(None);
    }
    Ok(Some(parse_rows(&ran.out)))
}

/// gen3 lane_entries: `git for-each-ref refs/lanes/<lane>/stash/`, newest first, as (refname, subject); None when git
/// cannot read the refs.
fn lane_entries(git: &Git, venue: &Path, lane: &str) -> Result<Option<Vec<(String, String)>>, Stop> {
    let pattern = format!("refs/lanes/{lane}/stash/");
    let ran = git.run(
        venue,
        &[
            "for-each-ref",
            "--sort=-committerdate",
            "--format=%(refname)\t%(contents:subject)",
            &pattern,
        ],
    );
    if !ran.ok() {
        return Ok(None);
    }
    Ok(Some(parse_rows(&ran.out)))
}

fn parse_rows(out: &str) -> Vec<(String, String)> {
    out.lines()
        .filter_map(|line| line.split_once('\t'))
        .map(|(a, b)| (a.trim().to_owned(), b.trim().to_owned()))
        .collect()
}

/// gen3 resolve: the one stash whose MESSAGE contains `needle` (case-insensitive). A `stash@{N}` POSITION is refused
/// by name; no hit, or more than one, refuses rather than guessing.
fn resolve(
    rows: Option<Vec<(String, String)>>,
    needle: &str,
    hint: &str,
) -> Result<(String, String), Stop> {
    if needle.is_empty() {
        return refused(
            format!("fab work stash: name the stash by a distinctive part of its MESSAGE ({hint})"),
            2,
        );
    }
    if positional(needle) {
        return refused(
            format!(
                "fab work stash: REFUSED: '{needle}' is a POSITION in the stash stack, not an identifier; it names a different stash the moment anyone drops one. Name it by MESSAGE instead: {hint}"
            ),
            2,
        );
    }
    let Some(rows) = rows else {
        return refused(
            "fab work stash: cannot read the stash list; treat this as UNKNOWN",
            2,
        );
    };
    let lower = needle.to_lowercase();
    let hits: Vec<&(String, String)> = rows.iter().filter(|(_r, m)| m.to_lowercase().contains(&lower)).collect();
    match hits.as_slice() {
        [] => refused(
            format!("fab work stash: no stash message contains {needle:?} ({hint})"),
            2,
        ),
        [one] => Ok((one.0.clone(), one.1.clone())),
        many => {
            let listing: Vec<String> = many.iter().map(|(_r, m)| format!("    {m}")).collect();
            refused(
                format!(
                    "fab work stash: AMBIGUOUS: {} stashes match {needle:?}; refusing to guess:\n{}",
                    many.len(),
                    listing.join("\n")
                ),
                2,
            )
        }
    }
}

/// gen3 `_POSITIONAL_STASH`: `stash@{N}` or `@{N}` — a stack position, never an identifier.
fn positional(needle: &str) -> bool {
    let bytes = needle.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'{' {
            // a `{` with only digits and a `}` after it, and `@{` or `stash@{` before it
            let (mut j, mut digits) = (i + 1, false);
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                j += 1;
                digits = true;
            }
            if digits && j < bytes.len() && bytes[j] == b'}' {
                let before = &needle[..i];
                if before.ends_with("stash@") || before.ends_with('@') {
                    return true;
                }
            }
        }
        i += 1;
    }
    false
}

/// gen3 lane_push: capture the room's tracked edits AND untracked files by staging them in a throwaway
/// `GIT_INDEX_FILE`, `git stash create`, then write `refs/lanes/<lane>/stash/<stamp>` (`refs/stash` is never touched),
/// then reset the room back to HEAD. Nothing is written when the tree is clean.
fn lane_push(git: &Git, venue: &Path, lane: &str, message: &str) -> Result<Vec<String>, Stop> {
    let message = if message.is_empty() {
        format!("{lane} lane stash")
    } else {
        message.to_owned()
    };
    // The live index's path (so the throwaway starts as a copy of it); a checkout with none starts empty.
    let idx = git.run(venue, &["rev-parse", "--git-path", "index"]);
    if !idx.ok() || idx.out.is_empty() {
        return refused(
            format!(
                "fab work stash: could not resolve git index, so NOTHING was stashed: {}",
                idx.err
            ),
            2,
        );
    }
    let real_idx = {
        let p = Path::new(&idx.out);
        if p.is_absolute() {
            p.to_path_buf()
        } else {
            venue.join(p)
        }
    };
    let tmp_idx = temp_path();
    let copied = if real_idx.exists() {
        std::fs::copy(&real_idx, &tmp_idx).is_ok()
    } else {
        true // no live index: the throwaway starts absent, and git creates it on the first `add`
    };
    if !copied {
        let _ = std::fs::remove_file(&tmp_idx);
        return Ok(vec!["fab work stash: could not copy the index, so NOTHING was stashed".to_owned()]);
    }
    let tmp = tmp_idx.to_string_lossy().into_owned();
    let env = [("GIT_INDEX_FILE", tmp.as_str())];
    let added = git.call(venue, &["add", "-A"], How { env: &env, ..How::default() });
    if !added.ok() {
        let _ = std::fs::remove_file(&tmp_idx);
        return refused(
            format!(
                "fab work stash: git add -A failed before the capture, so NOTHING was stashed: {}",
                added.err
            ),
            2,
        );
    }
    let created = git.call(venue, &["stash", "create", &message], How { env: &env, ..How::default() });
    let _ = std::fs::remove_file(&tmp_idx);
    if !created.ok() {
        return refused(
            format!(
                "fab work stash: git stash create failed, so NOTHING was stashed: {}",
                created.err
            ),
            2,
        );
    }
    let sha = created.out.trim().to_owned();
    if sha.is_empty() {
        return Ok(vec![format!(
            "nothing to stash: {lane}'s working tree is clean (no ref written)"
        )]);
    }
    // A unique stamp the way gen3 names it: `YYYY-MM-DDTHH-MM-SSZ`, suffixed `-N` when that second already holds a
    // different stash.
    let stamp = stamp();
    let mut name = stamp.clone();
    let mut n = 1;
    let reference = loop {
        let candidate = lane_stash_ref(lane, &name);
        let cur = git.run(venue, &["rev-parse", "--verify", "-q", &candidate]);
        if !cur.ok() || cur.out.is_empty() || cur.out == sha {
            break candidate;
        }
        n += 1;
        name = format!("{stamp}-{n}");
    };
    let updated = git.run(venue, &["update-ref", &reference, &sha]);
    if !updated.ok() {
        return refused(
            format!(
                "fab work stash: could not write {reference}, so the work is NOT stashed: {}",
                updated.err
            ),
            2,
        );
    }
    let mut lines = vec![format!("stashed {message} -> {reference}")];
    let clean_back: [&[&str]; 3] = [
        &["reset", "-q", "HEAD"],
        &["checkout", "-q", "HEAD", "--", "."],
        &["clean", "-qfd"],
    ];
    for words in clean_back {
        let ran = git.run(venue, words);
        if !ran.ok() {
            lines.push(format!(
                "WARNING: `git {}` did not complete ({}); the tree may still be dirty. The stash is safe at {reference}",
                words.join(" "),
                ran.err
            ));
        }
    }
    Ok(lines)
}

/// gen3 lane_act: `drop`, or `show`/`apply`/`pop` on the one resolved stash, read back by its ref before acting.
fn lane_act(
    git: &Git,
    venue: &Path,
    action: &str,
    needle: &str,
    rows: Option<Vec<(String, String)>>,
    hint: &str,
) -> Result<Vec<String>, Stop> {
    let (reference, msg) = resolve(rows, needle, hint)?;
    let sha = git.run(venue, &["rev-parse", "--verify", "-q", &reference]);
    if !sha.ok() || sha.out.is_empty() {
        return refused(
            format!("fab work stash: {reference} could not be read back; nothing was done"),
            2,
        );
    }
    let sha = sha.out;
    if action == "drop" {
        let dropped = git.run(venue, &["update-ref", "-d", &reference]);
        if !dropped.ok() {
            return refused(
                format!("fab work stash: could not drop {reference}: {}", dropped.err),
                2,
            );
        }
        return Ok(vec![format!(
            "dropped {msg} [{reference}]; its commit stays in the object store"
        )]);
    }
    let words: Vec<&str> = if action == "show" {
        vec!["stash", "show", "-p", &sha]
    } else {
        vec!["stash", "apply", &sha]
    };
    let ran = git.run(venue, &words);
    if !ran.ok() {
        let detail = if ran.err.is_empty() { &ran.out } else { &ran.err };
        return refused(
            format!(
                "fab work stash: git {} failed on {reference} ({msg}): {detail}",
                words[..2].join(" ")
            ),
            2,
        );
    }
    if action == "apply" || action == "pop" {
        // A stash re-adds new files as staged additions; gen3 resets just those paths so the tree reads as it did
        // before the push. The added paths ride stdin, never argv (a wide stash passes the argument limit).
        let added = git.run(venue, &["diff", "--name-only", "-z", "--diff-filter=A", &format!("{sha}^1"), &sha]);
        if added.ok() && !added.out.trim_matches('\0').is_empty() {
            let bytes = added.out.as_bytes();
            git.call(
                venue,
                &[
                    "reset",
                    "-q",
                    "--pathspec-from-file=-",
                    "--pathspec-file-nul",
                ],
                How { stdin: Some(bytes), ..How::default() },
            );
        }
    }
    if action == "pop" {
        let dropped = git.run(venue, &["update-ref", "-d", &reference]);
        if !dropped.ok() {
            return refused(
                format!(
                    "fab work stash: applied {msg} but could not drop {reference}: {}",
                    dropped.err
                ),
                2,
            );
        }
    }
    let mut lines = vec![format!("{action} {msg} [{reference}]")];
    if !ran.out.is_empty() {
        lines.push(ran.out.clone());
    }
    Ok(lines)
}

/// A throwaway index path in the system temp dir: this process's id, time and a counter keep it unique per call.
fn temp_path() -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let name = format!("fab-lane-idx-{}-{nanos}-{seq}", std::process::id());
    std::env::temp_dir().join(name)
}

/// gen3's stamp: `YYYY-MM-DDTHH-MM-SSZ`, UTC.
fn stamp() -> String {
    let iso = crate::clock::iso(crate::clock::now());
    // `2026-11-30T00:53:20Z` -> `2026-11-30T00-53-20Z`
    iso.replace(':', "-")
}

#[cfg(test)]
mod hardening_w2_tests {
    use super::*;

    #[test]
    fn stash_positional_detects_at_brace_after_earlier_brace() {
        assert!(positional("stash@{0}"));
        assert!(positional("@{2}"));
        assert!(positional("{prefix}@{0}"));
        assert!(positional("foo{bar} stash@{12}"));
        assert!(!positional("feat{1}"));
    }
}
