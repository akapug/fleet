//! Duty 6's chat-delivery seam, served by duty 9: the tool boundary's delivery (`fleetd_chat::boundary`) behind the
//! hooks engine's [`fleetd_hooks::ChatBoundary`]. The front owns both duties, so it is the one place that joins them.

use fleetd_chat::boundary::{self, Ask, Outcome};
use fleetd_chat::ChatDuty;
use fleetd_hooks::{BoundaryAsk, BoundaryOutcome, BoundaryPass, ChatBoundary, ChatSeam};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// The chat duty duty 9 serves, as the hooks engine's boundary (sharing its WakePlane and RoomWatch).
struct Seam {
    chat: Arc<ChatDuty>,
}

/// The seam over duty 9's live chat store, wake plane, and room watch.
pub fn seam(chat: Arc<ChatDuty>) -> ChatSeam {
    ChatSeam(Arc::new(Seam { chat }))
}

impl ChatBoundary for Seam {
    fn chat_dir(&self) -> &Path {
        &self.chat.store().chat_dir
    }

    fn state_root(&self) -> Option<&Path> {
        Some(&self.chat.store().global_dir)
    }

    fn seen(&self, seat: &str) -> PathBuf {
        boundary::seen_path(self.chat.store(), seat)
    }

    fn pass(&self, ask: &BoundaryAsk<'_>) -> BoundaryPass {
        let store = self.chat.store();
        let primary = ask
            .cwd
            .and_then(|cwd| fleetd_chat::readop::room_of(&store.global_dir, cwd))
            .unwrap_or_else(|| "main".to_string());
        let pass = boundary::pass_on(
            store,
            Some(self.chat.wake()),
            Some(self.chat.room_watch()),
            &Ask { seat: ask.seat, session: ask.session, primary: &primary, sidechain: ask.sidechain, helper_to: ask.helper_to, owner_opened: ask.owner_opened },
            ask.resting,
            ask.stamps,
        );
        BoundaryPass {
            outcome: match pass.outcome {
                Outcome::Said(line) => BoundaryOutcome::Said(line),
                Outcome::Quiet => BoundaryOutcome::Quiet,
                Outcome::Defer(cause) => BoundaryOutcome::Defer(cause),
            },
            seen: pass.seen,
            moves: pass.moves,
            quiet_until: pass.quiet_until,
        }
    }

    fn spend(&self, moves: &[Value]) -> Result<(), String> {
        boundary::spend(self.chat.store(), moves)
    }

    fn notify_idle(&self, seat: &str) {
        self.chat.wake().notify_idle(seat);
    }
}
