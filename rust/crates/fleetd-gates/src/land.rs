//! Duty 4's land service (`LandDuty`, served to the front as verb `land`): the landing engine (`next`, `stand`, `alone`,
//! `yes`, `boxes`, `handed_in`, `never_ship`), custody and push hooks (`custody`, `pushhook`, `pushtests`, `push_land`,
//! `repogate`), meter (`meter`), and git helpers (`git`, `shared`, `shared_ff`).

mod custody;
pub mod door;
pub mod duty;
pub mod git;
mod github;
pub mod lanetask;
pub mod lead;
pub mod meter;
pub mod push_land;
pub(crate) mod repogate;
pub mod shared;
mod alone;
mod shared_ff;
pub mod boxes;
pub mod handed_in;
pub mod never_ship;
pub mod next;
pub mod stand;
pub mod ports;
pub mod pushhook;
pub mod pushtests;
pub mod rung;
pub mod traintickets;
pub mod yes;
pub use duty::LandDuty;
