use super::{key, BTreeMap, BTreeSet, Value};
use fleetd_infra::json::truthy;

type Rows = BTreeMap<String, Value>;
pub type Select<'a> = dyn Fn(&Rows, BTreeSet<String>) -> Result<Evidence, String> + 'a;
/// (project, commit) -> whether a repository of that project holds it, or why none could be read.
pub type Holds = dyn Fn(&str, &str) -> Result<bool, String> + Send + Sync;
pub type ReadRows = dyn Fn(&Select<'_>) -> Result<Result<Evidence, String>, String> + Send + Sync;

/// All data escaping the borrow is owned. No further ledger, room, identity or seat reads in this module.
pub struct Evidence {
    pub(super) row: Option<Review>,
    pub(super) held: BTreeSet<String>,
}

pub(super) struct Review {
    pub id: String,
    pub author: String,
    pub contributors: Option<BTreeSet<String>>,
}

fn open(row: &Value) -> bool {
    row["kind"] == "review" && row["status"] == "open" && !truthy(&row["superseded_by"])
}

pub(super) fn select(rows: &Rows, held: BTreeSet<String>, asked: &str, tip: Option<&str>) -> Result<Evidence, String> {
    // An absent, ambiguous, closed or cross-repository row discloses the same information.
    let outside = || format!("{asked} names no open review row of your project that this reader can follow: ask with the commit itself, `--for SHA` (the full 40-hex)");
    let hit = if let Some(tip) = tip {
        let mut hits = rows.values().filter(|r| open(r) && r["tip"] == tip);
        let hit = hits.next();
        if hits.next().is_some() { return Err(format!("more than one open review row names {tip}: ask with one row's id")); }
        hit
    } else {
        let mut hits = rows.iter().filter(|(id, _)| id.starts_with(asked));
        let (_, row) = hits.next().ok_or_else(outside)?;
        if hits.next().is_some() || !open(row) { return Err(outside()); }
        Some(row)
    };
    let row = if let Some(row) = hit {
        let author = row["sender"].as_str().and_then(key).ok_or_else(outside)?;
        let mut people = BTreeSet::new();
        let mut complete = true;
        let mut seen = BTreeSet::new();
        let mut link = row;
        loop {
            let id = link["id"].as_str().filter(|id| !id.is_empty()).ok_or_else(outside)?;
            if !seen.insert(id) || link["repo_id"] != row["repo_id"] { return Err(outside()); }
            for field in ["sender", "recipient"] {
                if field == "recipient" && link["kind"] != "build" { continue; }
                match link[field].as_str().and_then(key) {
                    Some(person) => { people.insert(person); }
                    None => complete = false,
                }
            }
            // A legacy patch need not have been authored by the reviewer. Its contributors are unknown.
            complete &= !truthy(&link["patch_tip"]);
            if !truthy(&link["supersedes"]) { break; }
            let parent = link["supersedes"].as_str().ok_or_else(outside)?;
            link = rows.get(parent).ok_or_else(outside)?;
        }
        Some(Review { id: row["id"].as_str().ok_or_else(outside)?.into(), author, contributors: complete.then_some(people) })
    } else { None };
    Ok(Evidence { row, held })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn chain() -> Rows {
        Rows::from([
            ("a1".into(), json!({"id":"a1", "kind":"build", "status":"open", "repo_id":"node-a", "sender":"seat-x", "recipient":"seat-y"})),
            ("b1".into(), json!({"id":"b1", "kind":"review", "status":"open", "repo_id":"node-a", "sender":"seat-y", "recipient":"seat-z",
                "chain_root":"a1", "supersedes":"a1", "tip":"a".repeat(40)})),
        ])
    }

    #[test]
    fn contributors_follow_build_work_and_preserve_the_owed_projection() {
        let mut rows = chain();
        let got = select(&rows, BTreeSet::from(["seat-z".into()]), "b", None).unwrap();
        assert_eq!(got.held, BTreeSet::from(["seat-z".into()]));
        assert_eq!(got.row.unwrap().contributors, Some(BTreeSet::from(["seat-x".into(), "seat-y".into()])));
        rows.get_mut("a1").unwrap()["patch_tip"] = json!("b".repeat(40));
        assert!(select(&rows, BTreeSet::new(), "b", None).unwrap().row.unwrap().contributors.is_none());
    }

    #[test]
    fn no_fallback_for_duplicate_tips_or_broken_cross_repo_and_cyclic_chains() {
        let mut rows = chain();
        let tip = "a".repeat(40);
        let mut other = rows["b1"].clone();
        other["id"] = json!("c1");
        rows.insert("c1".into(), other);
        assert!(select(&rows, BTreeSet::new(), &tip, Some(&tip)).is_err());
        rows.get_mut("a1").unwrap()["repo_id"] = json!("node-b");
        assert!(select(&rows, BTreeSet::new(), "b", None).is_err());
        rows.get_mut("a1").unwrap()["repo_id"] = json!("node-a");
        rows.get_mut("a1").unwrap()["supersedes"] = json!("b1");
        assert!(select(&rows, BTreeSet::new(), "b", None).is_err());
        rows.remove("a1");
        assert!(select(&rows, BTreeSet::new(), "b", None).is_err());
    }
}
