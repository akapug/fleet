package hookcount

import (
	"encoding/json"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"
)

// stateRoot builds <tmp>/state/run/fleetd.sock's shape: the socket's
// grandparent is the state root the counter writes under.
func sockIn(t *testing.T, root string) string {
	t.Helper()
	return filepath.Join(root, "run", "fleetd.sock")
}

func counterPath(root string) string {
	return filepath.Join(root, fileName)
}

func readLines(t *testing.T, path string) []map[string]any {
	t.Helper()
	raw, err := os.ReadFile(path)
	if err != nil {
		t.Fatalf("read %s: %v", path, err)
	}
	var rows []map[string]any
	for _, line := range strings.Split(strings.TrimRight(string(raw), "\n"), "\n") {
		if line == "" {
			continue
		}
		var row map[string]any
		if err := json.Unmarshal([]byte(line), &row); err != nil {
			t.Fatalf("counter line not JSON: %q (%v)", line, err)
		}
		rows = append(rows, row)
	}
	return rows
}

func TestAppendWritesOneJSONLRow(t *testing.T) {
	root := t.TempDir()
	Append(sockIn(t, root), "UserPromptSubmit", "dial_failed")
	rows := readLines(t, counterPath(root))
	if len(rows) != 1 {
		t.Fatalf("want 1 row, got %d: %v", len(rows), rows)
	}
	row := rows[0]
	if row["event"] != "UserPromptSubmit" || row["why"] != "dial_failed" {
		t.Fatalf("row fields: %v", row)
	}
	ts, ok := row["ts"].(float64)
	if !ok || ts < float64(time.Now().Add(-time.Minute).UnixMilli()) ||
		ts > float64(time.Now().Add(time.Minute).UnixMilli()) {
		t.Fatalf("ts not unix ms: %v", row["ts"])
	}
	// The file is private to the user, like every state-root file.
	st, err := os.Stat(counterPath(root))
	if err != nil {
		t.Fatal(err)
	}
	if st.Mode().Perm() != 0o600 {
		t.Fatalf("mode %o, want 600", st.Mode().Perm())
	}
}

func TestAppendFailsSoftEverywhere(t *testing.T) {
	// No state root at all: the append must not create it and must not
	// fail the caller.
	missing := filepath.Join(t.TempDir(), "absent")
	Append(sockIn(t, missing), "Stop", "call_failed")
	if _, err := os.Stat(counterPath(missing)); !os.IsNotExist(err) {
		t.Fatalf("state root or counter appeared under %s", missing)
	}
	// An empty socket path has no state root worth writing to.
	Append("", "Stop", "dial_failed")
}

func TestAppendReadsBothSettingsLayers(t *testing.T) {
	root := t.TempDir()
	// fleetd's envelope wins over fleet's flat file.
	if err := os.WriteFile(filepath.Join(root, settingsFolded), []byte(
		`{"version":3,"values":{"hooks.unanswered.generations":1}}`), 0o600); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(root, settingsFlat), []byte(
		`{"hooks.unanswered.generations":5,"hooks.unanswered.max_bytes":4096}`), 0o600); err != nil {
		t.Fatal(err)
	}
	maxBytes, generations := bounds(root)
	if maxBytes != 4096 || generations != 1 {
		t.Fatalf("bounds = %d/%d, want 4096/1 (envelope generations wins, flat max_bytes stands)",
			maxBytes, generations)
	}
	// A wrongly-typed envelope value falls through to the flat file.
	if err := os.WriteFile(filepath.Join(root, settingsFolded), []byte(
		`{"version":3,"values":{"hooks.unanswered.generations":"many"}}`), 0o600); err != nil {
		t.Fatal(err)
	}
	_, generations = bounds(root)
	if generations != 5 {
		t.Fatalf("generations = %d, want flat's 5 after the envelope's bad type", generations)
	}
	// Garbage at both layers answers the named defaults.
	if err := os.WriteFile(filepath.Join(root, settingsFolded), []byte("{"), 0o600); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(root, settingsFlat), []byte("[1,2]"), 0o600); err != nil {
		t.Fatal(err)
	}
	maxBytes, generations = bounds(root)
	if maxBytes != DefaultMaxBytes || generations != DefaultGenerations {
		t.Fatalf("bounds = %d/%d, want defaults %d/%d",
			maxBytes, generations, DefaultMaxBytes, DefaultGenerations)
	}
}

func TestAppendRotatesUnderTheByteBound(t *testing.T) {
	root := t.TempDir()
	// A tiny bound forces rotation on every append after the first.
	if err := os.WriteFile(filepath.Join(root, settingsFlat), []byte(
		`{"hooks.unanswered.max_bytes":200,"hooks.unanswered.generations":2}`), 0o600); err != nil {
		t.Fatal(err)
	}
	for i := 0; i < 6; i++ {
		Append(sockIn(t, root), "UserPromptSubmit", "dial_failed")
	}
	live := counterPath(root)
	if st, err := os.Stat(live); err != nil {
		t.Fatalf("live counter missing: %v", err)
	} else if st.Size() > 200 {
		t.Fatalf("live counter %d bytes over the 200 bound", st.Size())
	}
	// live + .1 + .2 retained; .3 dropped.
	for _, suffix := range []string{".1", ".2"} {
		if _, err := os.Stat(live + suffix); err != nil {
			t.Fatalf("rotation %s missing: %v", suffix, err)
		}
	}
	if _, err := os.Stat(live + ".3"); !os.IsNotExist(err) {
		t.Fatalf(".3 should have been dropped, stat err = %v", err)
	}
	// Every retained row still parses, and none of the three is empty.
	for _, name := range []string{live, live + ".1", live + ".2"} {
		rows := readLines(t, name)
		if len(rows) == 0 {
			t.Fatalf("%s holds no row", name)
		}
		for _, row := range rows {
			if row["why"] != "dial_failed" {
				t.Fatalf("row in %s: %v", name, row)
			}
		}
	}
}

func TestAppendNeverWritesPastAFailedRotation(t *testing.T) {
	// A record bigger than the bound is dropped, not written: the bound
	// is a bound.
	root := t.TempDir()
	if err := os.WriteFile(filepath.Join(root, settingsFlat), []byte(
		`{"hooks.unanswered.max_bytes":10}`), 0o600); err != nil {
		t.Fatal(err)
	}
	Append(sockIn(t, root), "UserPromptSubmit", "dial_failed")
	if _, err := os.Stat(counterPath(root)); !os.IsNotExist(err) {
		t.Fatalf("oversized record was written anyway (stat err %v)", err)
	}
}

func TestAppendNamesTheCallersSeat(t *testing.T) {
	root := t.TempDir()
	t.Setenv("FLEET_CHAT_NAME", "gemini-demojc-2")
	AppendDetail(sockIn(t, root), "PostToolUse", "hook_unavailable", "the hook queue is full")
	for _, bad := range []string{"", ".", "..", "a/b"} {
		t.Setenv("FLEET_CHAT_NAME", bad)
		Append(sockIn(t, root), "PreToolUse", "dial_failed")
	}
	rows := readLines(t, counterPath(root))
	if len(rows) != 5 {
		t.Fatalf("want 5 rows, got %d: %v", len(rows), rows)
	}
	if rows[0]["seat"] != "gemini-demojc-2" {
		t.Fatalf("the seat's miss names no seat: %v", rows[0])
	}
	for _, row := range rows[1:] {
		if _, ok := row["seat"]; ok {
			t.Fatalf("a name the hook command does not route on was written: %v", row)
		}
	}
}
