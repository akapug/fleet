use super::planlead::*;

/// Which of `paths` a trunk listing (`git ls-tree -r --name-only -z`, NUL or newline separated) holds: a file at that
/// path, or at that path under a directory (a row may cite a path from inside its crate, `fleetd-front/src/x.rs`).
pub fn present_in(listing: &str, paths: &[String]) -> BTreeSet<String> {
    let tails: Vec<(String, &String)> = paths.iter().map(|p| (format!("/{p}"), p)).collect();
    let mut found = BTreeSet::new();
    for name in listing.split(['\0', '\n']).filter(|n| !n.is_empty()) {
        for (tail, path) in &tails {
            if name == path.as_str() || name.ends_with(tail.as_str()) {
                found.insert((*path).clone());
            }
        }
    }
    found
}

/// One trunk read for every cited path: `trunk_ref`'s commit, then its whole tree's file list, through `git` (argv
/// after `git`, -> stdout, or why it failed). A trunk that names no commit or lists no file is an error (UNKNOWN), never
/// a tree where every cited path is absent.
pub fn read_trunk(git: &dyn Fn(&[&str]) -> Result<String, String>, trunk_ref: &str, paths: &[String]) -> Result<Cited, String> {
    let spec = format!("{trunk_ref}^{{commit}}");
    let sha = git(&["rev-parse", "--verify", "--quiet", &spec])?;
    let sha = sha.trim();
    if sha.len() < 12 || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!("{trunk_ref} names no commit"));
    }
    let listing = git(&["ls-tree", "-r", "--name-only", "-z", sha])?;
    if listing.trim_matches(['\0', '\n']).is_empty() {
        return Err(format!("{trunk_ref} at {} lists no file", &sha[..12]));
    }
    let name = trunk_ref.strip_prefix("refs/remotes/").or_else(|| trunk_ref.strip_prefix("refs/heads/")).unwrap_or(trunk_ref);
    Ok(Cited { at: format!("{name} {}", &sha[..12]), present: present_in(&listing, paths) })
}

/// The helpers line one group of seats proves: free places and running helpers across the group's live seats, as
/// their memos prove them — None when no live seat of the group has a proven free place (the row then says the
/// places are unread, the same words an unread memo read gets).
pub(super) fn helpers_line(group: &[&SeatRoom]) -> Option<String> {
    let live: Vec<&&SeatRoom> = group.iter().filter(|seat| seat.live == Some(true)).collect();
    let free_places: i64 = live.iter().filter_map(|seat| seat.room.filter(|r| *r > 0)).sum();
    let live_free = live.iter().filter(|seat| seat.room.is_some_and(|r| r > 0)).count();
    if live_free == 0 {
        return None;
    }
    let running: i64 = live.iter().filter_map(|seat| seat.running).sum();
    let running_unread = live.iter().filter(|seat| seat.running.is_none()).count();
    Some(format!("{free_places} helper places free on {live_free} {} ({running} running{})",
        if live_free == 1 { "seat" } else { "seats" },
        if running_unread > 0 { format!(", running unread on {running_unread}") } else { String::new() }))
}

pub fn tail(rooms: &Result<Vec<Map<String, Value>>, String>, digest: &Value) -> String {
    let pools = match rooms {
        Err(why) => format!("UNKNOWN ({why})"),
        Ok(rooms) if rooms.is_empty() => "no pool".to_owned(),
        Ok(rooms) => rooms.iter().map(|r| {
            let word = |k: &str| r.get(k).and_then(Value::as_str).filter(|w| !w.is_empty());
            let label = word("name").or_else(|| word("pool_id")).or_else(|| word("family")).unwrap_or("?");
            let left = r.get("left_pct").and_then(Value::as_f64).filter(|_| r.get("quota_known") == Some(&Value::Bool(true)));
            let room = match (left, crate::rooms::floor_of(r)) {
                (Some(l), _) => format!("{}%", g(l)),
                (None, Some((pct, unread))) => format!("at least {pct}% (unread: {unread})"),
                (None, None) => match word("unread_said").map(|u| format!("unread: {u}")).or_else(|| word("why").map(str::to_owned)) {
                    Some(why) => format!("UNKNOWN ({why})"),
                    None => "UNKNOWN".to_owned(),
                },
            };
            let burn = r.get("burn_pct_h").and_then(Value::as_f64);
            format!("{label} room {room}, pace {}", burn.map_or("UNKNOWN".to_owned(), |b| format!("{b:.2}%/h")))
        }).collect::<Vec<_>>().join("; "),
    };
    let tail = if digest["state"] == "OK" {
        let agents: BTreeSet<&str> = digest["items"].as_array().into_iter().flatten()
            .filter(|r| r["state"] == "proposed").filter_map(|r| r["payload"]["seat"].as_str()).collect();
        format!(" Agents with a custody proposal awaiting apply: {}.", agents.len())
    } else {
        String::new()
    };
    format!(" Pool headroom: {pools}.{tail}")
}
