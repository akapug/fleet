package main

// Teeth for `fab init-local` (one Fab set-up command for a fresh install). A fake fabd stands in for the
// binary: it records every command it is asked for and answers admin RPCs over a real Unix socket, so the
// idempotent second run and the seven steps are judged on what reached fabd, not on prose.

import (
	"fmt"
	"io"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

func TestParentAndInitLocalUsage(t *testing.T) {
	var out, errw strings.Builder
	if code := initLocal([]string{"--help"}, &out, &errw); code != 0 || !strings.Contains(out.String(), "usage: fab init-local") {
		t.Fatalf("help: %d %q %q", code, out.String(), errw.String())
	}
	out.Reset()
	errw.Reset()
	if code := initLocal([]string{"--bogus"}, &out, &errw); code != 2 || !strings.Contains(errw.String(), "flag provided but not defined") {
		t.Fatalf("bad flag: %d %q", code, errw.String())
	}
	if code := initLocal([]string{"extra"}, &out, &errw); code != 2 {
		t.Fatalf("positional: %d", code)
	}
}

func TestPrincipalNameIsAPlainFabdAtom(t *testing.T) {
	for _, tc := range []struct{ in, want string }{
		{"seat-a", "seat-a"},
		{"seat@example.com", "seat-example.com"},
		{"  weird name!  ", "weird-name"},
		{"", "me"},
		{"..", "me"},
		{strings.Repeat("a", 80), strings.Repeat("a", 64)},
	} {
		if got := principalName(tc.in); got != tc.want || !initLocalAtom.MatchString(got) {
			t.Errorf("principalName(%q) = %q, want %q", tc.in, got, tc.want)
		}
	}
}

func TestRegistryProjectReadsTheCheckoutsRegisteredName(t *testing.T) {
	home := t.TempDir()
	repo := filepath.Join(home, "dev", "demo")
	if err := os.MkdirAll(repo, 0o755); err != nil {
		t.Fatal(err)
	}
	global := filepath.Join(home, ".fleet", "_global")
	if err := os.MkdirAll(global, 0o755); err != nil {
		t.Fatal(err)
	}
	reg := fmt.Sprintf(`{"projects":{"demo":{"name":"demo","path":%q,"kind":"git"},"other":{"name":"other","path":%q,"kind":"git"},"d":{"name":"d","path":"/x","kind":"dir"}}}`, repo, filepath.Join(home, "dev", "other"))
	if err := os.WriteFile(filepath.Join(global, "registry.json"), []byte(reg), 0o600); err != nil {
		t.Fatal(err)
	}
	if got := registryProject(global, repo); got != "demo" {
		t.Fatalf("registryProject = %q, want demo", got)
	}
	if got := registryProject(global, filepath.Join(home, "dev", "unregistered")); got != "" {
		t.Fatalf("unregistered checkout = %q, want empty", got)
	}
}

// danger: refusal: a first set up from a script leaves jobs with no limit beside the agents and does not say so.
func TestInitLocalFirstSaysBothOrThatNothingIsSet(t *testing.T) {
	oldRun := initLocalRun
	oldSync := initLocalSync
	defer func() { initLocalRun, initLocalSync = oldRun, oldSync }()
	var calls []string
	scope, fails := `{"value":"hub","source":"default"}`, error(nil)
	initLocalRun = func(_ []string, name string, args ...string) (string, error) {
		calls = append(calls, filepath.Base(name)+" "+strings.Join(args, " "))
		switch {
		case args[0] == "fit":
			return `{"lines":["This computer is both"]}`, fails
		case args[1] == "get" && args[2] == "hub_compute.scope":
			return scope, nil
		case args[1] == "get":
			return `{"value":["orca_ptys_*.slice=1"],"source":"default"}`, nil
		}
		return "{}", nil
	}
	first := func() (string, string) {
		calls = nil
		var out strings.Builder
		initLocalSync = func() error {
			if out.Len() > 0 {
				t.Fatalf("said before the drive has it: %s", out.String())
			}
			calls = append(calls, "sync")
			return nil
		}
		initLocalFirst("/opt/bin/fabd", "/work", &out)
		return strings.Join(calls, "\n"), out.String()
	}
	did, said := first()
	for _, want := range []string{"fabd fit --state-root /work --as both --apply", "fleet settings set box_weight.pane_slices orca_ptys_*.slice=100", "fleet settings set box_weight.tool_memory_high_mb 0", "fleet settings set hub_compute.scope limits"} {
		if !strings.Contains(did, want) {
			t.Fatalf("no %q in:\n%s", want, did)
		}
	}
	if !strings.HasSuffix(did, "\nsync") {
		t.Fatalf("a power cut right after the word must lose nothing:\n%s", did)
	}
	if !strings.Contains(said, "This computer is both") || strings.Contains(said, "nothing is set") {
		t.Fatal(said)
	}
	// What somebody chose stays, and is named.
	scope = `{"value":"everywhere","source":"settings.json"}`
	if did, said = first(); strings.Contains(did, "set hub_compute.scope") || !strings.Contains(said, "hub_compute.scope = everywhere was there before and stays") {
		t.Fatal(did, said)
	}
	fails = fmt.Errorf("exit 1")
	if did, said = first(); strings.Contains(did, "settings") || !strings.Contains(said, "nothing is set: Fab runs jobs on this computer with no limit") {
		t.Fatal(did, said)
	}
}

// danger: refusal: when `fleet settings set` fails, initLocalFleetSettings must print the `settings set`
// error output rather than the stale `settings get --json` payload.
func TestInitLocalFleetSettingsReportsSetErrorNotGetPayload(t *testing.T) {
	oldRun := initLocalRun
	defer func() { initLocalRun = oldRun }()
	const getPayload = `{"value":["orca_ptys_*.slice=1"],"source":"default"}`
	const setErrText = "settings set refused: owner key required\n"
	initLocalRun = func(_ []string, _ string, args ...string) (string, error) {
		if len(args) >= 2 && args[0] == "settings" && args[1] == "get" {
			return getPayload, nil
		}
		if len(args) >= 2 && args[0] == "settings" && args[1] == "set" {
			return setErrText, fmt.Errorf("exit 1")
		}
		return "{}", nil
	}
	var out strings.Builder
	initLocalFleetSettings("/opt/entry-points/fleet", "both", &out)
	got := out.String()
	if !strings.Contains(got, "settings set refused: owner key required") {
		t.Fatalf("expected settings set error output in stdout, got:\n%s", got)
	}
	if strings.Contains(got, getPayload) || strings.Contains(got, `"source":"default"`) {
		t.Fatalf("stdout leaked prior settings get --json payload:\n%s", got)
	}
}

// TestInitLocalSetsUpOnceAndARerunChangesNothing drives the command with fabd's operator steps faked: the first
// run does init, serve, project.add, repo.add, client-init, principal.add, grant.add and proves whoami; the
// second run starts nothing and sends no admin write.
func TestInitLocalSetsUpOnceAndARerunChangesNothing(t *testing.T) {
	root := t.TempDir()
	t.Setenv("HOME", root)
	t.Setenv("FLEET_HOME", "")
	t.Setenv("FAB_HOME", "")
	t.Setenv("FABD_STATE_ROOT", "")
	release := filepath.Join(root, "release")
	if err := os.MkdirAll(filepath.Join(release, "bin"), 0o755); err != nil {
		t.Fatal(err)
	}
	fabdBin := filepath.Join(release, "bin", "fabd")
	if err := os.WriteFile(fabdBin, []byte("#!/bin/sh\n"), 0o755); err != nil {
		t.Fatal(err)
	}
	fabHome := filepath.Join(root, ".fab")
	if err := os.MkdirAll(filepath.Join(fabHome, "_global"), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(fabHome, "_global", "settings.json"), []byte(`{}`), 0o600); err != nil {
		t.Fatal(err)
	}
	oldRelease, oldRun, oldStart := initLocalRelease, initLocalRun, initLocalStart
	defer func() { initLocalRelease, initLocalRun, initLocalStart = oldRelease, oldRun, oldStart }()
	initLocalRelease = func() (string, error) { return release, nil }

	stateRoot := filepath.Join(fabHome, "fabd")
	var calls []string
	started := 0
	origin := "/srv/scratch.git"
	initLocalRun = func(env []string, name string, args ...string) (string, error) {
		joined := strings.Join(args, " ")
		calls = append(calls, joined)
		switch {
		case joined == "remote get-url origin":
			return origin + "\n", nil
		case strings.Contains(joined, " init --if-absent"):
			if err := os.MkdirAll(stateRoot, 0o700); err != nil {
				return "", err
			}
			return `{"domain_id":"fabd","state_root":"` + stateRoot + `"}`, os.WriteFile(filepath.Join(stateRoot, "fabd.json"), []byte("{}"), 0o600)
		case strings.Contains(joined, "admin stats"):
			if _, err := os.Stat(filepath.Join(stateRoot, "run", "fabd.sock")); err != nil {
				return "", fmt.Errorf("no socket")
			}
			return `{"ok":true}`, nil
		case strings.HasPrefix(joined, "client-init "):
			dir := args[1]
			if err := os.MkdirAll(dir, 0o700); err != nil {
				return "", err
			}
			if err := os.WriteFile(filepath.Join(dir, "fabd-client.json"), []byte(`{"socket":"`+filepath.Join(stateRoot, "run", "fabd.sock")+`","identity":"id_ed25519","project":"scratch","repo":"scratch"}`), 0o600); err != nil {
				return "", err
			}
			if err := os.WriteFile(filepath.Join(dir, "id_ed25519.pub"), []byte("ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIFakeKey test\n"), 0o600); err != nil {
				return "", err
			}
			return "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIFakeKey", nil
		}
		return `{"ok":true}`, nil
	}
	initLocalStart = func(bin, r string, log io.Writer) error {
		if bin != fabdBin || r != stateRoot {
			t.Fatalf("start %q %q", bin, r)
		}
		started++
		if err := os.MkdirAll(filepath.Join(stateRoot, "run"), 0o700); err != nil {
			return err
		}
		return os.WriteFile(filepath.Join(stateRoot, "run", "fabd.sock"), nil, 0o600)
	}
	// The whoami proof through the real transport cannot reach a fake socket: answer it through the seam.
	oldWho := initLocalWhoami
	initLocalWhoami = func(clientRoot string) error {
		if _, err := os.Stat(filepath.Join(clientRoot, "fabd-client.json")); err != nil {
			return err
		}
		calls = append(calls, "whoami")
		return nil
	}
	defer func() { initLocalWhoami = oldWho }()

	var out, errw strings.Builder
	if code := initLocal(nil, &out, &errw); code != 0 {
		t.Fatalf("first run: %d %s %s", code, out.String(), errw.String())
	}
	want := []string{"--state-root " + stateRoot + " init --if-absent", "fit --state-root " + stateRoot + " --as both --apply", "admin stats {}", "admin stats {}", `admin project.add {"name":"scratch"}`,
		`admin repo.add {"project":"scratch","name":"scratch"}`,
		"remote get-url origin",
		`admin repo.add {"name":"scratch","origin":"/srv/scratch.git","project":"scratch"}`,
		"client-init " + filepath.Join(fabHome, "scratch", "fabd-client") + " --socket " + filepath.Join(stateRoot, "run", "fabd.sock") + " --project scratch --repo scratch",
		`admin principal.add {"fleet":"local","name":` + `"` + principalName(loginUser()) + `","public_key":"ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIFakeKey"}`,
		`admin grant.add {"principal":"` + principalName(loginUser()) + `","project":"scratch","repos":["scratch"],"capabilities":["*"]}`,
		`admin grant.add {"principal":"` + principalName(loginUser()) + `","project":"scratch","capabilities":` + initLocalRights + `}`,
		"whoami"}
	if strings.Join(calls, "\n") != strings.Join(want, "\n") {
		t.Fatalf("calls:\n%s\nwant:\n%s", strings.Join(calls, "\n"), strings.Join(want, "\n"))
	}
	if started != 1 {
		t.Fatalf("started %d", started)
	}
	marker := filepath.Join(fabHome, "scratch", "fabd-client", ".init-local.json")
	if _, err := os.Stat(marker); err != nil {
		t.Fatalf("no marker: %v", err)
	}
	// The second run: fabd answers (start 0), no admin write, same answer.
	calls = calls[:0]
	out.Reset()
	errw.Reset()
	if code := initLocal(nil, &out, &errw); code != 0 {
		t.Fatalf("second run: %d %s", code, errw.String())
	}
	if started != 1 || strings.Join(calls, "\n") != "admin stats {}\nfit --state-root "+stateRoot {
		t.Fatalf("second run started %d calls %v", started, calls)
	}
	if !strings.Contains(out.String(), "already set up") {
		t.Fatalf("second run said %q", out.String())
	}
	if !strings.Contains(out.String(), "hello from fab") {
		t.Fatalf("first/second run does not name the proof command: %q", out.String())
	}

	// A file this command wrote is put right; another's stays, and the words say what is wrong.
	conf := filepath.Join(filepath.Dir(marker), "fabd-client.json")
	other := func(asked ...string) (int, string) {
		calls = calls[:0]
		out.Reset()
		errw.Reset()
		if err := os.WriteFile(conf, []byte(`{"socket":"/s","identity":"id_ed25519","project":"scratch","repo":"other"}`), 0o600); err != nil {
			t.Fatal(err)
		}
		return initLocal(asked, &out, &errw), strings.Join(calls, "\n")
	}
	names := func() string { raw, _ := os.ReadFile(conf); return string(raw) }
	if code, did := other(); code != 0 || !strings.Contains(did, "client-init "+filepath.Dir(marker)) || !strings.Contains(names(), `"repo":"scratch"`) || !strings.Contains(out.String(), "Put right") {
		t.Fatalf("our own file: %d %s %s %s", code, did, names(), out.String())
	}
	if err := os.Remove(marker); err != nil {
		t.Fatal(err)
	}
	if code, _ := other(); code != 1 || strings.Contains(out.String(), "Fab is set up") || !strings.Contains(errw.String(), `repository "other"`) || !strings.Contains(names(), "other") {
		t.Fatalf("another's file: %d %s %s", code, out.String(), errw.String())
	}

	// A token in the origin stands on no command line, where every user of the computer reads it (/proc/PID/cmdline).
	if err := os.Remove(conf); err != nil {
		t.Fatal(err)
	}
	for _, held := range []string{"https://s3cret@h/r.git", "git://u:s3cret@h/r.git", "ssh://git:s3cret@h/r.git", "git:s3cret@h:r.git", "https://h/r.git?token=s3cret",
		"git@h:r.git?token=s3cret", "git:pa/s3cret@h:r.git", "https://u:pa/s3cret@h/r.git", "ssh://git:pa/s3cret@h/r.git", "https://h/r.git#token=s3cret", "ext::ssh -i /k u:s3cret@h"} {
		origin, calls = held, calls[:0]
		out.Reset()
		if err := os.RemoveAll(marker); err != nil {
			t.Fatal(err)
		}
		if code := initLocal(nil, &out, &errw); code != 0 || strings.Contains(strings.Join(calls, "\n"), "s3cret") || !strings.Contains(out.String(), "keeps no address") {
			t.Fatalf("%s: %d %v %s %s", held, code, calls, out.String(), errw.String())
		}
	}
}

// danger: refusal: a word that is not set, or a node's own Fab that goes on taking jobs beside the other Fleet's.
func TestInitLocalSaysTheWordForThisComputer(t *testing.T) {
	root := t.TempDir()
	t.Setenv("HOME", root)
	t.Setenv("FAB_HOME", filepath.Join(root, ".fab"))
	release := filepath.Join(root, "release")
	os.MkdirAll(filepath.Join(release, "bin"), 0o755)
	os.WriteFile(filepath.Join(release, "bin", "fabd"), []byte("#!/bin/sh\n"), 0o755)
	oldRelease, oldRun, oldAddress := initLocalRelease, initLocalRun, initLocalAddress
	defer func() { initLocalRelease, initLocalRun, initLocalAddress = oldRelease, oldRun, oldAddress }()
	initLocalRelease = func() (string, error) { return release, nil }
	initLocalAddress = func() string { return "192.0.2.10" }
	var calls []string
	answer, fails := `{"lines":["it is so"]}`, error(nil)
	initLocalRun = func(_ []string, _ string, args ...string) (string, error) {
		if args[0] == "settings" {
			return `{"value":"off","source":"default"}`, nil
		}
		calls = append(calls, strings.Join(args, " "))
		return answer, fails
	}
	state := filepath.Join(root, ".fab", "fabd")
	run := func(args ...string) (int, string) {
		calls = nil
		var out strings.Builder
		code := initLocal(args, &out, &out)
		return code, out.String()
	}
	if code, out := run("--as", "node"); code != 0 || len(calls) != 0 || !strings.Contains(out, "--ssh "+loginUser()+"@192.0.2.10") {
		t.Fatalf("a node with no Fab: %d %v %s", code, calls, out)
	}
	if _, err := os.Stat(state); err == nil {
		t.Fatal("a node was given a Fab of its own")
	}
	os.MkdirAll(state, 0o700)
	os.WriteFile(filepath.Join(state, "fabd.json"), []byte("{}"), 0o600)
	if code, out := run("--as", "node"); code != 0 || strings.Join(calls, ";") != "fit --state-root "+state+" --as node --apply" || !strings.Contains(out, "it is so") {
		t.Fatalf("a node with a Fab: %d %v %s", code, calls, out)
	}
	for _, bad := range [][]string{{"--as", "all"}, {"--jobs-memory", "9"}, {"--as", "hub", "--jobs-memory", "9"}, {"--as", "both", "--jobs-memory", "much"}} {
		if code, _ := run(bad...); code != 2 || len(calls) != 0 {
			t.Fatalf("%v: %d %v", bad, code, calls)
		}
	}
	answer, fails = "fabd: fit: jobs cannot have 90 GB here", fmt.Errorf("exit 1")
	if code, out := run("--as", "both", "--jobs-memory", "90"); code != 1 || !strings.Contains(out, "jobs cannot have 90 GB here") || calls[0] != "fit --state-root "+state+" --as both --apply --jobs-memory 90" {
		t.Fatalf("a refused word: %d %v %s", code, calls, out)
	}
}

func TestInitLocalRefusesAProjectNameThatIsNoAtom(t *testing.T) {
	root := t.TempDir()
	t.Setenv("HOME", root)
	release := filepath.Join(root, "release")
	os.MkdirAll(filepath.Join(release, "bin"), 0o755)
	os.WriteFile(filepath.Join(release, "bin", "fabd"), []byte("#!/bin/sh\n"), 0o755)
	oldRelease := initLocalRelease
	defer func() { initLocalRelease = oldRelease }()
	initLocalRelease = func() (string, error) { return release, nil }
	var out, errw strings.Builder
	if code := initLocal([]string{"--project", "../evil"}, &out, &errw); code != 2 || !strings.Contains(errw.String(), "no plain project name") {
		t.Fatalf("bad project: %d %q", code, errw.String())
	}
}
