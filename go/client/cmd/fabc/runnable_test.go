package main

import (
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"

	"github.com/akapug/fleet/client/internal/byname"
	"github.com/akapug/fleet/client/internal/fabd"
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

func TestAnEnvWordBeforeCargoRunsInTheFolderThatHoldsItsManifest(t *testing.T) {
	repo := byNameRepo(t)
	c := &canned{t: t, jobID: "job_env_word", project: "proj_env"}
	s := setupEnv(t, c.handle)
	said, code := captureStderr(t, []string{"test", "--repo", repo, "--detach", "--", "env", "FAB_WHOLE=1", "cargo", "test", "-p", "fleetd-tasks"})
	if code != 0 {
		t.Fatalf("exit %d, want 0: %s", code, said)
	}
	var sent []any
	for _, r := range s.Seen() {
		if r.Op == "job.submit" {
			sent, _ = r.Fields["argv"].([]any)
		}
	}
	if got := fmt.Sprint(sent); got != "[sh -c cd rust && env FAB_WHOLE=1 cargo test -p fleetd-tasks]" {
		t.Fatalf("sent %s, want the whole call in rust/ with its env words kept", got)
	}
	if !strings.Contains(said, "runs in rust/") {
		t.Errorf("said %q, want the start line to say it runs in rust/", said)
	}
	if strings.Contains(said, "REFUSED") || strings.Contains(said, "--manifest-path") {
		t.Errorf("said %q, want no refusal and no printed corrected line", said)
	}
	// The env words move the reading of the command only: a --manifest-path of its own is still read past them.
	if folder, why := wrongRoot(repo, "HEAD", strings.Fields("env FOO=bar cargo test --manifest-path Cargo.toml -p a")); folder != "" || !strings.Contains(why, "Cargo.toml") {
		t.Errorf("an env word hid the manifest: runs in %q, %q", folder, why)
	}
	// A rooted tree, with an env word: the root has its manifest, so the job goes at the root as today.
	rooted := t.TempDir()
	if err := os.WriteFile(filepath.Join(rooted, "Cargo.toml"), []byte("[workspace]\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	commitAll(t, rooted, []string{"init", "-q"})
	c2 := &canned{t: t, jobID: "job_rooted_env", project: "proj_env"}
	s2 := setupEnv(t, c2.handle)
	run([]string{"test", "--repo", rooted, "--quiet", "--detach", "--", "env", "FAB_WHOLE=1", "cargo", "test", "-p", "a"})
	var sentRooted []any
	for _, r := range s2.Seen() {
		if r.Op == "job.submit" {
			sentRooted, _ = r.Fields["argv"].([]any)
		}
	}
	if len(sentRooted) == 0 {
		t.Fatalf("a rooted tree sent no job")
	}
	if got := fmt.Sprint(sentRooted); strings.Contains(got, "cd ") {
		t.Fatalf("a rooted tree ran in a folder: %s", got)
	}
}

func TestAShellScriptCargoCommandRunsInTheFolderThatHoldsItsManifest(t *testing.T) {
	repo := byNameRepo(t)
	c := &canned{t: t, jobID: "job_script", project: "proj_env"}
	s := setupEnv(t, c.handle)
	said, code := captureStderr(t, []string{"test", "--repo", repo, "--detach", "--", "sh", "-c", "cargo test -p fleetd-infra --lib -- text::"})
	if code != 0 {
		t.Fatalf("exit %d, want 0: %s", code, said)
	}
	var sent []any
	for _, r := range s.Seen() {
		if r.Op == "job.submit" {
			sent, _ = r.Fields["argv"].([]any)
		}
	}
	if got := fmt.Sprint(sent); got != "[sh -c cd rust && sh -c 'cargo test -p fleetd-infra --lib -- text::']" {
		t.Fatalf("sent %s, want the whole call in rust/", got)
	}
	if !strings.Contains(said, "runs in rust/") {
		t.Errorf("said %q, want the start line to say it runs in rust/", said)
	}
	if strings.Contains(said, "REFUSED") {
		t.Errorf("said %q, want no refusal", said)
	}
	// A script that begins with cd is left alone: it names its own folder, and the job goes as typed.
	c2 := &canned{t: t, jobID: "job_script_cd", project: "proj_env"}
	s2 := setupEnv(t, c2.handle)
	run([]string{"test", "--repo", repo, "--quiet", "--detach", "--", "sh", "-c", "cd rust && cargo test -p a"})
	var sent2 []any
	for _, r := range s2.Seen() {
		if r.Op == "job.submit" {
			sent2, _ = r.Fields["argv"].([]any)
		}
	}
	if len(sent2) == 0 {
		t.Fatalf("a cd script sent no job")
	}
	if got := fmt.Sprint(sent2); strings.Contains(got, "cd rust && sh -c") {
		t.Fatalf("a cd script was redirected: %s", got)
	}
	// wrongRoot reads the script's first command; a script it cannot read is never refused.
	for _, command := range [][]string{{"sh", "-c", "cargo test -p a"}, {"bash", "-lc", "cargo test -p a"}, {"dash", "-ec", "cargo test"}} {
		if folder, why := wrongRoot(repo, "HEAD", command); folder != "rust" || why != "" {
			t.Errorf("%v: runs in %q, %q", command, folder, why)
		}
	}
	for _, command := range [][]string{{"sh", "-c", "cd rust && cargo test -p a"}, {"sh", "-c", "cargo test --manifest-path Cargo.toml -p a"}, {"sh", "-c", "true"}, {"sh", "-c", "cargo build"}, {"sh", "true"}} {
		if folder, why := wrongRoot(repo, "HEAD", command); folder != "" || why != "" {
			t.Errorf("%v: runs in %q, %q", command, folder, why)
		}
	}
	// A script with more than one command is not a plain call: each command may run in a different folder, and the
	// job goes out as typed.
	for _, command := range [][]string{{"sh", "-c", "cargo test -p a; cd .. && cargo test -p b"}, {"sh", "-c", "cargo test -p a && echo done"}} {
		if folder, why := wrongRoot(repo, "HEAD", command); folder != "" || why != "" {
			t.Errorf("%v: runs in %q, %q", command, folder, why)
		}
	}
	for _, command := range [][]string{{"sh", "-c", `cargo test "$@"`}, {"sh", "-c", `go test "$@"`, "_", "-C", "go/client", "./..."}, {"sh", "-c", "cargo test --manifest-path $MANIFEST -p a"}} {
		if folder, why := wrongRoot(repo, "HEAD", command); folder != "" || why != "" {
			t.Errorf("%v: runs in %q, %q", command, folder, why)
		}
	}
	// A script is never refused: a go test over a tree with no go.mod, or a cargo test over a tree with no or two
	// workspace folders, leaves the call as typed.
	for _, command := range [][]string{{"sh", "-c", "go test ./x"}} {
		if folder, why := wrongRoot(repo, "HEAD", command); folder != "" || why != "" {
			t.Errorf("%v: runs in %q, %q", command, folder, why)
		}
	}
	two := byNameRepo(t)
	if err := os.MkdirAll(filepath.Join(two, "other"), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(two, "other/Cargo.toml"), []byte("[workspace]\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	commitAll(t, two)
	for _, command := range [][]string{{"sh", "-c", "cargo test -p a"}, {"sh", "-c", "cargo test"}} {
		if folder, why := wrongRoot(two, "HEAD", command); folder != "" || why != "" {
			t.Errorf("two workspaces, script: %v runs in %q, %q", command, folder, why)
		}
	}
	// The plain call is still refused over two workspaces: the keep is for the script form only.
	if _, why := wrongRoot(two, "HEAD", strings.Fields("cargo test")); why == "" {
		t.Errorf("plain cargo test over two workspaces: no refusal")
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

func TestAToolOnlyTheNodeHasIsSent(t *testing.T) {
	repo := byNameRepo(t)
	git, err := exec.LookPath("git")
	if err != nil {
		t.Fatal(err)
	}
	bin := t.TempDir()
	if err := os.Symlink(git, filepath.Join(bin, "git")); err != nil {
		t.Fatal(err)
	}
	t.Setenv("PATH", bin)
	if got := unrunnable(repo, "HEAD", []string{"cargo", "test"}); got != "" {
		t.Errorf("cargo: %q", got)
	}
	if got := unrunnable(repo, "HEAD", []string{"suite"}); got == "" {
		t.Error("a word that is no tool is still refused")
	}
}

func TestCommitBeforeSeparatorSendsNoJob(t *testing.T) {
	repo := makeGitRepo(t)
	c := &canned{t: t, jobID: "job_head", project: "proj_env"}
	s := setupEnv(t, c.handle)
	said, code := captureStderr(t, []string{"test", "--repo", repo, "--quiet", "--detach", "--", "HEAD", "--", "bash", "-c", "true"})
	if code != fabd.ExitRefused {
		t.Fatalf("exit = %d, want %d: %s", code, fabd.ExitRefused, said)
	}
	if !strings.Contains(said, "--ref HEAD") || !strings.Contains(said, "fab test --ref HEAD -- bash -c true") {
		t.Fatalf("said %q, want the corrected line with --ref HEAD", said)
	}
	// A word holding a blank is quoted, so copying the printed line runs it as one argument, not several.
	if got := byname.CommitAsProgram([]string{"HEAD", "--", "bash", "-c", "cd rust && cargo test"}); !strings.Contains(got, `'cd rust && cargo test'`) {
		t.Errorf("a blank-holding word was not quoted: %q", got)
	}
	for _, r := range s.Seen() {
		if r.Op == "job.submit" {
			t.Fatalf("a job was sent: %v", r.Fields)
		}
	}
	// "HEAD http://x" with no `--` is no commit before a separator: it passes, as today.
	if got := byname.CommitAsProgram([]string{"HEAD", "http://x"}); got != "" {
		t.Errorf("HEAD http://x refused: %q", got)
	}
	// A commit name before `--` other than HEAD is refused too; origin/... as well.
	for _, words := range [][]string{{"ORIG_HEAD", "--", "true"}, {"FETCH_HEAD", "--", "true"}, {"origin/main", "--", "true"}} {
		if got := byname.CommitAsProgram(words); !strings.Contains(got, "--ref") {
			t.Errorf("%v: %q, want the --ref line", words, got)
		}
	}
	// No second word `--`, or no second word at all: as today.
	for _, words := range [][]string{{"HEAD"}, {"HEAD", "bash", "-c", "true"}, {"bash", "--", "true"}} {
		if got := byname.CommitAsProgram(words); got != "" {
			t.Errorf("%v refused: %q", words, got)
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
