use super::*;
use crate::call::Decode as _;

struct EmptyFacts;
impl FactHost for EmptyFacts {
    fn read(&mut self, name: &str, _args: &Json) -> Result<Json, String> {
        Err(format!("unexpected fact {name}"))
    }
}

fn settled_sum_live_runtimes(engine_filter: Option<u64>) -> (usize, u64, u64, u64) {
    crate::testwait::until("sum_live_runtimes returns a non-skipped census", || {
        let (r, m, h, b, skipped) = sum_live_runtimes(engine_filter);
        (!skipped).then_some((r, m, h, b))
    })
}

fn settled_engine_heap_census(engine: &QuickJsEngine) -> QuickJsHeapCensus {
    crate::testwait::until("engine.heap_census returns a non-skipped census", || {
        let c = engine.heap_census();
        (!c.skipped).then_some(c)
    })
}

#[test]
fn runtime_slot_tracks_js_compute_memory_usage_and_releases_on_drop() {
    let rt = Runtime::new_for(&QuickJsLimits::default(), 9_999_001).unwrap();
    let usage = rt.memory_usage();
    let slot_size = rt.heap.slot.malloc_size.load(Ordering::Relaxed);
    let slot_count = rt.heap.slot.malloc_count.load(Ordering::Relaxed);
    // QuickJS-ng's internal arena allocates chunks through JSMallocFunctions and sub-allocates
    // objects inside them, so our allocator-hook slot captures every OS byte (>= JS_ComputeMemoryUsage).
    assert!(usage.malloc_size > 0 && slot_size >= usage.malloc_size, "slot={slot_size} usage={usage:?}");
    assert!(usage.malloc_count > 0 && slot_count > 0, "slot_count={slot_count} usage={usage:?}");
    let (r_alive, m_alive, h_alive, b_alive) = settled_sum_live_runtimes(Some(9_999_001));
    assert!(r_alive == 1 && m_alive == slot_size && h_alive == slot_count * ALLOC_HEADER as u64 && b_alive == QuickJsLimits::default().memory_bytes as u64);
    drop(rt);
    let (r_after, m_after, _, _) = settled_sum_live_runtimes(Some(9_999_001));
    assert_eq!((r_after, m_after), (0, 0), "dropping Runtime must release its Weak<RuntimeSlot>");
}

#[test]
fn sum_live_runtimes_reports_skipped_when_lock_is_held() {
    let slot = Arc::new(RuntimeSlot {
        engine_id: AtomicU64::new(9_999_099),
        limit_bytes: 16 << 20,
        malloc_size: AtomicU64::new(4096),
        malloc_count: AtomicU64::new(4),
    });
    let local = Mutex::new(vec![Arc::downgrade(&slot)]);
    let (r, m, _, b, skipped) = sum_live_runtimes_of(&local, Some(9_999_099));
    assert_eq!((r, m, b, skipped), (1, 4096, 16 << 20, false));

    let _guard = local.lock().unwrap();
    let locked = sum_live_runtimes_of(&local, Some(9_999_099));
    assert_eq!(locked, (0, 0, 0, 0, true));
}

#[test]
#[allow(unsafe_code, reason = "allocates on a runtime's heap through the C API and never frees it, as a leak does")]
fn a_block_quickjs_never_frees_is_freed_and_counted_when_its_runtime_drops() {
    let (bytes0, blocks0) = leaked_totals();
    let rt = Runtime::new_for(&QuickJsLimits::default(), 9_999_002).unwrap();
    let lost = unsafe { q::js_malloc_rt(rt.rt, 1 << 20) };
    assert!(!lost.is_null());
    let live = rt.heap.used.get();
    assert!(live >= 1 << 20, "{live}");
    drop(rt);
    let (bytes1, blocks1) = leaked_totals();
    assert!(bytes1 - bytes0 >= 1 << 20 && blocks1 > blocks0, "leaked {bytes0}/{blocks0} -> {bytes1}/{blocks1}");
    assert!(runtime_heap_census().leaked_bytes >= 1 << 20);
}

