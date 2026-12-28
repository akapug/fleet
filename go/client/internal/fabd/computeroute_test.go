package fabd

import (
	"bytes"
	"encoding/json"
	"fmt"
	"net"
	"os"
	"os/exec"
	"path/filepath"
	"reflect"
	"strings"
	"sync/atomic"
	"testing"
	"time"

	"github.com/akapug/fleet/client/internal/proto"
)

// fakeRouteFabd starts a minimal unix-socket fabd stub speaking the length-prefixed JSON wire protocol.
func fakeRouteFabd(t *testing.T, handler func(op string, fields map[string]any) map[string]any) string {
	t.Helper()
	dir, err := os.MkdirTemp("/tmp", "fab-route-fabd-")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { os.RemoveAll(dir) })
	sock := filepath.Join(dir, "fabd.sock")
	ln, err := net.Listen("unix", sock)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { ln.Close() })
	go func() {
		for {
			c, err := ln.Accept()
			if err != nil {
				return
			}
			go func(conn net.Conn) {
				defer conn.Close()
				if _, err := readDoc(conn); err != nil {
					return
				}
				_ = proto.WriteFrame(conn, map[string]any{"ok": true, "proto": Proto, "server": "test-fabd"})
				req, err := readDoc(conn)
				if err != nil {
					return
				}
				op, _ := req["op"].(string)
				reply := handler(op, req)
				if reply == nil {
					reply = map[string]any{"ok": false, "error": "NOT_FOUND", "detail": "no handler"}
				}
				_ = proto.WriteFrame(conn, reply)
			}(c)
		}
	}()
	return sock
}

func writeRouteFile(t *testing.T, path, body string) {
	t.Helper()
	if err := os.MkdirAll(filepath.Dir(path), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(path, []byte(body), 0o644); err != nil {
		t.Fatal(err)
	}
}

func gitInitRepo(t *testing.T, dir string) string {
	t.Helper()
	gitBin, err := exec.LookPath("git")
	if err != nil {
		t.Skip("no git")
	}
	cmd := exec.Command(gitBin, "init", "-q", dir)
	cmd.Env = append(os.Environ(), "GIT_CONFIG_GLOBAL=/dev/null")
	if out, err := cmd.CombinedOutput(); err != nil {
		t.Fatalf("git init %s: %v %s", dir, err, out)
	}
	return gitBin
}

func clearFabdEnv(t *testing.T, home string) {
	t.Helper()
	t.Setenv("FLEET_HOME", home)
	t.Setenv("FAB_HOME", "")
	t.Setenv("MELD_HOME", "")
	t.Setenv("HOME", home)
	t.Setenv("FABD_CLIENT_ROOT", "")
	t.Setenv("FABD_SOCKET", "")
	t.Setenv("FABD_TOKEN_FILE", "")
	t.Setenv("FABD_PROJECT", "")
	t.Setenv("FABD_REPO", "")
}

func TestComputeRouteColdUnboundCalls(t *testing.T) {
	home := t.TempDir()
	clearFabdEnv(t, home)

	checkout := filepath.Join(t.TempDir(), "proj")
	gitInitRepo(t, checkout)
	outside := t.TempDir()

	job := "job_0123456789abcdef01234567"
	sock := fakeRouteFabd(t, func(op string, fields map[string]any) map[string]any {
		if op == "job.get" && fields["job"] == job {
			return map[string]any{"ok": true, "job": map[string]any{"state": "SUCCEEDED", "terminal": true}}
		}
		return map[string]any{"ok": false, "error": "NOT_FOUND", "detail": "no such job"}
	})
	token := filepath.Join(t.TempDir(), "token")
	writeRouteFile(t, token, "tok\n")

	own := filepath.Join(home, "proj", "fabd-client")
	box := filepath.Join(home, "_global", "fabd-client")
	held := filepath.Join(home, "held", "fabd-client")
	heldConf, _ := json.Marshal(map[string]string{
		"socket": sock, "token_file": token, "project": "held", "repo": "held",
	})
	registry, _ := json.Marshal(map[string]any{
		"projects": map[string]any{
			"proj": map[string]any{"name": "proj", "path": checkout, "kind": "git"},
		},
	})
	writeRouteFile(t, filepath.Join(own, routeClientFile), "{}")
	writeRouteFile(t, filepath.Join(box, routeClientFile), "{}")
	writeRouteFile(t, filepath.Join(held, routeClientFile), string(heldConf))
	writeRouteFile(t, filepath.Join(home, "_global", "registry.json"), string(registry))

	origWD, err := os.Getwd()
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = os.Chdir(origWD) })

	for _, tc := range []struct {
		name        string
		dir         string
		args        []string
		wantRoot    string
		wantDialect string
	}{
		{"test in checkout", checkout, []string{"test", "--", "true"}, own, "runner"},
		{"job list in checkout", checkout, []string{"job", "list"}, own, "runner"},
		{"test --repo from outside", outside, []string{"test", "--repo", checkout, "--", "true"}, own, "runner"},
		{"nodes in checkout", checkout, []string{"nodes"}, own, "runner"},
		{"nodes outside", outside, []string{"nodes"}, box, "runner"},
		{"capacity outside", outside, []string{"capacity", "--json"}, box, "runner"},
		{"bare status in checkout", checkout, []string{"status"}, own, "runner"},
		{"job get held", outside, []string{"job", "get", job}, held, "runner"},
		{"status --job held", outside, []string{"status", "--job", job}, held, "runner"},
		{"tail host job held", outside, []string{"tail", "node-b", job}, held, "runner"},
		{"book list in checkout", checkout, []string{"book", "list"}, own, ""},
		{"whoami in checkout", checkout, []string{"whoami"}, own, ""},
	} {
		t.Run(tc.name, func(t *testing.T) {
			if err := os.Chdir(tc.dir); err != nil {
				t.Fatal(err)
			}
			d := ResolveCall(tc.args, RouteOptions{})
			if d.ExitCode != 0 || d.Refusal != "" {
				t.Fatalf("ResolveCall(%v) refused: exit=%d msg=%q", tc.args, d.ExitCode, d.Refusal)
			}
			if d.Root != tc.wantRoot {
				t.Fatalf("ResolveCall(%v) root = %q, want %q", tc.args, d.Root, tc.wantRoot)
			}
			if d.Env["FABD_CLIENT_ROOT"] != tc.wantRoot {
				t.Fatalf("FABD_CLIENT_ROOT = %q, want %q", d.Env["FABD_CLIENT_ROOT"], tc.wantRoot)
			}
			if d.Env["FABD_DIALECT"] != tc.wantDialect {
				t.Fatalf("FABD_DIALECT = %q, want %q", d.Env["FABD_DIALECT"], tc.wantDialect)
			}
		})
	}

	// Job read recorded the root holding the job in job-roots.json.
	cache, err := os.ReadFile(filepath.Join(home, "_global", ".state", "job-roots.json"))
	if err != nil || !strings.Contains(string(cache), held) {
		t.Fatalf("job-roots cache after job read: err=%v body=%q", err, cache)
	}

	// Unheld job exits on fabd_route.unknown_exit (90) and refuses cleanly.
	if err := os.Chdir(outside); err != nil {
		t.Fatal(err)
	}
	unheld := ResolveCall([]string{"job", "get", "job_ffffffffffffffffffffffff"}, RouteOptions{})
	if unheld.ExitCode != 90 || !strings.Contains(unheld.Refusal, "UNKNOWN: no enrolled fabd client root could read") {
		t.Fatalf("unheld job: exit=%d refusal=%q", unheld.ExitCode, unheld.Refusal)
	}

	// Unregistered workflow verb refuses with exit 2.
	unregLand := ResolveCall([]string{"land", "--", "true"}, RouteOptions{})
	if unregLand.ExitCode != 2 || !strings.Contains(unregLand.Refusal, "is no registered project's checkout") {
		t.Fatalf("unregistered land: exit=%d refusal=%q", unregLand.ExitCode, unregLand.Refusal)
	}

	book := ResolveCall([]string{"book", "list"}, RouteOptions{})
	if book.ExitCode != 0 || book.Refusal != "" || book.Root != box {
		t.Fatalf("unregistered book: exit=%d root=%q refusal=%q, want exit=0 root=%q", book.ExitCode, book.Root, book.Refusal, box)
	}
	if book.Env["FABD_CLIENT_ROOT"] != box {
		t.Fatalf("unregistered book FABD_CLIENT_ROOT=%q, want %q", book.Env["FABD_CLIENT_ROOT"], box)
	}
	if v := book.Env["FABD_PROJECT"]; v != "" {
		t.Fatalf("unregistered book binds FABD_PROJECT=%q; a booking is a box's, not a project's", v)
	}

	// With no enrolled root anywhere, the booking says why instead of silently booking nothing.
	bare := t.TempDir()
	clearFabdEnv(t, bare)
	if err := os.Chdir(t.TempDir()); err != nil {
		t.Fatal(err)
	}
	noRoot := ResolveCall([]string{"book", "list"}, RouteOptions{})
	if noRoot.ExitCode != 2 || !strings.Contains(noRoot.Refusal, "holds no fabd-client.json") {
		t.Fatalf("book with no box root: exit=%d refusal=%q", noRoot.ExitCode, noRoot.Refusal)
	}
}

