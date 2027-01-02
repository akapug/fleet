
use super::*;

#[allow(clippy::too_many_arguments)] // the call's request and the readings it acts on
pub(crate) fn release(
    tasks: &crate::Tasks,
    book: &Book,
    settings: &Settings,
    args: &[String],
    cwd: &str,
    caller: &Caller,
    caller_pid: Option<u32>,
    panes: Panes,
) -> Result<Vec<String>, Stop> {
    let (opts, pos) = parse("release", args)?;
    if opts.contains_key("--old") {
        return old::release(tasks, settings, &opts, &pos, cwd, caller, panes);
    }
    if opts.contains_key("--tip") || opts.contains_key("--by") {
        return file_superseded(tasks, settings, &opts, &pos, cwd, caller);
    }
    let Some(path) = opts.get("--path") else {
        return release_lane(tasks, book, settings, &opts, &pos, cwd, caller, caller_pid, panes, false);
    };
    if !pos.is_empty()
        || ["--stale", "--park", "--superseded", "--generation"]
            .iter()
            .any(|f| opts.contains_key(f))
    {
        return refused(
            "fab work release: --path releases a shared-checkout path lease and takes no lane, --stale, --park, --superseded, or --generation; nothing released",
            2,
        );
    }
    let root = root_of(&opts, cwd)?;
    let seat = actor("release", &opts, caller)?;
    let (res, _, _) = path_resource(&root, path)?;
    book.change(|g: &mut Grants| {
        g.sweep();
        let Some(grant) = g.live(&res) else {
            return refused(format!("fab work: {res} is not claimed"), 1);
        };
        let holder = grant
            .get("holder")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        if holder != seat {
            return refused(
                format!("fab work: {res} stays held by {holder}; only its holder may release it"),
                1,
            );
        }
        if opts
            .get("--lease")
            .is_some_and(|l| grant.get("lease").and_then(Value::as_str) != Some(l))
        {
            return refused(
                format!("fab work: {res} stays held; release needs the granting lease id"),
                1,
            );
        }
        g.rows.remove(&res);
        Ok((vec![format!("fab work: {res} released")], true))
    })
}

pub(crate) fn held_elsewhere(g: &Grants, seat: &str, lane: &str, here: &str) -> Option<String> {
    let (resource, grant) = g.all_live().find(|(r, g)| {
        crate::custody::worktree_lane(r) == Some(lane) && g.get("holder").and_then(Value::as_str) == Some(seat)
    })?;
    let (token, _) = resource.strip_prefix("worktree:")?.split_once(':')?;
    if token == here {
        return None;
    }
    let lease = grant.get("lease").and_then(Value::as_str).unwrap_or("ID");
    // The grant's `repo` names the checkout's git dir; the repository is its parent.
    let path = grant.get("repo").and_then(Value::as_str).map(|repo| {
        let p = Path::new(repo);
        p.parent().unwrap_or(p).display().to_string()
    });
    Some(format!(
        "fab work: {lane} is held in {token}: fab work release {lane} --lease {lease}{repo}; nothing released here",
        repo = path.map(|p| format!(" --repo {p}")).unwrap_or_default()
    ))
}

