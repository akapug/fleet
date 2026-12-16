package main

import (
	"encoding/json"
	"io"
	"os"
	"strings"
	"testing"
	"time"
)

func TestContestsJSONPreservesFullEchoAndUnknown(t *testing.T) {
	key := seatKey(t, t.TempDir())
	sock, _ := meldFake(t, t.TempDir(), strings.Repeat("f", 40), func(_ map[string]any, resp map[string]any) {
		data := resp["data"].(map[string]any)
		data["posts"] = []any{}
		data["contests"] = []any{map[string]any{
			"room": "meld-3", "epoch": 3, "topic": "diagnosis", "outcome": "UNKNOWN", "landed_sha": nil,
		}}
		data["aggregates"] = []any{map[string]any{"family": "kimi", "topic": "diagnosis", "win_rate_all_judges_unanimous": 1.0}}
	})
	read, write, err := os.Pipe()
	if err != nil {
		t.Fatal(err)
	}
	old := os.Stdout
	os.Stdout = write
	rc := chatMeldCall(chatTransport{sock: sock, keyFile: key, timeoutMs: 2000}, 2*time.Second,
		map[string]any{"via": "meld", "args": []string{"contests", "meld-3", "--json"}})
	os.Stdout = old
	if err := write.Close(); err != nil {
		t.Fatal(err)
	}
	raw, err := io.ReadAll(read)
	if err != nil {
		t.Fatal(err)
	}
	if rc != 0 {
		t.Fatalf("rc=%d, output=%s", rc, raw)
	}
	var got map[string]any
	if err := json.Unmarshal(raw, &got); err != nil {
		t.Fatalf("not raw JSON: %s; %v", raw, err)
	}
	rows := got["contests"].([]any)[0].(map[string]any)
	if rows["landed_sha"] != nil || rows["outcome"] != "UNKNOWN" {
		t.Fatalf("CLI changed absence into a fact: %v", rows)
	}
	if got["aggregates"].([]any)[0].(map[string]any)["win_rate_all_judges_unanimous"] != 1.0 {
		t.Fatalf("raw family/topic aggregate missing: %v", got)
	}
}
