package main

import (
	"net"
	"os"
	"os/exec"
	"path/filepath"
	"reflect"
	"strings"
	"sync"
	"testing"

	"github.com/akapug/fleet-gen5/go/fabclient"
)

// Lane C teeth (fab client parity, gen3 fabd/client.py cmd_test d343085b0f08): each flag's request JSON, or gen3's
// refusal in its words. Before this lane every one of these lines read "fab: unknown flag".

// laneCServer is a fake fabd naming features in its hello that records each job.submit and answers job.get with job.
type laneCServer struct {
	mu      sync.Mutex
	submits []map[string]any
	checks  []string
	root    string
	sock    string
}

func startLaneC(t *testing.T, features []string, tree string, job map[string]any) *laneCServer {
	t.Helper()
	s := &laneCServer{root: filepath.Join(t.TempDir(), "client-root")}
	server := startFakeServerFeatures(t, s.root, "demo", "repo", features, func(_ net.Conn, req map[string]any) (map[string]any, bool) {
		s.mu.Lock()
		defer s.mu.Unlock()
		switch req["op"] {
		case "source.check":
			s.checks = append(s.checks, fabclient.Str(req["tip"]))
			return map[string]any{"ok": true, "held": true, "tree": tree}, true
		case "job.get":
			if job == nil || req["job"] != job["job_id"] {
				return map[string]any{"ok": false, "error": "NOT_FOUND", "detail": "no such job"}, true
			}
			return map[string]any{"ok": true, "job": job}, true
		case "job.submit":
			s.submits = append(s.submits, req)
			return map[string]any{"ok": true, "job": "job_lanec", "project_id": "demo", "state": "ACCEPTED"}, true
		}
		return map[string]any{"ok": false, "error": "UNKNOWN_OPERATION", "detail": fabclient.Str(req["op"])}, true
	})
	s.sock = server.sock
	return s
}

func (s *laneCServer) run(t *testing.T, repo string, words ...string) (int, string, map[string]any) {
	t.Helper()
	return s.runVerb(t, "test", repo, words...)
}

func (s *laneCServer) runVerb(t *testing.T, verb, repo string, words ...string) (int, string, map[string]any) {
	t.Helper()
	args := append([]string{verb, "--client-root", s.root, "--repo", repo, "--no-snapshot", "--detach", "--quiet"}, words...)
	code, _, stderr := captureRouted(args)
	s.mu.Lock()
	defer s.mu.Unlock()
	if len(s.submits) == 0 {
		return code, stderr, nil
	}
	last := s.submits[len(s.submits)-1]
	s.submits = nil
	return code, stderr, last
}

func headOf(t *testing.T, repo string) string {
	t.Helper()
	out, err := exec.Command("git", "-C", repo, "rev-parse", "HEAD").Output()
	if err != nil {
		t.Fatal(err)
	}
	return strings.TrimSpace(string(out))
}

var closedFabd = []string{fabclient.SubmitFieldsClosed}

func TestLaneCJobIDIsTheKeyUnlessKeyIsNamed(t *testing.T) {
	t.Setenv("FAB_HOME", t.TempDir())
	repo, tree := initGitBranchRepo(t, "main")
	s := startLaneC(t, nil, tree, nil)
	code, stderr, req := s.run(t, repo, "--job-id", "run-7", "--", "true")
	if code != 0 || req == nil || req["key"] != "run-7" {
		t.Fatalf("--job-id: exit %d stderr %q key %v", code, stderr, req["key"])
	}
	if _, _, req = s.run(t, repo, "--job-id", "run-7", "--key", "named", "--", "true"); req["key"] != "named" {
		t.Fatalf("--key stands over --job-id, got %v", req["key"])
	}
}

func TestLaneCObservationAndStateFieldsRideToAClosedFabd(t *testing.T) {
	t.Setenv("FAB_HOME", t.TempDir())
	repo, tree := initGitBranchRepo(t, "main")
	s := startLaneC(t, closedFabd, tree, nil)
	head := headOf(t, repo)
	code, stderr, req := s.run(t, repo, "--control=main", "--cache-results", "--rerun-since", "HEAD", "--state", "receipts",
		"--", "python3", "-m", "unittest", "tests.test_a")
	if code != 0 || req == nil {
		t.Fatalf("exit %d stderr %q", code, stderr)
	}
	want := map[string]any{"control": "main", "cache_results": true, "rerun_since": head, "state": "receipts"}
	for k, v := range want {
		if req[k] != v {
			t.Fatalf("%s = %v, want %v (request %v)", k, req[k], v, req)
		}
	}
	if !strings.Contains(strings.Join(s.checks, " "), head) {
		t.Fatalf("--rerun-since commit was not shipped: source.check asked %v", s.checks)
	}
}

