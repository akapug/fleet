package main

import (
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"
)

// byNameRepo is one workspace one folder down, a go module beside it, and a test to name.
func byNameRepo(t *testing.T) string {
	t.Helper()
	repo := t.TempDir()
	for name, body := range map[string]string{
		"rust/Cargo.toml":          "[workspace]\nmembers = [\"crates/a\"]\n",
		"rust/crates/a/Cargo.toml": "[package]\nname = \"a\"\n",
		"checks/go.mod":            "module checks\n\ngo 1.22\n",
	} {
		full := filepath.Join(repo, name)
		if err := os.MkdirAll(filepath.Dir(full), 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(full, []byte(body), 0o755); err != nil {
			t.Fatal(err)
		}
	}
	commitAll(t, repo, []string{"init", "-q"})
	return repo
}

func commitAll(t *testing.T, repo string, first ...[]string) {
	t.Helper()
	for _, args := range append(first, []string{"add", "."}, []string{"-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "t"}) {
		cmd := exec.Command("git", append([]string{"-C", repo}, args...)...)
		cmd.Env = append(os.Environ(), "GIT_CONFIG_GLOBAL=/dev/null")
		if out, err := cmd.CombinedOutput(); err != nil {
			t.Fatalf("git %v: %v %s", args, err, out)
		}
	}
}

func TestBareRunnerAtARootWithNothingToBuildSendsNoJob(t *testing.T) {
	repo := byNameRepo(t)
	for _, tc := range []struct {
		command string
		refused bool
	}{
		// the one workspace one folder down is chosen, so these go out (below).
		{"cargo test -p a", false},
		{"go test ./checks", true},
		{"cargo test --manifest-path rust/Cargo.toml -p a", false},
		{"go test x_test.go", false},
		{"sh -c true", false},
		{"cargo test --manifest-path Cargo.toml -p a", true},
		{"cargo test --manifest-path=Cargo.toml -p a", true},
		{"cargo test --manifest-path rust/Cargo.toml --manifest-path Cargo.toml", false},
	} {
		if _, got := wrongRoot(repo, "HEAD", strings.Fields(tc.command)); (got != "") != tc.refused {
			t.Errorf("%s: %q", tc.command, got)
		}
	}
	for command, want := range map[string]string{
		"cargo test -p a": "rust", "cargo check": "rust", "cargo clippy --all-targets": "rust",
		"cargo build": "", "cargo test --manifest-path rust/Cargo.toml": "", "go test ./checks": "",
	} {
		if folder, _ := wrongRoot(repo, "HEAD", strings.Fields(command)); folder != want {
			t.Errorf("%s: runs in %q, want %q", command, folder, want)
		}
	}
	add := func(name, body string) {
		t.Helper()
		full := filepath.Join(repo, name)
		if err := os.MkdirAll(filepath.Dir(full), 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(full, []byte(body), 0o644); err != nil {
			t.Fatal(err)
		}
		commitAll(t, repo)
	}
	// A loose package beside the workspace is no second workspace.
	add("loose/Cargo.toml", "[package]\nname = \"loose\"\n")
	if folder, why := wrongRoot(repo, "HEAD", strings.Fields("cargo test")); folder != "rust" {
		t.Errorf("a loose package: runs in %q, %q", folder, why)
	}
	add("other/Cargo.toml", "[workspace]\n")
	if folder, why := wrongRoot(repo, "HEAD", strings.Fields("cargo test")); folder != "" || !strings.Contains(why, "other/, rust/") {
		t.Errorf("two workspaces: runs in %q, %q", folder, why)
	}
}

// A bare cargo test over a tree whose one manifest is one folder down was refused, from the root and from inside that
// folder alike (both resolve to the checkout's root). The job sent now runs there.
func TestACargoCommandRunsInTheFolderThatHoldsItsManifest(t *testing.T) {
	repo := byNameRepo(t)
	for _, from := range []string{repo, filepath.Join(repo, "rust")} {
		c := &canned{t: t, jobID: "job_folder", project: "proj_env"}
		s := setupEnv(t, func(op string, fields map[string]any) map[string]any { return c.handle(op, fields) })
		code := run([]string{"test", "--repo", from, "--quiet", "--detach", "--", "cargo", "test", "-p", "a"})
		var sent []any
		for _, r := range s.Seen() {
			if r.Op == "job.submit" {
				sent, _ = r.Fields["argv"].([]any)
			}
		}
		if got := fmt.Sprint(sent); code != 0 || got != "[sh -c cd rust && cargo test -p a]" {
			t.Errorf("--repo %s: exit %d, sent %s", from, code, got)
		}
	}
}

func TestUnrunnableFirstWordSendsNoJob(t *testing.T) {
	repo := byNameRepo(t)
	for _, tc := range []struct {
		command string
		words   []string
		refused bool
	}{
		{"--test suite -- a_row_is_refused", nil, true},
		{"-- suite", nil, true},
		{"sh -c true", nil, false},
		{"./run.sh", nil, false},
		{"/usr/bin/env true", nil, false},
		{"cd rust && cargo test -p x", []string{"cd rust && cargo test -p x"}, true},
		{"sh -c 'cd rust && cargo test -p x'", nil, false},
	} {
		words := tc.words
		if words == nil {
			words = strings.Fields(tc.command)
		}
		if got := unrunnable(repo, "HEAD", words); (got != "") != tc.refused {
			t.Errorf("%s: %q", tc.command, got)
		}
	}
}

func TestARefusalNamesTheTestInAReadyLine(t *testing.T) {
	repo := byNameRepo(t)
	if got := unrunnable(repo, "HEAD", []string{"cd rust && cargo test -p X"}); !strings.Contains(got, "fab test -- sh -c") || strings.Contains(got, "fab test cd rust") {
		t.Errorf("a blank-holding command line must name the shell form: %q", got)
	}
	if err := os.MkdirAll(filepath.Join(repo, "rust/crates/a/src"), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(repo, "rust/crates/a/src/lib.rs"), []byte("#[test]\nfn a_row_is_refused() {}\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	commitAll(t, repo)
	const ready = "fab test a_row_is_refused"
	for _, command := range []string{"--test suite -- a_row_is_refused", "a_row_is_refused"} {
		if got := unrunnable(repo, "HEAD", strings.Fields(command)); !strings.Contains(got, ready) {
			t.Errorf("%s: no ready line %q in %q", command, ready, got)
		}
	}
	for _, command := range []string{"--test nope", "nope-tool -p nope --noEmit"} {
		if got := unrunnable(repo, "HEAD", strings.Fields(command)); strings.Contains(got, "fab test nope") || !strings.Contains(got, byName) {
			t.Errorf("%s: named a test that is not in the tree: %q", command, got)
		}
	}
	command := "cargo test --manifest-path Cargo.toml -p x a_row_is_refused"
	if _, got := wrongRoot(repo, "HEAD", strings.Fields(command)); !strings.Contains(got, ready) {
		t.Errorf("%s: no ready line %q in %q", command, ready, got)
	}
}
