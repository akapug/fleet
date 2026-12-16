package main

import (
	"bytes"
	"context"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"
	"time"
)

func TestOwnerDispatchBodyRouting(t *testing.T) {
	for _, tc := range []struct {
		args []string
		want bool
	}{
		{[]string{"send", "seat", "lane"}, true},
		{[]string{"add", "seat", "lane"}, true},
		{[]string{"send", "seat", "lane", "inline ask"}, false},
		{[]string{"add", "seat", "lane", "inline ask"}, false},
		{[]string{"send", "seat", "lane", ""}, true},
		{[]string{"send", "seat", "lane", " "}, false},
		{[]string{"send", "seat", "lane", "--ref", "tip", "--kind", "build", "--new-work", "--repo", "/repo", "--task", "task/1", "--deadline-s", "60"}, true},
		{[]string{"send", "seat", "lane", "--unit", "task/1:op"}, true},
		{[]string{"send", "seat", "lane", "inline ask", "--unit", "task/1:op"}, false},
		{[]string{"send", "seat", "lane", "--unit"}, false},
		{[]string{"send", "seat", "lane", "--", "--unit", "task/1:op"}, false},
		{[]string{"send", "seat", "lane", "inline ask", "--ref", "tip", "--kind", "build", "--new-work"}, false},
		{[]string{"send", "--ref", "tip", "seat", "--kind", "build", "lane", "inline ask", "--repo", "/repo"}, false},
		{[]string{"send", "--supersedes", "row", "seat", "lane"}, true},
		{[]string{"send", "seat", "lane", "--", "--literal", "ask"}, false},
		{[]string{"send", "seat", "lane", "--", "--ref", "tip"}, false},
		{[]string{"send", "seat", "lane", "--"}, true},
		{[]string{"send", "--help"}, false},
		{[]string{"send", "seat"}, false},
		{[]string{"send", "seat", "lane", "--ref"}, false},
		{[]string{"send", "seat", "lane", "--unknown"}, false},
		{[]string{"list", "--json"}, false},
	} {
		if got := ownerReadsBody("fab dispatch", tc.args); got != tc.want {
			t.Errorf("%v: body=%v, want %v", tc.args, got, tc.want)
		}
	}
}

func TestOwnerDispatchBodyForwarding(t *testing.T) {
	for _, verb := range []string{"send", "add"} {
		for _, inline := range []bool{false, true} {
			t.Run(verb+"/inline="+map[bool]string{false: "false", true: "true"}[inline], func(t *testing.T) {
				root := t.TempDir()
				key := seatKey(t, root)
				socket, requests, stop := fakeCliRun(t, root)
				defer stop()
				words := []string{verb, "seat", "lane", "--ref", strings.Repeat("a", 40), "--kind", "build", "--new-work"}
				if inline {
					words = append(words, "inline ask")
				}
				args := append([]string{"owner", "--sock", socket, "--key-file", key, "fab", "dispatch"}, words...)
				out, stderr, rc := runCLI(t, "pipe ask\n", args...)
				if rc != 0 || out != "synthetic\n" || stderr != "" {
					t.Fatalf("owner.run: rc=%d out=%q err=%q", rc, out, stderr)
				}
				select {
				case req := <-requests:
					if req["op"] != "owner.run" || req["verb"] != "fab dispatch" {
						t.Fatalf("wrong owner request: %v", req)
					}
					body, present := req["body"]
					if inline && present || !inline && body != "pipe ask\n" {
						t.Fatalf("inline=%v: body=%q present=%v", inline, body, present)
					}
					got, _ := req["args"].([]any)
					if len(got) != len(words) {
						t.Fatalf("forwarded args: %v, want %v", got, words)
					}
					for i, word := range words {
						if got[i] != word {
							t.Fatalf("forwarded arg %d: %v, want %q", i, got[i], word)
						}
					}
				default:
					t.Fatal("owner.run received no request")
				}
			})
		}
	}
}

func TestOwnerDispatchInlineAskDoesNotWaitForPipeEOF(t *testing.T) {
	read, write, err := os.Pipe()
	if err != nil {
		t.Fatal(err)
	}
	defer read.Close()
	defer write.Close() // No bytes and no EOF until after the command has answered.
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	root := t.TempDir()
	args := []string{"-test.run=TestHelperProcess", "--", "owner", "--sock", filepath.Join(root, "absent.sock"),
		"--key-file", filepath.Join(root, "absent-key.json"), "--timeout", "500", "fab", "dispatch",
		"send", "seat", "lane", "inline ask", "--ref", strings.Repeat("a", 40), "--kind", "build", "--new-work"}
	cmd := exec.CommandContext(ctx, os.Args[0], args...)
	cmd.Env = append(os.Environ(), "FLEETC_HELPER=1")
	cmd.Stdin = read
	var stderr bytes.Buffer
	cmd.Stderr = &stderr
	err = cmd.Run()
	if ctx.Err() != nil {
		t.Fatalf("inline ask waited for unused stdin instead of reaching the socket: %s", stderr.String())
	}
	if exit, ok := err.(*exec.ExitError); !ok || exit.ExitCode() != 2 || !strings.Contains(stderr.String(), "fab dispatch:") {
		t.Fatalf("want owner transport refusal, got %v: %s", err, stderr.String())
	}
}
