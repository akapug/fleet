package main

// A help ask does no work (naive test 11-06: `repo-backup --help` ran a backup; here `fab capacity --help` probed every
// node and `fab land status OP --help` asked fabd). run decides help from the verb table before any verb runs; this walks
// that table, so a new verb is covered with no change here. Each ask runs in process with HOME, FLEET_HOME and FAB_HOME on
// a temp home, the working directory in it, no PATH to start a program from and no fabd or fleetd to dial: it must exit 0
// with a page and leave the temp tree as it was. tests/test_help_is_inert.py walks the Python dispatchers the same way.

import (
	"fmt"
	"io"
	"io/fs"
	"os"
	"path/filepath"
	"regexp"
	"slices"
	"strings"
	"testing"
)

// treeState is every path under root with its mode, size and mtime.
func treeState(t *testing.T, root string) map[string]string {
	t.Helper()
	seen := map[string]string{}
	err := filepath.WalkDir(root, func(path string, d fs.DirEntry, err error) error {
		if err != nil {
			return err
		}
		info, err := d.Info()
		if err != nil {
			return err
		}
		seen[path] = fmt.Sprintf("%v %d %d", info.Mode(), info.Size(), info.ModTime().UnixNano())
		return nil
	})
	if err != nil {
		t.Fatal(err)
	}
	return seen
}

// askInert runs argv in process under a temp home -> what is wrong with it as a help answer, or "".
func askInert(t *testing.T, argv []string) string {
	t.Helper()
	root := t.TempDir()
	home, cwd := filepath.Join(root, "home"), filepath.Join(root, "cwd")
	for _, dir := range []string{home, cwd} {
		if err := os.MkdirAll(dir, 0o755); err != nil {
			t.Fatal(err)
		}
	}
	t.Setenv("HOME", home)
	t.Setenv("FLEET_HOME", filepath.Join(home, ".fleet"))
	t.Setenv("FAB_HOME", filepath.Join(home, ".fab"))
	t.Setenv("PATH", "/nonexistent")
	t.Setenv("FABD_CLIENT_ROOT", filepath.Join(root, "no-client-root"))
	t.Setenv("FABD_SOCKET", filepath.Join(root, "no-fabd.sock"))
	t.Setenv("FABD_TOKEN_FILE", filepath.Join(root, "no-token"))
	t.Setenv("FLEETD_SOCK", filepath.Join(root, "no-fleetd.sock"))
	t.Setenv("FLEETD_KEY_FILE", filepath.Join(root, "no-key.json"))
	was, err := os.Getwd()
	if err != nil {
		t.Fatal(err)
	}
	if err := os.Chdir(cwd); err != nil {
		t.Fatal(err)
	}
	defer os.Chdir(was)
	before := treeState(t, root)
	out, code := captureBoth(t, argv)
	after := treeState(t, root)
	var touched []string
	for path := range after {
		if before[path] != after[path] {
			touched = append(touched, path)
		}
	}
	for path := range before {
		if _, ok := after[path]; !ok {
			touched = append(touched, path)
		}
	}
	slices.Sort(touched)
	switch {
	case len(touched) > 0:
		return fmt.Sprintf("%q changed %v", argv, touched)
	case code != 0:
		return fmt.Sprintf("%q exited %d: %s", argv, code, out)
	case strings.TrimSpace(out) == "":
		return fmt.Sprintf("%q printed no page", argv)
	}
	return ""
}

// captureBoth runs argv with stdout and stderr on pipes -> stdout, exit code.
func captureBoth(t *testing.T, argv []string) (string, int) {
	t.Helper()
	oldOut, oldErr := os.Stdout, os.Stderr
	r, w, err := os.Pipe()
	if err != nil {
		t.Fatal(err)
	}
	devnull, err := os.OpenFile(os.DevNull, os.O_WRONLY, 0)
	if err != nil {
		t.Fatal(err)
	}
	os.Stdout, os.Stderr = w, devnull
	done := make(chan []byte)
	go func() { buf, _ := io.ReadAll(r); done <- buf }()
	code := run(argv)
	w.Close()
	os.Stdout, os.Stderr = oldOut, oldErr
	devnull.Close()
	return string(<-done), code
}

// walkVerbs asks every row of the table, and each `fab VERB SUB` its page names, for help -> every failure.
func walkVerbs(t *testing.T) (failures []string, walked int) {
	t.Helper()
	names := make([]string, 0, len(verbs))
	for name := range verbs {
		names = append(names, name)
	}
	slices.Sort(names)
	for _, name := range names {
		if verbs[name].help == nil {
			continue // its service answers its usage: TestOnlyServiceVerbsLeaveHelpToTheirService
		}
		for _, word := range []string{"--help", "-h", "help"} {
			if bad := askInert(t, []string{name, word}); bad != "" {
				failures = append(failures, bad)
			}
			walked++
		}
		page, _ := verbs[name].help(nil)
		subs := map[string]bool{}
		for _, m := range regexp.MustCompile(`fab `+regexp.QuoteMeta(name)+` ([a-z][a-z-]+)\b`).FindAllStringSubmatch(page, -1) {
			subs[m[1]] = true
		}
		for sub := range subs {
			if bad := askInert(t, []string{name, sub, "--help"}); bad != "" {
				failures = append(failures, bad)
			}
			walked++
		}
	}
	// A node or role word is no row: `fab NODE ... --help` is answered by the same dispatch.
	for _, argv := range [][]string{{"--help"}, {"-h"}, {"help"}, {"node-b", "--help"}, {"node-b", "test", "-h"}} {
		if bad := askInert(t, argv); bad != "" {
			failures = append(failures, bad)
		}
		walked++
	}
	return failures, walked
}

func TestEveryVerbsHelpIsInert(t *testing.T) {
	failures, walked := walkVerbs(t)
	for _, bad := range failures {
		t.Error(bad)
	}
	if walked < 3*25 {
		t.Fatalf("walked %d help asks: the verb table did not load", walked)
	}
}

// A help word after `--` is the job's own, and a bare verb is no help ask.
func TestHelpAfterTheSeparatorIsTheCommands(t *testing.T) {
	if asksHelp([]string{"--", "pytest", "--help"}) || asksHelp(nil) || !asksHelp([]string{"--cores", "4", "-h"}) {
		t.Fatal("asksHelp reads the separator wrong")
	}
}

// Only a verb whose service owns its usage may leave help to it, and that service answers help before it writes
// (fleetd/settingsops.py; tests/test_help_is_inert.py walks it).
func TestOnlyServiceVerbsLeaveHelpToTheirService(t *testing.T) {
	var service []string
	for name, verb := range verbs {
		if verb.help == nil {
			service = append(service, name)
		}
	}
	if !slices.Equal(service, []string{"settings"}) {
		t.Fatalf("verbs with no page here: %v", service)
	}
}

// The walk refuses a verb that acts before it parses: planted with no page, as every verb was before the table decided help.
func TestTheWalkRefusesAVerbThatWritesBeforeParsing(t *testing.T) {
	saved := verbs
	defer func() { verbs = saved }()
	verbs = map[string]fabVerb{"planted": {help: func([]string) (string, bool) { return "", false }, run: func([]string) int {
		if err := os.WriteFile("made-by-help", []byte("a help ask did work\n"), 0o644); err != nil {
			t.Fatal(err)
		}
		return 0
	}}}
	failures, _ := walkVerbs(t)
	if len(failures) == 0 || !strings.Contains(strings.Join(failures, "\n"), "made-by-help") {
		t.Fatalf("the walk passed a verb that wrote on --help: %v", failures)
	}
}
