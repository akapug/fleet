//! Whose words only a local model may read (`inject.local_readers_only`), and which reader route is shown to be local. One
//! answer for the readers that send a seat's words to a model (fleetd-hooks `localread`) and for the settings writer that
//! says which seats a new route will skip.

use serde_json::{Map, Value};

/// The seats and families kept from every hosted reader.
pub const KEY: &str = "inject.local_readers_only";
/// The reader routes, tried in order.
pub const ROUTES_KEY: &str = "inject.aftlog_model";
/// The nodes of the fleet's own that serve a family's model, `node:family` words.
pub const SERVED_KEY: &str = "seats.node_endpoint_families";

/// Whether `words` name `name`, whatever its case.
pub fn names(words: &[String], name: &str) -> bool {
    words.iter().any(|w| w.trim().eq_ignore_ascii_case(name.trim()))
}

/// The seat a `seat:<seat>:<model>` route asks; None for every other route.
pub fn route_seat(route: &str) -> Option<&str> {
    route.strip_prefix("seat:")?.split(':').next().filter(|s| !s.is_empty())
}

fn engine_host(url: &str) -> Option<&str> {
    let rest = url.strip_prefix("http://")?;
    let authority = rest.split('/').next().unwrap_or("");
    if authority.is_empty() {
        return None;
    }
    if let Some(after) = authority.strip_prefix('[') {
        let end = after.find(']')?;
        return Some(&authority[..=end + 1]);
    }
    Some(authority.split(':').next().unwrap_or(""))
}

fn model_matches_family(model: &str, family: &str) -> bool {
    let model = model.trim().rsplit('/').next().unwrap_or("").to_ascii_lowercase();
    let family = family.trim().to_ascii_lowercase();
    if model.is_empty() || family.is_empty() {
        return false;
    }
    model
        .strip_prefix(&family)
        .is_some_and(|rest| rest.is_empty() || !rest.as_bytes()[0].is_ascii_alphanumeric())
}

/// Whether `route` is shown to end at a model on the fleet's own nodes: either it asks a seat's proxy whose `record`
/// names a family one of our nodes serves (`served`, the words of [`SERVED_KEY`]) and asks for the model that proxy
/// serves, OR it is a direct `<model>@http://<host:port>[/v1]` engine whose model matches a family in `served` and whose
/// host is loopback (e.g. an SSH tunnel to a node) or that serving node itself. Everything else, a codex or router route
/// or a record that does not read among it, is not shown.
pub fn shown_local(route: &str, served: &[String], record: Option<&Map<String, Value>>) -> bool {
    if let (Some(_), Some(record)) = (route_seat(route), record) {
        let field = |k: &str| record.get(k).and_then(Value::as_str).unwrap_or("").trim();
        let model = route.splitn(3, ':').nth(2).unwrap_or("").trim();
        let ours = served.iter().filter_map(|w| w.split_once(':')).any(|(node, family)| !node.is_empty() && !family.is_empty() && family == field("family"));
        return field("harness") == "claude-proxy" && ours && !model.is_empty() && [field("upstream_model"), field("model")].iter().find(|m| !m.is_empty()) == Some(&model);
    }
    let Some((model, url)) = crate::scoped_words::engine(route) else { return false };
    let Some(host) = engine_host(url) else { return false };
    let loopback = host.eq_ignore_ascii_case("localhost") || host == "127.0.0.1" || host == "[::1]";
    served.iter().filter_map(|w| w.split_once(':')).any(|(node, family)| {
        !node.is_empty()
            && !family.is_empty()
            && model_matches_family(model, family)
            && (loopback || host.eq_ignore_ascii_case(node))
    })
}

/// What a write of the routes or of the list says when a listed seat will skip a route; None when it skips none.
pub fn skip_line(kept: &[String], routes: &[String], shown: impl Fn(&str) -> bool) -> Option<String> {
    let skipped: Vec<&str> = routes.iter().map(String::as_str).filter(|r| !shown(r)).collect();
    if kept.is_empty() || skipped.is_empty() { return None; }
    let rest = if skipped.len() == routes.len() { "; no route is left for them, so no model reads them" } else { "" };
    Some(format!("  {} not shown to be a local model: {} ({KEY}) will skip {}{rest}", skipped.join(", "), kept.join(", "),
        if skipped.len() == 1 { "it" } else { "them" }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn direct_local_engine_routes_require_served_family_and_local_host() {
        let served = vec!["box-a:qwen4".to_owned()];
        assert!(shown_local("qwen4-35b-a3b@http://127.0.0.1:18193", &served, None));
        assert!(shown_local("qwen4-35b-a3b@http://127.0.0.1:18193/v1", &served, None));
        assert!(shown_local("qwen4-35b-a3b@http://box-a:8193", &served, None));
        assert!(!shown_local("qwen4-35b-a3b@http://other-host:8193", &served, None));
        assert!(!shown_local("claude-opus-5-6@http://127.0.0.1:18193", &served, None));
        assert!(!shown_local("qwen40-other@http://127.0.0.1:18193", &served, None));
        assert!(!shown_local("qwen4-35b-a3b@http://127.0.0.1:18193", &[], None));
        assert!(!shown_local("router:hosted", &served, None));
    }
}