func TestComputeRouteProjectResolutionAndBoxOnboarding(t *testing.T) {
	home := t.TempDir()
	clearFabdEnv(t, home)

	var onboardCalls atomic.Int32
	sock := fakeRouteFabd(t, func(op string, fields map[string]any) map[string]any {
		if op == "project.onboard" {
			onboardCalls.Add(1)
			return map[string]any{"ok": true, "onboarded": true}
		}
		return map[string]any{"ok": false, "error": "NOT_FOUND", "detail": "unknown op"}
	})
	token := filepath.Join(t.TempDir(), "token")
	writeRouteFile(t, token, "tok\n")

	box := filepath.Join(home, "_global", "fabd-client")
	boxConf, _ := json.Marshal(map[string]string{"socket": sock, "token_file": token, "project": "box", "repo": "box"})
	writeRouteFile(t, filepath.Join(box, routeClientFile), string(boxConf))

	// Primary repo registered with a GitHub origin; clone with HTTPS URL resolves via normalized remote.
	mainRepo := filepath.Join(t.TempDir(), "alpha-main")
	gitBin := gitInitRepo(t, mainRepo)
	runGit := func(dir string, args ...string) {
		cmd := exec.Command(gitBin, append([]string{"-C", dir}, args...)...)
		cmd.Env = append(os.Environ(), "GIT_CONFIG_GLOBAL=/dev/null")
		if out, err := cmd.CombinedOutput(); err != nil {
			t.Fatalf("git %v in %s: %v %s", args, dir, err, out)
		}
	}
	runGit(mainRepo, "remote", "add", "origin", "git@example.com:ExampleOrg/AlphaRepo.git")

	cloneRepo := filepath.Join(t.TempDir(), "alpha-clone")
	gitInitRepo(t, cloneRepo)
	runGit(cloneRepo, "remote", "add", "origin", "https://example.com/exampleorg/alpharepo/")

	registry, _ := json.Marshal(map[string]any{
		"projects": map[string]any{
			"alpha": map[string]any{"name": "alpha", "path": mainRepo, "kind": "git"},
		},
	})
	writeRouteFile(t, filepath.Join(home, "_global", "registry.json"), string(registry))

	s, err := NewRouteState("")
	if err != nil {
		t.Fatal(err)
	}
	proj, err := s.ProjectOf(cloneRepo)
	if err != nil || proj != "alpha" {
		t.Fatalf("ProjectOf(cloneRepo) = %q, %v; want alpha", proj, err)
	}

	// Box-root onboarding resolves alpha -> FABD_PROJECT=alpha, writes fabd-onboarded.json.
	root, bound, refusal, err := s.Resolve("alpha", true)
	if err != nil || refusal != "" {
		t.Fatalf("Resolve(alpha) err=%v refusal=%q", err, refusal)
	}
	if root != box || bound["FABD_PROJECT"] != "alpha" || bound["FABD_REPO"] != "alpha" {
		t.Fatalf("Resolve(alpha) = (%q, %v), want box+alpha", root, bound)
	}
	if onboardCalls.Load() != 1 {
		t.Fatalf("project.onboard calls = %d, want 1", onboardCalls.Load())
	}
	recName, err := s.RecordedName("alpha", box)
	if err != nil || recName != "alpha" {
		t.Fatalf("RecordedName(alpha) = %q, %v; want alpha", recName, err)
	}

	// Rung wait broker resolves canonical binding WITHOUT calling project.onboard.
	before := onboardCalls.Load()
	root2, bound2, refusal2, err := s.ResolveBinding("alpha", true, false)
	if err != nil || refusal2 != "" || root2 != box || bound2["FABD_PROJECT"] != "alpha" {
		t.Fatalf("ResolveBinding(no onboard) = (%q, %v, %q, %v)", root2, bound2, refusal2, err)
	}
	if onboardCalls.Load() != before {
		t.Fatalf("broker ResolveBinding triggered onboard (%d -> %d)", before, onboardCalls.Load())
	}

	// Invalid ATOM or reserved-prefix project name hashes under fabd-n-<base32>.
	hashed, err := s.FabdName("bad/project name")
	if err != nil || !strings.HasPrefix(hashed, "fabd-n-") || !fabdAtom.MatchString(hashed) {
		t.Fatalf("FabdName(invalid) = %q, %v", hashed, err)
	}
	reserved, err := s.FabdName("fabd-n-already")
	if err != nil || !strings.HasPrefix(reserved, "fabd-n-") || reserved == "fabd-n-already" {
		t.Fatalf("FabdName(reserved) = %q, %v", reserved, err)
	}
}

