package main

// The client's disk cushion (diskcushion.go) on the real submit path: run(["test", ...]) and run(["land", ...]) against the
// fake fabd (fabdtest), the settings read through fabsettings over a release tree's catalog (fleetd/fab-defaults.json) and
// a scratch fab home whose _global/settings.json a case writes, and the volume a fake one unless a case reads the real disk.
// The teeth: under disk.cushion.warn_pct nothing is said; between it and disk.cushion.refuse_pct one line is said and the job
// is submitted; at refuse_pct nothing is shipped or submitted and the exit is 2; FAB_DISK_CUSHION=off lets it through and
// logs; a path that does not read is said and the job goes on.

import (
	"encoding/json"
	"io"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/akapug/fleet/client/internal/fabsettings"
)

const gib = int64(1) << 30

// cushionTestCatalog mirrors the disk.cushion.* keys shipped in fleetd/fab-defaults.json (shipped_fab.json) so kept-client
// staging tests run self-contained inside disposable build directories.
const cushionTestCatalog = `{"keys":{
 "disk.cushion.enabled":{"type":"bool","default":true},
 "disk.cushion.warn_pct":{"type":"int","default":90,"min":0,"max":100},
 "disk.cushion.refuse_pct":{"type":"int","default":97,"min":0,"max":100},
 "disk.cushion.warn_min_free_gb":{"type":"int","default":60,"min":0,"max":9223372036854775807},
 "disk.cushion.refuse_min_free_gb":{"type":"int","default":20,"min":0,"max":9223372036854775807},
 "disk.cushion.paths":{"type":"words","default":[],"empty_ok":true}
}}`

// realStatVolume is the real probe; TestMain swaps in a calm fake so no other test in this package reads its node's disk.
var realStatVolume = statVolume

// cushionHome is the scratch fab home TestMain points the cushion's settings at.
var cushionHome string

func TestMain(m *testing.M) {
	home, err := os.MkdirTemp("", "cushion-fab-home-")
	if err != nil {
		panic(err)
	}
	tree, err := os.MkdirTemp("", "cushion-release-tree-")
	if err != nil {
		os.RemoveAll(home)
		panic(err)
	}
	if err := os.MkdirAll(filepath.Join(tree, "fleetd"), 0o755); err != nil {
		os.RemoveAll(home)
		os.RemoveAll(tree)
		panic(err)
	}
	if err := os.WriteFile(filepath.Join(tree, "fleetd", "fab-defaults.json"), []byte(cushionTestCatalog), 0o644); err != nil {
		os.RemoveAll(home)
		os.RemoveAll(tree)
		panic(err)
	}
	cushionHome = home
	cushionSettings = func() (*fabsettings.Reader, error) { return fabsettings.New(tree, cushionHome), nil }
	statVolume = fakeVolume(10)
	cushionLog = func(string) {}
	code := m.Run()
	os.RemoveAll(home)
	os.RemoveAll(tree)
	os.Exit(code)
}

// fakeVolume is a 500 GiB volume at pct percent used (92%: 40 GiB free, 98%: 10 GiB), mounted at /fake, the one device
// every path reads as.
func fakeVolume(pct int64) func(string) (cushionVolume, error) {
	size := 500 * gib
	return fakeSized(size, size-size*pct/100)
}

// fakeSized is a volume of size bytes with avail bytes free.
func fakeSized(size, avail int64) func(string) (cushionVolume, error) {
	return func(string) (cushionVolume, error) {
		return cushionVolume{Mount: "/fake", Size: size, Avail: avail, Dev: 7}, nil
	}
}

// hostSettings writes the scratch fab home's host settings.json for one case.
func hostSettings(t *testing.T, doc map[string]any) {
	t.Helper()
	dir := filepath.Join(cushionHome, "_global")
	if err := os.MkdirAll(dir, 0o755); err != nil {
		t.Fatal(err)
	}
	path := filepath.Join(dir, "settings.json")
	raw, _ := json.Marshal(doc)
	if err := os.WriteFile(path, raw, 0o644); err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { os.Remove(path) })
}

