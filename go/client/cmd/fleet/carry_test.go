package main

import (
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"
)

const carryRules = "Standing rules you were injected every turn before this compaction, restored (the pinned lane, fleet store pinned):\n- RULE-A: keep the rule\n\n[fleet recovery] Exact predecessor span, only when asked: fleet handoff recover s-fold\n"

func publishCarry(t *testing.T, state, session, text string) {
	t.Helper()
	dir := filepath.Join(state, carryDir)
	if err := os.MkdirAll(dir, 0o700); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(dir, session+".txt"), []byte(text), 0o600); err != nil {
		t.Fatal(err)
	}
}

// A fold whose SessionStart a slow fleetd holds past --timeout still reaches the fresh context with the pinned
// rules and the recovery pointer fleetd published beforehand, read from disk and never by waiting longer.
func TestSlowFrontFoldPrintsPublishedRulesFromDisk(t *testing.T) {
	state := t.TempDir()
	sockPath, stop := fakeFleetd(t, state, "hang")
	defer stop()
	publishCarry(t, state, "s-fold", carryRules)
	began := time.Now()
	out, errOut, rc := runCLI(t, `{"hook_event_name":"SessionStart","source":"compact","session_id":"s-fold"}`,
		"hook", "--sock", sockPath, "--timeout", "400")
	took := time.Since(began)
	if rc != 0 || out != carryRules {
		t.Fatalf("rc=%d stdout=%q stderr=%q", rc, out, errOut)
	}
	if !strings.Contains(errOut, unreadWord+": fleetd gave SessionStart no answer in ") {
		t.Fatalf("the miss is still said: %q", errOut)
	}
	if took > 2500*time.Millisecond {
		t.Fatalf("the fallback waited %v; it is a read, never a longer hang", took)
	}
}

// Only a fold reads the fallback: another session's file, a startup and an unpublished session print nothing.
func TestSlowFrontCarryOnlyForItsOwnFold(t *testing.T) {
	state := t.TempDir()
	sockPath, stop := fakeFleetd(t, state, "hang")
	defer stop()
	publishCarry(t, state, "s-fold", carryRules)
	for _, stdin := range []string{
		`{"hook_event_name":"SessionStart","source":"compact","session_id":"s-other"}`,
		`{"hook_event_name":"SessionStart","source":"startup","session_id":"s-fold"}`,
		`{"hook_event_name":"SessionStart","source":"compact","session_id":"../s-fold"}`,
		`{"hook_event_name":"UserPromptSubmit","session_id":"s-fold"}`,
	} {
		out, errOut, rc := runCLI(t, stdin, "hook", "--sock", sockPath, "--timeout", "300")
		if rc != 0 || strings.Contains(out, "RULE-A") {
			t.Fatalf("%s: rc=%d stdout=%q stderr=%q", stdin, rc, out, errOut)
		}
	}
}

const carryOwner = "[fleet power-compact verbatim]\nOWNER WORDS (provenance-qualified verbatim, newest first):\n" +
	"  - [u2 2026-12-01T18:27:00Z]: you are supposed to have ALL of my recent messages available after every compaction\n" +
	"  - [u1 2026-11-20T00:48:43Z]: the working version kept two weeks of messages\n" +
	"  ... (1 older owner word(s) saved verbatim at /state/powercompact/s-fold.fallback.carry.full.txt — Read required on first turn)\n"

func publishOwner(t *testing.T, state, session, text string) {
	t.Helper()
	dir := filepath.Join(state, carryDir)
	if err := os.MkdirAll(dir, 0o700); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(dir, session+".owner.txt"), []byte(text), 0o600); err != nil {
		t.Fatal(err)
	}
}

// foldRow is the one counter row the missed fold call left.
func foldRow(t *testing.T, state, event string) map[string]any {
	t.Helper()
	var found []map[string]any
	for _, row := range counterRows(t, state) {
		if row["event"] == event {
			found = append(found, row)
		}
	}
	if len(found) != 1 {
		t.Fatalf("want one %s row, got %v", event, found)
	}
	return found[0]
}

