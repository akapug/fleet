package main

import (
	"os"
	"path/filepath"
	"strings"
	"testing"
)

func TestNativeComputeAlwaysServes(t *testing.T) {
	table := &routeTable{}
	for _, verb := range []string{"build", "capacity", "job", "kill", "nodes", "run", "status", "tail", "test"} {
		for _, flag := range []string{"--help", "--min-core-speed", "--isolated-limits", "--hub-port"} {
			if door := table.door("fab", "fab "+verb, routeNew, []string{verb, flag}); door != doorServe {
				t.Errorf("%s %s reached %s", verb, flag, door)
			}
		}
	}
}

func TestNativeComputeHasNoOldEntryCapability(t *testing.T) {
	client := buildClient(t)
	table := testTable("new")
	routes := map[string]string{}
	for _, verb := range []string{"build", "capacity", "job", "kill", "nodes", "run", "status", "tail", "test"} {
		routes["fab "+verb] = routeNew
	}
	table["routes"] = routes
	// Match the shipped run wrap: every unbound non-help form is normalized,
	// not just the command-delimited host form recognized without this row.
	table["wraps"] = map[string]string{"fab run": bindHopFile}
	estate, entry := plantPair(t, client, table)
	release := filepath.Join(estate, "releases", testNew)
	resolver := filepath.Join(release, "fabd", "routewrap.py")
	if err := os.MkdirAll(filepath.Dir(resolver), 0o755); err != nil {
		t.Fatal(err)
	}
	// The Python resolver is a tripwire: the front binds an unbound call itself (computeroute.go), so nothing may run it.
	if err := os.WriteFile(resolver, []byte("#!/bin/sh\nprintf 'native %s\\n' \"$*\"\n"), 0o755); err != nil {
		t.Fatal(err)
	}
	// A help ask resolves nothing: the front runs its client itself (computeclient.go), never the resolver.
	for rel, body := range map[string]string{
		"bin/fabc-client":      "#!/bin/sh\nprintf 'client %s %s\\n' \"$FABD_DIALECT\" \"$*\"\n",
		"bin/fabc":             "#!/bin/sh\nprintf 'shim %s %s\\n' \"$FABD_DIALECT\" \"$*\"\n",
		"fleetd/defaults.json": `{"keys": {}}`,
	} {
		path := filepath.Join(release, rel)
		if err := os.MkdirAll(filepath.Dir(path), 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(path, []byte(body), 0o755); err != nil {
			t.Fatal(err)
		}
	}
	old := filepath.Join(estate, "releases", testOld, "bin", "fab")
	marker := filepath.Join(estate, "old-entered")
	if err := os.WriteFile(old, []byte("#!/bin/sh\n: > '"+marker+"'\nexit 99\n"), 0o755); err != nil {
		t.Fatal(err)
	}
	home := t.TempDir()
	plantResolver(t, release, home)
	fab := filepath.Join(filepath.Dir(entry), "fab")
	for verb := range routes {
		word := strings.TrimPrefix(verb, "fab ")
		for _, argv := range [][]string{{word, "--help"}, {word, "--min-core-speed", "1"}, {word, "--", "--help"}} {
			out, stderr, code := runEntry(t, home, fab, nil, argv...)
			// A release carries ONE fab client, so every verb and flag lands on it (--min-core-speed included: the
			// Python client that used to own it is a second parser, not a second client, and a native compute call
			// binds its own root here, so nodeRead answers it before the picker is ever asked).
			want := "client runner " + strings.Join(argv, " ")
			if code != 0 || strings.TrimSpace(out) != want || strings.Contains(stderr, testOld) {
				t.Fatalf("%v: code %d out %q err %q; want %q", argv, code, out, stderr, want)
			}
		}
	}
	if _, err := os.Stat(marker); !os.IsNotExist(err) {
		t.Fatalf("retired entry executed: %v", err)
	}
	// A word no row names is an unknown command, and still never runs the tripwire beside the release.
	out, stderr, code := runEntry(t, t.TempDir(), fab, nil, "unmoved")
	if code != 3 || !strings.Contains(stderr, "unknown command") {
		t.Fatalf("unknown control: %d %q %q", code, out, stderr)
	}
	if _, err := os.Stat(marker); !os.IsNotExist(err) {
		t.Fatalf("retired entry executed: %v", err)
	}
}