func TestLaneCFieldsNeverReachAFabdThatWouldDropThem(t *testing.T) {
	t.Setenv("FAB_HOME", t.TempDir())
	repo, tree := initGitBranchRepo(t, "main")
	s := startLaneC(t, nil, tree, nil)
	for _, words := range [][]string{
		{"--control", "main", "--", "true"},
		{"--cache-results", "--", "true"},
		{"--rerun-since", "HEAD", "--", "true"},
		{"--state", "receipts", "--", "true"},
		{"--steps", "plan.json"},
	} {
		code, stderr, req := s.run(t, repo, words...)
		if code != fabclient.ExitRefused || req != nil || !strings.Contains(stderr, "UNSERVED") ||
			!strings.Contains(stderr, words[0]) || !strings.Contains(stderr, fabclient.SubmitFieldsClosed) {
			t.Fatalf("%v: exit %d, submitted %v, stderr %q", words, code, req != nil, stderr)
		}
	}
}

func TestLaneCEmptyControlNeverSubmits(t *testing.T) {
	t.Setenv("FAB_HOME", t.TempDir())
	repo, tree := initGitBranchRepo(t, "main")
	for _, features := range [][]string{nil, closedFabd} {
		s := startLaneC(t, features, tree, nil)
		code, stderr, req := s.run(t, repo, "--control=", "--", "true")
		if code != 1 || req != nil || !strings.Contains(stderr, "control must be main") {
			t.Fatalf("empty --control with %v: exit %d submitted %v stderr %q", features, code, req != nil, stderr)
		}
	}
}

func TestLaneCObservationsNeedACleanCheckoutUnlessControl(t *testing.T) {
	t.Setenv("FAB_HOME", t.TempDir())
	repo, tree := initGitBranchRepo(t, "main")
	s := startLaneC(t, closedFabd, tree, nil)
	if err := os.WriteFile(filepath.Join(repo, "dirty.txt"), []byte("x"), 0o644); err != nil {
		t.Fatal(err)
	}
	code, stderr, req := s.run(t, repo, "--cache-results", "--", "true")
	if code != 1 || req != nil || !strings.Contains(stderr,
		"fab: native observations/push qualification require a clean committed checkout (or --control main)") {
		t.Fatalf("dirty --cache-results: exit %d submitted %v stderr %q", code, req != nil, stderr)
	}
	if code, stderr, req = s.run(t, repo, "--cache-results", "--control", "main", "--", "true"); code != 0 || req == nil {
		t.Fatalf("dirty --cache-results --control main: exit %d stderr %q", code, stderr)
	}
}

func TestLaneCStepsAndOnlyAsGen3(t *testing.T) {
	t.Setenv("FAB_HOME", t.TempDir())
	repo, tree := initGitBranchRepo(t, "main")
	s := startLaneC(t, closedFabd, tree, nil)
	for _, c := range []struct {
		words []string
		said  string
	}{
		{[]string{"--only", "unit", "--", "true"}, "fab: --only names steps of a --steps plan; name the plan with --steps FILE"},
		{[]string{"--steps", "plan.json", "--", "true"}, "fab: --steps runs its plan's own commands; drop the command after `--`"},
		{[]string{"--steps", "plan.json", "--open-home"}, "fab: --steps conflicts with --open-home: a step plan runs only its declared reads in its own sandbox; drop one"},
		{[]string{"--steps", "plan.json", "--again", "job_x"}, "fab: --steps conflicts with --again"},
		{[]string{"--steps", "plan.json", "--kind", "BUILD"}, "fab: --steps is a TEST job; drop --kind"},
		{[]string{"--steps", "../plan.json"}, "inside the repository"},
	} {
		code, stderr, req := s.run(t, repo, c.words...)
		if code != 1 || req != nil || !strings.Contains(stderr, c.said) {
			t.Fatalf("%v: exit %d submitted %v stderr %q, want %q", c.words, code, req != nil, stderr, c.said)
		}
	}
	code, stderr, req := s.run(t, repo, "--steps", filepath.Join(repo, "ci", "plan.json"), "--only", "unit", "--only", "lint")
	if code != 0 || req == nil {
		t.Fatalf("--steps: exit %d stderr %q", code, stderr)
	}
	if got := req["argv"]; !reflect.DeepEqual(got, []any{"fab-step-plan", "--only", "unit", "--only", "lint", "ci/plan.json"}) || req["kind"] != "TEST" {
		t.Fatalf("--steps argv %v kind %v", got, req["kind"])
	}
}

