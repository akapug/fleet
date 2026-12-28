package main

import "github.com/akapug/fleet/client/internal/fabd"

import "testing"

func TestHotWordMemory(t *testing.T) {
	for _, tc := range []struct {
		memory any
		state  string
		want   string
	}{
		{nil, "ok", "/work"},
		{false, "ok", "/work"},
		{"true", "ok", "/work"},
		{true, "ok", "in memory"},
		{true, "misplaced", "in memory!MISPLACED"},
		{false, "misplaced", "/work!MISPLACED"},
	} {
		hot := map[string]any{"mount": "/work", "path": "/work/hot", "state": tc.state}
		row := map[string]any{"hot": hot}
		if tc.memory != nil {
			row["hot_io_memory"] = tc.memory
		}
		if got := fabd.HotWord(row); got != tc.want {
			t.Errorf("hotWord(%v) = %q, want %q", row, got, tc.want)
		}
		if hot["mount"] != "/work" || hot["path"] != "/work/hot" {
			t.Errorf("hotWord changed JSON fields: %v", hot)
		}
	}
}
