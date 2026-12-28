package main

import (
	"encoding/json"
	"fmt"
	"github.com/akapug/fleet/client/internal/testdir"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"

	"github.com/akapug/fleet/client/internal/fabdtest"
)

func TestAReadOfAnUnknownProjectSaysSoAndNeverOnboards(t *testing.T) {
	client := buildClient(t)
	table := testTable("new")
	routes := map[string]string{"fleet projects": routeNew}
	for _, verb := range []string{"test", "job", "nodes", "status", "capacity", "config", "book", "whoami"} {
		routes["fab "+verb] = routeNew
	}
	table["routes"] = routes
	estate, entry := plantPair(t, client, table)
	release := filepath.Join(estate, "releases", testNew)
	catalog, err := os.ReadFile(filepath.Join(testdir.Dir(t), "fleetd", "fab-defaults.json"))
	if err != nil {
		t.Fatal(err)
	}
	if err != nil {
		t.Fatal(err)
	}
	for rel, body := range map[string]string{
		"bin/fabc-client":          "#!/bin/sh\necho \"client root=$FABD_CLIENT_ROOT project=$FABD_PROJECT $*\"\n",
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
	// A fresh repository whose project is NOT in the registry: a first fab test here onboards it.
	fresh := filepath.Join(t.TempDir(), "freshrepo")
	if out, err := exec.Command(gitBin, "init", "-q", fresh).CombinedOutput(); err != nil {
		t.Fatalf("git init fresh: %v %s", err, out)
	}
	var onboardSeen bool
	var renamed []any
	stub := fabdtest.New(t, func(op string, fields map[string]any) map[string]any {
		if op == "project.rename" {
			renamed = append(renamed, fields["project"], fields["name"])
			return map[string]any{"ok": true, "renamed": true, "project": "prj_1"}
		}
		if op == "project.onboard" {
			onboardSeen = true
			return map[string]any{"ok": true, "onboarded": true}
		}
		return map[string]any{"ok": false, "error": "NOT_FOUND", "detail": "no such op"}
	})
	token := filepath.Join(t.TempDir(), "token")
	if err := os.WriteFile(token, []byte("tok\n"), 0o600); err != nil {
		t.Fatal(err)
	}
	own := filepath.Join(home, "proj", "fabd-client")
	box := filepath.Join(home, "_global", "fabd-client")
	boxConf, _ := json.Marshal(map[string]string{"socket": stub.Socket, "token_file": token, "project": "box", "repo": "box"})
	boxproj := filepath.Join(t.TempDir(), "boxproj")
	if out, err := exec.Command(gitBin, "init", "-q", boxproj).CombinedOutput(); err != nil {
		t.Fatalf("git init boxproj: %v %s", err, out)
	}
	registry, _ := json.Marshal(map[string]any{"projects": map[string]any{
		"proj":    map[string]any{"name": "proj", "path": checkout, "kind": "git"},
		"boxproj": map[string]any{"name": "boxproj", "path": boxproj, "kind": "git"}}})
	for path, body := range map[string]string{
		filepath.Join(own, routeClientFile):             "{}",
		filepath.Join(box, routeClientFile):             string(boxConf),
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

	// A read of an unknown project says so and never onboards it.
	for _, args := range [][]string{
		{"config", "get", "--project", "nosuchname"},
		{"job", "list", "--project", "nosuchname"},
		{"capacity", "--project", "nosuchname"},
	} {
		onboardSeen = false
		out, stderr, code := run(outside, args...)
		if code != 2 {
			t.Errorf("fab %s: exit %d, want 2\nout %q\nerr %q", strings.Join(args, " "), code, out, stderr)
		}
		if !strings.Contains(stderr+out, "no project named nosuchname") {
			t.Errorf("fab %s: must say \"no project named nosuchname\": out %q err %q", strings.Join(args, " "), out, stderr)
		}
		if !strings.Contains(stderr+out, "known:") {
			t.Errorf("fab %s: must name the known projects: out %q err %q", strings.Join(args, " "), out, stderr)
		}
		if onboardSeen {
			t.Errorf("fab %s: sent project.onboard for an unknown project", strings.Join(args, " "))
		}
	}

	authored := filepath.Join(home, "_global", "registry-authored.json")
	if err := os.MkdirAll(filepath.Dir(authored), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(authored, []byte(`{"projects":{"proj":{"aliases":["wasproj"]}}}`), 0o644); err != nil {
		t.Fatal(err)
	}
	if _, stderr, _ := run(outside, "job", "list", "--project", "wasproj"); strings.Contains(stderr, "no project named") {
		t.Errorf("fab job list --project wasproj: an alias was refused as unknown: %q", stderr)
	}
	front := func(args ...string) (string, int) {
		cmd := exec.Command(entry, args...)
		cmd.Dir, cmd.Env = outside, append(env, "FABD_CLIENT_ROOT="+box)
		said, _ := cmd.CombinedOutput()
		return string(said), cmd.ProcessState.ExitCode()
	}
	if said, code := front("projects", "rename", "wasproj", "proj", "--at-fab"); code != 0 || len(renamed) != 0 {
		t.Errorf("rename without --apply: exit %d, sent %v: %q", code, renamed, said)
	}
	if said, code := front("projects", "rename", "wasproj", "proj", "--at-fab", "--apply"); code != 0 || fmt.Sprint(renamed) != "[wasproj proj]" {
		t.Errorf("rename --apply: exit %d, sent %v: %q", code, renamed, said)
	}

	// The release follower names its project by id (prj_...): fabd answers for an id, this check never does.
	for _, verb := range []string{"wait", "get"} {
		args := []string{"job", verb, "--project", "prj_f624ff0d4ac94bbe60390c6f", "job_0123456789abcdef01234567"}
		if _, stderr, _ := run(outside, args...); strings.Contains(stderr, "no project named") {
			t.Errorf("fab %s: an id was refused as an unknown name: %q", strings.Join(args, " "), stderr)
		}
	}

	// A read of a KNOWN project is not refused by this check (it binds and runs), and a known
	// project bound through the box root NEVER triggers `project.onboard` on `fab config get`.
	onboardSeen = false
	_, stderr, code := run(checkout, "config", "get", "--project", "proj")
	if code == 2 && strings.Contains(stderr, "no project named") {
		t.Errorf("fab config get --project proj (known): refused as unknown: exit %d err %q", code, stderr)
	}
	onboardSeen = false
	out, stderr, code := run(outside, "config", "get", "--project", "boxproj")
	if code != 0 || onboardSeen {
		t.Errorf("fab config get --project boxproj (known box-root): code=%d onboardSeen=%v out=%q err=%q", code, onboardSeen, out, stderr)
	}

	// A first fab test in a new repository still onboards: the write path is unchanged, and never hits the
	// read's "no project named" refusal. A test call from a fresh (unregistered) checkout falls to the
	// unregistered project and onboards it through the box root.
	onboardSeen = false
	_, stderr, code = run(fresh, "test", "--", "true")
	if code == 2 && strings.Contains(stderr, "no project named") {
		t.Errorf("fab test -- true: hit the read's unknown-project refusal: exit %d err %q", code, stderr)
	}
	if !onboardSeen {
		t.Errorf("fab test -- true in a new repository: did not onboard (the write path must still onboard)")
	}

	// With no list of projects (another machine, a new user) this check knows nothing: fabd answers.
	list := filepath.Join(home, "_global", "registry.json")
	for _, body := range []string{"", `{"projects":{}}`, "not json"} {
		if err := os.Remove(list); err != nil && !os.IsNotExist(err) {
			t.Fatal(err)
		}
		if body != "" {
			if err := os.WriteFile(list, []byte(body), 0o644); err != nil {
				t.Fatal(err)
			}
		}
		if _, stderr, _ := run(outside, "config", "get", "--project", "nosuchname"); strings.Contains(stderr, "no project named") {
			t.Errorf("list %q: refused a name with no project to compare it with: %q", body, stderr)
		}
	}
}
