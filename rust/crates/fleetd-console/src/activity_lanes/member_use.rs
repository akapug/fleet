//! Read the Activity chart's existing roll-up and open half-hour, never a second log.
use super::{fixes, read_lanes, HELD, LEDGER};
use crate::render::esc;
use fleetd_bones::lanecap_sample::members::{project, ProjectUse, Scope};
use fleetd_infra::time::Zone;
use std::fmt::Write;
use std::path::Path;

/// Refresh Activity once for the page, even when a person belongs to several projects.
fn reader<'a>(global: &Path, zone: &'a Zone) -> impl Fn(&str, Scope<'_>) -> Option<ProjectUse> + use<'a> {
    let now = fleetd_infra::time::now_epoch();
    let state = global.join(".state");
    let ready = std::cell::LazyCell::new(move || read_lanes(&state, now, &fixes(&state).0).is_ok());
    let path = global.join(".state").join(LEDGER);
    move |name, scope| {
        if !*ready { return None; }
        let lock = HELD.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        Some(project(&lock.get(&path)?.halves, name, now as i64, zone, scope))
    }
}

pub(crate) fn personal<'a>(global: &Path, zone: &'a Zone) -> impl Fn(&str, &str, &str) -> String + 'a {
    let read = reader(global, zone);
    move |home, project, id| {
        let Some(rows) = read(project, Scope::LinkedMember { home, project, id }) else {
            return "<p>Your work: the board record did not read.</p>".into();
        };
        if rows.is_empty() { return "<p>No work was attributed to you in the last seven days.</p>".into(); }
        format!("<details><summary>Your work</summary><div style=\"overflow-x:auto\">{}</div></details>", table(&rows))
    }
}

pub(crate) fn draw(global: &Path, name: &str, zone: &Zone) -> String {
    let Some(use_by) = reader(global, zone)(name, Scope::LocalOwner) else {
        return "<p>Work by member: the board record did not read.</p>".into();
    };
    let account = match fleetd_seats::ownaccount::of(global, name) {
        Ok(Some(own)) if own.key.is_some() => "Claude: this project has its own API account.",
        Ok(Some(_)) => "Claude: this project has its own sign-in. Whether the plan is personal is unknown.",
        Ok(None) => "Claude: this project uses the Fleet account. Whether the plan is personal is unknown.",
        Err(_) => "Claude: the kind of account is unknown.",
    };
    format!("<details><summary>Work by member</summary>{}<p>{account} If others can ask an agent, check that its plan allows that use.</p><p>The linked project’s model calls are counted separately by its home, not in these hours.</p></details>", table(&use_by))
}

fn table(use_by: &ProjectUse) -> String {
    if use_by.is_empty() { return "<p>No work was recorded for this project in the last seven days.</p>".into(); }
    let mut body = String::from("<table><thead><tr><th>Asked by</th><th>Period</th><th>Turns</th><th>Helpers</th><th>Hours at work</th><th>Claude week, estimated</th></tr></thead><tbody>");
    for (key, (name, both)) in use_by {
        let label = match key {
            None => "Not named".to_string(),
            Some((_, _, id)) => format!("{} ({})", esc(name), esc(id)),
        };
        for (when, used) in ["Today", "Last seven days"].into_iter().zip(both) {
            let starts = |n: u64| if key.is_none() { "unknown".to_string() } else { n.to_string() };
            let share = if used.claude_minutes == 0 { "—".to_string() } else { format!("{:.3}%", used.claude_week_pct()) };
            let _ = write!(body, "<tr><th>{label}</th><td>{when}</td><td>{}</td><td>{}</td><td>{:.2}</td><td>{share}</td></tr>", starts(used.turns), starts(used.helpers), used.hours());
        }
    }
    body.push_str("</tbody></table><p>Recorded starts and sampled lane minutes, including helpers. Older work, missing names and mixed requests cannot be assigned. Missing samples are not counted. The Claude estimate uses 0.138% per hour, not a bill.</p>");
    body
}

#[cfg(test)]
mod tests {
    use super::*;
    use fleetd_bones::lanecap_sample::members::Use;

    // danger: secret: a member's name must be text and the line's private home must never enter the page.
    #[test]
    fn member_usage_escapes_people_and_never_prints_the_home() {
        let mut rows = ProjectUse::new();
        rows.insert(Some(("hidden-home".into(), "project".into(), "<id>".into())), ("<Alice>".into(), [Use::default(), Use { minutes: 60, claude_minutes: 60, ..Use::default() }]));
        let html = table(&rows);
        assert!(html.contains("&lt;Alice&gt;") && html.contains("&lt;id&gt;") && html.contains("0.138%"));
        assert!(!html.contains("hidden-home") && !html.contains("<Alice>"));
    }
}