// A session's FIRST fold, with fleetd hanging through both of its hooks: the owner's words fleetd published on an
// answered prompt reach the summarizer at PreCompact and the fresh context at SessionStart(compact), byte for
// byte, with the pointer to the overflow file that holds the rest, and each miss's counter row names the fold and
// what it carried.
func TestSlowFrontFirstFoldCarriesOwnerWordsVerbatim(t *testing.T) {
	state := t.TempDir()
	sockPath, stop := fakeFleetd(t, state, "hang")
	defer stop()
	publishOwner(t, state, "s-fold", carryOwner)
	publishCarry(t, state, "s-fold", carryRules)

	out, errOut, rc := runCLI(t, `{"hook_event_name":"PreCompact","trigger":"auto","session_id":"s-fold"}`,
		"hook", "--sock", sockPath, "--timeout", "400")
	if rc != 0 || !strings.HasPrefix(out, "[fleet carry] fleetd did not answer this PreCompact.") || !strings.HasSuffix(out, "\n"+carryOwner) {
		t.Fatalf("PreCompact: rc=%d stdout=%q stderr=%q", rc, out, errOut)
	}
	if strings.Contains(out, "RULE-A") {
		t.Fatalf("the summarizer gets the owner's words, not the rules: %q", out)
	}
	if len(out) > 10000 {
		t.Fatalf("PreCompact output past Claude Code's 10,000-character cut: %d", len(out))
	}
	if d, _ := foldRow(t, state, "PreCompact")["detail"].(string); !strings.Contains(d, "fold:precompact carry=owner ") {
		t.Fatalf("PreCompact row: %q", d)
	}

	out, errOut, rc = runCLI(t, `{"hook_event_name":"SessionStart","source":"compact","session_id":"s-fold"}`,
		"hook", "--sock", sockPath, "--timeout", "400")
	if rc != 0 || !strings.HasPrefix(out, "[fleet carry] fleetd did not answer this fold;") ||
		!strings.Contains(out, "\n"+carryOwner+"\n"+carryRules) {
		t.Fatalf("SessionStart: rc=%d stdout=%q stderr=%q", rc, out, errOut)
	}
	want := fmt.Sprintf("fold:compact carry=owner %dB rules %dB", len(carryOwner), len(carryRules))
	if d, _ := foldRow(t, state, "SessionStart")["detail"].(string); !strings.Contains(d, want) {
		t.Fatalf("SessionStart row: %q, want %q", d, want)
	}
}

// A compaction that got the rules and none of the owner's words says so in its row ("carry=rules-only"). When the
// owner file is there and blank, fleetd's mark that a power-compact session's words are owed and not yet
// published, the fold carried less than the seat is promised and is counted in a row of its own; a plain seat's
// rules-only fold is not.
func TestSlowFrontFoldOwedOwnerWordsIsAMissOfItsOwn(t *testing.T) {
	for _, owed := range []bool{true, false} {
		state := t.TempDir()
		sockPath, stop := fakeFleetd(t, state, "hang")
		publishCarry(t, state, "s-fold", carryRules)
		if owed {
			publishOwner(t, state, "s-fold", "")
		}
		out, errOut, rc := runCLI(t, `{"hook_event_name":"SessionStart","source":"compact","session_id":"s-fold"}`,
			"hook", "--sock", sockPath, "--timeout", "400")
		stop()
		if rc != 0 || out != carryRules {
			t.Fatalf("owed=%v rc=%d stdout=%q stderr=%q", owed, rc, out, errOut)
		}
		var miss, own []string
		for _, row := range counterRows(t, state) {
			d, _ := row["detail"].(string)
			if row["why"] == carryOwedWhy {
				own = append(own, d)
			} else if row["event"] == "SessionStart" {
				miss = append(miss, d)
			}
		}
		rulesOnly := fmt.Sprintf("fold:compact carry=rules-only %dB", len(carryRules))
		if len(miss) != 1 || !strings.Contains(miss[0], rulesOnly) {
			t.Fatalf("owed=%v miss rows: %q", owed, miss)
		}
		if owed && (len(own) != 1 || !strings.Contains(own[0], rulesOnly) || !strings.Contains(own[0], "owner words owed")) {
			t.Fatalf("an owed fold is a row of its own: %q", own)
		}
		if !owed && len(own) != 0 {
			t.Fatalf("a plain seat's rules-only fold is no owed row: %q", own)
		}
	}
}

// A resume keeps its transcript, so its miss prints the rules and the pointer and not the owner's words a second time.
func TestSlowFrontResumeCarriesRulesNotOwnerWords(t *testing.T) {
	state := t.TempDir()
	sockPath, stop := fakeFleetd(t, state, "hang")
	defer stop()
	publishOwner(t, state, "s-fold", carryOwner)
	publishCarry(t, state, "s-fold", carryRules)
	out, errOut, rc := runCLI(t, `{"hook_event_name":"SessionStart","source":"resume","session_id":"s-fold"}`,
		"hook", "--sock", sockPath, "--timeout", "400")
	if rc != 0 || out != carryRules {
		t.Fatalf("rc=%d stdout=%q stderr=%q", rc, out, errOut)
	}
}

