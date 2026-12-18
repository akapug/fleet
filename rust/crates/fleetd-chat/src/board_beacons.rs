
use crate::beacons::{self, Reading, Readings};
use crate::beaconcensus::{SeatSide, SeatsReads};
use crate::settings::Settings;
use crate::store::ChatStore;
use crate::wait::WakePlane;
use std::collections::BTreeMap;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

/// Each seat's beacon verdict and why (`None` when its beacon did not read), over `wake_path`.
pub type BeaconReader = Arc<dyn Fn(&[String], f64) -> BTreeMap<String, Option<(String, String)>> + Send + Sync>;

/// The board's beacon reader: each seat's wake-path verdict and why, or `None` when its beacon did not read.
pub fn reader(wake: Arc<WakePlane>, reads: Arc<SeatsReads>, store: ChatStore, global_dir: PathBuf, settings: Settings) -> BeaconReader {
    Arc::new(move |names: &[String], now: f64| {
        names.iter().map(|seat| {
            let live_waiter = wake.live_waiter(seat);
            let record = reads.seat_record(seat);
            let pane_wakes = Reading::known(!record.is_empty() && fleetd_seats::recipe::hookless(
                record.get("harness").and_then(|h| h.as_str()).unwrap_or_default(), Some(&record)));
            let down = match reads.down_verdict(seat) {
                Some((state, _, _)) => Reading::known(Some(state)),
                None => Reading::Unknown,
            };
            let readings = Readings {
                pane_wakes,
                live_waiter: match live_waiter { Some(pid) => Reading::known(Some(pid)), None => Reading::Unknown },
                busy: Reading::known(beacons::busy_hook(&store, seat, now)),
                down,
                ..Readings::default()
            };
            let (verdict, why) = beacons::wake_path(seat, &readings, now, Path::new("/proc"), &settings, &global_dir);
            (seat.clone(), Some((verdict, why)))
        }).collect()
    })
}