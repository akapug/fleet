package main

import (
	"bytes"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"
)

func TestNativeReadHelpShapes(t *testing.T) {
	for _, args := range [][]string{
		{"task", "--help"}, {"task", "show", "-h"}, {"work", "list", "help"},
		{"task", "close", "--help"}, {"task", "observed", "help"},
		{"task", "handoff", "--help"}, {"task", "unknown", "help"},
	} {
		if !nativeReadHelp("fab", args) {
			t.Errorf("bare help not selected: %q", args)
		}
		if nativeReadHelp("fleet", args) {
			t.Errorf("foreign product selected: %q", args)
		}
	}
	for _, args := range [][]string{
		nil, {}, {"task"}, {"task", "list"}, {"task", "assign", "task/1"},
		{"task", "show", "task/1", "--help"}, {"task", "list", "--", "--help"},
		{"task", "close", "task/1", "--", "--help"}, {"task", "observed", "--evidence", "check", "--", "task/1"},
		{"task", "--", "--help"}, {"task", "--seat=synthetic", "--help"},
		{"task", "--help", "help"}, {"work", "list", "--project=synthetic", "help"},
		{"settings", "get", "--help"}, {"task", "list", "--help", "--json"},
	} {
		if nativeReadHelp("fab", args) {
			t.Errorf("non-help route intercepted: %q", args)
		}
	}
}

func TestBuiltPublicReadHelpWithoutOldRelease(t *testing.T) {
	// Use the real directory-build entry points, route file and both binaries,
	// not a front renamed in isolation or a synthetic replacement for fabc.
	cwd, err := os.Getwd()
	if err != nil {
		t.Fatal(err)
	}
	repo := filepath.Clean(filepath.Join(cwd, "../../.."))
	bundle := filepath.Join(t.TempDir(), "client")
	build := exec.Command("sh", filepath.Join(repo, "scripts/build-fleetc.sh"), bundle)
	build.Dir = repo
	if out, err := build.CombinedOutput(); err != nil {
		t.Fatalf("directory build: %v\n%s", err, out)
	}
	routesBefore, err := os.ReadFile(filepath.Join(bundle, routesFile))
	if err != nil {
		t.Fatal(err)
	}
	if _, err := readRoutes(bundle); err != nil {
		t.Fatalf("directory build's table: %v", err)
	}
	run := func(entry string, args ...string) (string, string, int) {
		t.Helper()
		home := t.TempDir()
		estate := filepath.Join(home, "nonexistent-estate")
		return runEntry(t, estate, entry, []string{"HOME=" + home, "FLEET_ARTIFACT_ROOT=" + estate}, args...)
	}
	front := filepath.Join(bundle, "fab")
	for _, shape := range [][]string{
		{"task"}, {"task", "show"}, {"task", "list"}, {"task", "priorities"}, {"task", "handoff"}, {"task", "add"},
		{"task", "comment"}, {"task", "close"}, {"task", "observed"},
		{"work"}, {"work", "list"},
	} {
		for _, word := range []string{"--help", "-h", "help"} {
			args := append(append([]string{}, shape...), word)
			out, stderr, code := run(front, args...)
			if code != 0 || stderr != "" || !strings.Contains(out, "usage: fab "+shape[0]) {
				t.Fatalf("public help %q: code=%d out=%q err=%q", args, code, out, stderr)
			}
			if shape[0] == "task" && (!strings.Contains(out, "handoff ID SEAT") ||
				!strings.Contains(out, "close ID [--open-children-stay] REASON...") || !strings.Contains(out, "observed ID --evidence TEXT") ||
				!strings.Contains(out, "not served by this client; nothing was changed")) {
				t.Fatalf("public help lost the served verbs or the unserved boundary: %q", out)
			}
		}
	}
	for _, shape := range [][]string{
		{"task", "assign"}, {"task", "observed-typo"}, {"task", "unknown"}, {"work", "assign"},
	} {
		for _, word := range []string{"--help", "-h", "help"} {
			args := append(append([]string{}, shape...), word)
			out, stderr, code := run(front, args...)
			if code != 1 || out != "" || !strings.Contains(stderr, "unsupported") || strings.Contains(stderr, "no seat key") {
				t.Fatalf("unsupported help %q reached execution/fallback: code=%d out=%q err=%q", args, code, out, stderr)
			}
			if shape[0] == "task" && !strings.Contains(stderr, "not served by this client") {
				t.Fatalf("unserved task help lost its boundary: %q", stderr)
			}
		}
	}
	boundaries := [][]string{
		{"task", "show", "task/1", "--help"}, {"task", "list", "--", "--help"},
		{"task", "close", "task/1", "--", "--help"}, {"task", "observed", "--evidence", "check", "--", "task/1"},
		{"task", "--", "--help"}, {"task", "--seat=synthetic", "--help"},
		{"task", "show", "task/1"}, {"task", "list"}, {"task", "priorities"},
		{"task", "assign", "task/1", "synthetic-peer"}, {"task", "handoff", "task/1", "synthetic-peer"},
		{"task", "assign", "task/1", "--help"}, {"work", "list"}, {"work", "list", "--", "help"},
	}
	for _, args := range boundaries {
		// A release runs these here or answers not-yet: never an older program.
		out, stderr, code := run(front, args...)
		if code == 7 || strings.HasPrefix(out, "old ") || strings.Contains(stderr, "old release") {
			t.Fatalf("%q: code=%d out=%q err=%q", args, code, out, stderr)
		}
	}
	out, stderr, code := run(front, "--help", "--all")
	if code != 0 || stderr != "" {
		t.Fatalf("root help: code=%d out=%q err=%q", code, out, stderr)
	}
	if strings.Contains(out, "old route") || strings.Contains(out, "old release") {
		t.Fatalf("root help names an old route or release: %q", out)
	}
	routesAfter, err := os.ReadFile(filepath.Join(bundle, routesFile))
	if err != nil || !bytes.Equal(routesBefore, routesAfter) {
		t.Fatal("help changed the built route file")
	}

	// The domains not yet ported, with only their read leaves served: every other leaf answers not-yet by the domain, and
	// never the tripwire. A help ask stays the bundled read client's usage, above.
	paired := testTable("new")
	for verb, route := range map[string]string{"fab task show": "new", "fab task list": "new", "fab work list": "new"} {
		paired["routes"].(map[string]string)[verb] = route
	}
	paired["not_yet"] = map[string]any{"fab task": map[string]string{}, "fab work": map[string]string{}}
	_, fleet := plantPair(t, filepath.Join(bundle, "bin/fleetc"), paired)
	pairedFab := filepath.Join(filepath.Dir(fleet), "fab")
	for _, args := range [][]string{
		{"work", "claim", "lane"}, {"work", "clone", "repo", "dir"}, {"task", "close", "task/1"},
		{"task", "assign", "task/1", "synthetic-peer"}, {"task", "priorities"},
	} {
		out, stderr, code := run(pairedFab, args...)
		if !answeredNotYet(out, stderr, code, "fab "+args[0]) {
			t.Fatalf("not-yet leaf %q: code=%d out=%q err=%q", args, code, out, stderr)
		}
	}
	// A missing native help binary fails closed: the bare domain's help and a leaf routed new.
	for _, args := range [][]string{{"task", "--help"}, {"work", "list", "--help"}, {"task", "show", "-h"}} {
		out, stderr, code = run(pairedFab, args...)
		if code != exit126 || out != "" || !strings.Contains(stderr, "carries no "+fabcBinary) {
			t.Fatalf("missing help binary fell back %q: code=%d out=%q err=%q", args, code, out, stderr)
		}
	}
}
