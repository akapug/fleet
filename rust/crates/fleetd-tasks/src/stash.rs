//! The lane-private half is whole here. `push` captures the room's tracked edits AND untracked files by staging them in
//! a throwaway `GIT_INDEX_FILE`, so the live index is never touched (`git stash create` then `update-ref`); it then
//! `reset`/`checkout`/`clean`s the room back to HEAD. `list`/`show`/`apply`/`pop`/`drop` read the lane's refs back and
//! act on the one stash whose message contains the needle; a `stash@{N}` position is refused by name (the stack moves
//! under a drop). A lane room (`<root>-wt/<lane>` or a seat's `<root>-wt/seats/<lane>`) is the only venue: the shared
//! checkout is refused, because this path exists to keep work OFF the shared stack.

use crate::custody::Book;
use crate::git::{Git, How};
use crate::settings::Settings;
use crate::verbs::Say;
use crate::work::Stop;
use crate::Caller;
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
const USAGE: &str = "usage: fab work stash push <msg> | stash list|apply|pop|drop|show <msg|stamp|commit> [--lane: only this lane's own] [--force --reason TEXT] [--repo PATH]";

const STASH_FLAGS: [(&str, bool); 4] = [
    ("--lane", false),
    ("--force", false),
    ("--reason", true),
    ("--repo", true),
];

fn lane_stash_ref(lane: &str, name: &str) -> String {
    format!("refs/lanes/{lane}/stash/{name}")
}

