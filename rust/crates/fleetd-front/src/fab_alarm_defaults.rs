//! Deployment defaults for the fab alarm and the shared fleet CLI lookup.

pub(super) const FLEET_CLI_ENV: &str = "FLEET_CLI";
pub(super) const PUSH_KEY_FILE_ENV: &str = "FLEET_PUSH_KEY_FILE";
pub(super) const FAB_CLIENT_ENV: &str = "FLEET_FAB_CLIENT";
pub(super) const CURRENT_RELEASE_ENV: &str = "FLEET_CURRENT_RELEASE";
pub(super) const NODE_ASLEEP_DEFAULT: &str = "~/.config/fleet/node-asleep.json";
