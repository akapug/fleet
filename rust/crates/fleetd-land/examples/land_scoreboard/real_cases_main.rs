// Where live may go, for engines from version 8 on: the release follows main.

/// Main's heads, in order; nothing is left out of them.
fn moves(rows: &[fleetd_land::log::Entry]) -> Vec<(Oid, usize)> {
    rows.iter().filter_map(|e| if let Event::Landed(l) = &e.event { Some((l.place.commit.clone(), 0)) } else { None }).collect()
}
fn offered(w: &World) -> String {
    w.entries().iter().rev().find_map(|e| if let Event::Landed(l) = &e.event { Some(l.change.0.clone()) } else { None }).unwrap_or_else(|| "nothing".into())
}
