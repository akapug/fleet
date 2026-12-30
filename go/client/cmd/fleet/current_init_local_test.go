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

// A captured first setup prints the choice without applying it. An explicit yes still applies it.
func TestInitLocalFitWithoutAnAnswer(t *testing.T) {
	oldRun, stdin := initLocalRun, os.Stdin
	null, err := os.Open(os.DevNull)
	if err != nil {
		t.Fatal(err)
	}
	defer null.Close()
	os.Stdin = null
	defer func() { initLocalRun, os.Stdin = oldRun, stdin }()
	var calls []string
	initLocalRun = func(_ []string, name string, args ...string) (string, error) {
		calls = append(calls, strings.Join(args, " "))
		return `{"lines":["reserve two cores"],"sets":{}}`, nil
	}
	var out strings.Builder
	initLocalFit("/opt/a b/fabd", "/work/a b", false, &out, io.Discard)
	if strings.Join(calls, ";") != "fit" || !strings.Contains(out.String(), "reserve two cores") ||
		!strings.Contains(out.String(), "Fab keeps its own defaults") || !strings.Contains(out.String(), "'/opt/a b/fabd' fit --state-root '/work/a b' --apply") {
		t.Fatalf("without an answer: %v %s", calls, out.String())
	}
	calls = nil
	initLocalFit("/opt/a b/fabd", "/work/a b", true, io.Discard, io.Discard)
	if strings.Join(calls, ";") != "fit;fit --state-root /work/a b --apply" {
		t.Fatalf("with --yes: %v", calls)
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
	initLocalRun = func(env []string, name string, args ...string) (string, error) {
		joined := strings.Join(args, " ")
		calls = append(calls, joined)
		switch {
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
	want := []string{"--state-root " + stateRoot + " init --if-absent", "fit", "admin stats {}", "admin stats {}", `admin project.add {"name":"scratch"}`,
		`admin repo.add {"project":"scratch","name":"scratch"}`,
		"client-init " + filepath.Join(fabHome, "scratch", "fabd-client") + " --socket " + filepath.Join(stateRoot, "run", "fabd.sock") + " --project scratch --repo scratch",
		`admin principal.add {"fleet":"local","name":` + `"` + principalName(loginUser()) + `","public_key":"ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIFakeKey"}`,
		`admin grant.add {"principal":"` + principalName(loginUser()) + `","project":"scratch","repos":["scratch"],"capabilities":["*"]}`,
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
	if started != 1 || strings.Join(calls, "\n") != "admin stats {}" {
		t.Fatalf("second run started %d calls %v", started, calls)
	}
	if !strings.Contains(out.String(), "already set up") {
		t.Fatalf("second run said %q", out.String())
	}
	if !strings.Contains(out.String(), "hello from fab") {
		t.Fatalf("first/second run does not name the proof command: %q", out.String())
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
