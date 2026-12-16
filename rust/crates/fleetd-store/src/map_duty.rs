//! Duty 11's `fleet map` duty: the resident word index (`map_index::MapIndex`) behind the `cli.run`
//! verb `map`, answering gen3 `fleetd/seats/ops.py map_verb` -> `fleetd/agentmap.py serve` natively.
//!
//! Gen4 composed this inside fleetd-bin's `cli_map.rs` ARM on a Rust-alone front; gen5's composition
//! is `fleetd_front::duties_at`, so the duty owns the index's lifetime: constructed with the estate's
//! roots, it starts `map-warm` at once and reports `warm` once the first refresh has landed. `fleet
//! map` is read-only, so its `cli.run` classifier answers `false` for every request.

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
        // No build at composition: a restart over unchanged stores reads its own records and nothing more (fleetd-front
        // lifecycle a_restart_over_unchanged_stores_reads_a_bounded_number_of_bytes), so the first build is the first
        // `fleet map`'s (MapIndex::current waits on it), never the start's. gen3 __main__.py:178 warmed it at start.
        let index = Arc::new(MapIndex::new(
            global.to_path_buf(),
            Some(chat_dir.to_path_buf()),
            release_root,
            tasks,
            Some(state_root.join(".state").join("map")),
        ));
        Self { index }
    }
}

impl Duty for MapDuty {
    /// Duty 1's verb: the generated ledger (rows.jsonl `invocation:routes:fleet map`, 01-front-router) gives `fleet map`
    /// to the front, as gen3's front served it (fleetd/seats/ops.py map_verb); the index it answers from lives in this
    /// crate. Duty 1 already composes several objects (the front's own duty, precompute).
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

    /// The front is stopping: the index starts no more warm or refresh threads.
    fn stop(&self) {
        self.index.stop();
    }
}
