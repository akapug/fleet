package main

import (
	"encoding/json"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"
)

// checkout makes a git checkout whose origin is `remote`.
func checkout(t *testing.T, remote string) string {
	t.Helper()
	dir := t.TempDir()
	for _, argv := range [][]string{{"init", "-q"}, {"remote", "add", "origin", remote}} {
		if out, err := exec.Command("git", append([]string{"-C", dir}, argv...)...).CombinedOutput(); err != nil {
			t.Fatalf("git %v: %v %s", argv, err, out)
		}
	}
	return dir
}

func clientRoot(t *testing.T) string {
	t.Helper()
	root := t.TempDir()
	if err := os.WriteFile(filepath.Join(root, "fabd-client.json"), []byte(`{"socket": "/nonexistent"}`), 0o600); err != nil {
		t.Fatal(err)
	}
	return root
}

func enroll(t *testing.T, home string, projects map[string]fabEnrollment) {
	t.Helper()
	raw, _ := json.Marshal(map[string]any{"projects": projects})
	if err := os.MkdirAll(filepath.Join(home, "_global"), 0o700); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(home, "_global", fabRoutesFile), raw, 0o600); err != nil {
		t.Fatal(err)
	}
}

func freshFabEnv(t *testing.T) string {
	t.Helper()
	home := t.TempDir()
	t.Setenv("HOME", home)
	t.Setenv("FLEET_HOME", home)
	for _, name := range append([]string{"FABD_CLIENT_ROOT", "FABD_SOCKET"}, fabPartialEnv...) {
		t.Setenv(name, "")
		os.Unsetenv(name)
	}
	return home
}

// P5: `fab land` binds project A's client root while project B binds none, with one table routing it new. Since 11-08 both
// are served here by land/lander.py, `fab land`'s one path: it hands A's bound call to fabd's land and lands B's lane itself.
func TestFabLandRoutesOneProjectAndLeavesTheOther(t *testing.T) {
	home := freshFabEnv(t)
	rootA := clientRoot(t)
	enroll(t, home, map[string]fabEnrollment{
		"a": {Remote: "github.com/akapug/project-a", ClientRoot: rootA, Verbs: []string{"fab land"}}})
	repoA := checkout(t, "git@github.com:akapug/project-a.git")
	repoB := checkout(t, "https://github.com/akapug/project-b")
	var table routeTable
	raw, _ := json.Marshal(map[string]any{"routes": map[string]string{"fab land": "new", "fab test": "new"}})
	if err := json.Unmarshal(raw, &table); err != nil {
		t.Fatal(err)
	}

	args := []string{"land", "--repo", repoA, "--tip", testNew}
	verb, route := table.route("fab", args)
	bound, err := fabBinding("fab", verb, route, args)
	if err != nil || !bound || os.Getenv("FABD_CLIENT_ROOT") != rootA {
		t.Fatalf("project A did not bind its client root: bound=%v err=%v root=%q", bound, err, os.Getenv("FABD_CLIENT_ROOT"))
	}
	if door := table.door("fab", verb, route, args); door != doorServe {
		t.Fatalf("project A's fab land went %s, not to fabd", door)
	}

	os.Unsetenv("FABD_CLIENT_ROOT")
	args = []string{"land", "--repo=" + repoB, "--tip", testNew}
	verb, route = table.route("fab", args)
	bound, err = fabBinding("fab", verb, route, args)
	if err != nil || bound || os.Getenv("FABD_CLIENT_ROOT") != "" {
		t.Fatalf("project B was bound: bound=%v err=%v", bound, err)
	}
	if door := table.door("fab", verb, route, args); door != doorServe {
		t.Fatalf("project B's fab land went %s, not to land/lander.py", door)
	}

	// The enrollment names fab land only: A's fab test stays where the table and environment put it.
	args = []string{"test", "--repo", repoA}
	verb, route = table.route("fab", args)
	if bound, err = fabBinding("fab", verb, route, args); err != nil || bound {
		t.Fatalf("project A's fab test was bound by a fab land enrollment: bound=%v err=%v", bound, err)
	}
}