#[test]
fn fact_answer_bytes_sums_the_serialized_answers_one_run_hands_its_script() {
    // Each answer is Json::String of 100 chars: `"xxx…"` serializes to 102 bytes, two facts = 204.
    struct Big;
    impl FactHost for Big {
        fn read(&mut self, name: &str, _args: &Json) -> Result<Json, String> {
            assert!(name == "probe.a" || name == "probe.b", "{name}");
            Ok(Json::String("x".repeat(100)))
        }
    }
    let src = r#"
export const descriptor = {
  id: "answer-bytes",
  events: ["PreToolUse"],
  phase: "judge",
  cost: "cheap",
  facts: ["probe.a", "probe.b"],
  effects: [],
};
export function judge(_scalars: any, host: any) {
  host.fact("probe.a");
  host.fact("probe.b");
  return { kind: "note", text: "ok" };
}
"#;
    let engine = QuickJsEngine::new(crate::rulewall::shipped());
    let compiled = engine.compile("answer_bytes.ts", src).unwrap();
    let call_a = Call::decode(crate::Event::PreToolUse, br#"{"tool_name":"Bash","tool_input":{"command":"a"}}"#).unwrap();
    let call_b = Call::decode(crate::Event::PreToolUse, br#"{"tool_name":"Bash","tool_input":{"command":"b"}}"#).unwrap();
    engine.run(&compiled, &call_a, &mut Big);
    assert_eq!(engine.fact_answer_bytes(), Some(204), "both answers' JSON bytes, this run only");
    // A second call re-reads (its memo is the call's own): the count resets per run, never cumulative.
    engine.run(&compiled, &call_b, &mut Big);
    assert_eq!(engine.fact_answer_bytes(), Some(204), "reset per run, not summed across runs");
}

#[test]
fn fact_weight_is_what_quickjs_holds_before_the_parse() {
    assert_eq!(fact_weight("\"abc\""), 5);
    // Latin-1: a byte a character, and the UTF-8 copy one more for each past U+007F.
    assert_eq!(fact_weight("\"\u{e9}\""), 3 * 2 + 1);
    // UTF-16: two bytes a unit, and the copy three a unit.
    assert_eq!(fact_weight("\"\u{2014}\""), 3 * 5);
    assert_eq!(QuickJsLimits::default().fact_weight_cap(), 8 << 20);
}

#[test]
fn engine_heap_census_tracks_live_growth_and_thread_drop() {
    let engine = Arc::new(QuickJsEngine::new(crate::rulewall::shipped()));
    let compiled = engine
        .compile(
            "grow.ts",
            r#"
export const descriptor = {
  id: "grow-rule",
  events: ["PreToolUse"],
  phase: "judge",
  cost: "cheap",
  facts: [],
  effects: [],
};
const bag: string[] = [];
export function judge() {
  bag.push("a".repeat(262144));
  return { kind: "abstain" };
}
"#,
        )
        .unwrap();
    let before = settled_engine_heap_census(&engine);
    assert_eq!(before.modules, 1);
    assert!(before.module_bytes > 0);
    let (tx, rx) = std::sync::mpsc::channel();
    let (tx_done, rx_done) = std::sync::mpsc::channel();
    let eng = Arc::clone(&engine);
    let handle = std::thread::spawn(move || {
        let call = Call::decode(crate::Event::PreToolUse, b"{}").unwrap();
        let mut facts = EmptyFacts;
        let _ = eng.run(&compiled, &call, &mut facts);
        tx.send(()).unwrap();
        rx_done.recv().unwrap();
    });
    rx.recv().unwrap();
    let live = settled_engine_heap_census(&engine);
    assert_eq!(live.runtimes, 1, "{live:?}");
    assert!(live.malloc_size >= 262_144, "expected >= 256 KiB live JS heap: {live:?}");
    assert!(live.total_bytes >= live.malloc_size, "{live:?}");
    tx_done.send(()).unwrap();
    handle.join().unwrap();
    let after = settled_engine_heap_census(&engine);
    assert_eq!((after.runtimes, after.malloc_size), (0, 0), "worker thread exit must drop WARM runtime: {after:?}");
}

#[test]
fn warm_runtime_reuses_compatible_engines_with_isolation_and_accurate_census() {
    struct ConstFact(i64);
    impl FactHost for ConstFact {
        fn read(&mut self, name: &str, _args: &Json) -> Result<Json, String> {
            assert_eq!(name, "probe.n");
            Ok(Json::from(self.0))
        }
    }

    let src = r#"
export const descriptor = {
  id: "warm-iso",
  events: ["PreToolUse"],
  phase: "judge",
  cost: "cheap",
  facts: ["probe.n"],
  effects: [],
};
export function judge(_scalars: any, host: any) {
  if ((globalThis as any).leaked !== undefined) {
    return { kind: "refuse", reason: "leaked global" };
  }
  (globalThis as any).leaked = 1;
  return { kind: "note", text: String(host.fact("probe.n")) };
}
"#;
    std::thread::spawn(move || {
        let e1 = QuickJsEngine::new(crate::rulewall::shipped());
        let c1 = e1.compile("warm_iso.ts", src).unwrap();

        let e2 = QuickJsEngine::new(QuickJsConfig {
            limits: QuickJsLimits {
                wall_us: crate::rulewall::ANSWER_WALL_US,
                fact_weight_bytes: 64,
                ..QuickJsLimits::default()
            },
            ..QuickJsConfig::default()
        });
        let c2 = e2.compile("warm_iso.ts", src).unwrap();

        let e3 = QuickJsEngine::new(QuickJsConfig {
            limits: QuickJsLimits {
                memory_bytes: 8 << 20,
                ..QuickJsLimits::default()
            },
            ..QuickJsConfig::default()
        });
        let c3 = e3.compile("warm_iso.ts", src).unwrap();

        // Reuse the EXACT same Call (same Call::seq) across e1 and e2 to prove engine switch resets
        // globalThis and memoized facts even when seq matches.
        let call = Call::decode(crate::Event::PreToolUse, b"{}").unwrap();
        let out1 = e1.run(&c1, &call, &mut ConstFact(10));
        assert_eq!(
            out1,
            ScriptOutcome::Verdict {
                verdict: RuleVerdict::Note { text: "10".into() },
                effects: Vec::new(),
            }
        );
        assert_eq!((e1.counts().runtimes, e1.counts().worlds, e1.counts().modules), (1, 1, 1));
        assert_eq!(settled_engine_heap_census(&e1).runtimes, 1);

        let out2 = e2.run(&c2, &call, &mut ConstFact(20));
        assert_eq!(
            out2,
            ScriptOutcome::Verdict {
                verdict: RuleVerdict::Note { text: "20".into() },
                effects: Vec::new(),
            }
        );
        // e2 adopted e1's compatible Runtime + World without rebuilding either.
        assert_eq!((e2.counts().runtimes, e2.counts().worlds, e2.counts().modules), (0, 0, 1));
        assert_eq!(settled_engine_heap_census(&e1).runtimes, 0);
        assert_eq!(settled_engine_heap_census(&e2).runtimes, 1);

        // Incompatible WarmKey (different memory_bytes) tears down and builds a fresh runtime + world.
        let out3 = e3.run(&c3, &call, &mut ConstFact(30));
        assert_eq!(
            out3,
            ScriptOutcome::Verdict {
                verdict: RuleVerdict::Note { text: "30".into() },
                effects: Vec::new(),
            }
        );
        assert_eq!((e3.counts().runtimes, e3.counts().worlds, e3.counts().modules), (1, 1, 1));
        assert_eq!(settled_engine_heap_census(&e2).runtimes, 0);
        assert_eq!(settled_engine_heap_census(&e3).runtimes, 1);
    })
    .join()
    .unwrap();
}
