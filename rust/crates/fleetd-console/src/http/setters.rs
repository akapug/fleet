//! The `with_*` setters: everything a console is bound to after `try_new` — chat,
//! decisions, push, walks, readers and caches — each answering the page that reads it.
use super::*;

impl Console {
    /// The address actually bound by the optional LAN listener.
    pub fn with_lan_bind(mut self, ip: IpAddr) -> Self {
        if crate::listen::is_lan_ip(ip) { self.lan_bind = Some(normalize_ip(ip)); }
        self
    }

    /// The local node's MagicDNS name, discovered for the bound tailnet address at startup.
    pub fn with_tailnet_name(self, name: String) -> Self {
        self.note_tailnet_name(&name);
        self
    }

    /// Bind duty 9's store to the Chat page and its writes.
    pub fn with_chat(mut self, chat: Arc<ChatPage>) -> Self {
        self.chat = Some(chat);
        self
    }

    /// Bind the file-backed Decisions + Posture store to `/on-you` and its writes.
    pub fn with_decisions(mut self, decisions: Arc<DecisionStore>) -> Self {
        self.decisions = Some(decisions);
        self
    }

    pub fn with_push(mut self, push: Option<Arc<crate::push::PushHub>>) -> Self {
        self.push = push;
        self
    }

    /// Ask the tailnet what system a socket's device runs: its "shown" proves a notice kind only from a phone.
    pub fn with_device_os(mut self, lookup: DeviceOs) -> Self {
        self.device_os = Some(lookup);
        self
    }

    /// Bind live in-memory front gauges to the Health page.
    pub fn with_front_health(mut self, health: Arc<dyn FrontHealth>) -> Self {
        self.front_health = Some(health);
        self
    }

    /// Bind the walk that states each seat on the seat-record pages (live: [`crate::seat_walk::LiveWalk`]).
    pub fn with_seat_walk(mut self, walk: Arc<dyn crate::seat_walk::SeatWalk>) -> Self {
        self.seat_walk = Some(walk);
        self
    }

    /// Bind the front's map index (duty 1's `fleet map` index) to `/map` and Home's Map tile (crate::map_page): the regions
    /// held `console.map_ttl_s`, a search answered inside `console.map_search_s`.
    pub fn with_map(mut self, index: Arc<fleetd_store::map_index::MapIndex>) -> Self {
        let reader = crate::map_page::MapReader::new(index, self.settings.map_ttl_s, self.settings.map_search_s);
        self.store = self.store.with_map(Arc::new(reader));
        self
    }

    pub fn with_tasks(mut self, tasks: crate::home_work::TaskRows) -> Self {
        self.tasks = Some(tasks);
        self
    }

    pub fn with_due_truth(mut self, rows: crate::home_work::TaskRows) -> Self {
        self.due_truth = Some(rows);
        self
    }

    pub fn with_task_health(mut self, health: crate::home_work::TaskHealth) -> Self {
        self.task_health = Some(health);
        self
    }

    /// Bind duty 8's resident `follow.jsonl` fold (open rows) so `/plan` reads
    /// from the one warm task fold instead of re-streaming `follow.jsonl` from disk.
    pub fn with_follow_rows(mut self, rows: crate::home_work::TaskRows) -> Self {
        self.store = self.store.with_follow_rows(rows);
        self
    }

    /// Bind `fleetd-front`'s `NotaryDuty` seat notary reader so `/signing`, `/seats` and `/health`
    /// serve real seat notary status and cards.
    pub fn with_signing_seats(mut self, reader: crate::backing::SigningSeats) -> Self {
        self.store = self.store.with_signing_seats(reader);
        self
    }

    /// Bind `fleetd-front`'s `NotaryDuty` single-entry reader so `/signing?entry=SEAT:SEQ` serves the signed entry.
    pub fn with_signing_entry(mut self, reader: crate::backing::SigningEntry) -> Self {
        self.store = self.store.with_signing_entry(reader);
        self
    }

    /// Bind a fresh in-process `fab capacity --json` reader (`fleetd-bones`'s `stack-fab` look) so
    /// `/nodes` and `/supply` reuse the resident's reading without spawning duplicate `fab` processes.
    pub fn with_fab_capacity(mut self, reader: crate::backing::FabCapacity) -> Self {
        self.store = self.store.with_fab_capacity(reader);
        self
    }

    /// Bind the live child-session census for `/team` and `/roster`.
    pub fn with_child_census(mut self, census: Arc<dyn crate::seat_walk::ChildCensus>) -> Self {
        self.child_census = Some(census);
        self
    }

    /// Bind live roster sensor sources (chat roster, autofold, hooks, skills, MCPs, lanes, mood, health) for `/roster` and `/team`.
    pub fn with_roster_sources(mut self, sources: Arc<crate::seat_walk::RosterSources>) -> Self {
        self.roster_sources = Some(sources);
        self
    }

    /// Bind the resident's live ops and settings product to the console's live pages (`work`, `settings`).
    pub fn with_live(mut self, live: crate::live::LiveSources) -> Self {
        self.live = live;
        self
    }

    /// Replace the console's capacity-board SWR cache (e.g. with a deterministic clock in tests).
    pub fn with_board_cache(mut self, board_cache: crate::live::BoardCache) -> Self {
        self.board_cache = board_cache;
        self
    }

    /// Bind the estate's `_global` directory so backing readers resolve `<global>/*` when `state_root` is a front directory.
    pub fn with_global_root(mut self, global: PathBuf) -> Self {
        self.store = self.store.with_global_root(global);
        self
    }
}
