//! Tail-release core retention and answer-job sizing for quiet and wide modules (gen3 `d5f3c43c146d`,
//! `land/pushhook/piecefork.py`).
//!
//! A quiet piece runs alone on `QUIET_CORES` (4), and a wide piece (named in `FAB_PUSH_WIDE`, such as the
//! Rust workspace test suite) measures the cores it gets through libtest threads and deadline bars. While any
//! quiet or wide piece is still queued or running — or once one ends red so its alone answers need the same
//! cores — the job never releases below `min(width, QUIET_CORES)`, and `_answer_cores` keeps `QUIET_CORES`
//! (at most `width`) for its answers rather than shrinking to 1 core.

use super::super::rung::QUIET_CORES;
use std::collections::BTreeSet;

/// Environment variable carrying whitespace-separated wide module names (gen3 `pushtests.WIDE_ENV`).
pub const WIDE_ENV: &str = "FAB_PUSH_WIDE";

/// Piece classification inside a module job (gen3 `piecefork.py`: `PREBUILD`, `PIECE`, `QUIET`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PieceKind {
    Prebuild,
    Piece,
    Quiet,
}

/// One queued or running piece in a module job.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlannedPiece {
    pub kind: PieceKind,
    pub name: String,
}

/// Parse whitespace-separated wide module names from `FAB_PUSH_WIDE`.
pub fn parse_wide_env(raw: Option<&str>) -> Vec<String> {
    raw.unwrap_or("")
        .split_whitespace()
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect()
}

/// True when `piece` is one of `wide` or a dotted/Rust-path child of one (gen3 `piecefork._under`).
pub fn piece_under_wide(piece: &str, wide: &[String]) -> bool {
    wide.iter().any(|w| {
        !w.is_empty()
            && (piece == w
                || piece
                    .strip_prefix(w.as_str())
                    .is_some_and(|rest| rest.starts_with('.') || rest.starts_with("::")))
    })
}

/// The set of pieces in `queue` that keep `QUIET_CORES`: every `Quiet` piece, and every `Piece`
/// under a wide module (`FAB_PUSH_WIDE`). `Prebuild` pieces are excluded.
pub fn keeps_quiet_cores(queue: &[PlannedPiece], wide: &[String]) -> BTreeSet<String> {
    queue
        .iter()
        .filter(|p| {
            p.kind == PieceKind::Quiet
                || (p.kind == PieceKind::Piece && piece_under_wide(&p.name, wide))
        })
        .map(|p| p.name.clone())
        .collect()
}

/// Cores the red pieces' alone answers run on (gen3 `piecefork._answer_cores`):
/// `min(width, QUIET_CORES)` (at least 1) when any red piece is in `keeps`, else `1`.
pub fn answer_cores(reds: &BTreeSet<String>, width: u32, keeps: &BTreeSet<String>) -> u32 {
    if reds.iter().any(|r| keeps.contains(r)) {
        width.clamp(1, QUIET_CORES)
    } else {
        1
    }
}

/// Stateful tail-release tracker mirroring `land/pushhook/piecefork.py` main loop.
#[derive(Clone, Debug)]
pub struct TailReleaseState {
    width: u32,
    held: u32,
    keeps: BTreeSet<String>,
    red_keeps: bool,
    queue: Vec<PlannedPiece>,
    running: Vec<PlannedPiece>,
}

impl TailReleaseState {
    pub fn new(width: u32, queue: Vec<PlannedPiece>, wide: &[String]) -> Self {
        let width = width.max(1);
        let keeps = keeps_quiet_cores(&queue, wide);
        Self {
            width,
            held: width,
            keeps,
            red_keeps: false,
            queue,
            running: Vec::new(),
        }
    }

    pub fn keeps(&self) -> &BTreeSet<String> {
        &self.keeps
    }

    pub fn held(&self) -> u32 {
        self.held
    }

    pub fn red_keeps(&self) -> bool {
        self.red_keeps
    }

    /// Move a queued piece into `running`.
    pub fn start_piece(&mut self, name: &str) {
        if let Some(pos) = self.queue.iter().position(|p| p.name == name) {
            let item = self.queue.remove(pos);
            self.running.push(item);
        }
    }

    /// Complete a running piece with exit code `rc`. A non-zero exit on a quiet/wide piece latches
    /// `red_keeps = true` so the job retains `QUIET_CORES` until its answers finish.
    pub fn finish_piece(&mut self, name: &str, rc: i32) {
        if let Some(pos) = self.running.iter().position(|p| p.name == name) {
            self.running.remove(pos);
        }
        if rc != 0 && self.keeps.contains(name) {
            self.red_keeps = true;
        }
    }

    /// Minimum cores the job must hold right now: `min(width, QUIET_CORES)` while any non-prebuild
    /// quiet/wide piece is queued or running, or once one ended red; otherwise `1`.
    pub fn floor(&self) -> u32 {
        let need_quiet = self.red_keeps
            || self
                .queue
                .iter()
                .any(|p| p.kind != PieceKind::Prebuild && self.keeps.contains(&p.name))
            || self
                .running
                .iter()
                .any(|p| p.kind != PieceKind::Prebuild && self.keeps.contains(&p.name));
        if need_quiet {
            self.width.clamp(1, QUIET_CORES)
        } else {
            1
        }
    }

    /// Desired core claim for tail release: `max(floor, non_quiet_queued + running)`.
    pub fn want(&self) -> u32 {
        let non_quiet_queued = self
            .queue
            .iter()
            .filter(|p| p.kind != PieceKind::Quiet)
            .count() as u32;
        let active = non_quiet_queued.saturating_add(self.running.len() as u32);
        self.floor().max(active)
    }

    /// Apply tail release if `want() < held`; returns `Some(new_held)` when cores are released.
    pub fn release_if_needed(&mut self) -> Option<u32> {
        let target = self.want();
        if target < self.held {
            self.held = target;
            Some(target)
        } else {
            None
        }
    }

    /// Finalize core claim for the post-batch answer phase on `reds` (`_answer_cores`).
    pub fn release_for_answers(&mut self, reds: &BTreeSet<String>) -> u32 {
        let ans = answer_cores(reds, self.width, &self.keeps);
        if self.held > ans {
            self.held = ans;
        }
        ans
    }
}
