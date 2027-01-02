//! Duty 4's land service (`LandDuty`, served to the front as verb `land`): the landing engine (`next`, `stand`, `alone`,
//! `yes`, `boxes`, `handed_in`, `never_ship`), push hooks (`pushhook`, `pushtests`, `push_land`, `repogate`), meter (`meter`), and git helpers (`git`, `shared`, `shared_ff`).

pub mod door;
pub mod duty;
pub mod git;
pub(crate) mod github;
pub(crate) mod kept_main;
pub mod lanetask;
pub mod lead;
pub mod meter;
pub mod proof_check;
pub mod push_land;
pub(crate) mod repogate;
pub mod shared;
mod alone;
mod deadparts;
pub mod keeper;
mod shared_ff;
pub mod boxes;
pub mod handed_in;
pub mod never_ship;
pub mod next;
pub mod own_red;
pub mod stand;
mod stand_cli;
mod stand_clerk;
mod stand_orders;
mod stand_settings;
mod stand_unread;
pub mod ports;
pub mod pushhook;
pub mod pushtests;
pub mod rung;
pub mod yes;
mod where_is;
pub use duty::LandDuty;
pub use kept_main::handed_tips;