// A fold with nothing published still runs, and its row says it carried nothing: a silent miss shows in the readings.
func TestSlowFrontFoldWithNothingPublishedIsCounted(t *testing.T) {
	state := t.TempDir()
	sockPath, stop := fakeFleetd(t, state, "hang")
	defer stop()
	out, errOut, rc := runCLI(t, `{"hook_event_name":"SessionStart","source":"compact","session_id":"s-bare"}`,
		"hook", "--sock", sockPath, "--timeout", "300")
	if rc != 0 || out != "" {
		t.Fatalf("rc=%d stdout=%q stderr=%q", rc, out, errOut)
	}
	if d, _ := foldRow(t, state, "SessionStart")["detail"].(string); !strings.Contains(d, "fold:compact carry=none 0B") {
		t.Fatalf("row: %q", d)
	}
}

// scoreRows is the powercompact scores.jsonl rows under the state root.
func scoreRows(t *testing.T, state string) []map[string]any {
	t.Helper()
	raw, err := os.ReadFile(filepath.Join(state, ".state", "powercompact", "scores.jsonl"))
	if os.IsNotExist(err) {
		return nil
	}
	if err != nil {
		t.Fatal(err)
	}
	var rows []map[string]any
	for _, line := range strings.Split(strings.TrimSpace(string(raw)), "\n") {
		var row map[string]any
		if err := json.Unmarshal([]byte(line), &row); err != nil {
			t.Fatalf("score line %q: %v", line, err)
		}
		rows = append(rows, row)
	}
	return rows
}

func TestSlowFrontPowerCompactFoldMissIsScored(t *testing.T) {
	state := t.TempDir()
	sockPath, stop := fakeFleetd(t, state, "hang")
	defer stop()
	publishOwner(t, state, "s-fold", carryOwner)
	publishCarry(t, state, "s-fold", carryRules)
	publishCarry(t, state, "s-plain", carryRules)
	t.Setenv("FLEET_CHAT_NAME", "lead-seat")
	for _, stdin := range []string{
		`{"hook_event_name":"SessionStart","source":"resume","session_id":"s-fold"}`,
		`{"hook_event_name":"SessionStart","source":"startup","session_id":"s-fold"}`,
		`{"hook_event_name":"PreCompact","trigger":"auto","session_id":"s-fold"}`,
		`{"hook_event_name":"SessionStart","source":"compact","session_id":"s-plain"}`,
	} {
		if _, errOut, rc := runCLI(t, stdin, "hook", "--sock", sockPath, "--timeout", "300"); rc != 0 {
			t.Fatalf("%s: rc=%d stderr=%q", stdin, rc, errOut)
		}
	}
	if rows := scoreRows(t, state); len(rows) != 0 {
		t.Fatalf("no fold of a power-compact seat, no row: %v", rows)
	}
	out, errOut, rc := runCLI(t, `{"hook_event_name":"SessionStart","source":"compact","session_id":"s-fold"}`,
		"hook", "--sock", sockPath, "--timeout", "300")
	if rc != 0 {
		t.Fatalf("rc=%d stderr=%q", rc, errOut)
	}
	rows := scoreRows(t, state)
	if len(rows) != 1 {
		t.Fatalf("want one row, got %v", rows)
	}
	row := rows[0]
	if row["session_id"] != "s-fold" || row["status"] != "fallback" || row["reason"] != "no-answer" || row["seat"] != "lead-seat" {
		t.Fatalf("row: %v", row)
	}
	if got, _ := row["cost"].(map[string]any)["carry_bytes"].(float64); int(got) != len(out) {
		t.Fatalf("carry_bytes %v, printed %d", got, len(out))
	}
	if row["safety"].(map[string]any)["witness_verified"] != false {
		t.Fatalf("an unanswered fold is never verified: %v", row)
	}
	for _, key := range []string{"v", "scored_at", "family", "compact_epoch", "witness_sha", "fidelity", "alignment", "coherence_ref"} {
		if _, ok := row[key]; !ok {
			t.Fatalf("row lacks %s: %v", key, row)
		}
	}
	// An owner file marked owed (blank): the fold printed the rules alone, and is scored incomplete.
	publishOwner(t, state, "s-owed", "")
	if _, errOut, rc := runCLI(t, `{"hook_event_name":"SessionStart","source":"compact","session_id":"s-owed"}`,
		"hook", "--sock", sockPath, "--timeout", "300"); rc != 0 {
		t.Fatalf("rc=%d stderr=%q", rc, errOut)
	}
	rows = scoreRows(t, state)
	if len(rows) != 2 || rows[1]["session_id"] != "s-owed" || rows[1]["status"] != "incomplete" {
		t.Fatalf("owed fold: %v", rows)
	}
}

