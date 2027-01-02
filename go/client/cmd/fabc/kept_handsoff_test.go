package main

import (
	"os"
	"os/exec"
	"path/filepath"
	"slices"
	"strings"
	"testing"
)

// Every case here runs the real binary, so the answer is the one a seat's `fab` gets.
func TestTheFlagTheKeptClientServesReachesTheKeptClient(t *testing.T) {
	client := keptClient(t)
	for _, words := range [][]string{
		{"test", "--patch", "p.diff", "--", "true"},
		{"test", "--again", "job_ab", "--", "true"},
		{"test", "--steps", "3", "--", "true"},
		{"test", "--only", "x", "--", "true"},
		{"test", "--hub-port", "7433", "--", "true"},
		{"test", "--min-core-speed", "1", "--", "true"},
		{"test", "--input", "d", "--input-follow-outside", "--", "true"},
		{"test", "--repo-id", "prj_00", "--", "true"},
		{"build", "--repo-id", "prj_00", "--", "true"},
		{"run", "--work-kind", "quick", "--", "true"},
		{"job", "log", "job_ab", "--offset", "0", "--follow"},
	} {
		// The child's -test.run names the child arm, never this test: a test binary that ran this test started another
		// of itself, and the process bound stopped it at 16,384 processes and 22 GB.
		cmd := exec.Command(client, "-test.run=^TestHandsoffChildArm$", "-test.v", "-test.timeout=60s",
			strings.Join(words, " "))
		cmd.Env = append(os.Environ(), "KEPT_HANDSOFF_CHILD="+strings.Join(words, " "))
		out, _ := cmd.CombinedOutput()
		text := string(out)
		if cmd.ProcessState.ExitCode() == 0 {
			t.Errorf("fab %v: exit 0; the call must not run here (no fabd in this estate)", words)
		}
		// The old answers: an unknown flag from this parser, a refusal naming a launcher no release holds, or a path
		// that is not there. Each of these now reaches the package, which answers or refuses by its own name.
		for _, gone := range []string{"unknown flag", "unknown argument", "is handled by this release's bin/fabc", "no such file or directory"} {
			if strings.Contains(text, gone) {
				t.Errorf("fab %v: %q in %q", words, gone, text)
			}
		}
	}
}

// TestAPlainComputeCallStaysInItsOwnParser: the hand-off takes only the words cmdTest does not own. A line of flags
// this parser serves still runs here, and a help ask is never handed on: the page a reader came for is its own.
func TestAPlainComputeCallStaysInItsOwnParser(t *testing.T) {
	for _, words := range [][]string{
		{"test", "--isolated-network", "none", "--", "true"},
		{"test", "--artifact", "a", "--", "true"},
		{"test", "--input", "d", "--", "true"},
		{"test", "--isolated-toolchain", "warm-rust-v1", "--", "true"},
		{"test", "--secret", "s", "--", "true"},
	} {
		if !keptCall(words[0], words[1:]) {
			continue // served here, as before
		}
		t.Errorf("fab %v: handed to the linked client; this parser serves it", words)
	}
	if keptHandsOff("test", []string{"--help"}) || keptHandsOff("test", []string{"help"}) {
		t.Error("a help ask was handed on; the page belongs to this parser")
	}
	for _, verb := range []string{"status", "capacity", "kill", "nodes", "whoami", "tail"} {
		if keptHandsOff(verb, nil) {
			t.Errorf("fab %s: handed on with no words", verb)
		}
	}
	// A word after "--" is the job's own command and is never parsed here.
	if keptCall("test", []string{"--", "cargo", "test", "--patch", "p.diff"}) {
		t.Error("--patch after -- is the job's own; it does not hand a call off")
	}
}

// keptClient is this test binary standing where a release's bin/fabc-client stands: a release carries no other fab
// client, and the hand-off must not look for one.
func keptClient(t *testing.T) string {
	t.Helper()
	self, err := os.Executable()
	if err != nil {
		t.Fatal(err)
	}
	raw, err := os.ReadFile(self)
	if err != nil {
		t.Fatal(err)
	}
	bin := filepath.Join(t.TempDir(), "bin")
	if err := os.MkdirAll(bin, 0o755); err != nil {
		t.Fatal(err)
	}
	client := filepath.Join(bin, "fabc-client")
	if err := os.WriteFile(client, raw, 0o755); err != nil {
		t.Fatal(err)
	}
	return client
}

