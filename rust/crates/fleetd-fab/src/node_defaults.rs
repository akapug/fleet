//! Example deployment: install a health probe at the path below or set `node.return_probe`
//! to its argv. The probe must exit nonzero if the node is not ready to return.

pub(crate) const FENCE_ALARM_ROOM: &str = "operations";
pub(crate) const RETURN_PROBE_EXE: &str = "/opt/fab/bin/fab-suite";