func TestComputeRouteRefusalsAndFailClosed(t *testing.T) {
	home := t.TempDir()
	clearFabdEnv(t, home)

	// 1. Partial env refusal (FABD_PROJECT set with no client root / socket).
	t.Setenv("FABD_PROJECT", "proj")
	d := ResolveCall([]string{"test", "--", "true"}, RouteOptions{})
	if d.ExitCode != 2 || !strings.Contains(d.Refusal, "FABD_PROJECT is set with no FABD_CLIENT_ROOT or FABD_SOCKET") {
		t.Fatalf("partial env: exit=%d refusal=%q", d.ExitCode, d.Refusal)
	}
	t.Setenv("FABD_PROJECT", "")

	// 2. Explicit --client-root with missing or flag value refuses with exit 2.
	d = ResolveCall([]string{"test", "--client-root", "--repo", "x"}, RouteOptions{})
	if d.ExitCode != 2 || !strings.Contains(d.Refusal, "--client-root needs a directory") {
		t.Fatalf("bad --client-root: exit=%d refusal=%q", d.ExitCode, d.Refusal)
	}

	// 3. Explicit --client-root bypasses discovery and passes through cleanly.
	d = ResolveCall([]string{"test", "--client-root", "/explicit/root", "--", "true"}, RouteOptions{})
	if d.ExitCode != 0 || d.Refusal != "" || d.Root != "/explicit/root" {
		t.Fatalf("explicit --client-root: %+v", d)
	}

	// 4. fabd.route = "off" (invalid choice) fails closed with exit 2.
	writeRouteFile(t, filepath.Join(home, "proj", "settings.json"), `{"fabd.route": "off"}`)
	s, err := NewRouteState("")
	if err != nil {
		t.Fatal(err)
	}
	if _, _, _, err := s.Resolve("proj", false); err == nil {
		t.Fatal("expected fabd.route=off to fail closed")
	}

	// 5. Missing own root AND missing box root refuses with enrollment guidance.
	writeRouteFile(t, filepath.Join(home, "noroot", "settings.json"), `{"fabd.route": "test"}`)
	_, _, refusal, err := s.Resolve("noroot", false)
	if err != nil || !strings.Contains(refusal, "has no fabd client root of its own") {
		t.Fatalf("missing roots: err=%v refusal=%q", err, refusal)
	}

	// 6. Corrupt settings.json fails closed rather than silently defaulting.
	writeRouteFile(t, filepath.Join(home, "badjson", "settings.json"), `{not-json`)
	if _, _, _, err := s.Resolve("badjson", false); err == nil {
		t.Fatal("expected corrupt settings.json to fail closed")
	}

	// 7. Non-job read without job_<24hex> refuses with exit 2.
	d = ResolveCall([]string{"tail", "node-a"}, RouteOptions{})
	if d.ExitCode != 2 || !strings.Contains(d.Refusal, "name a fabd job") {
		t.Fatalf("tail without job id: exit=%d refusal=%q", d.ExitCode, d.Refusal)
	}

	// 8. nodeRead with no enrolled roots anywhere refuses with exit 2.
	d = ResolveCall([]string{"nodes"}, RouteOptions{})
	if d.ExitCode != 2 || !strings.Contains(d.Refusal, "no fabd client root under this box's fab home") {
		t.Fatalf("nodes with no roots: exit=%d refusal=%q", d.ExitCode, d.Refusal)
	}

	// 9. Help asks bypass binding cleanly.
	d = ResolveCall([]string{"test", "--help"}, RouteOptions{})
	if d.ExitCode != 0 || d.Refusal != "" {
		t.Fatalf("help ask refused: %+v", d)
	}
}

