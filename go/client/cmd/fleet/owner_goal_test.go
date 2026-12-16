package main

import (
	"errors"
	"os"
	"syscall"
	"testing"
	"time"
)

func TestOwnerCriteriaBodyRouting(t *testing.T) {
	for _, tc := range []struct {
		verb string
		args []string
		want bool
	}{
		{"fab goal", nil, false},
		{"fab goal", []string{"add", "timed", "--due", "1d"}, false},
		{"fab goal", []string{"revise", "goal/1", "--bar", ">=2"}, false},
		{"fab goal", []string{"add", "criteria", "--words-ref", "fixture/words"}, true},
		{"fab goal", []string{"add", "criteria", "--words-ref=fixture/words"}, true},
		{"fab goal", []string{"revise", "task/1"}, true},
		{"fab goal", []string{"revise", "task/1", "--criteria"}, true},
		{"fab goal", []string{"revise", "alpha/1"}, true},
		// A timed revise of a task row has no body: these spellings hung seats in read(0) for up to 33 h (2026-11-22).
		{"fab goal", []string{"revise", "task/12746", "--next", "land the fold"}, false},
		{"fab goal", []string{"revise", "task/12700", "--due", "2026-11-21T12:00:00Z"}, false},
		{"fab goal", []string{"show", "task/1"}, false},
		{"fleet decide", []string{"file", "card"}, true},
		{"fab dispatch", []string{"send", "seat", "lane"}, true},
	} {
		if got := ownerReadsBody(tc.verb, tc.args); got != tc.want {
			t.Errorf("%s %v: body=%v, want %v", tc.verb, tc.args, got, tc.want)
		}
	}
}

// openSilentStdin stands in for an agent harness's stdin: a socket whose far end stays open and sends nothing.
func openSilentStdin(t *testing.T) {
	t.Helper()
	fds, err := syscall.Socketpair(syscall.AF_UNIX, syscall.SOCK_STREAM, 0)
	if err != nil {
		t.Fatal(err)
	}
	near, far := os.NewFile(uintptr(fds[0]), "stdin"), os.NewFile(uintptr(fds[1]), "harness")
	saved, wait := os.Stdin, stdinBodyWait
	os.Stdin, stdinBodyWait = near, 150*time.Millisecond
	t.Cleanup(func() { os.Stdin, stdinBodyWait = saved, wait; far.Close(); near.Close() })
}

// Every implicit body read (owner verbs, chat post and meld) ends on an open, silent stdin with an error that says so.
func TestBodyReadsEndOnOpenSilentStdin(t *testing.T) {
	for name, read := range map[string]func() error{
		"owner": func() error { _, _, err := stdinBody(); return err },
		"chat":  func() error { _, _, err := chatBody(chatTransport{stdin: true}, "post"); return err },
	} {
		t.Run(name, func(t *testing.T) {
			openSilentStdin(t)
			done := make(chan error, 1)
			go func() { done <- read() }()
			select {
			case err := <-done:
				if !errors.Is(err, errStdinTimeout) {
					t.Fatalf("open silent stdin: err=%v, want %v", err, errStdinTimeout)
				}
			case <-time.After(2 * time.Second):
				t.Fatal("the body read blocked on an open stdin past its 150ms bound")
			}
		})
	}
}

// A piped body that ends still arrives whole.
func TestOwnerBodyReadsAClosedPipe(t *testing.T) {
	read, write, err := os.Pipe()
	if err != nil {
		t.Fatal(err)
	}
	defer read.Close()
	if _, err := write.WriteString("CRITERIA:\n- done :: proof\n"); err != nil {
		t.Fatal(err)
	}
	write.Close()
	saved := os.Stdin
	os.Stdin = read
	defer func() { os.Stdin = saved }()
	if body, given, err := stdinBody(); err != nil || !given || body != "CRITERIA:\n- done :: proof\n" {
		t.Fatalf("closed pipe: body=%q given=%v err=%v", body, given, err)
	}
}
