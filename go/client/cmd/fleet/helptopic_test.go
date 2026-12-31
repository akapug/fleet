package main

import (
	"encoding/json"
	"github.com/akapug/fleet/client/internal/testdir"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

// `fleet help TOPIC` answers from fleet 0.1's own catalog on the shipped table, which since the cut names no old
// release: none runs the verb it names, and each prints what a seat reads there.
func TestHelpTopicsAnswerHereAndNeverReachTheOldRelease(t *testing.T) {
	raw, err := os.ReadFile(filepath.Join(testdir.Dir(t), routesFile))
	if err != nil {
		t.Fatal(err)
	}
	var table map[string]any
	if err := json.Unmarshal(raw, &table); err != nil {
		t.Fatal(err)
	}
	if table["routes"].(map[string]any)["fleet help"] != routeNew {
		t.Fatalf("routes.json does not route fleet help new")
	}
	_, entry := plantPair(t, buildClient(t), table)
	for _, c := range []struct {
		args []string
		code int
		want string
	}{
		{[]string{"help", "chat"}, 0, "usage: fleet chat <verb> [args]"},
		{[]string{"help", "chat", "read"}, 0, "usage: fleet chat read"},
		{[]string{"help", "store"}, 0, "fleet store get"},
		{[]string{"help", "seat"}, 0, "fleet seat: served by this release's resident"},
		{[]string{"help", "settings"}, 0, "usage: fleet settings get"},
		{[]string{"help", "accounts"}, 0, "fleet accounts: served by this release's resident"},
		{[]string{"help"}, 0, "usage: fleet VERB [args]"},
		{[]string{"help", "--all"}, 0, "fleet commands in this build, served or not"},
		{[]string{"help", "--json"}, 2, "fleet help: unknown flag \"--json\""},
		{[]string{"help", "nosuchverbatall"}, 3, "unknown command"},
		{[]string{"help", "friend"}, 0, "Guards page"},
		{[]string{"help", "friends"}, 0, "Guards page"},
		{[]string{"help", "friend"}, 0, "Let in a friend who looks in"},
	} {
		home := t.TempDir()
		out, stderr, code := runEntry(t, home, entry, []string{"FLEETD_SOCK=" + filepath.Join(home, "absent.sock")}, c.args...)
		// The planted old half prints "old <entry> <args>" then its PATH and exits 7; help text may name "the old release".
		if code == 7 || strings.HasPrefix(out, "old ") || strings.Contains(out, "path=/nonexistent") {
			t.Errorf("fleet %v reached the old release: code %d out %q stderr %q", c.args, code, out, stderr)
			continue
		}
		if code != c.code || !strings.Contains(out+stderr, c.want) {
			t.Errorf("fleet %v: code %d (want %d), want %q in out %q stderr %q", c.args, code, c.code, c.want, out, stderr)
		}
	}
}
