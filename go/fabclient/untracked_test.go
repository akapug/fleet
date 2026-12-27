package fabclient

import (
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"
)

func TestAnUntrackedSecretStaysAndTheRestIsNamed(t *testing.T) {
	repo, home := t.TempDir(), t.TempDir()
	t.Setenv("FLEET_HOME", home)
	t.Setenv("FAB_NEVER_TRACK_LOCAL", filepath.Join(home, "never.txt"))
	run := func(args ...string) string {
		t.Helper()
		cmd := exec.Command("git", append([]string{"-C", repo, "-c", "user.name=t", "-c", "user.email=t@example.invalid"}, args...)...)
		cmd.Env = append(os.Environ(), "GIT_CONFIG_GLOBAL=/dev/null")
		out, err := cmd.CombinedOutput()
		if err != nil {
			t.Fatalf("git %v: %v\n%s", args, err, out)
		}
		return strings.TrimSpace(string(out))
	}
	put := func(path, body string) {
		t.Helper()
		if err := os.MkdirAll(filepath.Dir(path), 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(path, []byte(body), 0o644); err != nil {
			t.Fatal(err)
		}
	}
	put(filepath.Join(home, "never.txt"), "# private\n/mine/\n")
	run("init", "-q")
	put(filepath.Join(repo, "tracked.key"), "a fixture\n")
	put(filepath.Join(repo, ".gitignore"), "ignored.txt\n")
	run("add", ".")
	run("commit", "-q", "-m", "one")
	put(filepath.Join(repo, "tracked.key"), "a fixture, edited\n")
	for _, name := range []string{".env", " .env", "prod.env", "deploy/id_ed25519", "api.KEY", "mine/notes.txt", "ignored.txt", "new file.txt", "src/token.go"} {
		put(filepath.Join(repo, name), "body of "+name)
	}
	send := func(named ...string) (string, string, error) {
		var said []string
		// From a folder below the top, as a seat runs it.
		tip, _, err := Snapshot(filepath.Join(repo, "src"), Sending{Named: named, Say: func(line string) { said = append(said, line) }})
		if err != nil {
			return "", strings.Join(said, "\n"), err
		}
		return "\n" + run("ls-tree", "-r", "--name-only", "-z", tip) + "\n", strings.Join(said, "\n"), nil
	}
	sent, said, err := send()
	if err != nil {
		t.Fatal(err)
	}
	for _, name := range []string{".env", "prod.env", "id_ed25519", "api.KEY", "mine/", "ignored.txt"} {
		if strings.Contains(sent, name) {
			t.Errorf("%s was sent: %q", name, sent)
		}
	}
	for _, name := range []string{"tracked.key", "new file.txt", "src/token.go"} {
		if !strings.Contains(sent, name) {
			t.Errorf("%s was not sent: %q", name, sent)
		}
	}
	if want := "not tracked by git, goes along: 2 files: new file.txt, src/token.go\n" +
		"not tracked by git, STAYS HERE (a secret by its name, or on the never-track list): 6 files:  .env, .env, api.KEY, deploy/id_ed25519, mine/notes.txt and 1 more (to send one: --send FILE)\n" +
		"this is not commit " + strings.TrimSpace(run("rev-parse", "HEAD"))[:12] + " alone: it runs with 3 uncommitted files"; said != want {
		t.Errorf("said %q\nwant %q", said, want)
	}
	if strings.Contains(said, "body of") {
		t.Errorf("a file's content was said: %q", said)
	}
	if sent, _, err = send("api.KEY"); err != nil || !strings.Contains(sent, "api.KEY") || strings.Contains(sent, ".env") {
		t.Errorf("--send api.KEY sent %q, %v", sent, err)
	}
	if _, _, err = send("ignored.txt"); err == nil {
		t.Error("--send of a file that does not go was taken without a word")
	}
	// The fleet home is never sent, and one inside the repository stays.
	t.Setenv("FLEET_HOME", filepath.Join(repo, "deploy"))
	put(filepath.Join(repo, "deploy", "seats.json"), "{}")
	if sent, _, err = send(); err != nil || strings.Contains(sent, "seats.json") {
		t.Errorf("a fleet home inside the repository: sent %q, %v", sent, err)
	}
	t.Setenv("FLEET_HOME", repo)
	if _, _, err = send(); err == nil || !strings.Contains(err.Error(), "REFUSED") || !strings.Contains(err.Error(), "--repo DIR") {
		t.Errorf("the fleet home was not refused: %v", err)
	}
	if err = RefuseFleetHome(home); err != nil {
		t.Errorf("another folder was refused: %v", err)
	}
}

func TestRefuseFleetHomeTildeSymlinkAndLandingCheckout(t *testing.T) {
	base := t.TempDir()
	home := filepath.Join(base, ".fleet")
	landCheckout := filepath.Join(home, "_global", "land", "demo")
	if err := os.MkdirAll(landCheckout, 0o755); err != nil {
		t.Fatal(err)
	}
	linkToHome := filepath.Join(base, "link-to-fleet")
	if err := os.Symlink(home, linkToHome); err != nil {
		t.Fatal(err)
	}
	t.Setenv("HOME", base)
	t.Setenv("FLEET_HOME", home)
	for _, tc := range []struct {
		name string
		dir  string
	}{
		{"fleet home", home},
		{"symlink to fleet home", linkToHome},
	} {
		if err := RefuseFleetHome(tc.dir); err == nil || !strings.Contains(err.Error(), "REFUSED") || !strings.Contains(err.Error(), "--repo DIR") {
			t.Errorf("%s (%s) was not refused: %v", tc.name, tc.dir, err)
		}
	}
	// A checkout nested inside FLEET_HOME (e.g. landing engine _global/land/<project>) must stay allowed.
	if err := RefuseFleetHome(landCheckout); err != nil {
		t.Errorf("landing checkout inside fleet home %s was refused: %v", landCheckout, err)
	}
	run := func(dir string, args ...string) {
		t.Helper()
		cmd := exec.Command("git", append([]string{"-C", dir, "-c", "user.name=t", "-c", "user.email=t@example.invalid"}, args...)...)
		cmd.Env = append(os.Environ(), "GIT_CONFIG_GLOBAL=/dev/null")
		if out, err := cmd.CombinedOutput(); err != nil {
			t.Fatalf("git %v: %v\n%s", args, err, out)
		}
	}
	run(landCheckout, "init", "-q")
	if err := os.WriteFile(filepath.Join(landCheckout, "README"), []byte("hi\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	run(landCheckout, "add", ".")
	run(landCheckout, "commit", "-q", "-m", "one")
	if _, _, err := Snapshot(landCheckout); err != nil {
		t.Errorf("Snapshot on landing checkout inside fleet home failed: %v", err)
	}
	// Unexpanded tilde in FLEET_HOME must still resolve and refuse FLEET_HOME (and symlink) while allowing landCheckout.
	t.Setenv("FLEET_HOME", "~/.fleet")
	for _, dir := range []string{home, linkToHome} {
		if err := RefuseFleetHome(dir); err == nil || !strings.Contains(err.Error(), "REFUSED") {
			t.Errorf("FLEET_HOME=~/.fleet did not refuse %s: %v", dir, err)
		}
	}
	if err := RefuseFleetHome(landCheckout); err != nil {
		t.Errorf("FLEET_HOME=~/.fleet refused landing checkout %s: %v", landCheckout, err)
	}
	// ShipSource must refuse the fleet home (and a symlink to it) before contacting fabd.
	for _, dir := range []string{home, linkToHome} {
		if _, err := ShipSource(nil, dir, "p", "r", strings.Repeat("a", 40), nil); err == nil || !strings.Contains(err.Error(), "REFUSED") {
			t.Errorf("ShipSource(%s) did not refuse before sourceCheck: %v", dir, err)
		}
	}
}

// danger: secret: the two clients part, and a name one of them keeps goes with the other
func TestOneListOfSecretNames(t *testing.T) {
	patches, _ := filepath.Glob("../kept-client/*-fab_names_what_it_sends.patch")
	if len(patches) == 0 {
		t.Skip("no patch folder in this copy of the source")
	}
	patch, err := os.ReadFile(patches[0])
	if err != nil {
		t.Fatal(err)
	}
	if list := "+" + strings.ReplaceAll(strings.TrimSpace(string(secretNamesRaw)), "\n", "\n+") + "\n"; !strings.Contains(string(patch), list) {
		t.Fatalf("%s carries another secret-names.json than go/fabclient's", patches[0])
	}
}

func TestTheSizeOfUntrackedFilesIsSaidAndBounded(t *testing.T) {
	repo := t.TempDir()
	t.Setenv("FLEET_HOME", t.TempDir())
	run := func(args ...string) string {
		t.Helper()
		cmd := exec.Command("git", append([]string{"-C", repo, "-c", "user.name=t", "-c", "user.email=t@example.invalid"}, args...)...)
		cmd.Env = append(os.Environ(), "GIT_CONFIG_GLOBAL=/dev/null")
		out, err := cmd.CombinedOutput()
		if err != nil {
			t.Fatalf("git %v: %v\n%s", args, err, out)
		}
		return string(out)
	}
	put := func(name string, size int64) {
		t.Helper()
		if err := os.WriteFile(filepath.Join(repo, name), nil, 0o644); err != nil {
			t.Fatal(err)
		}
		if err := os.Truncate(filepath.Join(repo, name), size); err != nil {
			t.Fatal(err)
		}
	}
	run("init", "-q")
	run("commit", "-q", "--allow-empty", "-m", "one")
	send := func(warn, most int64, how Sending) (string, string, error) {
		var said []string
		how.Say = func(line string) { said = append(said, line) }
		how.Limits = func() (int64, int64, error) { return warn, most, nil }
		tip, _, err := Snapshot(repo, how)
		if err != nil {
			return "", strings.Join(said, "\n"), err
		}
		return run("ls-tree", "-r", "--name-only", tip), strings.Join(said, "\n"), nil
	}
	put("small.txt", 10)
	const small = "not tracked by git, goes along: 1 file: small.txt"
	shortHead := strings.TrimSpace(run("rev-parse", "HEAD"))[:12]
	if _, said, err := send(1, 3, Sending{}); err != nil || said != small+"\nthis is not commit "+shortHead+" alone: it runs with 1 uncommitted files" {
		t.Errorf("a small file: said %q, %v", said, err)
	}
	put("a.bin", 1<<20)
	put("big.bin", 2<<20)
	const largest = "are 3.0 MiB, packed and sent with the job. The largest: big.bin (2.0 MiB), a.bin (1.0 MiB), small.txt"
	if sent, said, err := send(1, 100, Sending{}); err != nil || !strings.Contains(said, largest) || !strings.Contains(sent, "big.bin") {
		t.Errorf("past the first bound: sent %q, said %q, %v", sent, said, err)
	}
	if _, said, err := send(1, 3, Sending{}); err == nil || said != "" || !strings.Contains(err.Error(), "REFUSED") ||
		!strings.Contains(err.Error(), "big.bin (2.0 MiB)") || !strings.Contains(err.Error(), "--send-loose") {
		t.Errorf("past the second bound: said %q, %v", said, err)
	}
	for name, how := range map[string]Sending{"--send-loose": {Loose: true}, "--send big.bin": {Named: []string{"big.bin"}}} {
		if sent, _, err := send(1, 3, how); err != nil || !strings.Contains(sent, "big.bin") {
			t.Errorf("%s: sent %q, %v", name, sent, err)
		}
	}
	if sent, said, err := send(0, 0, Sending{}); err != nil || !strings.Contains(sent, "big.bin") || strings.Contains(said, "MiB") {
		t.Errorf("both bounds off: sent %q, said %q, %v", sent, said, err)
	}
}

func TestAnEditedTrackedFileIsSaidAndStillGoes(t *testing.T) {
	repo, home := t.TempDir(), t.TempDir()
	t.Setenv("FLEET_HOME", home)
	run := func(args ...string) string {
		t.Helper()
		cmd := exec.Command("git", append([]string{"-C", repo, "-c", "user.name=t", "-c", "user.email=t@example.invalid"}, args...)...)
		cmd.Env = append(os.Environ(), "GIT_CONFIG_GLOBAL=/dev/null")
		out, err := cmd.CombinedOutput()
		if err != nil {
			t.Fatalf("git %v: %v\n%s", args, err, out)
		}
		return strings.TrimSpace(string(out))
	}
	if err := os.WriteFile(filepath.Join(repo, "tracked.go"), []byte("before\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	run("init", "-q")
	run("add", "tracked.go")
	run("commit", "-q", "-m", "one")
	if err := os.WriteFile(filepath.Join(repo, "tracked.go"), []byte("after\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	var said []string
	var ran Ran
	tip, _, err := Snapshot(repo, Sending{Dirty: &ran, Say: func(line string) { said = append(said, line) }})
	if err != nil {
		t.Fatalf("Snapshot of an edited tracked file: %v", err)
	}
	if got := run("show", tip+":tracked.go"); got != "after" {
		t.Errorf("the sent tree holds %q, want the edit", got)
	}
	found := false
	for _, line := range said {
		if strings.Contains(line, "1 uncommitted file") {
			found = true
		}
	}
	if !found {
		t.Errorf("the run said nothing of its uncommitted files: %q", strings.Join(said, "\n"))
	}
	if ran.Files != 1 || ran.Head != run("rev-parse", "HEAD")[:12] {
		t.Errorf("Ran = %+v, want 1 file and HEAD %s", ran, run("rev-parse", "HEAD")[:12])
	}
	// A commit during the job does not rewrite what ran: HEAD moves, the count stays the one the snapshot counted.
	run("add", "tracked.go")
	run("commit", "-q", "-m", "two")
	if ran.Files != 1 {
		t.Errorf("a commit during the run changed the count to %d, want the snapshot's 1", ran.Files)
	}
}
