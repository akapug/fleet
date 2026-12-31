
use fleetd_infra::time::Zone;
use fleetd_room::{VoteStatus, VoteView};

/// The votes of `project`, the open ones first: the question, its counts, and how an ended one ended. `projects` is the
/// `projects` of the home's answer; `zone` is the owner's clock, as other lines of Fleet say a time.
pub(crate) fn serve(projects: &[fleetd_room::wire::ProjectView], zone: &Zone, project: &str) -> Result<Vec<String>, String> {
    // Find the project: by id or name (case-insensitive). With several projects and none matching, say so.
    // With one project, take it. With none and no match, say "no votes here".
    let found = projects.iter()
        .find(|p| p.id.eq_ignore_ascii_case(project) || p.name.eq_ignore_ascii_case(project));
    let found = found.or_else(|| {
        // Fall back to the first only when the view holds exactly one project.
        match projects {
            [one] => Some(one),
            _ => None,
        }
    });
    let Some(found) = found else {
        return Ok(vec!["no votes here".into()]);
    };
    let votes = &found.votes;
    let mut open = Vec::new();
    let mut ended = Vec::new();
    for view in votes {
        let counts = counts_word(view);
        let body = view.body.as_str();
        match view.status {
            VoteStatus::Open => open.push(format!("{body}: {counts}; open until {}", when(view.until, zone))),
            VoteStatus::Winner => ended.push(format!("{body}: {counts}; ended: {}", view.winner.as_deref().unwrap_or("nobody"))),
            VoteStatus::Tie => ended.push(format!("{body}: {counts}; ended: a tie")),
            VoteStatus::NoVotes => ended.push(format!("{body}: {counts}; ended: nobody voted")),
            VoteStatus::NoConsensus => ended.push(format!("{body}: {counts}; ended: no agreement")),
        }
    }
    let mut lines = open;
    lines.extend(ended);
    if lines.is_empty() {
        return Ok(vec!["no votes here".into()]);
    }
    Ok(lines)
}

/// One vote's counts as `Maple 2, River 1`, in the order of the choices.
fn counts_word(view: &VoteView) -> String {
    view.choices.iter().zip(view.counts.iter())
        .map(|(choice, count)| format!("{choice} {count}"))
        .collect::<Vec<_>>().join(", ")
}

/// A unix millisecond as the owner reads a time: `December 30, 9 PM`, in the owner's zone.
fn when(ms: u64, zone: &Zone) -> String {
    let t = (ms / 1000) as i64;
    let today = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
    zone.day_clock(t, zone.date_at(today))
}