type Opts = BTreeMap<&'static str, String>;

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
    match run(&settings, root, args, cwd, caller) {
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

fn lane_here(git: &Git, root: &Path, where_: Option<&Path>) -> Result<Option<String>, Stop> {
    let dir = where_.unwrap_or_else(|| Path::new("."));
    let top = git.run(dir, &["rev-parse", "--show-toplevel"]);
    if !top.ok() || top.out.is_empty() {
        return Err(Stop::Unknown(format!(
            "the toplevel of {} did not read ({}), so its lane is UNKNOWN; nothing was stashed",
            dir.display(),
            top.err.trim()
        )));
    }
    // The read answered with a directory that does not canonicalize: UNKNOWN, not "no lane here".
    let top =
        std::fs::canonicalize(&top.out).map_err(|why| Stop::Unknown(format!("{} does not canonicalize ({why}); its lane is UNKNOWN; nothing was stashed", top.out)))?;
    let base = PathBuf::from(format!("{}-wt", root.display()));
    // `<root>-wt/<lane>`, or the seat shape `<root>-wt/seats/<lane>`.
    if top.parent() == Some(base.as_path()) {
        return Ok(top.file_name().map(|n| n.to_string_lossy().into_owned()));
    }
    let seats = base.join("seats");
    if top.parent() == Some(seats.as_path()) {
        return Ok(top.file_name().map(|n| n.to_string_lossy().into_owned()));
    }
    Ok(None)
}

/// The lane room `venue` lies in, as (shared checkout, room, lane); None where it lies in none, or in no repository.
fn own_room(git: &Git, opts: &Opts, cwd: &str, venue: &Path) -> Result<Option<(PathBuf, PathBuf, String)>, Stop> {
    let Ok(root) = root_of(opts, cwd) else { return Ok(None) };
    let Some(lane) = lane_here(git, &root, Some(venue))? else { return Ok(None) };
    let top = git.run(venue, &["rev-parse", "--show-toplevel"]);
    if !top.ok() || top.out.is_empty() {
        return Err(Stop::Unknown(format!("the toplevel of {} did not read ({})", venue.display(), top.err.trim())));
    }
    Ok(Some((root, PathBuf::from(top.out), lane)))
}

/// Whether `sub` may act in `lane`'s room: None when nobody else holds it, the note of a forced write, or the refusal.
fn foreign_write(settings: &Settings, book_root: &Path, root: &Path, lane: &str, sub: &str, opts: &Opts, caller: &Caller) -> Result<Option<String>, Stop> {
    let token = root.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let Some(holder) = holder_of(settings, book_root, &token, lane)?.filter(|h| h != &actor(caller)) else {
        return Ok(None);
    };
    if !opts.contains_key("--force") {
        return refused(
            format!(
                "fab work stash: REFUSED: lane {lane}'s room is leased by {holder}; `fab work stash {sub}` writes inside their worktree, so it is the holder's to run. Routing one anyway takes `--force --reason \"<why>\"`"
            ),
            2,
        );
    }
    Ok(Some(format!(
        "lane {lane} lease held by {holder}; this is a forced foreign write (--reason: {})",
        opts.get("--reason").map(String::as_str).unwrap_or("")
    )))
}

fn run(settings: &Settings, book_root: &Path, args: &[String], cwd: &str, caller: &Caller) -> Result<Vec<String>, Stop> {
    let (opts, pos) = parse(args)?;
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
            return Err(Stop::Unknown(format!(
                "the toplevel of {} did not read ({}), so whether this is a lane room is UNKNOWN; nothing was stashed",
                venue.display(),
                top.err.trim()
            )));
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
        // The lane's own name is a second read of the same directory; a failed one is UNKNOWN, and a read that
        // answered and named no `<root>-wt` parent is a directory the lane does not live in.
        let Some(found) = lane_here(&git, &root, Some(Path::new(&top.out)))? else {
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
        if !matches!(sub, "list" | "show") {
            note = foreign_write(settings, book_root, &root, &lane, sub, &opts, caller)?;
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
                return Err(Stop::Unknown(format!("cannot read refs/lanes/{lane}/stash/*, which is not the same as empty")));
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
                lines.extend(rows.iter().map(|r| format!("  {}  [{}]", r.msg, r.reference)));
            }
            return Ok(lines);
        }
        let mut acted = lane_act(&git, &venue, sub, needle, rows, "fab work stash list --lane")?;
        lines.append(&mut acted);
        return Ok(lines);
    }
    // No `--lane`: in a lane room its own stashes first (`push` put them there), then the shared stack.
    let own = own_room(&git, &opts, cwd, &venue)?;
    let own_rows = match &own {
        Some((_, top, lane)) => lane_entries(&git, top, lane)?
            .ok_or_else(|| Stop::Unknown(format!("cannot read refs/lanes/{lane}/stash/*, which is not the same as empty")))?,
        None => Vec::new(),
    };
    // An identifier outranks a message in either source. A failed stack read cannot rule out an exact match.
    let rows = shared_entries(&git, &venue)?;
    if sub != "list" {
        let Some(shared) = &rows else {
            return Err(Stop::Unknown(format!("cannot read the stash list of {}; use --lane for lane stashes only", venue.display())));
        };
        let shared_id = shared.iter().any(|r| r.exact(needle));
        if shared_id && own_rows.iter().any(|r| r.exact(needle)) {
            return refused(format!("fab work stash: AMBIGUOUS: {needle:?} names both a lane and a shared stash; nothing changed"), 2);
        }
        if let Some((root, top, lane)) = own.as_ref().filter(|_| !shared_id && !hits(&own_rows, needle).is_empty()) {
            if sub != "show" {
                lines.extend(foreign_write(settings, book_root, root, lane, sub, &opts, caller)?);
            }
            lines.append(&mut lane_act(&git, top, sub, needle, Some(own_rows), "fab work stash list")?);
            return Ok(lines);
        }
    }
    if sub == "list" {
        let Some(rows) = rows else {
            return Err(Stop::Unknown(format!("cannot read the stash list of {}, which is not the same as empty", venue.display())));
        };
        if own_rows.is_empty() && rows.is_empty() {
            lines.push("no stashes".into());
        }
        if let Some((_, _, lane)) = own.as_ref().filter(|_| !own_rows.is_empty()) {
            lines.push(format!("{} stash(es) of this lane, {lane}; address these by MESSAGE:", own_rows.len()));
            lines.extend(own_rows.iter().map(|r| format!("  {}  [{}]", r.msg, r.id)));
        }
        if !rows.is_empty() {
            let whose = if own.is_some() { " on the stack all lanes share" } else { "" };
            lines.push(format!("{} stash(es){whose}; address these by MESSAGE, never by position:", rows.len()));
            lines.extend(rows.iter().map(|r| format!("  {}  [{}]", r.msg, r.id)));
        }
        return Ok(lines);
    }
    let Row { reference, id, oid, msg } = resolve(rows, needle, "fab work stash list")?;
    let here = own.as_ref().map(|(_, _, lane)| lane.as_str());
    if let Some(theirs) = lane_of_row(&msg).filter(|l| sub != "show" && Some(*l) != here) {
        if needle != id && needle != oid && !needle.to_lowercase().contains(&format!("lane/{theirs}").to_lowercase()) {
            return refused(
                format!("fab work stash: REFUSED: that stash was made on lane/{theirs}, not here; nothing changed. If you mean it, name its lane too: fab work stash {sub} {msg:?}"),
                2,
            );
        }
    }
    let words: Vec<&str> = if sub == "show" {
        vec!["stash", "show", "-p", &oid]
    } else if sub == "apply" {
        vec!["stash", "apply", &oid]
    } else {
        // Git pop/drop require a stack position. Recheck it last; this is not atomic with an outside writer.
        let fresh = shared_entries(&git, &venue)?.ok_or_else(|| Stop::Unknown("cannot recheck the shared stash list".into()))?;
        if !fresh.iter().any(|r| r.reference == reference && r.oid == oid && r.msg == msg) {
            return refused("fab work stash: shared stack changed; nothing done. Check `fab work stash list` again", 2);
        }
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

/// The acting seat: the name the front proved the key under.
fn actor(caller: &Caller) -> String {
    caller.name.unwrap_or_default().to_owned()
}

/// The live holder of the lane lease (`worktree:<token>:<lane>`), or None when the book carries no live grant.
///
/// `book_root` is the STATE root, where `Book::open` looks under `fleetd.chat_dir`; `token` names the checkout, which
/// is what the grant's resource key carries. They are not the same directory: reading the book beneath the checkout
/// found no file at all, which read as "no holder" and let a foreign stash write through.
fn holder_of(settings: &Settings, book_root: &Path, token: &str, lane: &str) -> Result<Option<String>, Stop> {
    let res = format!("worktree:{token}:{lane}");
    let book = Book::open(book_root, settings);
    let grants = book.read().map_err(|why| {
        Stop::Unknown(format!(
            "the claims book does not read ({why}), so the holder of lane {lane} is UNKNOWN; a foreign stash write inside a holder's room is not proved"
        ))
    })?;
    Ok(grants
        .live(&res)
        .and_then(|g| g.get("holder"))
        .and_then(Value::as_str)
        .map(str::to_owned))
}

/// One stash: the revision git acts on, the word that names it alone (a lane stash's stamp, a shared one's commit), and
/// its message.
#[derive(Clone)]
struct Row {
    reference: String,
    id: String,
    oid: String,
    msg: String,
}

impl Row {
    fn exact(&self, needle: &str) -> bool {
        !needle.is_empty() && (self.id == needle || self.reference == needle || self.oid == needle)
    }
}

fn shared_entries(git: &Git, venue: &Path) -> Result<Option<Vec<Row>>, Stop> {
    let ran = git.run(venue, &["stash", "list", "--format=%gd\t%h\t%H\t%gs"]);
    if !ran.ok() {
        return Ok(None);
    }
    Ok(Some(parse_rows(&ran.out)))
}

fn lane_entries(git: &Git, venue: &Path, lane: &str) -> Result<Option<Vec<Row>>, Stop> {
    let pattern = format!("refs/lanes/{lane}/stash/");
    let ran = git.run(
        venue,
        &[
            "for-each-ref",
            "--sort=-committerdate",
            "--format=%(refname)\t%(refname:lstrip=4)\t%(objectname)\t%(contents:subject)",
            &pattern,
        ],
    );
    if !ran.ok() {
        return Ok(None);
    }
    Ok(Some(parse_rows(&ran.out)))
}

fn parse_rows(out: &str) -> Vec<Row> {
    out.lines()
        .filter_map(|line| {
            let mut parts = line.splitn(4, '\t').map(|p| p.trim().to_owned());
            Some(Row { reference: parts.next()?, id: parts.next()?, oid: parts.next()?, msg: parts.next()? })
        })
        .collect()
}

/// The rows `needle` names: the one whose id or full ref it is, else each whose message contains it.
fn hits<'a>(rows: &'a [Row], needle: &str) -> Vec<&'a Row> {
    if needle.is_empty() {
        return Vec::new();
    }
    let exact: Vec<_> = rows.iter().filter(|r| r.exact(needle)).collect();
    if !exact.is_empty() {
        return exact;
    }
    let lower = needle.to_lowercase();
    rows.iter().filter(|r| r.msg.to_lowercase().contains(&lower)).collect()
}