// screenRepo is a checkout holding a Go folder with no go.mod of its own, and a patch that applies to its HEAD.
func screenRepo(t *testing.T) (repo string, diff []byte) {
	t.Helper()
	repo = makeGitRepo(t)
	write := func(name, text string) {
		t.Helper()
		file := filepath.Join(repo, name)
		if err := os.MkdirAll(filepath.Dir(file), 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(file, []byte(text), 0o644); err != nil {
			t.Fatal(err)
		}
	}
	write("services/gopkg/plain.go", "package gopkg\n")
	write("services/gopkg/plain_test.go", "package gopkg\n\nimport \"testing\"\n\nfunc TestPlain(t *testing.T) {}\n")
	commitAll(t, repo)
	if err := os.WriteFile(filepath.Join(repo, "f.txt"), []byte("y\n"), 0o600); err != nil {
		t.Fatal(err)
	}
	out, err := exec.Command("git", "-C", repo, "diff", "--", "f.txt").Output()
	if err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(repo, "f.txt"), []byte("x\n"), 0o600); err != nil {
		t.Fatal(err)
	}
	return repo, out
}

func TestTheHandOffRefusesTheFolderThePlainFormRefuses(t *testing.T) {
	repo, diff := screenRepo(t)
	patch := filepath.Join(t.TempDir(), "p.diff")
	if err := os.WriteFile(patch, diff, 0o600); err != nil {
		t.Fatal(err)
	}
	for _, tc := range []struct {
		name string
		flag []string
	}{
		{"a --patch file", []string{"--patch", patch}},
		{"a --steps snapshot", []string{"--steps", "3"}},
	} {
		t.Run(tc.name, func(t *testing.T) {
			argv := append([]string{"test", "--repo", repo}, tc.flag...)
			said, code := captureStderr(t, append(argv, "--", "services/gopkg"))
			if code == 0 {
				t.Fatalf("the folder was spent: exit 0\n%s", said)
			}
			if !strings.Contains(said, "is a folder of the repository and not a program") ||
				!strings.Contains(said, "go test ./services/gopkg/...") {
				t.Fatalf("the refusal is not the plain form's: %s", said)
			}
		})
	}
	// A program of PATH still passes the screen to the client.
	said, _ := captureStderr(t, []string{"test", "--repo", repo, "--patch", patch, "--", "bash", "-c", "true"})
	if strings.Contains(said, "folder of the repository") {
		t.Fatalf("a program was refused as a folder: %s", said)
	}
}

// A `--patch -` is read once here for the screen; the argv the client is handed names a file holding the same bytes,
// so the client reads them again.
func TestKeptScreenReadsAPatchOnStandardInput(t *testing.T) {
	repo, diff := screenRepo(t)
	old := os.Stdin
	r, w, err := os.Pipe()
	if err != nil {
		t.Fatal(err)
	}
	if _, err := w.Write(diff); err != nil {
		t.Fatal(err)
	}
	if err := w.Close(); err != nil {
		t.Fatal(err)
	}
	os.Stdin = r
	defer func() { os.Stdin = old }()
	runArgv, restore, why := keptScreen("TEST", []string{"--repo", repo, "--patch", "-", "--", "services/gopkg"})
	if restore != nil {
		defer restore()
	}
	if !strings.Contains(why, "go test ./services/gopkg/...") {
		t.Fatalf("the patch on stdin was not read for the screen: %q", why)
	}
	i := slices.Index(runArgv, "--patch")
	if i < 0 || i+1 >= len(runArgv) || runArgv[i+1] == "-" {
		t.Fatalf("the argv still names stdin: %q", runArgv)
	}
	got, err := os.ReadFile(runArgv[i+1])
	if err != nil || string(got) != string(diff) {
		t.Fatalf("the staged patch is not the stdin bytes: %v", err)
	}
	if restore == nil {
		t.Fatal("no restore for the staged patch")
	}
}

// A follow starts its own binary with two arguments: wait-carrier SOCKET. Empty stdin
// makes the carrier identify itself without opening a socket. A generic refusal is not enough.
func TestThisClientAnswersTheWaitCarrierWord(t *testing.T) {
	client := keptClient(t)
	// Select only the child arm: running this test as the child would copy itself recursively.
	cmd := exec.Command(client, "-test.run=^TestHandsoffChildArm$", "-test.timeout=60s")
	cmd.Env = append(os.Environ(), "KEPT_HANDSOFF_CHILD=wait-carrier unused.sock")
	out, err := cmd.CombinedOutput()
	const want = "fab: a wait carrier needs its project and door on stdin\n"
	if cmd.ProcessState == nil || cmd.ProcessState.ExitCode() != 2 || string(out) != want {
		t.Fatalf("wait-carrier: got %v, %q; want exit 2, %q", err, out, want)
	}
}

// TestHandsoffChildArm is the child the tests above start: the binary under test is the test program itself, so
// the child arm has to be a test name that is not the test asking. Its own -test.run is that name, so it runs run()
// and exits; it never runs the test that started it. Nothing here starts anything else.
func TestHandsoffChildArm(t *testing.T) {
	if os.Getenv("KEPT_HANDSOFF_CHILD") == "" {
		t.Skip("not the child")
	}
	os.Exit(run(strings.Fields(os.Getenv("KEPT_HANDSOFF_CHILD"))))
}