// atPct makes every volume read pct percent used for one case.
func atPct(t *testing.T, pct int64) {
	t.Helper()
	statVolume = fakeVolume(pct)
	t.Cleanup(func() { statVolume = fakeVolume(10) })
}

// cushionRun runs argv against a fresh fake fabd -> stderr, exit code, the ops fabd saw.
func cushionRun(t *testing.T, argv []string) (string, int, []string) {
	t.Helper()
	c := &canned{t: t, jobID: "job_cushion", project: "proj_env"}
	s := setupEnv(t, c.handle)
	old := os.Stderr
	r, w, err := os.Pipe()
	if err != nil {
		t.Fatal(err)
	}
	os.Stderr = w
	done := make(chan []byte)
	go func() { buf, _ := io.ReadAll(r); done <- buf }()
	code := run(argv)
	w.Close()
	os.Stderr = old
	said := string(<-done)
	var ops []string
	for _, request := range s.Seen() {
		ops = append(ops, request.Op)
	}
	return said, code, ops
}

func testArgv(t *testing.T) []string {
	return []string{"test", "--repo", makeGitRepo(t), "--detach", "--", "true"}
}

func submitted(ops []string) bool {
	for _, op := range ops {
		if op == "job.submit" {
			return true
		}
	}
	return false
}

func TestCushionUnderWarnSaysNothingAndSubmits(t *testing.T) {
	atPct(t, 89)
	said, code, ops := cushionRun(t, testArgv(t))
	if code != 0 || !submitted(ops) {
		t.Fatalf("exit %d, ops %v, said %q", code, ops, said)
	}
	if strings.Contains(said, "disk cushion") {
		t.Fatalf("under disk.cushion.warn_pct the cushion spoke: %q", said)
	}
}

func TestCushionBetweenWarnAndRefuseWarnsOnceAndSubmits(t *testing.T) {
	atPct(t, 92)
	said, code, ops := cushionRun(t, testArgv(t))
	if code != 0 || !submitted(ops) {
		t.Fatalf("exit %d, ops %v, said %q", code, ops, said)
	}
	if n := strings.Count(said, "disk cushion"); n != 1 {
		t.Fatalf("%d cushion lines, want 1: %q", n, said)
	}
	for _, words := range []string{"/fake", "92.0% used", "40.00 GiB free", "disk.cushion.warn_pct 90",
		"disk.cushion.warn_min_free_gb 60", "disk.cushion.refuse_pct 97", "disk.cushion.refuse_min_free_gb 20"} {
		if !strings.Contains(said, words) {
			t.Fatalf("the warning does not say %q: %q", words, said)
		}
	}
}

func TestCushionAtRefuseShipsAndSubmitsNothingAndExits2(t *testing.T) {
	atPct(t, 98)
	said, code, ops := cushionRun(t, testArgv(t))
	if code != 2 {
		t.Fatalf("exit %d, want 2: %q", code, said)
	}
	if len(ops) != 0 {
		t.Fatalf("a refused job reached fabd: %v", ops)
	}
	for _, words := range []string{"REFUSED this new job", "/fake", "98.0% used", "10.00 GiB free",
		"disk.cushion.refuse_pct 97", "disk.cushion.refuse_min_free_gb 20", "nothing was shipped or submitted", "running jobs go on", "FAB_DISK_CUSHION=off"} {
		if !strings.Contains(said, words) {
			t.Fatalf("the refusal does not say %q: %q", words, said)
		}
	}
}

func TestCushionRefusesALandToo(t *testing.T) {
	atPct(t, 99)
	repo := makeGitRepo(t)
	said, code, ops := cushionRun(t, []string{"land", "--repo", repo, "--ref", "HEAD", "--detach"})
	if code != 2 || len(ops) != 0 || !strings.Contains(said, "REFUSED this new job") {
		t.Fatalf("exit %d, ops %v, said %q", code, ops, said)
	}
}

func TestCushionLetsAPlanThrough(t *testing.T) {
	atPct(t, 99)
	_, _, ops := cushionRun(t, []string{"test", "--repo", makeGitRepo(t), "--plan", "--", "true"})
	if !submitted(ops) {
		t.Fatalf("a --plan (dry run, no job) was held by the cushion: %v", ops)
	}
}

