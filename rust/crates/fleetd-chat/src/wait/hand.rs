
use super::*;
use fleetd_seats::duty::Handed;

/// How long a line waits for the wait to take it: between two calls its client is away for a moment.
const TAKEN_WITHIN: Duration = Duration::from_secs(5);
/// The client says every 5 s that a ring is still on its way (hook_wait.go hookInboxAsk). One silent this long is gone.
const SILENT: Duration = Duration::from_secs(15);

/// The one line on its way to a seat.
#[derive(Debug)]
pub(super) struct Hand {
    line: String,
    ring: PendingRing,
    /// The ring it became, once its wait took it.
    id: Option<String>,
    shown: bool,
    /// When it was put here, was taken, or its client last spoke of it.
    at: Instant,
}

impl Hand {
    pub(super) fn waits(&self) -> bool { self.id.is_none() }
}

impl WakeState {
    /// Whether the wait Fleet's own hook holds for the seat lives: it is parked here, or spoke a moment ago.
    fn hook_lives(&self, seat_lower: &str) -> bool {
        self.waiters.values().any(|w| w.hook && !w.retired && w.seat_lower == seat_lower)
            || self.hooked.get(seat_lower).is_some_and(|at| at.elapsed() < SILENT)
    }

    /// The hook's wait of this seat spoke.
    pub(super) fn hook_spoke(&mut self, seat_lower: &str) {
        self.hooked.retain(|_, at| at.elapsed() < SILENT);
        self.hooked.insert(seat_lower.to_string(), instant_now());
    }

    /// The answer that brings the waiting line. `token` is the place this wait had reached, so it reads on from there.
    pub(super) fn take_hand(&mut self, instance: &str, seat_lower: &str, req: &WaitRequest, inbox: bool, token: &str) -> Option<WaitOutcome> {
        let hand = self.hands.get_mut(seat_lower).filter(|hand| hand.waits())?;
        let id = crypto::hex_encode(&crypto::random_bytes::<12>().unwrap_or([0u8; 12]));
        (hand.id, hand.at) = (Some(id.clone()), instant_now());
        let line = if inbox { format!("{}\n{}", crate::wake::inbox_lead(req.seat.trim()), hand.line) } else { hand.line.clone() };
        let ring = PendingRing { session: req.session.clone(), at: Some(hand.at), ..hand.ring.clone() };
        self.hold(id.clone(), ring, req.rings_max);
        let mut out = WaitOutcome::empty(token.to_string(), instance.to_string(), false, None, false);
        (out.ring, out.line) = (Some(id), Some(line));
        Some(out)
    }

    /// `chat.rung` of `ring`: the agent has its line.
    pub(super) fn hand_shown(&mut self, seat_lower: &str, ring: &str) {
        if let Some(hand) = self.hands.get_mut(seat_lower).filter(|hand| hand.id.as_deref() == Some(ring)) { hand.shown = true; }
    }
}

impl WakePlane {
    /// The client wrote `ring` into its session's inbox. In a turn that runs it is shown between two steps, however long the
    /// turn is: the line is delivered.
    pub(crate) fn on_its_way(&self, seat: &str, ring: &str, turn_runs: bool) {
        let seat_lower = seat.trim().to_lowercase();
        let Ok(mut guard) = self.state.lock() else { return };
        guard.hook_spoke(&seat_lower);
        if let Some(hand) = guard.hands.get_mut(&seat_lower).filter(|hand| hand.id.as_deref() == Some(ring)) {
            hand.at = instant_now();
            hand.shown |= turn_runs;
        }
        self.cond.notify_all();
    }

    /// Bring `line` to `seat` through the wait Fleet's own hook holds for it, and say what came of it. The client itself goes
    /// another way when the inbox shows nothing, so only one that fell silent leaves the line to be typed.
    pub(crate) fn hand_line(&self, store: &ChatStore, seat: &str, line: &str) -> Handed {
        let seat_lower = seat.trim().to_lowercase();
        if !self.state.lock().is_ok_and(|guard| guard.hook_lives(&seat_lower)) { return Handed::NoWait; }
        let (line, ring) = unseen_row(store, seat, line).unwrap_or_else(|| (line.to_owned(), PendingRing {
            seat_lower: seat_lower.clone(), session: None, positions: BTreeMap::new(), whole: BTreeMap::new(), seq: 0, at: None,
            bell: None, partial: false, delivered: Vec::new(), follow: false, hook: true,
        }));
        let Ok(mut guard) = self.state.lock() else { return Handed::NoWait };
        if guard.hands.contains_key(&seat_lower) { return Handed::Behind(format!("another line is on its way into {seat}'s inbox")); }
        guard.hands.insert(seat_lower.clone(), Hand { line, ring, id: None, shown: false, at: instant_now() });
        self.cond.notify_all();
        let (came, ring) = loop {
            let Some(hand) = guard.hands.get(&seat_lower) else { return Handed::NoWait };
            let quiet = hand.at.elapsed();
            let came = match &hand.id {
                _ if hand.shown => Some(Handed::Shown),
                // Its client brings it whoever runs here next, and says so to the next front.
                Some(_) if guard.closing => Some(Handed::Shown),
                Some(_) => (quiet >= SILENT).then_some(Handed::NoWait),
                // The next front hears it from the pass that comes after.
                None if guard.closing => Some(Handed::Behind("fleetd starts again".to_owned())),
                None if quiet < TAKEN_WITHIN => None,
                None if guard.hook_lives(&seat_lower) => Some(Handed::Behind(format!("an earlier message is on its way into {seat}'s inbox"))),
                None => Some(Handed::NoWait),
            };
            if let Some(came) = came { break (came, hand.id.clone()); }
            guard = match self.cond.wait_timeout(guard, Duration::from_secs(1)) { Ok((guard, _)) => guard, Err(_) => return Handed::NoWait };
        };
        guard.hands.remove(&seat_lower);
        if let (Handed::NoWait, Some(ring)) = (&came, ring) { guard.rings.remove(&ring); }
        came
    }
}

/// The row a line of the reach sweep calls unseen, as the ring of its room would bring it, and the receipt `chat.rung` then
/// writes. An owner's row stays in the line: a ring only names it, and his words would have to come beside it.
fn unseen_row(store: &ChatStore, seat: &str, line: &str) -> Option<(String, PendingRing)> {
    let (room, row) = crate::locate::row_by_id_for_seat(store, crate::reach::unseen_row_of(line)?, seat)?;
    if crate::needs_act::owner_message(&row, &store.settings()) { return None; }
    let scan = UnreadScan { room_rows: vec![(room, row)], ..UnreadScan::default() };
    let bundle = crate::look::Bundle { every: 0.0, flush: None, hook: true, inbox: false };
    let events = format_ring_line(store, seat, &aliases_for(store, seat), &scan, false, Some(bundle));
    let (line, ring) = ring_offers(&seat.trim().to_lowercase(), None, events, &scan.room_rows, BTreeMap::new(), None).pop_front()?;
    Some((line, PendingRing { hook: true, ..ring }))
}