func TestExactNativeReadRoutesRetainTheirNounsEnrollment(t *testing.T) {
	home := freshFabEnv(t)
	root := clientRoot(t)
	enroll(t, home, map[string]fabEnrollment{
		"a": {Remote: "github.com/akapug/project-a", ClientRoot: root, Verbs: []string{"fab gate", "fab ci", "fab cell"}}})
	repo := checkout(t, "https://github.com/akapug/project-a.git")
	for _, verb := range []string{"fab gate list", "fab gate show", "fab ci show", "fab cell status"} {
		os.Unsetenv("FABD_CLIENT_ROOT")
		args := append(strings.Fields(verb)[1:], "--repo", repo)
		bound, err := fabBinding("fab", verb, routeNew, args)
		if err != nil || !bound || os.Getenv("FABD_CLIENT_ROOT") != root {
			t.Fatalf("%s lost its enrollment: bound=%v err=%v root=%q", verb, bound, err, os.Getenv("FABD_CLIENT_ROOT"))
		}
	}
	os.Unsetenv("FABD_CLIENT_ROOT")
	if bound, err := fabBinding("fab", "fab ci trunk", routeNew, []string{"ci", "trunk", "--repo", repo}); err != nil || bound {
		t.Fatalf("the script keeper borrowed native history's enrollment: bound=%v err=%v", bound, err)
	}
}

func TestPartialFabdEnvironmentRefusesInsteadOfGuessing(t *testing.T) {
	home := freshFabEnv(t)
	enroll(t, home, map[string]fabEnrollment{
		"a": {Remote: "github.com/akapug/project-a", ClientRoot: clientRoot(t), Verbs: []string{"fab land"}}})
	repoA := checkout(t, "https://github.com/akapug/project-a.git")
	for _, name := range fabPartialEnv {
		t.Run(name, func(t *testing.T) {
			t.Setenv(name, "x")
			defer os.Unsetenv(name)
			bound, err := fabBinding("fab", "fab land", routeNew, []string{"land", "--repo", repoA})
			if err == nil || bound || !strings.Contains(err.Error(), name) {
				t.Fatalf("a lone %s did not refuse: bound=%v err=%v", name, bound, err)
			}
			if os.Getenv("FABD_CLIENT_ROOT") != "" {
				t.Fatal("a refusal still bound a client root")
			}
		})
	}
}

func TestEnrollmentThatCannotBeFollowedRefuses(t *testing.T) {
	home := freshFabEnv(t)
	repo := checkout(t, "https://github.com/akapug/project-a")
	for name, projects := range map[string]map[string]fabEnrollment{
		"two projects, one remote": {
			"a": {Remote: "github.com/akapug/project-a", ClientRoot: clientRoot(t), Verbs: []string{"fab land"}},
			"b": {Remote: "git@github.com:akapug/project-a.git", ClientRoot: clientRoot(t), Verbs: []string{"fab land"}}},
		"no client file": {"a": {Remote: "github.com/akapug/project-a", ClientRoot: t.TempDir(), Verbs: []string{"fab land"}}},
		"relative root":  {"a": {Remote: "github.com/akapug/project-a", ClientRoot: "rel", Verbs: []string{"fab land"}}},
	} {
		t.Run(name, func(t *testing.T) {
			enroll(t, home, projects)
			if bound, err := fabBinding("fab", "fab land", routeNew, []string{"land", "--repo", repo}); err == nil || bound {
				t.Fatalf("followed an enrollment it should refuse: bound=%v err=%v", bound, err)
			}
		})
	}
	if err := os.WriteFile(filepath.Join(home, "_global", fabRoutesFile), []byte("{"), 0o600); err != nil {
		t.Fatal(err)
	}
	if _, err := fabBinding("fab", "fab land", routeNew, []string{"land", "--repo", repo}); err == nil {
		t.Fatal("an enrollment that won't read was taken as none")
	}
}

func TestRepositoryOfReadsEverySpellingOfOneRemote(t *testing.T) {
	for _, url := range []string{"git@github.com:example/project.git", "https://github.com/example/project",
		"ssh://git@github.com/example/project.git", "https://x@GitHub.com/example/project/", "github.com/example/project"} {
		if got := repositoryOf(url); got != "github.com/example/project" {
			t.Errorf("%s -> %q", url, got)
		}
	}
	for _, url := range []string{"/srv/git/repo.git", "https://github.com/akapug/a/b", "", "github.com/../x"} {
		if got := repositoryOf(url); got != "" {
			t.Errorf("%s -> %q, want none", url, got)
		}
	}
}
