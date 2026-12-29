
pub(crate) use fleetd_infra::filecache::FileStamp;
pub use fleetd_infra::settings_read::{ShippedSettings as Settings, fleet_default as default};

/// Room where gc-loop and its steps post FYI summaries and owner notifications.
pub const GCLOOP_ROOM: &str = "fleet";
