use super::*;

#[test]
fn a_private_message_is_found_by_its_quote_and_none_of_its_words_are_shown() {
    let mut idx = Index::new(PathBuf::from("/nonexistent/owner-words.jsonl"));
    let row = |id: &str, room: &str, text: &str| json!({"id": id, "at": "2026-12-22T00:00:00Z", "speaker": "default", "speaker_by": "console",
        "place": {"room": room, "record": id}, "text": text}).as_object().unwrap().clone();
    let whose = Whose::of(std::path::Path::new("/nonexistent"));
    // Other prompts, so that a shared word weighs something.
    for (id, text) in [("cccccccc", "water the tomatoes"), ("dddddddd", "shade them at noon"), ("eeeeeeee", "paint the shed")] {
        assert!(idx.add(&row(id, "general", text), &BTreeMap::new(), Stands::Record));
    }
    assert!(idx.add(&row("aaaaaaaa", "dm-seat-a", "never tell: the quetzal ledger stays closed"), &BTreeMap::new(), Stands::Record));
    let (hit, at) = idx.find("quetzal ledger stays closed").expect("the seat that has the message may quote it");
    let told = hit.shown(at, 300);
    assert!(told.contains("private message") && !told.contains("never") && !told.contains("quetzal"), "{told}");
    assert!(idx.nearest("which quetzal ledger", &HashSet::new(), &whose).is_none(), "another seat was shown a private message");
    assert!(idx.add(&row("bbbbbbbb", "general", "open the quetzal ledger"), &BTreeMap::new(), Stands::Record));
    assert_eq!(idx.nearest("which quetzal ledger", &HashSet::new(), &whose).unwrap().0.shown(0, 300), "open the quetzal ledger");
}

// danger: login: words sent to one seat, or from a device he never listed, would stand as typed at another
#[test]
fn a_console_message_is_typed_here_at_the_seat_he_sent_it_to_alone() {
    let mut idx = Index::new(PathBuf::from("/nonexistent/owner-words.jsonl"));
    for (id, device, to) in [("dm", "listed", Some("Seat-A")), ("login", "login", Some("seat-a")), ("room", "listed", None)] {
        assert!(idx.add(json!({"id": id, "at": "2026-12-24T20:00:00Z", "seat": null, "session": null, "to": to, "speaker_by": "console", "device": device,
            "place": {"room": "x", "record": id}, "text": "water the beds"}).as_object().unwrap(), &BTreeMap::new(), Stands::Record));
    }
    let acts = DirectivesActs::new(PathBuf::from("/nonexistent/acts.jsonl"));
    let here = |seat: &str| -> Vec<&str> { idx.every.iter().filter(|r| acts.typed_here(r, &[seat.to_owned()], Some("s-1"))).map(|r| r.id.as_ref()).collect() };
    assert_eq!((here("seat-a"), here("seat-b")), (vec!["dm"], vec![]));
}

#[test]
fn a_quote_is_looked_up_at_the_same_cost_however_long_the_record_is() {
    let held = |rows: usize| {
        let mut idx = Index::new(PathBuf::from("/nonexistent/owner-words.jsonl"));
        for n in 0..rows {
            let row = json!({"id": format!("id{n}"), "at": "2026-12-22T00:00:00Z", "text": format!("prompt {n}: water bed number{n} at noon and leave the shed open")});
            assert!(idx.add(row.as_object().unwrap(), &BTreeMap::new(), Stands::Record));
        }
        idx
    };
    let cost = |idx: &Index| {
        let hit = format!("er bed number{} at no", idx.every.len() / 2);
        let once = || {
            let from = fleetd_infra::time::thread_cpu().unwrap();
            for _ in 0..50 {
                assert_eq!(idx.find(&hit).map(|(row, _)| row.id.as_ref()), Some(format!("id{}", idx.every.len() / 2).as_str()));
                assert!(idx.find("never let a purple walrus drive it").is_none());
            }
            fleetd_infra::time::thread_cpu().unwrap() - from
        };
        (0..5).map(|_| once()).min().unwrap()
    };
    let (short, long) = (held(400), held(12_800));
    assert_eq!(long.find("at noon").map(|(row, _)| row.id.as_ref()), Some("id12799"), "the newest, and a quote of two words is still found");
    let (few, many) = (cost(&short), cost(&long));
    assert!(many < few * 4, "a record 32 times as long made a lookup cost {many:?}, against {few:?}");
}

#[test]
fn miss_cap_bytes_clamps_extreme_values_without_shift_overflow() {
    assert_eq!(miss_cap_bytes(i64::MAX), (MAX_MISS_MB as u64) << 20);
    assert_eq!(miss_cap_bytes(1 << 44), (MAX_MISS_MB as u64) << 20);
    assert_eq!(miss_cap_bytes(0), 1 << 20);
    assert_eq!(miss_cap_bytes(-10), 1 << 20);
    assert_eq!(miss_cap_bytes(8), 8 << 20);
}

#[test]
fn directive_quote_handles_extreme_around_offset_without_overflow() {
    let text = "a".repeat(200);
    let q = directive_quote(&text, 40, Some(usize::MAX));
    assert!(!q.is_empty());
}

