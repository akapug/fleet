package main

import (
	"io"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

// withStdinFile runs f with os.Stdin reading the given file, capturing what stdinNote writes on stderr.
func withStdinFile(t *testing.T, stdin *os.File, note func()) string {
	t.Helper()
	origIn, origErr := os.Stdin, os.Stderr
	os.Stdin = stdin
	r, w, _ := os.Pipe()
	os.Stderr = w
	note()
	_ = w.Close()
	raw, _ := io.ReadAll(r)
	_ = r.Close()
	os.Stdin, os.Stderr = origIn, origErr
	return string(raw)
}

func TestStdinNoteSaysSoWhenStdinCarriesInputTheJobWillNotSee(t *testing.T) {
	const want = "the input on stdin does NOT go with the job (its stdin is empty): put it into a file of the checkout, or into the command with -c"

	// A regular file with bytes: the line is printed.
	path := filepath.Join(t.TempDir(), "heredoc")
	if err := os.WriteFile(path, []byte("first\nsecond\n"), 0o600); err != nil {
		t.Fatal(err)
	}
	f, err := os.Open(path)
	if err != nil {
		t.Fatal(err)
	}
	defer f.Close()
	got := withStdinFile(t, f, stdinNote)
	if !strings.Contains(got, want) {
		t.Fatalf("regular file with bytes: stderr=%q, want it to contain %q", got, want)
	}

	// /dev/null: silent.
	devNull, err := os.Open(os.DevNull)
	if err != nil {
		t.Fatal(err)
	}
	defer devNull.Close()
	if got := withStdinFile(t, devNull, stdinNote); got != "" {
		t.Fatalf("/dev/null: stderr=%q, want nothing", got)
	}

	// An open empty pipe: silent (no wait, no bytes).
	r, w, err := os.Pipe()
	if err != nil {
		t.Fatal(err)
	}
	defer r.Close()
	defer w.Close()
	if got := withStdinFile(t, r, stdinNote); got != "" {
		t.Fatalf("open empty pipe: stderr=%q, want nothing", got)
	}
}

// The note is printed through the live `fab test` path (cmdTestObserved), not only by the unit: a regular file on
// stdin gives the line, and the job is still submitted.
func TestStdinNoteIsPrintedByTheLiveFabTestPath(t *testing.T) {
	t.Setenv("FABD_SOCKET", "")
	t.Setenv("FABD_CLIENT_ROOT", "")
	t.Setenv("FAB_HOME", t.TempDir())
	repo := makeGitRepo(t)
	c := &canned{t: t, jobID: "job_stdin", project: "proj_env"}
	setupEnv(t, c.handle)

	path := filepath.Join(t.TempDir(), "heredoc")
	if err := os.WriteFile(path, []byte("echo first\n"), 0o600); err != nil {
		t.Fatal(err)
	}
	f, err := os.Open(path)
	if err != nil {
		t.Fatal(err)
	}
	defer f.Close()
	orig := os.Stdin
	os.Stdin = f
	defer func() { os.Stdin = orig }()

	said, code := captureStderr(t, []string{"test", "--repo", repo, "--quiet", "--detach", "--no-supersede", "--", "true"})
	const want = "the input on stdin does NOT go with the job (its stdin is empty): put it into a file of the checkout, or into the command with -c"
	if !strings.Contains(said, want) {
		t.Fatalf("live fab test with a file on stdin: exit=%d stderr=%q, want %q", code, said, want)
	}
}