func TestHostFormIsRoutewrapsRewrite(t *testing.T) {
	t.Parallel()
	for _, c := range []struct {
		args []string
		want string
	}{
		{[]string{"node-a", "test", "--", "true"}, "test --host node-a --strict named node in the verb -- true"},
		{[]string{"node-a", "run", "--strict", "why", "--", "make"}, "run --host node-a --strict why -- make"},
		{[]string{"node-a", "test", "--fallback", "--", "make"}, "test --host node-a --fallback -- make"},
		{[]string{"node-a", "--isolated-home", "--", "bash", "-c", "x"}, "test --host node-a --strict named node in the verb --isolated-home -- bash -c x"},
		{[]string{"node-a", "--", "make"}, "test --host node-a --strict named node in the verb -- make"},
		{[]string{"tail", "node-a"}, ""},
		{[]string{"node-a", "status"}, ""},
	} {
		if got := strings.Join(HostForm(c.args), " "); got != c.want {
			t.Errorf("HostForm(%v) = %q, want %q", c.args, got, c.want)
		}
	}
}

func TestRoleFormRewritesRolePin(t *testing.T) {
	t.Parallel()
	sock := fakeRouteFabd(t, func(op string, fields map[string]any) map[string]any {
		if op == "node.pin" && fields["word"] == "build-primary" {
			return map[string]any{"ok": true, "kind": "role"}
		}
		if op == "node.pin" && fields["word"] == "host-a" {
			return map[string]any{"ok": true, "kind": "host"}
		}
		return map[string]any{"ok": false, "error": "NOT_FOUND", "detail": "unknown"}
	})
	root := t.TempDir()
	token := filepath.Join(t.TempDir(), "token")
	writeRouteFile(t, token, "tok\n")
	conf, _ := json.Marshal(map[string]string{"socket": sock, "token_file": token, "project": "p", "repo": "r"})
	writeRouteFile(t, filepath.Join(root, routeClientFile), string(conf))

	got := RoleForm([]string{"test", "--host", "build-primary", "--strict", "named node in the verb", "--", "true"}, root)
	want := "test --role build-primary -- true"
	if strings.Join(got, " ") != want {
		t.Fatalf("RoleForm(role) = %q, want %q", strings.Join(got, " "), want)
	}
	if hostOnly := RoleForm([]string{"test", "--host", "host-a", "--", "true"}, root); hostOnly != nil {
		t.Fatalf("RoleForm(host) = %v, want nil", hostOnly)
	}
}

func TestModuleRunnerSwapsTheOneEngineStep(t *testing.T) {
	home := t.TempDir()
	clearFabdEnv(t, home)
	writeRouteFile(t, filepath.Join(home, "proj", "settings.json"), `{"fabd.module_runner": ["-m", "tests"]}`)

	s, err := NewRouteState("")
	if err != nil {
		t.Fatal(err)
	}
	step := `FAB_GATESLICE_LEAKS=fail timeout 600 python3 "$FAB_AUDIT_ENGINE" --serial "$1" >"$2/$1.log" 2>&1; rc=$?;`
	line := []string{"test", "--host", "node-a", "--", "bash", "-c", "pre; " + step + " post"}
	got, refused, err := s.ModuleRunner(line, "proj")
	if err != nil || refused != "" {
		t.Fatalf("ModuleRunner: %v %q", err, refused)
	}
	want := `pre; timeout 600 python3 -m tests "$1" >"$2/$1.log" 2>&1; rc=$?; post`
	if got[len(got)-1] != want {
		t.Errorf("swapped step %q, want %q", got[len(got)-1], want)
	}
	if got, _, _ := s.ModuleRunner(line, "other"); got[len(got)-1] != line[len(line)-1] {
		t.Errorf("project with no runner kept engine step: %q", got[len(got)-1])
	}
	twice := append(append([]string(nil), line[:len(line)-1]...), step+" "+step)
	if _, refused, _ := s.ModuleRunner(twice, "proj"); !strings.Contains(refused, "(2 found)") {
		t.Errorf("two engine steps: %q", refused)
	}
}

func TestJobRootProbeCacheAndBoundedVariants(t *testing.T) {
	home := t.TempDir()
	clearFabdEnv(t, home)

	origFast, origPatience := probeFast, probePatience
	probeFast, probePatience = 300*time.Millisecond, 500*time.Millisecond
	t.Cleanup(func() { probeFast, probePatience = origFast, origPatience })

	job := "job_abcdef0123456789abcdef01"
	var otherProbes atomic.Int32
	boxSock := fakeRouteFabd(t, func(op string, fields map[string]any) map[string]any {
		if op == "job.get" && fields["job"] == job && fields["project"] == "p2" {
			return map[string]any{"ok": true, "job": map[string]any{"state": "RUNNING"}}
		}
		return map[string]any{"ok": false, "error": "NOT_FOUND", "detail": "not here"}
	})
	otherSock := fakeRouteFabd(t, func(op string, fields map[string]any) map[string]any {
		otherProbes.Add(1)
		return map[string]any{"ok": false, "error": "NOT_FOUND", "detail": "not here"}
	})
	token := filepath.Join(t.TempDir(), "token")
	writeRouteFile(t, token, "tok\n")

	box := filepath.Join(home, "_global", "fabd-client")
	other := filepath.Join(home, "other", "fabd-client")
	boxConf, _ := json.Marshal(map[string]string{"socket": boxSock, "token_file": token, "project": "box", "repo": "box"})
	otherConf, _ := json.Marshal(map[string]string{"socket": otherSock, "token_file": token, "project": "other", "repo": "other"})
	writeRouteFile(t, filepath.Join(box, routeClientFile), string(boxConf))
	writeRouteFile(t, filepath.Join(other, routeClientFile), string(otherConf))

	onb, _ := json.Marshal(map[string]any{"root": RealPath(box), "project": "p2", "onboarded": true})
	writeRouteFile(t, filepath.Join(home, "p2", routeOnboardedFile), string(onb))

	s, err := NewRouteState("")
	if err != nil {
		t.Fatal(err)
	}
	root, bound := s.RootHolding(job, "")
	if root != box || bound["FABD_PROJECT"] != "p2" {
		t.Fatalf("RootHolding(first) = (%q, %v), want (%q, p2)", root, bound, box)
	}

	// Second lookup hits cached job-roots.json first without probing other root.
	otherBefore := otherProbes.Load()
	root2, bound2 := s.RootHolding(job, "")
	if root2 != box || bound2["FABD_PROJECT"] != "p2" {
		t.Fatalf("RootHolding(cached) = (%q, %v), want (%q, p2)", root2, bound2, box)
	}
	if otherProbes.Load() != otherBefore {
		t.Fatalf("cached lookup probed other root (%d -> %d)", otherBefore, otherProbes.Load())
	}
}

