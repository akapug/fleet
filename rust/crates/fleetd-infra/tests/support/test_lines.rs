use super::THREAD_LINE_MAX;

/// RAII guard scoping [`super::set_line_max`] and [`super::line_max`] to the current thread until dropped.
pub struct LineMaxGuard {
    prev: Option<usize>,
}

impl Drop for LineMaxGuard {
    fn drop(&mut self) {
        THREAD_LINE_MAX.with(|slot| slot.set(self.prev));
    }
}

/// Scope [`super::set_line_max`] / [`super::line_max`] on the current thread starting at `initial`,
/// leaving sibling threads reading and writing the process-wide atomic untouched.
pub fn scope_thread_line_max(initial: usize) -> LineMaxGuard {
    let prev = THREAD_LINE_MAX.with(|slot| slot.replace(Some(initial.max(1))));
    LineMaxGuard { prev }
}