/// A quote he just typed is found in the live transcript before the record has it; the one index must still say that the
/// record lacks it, or its writer keeps nothing.
// danger: lost-data: the owner's prompt is never written to his record
#[test]
fn a_row_read_off_a_transcript_is_not_in_the_record_until_the_record_has_it() {
    use std::io::Write as _;
    let dir = std::env::temp_dir().join(format!("g5-ownerwords-transcript-row-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let (path, none) = (dir.join("owner-words.jsonl"), BTreeMap::new());
    let mut row = json!({"id": "aaaaaaaa-0000", "at": "2026-12-27T00:00:00Z", "session": "s-1", "text": "water the quetzal beds"});
    std::fs::write(&path, "{\"id\": \"bbbbbbbb-0000\", \"text\": \"paint the shed\"}\n").unwrap();
    with_index(path.clone(), |idx| {
        idx.refresh(&none);
        idx.add(row.as_object().unwrap(), &none, Stands::Transcript)
    });
    let asked = || (recorded(&path, &none, "aaaaaaaa-0000"), word_counts(&path, &none, &["quetzal".to_owned()].into()).0);
    assert_eq!(asked(), (Ok(false), 1));
    row["seat"] = json!("seat-a");
    writeln!(OpenOptions::new().append(true).open(&path).unwrap(), "{row}").unwrap();
    assert_eq!(asked(), (Ok(true), 2));
    let found = with_index(path.clone(), |idx| (idx.rows.len(), idx.find("the quetzal beds").and_then(|(r, _)| r.seat.clone())));
    assert_eq!(found, (2, Some("seat-a".into())), "the record's own row stands, once");
    let _ = std::fs::remove_dir_all(&dir);
}

// danger: reached-people: a prompt no person is proven to have typed is counted among the owner's open directives
#[test]
fn an_open_directive_id_is_only_a_row_proven_to_be_his() {
    let dir = std::env::temp_dir().join(format!("g5-ownerwords-open-ids-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let ask = "please make sure you keep the made-up ledger report running from end to end every day";
    let his = json!({"id": "11111111-0000", "at": "2026-12-23T00:00:00Z", "seat": "seat-a", "session": "sess-1", "text": ask});
    let program = json!({"id": "22222222-0000", "at": "2026-12-23T00:00:00Z", "seat": "seat-a", "session": "sess-1", "text": format!("[fleet lead seat-a, typed by its script] {ask}")});
    let path = dir.join("owner-words.jsonl");
    std::fs::write(&path, format!("{his}\n{program}\n")).unwrap();
    let ids = open_directive_ids(&BTreeMap::new(), &path);
    let _ = std::fs::remove_dir_all(&dir);
    assert!(ids.contains("11111111-0000") && !ids.contains("22222222-0000"), "{ids:?}");
}

// danger: release: hooks.ownerwords.index held 41.1 MiB on a 7.7 MiB (4.7 MiB text) owner-words.jsonl, pushing
// fleetd over box_fleetd_mb (2500 MiB) because Row.seen stored per-row BTreeSet<String> plus duplicate own/low copies.
#[test]
fn ownerwords_index_heap_stays_compact_and_preserves_nearest_find_withdraw() {
    use fleetd_infra::heap::HeapSize;
    let dir = std::env::temp_dir().join(format!("g5-ownerwords-compact-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let rec = dir.join("owner-words.jsonl");
    let mut idx = Index::new(rec.clone());
    let mut raw_text_bytes = 0usize;
    for n in 0..3_000usize {
        let text = format!(
            "please review scheduler module{m} worker{w} lane{n} budget memory limit cache index quota threshold retry timeout backoff monitor alert status check deploy verify green build test suite",
            m = n % 97,
            w = n % 53,
        );
        raw_text_bytes += text.len();
        let row = json!({
            "id": format!("row-{n:05}"),
            "at": format!("2026-12-24T12:{:02}:{:02}Z", (n / 60) % 60, n % 60),
            "seat": "fleet-demopc",
            "session": "sess-main",
            "speaker": "default",
            "speaker_by": "console",
            "place": {"room": "general", "record": format!("row-{n:05}")},
            "text": text,
        });
        assert!(idx.add(row.as_object().unwrap(), &BTreeMap::new(), Stands::Record));
    }
    idx.every.shrink_to_fit();
    idx.rows.shrink_to_fit();
    idx.df.shrink_to_fit();
    idx.held.shrink_to_fit();
    idx.vocab.shrink_to_fit();
    idx.ids.shrink_to_fit();
    let heap = idx.heap_bytes();
    // Before interning Row.seen / deduplicating own & low & compacting WordIndex, 3,000 rows took ~8.8 MiB (>15x raw text).
    assert!(
        heap < raw_text_bytes * 5,
        "ownerwords Index heap_bytes ({heap} B) exceeded 5x raw text ({raw_text_bytes} B); ratio={:.2}x",
        heap as f64 / raw_text_bytes as f64
    );
    // Functional parity: find, nearest (rare-word + adjacent-pair), and withdraw df update.
    let whose = Whose::of(&dir);
    assert_eq!(idx.find("worker15 lane1234 budget").map(|(r, _)| &*r.id), Some("row-01234"));
    let (hit, shared) = idx
        .nearest("lane1234 budget memory check", &HashSet::new(), &whose)
        .expect("nearest finds unique lane1234");
    assert_eq!(&*hit.id, "row-01234");
    assert_eq!(shared.first().map(String::as_str), Some("lane1234"), "rarest word first: {shared:?}");
    // Withdraw row-01234 and verify both find and nearest drop it cleanly.
    std::fs::write(withdrawn_path(&rec), "{\"id\":\"row-01234\",\"act\":\"withdraw\"}\n").unwrap();
    idx.withdraw();
    assert!(idx.find("lane1234 budget").is_none());
    let after = idx.nearest("lane1234", &HashSet::new(), &whose);
    assert!(after.is_none(), "withdrawn row must not match nearest");
    // 10-minute idle eviction drops untouched entries without disturbing active siblings.
    let mut local = HashMap::from([(rec.clone(), (Instant::now(), idx))]);
    prune_idle_map(&mut local, Instant::now() + IDLE_TTL + Duration::from_secs(1));
    assert!(local.is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}
