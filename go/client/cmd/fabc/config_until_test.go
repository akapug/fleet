package main

import (
	"os"
	"path/filepath"
	"strings"
	"testing"
)

// One setting goes alone, with its end and the revision it was read at.
func TestConfigSetSendsOneSettingWithItsEnd(t *testing.T) {
	s := setupEnv(t, func(op string, fields map[string]any) map[string]any {
		return map[string]any{"ok": true, "revision": 5, "replayed": false, "until": "2026-12-22T21:00:00Z"}
	})
	for _, c := range []struct {
		argv []string
		want map[string]any
	}{
		{[]string{"ci.target_slot_max_gb", "60", "--until", "2h", "--base-revision", "4"},
			map[string]any{"path": "ci.target_slot_max_gb", "value": float64(60), "until": "2h", "base_revision": float64(4)}},
		{[]string{"ci.compile_cache", "sccache"}, map[string]any{"path": "ci.compile_cache", "value": "sccache"}},
		{[]string{"ci.target_slot_max_gb", "null"}, map[string]any{"path": "ci.target_slot_max_gb", "value": nil}},
	} {
		code, out, errout := captureLogCommand(t, append([]string{"config", "set", "--project", "proj_b", "--key", "k-1"}, c.argv...)...)
		if code != 0 || !strings.Contains(out, "2026-12-22T21:00:00Z") {
			t.Fatalf("%v: exit %d out %q err %q", c.argv, code, out, errout)
		}
		seen := s.Seen()
		last := seen[len(seen)-1]
		if last.Op != "config.set" || last.Fields["project"] != "proj_b" || last.Fields["key"] != "k-1" {
			t.Fatalf("%v sent %+v", c.argv, last)
		}
		for _, name := range []string{"path", "value", "until", "base_revision", "doc"} {
			want, sent := c.want[name]
			got, had := last.Fields[name]
			if got != want || had != sent {
				t.Errorf("%v: %s = %v (sent %v), want %v (sent %v)", c.argv, name, got, had, want, sent)
			}
		}
	}
}

func TestConfigSetRefusesWhatItDoesNotReadBeforeAnyCall(t *testing.T) {
	s := setupEnv(t, func(op string, fields map[string]any) map[string]any {
		return map[string]any{"ok": true, "revision": 5, "replayed": false}
	})
	doc := filepath.Join(t.TempDir(), "doc.json")
	if err := os.WriteFile(doc, []byte("{}"), 0o600); err != nil {
		t.Fatal(err)
	}
	for _, argv := range [][]string{
		{"set", "--file", doc, "--expires", "2h"},
		{"set", "--file", doc, "--until", "2h"},
		{"set", "--file", doc, "ci.target_slot_max_gb", "60"},
		{"set", "ci.target_slot_max_gb"},
		{"set", "ci.target_slot_max_gb", "60", "70"},
		{"set", "ci.target_slot_max_gb", "60", "--until=2h"},
		{"set", "ci.target_slot_max_gb", "60", "--base-revision", "x"},
		{"set"},
		{"get", "--until", "2h"},
		{"get", "ci.target_slot_max_gb", "--until", "2h"},
		{"get", "ci.target_slot_max_gb", "--file", doc},
		{"get", "ci.target_slot_max_gb", "--base-revision", "4"},
		{"--what"},
	} {
		code, out, errout := captureLogCommand(t, append([]string{"config"}, argv...)...)
		if code == 0 || out != "" || errout == "" {
			t.Errorf("%v: exit %d out %q err %q, want a refusal", argv, code, out, errout)
		}
	}
	if seen := s.Seen(); len(seen) != 0 {
		t.Errorf("a refused line called fabd: %+v", seen)
	}
	if code, _, errout := captureLogCommand(t, "config", "--project", "proj_b"); code != 0 {
		t.Errorf("a bare read with a project is a get: %d %q", code, errout)
	}
	if code, _, errout := captureLogCommand(t, "config", "get", "ci.target_slot_max_gb"); code != 0 || errout != "" {
		t.Errorf("fab config get KEY should succeed and call fabd: exit %d err %q", code, errout)
	}
}