func TestLaneCAgainRerunsTheRecordedJobWhereItRan(t *testing.T) {
	t.Setenv("FAB_HOME", t.TempDir())
	t.Setenv("FAB_EXCLUDE_HOSTS", "")
	repo, tree := initGitBranchRepo(t, "main")
	head := headOf(t, repo)
	job := map[string]any{
		"job_id": "job_src", "state": "FAILED", "terminal": true, "node": "n1", "tip": head, "tree": tree,
		"argv": []any{"echo", "again"}, "kind": "TEST", "suite": "smoke", "requires": []any{"arch=x86_64"}, "executor": "node",
		"resources": map[string]any{"cpu_millicores_asked": 1001, "cpu_millicores": 2000, "memory_bytes": 1 << 30, "wall_ms": 60000, "scratch_bytes": 5},
	}
	s := startLaneC(t, nil, tree, job)
	// 12-15 job_082cc7b83998c66a3d31a791: the source's least rides with its asked most, so an elastic 1:64 reruns 1:64,
	// never a 64:64 its node cannot start; an explicit --cores drops it with the most.
	job["resources"] = map[string]any{"cpu_millicores_asked": 64000, "cpu_millicores": 28000, "cpu_min_millicores": 1000}
	if _, stderr, req := s.runVerb(t, "run", repo, "--again", "job_src"); req == nil ||
		req["resources"].(map[string]any)["cpu_millicores"] != float64(64000) || req["resources"].(map[string]any)["cpu_min_millicores"] != float64(1000) {
		t.Fatalf("elastic rerun %v stderr %q", req, stderr)
	}
	if _, _, req := s.runVerb(t, "run", repo, "--again", "job_src", "--cores", "8"); req == nil ||
		req["resources"].(map[string]any)["cpu_millicores"] != float64(8000) || req["resources"].(map[string]any)["cpu_min_millicores"] != nil {
		t.Fatalf("rerun with --cores %v", req)
	}
	job["resources"] = map[string]any{"cpu_millicores_asked": 1001, "cpu_millicores": 2000, "memory_bytes": 1 << 30, "wall_ms": 60000, "scratch_bytes": 5}
	code, stderr, req := s.runVerb(t, "run", repo, "--slots", "4", "--again", "job_src")
	if code != 0 || req == nil {
		t.Fatalf("--again: exit %d stderr %q", code, stderr)
	}
	placement, _ := req["placement"].(map[string]any)
	resources, _ := req["resources"].(map[string]any)
	if req["tip"] != head || req["tree"] != tree || !reflect.DeepEqual(req["argv"], []any{"echo", "again"}) || req["kind"] != "TEST" || req["suite"] != "smoke" ||
		placement["host"] != "n1" || placement["strict"] != "rerun where job_src ran" || placement["executor"] != "node" ||
		!reflect.DeepEqual(placement["requires"], []any{"arch=x86_64"}) {
		t.Fatalf("rerun request %v", req)
	}
	if resources["cpu_millicores"] != float64(1001) || resources["memory_bytes"] != float64(1<<30) || resources["wall_ms"] != float64(60000) {
		t.Fatalf("rerun resources %v", resources)
	}
	if _, ok := req["supersede_key"]; ok {
		t.Fatalf("a rerun supersedes only by a named key, got %v", req["supersede_key"])
	}
	// An explicit option stands over its own field; a command after -- replaces the argv.
	if _, _, req = s.runVerb(t, "run", repo, "--again", "job_src", "--kind", "BUILD", "--suite", "other", "--cores", "2", "--wall-min", "2", "--", "echo", "other"); req == nil ||
		!reflect.DeepEqual(req["argv"], []any{"echo", "other"}) || req["kind"] != "BUILD" || req["suite"] != "other" ||
		req["resources"].(map[string]any)["cpu_millicores"] != float64(2000) || req["resources"].(map[string]any)["wall_ms"] != float64(120000) || req["resources"].(map[string]any)["memory_bytes"] != float64(1<<30) {
		t.Fatalf("rerun with options %v", req)
	}
}

func TestLaneCRoutedSelectionNeverBecomesCargoArgv(t *testing.T) {
	t.Setenv("FAB_HOME", t.TempDir())
	repo, tree := initGitBranchRepo(t, "main")
	s := startLaneC(t, nil, tree, nil)
	for _, c := range []struct {
		words []string
		said  string
	}{
		{[]string{"--plan"}, "no-write preview"},
		{[]string{"--focus"}, "native module selection"},
		{[]string{"--volume", "data"}, "cannot guarantee a node data mount"},
		{[]string{"--slots", "--plan"}, "--slots needs a value"},
	} {
		code, stderr, req := s.runVerb(t, "build", repo, c.words...)
		if code == 0 || req != nil || !strings.Contains(stderr, c.said) {
			t.Fatalf("%v: exit %d submitted %v stderr %q", c.words, code, req, stderr)
		}
	}
	code, stderr, req := s.runVerb(t, "run", repo, "--slots", "4", "--suite", "smoke")
	if code != 0 || req == nil || req["suite"] != "smoke" || req["kind"] != nil || req["argv"] != nil {
		t.Fatalf("bare run suite must inherit both kind and argv: exit %d submitted %v stderr %q", code, req, stderr)
	}
}

