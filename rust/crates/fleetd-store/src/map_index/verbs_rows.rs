//! The map index's `verbs` source: every verb `<release>/routes.json` names, each with what the shipped piece that
//! serves it says of itself (`fleetd-release/src/shipped_pieces.json`, which `fleet tools` lists too), or
//! `routed <route>` for a verb no piece lists.

use std::collections::HashMap;
use std::path::Path;

use serde_json::Value;

fn shipped_pieces_json() -> &'static str {
    fleetd_infra::tree_text!(include_str!("../../../fleetd-release/src/shipped_pieces.json"))
}

pub fn verb_rows(release: &Path) -> Result<Vec<(String, String)>, String> {
    let at = release.join("routes.json");
    let unread = |e: &dyn std::fmt::Display| format!("unreadable {}: {e}", at.display());
    let doc: Value = serde_json::from_slice(&fleetd_infra::fs::read_regular(&at).map_err(|e| unread(&e))?).map_err(|e| unread(&e))?;
    let none = serde_json::Map::new();
    let routes = match doc.get("routes") {
        _ if !doc.is_object() => return Err(unread(&"not an object")),
        None | Some(Value::Null) => &none,
        Some(Value::Object(routes)) => routes,
        Some(_) => return Err("routes.json has non-object routes".into()),
    };
    let pieces: Value = serde_json::from_str(shipped_pieces_json()).map_err(|e| format!("shipped_pieces.json: {e}"))?;
    let mut gist: HashMap<&str, String> = HashMap::new();
    for (name, piece) in pieces["pieces"].as_object().into_iter().flatten() {
        let says = piece["doc"].as_str().unwrap_or_default();
        for verb in piece["routes"].as_array().into_iter().flatten().filter_map(Value::as_str) {
            gist.entry(verb).or_insert_with(|| format!("{name}: {says}"));
        }
    }
    let mut out: Vec<(String, String)> = routes
        .iter()
        .map(|(verb, route)| {
            let says = gist.remove(verb.as_str()).unwrap_or_else(|| format!("routed {}", route.as_str().unwrap_or("")));
            (verb.clone(), says)
        })
        .collect();
    out.sort();
    Ok(out)
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_verb_says_what_its_shipped_piece_does_and_one_no_piece_lists_says_its_route() {
        let release = std::env::temp_dir().join(format!("verb-rows-{}", std::process::id()));
        std::fs::create_dir_all(&release).unwrap();
        std::fs::write(release.join("routes.json"), r#"{"routes": {"fleet pieces": "new", "fleet no-such-verb": "new"}}"#).unwrap();
        let rows = super::verb_rows(&release).unwrap();
        std::fs::remove_dir_all(&release).unwrap();
        assert_eq!(rows[0], ("fleet no-such-verb".into(), "routed new".into()));
        assert!(rows[1].1.starts_with("fleetd: the one resident"), "{rows:?}");
    }
}
