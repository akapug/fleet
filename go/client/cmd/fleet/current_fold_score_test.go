package main

import (
	"os"
	"path/filepath"
	"testing"
	"time"
)

// boundaryLine is a main-thread compact_boundary record, an earlier fold's: the one the next SessionStart(compact) follows.
func boundaryLine(uuid string) string {
	return `{"parentUuid":null,"isSidechain":false,"type":"system","subtype":"compact_boundary","content":"Conversation compacted","uuid":"` + uuid + `"}` + "\n"
}

func TestCurrentMissedFoldScoresOncePerFoldIdentity(t *testing.T) {
	state := t.TempDir()
	sockPath, stop := fakeFleetd(t, state, "hang")
	defer stop()
	publishOwner(t, state, "s-fold", carryOwner)
	publishCarry(t, state, "s-fold", carryRules)
	transcript := filepath.Join(t.TempDir(), "s-fold.jsonl")
	side := `{"isSidechain":true,"type":"system","subtype":"compact_boundary","uuid":"side-0"}` + "\n"
	body := `{"type":"user","uuid":"u-0"}` + "\n" + boundaryLine("fold-1") + side + `{"type":"assistant","uuid":"a-1"}` + "\n"
	if err := os.WriteFile(transcript, []byte(body), 0o600); err != nil {
		t.Fatal(err)
	}
	stdin := `{"hook_event_name":"SessionStart","source":"compact","session_id":"s-fold","transcript_path":"` + transcript + `"}`
	run := func() {
		t.Helper()
		if _, errOut, rc := runCLI(t, stdin, "hook", "--sock", sockPath, "--timeout", "300"); rc != 0 {
			t.Fatalf("rc=%d stderr=%q", rc, errOut)
		}
	}
	run()
	run()
	rows := scoreRows(t, state)
	if len(rows) != 1 || rows[0]["after_fold"] != "fold-1" || rows[0]["fold_id"] != "" || rows[0]["reason"] != "no-answer" {
		t.Fatalf("two runs for one fold leave one row naming it: %v", rows)
	}
	folds := filepath.Join(append([]string{state}, carryFoldsPath...)...)
	if _, err := os.Stat(filepath.Join(folds, "s-fold.after-fold-1.json")); err != nil {
		t.Fatalf("the fold's terminal record: %v", err)
	}
	// fleetd scored the next fold first (its answer reached the seat): the client's late miss for it adds nothing.
	f, err := os.OpenFile(transcript, os.O_APPEND|os.O_WRONLY, 0)
	if err != nil {
		t.Fatal(err)
	}
	_, _ = f.WriteString(boundaryLine("fold-2"))
	_ = f.Close()
	if err := os.WriteFile(filepath.Join(folds, "s-fold.after-fold-2.json"), []byte(`{"after_fold":"fold-2","status":"ok"}`+"\n"), 0o600); err != nil {
		t.Fatal(err)
	}
	run()
	if rows := scoreRows(t, state); len(rows) != 1 {
		t.Fatalf("a fold fleetd already scored gets no second row: %v", rows)
	}
	// A third fold nobody scored yet is its own row.
	f, _ = os.OpenFile(transcript, os.O_APPEND|os.O_WRONLY, 0)
	_, _ = f.WriteString(boundaryLine("fold-3"))
	_ = f.Close()
	run()
	if rows := scoreRows(t, state); len(rows) != 2 || rows[1]["after_fold"] != "fold-3" {
		t.Fatalf("a new fold is scored: %v", rows)
	}
	// No transcript, no identity: scored unkeyed each time, as before.
	for i := 0; i < 2; i++ {
		if _, errOut, rc := runCLI(t, `{"hook_event_name":"SessionStart","source":"compact","session_id":"s-fold"}`,
			"hook", "--sock", sockPath, "--timeout", "300"); rc != 0 {
			t.Fatalf("rc=%d stderr=%q", rc, errOut)
		}
	}
	if rows := scoreRows(t, state); len(rows) != 4 || rows[3]["after_fold"] != "" {
		t.Fatalf("an unkeyed fold is scored as before: %v", rows)
	}
	// A boundary stamped this moment is the fold's own, written ahead of its hook: the run keys the one it follows.
	f, _ = os.OpenFile(transcript, os.O_APPEND|os.O_WRONLY, 0)
	_, _ = f.WriteString(`{"isSidechain":false,"type":"system","subtype":"compact_boundary","uuid":"fold-4","timestamp":"` +
		time.Now().UTC().Format(time.RFC3339Nano) + `"}` + "\n")
	_ = f.Close()
	run()
	if rows := scoreRows(t, state); len(rows) != 4 {
		t.Fatalf("the fold that follows fold-3, already scored, gets no second row: %v", rows)
	}
	// A transcript read whole with no boundary: its first fold, keyed "start" as fleetd keys it, scored once.
	first := filepath.Join(t.TempDir(), "s-first.jsonl")
	if err := os.WriteFile(first, []byte(`{"type":"user","uuid":"u-0"}`+"\n"), 0o600); err != nil {
		t.Fatal(err)
	}
	for i := 0; i < 2; i++ {
		if _, errOut, rc := runCLI(t, `{"hook_event_name":"SessionStart","source":"compact","session_id":"s-fold","transcript_path":"`+first+`"}`,
			"hook", "--sock", sockPath, "--timeout", "300"); rc != 0 {
			t.Fatalf("rc=%d stderr=%q", rc, errOut)
		}
	}
	if rows := scoreRows(t, state); len(rows) != 5 || rows[4]["after_fold"] != "start" {
		t.Fatalf("a first fold is keyed start and scored once: %v", rows)
	}
}
