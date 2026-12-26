//! One export of a commit with no record kept on the disk between two of them.

use fleetd_release::export::{export_tree_with_disk_verdicts, ExportOptions, ExportOutcome};
use fleetd_release::ReleaseError;

pub fn export_tree(opts: &ExportOptions) -> Result<ExportOutcome, ReleaseError> {
    export_tree_with_verdict_cache_entries(opts, 32_768)
}

/// `0` keeps no verdict in the process either.
pub fn export_tree_with_verdict_cache_entries(opts: &ExportOptions, entries: usize) -> Result<ExportOutcome, ReleaseError> {
    export_tree_with_disk_verdicts(opts, entries, None)
}