/// The lane a stash's message says it was made on (`On lane/X: ...`, `WIP on lane/X: ...`).
fn lane_of_row(msg: &str) -> Option<&str> {
    let branch = msg.strip_prefix("On ").or_else(|| msg.strip_prefix("WIP on "))?;
    Some(branch.strip_prefix("lane/")?.split_once(':')?.0)
}

fn resolve(
    rows: Option<Vec<Row>>,
    needle: &str,
    hint: &str,
) -> Result<Row, Stop> {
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
    match hits(&rows, needle).as_slice() {
        [] => refused(
            format!("fab work stash: no stash message contains {needle:?} ({hint})"),
            2,
        ),
        [one] => Ok((*one).clone()),
        many => {
            let listing: Vec<String> = many.iter().map(|r| format!("    {}  [{}]", r.msg, r.id)).collect();
            refused(
                format!(
                    "fab work stash: AMBIGUOUS: {} stashes match {needle:?}; refusing to guess. Name one by the word in its brackets:\n{}",
                    many.len(),
                    listing.join("\n")
                ),
                2,
            )
        }
    }
}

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

pub(crate) fn lane_push(git: &Git, venue: &Path, lane: &str, message: &str) -> Result<Vec<String>, Stop> {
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

fn lane_act(
    git: &Git,
    venue: &Path,
    action: &str,
    needle: &str,
    rows: Option<Vec<Row>>,
    hint: &str,
) -> Result<Vec<String>, Stop> {
    let Row { reference, msg, .. } = resolve(rows, needle, hint)?;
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

fn stamp() -> String {
    let iso = crate::clock::iso(crate::clock::now());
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