func TestComputeRouteWorktreeAmbiguousRemoteAndSettingsUntil(t *testing.T) {
	home := t.TempDir()
	clearFabdEnv(t, home)

	// Linked git worktree resolves to its parent registered project.
	mainRepo := filepath.Join(t.TempDir(), "wt-main")
	gitBin := gitInitRepo(t, mainRepo)
	runGit := func(dir string, args ...string) {
		cmd := exec.Command(gitBin, append([]string{"-C", dir}, args...)...)
		cmd.Env = append(os.Environ(), "GIT_CONFIG_GLOBAL=/dev/null")
		if out, err := cmd.CombinedOutput(); err != nil {
			t.Fatalf("git %v in %s: %v %s", args, dir, err, out)
		}
	}
	writeRouteFile(t, filepath.Join(mainRepo, "README"), "hi\n")
	runGit(mainRepo, "add", "README")
	runGit(mainRepo, "-c", "user.name=t", "-c", "user.email=t@example.com", "commit", "-qm", "init")
	linkedWT := filepath.Join(t.TempDir(), "wt-linked")
	runGit(mainRepo, "worktree", "add", "-q", "-b", "wt-branch", linkedWT)

	// Two registered projects sharing one remote make remote-based lookup ambiguous -> "".
	dupA := filepath.Join(t.TempDir(), "dup-a")
	dupB := filepath.Join(t.TempDir(), "dup-b")
	dupClone := filepath.Join(t.TempDir(), "dup-clone")
	for _, d := range []string{dupA, dupB, dupClone} {
		gitInitRepo(t, d)
		runGit(d, "remote", "add", "origin", "https://example.com/org/shared.git")
	}

	registry, _ := json.Marshal(map[string]any{
		"projects": map[string]any{
			"wtproj": map[string]any{"name": "wtproj", "path": mainRepo, "kind": "git"},
			"dup-a":  map[string]any{"name": "dup-a", "path": dupA, "kind": "git"},
			"dup-b":  map[string]any{"name": "dup-b", "path": dupB, "kind": "git"},
		},
	})
	writeRouteFile(t, filepath.Join(home, "_global", "registry.json"), string(registry))

	// Expired _settings_until reverts to prior (when prior_present=true) or default (when false).
	writeRouteFile(t, filepath.Join(home, "wtproj", "settings.json"), `{
		"fabd.route": "land",
		"_settings_until": {
			"fabd.route": {"value": "land", "until": 1, "prior_present": true, "prior": "test"}
		}
	}`)
	// Custom fabd_route.unknown_exit in fleet global settings.
	writeRouteFile(t, filepath.Join(home, "_global", "settings.json"), `{"fabd_route.unknown_exit": 91}`)

	s, err := NewRouteState("")
	if err != nil {
		t.Fatal(err)
	}
	if proj, err := s.ProjectOf(linkedWT); err != nil || proj != "wtproj" {
		t.Fatalf("ProjectOf(linkedWT) = %q, %v; want wtproj", proj, err)
	}
	if proj, err := s.ProjectOf(dupClone); err != nil || proj != "" {
		t.Fatalf("ProjectOf(ambiguous clone) = %q, %v; want empty", proj, err)
	}
	if routeVal, err := s.Setting(routeKey, "wtproj"); err != nil || routeVal != "test" {
		t.Fatalf("expired _settings_until fabd.route = %v, %v; want test", routeVal, err)
	}
	if exitCode, err := RouteUnknownExit(""); err != nil || exitCode != 91 {
		t.Fatalf("RouteUnknownExit() = %d, %v; want 91", exitCode, err)
	}

	// Out-of-range fabd_route.unknown_exit falls back to catalog default 90.
	writeRouteFile(t, filepath.Join(home, "_global", "settings.json"), `{"fabd_route.unknown_exit": 999}`)
	if exitCode, err := RouteUnknownExit(""); err != nil || exitCode != 90 {
		t.Fatalf("RouteUnknownExit(out-of-range) = %d, %v; want 90", exitCode, err)
	}
}

