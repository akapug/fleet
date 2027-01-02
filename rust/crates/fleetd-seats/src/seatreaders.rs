
use crate::bodies::read_record;
use serde_json::{Map, Value};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub trait SeatReaders: Send {
    fn enter_pass(&self) -> Option<crate::bodies::PassGuard<'_>> { None }
    /// Stat-cached seat record read (default delegates directly to `register.get_map`).
    fn seat_record(&self, register: &crate::record::Register, seat: &str) -> Result<Option<Arc<Map<String, Value>>>, crate::Error> {
        Ok(register.get_map(seat)?.map(Arc::new))
    }
    fn family(&self, record: &Map<String, Value>) -> Option<String>;
    fn mains(&self, seat: &str) -> Vec<i64>;
    /// Same as `mains`, reusing the already-read seat record instead of re-reading it from disk.
    fn mains_for(&self, seat: &str, _record: &Map<String, Value>) -> Vec<i64> {
        self.mains(seat)
    }
    /// Share the pass's vendor-comm set and state root so `Live` does not re-read all seat records inside `walk_census`.
    fn set_pass_context(&self, _vendored: BTreeSet<String>, _state_root: PathBuf) {}
    /// Stat-cached read of the pass's own state record.
    fn read_state_record(&self, path: &Path) -> Result<Option<Value>, String> {
        read_record(path)
    }
    /// Drop stale cache entries for seats no longer in the register and clear pass-local census.
    fn finish_pass(&self, _active_seats: &BTreeSet<String>) {}
    /// The process's identity: its starttime in clock ticks (one ask per process, not per look).
    fn starttime(&self, pid: i64) -> Option<u64>;
}