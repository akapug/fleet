//! The one thread a slow pass runs on, off the bones clock's own: a clock turn only wakes it, one pass runs at a time, a
//! turn that comes while one runs is one more pass after it (many such turns are one), and what a pass failed with is told
//! by the next turn.

use fleetd_bones::clock::Outcome;
use fleetd_infra::heap::locked;
use std::sync::{Arc, Condvar, Mutex};

#[derive(Default)]
struct State {
    /// The clock's time of the turn whose pass has not begun.
    pending: Option<f64>,
    running: bool,
    stop: bool,
    last_failure: Option<String>,
}

pub(crate) struct PassWorker {
    /// The pass's name: the thread is `fleetd-<name>`.
    name: &'static str,
    shared: Arc<(Mutex<State>, Condvar)>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl PassWorker {
    pub(crate) fn new(name: &'static str) -> PassWorker {
        PassWorker { name, shared: Arc::default(), handle: None }
    }

    /// One clock turn at `now`: wake the thread for a pass. The first turn starts the thread, over what `pass` makes.
    pub(crate) fn turn<P>(&mut self, now: f64, pass: impl FnOnce() -> P) -> Outcome
    where
        P: FnMut(f64) -> Result<(), String> + Send + 'static,
    {
        let failed = {
            let mut st = locked(&self.shared.0);
            let failed = st.last_failure.take();
            let waits = st.pending.is_some();
            st.pending.get_or_insert(now);
            if st.running || waits {
                return failed.map_or(Outcome::Unchanged, Outcome::Failed);
            }
            failed
        };
        if self.handle.is_none() {
            let (name, shared, pass) = (self.name, Arc::clone(&self.shared), pass());
            match std::thread::Builder::new().name(format!("fleetd-{name}")).spawn(move || work(name, &shared, pass)) {
                Ok(handle) => self.handle = Some(handle),
                Err(e) => {
                    locked(&self.shared.0).pending = None;
                    return Outcome::Failed(format!("{name} worker spawn: {e}"));
                }
            }
        }
        self.shared.1.notify_one();
        failed.map_or(Outcome::Changed, Outcome::Failed)
    }
}

fn work(name: &str, shared: &(Mutex<State>, Condvar), mut pass: impl FnMut(f64) -> Result<(), String>) {
    loop {
        let now = {
            let mut st = locked(&shared.0);
            loop {
                if st.stop {
                    return;
                }
                if let Some(now) = st.pending.take() {
                    st.running = true;
                    break now;
                }
                st = shared.1.wait(st).unwrap_or_else(std::sync::PoisonError::into_inner);
            }
        };
        let thread = format!("fleetd-{name}");
        let ended = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| fleetd_infra::dutyio::fold(&thread, || pass(now))));
        let mut st = locked(&shared.0);
        st.running = false;
        match ended {
            Ok(Ok(())) => {}
            Ok(Err(why)) => st.last_failure = Some(why),
            Err(payload) => {
                let detail = payload
                    .downcast_ref::<&str>()
                    .copied()
                    .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
                    .unwrap_or("unknown panic payload");
                st.last_failure = Some(format!("{name} worker panicked: {detail}"));
            }
        }
    }
}

impl Drop for PassWorker {
    fn drop(&mut self) {
        locked(&self.shared.0).stop = true;
        self.shared.1.notify_all();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}
