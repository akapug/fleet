//! Gen3 reviewrows._finding_home and follow.file_findings: a FIX belongs to an existing story or stays on the dispatch.

use crate::record::{closed, s, Expect};
use crate::settings::Settings;
use crate::{verbs, Tasks};
use fleetd_infra::crypto::sha256_hex;
use fleetd_store::settings::{catalog::Catalog, products::Product};
use serde_json::{json, Value};
use std::path::Path;

// The dispatch caller already checked this exact owner. Never enter the identity store from the task lock.
struct CheckedOwner<'a>(&'a str);
impl fleetd_infra::duty::Roster for CheckedOwner<'_> {
    fn known(&self, name: &str) -> Option<bool> { Some(name == self.0) }
}

/// Gen3 tasktrunk.literal_task: task/N or task-N, or the sole 5-6 digit number leading the last segment.
fn cited(lane: &str) -> Option<String> {
    let word = |c: char| c.is_alphanumeric() || c == '_';
    let lower = lane.to_ascii_lowercase();
    let mut ids = std::collections::BTreeSet::new();
    for (i, _) in lower.match_indices("task") {
        if lower[..i].ends_with(word) { continue; }
        let Some(rest) = lower[i + 4..].strip_prefix(['/', '-']) else { continue };
        let n = rest.bytes().take_while(u8::is_ascii_digit).count();
        if (1..=6).contains(&n) && !rest[n..].starts_with(word) { ids.insert(rest[..n].parse::<u32>().ok()?); }
    }
    let name = lane.rsplit('/').next()?;
    let lead = name.split('-').next()?;
    if (5..=6).contains(&lead.len()) && lead.bytes().all(|b| b.is_ascii_digit())
        && name.split(|c: char| !c.is_ascii_digit()).filter(|s| (5..=6).contains(&s.len())).all(|s| s == lead)
    { ids.insert(lead.parse().ok()?); }
    (ids.len() == 1).then(|| format!("task/{}", ids.first().unwrap()))
}

/// Gen3 reviewrows._lane_task, without a git spawn. An unreadable config cannot prove a lane binding.
fn inferred(row: &Value, st: &Settings, fab: &Path) -> Option<String> {
    let repo = ["repo_root", "repo_id"].into_iter().find_map(|k| row[k].as_str().filter(|r| !r.is_empty()))?;
    let repo = Path::new(repo);
    if !repo.is_absolute() { return None; }
    let repo = if repo.ends_with(".git") { repo.parent()? } else { repo };
    if let Some(lane) = row["lane"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
        let how = crate::git::How { raw: true, read: true, ..Default::default() };
        let config = crate::gitfiles::answer(repo, &["config", "--local", "-z", "--list"], how, st.board.git_file_bytes)?;
        let key = format!("branch.{lane}.fabtask\n");
        let stored = config.out.split('\0').rev().find_map(|kv| kv.strip_prefix(&key)).map(str::trim).filter(|s| !s.is_empty());
        let literal = cited(lane);
        match (stored, literal) {
            (Some(a), Some(b)) if a != b => return None,
            (Some(a), _) => return Some(a.to_owned()),
            (None, Some(b)) => return Some(b),
            _ => {}
        }
    }
    // A land can name a task even when the lane didn't. Only read the checkout's own bounded run tail.
    let tip = row["tip"].as_str().filter(|s| !s.is_empty())?;
    let (_, common) = crate::vcs::common_of(repo)?;
    let root = common.parent()?;
    let base = root.file_name()?.to_str()?;
    let identity = fleetd_infra::routeread::project_identity(root);
    let keyed = fab.join(format!("{base}-{}", &sha256_hex(identity.as_bytes())[..8]));
    let dir = if keyed.is_dir() { keyed } else {
        let legacy = fab.join(base);
        match fleetd_infra::fs::read_no_follow(&legacy.join(".repo-id"), 4096, false) {
            Ok((v, false)) if String::from_utf8_lossy(&v).trim() == identity => legacy,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => legacy,
            _ => return None,
        }
    };
    // Stat-keyed tail (filecache): an unchanged land record's repeat finding reads move 0 bytes.
    let (bytes, start) = fleetd_infra::filecache::read_tail(&dir.join(".state/landfast/land_runs.jsonl"), 1 << 20).ok()?;
    let cut = start > 0;
    let tail = if cut { &bytes[bytes.iter().position(|&b| b == b'\n')? + 1..] } else { &bytes[..] };
    tail.rsplit(|&b| b == b'\n').filter(|l| !l.is_empty()).take(400).find_map(|line| {
        let run: Value = fleetd_infra::json::decode(line).ok()?;
        if run["kind"] != "land" || !["head", "tip"].iter().any(|&k| run[k].as_str().is_some_and(|s| s.eq_ignore_ascii_case(tip))) {
            return None;
        }
        run["landed"]["task"].as_str().map(str::to_owned)
    })
}

