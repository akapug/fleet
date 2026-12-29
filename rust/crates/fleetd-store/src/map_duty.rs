
use std::path::{Path, PathBuf};
use std::sync::Arc;

use fleetd_infra::duty::{Call, CliAnswer, Duty, Refusal, Writes, WORDS_OP};
use serde_json::Value;

use crate::map_index::{self, MapIndex, MapTasks};

/// The `fleet map` verb's duty: number, the one verb it claims, and the index it serves.
pub struct MapDuty {
    index: Arc<MapIndex>,
}

impl MapDuty {
    /// The index over `global` (the `_global` dir: registry, settings, store, chat), chat rooms at
    /// `chat_dir`, the release tree at `release_root` (the verbs source; None: that source is
    /// UNKNOWN), task rows through `tasks` (None: the tasks source is UNKNOWN, "no task fold is
    /// bound"), with its built index kept under `<state_root>/.state/map` across restarts.
    pub fn new(
        global: &Path,
        state_root: &Path,
        chat_dir: &Path,
        release_root: Option<PathBuf>,
        tasks: Option<Arc<dyn MapTasks>>,
    ) -> Self {
        let index = Arc::new(MapIndex::new(
            global.to_path_buf(),
            Some(chat_dir.to_path_buf()),
            release_root,
            tasks,
            Some(state_root.join(".state").join("map")),
        ));
        let held = Arc::downgrade(&index);
        fleetd_infra::heap::every_pass(move || {
            held.upgrade()?.rest(fleetd_infra::filecache::IDLE);
            Some(())
        });
        Self { index }
    }

    /// The resident index this duty answers `fleet map` from, for a composition that binds the same reader into another
    /// surface (the console's Map page and Home tile), never a second index.
    pub fn index(&self) -> Arc<MapIndex> {
        Arc::clone(&self.index)
    }
}

impl Duty for MapDuty {
    fn number(&self) -> u8 {
        1
    }

    fn ops(&self) -> &[&'static str] {
        &[]
    }

    fn verbs(&self) -> &[&'static str] {
        &["map"]
    }

    /// `fleet map` writes nothing: every `cli.run` request it answers is a read.
    fn writes(&self, op: &str) -> Option<Writes> {
        fn read_only(_: &serde_json::Map<String, Value>) -> bool {
            false
        }
        (op == WORDS_OP).then_some(read_only as Writes)
    }

    fn call(&self, call: &Call<'_>) -> Result<Value, Refusal> {
        if call.op != WORDS_OP {
            return Err(Refusal::new("op_not_bound"));
        }
        let words = call.words();
        // The router hands `map ...`; the verb word itself is not an argument.
        let args: Vec<String> = words.iter().skip(1).cloned().collect();
        let cwd = call
            .request
            .get("cwd")
            .and_then(Value::as_str)
            .unwrap_or("");
        let answer: CliAnswer = map_index::cli::handle(&self.index, &args, cwd);
        Ok(answer.to_value())
    }

    /// The concrete duty, so the composition can lend its index to the console (`MapDuty::index`).
    fn as_any(&self) -> Option<&dyn std::any::Any> {
        Some(self)
    }

    /// The front is stopping: the index starts no more warm or refresh threads.
    fn stop(&self) {
        self.index.stop();
    }
}