func TestComputeRouteOnboardEdgeCasesAndCollision(t *testing.T) {
	home := t.TempDir()
	clearFabdEnv(t, home)

	sock := fakeRouteFabd(t, func(op string, fields map[string]any) map[string]any {
		if op == "project.onboard" {
			switch fields["project"] {
			case "already":
				return map[string]any{"ok": true, "unchanged": "already: already onboarded"}
			case "denied":
				return map[string]any{"ok": false, "error": "FORBIDDEN", "detail": "not allowed"}
			}
		}
		return map[string]any{"ok": false, "error": "NOT_FOUND", "detail": "unknown"}
	})
	token := filepath.Join(t.TempDir(), "token")
	writeRouteFile(t, token, "tok\n")

	box := filepath.Join(home, "_global", "fabd-client")
	boxConf, _ := json.Marshal(map[string]string{"socket": sock, "token_file": token, "project": "box", "repo": "box"})
	writeRouteFile(t, filepath.Join(box, routeClientFile), string(boxConf))

	// Sibling project "legacy" already holds fabd project name "taken" on box root.
	onb, _ := json.Marshal(map[string]any{"root": RealPath(box), "project": "taken", "onboarded": true})
	writeRouteFile(t, filepath.Join(home, "legacy", routeOnboardedFile), string(onb))

	// Named own project + door deduplication fixtures.
	ownP := filepath.Join(home, "ownp", "fabd-client")
	dupDoorA := filepath.Join(home, "door-a", "fabd-client")
	dupDoorB := filepath.Join(home, "door-b", "fabd-client")
	writeRouteFile(t, filepath.Join(ownP, routeClientFile), `{"socket":"/tmp/own.sock"}`)
	writeRouteFile(t, filepath.Join(dupDoorA, routeClientFile), `{"gateway":{"host":"h1","port":8724}}`)
	writeRouteFile(t, filepath.Join(dupDoorB, routeClientFile), `{"gateway":{"host":"h1","port":8724}}`)

	s, err := NewRouteState("")
	if err != nil {
		t.Fatal(err)
	}

	// Unchanged answer succeeds and writes fabd-onboarded.json with onboarded=false.
	if refused := s.Onboard("already", box, "already"); refused != "" {
		t.Fatalf("Onboard(unchanged) refused: %q", refused)
	}
	raw, err := os.ReadFile(filepath.Join(home, "already", routeOnboardedFile))
	if err != nil || !strings.Contains(string(raw), `"onboarded":false`) {
		t.Fatalf("unchanged onboarding record: err=%v body=%q", err, raw)
	}

	// Refused answer fails closed naming the refusal.
	if refused := s.Onboard("denied", box, "denied"); !strings.Contains(refused, "FORBIDDEN: not allowed") {
		t.Fatalf("Onboard(refused) = %q, want FORBIDDEN", refused)
	}

	// Sibling collision in BoxName refuses before contacting fabd.
	if _, err := s.BoxName("taken", box); err == nil || !strings.Contains(err.Error(), "already recorded for legacy") {
		t.Fatalf("BoxName(collision) err = %v, want sibling collision error", err)
	}

	// NamedOwnProject accepts ownp, ignores _global and missing roots.
	if got := s.NamedOwnProject([]string{"test", "--project", "ownp", "--", "true"}); got != "ownp" {
		t.Fatalf("NamedOwnProject(ownp) = %q", got)
	}
	if got := s.NamedOwnProject([]string{"test", "--project", "_global", "--", "true"}); got != "" {
		t.Fatalf("NamedOwnProject(_global) = %q, want empty", got)
	}

	// EnrolledRoots deduplicates door-a and door-b sharing gateway (h1, 8724).
	enrolled := s.EnrolledRoots()
	doorCount := 0
	for _, r := range enrolled {
		if r == dupDoorA || r == dupDoorB {
			doorCount++
		}
	}
	if doorCount != 1 {
		t.Fatalf("EnrolledRoots() duplicated same gateway door: %v", enrolled)
	}

	// Host-first ResolveCall rewrites node-a -- true and binds unregistered scratch via own/box root.
	scratchOwn := filepath.Join(home, "scratch", "fabd-client")
	writeRouteFile(t, filepath.Join(scratchOwn, routeClientFile), "{}")
	d := ResolveCall([]string{"node-a", "--", "true"}, RouteOptions{})
	if d.ExitCode != 0 || strings.Join(d.Line, " ") != "test --host node-a --strict named node in the verb -- true" {
		t.Fatalf("ResolveCall(host-first) = exit=%d line=%v refusal=%q", d.ExitCode, d.Line, d.Refusal)
	}

	// ResolveServe refuses unknown verbs with exit 2.
	if bad := s.ResolveServe([]string{"mystery"}, os.Getenv); bad.ExitCode != 2 || !strings.Contains(bad.Refusal, "not in fleet 0.1 yet") {
		t.Fatalf("ResolveServe(mystery) = %+v", bad)
	}

	// Probe boundMax cap emits stderr note when variants exceed routewrap.job_root_bound_max.
	writeRouteFile(t, filepath.Join(home, "_global", "settings.json"), `{"routewrap.job_root_bound_max": 1}`)
	for _, name := range []string{"v1", "v2"} {
		rec, _ := json.Marshal(map[string]any{"root": RealPath(box), "project": name, "onboarded": true})
		writeRouteFile(t, filepath.Join(home, name, routeOnboardedFile), string(rec))
	}
	var capErr bytes.Buffer
	s2, err := NewRouteState("")
	if err != nil {
		t.Fatal(err)
	}
	s2.Stderr = &capErr
	origFast, origPat := probeFast, probePatience
	probeFast, probePatience = 200*time.Millisecond, 300*time.Millisecond
	t.Cleanup(func() { probeFast, probePatience = origFast, origPat })
	if r, _ := s2.RootHolding("job_999999999999999999999999", ""); r != "" {
		t.Fatalf("unexpected root for nonexistent job: %q", r)
	}
	if !strings.Contains(capErr.String(), "routewrap.job_root_bound_max") {
		t.Fatalf("expected boundMax cap note on stderr, got %q", capErr.String())
	}
}