func TestLaneCAgainReadsTheRecordedRootEvenWithinTheSameProject(t *testing.T) {
	t.Setenv("FAB_HOME", t.TempDir())
	t.Setenv("FAB_EXCLUDE_HOSTS", "")
	repo, tree := initGitBranchRepo(t, "main")
	source := startLaneC(t, nil, tree, map[string]any{
		"job_id": "job_src", "state": "SUCCEEDED", "terminal": true, "node": "n1", "tip": headOf(t, repo),
		"tree": tree, "argv": []any{"true"}, "kind": "TEST",
	})
	if err := fabclient.RecordJobRoot("job_src", source.root, "demo", "repo"); err != nil {
		t.Fatal(err)
	}
	destination := startLaneC(t, nil, tree, nil)
	// The current call's socket override must not shadow the recorded root on the fallback read.
	t.Setenv("FABD_SOCKET", destination.sock)
	t.Setenv("FABD_TOKEN_FILE", filepath.Join(destination.root, "token"))
	code, stderr, req := destination.run(t, repo, "--again", "job_src")
	source.mu.Lock()
	defer source.mu.Unlock()
	if code != 0 || req == nil || req["project"] != "demo" || len(source.submits) != 0 {
		t.Fatalf("exit %d stderr %q destination %v source submits %v", code, stderr, req, source.submits)
	}
}

func TestLaneCAgainRefusesAsGen3(t *testing.T) {
	t.Setenv("FAB_HOME", t.TempDir())
	repo, tree := initGitBranchRepo(t, "main")
	head := headOf(t, repo)
	base := func(over map[string]any) map[string]any {
		job := map[string]any{"job_id": "job_src", "state": "SUCCEEDED", "terminal": true, "node": "n1", "tip": head,
			"tree": tree, "argv": []any{"true"}, "kind": "TEST"}
		for k, v := range over {
			job[k] = v
		}
		return job
	}
	for _, c := range []struct {
		job   map[string]any
		words []string
		env   string
		said  string
	}{
		{base(nil), []string{"--again", "job_src", "--host", "n2"}, "", "fab: --again conflicts with --host: the rerun takes its commit, tree and node from job_src; drop one"},
		{base(nil), []string{"--again", "job_src", "--kind", "LAND"}, "", "fab: --again reruns tests, builds and runs; --kind LAND would land again"},
		{base(nil), []string{"--again", "job_other"}, "", "fab: --again job_other: fabd has no such job in project demo"},
		{base(map[string]any{"terminal": false, "state": "RUNNING"}), []string{"--again", "job_src"}, "", "fab: --again job_src: the job is RUNNING, not finished"},
		{base(map[string]any{"node": nil}), []string{"--again", "job_src"}, "", "the job never ran on a node"},
		{base(map[string]any{"kind": "LAND"}), []string{"--again", "job_src"}, "", "the job is a LAND"},
		{base(map[string]any{"placement": map[string]any{"volumes": []string{"data"}}}), []string{"--again", "job_src"}, "", "cannot guarantee the recorded placement.volumes"},
		{base(map[string]any{"placement": map[string]any{"volumes": []string{}}, "volumes": []string{"data"}}), []string{"--again", "job_src"}, "", "cannot guarantee the recorded placement.volumes"},
		{base(map[string]any{"argv": nil, "suite": "would-run-current-suite"}), []string{"--again", "job_src"}, "", "names no command"},
		{base(map[string]any{"argv": []any{"echo", 3}}), []string{"--again", "job_src"}, "", "names no command"},
		{base(map[string]any{"tree": strings.Repeat("d", 40)}), []string{"--again", "job_src"}, "", "and --tree names"},
		{base(map[string]any{"input": strings.Repeat("ab", 32)}), []string{"--again", "job_src"}, "", "the job ran with an --input (abababababab)"},
		{base(map[string]any{"tip": strings.Repeat("c", 40)}), []string{"--again", "job_src"}, "", "does not hold its tip"},
		{base(nil), []string{"--again", "job_src"}, "n0, n1", "fab: --again job_src: FAB_EXCLUDE_HOSTS names n1, the node it ran on; unset it for this rerun"},
	} {
		t.Setenv("FAB_EXCLUDE_HOSTS", c.env)
		s := startLaneC(t, nil, tree, c.job)
		code, stderr, req := s.run(t, repo, c.words...)
		if code != 1 || req != nil || !strings.Contains(stderr, c.said) {
			t.Fatalf("%v: exit %d submitted %v stderr %q, want %q", c.words, code, req != nil, stderr, c.said)
		}
	}
}
