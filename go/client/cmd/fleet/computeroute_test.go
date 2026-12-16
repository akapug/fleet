package main

import (
	"encoding/json"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"

	"github.com/akapug/fleet/client/internal/fabdtest"
)

// The live-population replay (staging/live_replay.py, 12-02) read 89 failing call shapes through fabd/routewrap.py, weight
// 556 of a day's calls: every unbound fab status, tail, job, nodes, test and book a seat ran cold started Python before its
// client. Each call here binds nothing, from a project's checkout or outside one, with no warm memo anywhere; the hop in
// the release is a tripwire, so a call it would have served fails loudly. Each must reach this release's compiled client
// bound to the root fabd/routewrap.py would have bound it to, with the runner dialect where the hop set it.
func TestAColdUnboundFabCallBindsWithNoPython(t *testing.T) {
	client := buildClient(t)
	table := testTable("new")
	routes := map[string]string{}
	for _, verb := range []string{"test", "job", "nodes", "status", "tail", "capacity", "kill", "book", "whoami", "run"} {
		routes["fab "+verb] = routeNew
	}
	table["routes"] = routes
	table["wraps"] = map[string]string{"fab status": bindHopFile, "fab tail": bindHopFile, "fab kill": bindHopFile,
		"fab run": bindHopFile}
	estate, entry := plantPair(t, client, table)
	release := filepath.Join(estate, "releases", testNew)
	catalog, err := os.ReadFile(filepath.Join("..", "..", "..", "fleetd", "fab-defaults.json"))
	if err != nil {
		t.Fatal(err)
	}
	for rel, body := range map[string]string{
		bindHopFile:                "#!/bin/sh\necho \"python-hop $*\"\nexit 97\n",
		"bin/fabc-client":          "#!/bin/sh\necho \"client root=$FABD_CLIENT_ROOT project=$FABD_PROJECT dialect=$FABD_DIALECT $*\"\n",
		"bin/fabc":                 "#!/bin/sh\necho \"python-client $*\"\nexit 98\n",
		"fleetd/defaults.json":     `{"keys": {"fabd_route.unknown_exit": {"type": "int", "default": 90, "min": 1, "max": 255}}}`,
		"fleetd/fab-defaults.json": string(catalog),
	} {
		path := filepath.Join(release, rel)
		if err := os.MkdirAll(filepath.Dir(path), 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(path, []byte(body), 0o755); err != nil {
			t.Fatal(err)
		}
	}
	gitBin, err := exec.LookPath("git")
	if err != nil {
		t.Skip("no git")
	}
	home := t.TempDir()
	checkout := filepath.Join(t.TempDir(), "proj")
	if out, err := exec.Command(gitBin, "init", "-q", checkout).CombinedOutput(); err != nil {
		t.Fatalf("git init: %v %s", err, out)
	}
	job := "job_0123456789abcdef01234567"
	stub := fabdtest.New(t, func(op string, fields map[string]any) map[string]any {
		if op == "job.get" && fields["job"] == job {
			return map[string]any{"ok": true, "job": fabdtest.Job("SUCCEEDED", nil)}
		}
		return map[string]any{"ok": false, "error": "NOT_FOUND", "detail": "no such job"}
	})
	token := filepath.Join(t.TempDir(), "token")
	if err := os.WriteFile(token, []byte("tok\n"), 0o600); err != nil {
		t.Fatal(err)
	}
	own := filepath.Join(home, "proj", "fabd-client")
	box := filepath.Join(home, "_global", "fabd-client")
	held := filepath.Join(home, "held", "fabd-client")
	heldConf, _ := json.Marshal(map[string]string{"socket": stub.Socket, "token_file": token, "project": "held", "repo": "held"})
	registry, _ := json.Marshal(map[string]any{"projects": map[string]any{
		"proj": map[string]any{"name": "proj", "path": checkout, "kind": "git"}}})
	for path, body := range map[string]string{
		filepath.Join(own, routeClientFile):             "{}",
		filepath.Join(box, routeClientFile):             "{}",
		filepath.Join(held, routeClientFile):            string(heldConf),
		filepath.Join(home, "_global", "registry.json"): string(registry),
	} {
		if err := os.MkdirAll(filepath.Dir(path), 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(path, []byte(body), 0o644); err != nil {
			t.Fatal(err)
		}
	}
	fab := filepath.Join(filepath.Dir(entry), "fab")
	env := []string{"FLEET_HOME=" + home, "PATH=" + filepath.Dir(gitBin), "HOME=" + home}
	outside := t.TempDir()
	run := func(dir string, args ...string) (string, string, int) {
		cmd := exec.Command(fab, args...)
		cmd.Dir, cmd.Env = dir, env
		var out, errb strings.Builder
		cmd.Stdout, cmd.Stderr = &out, &errb
		cmd.Run()
		return strings.TrimSpace(out.String()), errb.String(), cmd.ProcessState.ExitCode()
	}
	for _, c := range []struct {
		dir  string
		args []string
		want string
	}{
		{checkout, []string{"test", "--", "true"}, "client root=" + own + " project= dialect=runner test -- true"},
		{checkout, []string{"job", "list"}, "client root=" + own + " project= dialect=runner job list"},
		{outside, []string{"test", "--repo", checkout, "--", "true"}, "client root=" + own + " project= dialect=runner test --repo " + checkout + " -- true"},
		{checkout, []string{"nodes"}, "client root=" + own + " project= dialect=runner nodes"},
		{outside, []string{"nodes"}, "client root=" + box + " project= dialect=runner nodes"},
		{outside, []string{"capacity", "--json"}, "client root=" + box + " project= dialect=runner capacity --json"},
		{checkout, []string{"status"}, "client root=" + own + " project= dialect=runner status"},
		{outside, []string{"job", "get", job}, "client root=" + held + " project= dialect=runner job get " + job},
		{outside, []string{"status", "--job", job}, "client root=" + held + " project= dialect=runner status --job " + job},
		{outside, []string{"tail", "node-b", job}, "client root=" + held + " project= dialect=runner tail node-b " + job},
		{checkout, []string{"book", "list"}, "client root=" + own + " project= dialect= book list"},
		{checkout, []string{"whoami"}, "client root=" + own + " project= dialect= whoami"},
	} {
		out, stderr, code := run(c.dir, c.args...)
		if code != 0 || out != c.want || strings.Contains(stderr, "Python") {
			t.Errorf("fab %s (from %s): exit %d\nout %q\nerr %q\nwant %q", strings.Join(c.args, " "), c.dir, code, out, stderr, c.want)
		}
	}
	// The job read recorded the root that held it, as the hop did: the next read asks it first.
	if cache, err := os.ReadFile(filepath.Join(home, "_global", ".state", "job-roots.json")); err != nil || !strings.Contains(string(cache), held) {
		t.Errorf("job-roots cache after a job read: %v %q", err, cache)
	}
	// A job no root holds is UNKNOWN on the setting's exit, and nothing ran.
	if out, stderr, code := run(outside, "job", "get", "job_ffffffffffffffffffffffff"); code != 90 || out != "" ||
		!strings.Contains(stderr, "UNKNOWN: no enrolled fabd client root could read") {
		t.Errorf("an unheld job: exit %d %q %q", code, out, stderr)
	}
	// A call outside any registered checkout binds no workflow verb: it says why, and runs no client.
	if out, stderr, code := run(outside, "book", "list"); code != 2 || out != "" || !strings.Contains(stderr, "is no registered project's checkout") {
		t.Errorf("an unregistered book: exit %d %q %q", code, out, stderr)
	}
}

// plantResolver gives a fixture release what the front's resolver reads (the fab settings catalog, the unknown exit's) and
// gives home a client root for the unregistered project, so an unbound call from no registered checkout binds there.
func plantResolver(t *testing.T, release, home string) string {
	t.Helper()
	catalog, err := os.ReadFile(filepath.Join("..", "..", "..", "fleetd", "fab-defaults.json"))
	if err != nil {
		t.Fatal(err)
	}
	root := filepath.Join(home, "scratch", "fabd-client")
	for path, body := range map[string]string{
		filepath.Join(release, "fleetd", "fab-defaults.json"): string(catalog),
		filepath.Join(release, "fleetd", "defaults.json"):     `{"keys": {"fabd_route.unknown_exit": {"type": "int", "default": 90, "min": 1, "max": 255}}}`,
		filepath.Join(root, routeClientFile):                  "{}",
	} {
		if err := os.MkdirAll(filepath.Dir(path), 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(path, []byte(body), 0o644); err != nil {
			t.Fatal(err)
		}
	}
	return root
}

func TestHostFormIsRoutewrapsRewrite(t *testing.T) {
	for _, c := range []struct {
		args []string
		want string
	}{
		{[]string{"node-a", "test", "--", "true"}, "test --host node-a --strict named node in the verb -- true"},
		{[]string{"node-a", "run", "--strict", "why", "--", "make"}, "run --host node-a --strict why -- make"},
		{[]string{"node-a", "--isolated-home", "--", "bash", "-c", "x"}, "test --host node-a --strict named node in the verb --isolated-home -- bash -c x"},
		{[]string{"node-a", "--", "make"}, "test --host node-a --strict named node in the verb -- make"},
		{[]string{"tail", "node-a"}, ""},
		{[]string{"node-a", "status"}, ""},
	} {
		if got := strings.Join(hostForm(c.args), " "); got != c.want {
			t.Errorf("hostForm(%v) = %q, want %q", c.args, got, c.want)
		}
	}
}

func TestModuleRunnerSwapsTheOneEngineStep(t *testing.T) {
	home := t.TempDir()
	t.Setenv("FLEET_HOME", home)
	t.Setenv("FAB_HOME", "")
	tree := t.TempDir()
	catalog, err := os.ReadFile(filepath.Join("..", "..", "..", "fleetd", "fab-defaults.json"))
	if err != nil {
		t.Fatal(err)
	}
	if err := os.MkdirAll(filepath.Join(tree, "fleetd"), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(tree, "fleetd", "fab-defaults.json"), catalog, 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.MkdirAll(filepath.Join(home, "proj"), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(home, "proj", "settings.json"), []byte(`{"fabd.module_runner": ["-m", "tests"]}`), 0o644); err != nil {
		t.Fatal(err)
	}
	s, err := newRouteState(tree)
	if err != nil {
		t.Fatal(err)
	}
	step := `FAB_GATESLICE_LEAKS=fail timeout 600 python3 "$FAB_AUDIT_ENGINE" --serial "$1" >"$2/$1.log" 2>&1; rc=$?;`
	line := []string{"test", "--host", "node-a", "--", "bash", "-c", "pre; " + step + " post"}
	got, refused, err := s.moduleRunner(line, "proj")
	if err != nil || refused != "" {
		t.Fatalf("moduleRunner: %v %q", err, refused)
	}
	want := `pre; timeout 600 python3 -m tests "$1" >"$2/$1.log" 2>&1; rc=$?; post`
	if got[len(got)-1] != want {
		t.Errorf("swapped step %q, want %q", got[len(got)-1], want)
	}
	if got, _, _ := s.moduleRunner(line, "other"); got[len(got)-1] != line[len(line)-1] {
		t.Errorf("a project with no runner kept its engine step: %q", got[len(got)-1])
	}
	twice := append(append([]string(nil), line[:len(line)-1]...), step+" "+step)
	if _, refused, _ := s.moduleRunner(twice, "proj"); !strings.Contains(refused, "(2 found)") {
		t.Errorf("two engine steps: %q", refused)
	}
}