// The job lives under a box-root project past routewrap.job_root_bound_max, and the job-roots index either misses
// it or holds fabd's canonical prj_ id, which no discovered variant spells. Every job read resolves it.
func TestJobRootResolvesPastTheBoundCapAndFromTheIndexedCanonicalProject(t *testing.T) {
	home := t.TempDir()
	clearFabdEnv(t, home)
	origFast, origPatience := probeFast, probePatience
	probeFast, probePatience = 300*time.Millisecond, 500*time.Millisecond
	t.Cleanup(func() { probeFast, probePatience = origFast, origPatience })

	const far, indexed, absent = "job_00000000000000000000aaaa", "job_00000000000000000000bbbb", "job_00000000000000000000cccc"
	held := map[string]string{far: "p11", indexed: "p10"}
	var asks atomic.Int32
	var refusal atomic.Bool
	sock := fakeRouteFabd(t, func(op string, fields map[string]any) map[string]any {
		if op != "job.get" {
			return map[string]any{"ok": false, "error": "UNKNOWN_OPERATION", "detail": op}
		}
		asks.Add(1)
		if refusal.Load() {
			return map[string]any{"ok": false, "error": "FORBIDDEN", "detail": "credential revoked"}
		}
		project, _ := fields["project"].(string)
		owner, ok := held[fields["job"].(string)]
		switch {
		case project == "":
			return map[string]any{"ok": false, "error": "FORBIDDEN", "detail": "DENIED"}
		case !ok:
			return map[string]any{"ok": false, "error": "NOT_FOUND", "detail": "no such job"}
		case project == owner || project == "prj_"+owner:
			return map[string]any{"ok": true, "job": map[string]any{"state": "RUNNING", "project": "prj_" + owner}}
		}
		return map[string]any{"ok": false, "error": "FORBIDDEN", "detail": "DENIED"}
	})
	token := filepath.Join(t.TempDir(), "token")
	writeRouteFile(t, token, "tok\n")
	box := filepath.Join(home, "_global", "fabd-client")
	boxConf, _ := json.Marshal(map[string]string{"socket": sock, "token_file": token, "project": "box", "repo": "box"})
	writeRouteFile(t, filepath.Join(box, routeClientFile), string(boxConf))
	for i := range 12 {
		name := fmt.Sprintf("p%02d", i)
		onb, _ := json.Marshal(map[string]any{"root": RealPath(box), "project": name, "onboarded": true})
		writeRouteFile(t, filepath.Join(home, name, routeOnboardedFile), string(onb))
	}
	index := filepath.Join(home, "_global", ".state", "job-roots.json")
	if err := RecordJobRoot(indexed, box, "prj_p10", "repo10"); err != nil {
		t.Fatal(err)
	}

	s, err := NewRouteState("")
	if err != nil {
		t.Fatal(err)
	}
	var said bytes.Buffer
	s.Stderr = &said

	// Not indexed, and its project (p11, the 12th variant) sorts past the cap of 8.
	if root, bound := s.RootHolding(far, ""); root != box || bound["FABD_PROJECT"] != "p11" {
		t.Fatalf("RootHolding(past the cap) = (%q, %v), want (%q, p11); stderr %q", root, bound, box, said.String())
	}
	if rec, ok := LookupJobRoot(far); !ok || rec.Project != "p11" || RealPath(rec.Root) != RealPath(box) {
		t.Fatalf("index after the sweep = (%+v, %v), want the box root under p11", rec, ok)
	}
	// The next read goes straight to the indexed binding.
	asks.Store(0)
	if root, bound := s.RootHolding(far, ""); root != box || bound["FABD_PROJECT"] != "p11" || asks.Load() != 1 {
		t.Fatalf("RootHolding(indexed sweep hit) = (%q, %v) after %d asks, want (%q, p11) after 1", root, bound, asks.Load(), box)
	}

	// Indexed under the canonical id no variant carries: asked once, as recorded.
	asks.Store(0)
	if root, bound := s.RootHolding(indexed, ""); root != box || bound["FABD_PROJECT"] != "prj_p10" || bound["FABD_REPO"] != "repo10" || asks.Load() != 1 {
		t.Fatalf("RootHolding(indexed prj_ id) = (%q, %v) after %d asks, want (%q, prj_p10/repo10) after 1", root, bound, asks.Load(), box)
	}

	asks.Store(0)
	said.Reset()
	if root, _ := s.RootHolding(absent, ""); root != "" {
		t.Fatalf("RootHolding(absent) = %q, want none", root)
	}
	if n := asks.Load(); n != 9 {
		t.Fatalf("absent job asked %d times, want 9 (unbound + the first 8 variants)", n)
	}
	if !strings.Contains(said.String(), boundMaxKey) {
		t.Fatalf("absent job: want the cap note, got %q", said.String())
	}
	if !strings.Contains(said.String(), absent+" not found under 8 of its 12 project bindings") || strings.Contains(said.String(), "refused") {
		t.Fatalf("absent job: want a not-found note, got %q", said.String())
	}

	// A stale index entry counts as one of the bound asks, not a tenth call.
	if err := RecordJobRoot(absent, box, "prj_stale", ""); err != nil {
		t.Fatal(err)
	}
	asks.Store(0)
	if root, _ := s.RootHolding(absent, ""); root != "" || asks.Load() != 9 {
		t.Errorf("stale indexed miss: root %q after %d asks, want none after 9", root, asks.Load())
	}
	// Pre-lookup refusals don't establish that more bindings could find the job.
	refusal.Store(true)
	asks.Store(0)
	if root, _ := s.RootHolding(absent, ""); root != "" || asks.Load() != 9 {
		t.Errorf("pre-lookup refusal: root %q after %d asks, want none after 9", root, asks.Load())
	}
	refusal.Store(false)

	// kill, job get, job wait, job log and status share the resolver.
	if err := os.Remove(index); err != nil {
		t.Fatal(err)
	}
	for _, args := range [][]string{{"kill", far}, {"job", "get", far}, {"job", "wait", far}, {"job", "log", far}, {"status", "--job", far}} {
		d := ResolveCall(args, RouteOptions{})
		if d.ExitCode != 0 || d.Root != box || d.Env["FABD_PROJECT"] != "p11" {
			t.Fatalf("ResolveCall(%v) = exit %d root %q env %v refusal %q", args, d.ExitCode, d.Root, d.Env, d.Refusal)
		}
	}

	// --project names the binding to ask first, before the root's unbound ask and its other bindings. A named project
	// that does not hold the job is a first ask, never a filter: the job is still found where it lives.
	for _, tc := range []struct {
		named string
		asks  int32
	}{{"p11", 1}, {"p03", 0}} {
		if err := os.Remove(index); err != nil {
			t.Fatal(err)
		}
		asks.Store(0)
		args := []string{"job", "get", far, "--project", tc.named}
		d := ResolveCall(args, RouteOptions{})
		if d.ExitCode != 0 || d.Root != box || d.Env["FABD_PROJECT"] != "p11" {
			t.Fatalf("ResolveCall(%v) = exit %d root %q env %v refusal %q", args, d.ExitCode, d.Root, d.Env, d.Refusal)
		}
		if tc.asks > 0 && asks.Load() != tc.asks {
			t.Fatalf("ResolveCall(%v) asked fabd %d times, want %d (the named binding first)", args, asks.Load(), tc.asks)
		}
	}
}