func TestCushionOverrideLetsOneCallThroughAndLogsIt(t *testing.T) {
	atPct(t, 99)
	var logged []string
	cushionLog = func(line string) { logged = append(logged, line) }
	t.Cleanup(func() { cushionLog = func(string) {} })
	t.Setenv("FAB_DISK_CUSHION", "off")
	said, code, ops := cushionRun(t, testArgv(t))
	if code != 0 || !submitted(ops) {
		t.Fatalf("exit %d, ops %v, said %q", code, ops, said)
	}
	if !strings.Contains(said, "OVERRIDDEN by FAB_DISK_CUSHION=off") || len(logged) != 1 ||
		!strings.Contains(logged[0], "OVERRIDDEN") || strings.Count(logged[0], "99.0% used") != 1 {
		t.Fatalf("the override was not said and logged: said %q, logged %q", said, logged)
	}
	t.Setenv("FAB_DISK_CUSHION", "yes please")
	said, code, ops = cushionRun(t, testArgv(t))
	if code != 2 || submitted(ops) || !strings.Contains(said, "is not off") {
		t.Fatalf("a word other than off overrode: exit %d, ops %v, said %q", code, ops, said)
	}
}

func TestCushionSettingsTuneAndDisableIt(t *testing.T) {
	atPct(t, 80)
	hostSettings(t, map[string]any{"disk.cushion.refuse_pct": 75, "disk.cushion.refuse_min_free_gb": 200})
	if said, code, ops := cushionRun(t, testArgv(t)); code != 2 || submitted(ops) ||
		!strings.Contains(said, "disk.cushion.refuse_pct 75") {
		t.Fatalf("host refuse_pct 75 at 80%%: exit %d, ops %v, said %q", code, ops, said)
	}
	hostSettings(t, map[string]any{"disk.cushion.refuse_pct": 75, "disk.cushion.refuse_min_free_gb": 200,
		"disk.cushion.enabled": false})
	if said, code, ops := cushionRun(t, testArgv(t)); code != 0 || !submitted(ops) || strings.Contains(said, "disk cushion") {
		t.Fatalf("disk.cushion.enabled false: exit %d, ops %v, said %q", code, ops, said)
	}
	hostSettings(t, map[string]any{"disk.cushion.refuse_pct": 100, "disk.cushion.warn_pct": 100})
	atPct(t, 100)
	if said, code, ops := cushionRun(t, testArgv(t)); code != 0 || !submitted(ops) || strings.Contains(said, "disk cushion") {
		t.Fatalf("100 is off: exit %d, ops %v, said %q", code, ops, said)
	}
}

func TestCushionSettingsThatDoNotReadFailOpen(t *testing.T) {
	atPct(t, 99)
	hostSettings(t, map[string]any{"disk.cushion.refuse_pct": "lots"})
	said, code, ops := cushionRun(t, testArgv(t))
	if code != 0 || !submitted(ops) || !strings.Contains(said, "its settings do not read") {
		t.Fatalf("exit %d, ops %v, said %q", code, ops, said)
	}
}

// The real probe, no fake: a missing path is said and skipped (fail open), and a real volume refused by a host setting
// under its own use names its real mount point.
func TestCushionRealDiskMissingPathFailsOpenAndARealVolumeRefuses(t *testing.T) {
	statVolume = realStatVolume
	t.Cleanup(func() { statVolume = fakeVolume(10) })
	missing := filepath.Join(t.TempDir(), "gone", "away")
	hostSettings(t, map[string]any{"disk.cushion.paths": []string{missing}})
	said, code, ops := cushionRun(t, testArgv(t))
	if code != 0 || !submitted(ops) || !strings.Contains(said, missing+" does not read") {
		t.Fatalf("missing path: exit %d, ops %v, said %q", code, ops, said)
	}
	here := t.TempDir()
	v, err := realStatVolume(here)
	real, _ := filepath.EvalSymlinks(here)
	if err != nil || v.Size <= 0 || v.Avail > v.Size || !strings.HasPrefix(real, v.Mount) {
		t.Fatalf("the real probe of %s read %+v, %v", here, v, err)
	}
	hostSettings(t, map[string]any{"disk.cushion.paths": []string{here, missing}, "disk.cushion.refuse_pct": 0,
		"disk.cushion.refuse_min_free_gb": int64(1) << 40}) // past int64 bytes: the floor compares without overflow
	said, code, ops = cushionRun(t, testArgv(t))
	if code != 2 || len(ops) != 0 || !strings.Contains(said, v.Mount+" (holds "+here+")") ||
		!strings.Contains(said, "disk.cushion.refuse_pct 0") {
		t.Fatalf("real volume at refuse_pct 0: exit %d, ops %v, said %q", code, ops, said)
	}
}

