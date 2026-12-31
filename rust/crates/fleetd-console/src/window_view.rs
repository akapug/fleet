
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError, TryLockError};
use std::time::{Duration, Instant};

/// The read [`crate::http`] answers, to a signed-in reader alone.
pub const PATH: &str = "/api/agent/window";
/// Just under the page's own 2 s between asks, so one page reads each time it asks and a second one adds no read.
const AGE: Duration = Duration::from_millis(1900);

/// An agent's screen as its pane host reads it now, or why it cannot (`SeatsDuty::window_screen`).
pub type PaneScreen = Arc<dyn Fn(&str) -> Result<String, String> + Send + Sync>;

type Slot = Arc<Mutex<Option<(Instant, Value)>>>;

pub(crate) struct WindowView {
    read: PaneScreen,
    slots: Mutex<BTreeMap<String, Slot>>,
}

impl WindowView {
    pub(crate) fn new(read: PaneScreen) -> WindowView { WindowView { read, slots: Mutex::default() } }

    /// `{"text": …, "mark": …}`, `{"why": …}`, or `{"busy": true}` while another asker's read runs. `mark` is of the very
    /// screen shown, made before it is cleaned (crate::decisions::PANE_PRESS judges a press by it). `clean` is what every
    /// word a page shows goes through; the raw screen is kept nowhere. `anew`: asked right after a press, never a held one.
    pub(crate) fn look(&self, seat: &str, anew: bool, clean: &dyn Fn(&str) -> Result<String, String>) -> Value {
        let slot = {
            let mut slots = self.slots.lock().unwrap_or_else(PoisonError::into_inner);
            // A window nobody asks for is forgotten.
            slots.retain(|_, slot| slot.try_lock().map_or(true, |held| held.as_ref().is_some_and(|(at, _)| at.elapsed() < AGE)));
            Arc::clone(slots.entry(seat.to_owned()).or_default())
        };
        let mut held = match slot.try_lock() {
            Ok(held) => held,
            Err(TryLockError::Poisoned(held)) => held.into_inner(),
            Err(TryLockError::WouldBlock) => return json!({"busy": true}),
        };
        if let Some((_, answer)) = held.as_ref().filter(|(at, _)| !anew && at.elapsed() < AGE) { return answer.clone(); }
        let read = (self.read)(seat).and_then(|screen| clean(&screen).map(|text| (text, fleetd_seats::cliprompt::screen_mark(&screen).mark)));
        let answer = match read {
            Ok((text, mark)) if text.trim().is_empty() => json!({"why": "Its window is empty.", "mark": mark}),
            Ok((text, mark)) => json!({"text": text, "mark": mark}),
            Err(why) => json!({"why": clean(&why).unwrap_or_else(|sealed| sealed)}),
        };
        *held = Some((Instant::now(), answer.clone()));
        answer
    }
}
