package main

import (
	"encoding/json"
	"os"
	"os/exec"
	"path/filepath"
	"strconv"
	"strings"
	"testing"
)

func TestRoutedInjectReadsCatalogOnce(t *testing.T) {
	strace, err := exec.LookPath("strace")
	if err != nil {
		t.Skip("strace is needed to count the built front's catalog acquisitions")
	}
	table := testTable("new")
	table["routes"] = map[string]string{"fleet inject": routeNew}
	table["aliases"] = map[string][]string{"fleet prompt": {"fleet", "inject"}}
	home, entry := plantPair(t, buildClient(t), table)
	release := filepath.Dir(filepath.Dir(entry))
	for _, args := range [][]string{{"inject", "--hook-json"}, {"prompt", "--hook-json"}, {"--help"}} {
		t.Run(strings.Join(args, "_"), func(t *testing.T) {
			trace := filepath.Join(t.TempDir(), "opens")
			cmd := exec.Command(strace, append([]string{"-f", "-qq", "-e", "trace=open,openat,openat2", "-o", trace, entry}, args...)...)
			cmd.Env = []string{"PATH=/nonexistent", "HOME=" + home, "FLEET_HOME=" + home,
				"FLEETD_KEY_FILE=" + filepath.Join(home, "absent-key.json")}
			cmd.Stdin = strings.NewReader(`{"prompt":"probe","session_id":"inject-read-test"}`)
			out, err := cmd.CombinedOutput()
			if args[0] == "--help" {
				if err != nil || !strings.Contains(string(out), "usage: fleet") {
					t.Fatalf("public help failed: %v: %s", err, out)
				}
			} else if exit, ok := err.(*exec.ExitError); !ok || exit.ExitCode() != 2 || !strings.Contains(string(out), "absent-key.json") {
				t.Fatalf("inject did not reach its authenticated handler: %v: %s", err, out)
			}
			raw, err := os.ReadFile(trace)
			if err != nil {
				t.Fatal(err)
			}
			reads := 0
			for _, line := range strings.Split(string(raw), "\n") {
				if strings.Contains(line, strconv.Quote(filepath.Join(release, routesProjection))) && !strings.Contains(line, "= -1") {
					reads++
				}
			}
			if reads != 1 {
				t.Fatalf("catalog acquired %d times for %q, want one snapshot for alias resolution and dispatch\n%s", reads, args, raw)
			}
		})
	}
	// A new invocation must still read its own catalog, not retain the prior answer.
	table["routes"] = map[string]string{}
	table["not_yet"] = map[string]any{"fleet inject": map[string]string{}}
	table["aliases"] = map[string][]string{}
	raw, err := json.Marshal(table)
	if err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(release, routesProjection), raw, 0o644); err != nil {
		t.Fatal(err)
	}
	out, stderr, code := runEntry(t, home, entry, nil, "inject", "--hook-json")
	if !answeredNotYet(out, stderr, code, "fleet inject") {
		t.Fatalf("new call did not observe changed routing: code=%d out=%q err=%q", code, out, stderr)
	}
}
