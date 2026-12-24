
/// The heads live was told to follow, in order; a pointer leaves nothing out.
fn moves(rows: &[fleetd_land::log::Entry]) -> Vec<(Oid, usize)> {
    rows.iter().filter_map(|e| if let Event::LiveMayFollow { commit } = &e.event { Some((commit.clone(), 0)) } else { None }).collect()
}
fn offered(w: &World) -> String {
    let (_, may) = fleetd_land::live::look(&w.kept(), ms_now()).unwrap();
    may.head.map_or_else(|| format!("nothing ({})", may.why), |l| l.change.0)
}
