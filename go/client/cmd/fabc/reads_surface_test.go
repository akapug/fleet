package main

import (
	"bytes"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"
)

func TestCompiledReadHelpAndNativeTaskMutation(t *testing.T) {
	binary := filepath.Join(t.TempDir(), "fabc")
	if out, err := exec.Command("go", "build", "-o", binary, ".").CombinedOutput(); err != nil {
		t.Fatalf("build: %v: %s", err, out)
	}
	run := func(args ...string) (string, string, int) {
		t.Helper()
		cmd := exec.Command(binary, args...)
		// No key, gateway, old program or usable socket. Local help and the
		// unsupported-verb refusal must happen before transport discovery.
		cmd.Env = []string{"PATH=/nonexistent", "HOME=" + t.TempDir()}
		var stdout, stderr bytes.Buffer
		cmd.Stdout, cmd.Stderr = &stdout, &stderr
		err := cmd.Run()
		code := 0
		if exit, ok := err.(*exec.ExitError); ok {
			code = exit.ExitCode()
		} else if err != nil {
			t.Fatal(err)
		}
		return stdout.String(), stderr.String(), code
	}
	for _, domain := range []string{"task", "work"} {
		for _, word := range []string{"--help", "-h", "help"} {
			out, stderr, code := run(domain, word)
			if code != 0 || stderr != "" || !strings.Contains(out, "usage: fab "+domain) {
				t.Fatalf("%s %s: code=%d out=%q err=%q", domain, word, code, out, stderr)
			}
			if domain == "task" && (!strings.Contains(out, "handoff ID SEAT") || !strings.Contains(out, "fleet step task/N") || strings.Contains(out, "fab/tasks.py")) {
				t.Fatalf("task help does not name the served verbs and how a task enters the record: %q", out)
			}
		}
	}
	for _, verb := range []string{"assign", "observed-typo"} {
		out, stderr, code := run("task", verb, "task/1", "synthetic-peer")
		if code == 0 || out != "" || !strings.Contains(stderr, "not served by this client") ||
			!strings.Contains(stderr, "nothing was changed") || strings.Contains(stderr, "no seat key") {
			t.Fatalf("deferred %s: code=%d out=%q err=%q", verb, code, out, stderr)
		}
	}
	for _, verb := range []string{"list", "handoff", "add", "comment", "close", "observed"} {
		out, stderr, code := run("task", verb)
		if code == 0 || out != "" || !strings.Contains(stderr, "no seat key") {
			t.Fatalf("task %s bypassed authentication: code=%d out=%q err=%q", verb, code, out, stderr)
		}
	}
}

// Native and unserved task verbs never hand a refusal to another `fab` on PATH.
func TestTaskVerbsNeverExecAnotherFab(t *testing.T) {
	binary := filepath.Join(t.TempDir(), "fabc")
	if out, err := exec.Command("go", "build", "-o", binary, ".").CombinedOutput(); err != nil {
		t.Fatalf("build: %v: %s", err, out)
	}
	dir := t.TempDir()
	other := filepath.Join(dir, "fab")
	if err := os.WriteFile(other, []byte("#!/bin/sh\necho \"other-fab $*\"\n"), 0o755); err != nil {
		t.Fatal(err)
	}
	for _, args := range [][]string{{"task", "assign", "emb/1", "peer"}, {"task", "close", "emb/1", "checked"}, {"task", "observed", "emb/1", "--evidence", "check showed 1"}} {
		cmd := exec.Command(binary, args...)
		cmd.Env = []string{"PATH=" + dir + ":/usr/bin:/bin", "HOME=" + t.TempDir()}
		out, err := cmd.CombinedOutput()
		if err == nil || strings.Contains(string(out), "other-fab") {
			t.Fatalf("%s reached another fab: err=%v out=%q", args[1], err, out)
		}
	}
}