#[allow(clippy::too_many_arguments)] // the call's request and the readings it acts on
pub(crate) fn release_lane(
    tasks: &crate::Tasks,
    book: &Book,
    settings: &Settings,
    opts: &Opts,
    pos: &[String],
    cwd: &str,
    caller: &Caller,
    caller_pid: Option<u32>,
    panes: Panes,
    stale_ridden: bool,
) -> Result<Vec<String>, Stop> {
    let root = root_of(opts, cwd)?;
    let git = Git {
        timeout: settings.git_timeout,
    };
    let here = || -> Result<Option<String>, Stop> {
        let top = git.run(Path::new(cwd), &["rev-parse", "--show-toplevel"]);
        let base = format!("{}-wt", root.display());
        if !top.ok() || top.out.is_empty() {
            return Err(Stop::Unknown(format!(
                "the toplevel of {cwd} did not read ({}), so whether this is a lane room is UNKNOWN; the lane is not released",
                top.err.trim()
            )));
        }
        Ok((Path::new(&top.out).parent() == Some(Path::new(&base)))
            .then(|| Path::new(&top.out).file_name().map(|n| n.to_string_lossy().into_owned()))
            .flatten())
    };
    let lane = match pos.first() {
        Some(word) => Some(word.strip_prefix("lane/").unwrap_or(word).to_owned()),
        None => here()?,
    };
    let Some(lane) = lane.filter(|l| lane_ok(l) && pos.len() <= 2) else {
        let room = here().ok().flatten();
        let wrong = if pos.len() > 2 {
            format!("too many words: release takes one lane and got {}", pos.len())
        } else if let Some(l) = pos.first() {
            format!("{l:?} is not a lane name (letters, digits and . _ -, at most 64)")
        } else {
            "no lane named, and this folder is not a lane room".to_owned()
        };
        let works = room.map_or_else(|| "Name the lane: fab work release <lane> [--lease ID].".to_owned(), |h| format!("For this room: fab work release {h} [--lease ID]."));
        return refused(format!("fab work release: {wrong}. {works}\n{RELEASE_USAGE} (the lane infers only from inside its room; `fab work list` reprints your own lease id)"), 2);
    };
    let (stale, gone, want, park) = (
        opts.contains_key("--stale"),
        opts.get("--superseded"),
        opts.get("--generation"),
        opts.contains_key("--park"),
    );
    if stale && (gone.is_some() || want.is_some() || park || opts.contains_key("--lease")) {
        return refused("fab work: --stale releases a gone holder's grant alone and takes no --lease, --park, --superseded or --generation; nothing was released", 2);
    }
    if want.is_some_and(|w| w != "none" && !w.parse::<u64>().is_ok_and(|n| n > 0)) {
        return refused(
            "fab work: --generation wants a positive N or none; nothing was released",
            2,
        );
    }
    if want.is_some() && (park || gone.is_some()) {
        return refused("fab work: --generation binds a release to one live grant and cannot park or supersede; nothing released", 2);
    }
    if gone.is_some_and(|g| g.trim().is_empty() || g.contains('\n') || g.chars().count() > settings.retire.reason_max) {
        return refused(format!("fab work: --superseded takes one printable line of at most {} characters; nothing released", settings.retire.reason_max), 2);
    }
    let seat = actor("release", opts, caller)?;
    let token_of = root
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let res = format!("worktree:{token_of}:{lane}");
    if stale {
        let (mut lines, stands) = release_stale(tasks, book, &git, &root, &lane, &res, seat, caller_pid)?;
        // The room goes by the release's own judgement, now that no lease holds it; where it stays, the answer says why.
        if stands {
            let own: Opts = [("--repo", root.display().to_string())].into_iter().collect();
            match release_lane(tasks, book, settings, &own, std::slice::from_ref(&lane), cwd, caller, caller_pid, panes, true) {
                Ok(more) => lines.extend(more),
                Err(Stop::Refused(why, _)) => lines.push(format!("fab work: THE ROOM STAYS: {}", why.trim_start_matches("fab work: "))),
                Err(Stop::Unknown(why)) => lines.push(format!("fab work: THE ROOM STAYS: UNKNOWN: {why}; when that reads again: fab work release {lane} --stale --repo {}", root.display())),
            }
        }
        return Ok(lines);
    }
    let lease = opts.get("--lease").or(pos.get(1)).map(String::as_str);
    let branch = format!("lane/{lane}");
    let (path, mut room) = room_of(&git, &root, &lane, true)?;
    let off = room
        .as_ref()
        .is_some_and(|r| r.branch.as_deref() != Some(&format!("refs/heads/{branch}")));
    if off && park {
        let room = room.as_ref().expect("off lane is a room");
        return refused(format!("fab work: room {path} {}, so --park has no lane branch to WIP-commit onto; nothing released. Release without --park (the room is left as it is), or put it back on its lane first: {}", off_lane(room, &lane), switch_back(&path, &lane)), 1);
    }
    let book_now = book.read()?;
    let grant = book_now.live(&res).cloned();
    let ended = book_now.rows.get(&res).and_then(Value::as_object).cloned();
    // The hint names only what the caller must still present. A lane its own seat holds needs no lease at all, so
    // printing one there would send the seat back with a word it does not need and cannot read.
    let again = format!(
        "fab work release {lane}{} --repo {}",
        if lease.is_some() {
            format!(" --lease {}", lease.unwrap_or("ID"))
        } else {
            String::new()
        },
        root.display()
    );
    if let Some(grant) = &grant {
        if let Some(why) = binding(grant, seat, lease, None) {
            let holder = grant
                .get("holder")
                .and_then(Value::as_str)
                .unwrap_or("None");
            return refused(format!("fab work: {res} stays held by {holder}; release needs {why} (`fab work list` reprints your own lease id); nothing released"), 1);
        }
        let held = grant.get("generation").and_then(Value::as_u64);
        if let Some(want) = want {
            let want = want.parse::<u64>().ok();
            if held != want {
                let show = |n: Option<u64>| n.map_or("None".to_owned(), |n| n.to_string());
                return refused(format!("fab work: {res} stays held; its grant generation is {}, not {}; nothing released", show(held), show(want)), 1);
            }
        }
    } else if want.is_some() {
        return refused(format!("fab work: {res} is no longer claimed, so the grant this release names is gone; nothing released and room {path} untouched"), 1);
    }
    let mut lines = Vec::new();
    let mut dirty = false;
    if let Some(gone) = room.as_ref().filter(|r| folder_gone(r, &branch)) {
        let to = crate::workgc::record_aside(&gone.admin, &gone.path, &root, settings).map_err(|why| Stop::Refused(format!("fab work: the folder {path} is gone and {why}; nothing released"), 1))?;
        lines.push(format!("fab work: the folder {path} was gone already; git's record of it is in {}", to.display()));
        if grant.is_none() {
            lines.push(format!("fab work: {res} was not claimed; branch {branch} kept (`fab work claim {lane}` makes its room again)"));
            return Ok(lines);
        }
        room = None;
    }
    if room.is_some() && !off {
        if crate::retire::runs_from(Path::new(&path)) {
            return refused(format!("fab work: {path} supplies this running fleet; room and lease kept"), 1);
        }
        // Live work in the room is the FOLDER's business, not the claim's: it keeps the room (the removal's own custody
        // decision — retire_room's custody, retire::still, the gc's recheck) and still ends the claim over it, so the board
        // counts a seat that has shipped everything as having shipped it. A room the release retires answers for itself
        // below; this read is only for the rooms it leaves, where a census that does not read says so and keeps the room.
        if let Some(held) = crate::retire::occupants(Path::new(&path)).ok().flatten() {
            // The pids only: whose it is comes from the bound reader, which reads a pid, not an answer string.
            let each: Vec<String> = crate::board::occupants(&[path.as_str()])
                .pids(&path)
                .iter()
                .map(|p| format!("  pid {p}, {}; its owner must move out of the room", tasks.live_work(seat, p, &path)))
                .collect();
            lines.push(format!("fab work: {path} is OCCUPIED ({held}), and the room stays: {} The claim ends all the same — the gc or `fab work release --old` takes this room once they are gone.", each.join("\n")));
        }
        let dirt = dirty_of(&git, &path);
        dirty = dirt.kept();
        if dirty && !park {
            return refused(format!("fab work: {path} is DIRTY of {}: two exits, no third: commit in the room and re-run, or --park, the way for a room older than its base (`{again} --park` saves them under refs/lanes/{lane}/stash, so no commit check runs; nothing is ever discarded)", dirt_words(&dirt)), 1);
        }
        if dirty {
            if grant.is_none()
                && gone_grant_proof(&tasks.root, &git, &root, &path, room.as_ref(), &lane, lease, ended.as_ref(), seat, stale || stale_ridden, book, &res)?.is_none()
            {
                return refused(format!("fab work: {path} is DIRTY of {}: {res} is not claimed and nothing proves the room is yours, so nothing is parked (nothing is ever discarded); commit in the room, then retry: {again}", dirt_words(&dirt)), 1);
            }
            let who = match crate::retire::occupants_by(caller_pid, Path::new(&path)) {
                Ok(None) => panes().map_or(true, |p| !p.at(Path::new(&path)).is_empty()).then(|| "a pane may be in it".to_owned()),
                Ok(held) => held,
                Err(_) => Some("who is in it did not read".to_owned()),
            };
            if let Some(who) = who {
                return refused(format!("fab work: {path} is DIRTY of {} and in use ({who}), so nothing is parked (nothing is ever discarded). A pipe behind this command (`| tail`) counts as in use too: run it alone. Else wait for it to finish or commit in the room, then retry: {again} --park", dirt_words(&dirt)), 1);
            }
        }
    }
    {
        let _held = match tasks.board.hold_within(crate::settings::BOARD_WARM_WAIT, &format!("work.release of {lane}")) {
            Ok(held) => held,
            Err(held_by) => return refused(format!("fab work: {}; nothing parked or released: {again}", board_busy(&held_by)), 1),
        };
        if dirty {
            lines.push(park_room(&git, &path, &lane)?);
        }
    }
    let project = project_of_root(tasks.root(), &root);
    let first = settings.land_record_first == "on";
    let doc = crate::workgc::land_doc_for(tasks.root());
    let verdict = {
        let mut resident = crate::board::Resident::new(settings);
        let shadow = (!first).then(|| tasks.root().join(".state/land-record-shadow.jsonl"));
        landedness(&mut resident, settings, &git, &root, &lane, &doc, project.as_deref(), first, shadow.as_deref())
    };
    let landed = [crate::vcs::LANE_LANDED, crate::vcs::LANE_UNSTARTED].contains(&verdict.state);
    let tip = resolve_ref_fast(&git, &root, &format!("refs/heads/{branch}"));
    let taken_out = tip.as_deref().is_some_and(|tip| crate::vcs::record_took_out(&doc, tip));
    // A lane's own room is the retirement's to remove wherever it was cut; a seat's home keeps.
    let kind = crate::workgc::release_kind(&root, tasks.root(), Path::new(&path), settings);
    // One remote named for this release, asked once and shared: the gate below reads it, and the words a kept room is
    // told with read the same answer.
    let (remote, no_remote_why) = if room.is_some() && !off { remote_of(&git, &root) } else { (None, None) };
    // A pushed tip is as safe as a landed one: the branch stays here and on the remote, so its clean room holds nothing
    // alone. `refs/remotes/` is this checkout's memory of a remote, not the remote, so the tip is judged against the
    // remote itself ([`on_remote`]: asks once, writes no ref, and an unread remote is UNKNOWN, never an absence).
    // UNKNOWN keeps the room, as every answer that did not read does.
    let asked = remote.as_deref().and_then(|far| tip.as_deref().map(|_| (far, on_remote(&git, &root, far, &[branch.as_str()]).remove(&branch).unwrap_or(Asked {
        state: OnRemote::Unknown,
        why: "the remote did not answer for it".to_owned(),
        oid: None,
    }))));
    let pushed = tip.as_deref().is_some_and(|_t| match asked.as_ref() {
        // The remote named the branch, so the tip is on it however it got there; a tracking ref of this checkout says
        // nothing either way. `ls-remote` is read-only, so no ref is written to make this say so twice.
        Some((_, Asked { state: OnRemote::Yes, .. })) => true,
        Some((_, Asked { state: OnRemote::No | OnRemote::Unknown, .. })) | None => false,
    });
    let retire = room.is_some() && !off && (landed || pushed || gone.is_some()) && kind.is_some();
    let proven = match (&grant, retire) {
        (None, true) => gone_grant_proof(&tasks.root, &git, &root, &path, room.as_ref(), &lane, lease, ended.as_ref(), seat, stale || stale_ridden, book, &res)?,
        _ => None,
    };
    let held_lease = grant.as_ref().and_then(|g| g.get("lease")).and_then(Value::as_str).map(str::to_owned).or(proven.clone());
    let proof = verdict.proof.clone();
    // Whether the room stayed because a live process is still in it: the folder stays, the claim went, so the answer
    // says the room stays rather than that it was removed.
    let mut room_stayed = false;
    let mut shelved = None;
    let released = book.change(|g: &mut Grants| -> Result<(bool, bool), Stop> {
        g.sweep();
        let now = g.live(&res).cloned();
        let fail_with = |msg: String| {
            let mut all = lines.clone();
            all.push(msg);
            refused(all.join("\n"), 1)
        };
        if now.is_some() != grant.is_some() || now.as_ref().and_then(|n| n.get("lease")) != grant.as_ref().and_then(|n| n.get("lease")) {
            return fail_with(format!("fab work: {res} changed under this release; nothing released, retry: {again}"));
        }
        if now.is_none() && room.is_none() {
            if let Some(said) = held_elsewhere(g, seat, lane.as_str(), token_of.as_str()) {
                return Err(Stop::Refused(said, 1));
            }
            return fail_with(format!("fab work: {res} is not claimed, and no room is registered at {path}; nothing to release or retire. A held lane releases with its token: fab work list names it"));
        }
        // The room is retired BEFORE the lease goes back, and a room that stays keeps the claim with it: a release finishes
        // whole or releases nothing, so no lease-free room is left for nobody to finish. The one exception is a room a live
        // process is still in: a claim and a folder are two things, so the claim ends at once (the board counts truly) and
        // the folder stays for that process to finish in, until the gc or `release --old` takes it.
        if retire {
            let superseded_by = (gone.is_some() && !park && !landed).then_some(seat);
            let (kept, moved) = retire_room(settings, tasks.root(), &root, &path, kind.unwrap_or("lane"), held_lease.as_deref(), &branch, tip.as_deref(), superseded_by, landed, caller_pid, panes);
            shelved = moved.map(|said| format!("fab work: {path}{said}"));
            if let Some(kept) = kept {
                let stays = if now.is_some() { format!(" ({res} stays held)") } else { String::new() };
                let mut all = lines.clone();
                all.extend(shelved.clone());
                all.push(match kept.live_work {
                    true => format!("fab work: room {path} kept: live work is still in it; the gc or `fab work release --old` takes it once that process is gone"),
                    false => format!("fab work: room {path} kept: {}; nothing released{stays}. Cure that, then retry: {again}", kept.lines),
                });
                if kept.live_work {
                    room_stayed = true;
                    let had = g.rows.remove(&res).is_some() && now.is_some();
                    return Ok((had, had));
                }
                return refused(all.join("\n"), 1);
            }
        }
        let had = g.rows.remove(&res).is_some() && now.is_some();
        Ok((had, had))
    })?;
    lines.extend(shelved);
    lines.push(if released {
        format!("fab work: {res} released")
    } else if proven.is_some() {
        format!("fab work: {res} has no grant in the lease ledger (the ledger does not outlive a reboot, and an ended TTL sweeps it); the room's lock lease:{} and lane/{lane}'s lease record match the presented lease and {seat}, so the room retires on that proof", proven.as_deref().map_or_else(String::new, |p| crate::text::cut(p, 8)))
    } else {
        format!("fab work: {res} is not claimed (its lease is already released); judging its room on a fresh proof, no lease touched")
    });
    if retire && room_stayed {
        lines.push(format!("fab work: room {path} stays: live work is still in it, and the claim ended all the same"));
    } else if retire {
        let why = match gone.filter(|_| !landed) {
            Some(reason) => format!("superseded: {reason}"),
            None if !landed => format!("{branch} is pushed; {proof}"),
            None => proof.clone(),
        };
        lines.push(format!("fab work: room {path} removed ({why})"));
    } else if off {
        let room = room.as_ref().expect("off lane is a room");
        lines.push(format!(
            "fab work: room {path} left as it is: it {}. Back on its lane: {}",
            off_lane(room, &lane),
            switch_back(&path, &lane)
        ));
        if !released {
            lines.push(format!("fab work: nothing released: {res} holds no lease"));
            return refused(lines.join("\n"), 1);
        }
    } else if room.is_some() {
        if kind.is_none() {
            lines.push(format!("fab work: room {path} kept: it is a seat's home or a room another part of fleet removes, not a lane's own room"));
        } else {
            lines.push(format!("fab work: room {path} kept: {proof}"));
            // The words a kept room is told with read the one answer the gate above already took, so a release asks
            // the remote once however it ends. A room with no proof of its own (already retired) is never told.
            let words = asked.map(|(far, asked)| (far.to_owned(), asked)).or_else(|| remote.as_deref().and_then(|far| tip.as_deref().map(|_| (far.to_owned(), on_remote(&git, &root, far, &[branch.as_str()]).remove(&branch).unwrap_or(Asked {
                state: OnRemote::Unknown,
                why: "the remote did not answer for it".to_owned(),
                oid: None,
            })))));
            if let Some((far, asked)) = words.as_ref() {
                let tip = tip.map(|t| crate::text::cut(&t, 12)).unwrap_or_default();
                match &asked.state {
                    // The remote holds the branch, so its commits are not alone here: the room is kept for the proof
                    // alone, and the reader is not sent to push what is already there.
                    OnRemote::Yes => lines.push(format!("fab work: the room stays because {proof}; {branch} is already on {far} ({tip}), so nothing to push. Retire it by landing the lane, or --superseded=REASON if it will never land")),
                    OnRemote::No if taken_out => lines.push(format!("fab work: the room stays because {branch} is on no remote (asked {far}: git ls-remote --heads {far} names no {branch}) and {proof}. To end this room: cure it in a new commit and run `fleet land enter` in its folder, or retire it with `fab work release {lane} --superseded 'WHAT REPLACED IT' --repo {0}`", root.display())),
                    OnRemote::No => lines.push(format!("fab work: the room stays because {branch} is on no remote (asked {far}: git ls-remote --heads {far} names no {branch}). This ends it, and the branch stays: git -C {0} push {far} {branch} && fab work release {lane} --stale --repo {0}", root.display())),
                    OnRemote::Unknown => lines.push(format!("fab work: the room stays because whether {branch} is on {far} is UNKNOWN: git ls-remote --heads {far} did not read ({}). Nothing pushed and nothing released; read it yourself: git -C {1} ls-remote {far}", crate::text::sentence(&asked.why, 120), root.display())),
                };
            } else if remote.is_none() {
                // A repository with no remote at all: there is nothing to ask, so the answer says that, and never the
                // UNKNOWN of a remote that could not be reached.
                let why = no_remote_why.as_deref().map(|why| format!(" (git remote did not read: {})", crate::text::sentence(why, 120))).unwrap_or_default();
                lines.push(format!("fab work: the room stays because {branch} is on no remote: this repository names none to ask{why}. Nothing pushed and nothing released; the branch stays. To end it: land {branch} onto the trunk, or --superseded=REASON if it will never land"));
            } else if grant.is_none() && gone.is_none() {
                lines.push(format!("fab work: next: land {branch} onto the trunk, then retry: fab work release {lane} (or, if it will never land: --superseded=REASON retires the room only and keeps the branch)"));
            }
        }
        if grant.is_none() && gone.is_none() {
            return refused(lines.join("\n"), 1);
        }
    }
    lines.push(format!(
        "fab work: branch {branch} kept{}",
        if landed {
            format!(" ({proof})")
        } else if off {
            "; its commits stay reachable there".to_owned()
        } else {
            format!("; its commits stay reachable there (`fab work claim {lane}` re-opens the room)")
        }
    ));
    let root_text = root.display().to_string();
    tasks.board.record_lane(tasks.root(), LaneChange::Release { root: root_text, lane: lane.clone(), path: path.clone(), retired: retire });
    Ok(lines)
}

