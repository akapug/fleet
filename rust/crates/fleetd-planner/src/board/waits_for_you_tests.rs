use super::*;

    /// The board's own `needs_brief` rows: fourteen owed by another seat (so the section below cuts them at its
    /// own cap) and three owed by the reader, the oldest of them the oldest on the board.
    fn doc_with_briefs() -> Value {
        let mut briefs: Vec<Value> = (0..14)
            .map(|i| json!({"id": format!("task/1{i:03}"), "seat": "worker-q", "owed_by": "other-lead", "age_s": 100 + i, "missing": ["brief"]}))
            .collect();
        for (i, id) in ["task/2000", "task/2001", "task/2002"].into_iter().enumerate() {
            briefs.push(json!({"id": id, "seat": "worker-q", "owed_by": "fleet-demomc", "age_s": 9000 - (i as i64) * 10, "missing": ["brief", "close"]}));
        }
        json!({"projects": {"fleet": {"needs_brief": briefs}}})
    }

    #[test]
    fn board_waits_for_you_stands_first_and_whole_when_the_list_below_is_cut() {
        let said = lines(&doc_with_briefs(), &Settings::empty(), Some("fleet-demomc"));
        let head = said[0].clone();
        assert_eq!(said[1], "WAITS FOR YOU: 3 rows owed by fleet-demomc", "{said:?}");
        let mine: Vec<String> = said[2..5]
            .iter()
            .map(|l| l.split_whitespace().next().unwrap_or("").to_owned())
            .collect();
        // Oldest first, and whole: the cut of the list below never reaches these.
        assert_eq!(mine, vec!["task/2000".to_owned(), "task/2001".to_owned(), "task/2002".to_owned()], "{:?}", &said[2..5]);
        assert_eq!(said.iter().filter(|l| l.starts_with("WAITS FOR YOU")).count(), 1, "one line, at the top: {said:?}");
        assert_eq!(said[1], "WAITS FOR YOU: 3 rows owed by fleet-demomc", "above every other line: {head:?}");
        // The section below still cuts the others at its own cap, and none of the reader's rows are cut away.
        assert!(said.iter().any(|l| l.contains("+2 more needing a brief (owed by others)")), "{said:?}");
        assert_eq!(said.iter().filter(|l| l.contains("task/1")).count(), 12, "{said:?}");
        for id in ["task/2000", "task/2001", "task/2002"] {
            assert_eq!(said.iter().filter(|l| l.contains(id)).count(), 2, "{id} stands at the top and in its own section: {said:?}");
        }
    }

    #[test]
    fn board_waits_for_you_stands_once_in_a_seat_view() {
        let doc = doc_with_briefs();
        let said = seat_lines(&doc, &lines(&doc, &Settings::empty(), Some("fleet-demomc")), "worker-q", &Settings::empty());
        assert!(!said.iter().any(|l| l.starts_with("WAITS FOR YOU")), "another seat's header is not this seat's: {said:?}");
        let by_emit_worker = emit_board(&doc, None, &Settings::empty(), false, Some("fleet-demomc"), Some("worker-q")).lines;
        assert!(!by_emit_worker.iter().any(|l| l.starts_with("WAITS FOR YOU")), "worker-q owes 0 briefs: {by_emit_worker:?}");
        // A suffix-matching seat name ("lead") must never inherit "fleet-demomc"'s WAITS FOR YOU block.
        let suffix = seat_lines(&doc, &lines(&doc, &Settings::empty(), Some("fleet-demomc")), "lead", &Settings::empty());
        assert!(!suffix.iter().any(|l| l.starts_with("WAITS FOR YOU") || l.contains("task/200")), "suffix seat must not inherit another seat's block: {suffix:?}");

        let mine = seat_lines(&doc, &lines(&doc, &Settings::empty(), Some("fleet-demomc")), "fleet-demomc", &Settings::empty());
        let via_emit = emit_board(&doc, None, &Settings::empty(), false, Some("other"), Some("fleet-demomc")).lines;
        for (label, view) in [("seat_lines", &mine), ("emit_board(--seat fleet-demomc)", &via_emit)] {
            assert_eq!(view.iter().filter(|l| l.starts_with("WAITS FOR YOU")).count(), 1, "{label}: {view:?}");
            let head_idx = view.iter().position(|l| l == "WAITS FOR YOU: 3 rows owed by fleet-demomc")
                .unwrap_or_else(|| panic!("{label}: missing WAITS FOR YOU header: {view:?}"));
            assert!(view.len() >= head_idx + 4, "{label}: missing indented rows under WAITS FOR YOU: {view:?}");
            let rows = &view[head_idx + 1..head_idx + 4];
            assert!(rows.iter().all(|l| l.starts_with("    ")), "{label}: expected 4-space indented brief rows: {rows:?}");
            let ids: Vec<&str> = rows.iter().map(|l| l.split_whitespace().next().unwrap_or("")).collect();
            assert_eq!(ids, vec!["task/2000", "task/2001", "task/2002"], "{label}: oldest-first order: {rows:?}");
            for id in ["task/2000", "task/2001", "task/2002"] {
                assert_eq!(view.iter().filter(|l| l.contains(id)).count(), 1, "{label}: {id} must not duplicate below: {view:?}");
            }
        }
    }

    #[test]
    fn board_waits_for_you_says_nothing_when_no_row_waits() {
        for (doc, viewer) in [
            (doc_with_briefs(), None),
            (json!({"projects": {"fleet": {"needs_brief": []}}}), Some("fleet-demomc")),
            (json!({"projects": {}}), Some("fleet-demomc")),
        ] {
            let said = lines(&doc, &Settings::empty(), viewer);
            assert!(!said.iter().any(|l| l.contains("WAITS FOR YOU")), "{said:?}");
        }
    }