func TestRouteSettingsWordsDeltaResolvesDefaultAndProject(t *testing.T) {
	dir := t.TempDir()
	tree := filepath.Join(dir, "tree")
	home := filepath.Join(dir, "fab")
	if err := os.MkdirAll(filepath.Join(tree, "fleetd"), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.MkdirAll(filepath.Join(home, "_global"), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.MkdirAll(filepath.Join(home, "proj"), 0o755); err != nil {
		t.Fatal(err)
	}
	cat := `{"keys":{"dispatch.class_first":{"type":"words","scope":"project","default":["a","b","c"],"empty_ok":true}}}`
	if err := os.WriteFile(filepath.Join(tree, "fleetd", "fab-defaults.json"), []byte(cat), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(home, "_global", "settings.json"), []byte(`{"dispatch.class_first":{"add":["d"],"drop":["b"]}}`), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(home, "proj", "settings.json"), []byte(`{"dispatch.class_first":{"add":["e"],"drop":["a"]}}`), 0o644); err != nil {
		t.Fatal(err)
	}
	r := newRouteSettings(tree, home)
	got, err := r.Setting("dispatch.class_first", "proj")
	if err != nil {
		t.Fatalf("Setting: %v", err)
	}
	want := []any{"c", "d", "e"}
	if !reflect.DeepEqual(got, want) {
		t.Fatalf("project delta = %#v, want %#v", got, want)
	}
}

func TestNamedProjectIsAskedFirstAndAloneIsEnough(t *testing.T) {
	home := t.TempDir()
	clearFabdEnv(t, home)
	origFast, origPatience := probeFast, probePatience
	probeFast, probePatience = 300*time.Millisecond, 500*time.Millisecond
	t.Cleanup(func() { probeFast, probePatience = origFast, origPatience })

	const job, named = "job_00000000000000000000dd01", "p99"
	var asks atomic.Int32
	// The job lives under named's own root, under its own name. Every other binding answers NOT_FOUND.
	sock := fakeRouteFabd(t, func(op string, fields map[string]any) map[string]any {
		if op != "job.get" {
			return map[string]any{"ok": false, "error": "UNKNOWN_OPERATION", "detail": op}
		}
		asks.Add(1)
		project, _ := fields["project"].(string)
		if project == named {
			return map[string]any{"ok": true, "job": map[string]any{"state": "RUNNING", "project": "prj_" + named}}
		}
		return map[string]any{"ok": false, "error": "NOT_FOUND", "detail": "no such job"}
	})
	token := filepath.Join(t.TempDir(), "token")
	writeRouteFile(t, token, "tok\n")
	box := filepath.Join(home, "_global", "fabd-client")
	boxConf, _ := json.Marshal(map[string]string{"socket": sock, "token_file": token, "project": "box", "repo": "box"})
	writeRouteFile(t, filepath.Join(box, routeClientFile), string(boxConf))
	// The box root carries 12 project bindings, so the cap of 8 leaves four unasked.
	for i := range 12 {
		bind := fmt.Sprintf("p%02d", i)
		onb, _ := json.Marshal(map[string]any{"root": RealPath(box), "project": bind, "onboarded": true})
		writeRouteFile(t, filepath.Join(home, bind, routeOnboardedFile), string(onb))
	}
	own := filepath.Join(home, named, "fabd-client")
	ownConf, _ := json.Marshal(map[string]string{"socket": sock, "token_file": token, "project": named, "repo": named})
	writeRouteFile(t, filepath.Join(own, routeClientFile), string(ownConf))
	// The index points at the box root: the root that sent a job last.
	if err := RecordJobRoot(job, box, "prj_box", "box"); err != nil {
		t.Fatal(err)
	}

	s, err := NewRouteState("")
	if err != nil {
		t.Fatal(err)
	}
	var said bytes.Buffer
	s.Stderr = &said

	// The named project is asked once, under its own name, and found.
	if root, bound := s.RootHolding(job, named); RealPath(root) != RealPath(own) || bound["FABD_PROJECT"] != named {
		t.Fatalf("RootHolding(%s, %q) = (%q, %v), want the named root under %q; stderr %q", job, named, root, bound, named, said.String())
	}
	if n := asks.Load(); n != 1 {
		t.Fatalf("named project asked %d times, want 1 (its own binding, first and alone); stderr %q", asks.Load(), said.String())
	}
	// Control: without --project the job is still found, by the walk the index did not stop.
	asks.Store(0)
	if root, _ := s.RootHolding(job, ""); RealPath(root) != RealPath(own) {
		t.Fatalf("RootHolding(%s, \"\") = %q, want the named root too; stderr %q", job, root, said.String())
	}
}