// danger: lost-data: a missed fold scored while a renamed agent carries old FLEET_CHAT_NAME would attribute the fold to the old seat
func TestScoreMissedFoldResolvesRenamedSeat(t *testing.T) {
	home, err := os.MkdirTemp("", "cf-")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = os.RemoveAll(home) })
	global := filepath.Join(home, "_global")
	state := filepath.Join(global, "fleetd-front")
	if err := os.MkdirAll(filepath.Join(global, ".state"), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(global, ".state", "actors.json"),
		[]byte(`{"by_name":{"old-carry":"a1"},"actors":{"a1":{"canonical_name":"new-carry"}}}`), 0o644); err != nil {
		t.Fatal(err)
	}
	sockPath, stop := fakeFleetd(t, state, "hang")
	defer stop()
	publishCarry(t, state, "s-ren", carryRules)
	publishOwner(t, state, "s-ren", carryOwner)
	t.Setenv("FLEET_HOME", home)
	t.Setenv("FLEET_CHAT_NAME", "old-carry")
	if _, errOut, rc := runCLI(t, `{"hook_event_name":"SessionStart","source":"compact","session_id":"s-ren"}`,
		"hook", "--sock", sockPath, "--timeout", "300"); rc != 0 {
		t.Fatalf("rc=%d stderr=%q", rc, errOut)
	}
	rows := scoreRows(t, state)
	if len(rows) != 1 || rows[0]["seat"] != "new-carry" {
		t.Fatalf("expected seat new-carry, got %v", rows)
	}
}

// danger: lost-data: a subagent SessionStart(compact) timeout shares its parent's session_id; printing the parent's
// owner/rules carry leaks parent state into the helper and calling scoreMissedFold pollutes parent scores.jsonl.
func TestHelperMissSkipsParentCarry(t *testing.T) {
	state, err := os.MkdirTemp("", "ch-")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = os.RemoveAll(state) })
	sockPath, stop := fakeFleetd(t, state, "hang")
	defer stop()
	publishOwner(t, state, "s-parent", carryOwner)
	publishCarry(t, state, "s-parent", carryRules)
	publishOwner(t, state, "s-owed", "")
	publishCarry(t, state, "s-owed", carryRules)
	t.Setenv("FLEET_CHAT_NAME", "lead-seat")

	for _, stdin := range []string{
		`{"hook_event_name":"SessionStart","source":"compact","session_id":"s-parent","agent_id":"a212843cf19d39e08"}`,
		`{"hook_event_name":"SessionStart","source":"resume","session_id":"s-parent","agent_id":"a212843cf19d39e08"}`,
		`{"hook_event_name":"PreCompact","trigger":"auto","session_id":"s-parent","agent_id":"a212843cf19d39e08"}`,
		`{"hook_event_name":"SessionStart","source":"compact","session_id":"s-owed","agent_id":"a212843cf19d39e08"}`,
	} {
		out, errOut, rc := runCLI(t, stdin, "hook", "--sock", sockPath, "--timeout", "300")
		if rc != 0 {
			t.Fatalf("%s: rc=%d stderr=%q", stdin, rc, errOut)
		}
		if out != "" {
			t.Fatalf("%s: helper timeout must not print parent carry, got stdout=%q", stdin, out)
		}
	}
	if rows := scoreRows(t, state); len(rows) != 0 {
		t.Fatalf("helper compaction timeout must not score parent session in scores.jsonl, got %v", rows)
	}
	var helperRows int
	for _, row := range counterRows(t, state) {
		if row["why"] == carryOwedWhy {
			t.Fatalf("helper compaction timeout must not count parent carryOwedWhy row: %v", row)
		}
		if d, _ := row["detail"].(string); strings.Contains(d, "carry=helper-skip") {
			helperRows++
		}
	}
	if helperRows != 4 {
		t.Fatalf("expected 4 counter rows noting carry=helper-skip, got %d (%v)", helperRows, counterRows(t, state))
	}
}
