package main

import (
	"os/exec"
	"path/filepath"
	"reflect"
	"strings"
	"testing"
)

func TestNativeLandArgv(t *testing.T) {
	for _, args := range [][]string{{"--tip", "abc", "--json"}, {"log", "--limit", "3"}, {"--ref", "HEAD", "--repo", "x"}} {
		got, code := command(args)
		want := append([]string{"land", "land"}, args...)
		if code != 0 || !reflect.DeepEqual(got, want) {
			t.Fatalf("command(%q) = %q, %d; want %q", args, got, code, want)
		}
	}
}

func TestMissingSubcommandsDoNotReachFabc(t *testing.T) {
	for _, args := range [][]string{nil, {"task", "list"}, {"read"}, {"mr"}, {"show"}} {
		if argv, code := command(args); argv != nil || code != 1 {
			t.Fatalf("command(%q) = %q, %d", args, argv, code)
		}
	}
}

func TestCompiledHelpNeedsNoSiblingOrDaemon(t *testing.T) {
	binary := filepath.Join(t.TempDir(), "land")
	if out, err := exec.Command("go", "build", "-o", binary, ".").CombinedOutput(); err != nil {
		t.Fatalf("build: %v: %s", err, out)
	}
	cmd := exec.Command(binary, "--help")
	cmd.Env = []string{"PATH=/nonexistent"}
	out, err := cmd.CombinedOutput()
	if err != nil || !strings.Contains(string(out), "usage: fab land") || !strings.Contains(string(out), "--tip SHA") {
		t.Fatalf("compiled help: %v: %s", err, out)
	}
}

func TestHelpNeedsNoSiblingOrDaemon(t *testing.T) {
	for _, word := range []string{"--help", "-h", "help"} {
		if argv, code := command([]string{word}); argv != nil || code != 0 {
			t.Fatalf("help = %q, %d", argv, code)
		}
	}
}

// A help ask anywhere before `--` is answered here, before fabc-client is reached: `land log --help` read the ledger and
// `land status OP --help` asked fabd (naive test 11-06, the help-does-work class). A word after `--` is no help ask.
func TestEveryHelpShapeIsAnsweredBeforeTheClient(t *testing.T) {
	for _, argv := range [][]string{{"log", "--help"}, {"--tip", "abc", "--help"}, {"status", "op", "-h"}, {"--branches", "-h"}} {
		if got, code := command(argv); got != nil || code != 0 {
			t.Errorf("%q reached the client: %q, %d", argv, got, code)
		}
	}
	if got, _ := command([]string{"--tip", "abc", "--", "--help"}); got == nil {
		t.Fatal("a help word after -- was taken as a help ask")
	}
}
