// Where live may go, for engines 6 and 7: the proven steps of live's own line (by the joiner of version 6).

/// The heads of main the proven steps are made of, in order, each with how many changes were left out.
fn moves(rows: &[fleetd_land::log::Entry]) -> Vec<(Oid, usize)> {
    rows.iter().filter_map(|e| if let Event::Line(fleetd_land::log::Line::Proven { of, left_out, .. }) = &e.event { Some((of.clone(), left_out.len())) } else { None }).collect()
}
fn offered(w: &World) -> String {
    let rows = w.entries();
    let mut line = fleetd_land::line::Line::default();
    line.read(&rows);
    let Some((step, head)) = line.live() else { return "nothing".into() };
    let without = rows.iter().rev().find_map(|e| if let Event::Line(fleetd_land::log::Line::Proven { place, left_out, .. }) = &e.event { (place.commit == step.place.commit).then_some(left_out.len()) } else { None });
    match without.unwrap_or(0) {
        0 => head.change.0.clone(),
        n => format!("{} without {n}", head.change.0),
    }
}