type WriteChildren<'a> = dyn FnMut() -> Result<(), String> + 'a;

/// Caller holds the dispatch lock. Pass the complete verdict to the publisher so it can check
/// the final line size and admit both writes together, after acquiring the task writer.
pub(super) fn file(
    t: &Tasks, row: &Value, event: &mut Value, by: &str,
    publish: &mut impl FnMut(&Value, &mut WriteChildren<'_>) -> Result<(), String>,
) -> Result<(), String> {
    if !row["task"].is_null() && !row["task"].is_string() { return Err("finding parent must be a canonical task id".into()); }
    let named = row["task"].as_str().filter(|s| !s.is_empty());
    if named.is_none() && row["repo_root"].as_str().or(row["repo_id"].as_str()).is_none() { return Ok(()); }
    let st = Settings::load(t.root())?;
    let fab = crate::union::Paths::of(&st)?.fab_home;
    let Some(parent) = named.map(str::to_owned).or_else(|| inferred(row, &st, &fab)) else { return Ok(()) };
    let dispatch = row["id"].as_str().filter(|s| !s.is_empty()).ok_or("a finding needs a dispatch id")?;
    let holder = row["sender"].as_str().filter(|s| !s.is_empty()).unwrap_or(by);
    let texts = event["findings"].as_array().ok_or("findings must be a list")?;
    let deadline = Product::fab(&fab, Some(t.root()), Catalog::shipped_fab()).lookup("dispatches.build_deadline_s", None)
        .and_then(|(v, _)| fleetd_store::settings::val::as_i64(&v)).filter(|n| *n > 0).unwrap_or(14400);
    let union = t.folds.union_rows(t.root(), &st, false);
    let ids = t.folds.with_record(t.root(), st, |record| record.locked(|r| {
        let invalid = |why: String| if named.is_some() {
            Err(format!("{why}; record the FIX without --finding and file each one with `fab task add`"))
        } else { Ok(Vec::new()) };
        if !verbs::full_task_id(&parent) || verbs::goal_id(&parent) {
            return invalid(format!("finding parent {} must be a canonical task id", crate::text::repr(&parent)));
        }
        let Some(story) = r.get(&parent).filter(|p| s(p, "kind") == "task") else {
            return invalid(format!("no follow-through task {parent}"));
        };
        if closed(story) { return invalid(format!("{parent} is {} — cannot file findings into a closed task", s(story, "state"))); }
        let union = union.map_err(|why| format!("the canonical task fold is UNKNOWN: {why}; a new task id cannot be minted on a guess"))?;
        let mut top = union.rows.keys().chain(union.aliases.keys()).chain(r.ids()).filter_map(|id| verbs::task_number(id)).max().unwrap_or(0);
        let now = crate::clock::now();
        let mut ids = Vec::new();
        let mut pending = Vec::new();
        // A dispatch append can fail after all or part of this batch. Recover by dispatch, original text and
        // occurrence, even if the earlier child has since been retitled. No timestamp or new event sequence in the key.
        let prior: std::collections::HashMap<_, _> = r.records().filter_map(|rec| {
            Some((rec.get("review_finding_key")?.as_str()?, s(rec, "id")))
        }).collect();
        let mut occurrences = std::collections::HashMap::new();
        for raw in texts {
            let text = raw.as_str().ok_or("a finding needs nonblank text")?;
            let title = crate::text::field(text);
            if title.is_empty() { return Err("a finding needs nonblank text".into()); }
            let index = occurrences.entry(text).or_insert(0usize);
            *index += 1;
            let key = sha256_hex(json!([dispatch, parent, text, *index]).to_string().as_bytes());
            if let Some(id) = prior.get(key.as_str()) { ids.push((*id).to_owned()); continue; }
            top = top.checked_add(1).filter(|n| *n <= 999_999_999).ok_or("no free canonical task id")?;
            let id = format!("task/{top}");
            let fields = json!({"title":title, "owner":holder, "next":format!("fix finding from review: {title}"),
                "due":format!("{deadline}s"), "refs":[dispatch], "priority":story.get("priority")});
            let mut child = verbs::admit(r, "task", fields.as_object().unwrap(), by, now, &CheckedOwner(holder))?;
            child.insert("id".into(), json!(id));
            child.insert("continues".into(), json!(parent));
            child.insert("review_finding_key".into(), json!(key));
            if let Some(scope) = story.get("scope").filter(|v| !v.is_null()) { child.insert("scope".into(), scope.clone()); }
            verbs::stamp(&mut child, "add", by, json!(format!("review finding on {parent}")), now);
            pending.push(child);
            ids.push(id);
        }
        if !pending.is_empty() {
            let mut written = false;
            let mut ready = event.clone();
            ready["finding_tasks"] = json!(ids);
            publish(&ready, &mut || {
                for child in pending.drain(..) { r.publish(child, Expect::Absent)?; }
                written = true;
                Ok(())
            })?;
            if !written { return Err("finding tasks were not published".into()); }
        }
        Ok(ids)
    }))?;
    if !ids.is_empty() { event["finding_tasks"] = json!(ids); }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::Expect;
    use std::fs;

    fn fixture(test: impl FnOnce(&Tasks, Value, Value)) {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!("findings-{}-{nanos}", std::process::id()));
        let fab = root.join("fab");
        fs::create_dir_all(fab.join("_global")).unwrap();
        fs::write(root.join("settings.json"), json!({"tasks.fab_home":fab}).to_string()).unwrap();
        fs::write(fab.join("_global/tasks.jsonl"), "{\"id\":\"task/8\",\"status\":\"open\"}\n").unwrap();
        let t = Tasks::open(&root);
        t.with_record(|r| r.locked(|r| {
            for (id, state) in [("task/1", "open"), ("task/2", "done"), ("task/3", "abandoned")] {
                let parent = json!({"id":id, "kind":"task", "state":state, "rev":1, "priority":"P1", "scope":"node-a"});
                r.publish(parent.as_object().unwrap().clone(), Expect::Absent)?;
            }
            Ok(())
        })).unwrap();
        test(&t, json!({"id":"dispatch-x", "task":"task/1", "sender":"seat-x"}),
            json!({"polarity":"fix", "findings":["check counters", "add test"]}));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn children_inherit_the_story_and_retry_reuses_their_ids() {
        fixture(|t, row, mut ev| {
            let mut retry = ev.clone();
            file(t, &row, &mut ev, "seat-y", &mut |_, write| write()).unwrap();
            assert_eq!(ev["finding_tasks"], json!(["task/9", "task/10"]));
            retry["ts"] = json!("later");
            file(&Tasks::open(t.root()), &row, &mut retry, "seat-y", &mut |_, write| write()).unwrap();
            assert_eq!(retry["finding_tasks"], ev["finding_tasks"]);
            t.with_record(|r| {
                r.refresh()?;
                assert_eq!(crate::verbs::open_children(r, "task/1").len(), 2);
                let first = r.get("task/9").unwrap();
                assert_eq!(first["title"], "check counters");
                assert_eq!(first["next"], "fix finding from review: check counters");
                assert_eq!(first["continues"], "task/1");
                assert_eq!(first["priority"], "P1");
                assert_eq!(first["scope"], "node-a");
                assert_eq!(first["refs"], json!(["dispatch-x"]));
                assert_eq!(first["owner"], "seat-x");
                assert_eq!(first["by"], "seat-y");
                assert_eq!(first["due"].as_f64().unwrap() - first["created"].as_f64().unwrap(), 14400.0);
                Ok(())
            }).unwrap();
        });
    }

    #[test]
    fn refused_publish_or_bad_parent_leaves_both_records_alone() {
        fixture(|t, mut row, mut ev| {
            let before = t.rows().unwrap();
            let original = ev.clone();
            assert_eq!(file(t, &row, &mut ev, "seat-x", &mut |_, _| Err("denied".into())).unwrap_err(), "denied");
            for id in ["task/2", "task/3", "task/4", "goal/1", "1"] {
                row["task"] = json!(id);
                assert!(file(t, &row, &mut ev, "seat-x", &mut |_, _| panic!("no publication")).is_err());
            }
            row["task"] = Value::Null;
            file(t, &row, &mut ev, "seat-x", &mut |_, _| panic!("no standalone task")).unwrap();
            assert_eq!(ev, original);
            assert_eq!(t.rows().unwrap(), before);
        });
    }

    #[test]
    fn a_partial_batch_reuses_its_prefix_and_preserves_repeated_findings() {
        fixture(|t, row, mut ev| {
            fs::write(t.root().join("fab/_global/settings.json"), r#"{"dispatches.build_deadline_s":7200}"#).unwrap();
            let mut first = json!({"findings":["check counters"]});
            file(t, &row, &mut first, "seat-x", &mut |ready, write| {
                assert_eq!(ready["finding_tasks"], json!(["task/9"]));
                assert!(t.folds.record.try_lock().is_err(), "task record acquired before publish");
                write()
            }).unwrap();
            ev["findings"][1] = json!("check counters");
            file(t, &row, &mut ev, "seat-x", &mut |_, write| write()).unwrap();
            assert_eq!(ev["finding_tasks"], json!(["task/9", "task/10"]));
            file(t, &row, &mut ev, "seat-x", &mut |_, _| panic!("retry must not re-publish")).unwrap();
            t.with_record(|r| {
                let child = r.get("task/10").unwrap();
                assert_eq!(child["due"].as_f64().unwrap() - child["created"].as_f64().unwrap(), 7200.0);
                Ok(())
            }).unwrap();
        });
    }

    #[test]
    fn a_land_record_must_bind_the_exact_tip() {
        fixture(|t, mut row, mut ev| {
            let repo = t.root().join("node-a");
            fs::create_dir_all(repo.join(".git")).unwrap();
            fs::write(repo.join(".git/config"), "").unwrap();
            let dir = t.root().join("fab/node-a/.state/landfast");
            fs::create_dir_all(&dir).unwrap();
            let run = json!({"kind":"land", "head":"a".repeat(40), "landed":{"task":"task/1"}});
            fs::write(dir.join("land_runs.jsonl"), format!("{run}\n")).unwrap();
            row["task"] = Value::Null;
            row["repo_root"] = json!(repo);
            row["lane"] = json!("lane/node-a");
            row["tip"] = json!("a".repeat(12));
            file(t, &row, &mut ev, "seat-x", &mut |_, _| panic!("a prefix is not a match")).unwrap();
            assert!(ev.get("finding_tasks").is_none());
            row["tip"] = run["head"].clone();
            file(t, &row, &mut ev, "seat-x", &mut |_, write| write()).unwrap();
            assert_eq!(ev["finding_tasks"], json!(["task/9", "task/10"]));
        });
    }

    #[test]
    fn inferred_home_must_be_unambiguous_and_open() {
        fixture(|t, mut row, mut ev| {
            let admin = t.root().join("node-a/.git");
            fs::create_dir_all(&admin).unwrap();
            fs::write(admin.join("config"), "[branch \"lane/node-a\"]\n fabTask = task/1\n[branch \"lane/task/2\"]\n fabTask = task/1\n").unwrap();
            row["task"] = Value::Null;
            row["repo_id"] = json!(admin);
            for lane in ["lane/task/2", "lane/task/3", "lane/plain"] {
                row["lane"] = json!(lane);
                file(t, &row, &mut ev, "seat-x", &mut |_, _| panic!("no publication")).unwrap();
                assert!(ev.get("finding_tasks").is_none());
            }
            row["lane"] = json!("lane/node-a");
            file(t, &row, &mut ev, "seat-x", &mut |_, write| write()).unwrap();
            assert_eq!(ev["finding_tasks"], json!(["task/9", "task/10"]));
        });
    }
}
