/// What the calling thread has read, in bytes and in read calls (its io record's rchar and syscr), for a test's before and
/// after. A record that does not read is red: a 0 would pass every "reads little" bar.
#[allow(dead_code)]
pub(super) fn thread_io() -> (u64, u64) {
    let text = std::fs::read_to_string("/proc/thread-self/io").expect("/proc/thread-self/io");
    let read = |field: &str| text.lines().find_map(|l| l.strip_prefix(field)?.trim().parse().ok()).expect("an io counter");
    (read("rchar:"), read("syscr:"))
}
