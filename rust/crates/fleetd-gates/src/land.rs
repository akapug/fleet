//! Duty 4's land: the resident land service (`lander`, served to the front as `LandDuty`, git through `git`'s long-lived
//! helpers). The queue of one destination, which fab's coordinator drives, is fleetd-judge's `queue`.

mod custody;
pub mod door;
pub mod duty;
pub mod git;
pub mod hook_evidence;
pub mod lanetask;
pub mod lander;
pub mod live;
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
pub use duty::LandDuty;