// The default paths are the client's own roots, one line per volume however many roots it holds.
func TestCushionDefaultPathsAreTheClientRootsOneVolumeOnce(t *testing.T) {
	atPct(t, 98)
	tmp := t.TempDir()
	t.Setenv("TMPDIR", tmp)
	roots := cushionRoots("/client/root")
	if len(roots) != 2 || roots[0] != tmp || roots[1] != "/client/root" {
		t.Fatalf("roots %v", roots)
	}
	said, code, _ := cushionRun(t, testArgv(t))
	if code != 2 || strings.Count(said, "REFUSED this new job") != 1 || !strings.Contains(said, "(holds "+tmp) {
		t.Fatalf("exit %d, said %q", code, said)
	}
}

func TestShippedCushionDefaults(t *testing.T) {
	pol, err := readCushionPolicy()
	if err != nil || !pol.enabled || pol.warn != 90 || pol.refuse != 97 || pol.warnFree != 60 || pol.refuseFree != 20 ||
		len(pol.paths) != 0 {
		t.Fatalf("shipped disk.cushion.*: %+v, %v", pol, err)
	}
}

// A level holds only with its free floor, so that disk warns (48 < disk.cushion.warn_min_free_gb 60) and refuses
// nothing (48 >= refuse_min_free_gb 20).
func TestCushionAt97PercentWith48GBFreeWarnsAndDoesNotRefuse(t *testing.T) {
	statVolume = fakeSized(1650*gib, 48*gib)
	t.Cleanup(func() { statVolume = fakeVolume(10) })
	said, code, ops := cushionRun(t, testArgv(t))
	if code != 0 || !submitted(ops) || strings.Contains(said, "REFUSED") {
		t.Fatalf("97%% used, 48 GB free was refused: exit %d, ops %v, said %q", code, ops, said)
	}
	if strings.Count(said, "disk cushion") != 1 || !strings.Contains(said, "97.1% used") ||
		!strings.Contains(said, "48.00 GiB free") || !strings.Contains(said, "disk.cushion.warn_min_free_gb 60") {
		t.Fatalf("97%% used, 48 GB free did not warn once: %q", said)
	}
}

// Both halves of a level must hold: a percent past the bar with free space over its floor is not that level, and a small
// free space on a volume under the percent is not either.
func TestCushionLevelNeedsBothThePercentAndTheFreeFloor(t *testing.T) {
	for _, c := range []struct {
		name        string
		size, avail int64
		want        string // "" silent, "warn", "refuse"
	}{
		{"98% used, 30 GiB free: warn only", 1500 * gib, 30 * gib, "warn"},
		{"95% used, 100 GiB free: silent", 2000 * gib, 100 * gib, ""},
		{"50% used, 10 GiB free: silent", 20 * gib, 10 * gib, ""},
		{"99% used, 19 GiB free: refuse", 1900 * gib, 19 * gib, "refuse"},
	} {
		statVolume = fakeSized(c.size, c.avail)
		said, code, ops := cushionRun(t, testArgv(t))
		got := ""
		switch {
		case code == 2 && !submitted(ops) && strings.Contains(said, "REFUSED"):
			got = "refuse"
		case code == 0 && submitted(ops) && strings.Count(said, "disk cushion") == 1:
			got = "warn"
		case code == 0 && submitted(ops) && !strings.Contains(said, "disk cushion"):
			got = ""
		default:
			got = "?"
		}
		if got != c.want {
			t.Errorf("%s: got %q (exit %d, ops %v, said %q)", c.name, got, code, ops, said)
		}
	}
	statVolume = fakeVolume(10)
}
