package main

import (
	"encoding/json"
	"io"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"
)

func TestLandTrainsShowsPrioritySourceTextAndJSON(t *testing.T) {
	tmp := t.TempDir()
	repo := filepath.Join(tmp, "repo")
	fabHome := filepath.Join(tmp, "fab-home")
	remoteURL := "https://example.invalid/akapug/fleet.git"

	runGit := func(args ...string) {
		t.Helper()
		cmd := exec.Command("git", args...)
		cmd.Env = append(os.Environ(), "GIT_CONFIG_GLOBAL=/dev/null", "GIT_CONFIG_NOSYSTEM=1")
		if out, err := cmd.CombinedOutput(); err != nil {
			t.Fatalf("git %v: %v\n%s", args, err, out)
		}
	}
	if err := os.MkdirAll(repo, 0o755); err != nil {
		t.Fatal(err)
	}
	runGit("-C", repo, "init", "-q", "-b", "main")
	runGit("-C", repo, "remote", "add", "origin", remoteURL)

	station := landStation(fabHome, remoteURL, "main")
	if err := os.MkdirAll(station, 0o755); err != nil {
		t.Fatal(err)
	}
	wantSource := "land.run.train_priority lane/p@2026-12-05T19:40Z"
	row := map[string]any{
		"kind":   "train",
		"start":  1796274488.5,
		"end":    1796275000.0,
		"driver": "seat-a",
		"seat":   "seat-c",
		"pid":    4242,
		"decisions": []any{
			map[string]any{
				"point":  "order",
				"choice": "b",
				"shown": []any{
					map[string]any{"id": "a", "why": "x"},
					map[string]any{"id": "b", "why": "fifo: oldest first"},
				},
			},
			map[string]any{
				"point":  "land.order",
				"choice": "p",
				"shown": []any{
					map[string]any{
						"id":     "p",
						"tier":   1,
						"why":    "priority",
						"source": wantSource,
					},
				},
			},
		},
		"rides":   []any{},
		"members": []any{},
	}
	raw, err := json.Marshal(row)
	if err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(station, "trains.jsonl"), append(raw, '\n'), 0o600); err != nil {
		t.Fatal(err)
	}

	t.Setenv("FAB_HOME", fabHome)

	capture := func(asJSON bool) (int, string) {
		t.Helper()
		r, w, err := os.Pipe()
		if err != nil {
			t.Fatal(err)
		}
		orig := os.Stdout
		os.Stdout = w
		rc := landTrains(repo, 10, asJSON, "fleet land")
		_ = w.Close()
		os.Stdout = orig
		out, err := io.ReadAll(r)
		_ = r.Close()
		if err != nil {
			t.Fatal(err)
		}
		return rc, string(out)
	}

	rc, text := capture(false)
	if rc != landOK {
		t.Fatalf("landTrains text rc = %d, want %d\n%s", rc, landOK, text)
	}
	wantPriorityLine := "  land.order chose p: priority (" + wantSource + ")"
	if !strings.Contains(text, wantPriorityLine) {
		t.Errorf("landTrains text missing %q:\n%s", wantPriorityLine, text)
	}
	wantPlainLine := "  order chose b: fifo: oldest first\n"
	if !strings.Contains(text, wantPlainLine) {
		t.Errorf("landTrains text altered non-priority decision line, want %q:\n%s", wantPlainLine, text)
	}

	rc, jsonOut := capture(true)
	if rc != landOK {
		t.Fatalf("landTrains json rc = %d, want %d\n%s", rc, landOK, jsonOut)
	}
	var parsed struct {
		Remote string `json:"remote"`
		Branch string `json:"branch"`
		Trains []struct {
			Decisions []struct {
				Point  string `json:"point"`
				Choice string `json:"choice"`
				Shown  []struct {
					ID     string `json:"id"`
					Tier   int    `json:"tier"`
					Why    string `json:"why"`
					Source string `json:"source"`
				} `json:"shown"`
			} `json:"decisions"`
		} `json:"trains"`
	}
	if err := json.Unmarshal([]byte(jsonOut), &parsed); err != nil {
		t.Fatalf("landTrains --json invalid JSON: %v\n%s", err, jsonOut)
	}
	if len(parsed.Trains) != 1 || len(parsed.Trains[0].Decisions) != 2 {
		t.Fatalf("unexpected trains JSON shape: %+v", parsed)
	}
	prio := parsed.Trains[0].Decisions[1]
	if prio.Point != "land.order" || prio.Choice != "p" || len(prio.Shown) != 1 {
		t.Fatalf("unexpected priority decision: %+v", prio)
	}
	if prio.Shown[0].Why != "priority" || prio.Shown[0].Tier != 1 || prio.Shown[0].Source != wantSource {
		t.Fatalf("priority decision shown mismatch: got %+v, want source=%q", prio.Shown[0], wantSource)
	}
}
