//! Injected process/pane readers for fixture and downstream compositions.
//! Kept at its original source path so the existing reach ratchet follows the same public seam.

use super::{CensusFn, PanesFn, PathBuf, SeatsDuty};

impl SeatsDuty {
    pub fn with_runtime(mut self, proc_root: PathBuf, census: CensusFn, panes: PanesFn) -> Self {
        (self.proc_root, self.census_fn, self.panes_fn) = (proc_root, Some(census), Some(panes)); self
    }

    /// A fixture can exercise the actual launch door without opening a pane on the host.
    #[cfg(any(test, feature = "test-support"))]
    pub fn with_pane_host(mut self, host: super::HostFn) -> Self {
        self.host_fn = Some(host);
        self
    }

    pub(crate) fn freezer_knobs(&self) -> crate::freezer::Knobs {
        let mut k = crate::freezer::Knobs::read(&self.global_dir);
        if let Some(v) = self.freeze_verify_s {
            k.verify_s = v;
        }
        k
    }
}