/// `--superseded REASON --tip SHA --by SHA`: the receipt of [`release_lane`]'s supersession for a tip whose room is gone or
/// has moved on. It takes no lease and touches no room or branch. Whether the successor carries the debt is the reader's
/// to judge, each time it reads (fleetd-hooks facts/owed_by.rs).
pub(crate) fn file_superseded(tasks: &crate::Tasks, settings: &Settings, opts: &Opts, pos: &[String], cwd: &str, caller: &Caller) -> Result<Vec<String>, Stop> {
    let (Some(reason), Some(tip), Some(by), [branch]) = (opts.get("--superseded"), opts.get("--tip"), opts.get("--by"), pos) else {
        return refused("fab work: a receipt without a room takes all of <branch> --superseded REASON --tip SHA --by SHA; nothing filed", 2);
    };
    if let Some(other) = opts.keys().find(|k| !["--superseded", "--tip", "--by", "--repo", "--seat"].contains(k)) {
        return refused(format!("fab work: --tip and --by file a receipt alone and take no {other}; nothing filed"), 2);
    }
    if reason.trim().is_empty() || reason.contains('\n') || reason.chars().count() > settings.retire.reason_max {
        return refused(format!("fab work: --superseded takes one printable line of at most {} characters; nothing filed", settings.retire.reason_max), 2);
    }
    let branch = if branch.contains('/') { branch.clone() } else { format!("lane/{branch}") };
    if !branch.split('/').all(lane_ok) {
        return refused(format!("fab work: {branch} is not a branch a land row can name; nothing filed"), 2);
    }
    let seat = actor("release", opts, caller)?;
    let root = root_of(opts, cwd)?;
    let git = Git { timeout: settings.git_timeout };
    let commit = |word: &str| -> Result<String, Stop> {
        let ran = git.run(&root, &["rev-parse", "--verify", "-q", "--end-of-options", &format!("{word}^{{commit}}")]);
        if ran.ok() { Ok(ran.out) } else { refused(format!("fab work: {word} is no commit here; nothing filed"), 1) }
    };
    let tip = commit(tip)?;
    let (by, task_successor) = if let Some(row_id) = by.strip_prefix("task/") {
        if !row_id.bytes().all(|b| b.is_ascii_digit()) || row_id.is_empty() {
            return refused(format!("fab work: --by {by} names no task row; nothing filed"), 2);
        }
        match tasks.row_strict(by) {
            Err(why) => return refused(format!("fab work: the task record did not read ({why}); nothing filed"), 1),
            Ok(None) => return refused(format!("fab work: {by} is no row here; nothing filed"), 1),
            Ok(Some(row)) => {
                if !crate::record::closed(&row) {
                    let state = crate::record::state_word(&row).unwrap_or("open");
                    return refused(format!("fab work: {by} is {state}, not done or abandoned; nothing filed"), 1);
                }
                (by.to_owned(), true)
            },
        }
    } else {
        (commit(by)?, false)
    };
    if tip == by {
        return refused("fab work: a tip does not supersede itself; nothing filed", 2);
    }
    // Whoever files it: a successor the trunk holds, or a row that ended, anybody can check, so it counts for every lane.
    let proven = task_successor || trunk_here(settings, &git, &root).is_ok_and(|(trunk, _)| git.run(&root, &["merge-base", "--is-ancestor", &by, &trunk]).ok());
    crate::retire::file_superseded(settings, tasks.root(), &root, seat, &branch, &tip, &by, reason, proven)
        .map_err(|keep| Stop::Unknown(format!("the receipt was not filed: {}", keep.why())))?;
    let owed = if task_successor {
        "the owed line leaves it out".to_owned()
    } else {
        let whose = if proven { "" } else { "; main here does not hold that commit, so this counts only for a lane of yours" };
        format!("the owed line leaves it out while that commit is on main or inside a newer tip of {seat} that is still owed or queued{whose}")
    };
    Ok(vec![format!("fab work: {branch} at {} filed as superseded by {}; {owed}", crate::text::cut(&tip, 12), crate::text::cut(&by, 12))])
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn release_stale(tasks: &crate::Tasks, book: &Book, git: &Git, root: &Path, lane: &str, res: &str, seat: &str, caller_pid: Option<u32>) -> Result<(Vec<String>, bool), Stop> {
    let (path, room) = room_of(git, root, lane, true)?;
    let book_now = book.read()?;
    let (grant, ended) = (book_now.live(res).cloned(), book_now.rows.get(res).and_then(Value::as_object).cloned());
    if let Some(g) = &grant {
        let holder = g.get("holder").and_then(Value::as_str).unwrap_or("");
        if holder == seat {
            return refused(format!("fab work: {res} is your own live grant; release it with its token: fab work release {lane} --lease ID (`fab work list` reprints it)"), 1);
        }
        let Some(measured) = tasks.holder_liveness(holder, g.get("session").and_then(Value::as_str)) else {
            return Err(Stop::Unknown("release holder liveness deferred (no seat-domain reader bound); nothing released".into()));
        };
        let measured = if matches!(measured, "live" | "stale" | "unknown") { measured } else { "unknown" };
        if measured != "stale" {
            return refused(format!("fab work: {res} is held by {holder}, whose liveness reads {measured}, not stale; --stale frees only an ended lease or a holder measured gone. Nothing released; ask {holder}, or wait for its TTL"), 1);
        }
        if room.is_some() {
            let found = crate::retire::occupants_by(caller_pid, Path::new(&path))
                .map_err(|_| Stop::Refused(format!("fab work: occupancy of {path} is UNKNOWN (process census unreadable); room and lease kept"), 1))?;
            if let Some(held) = found {
                return refused(format!("fab work: {path} is OCCUPIED ({held}), so {holder}'s work may be live there; nothing released"), 1);
            }
        }
    }
    let expected = grant.as_ref().or(ended.as_ref()).cloned().map(Value::Object);
    let mut lines = book.change(|g: &mut Grants| -> Result<(Vec<String>, bool), Stop> {
        if g.rows.get(res).cloned() != expected {
            return refused(format!("fab work: {res} changed since it was measured; nothing released"), 1);
        }
        if g.rows.remove(res).is_some() {
            let why = match &grant {
                Some(row) => format!("holder {} measured gone", row.get("holder").and_then(Value::as_str).unwrap_or("")),
                None => "its lease had ended".to_owned(),
            };
            Ok((vec![format!("fab work: {res} released stale ({why}, by {seat})")], true))
        } else if room.is_none() {
            // Said with rc 0, a mistyped lane read as released.
            refused(format!("fab work: {res} has no grant on record and lane {lane} has no room; nothing released"), 1)
        } else {
            Ok((vec![format!("fab work: {res} has no grant on record")], false))
        }
    })?;
    if let Some(reason) = room.as_ref().and_then(|r| r.locked.as_deref()).filter(|r| r.starts_with("lease:")) {
        let tag = &reason[6..];
        let carried = book_now.all_live().any(|(k, row)| k != res && row.get("lease").and_then(Value::as_str).is_some_and(|l| l.chars().take(8).collect::<String>() == tag));
        if !carried {
            let unlocked = git.run(root, &["worktree", "unlock", &path]);
            lines.push(if unlocked.ok() { format!("fab work: room {path} unlocked ({reason})") } else { format!("fab work: room {path} lock {reason} did not unlock ({})", unlocked.err) });
        }
    }
    let root_text = root.display().to_string();
    tasks.board.record_lane(tasks.root(), LaneChange::Release { root: root_text, lane: lane.to_owned(), path: path.clone(), retired: false });
    Ok((lines, room.is_some()))
}

pub(crate) fn park_room(git: &Git, path: &str, lane: &str) -> Result<String, Stop> {
    let here = Path::new(path);
    // A room with no index reads every tracked path as deleted, so this `add -A` would stage the deletion of the whole
    // tree and the commit would record it. The park writes an index; it never commits the one that is missing.
    if no_index_of(here) {
        return refused(format!("fab work: {path} has no index: {} — the park is refused, since `git add -A` here would commit the deletion of every file (lease kept, nothing touched)", no_index_why()), 1);
    }
    let message = format!("parked {lane} {}", crate::clock::iso(crate::clock::now()));
    let said = crate::stash::lane_push(git, here, lane, &message)?;
    if !said.first().is_some_and(|l| l.starts_with("stashed ")) {
        return refused(format!("fab work: park failed: {} (room untouched, lease kept)", said.join("; ")), 1);
    }
    Ok(format!("fab work: {}. Bring them back: fab work claim {lane}, then in its room: fab work stash apply \"{message}\" --lane", said.join("; ")))
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn landedness(
    resident: &mut crate::board::Resident,
    st: &Settings,
    git: &Git,
    root: &Path,
    lane: &str,
    doc: &crate::workgc::LandDoc,
    project: Option<&str>,
    first: bool,
    shadow: Option<&Path>,
) -> crate::vcs::Verdict {
    let asked = std::collections::BTreeSet::from([lane.to_owned()]);
    let verdict = with_repo(resident, st, git, root, |repo| repo.lanes_landed(&asked, doc, project, first, shadow).remove(lane))
        .ok()
        .flatten()
        .unwrap_or(crate::vcs::Verdict { state: crate::vcs::LANE_UNKNOWN, proof: "landedness UNKNOWN".into() });
    let tip = resolve_ref_fast(git, root, &format!("refs/heads/lane/{lane}"));
    let waits = first && tip.as_deref().is_some_and(|tip| crate::vcs::record_waits_only(doc, tip));
    let record_unlanded = first && !waits
        && tip.as_deref().is_some_and(|tip| crate::vcs::record_word(doc, tip, project) == crate::vcs::RecordWord::Unlanded);
    if verdict.state == crate::vcs::LANE_UNLANDED && !record_unlanded {
        let fetched = with_repo(resident, st, git, root, |repo| repo.fetch_trunk_once());
        if matches!(fetched, Ok(Ok(()))) {
            let asked = std::collections::BTreeSet::from([lane.to_owned()]);
            if let Some(second) = with_repo(resident, st, git, root, |repo| repo.lanes_landed(&asked, doc, project, first && !waits, shadow).remove(lane)).ok().flatten() {
                if second.state != crate::vcs::LANE_UNLANDED {
                    return second;
                }
            }
        }
    }
    verdict
}

#[allow(clippy::too_many_arguments)] // the release's request and the readings it already holds
pub(crate) fn gone_grant_proof(
    state: &Path,
    git: &Git,
    root: &Path,
    path: &str,
    room: Option<&Room>,
    lane: &str,
    lease: Option<&str>,
    ended: Option<&serde_json::Map<String, Value>>,
    seat: &str,
    stale: bool,
    book: &Book,
    res: &str,
) -> Result<Option<String>, Stop> {
    let Some(reason) = room.and_then(|r| r.locked.clone()).filter(|r| r.starts_with("lease:")) else {
        return Ok(None);
    };
    let lock_id = reason.strip_prefix("lease:").unwrap_or_default();
    let id8 = crate::text::cut(lock_id, 8);
    if stale && lease.is_none() && !id8.is_empty() {
        let book_now = book.read().map_err(|why| Stop::Refused(format!("fab work: the lease book did not read ({why}); the room and its lock are kept, nothing released"), 1))?;
        let live: Vec<(&str, &Grant)> = book_now.all_live().filter(|(k, _)| *k != res).collect();
        if let Some((other, grant)) = live.iter().find(|(_, g)| g.get("lease").and_then(Value::as_str).is_some_and(|l| crate::text::cut(l, 8) == id8)) {
            let holder = grant.get("holder").and_then(Value::as_str).unwrap_or("None");
            let theirs = crate::custody::worktree_lane(other).unwrap_or_default();
            return refused(format!("fab work: room {path} is locked {reason}, and a live grant of lane {theirs} ({holder}) holds that lease; that room is somebody's, so it stays and nothing is released; ask {holder}, or wait for its TTL"), 1);
        }
        return Ok(Some(lock_id.to_owned()));
    }
    let front = state.join("fleetd-front");
    let same = |who: &str| fleetd_seats::record::same_seat_name(state, &front, who, seat);
    let own = || {
        let word = |key: &str| {
            let ran = git.run(root, &["config", "--get-all", &format!("branch.lane/{lane}.{key}")]);
            (ran.code == 0).then(|| ran.out.lines().last().unwrap_or("").trim().to_owned())
        };
        let id = word("fabLeaseId").filter(|id| !id.is_empty() && reason == format!("lease:{id}"))?;
        word("fabLeaseHolder").filter(|holder| same(holder))?;
        let of = |k: &str| ended.and_then(|g| g.get(k)).and_then(Value::as_str).unwrap_or("");
        (ended.is_none() || (same(of("holder")) && of("lease").starts_with(&id))).then_some(id)
    };
    if let Some(id) = lease.is_none().then(own).flatten() {
        return Ok(Some(id));
    }
    let Some(lease) = lease else {
        // With no grant on record there is no lease id to present — `fab work list` reprints nothing — so sending the
        // caller back with the command it just ran would loop. --stale is the way out: it reads the room's own lock.
        return refused(format!("fab work: room {path} is locked {reason} and the lease ledger carries no grant for it (a reboot or an ended TTL dropped it); there is no lease to present, so free the room with: fab work release {lane} --stale --repo {}", root.display()), 1);
    };
    let record = |key: &str| -> Result<Option<String>, Stop> {
        let name = format!("branch.lane/{lane}.{key}");
        let ran = git.run(root, &["config", "--get-all", &name]);
        match ran.code {
            0 => Ok(ran.out.lines().last().map(|l| l.trim().to_owned())),
            1 => Ok(None),
            _ => Err(Stop::Refused(
                format!("fab work: lane {lane}'s lease record ({name}) could not read ({}); the room and its lock are kept, nothing released", unread_why(&ran)),
                1,
            )),
        }
    };
    let (id, holder) = match (record("fabLeaseId"), record("fabLeaseHolder")) {
        (Ok(id), Ok(holder)) => (id, holder),
        (Err(stop), _) | (_, Err(stop)) => return Err(stop),
    };
    let word = |k: &str| ended.and_then(|g| g.get(k)).and_then(Value::as_str);
    let id8 = crate::text::cut(lease, 8);
    let why = if reason != format!("lease:{id8}") {
        Some(format!("the room is locked {reason}, not by the presented lease"))
    } else if id.as_deref() != Some(id8.as_str()) {
        Some(format!("lane/{lane}'s lease record names lease {}, not the presented one", id.as_deref().unwrap_or("<none>")))
    } else if !holder.as_deref().is_some_and(&same) {
        Some(format!("lane/{lane}'s lease record names holder {}", holder.as_deref().unwrap_or("<none>")))
    } else if ended.is_some() && (word("lease") != Some(lease) || !word("holder").is_some_and(&same)) {
        Some(format!("the ended grant on record is {}'s under another lease", word("holder").unwrap_or("None")))
    } else {
        None
    };
    match why {
        Some(why) => refused(format!("fab work: {why}; no grant in the ledger to prove otherwise, so room {path} and its lock are kept; nothing released"), 1),
        None => Ok(Some(lease.to_owned())),
    }
}

#[allow(clippy::too_many_arguments)] // the room, the proofs the release already holds and the pane reading
pub(crate) fn retire_room(st: &Settings, state: &Path, root: &Path, path: &str, kind: &'static str, lease: Option<&str>, branch: &str, tip: Option<&str>, superseded_by: Option<&str>, landed: bool, caller_pid: Option<u32>, panes: Panes) -> (Option<crate::retire::Kept>, Option<String>) {
    let mut shelved = None;
    let cx = crate::retire::Cx::new(st, state);
    let reason = lease.map(|l| format!("lease:{}", crate::text::cut(l, 8)));
    let room = Path::new(path);
    let custody = || room_custody(crate::retire::occupants_by(caller_pid, room)?, || panes().map(|p| p.at(room)));
    let want = crate::retire::Want { kind, phantom: false, lease_lock: reason.as_deref() };
    let mut observe = || -> Result<crate::retire::Snap, Keep> {
        custody()?;
        let mut got = crate::retire::snapshot(&cx, root, room, &want);
        if matches!(got, Err(Keep::Refused("ignored-keepsake", _))) {
            if let Some(said) = crate::retire::shelve_outputs(&cx, root, room, tip.unwrap_or(""))? {
                shelved = Some(said);
                got = crate::retire::snapshot(&cx, root, room, &want);
            }
        }
        let mut snap = got?;
        if snap.branch.as_deref() != Some(&format!("refs/heads/{branch}")) || tip.is_some_and(|t| t != snap.head) {
            return Err(Keep::Unknown("the room's tip or branch changed after release qualified it".into()));
        }
        if tip.is_some() {
            snap.superseded_by = superseded_by.map(str::to_owned);
        }
        Ok(snap)
    };
    let mut last = |snap: &crate::retire::Snap| -> Result<(), Keep> {
        custody()?;
        if crate::retire::lease_lock(&snap.admin, reason.as_deref(), st.retire.output_bytes)? != snap.lease_lock {
            return Err(Keep::Refused("release-lock", "worktree lock changed after preservation; no lock lifted".into()));
        }
        Ok(())
    };
    let mut remove = |snap: &crate::retire::Snap| crate::retire::remove_room(&cx, root, snap, reason.as_deref(), landed);
    let done = crate::retire::retire(&cx, root, room, &mut observe, &mut last, &mut remove);
    // What stayed says whether it stayed because a process is still working here: that keeps the FOLDER alone, and every
    // other reason keeps the claim too, a release finishing whole.
    (done.kept(), shelved)
}
