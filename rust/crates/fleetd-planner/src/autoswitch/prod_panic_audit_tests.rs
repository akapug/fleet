use super::*;

    #[test]
    fn prod_panic_audit_reset_said_handles_casefold_unicode() {
        let s = Settings::empty();
        let text = format!("{} resets 5am (UTC)", "İ".repeat(20));
        let _ = reset_said(&s, &text, 1_700_000_000.0);
    }

    #[test]
    fn audit16_session_files_rejects_traversal_session() {
        let home = std::env::temp_dir().join(format!("g5autoswitch-sess-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(home.join("projects/p1")).unwrap();
        std::fs::write(home.join("outside.jsonl"), "{}\n").unwrap();
        let got = Pass::session_files(&home, "../../outside", true);
        let _ = std::fs::remove_dir_all(&home);
        assert!(got.is_empty(), "session_files must reject traversal session, got {got:?}");
    }

    #[test]
    fn audit18_autoswitch_flush_refuses_corrupt_state_overwrite() {
        let dir = std::env::temp_dir().join(format!("fleet-audit18-autoswitch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".state")).unwrap();
        let s = Settings::empty();
        let state_path = dir.join(".state").join(STATE_FILE);
        std::fs::write(&state_path, "{corrupt-autoswitch").unwrap();

        let mut pass = Pass::new(&dir, s, &NoDoors, 1_700_000_000.0, false);
        pass.set("probe", json!(1));
        let mut lines = Vec::new();
        pass.flush(&mut lines);

        let after = std::fs::read_to_string(&state_path).unwrap();
        let _ = std::fs::remove_dir_all(&dir);

        assert_eq!(after, "{corrupt-autoswitch", "autoswitch::Pass::flush must not overwrite corrupt state file");
        assert!(
            lines.iter().any(|l| l.contains("NOT written")),
            "autoswitch::Pass::flush must report NOT written on corrupt state, got: {lines:?}"
        );
    }
