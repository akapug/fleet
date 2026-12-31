package main


import (
	"bytes"
	"io"
	"os"
	"os/exec"
	"path/filepath"
	"reflect"
	"runtime"
	"strings"
	"testing"

	"github.com/akapug/fleet/client/internal/workverbs"
)

// cloneFixture is a source checkout with one commit, a fleet and fab home of its own, and an all-disk mount table: the
// tree is gone at cleanup, so where it sits is no clone's business; the RAM refusal is proved against planted tables.
type cloneFixture struct {
	t            *testing.T
	base, src    string
	store, armed string
	armCalls     []string
}

func newCloneFixture(t *testing.T) *cloneFixture {
	t.Helper()
	base := t.TempDir()
	f := &cloneFixture{t: t, base: base, src: filepath.Join(base, "src"), store: filepath.Join(base, "fab", "_global", ".state", "store")}
	disk := filepath.Join(base, "disk-mounts")
	if err := os.WriteFile(disk, []byte("/dev/root / ext4 rw 0 0\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	mounts, arm := workCloneMounts, workCloneArm
	workCloneMounts = disk
	workCloneArm = func(dst string, out, errw io.Writer) int {
		f.armCalls = append(f.armCalls, dst)
		return 0
	}
	t.Cleanup(func() { workCloneMounts, workCloneArm = mounts, arm })
	for _, dir := range []string{"home", "fleet/_global", "fab/_global"} {
		if err := os.MkdirAll(filepath.Join(base, dir), 0o755); err != nil {
			t.Fatal(err)
		}
	}
	t.Setenv("HOME", filepath.Join(base, "home"))
	t.Setenv("FLEET_HOME", filepath.Join(base, "fleet"))
	t.Setenv("FAB_HOME", filepath.Join(base, "fab"))
	t.Setenv("GIT_CONFIG_NOSYSTEM", "1")
	f.git(base, "init", "-q", "-b", "main", f.src)
	f.git(f.src, "config", "user.name", "fixture")
	f.git(f.src, "config", "user.email", "fixture@example.invalid")
	f.write(filepath.Join(f.src, "top"), "top\n")
	f.write(filepath.Join(f.src, "deep/inner"), "deep/inner\n")
	f.git(f.src, "add", ".")
	f.git(f.src, "commit", "-qm", "one")
	f.git(f.src, "remote", "add", "origin", "https://example.invalid/src.git")
	return f
}

func (f *cloneFixture) write(path, text string) {
	f.t.Helper()
	if err := os.MkdirAll(filepath.Dir(path), 0o755); err != nil {
		f.t.Fatal(err)
	}
	if err := os.WriteFile(path, []byte(text), 0o755); err != nil {
		f.t.Fatal(err)
	}
}

func (f *cloneFixture) git(cwd string, args ...string) string {
	f.t.Helper()
	cmd := exec.Command("git", args...)
	cmd.Dir = cwd
	out, err := cmd.CombinedOutput()
	if err != nil {
		f.t.Fatalf("git %v in %s: %v: %s", args, cwd, err, out)
	}
	return strings.TrimSpace(string(out))
}

// config is a repo-local key's value, or "<unset>".
func (f *cloneFixture) config(where, key string) string {
	cmd := exec.Command("git", "config", "--local", "--get", key)
	cmd.Dir = where
	out, err := cmd.Output()
	if err != nil {
		return "<unset>"
	}
	return strings.TrimSpace(string(out))
}

func (f *cloneFixture) clone(release string, argv ...string) (int, string, string) {
	var out, errw bytes.Buffer
	rc := workClone(argv, release, &out, &errw)
	return rc, out.String(), errw.String()
}

func TestWorkCloneRoutesToTheNativeVerbNotAScript(t *testing.T) {
	handler := routeHandlers["fab work clone"]
	if handler == nil {
		t.Fatal("fab work clone has no handler")
	}
	got := runtime.FuncForPC(reflect.ValueOf(handler).Pointer()).Name()
	if !strings.HasSuffix(got, ".serveWorkClone") {
		t.Fatalf("fab work clone is served by %s, not serveWorkClone", got)
	}
}

func TestWorkCloneHelpWordAnswersTheCloneUsage(t *testing.T) {
	if usage := localUsage("fab work clone"); !strings.HasPrefix(usage, workCloneUsage) {
		t.Fatalf("localUsage(\"fab work clone\") = %q, want it to begin with %q", usage, workCloneUsage)
	}
	if !commandUsage("fab work clone", []string{"--help"}) {
		t.Fatal("commandUsage(\"fab work clone\", [\"--help\"]) returned false")
	}
	// The route table's clone row is this native verb, so a help ask never falls to the read parser: the
	// front's nativeReadHelp refuses it and the commandUsage above answers it.
	table := shippedTable(t)
	verb, _ := table.route("fab", []string{"work", "clone", "--help"})
	if verb != "fab work clone" {
		t.Fatalf("route = %q, want fab work clone", verb)
	}
	if table.nativeReadHelp("fab", []string{"work", "clone", "--help"}) {
		t.Fatal("fab work clone --help was selected for the read parser, which answers unsupported read verb")
	}
	// The path the product takes: the front answers the help word itself, and the read client (planted here as
	// a stub that says it ran) is never reached.
	client := buildClient(t)
	table2 := testTable("new")
	table2["routes"] = map[string]string{"fab work": "new", "fab work clone": "new"}
	estate, entry := plantPair(t, client, table2)
	fab := filepath.Join(filepath.Dir(entry), "fab")
	if err := os.WriteFile(filepath.Join(estate, "releases", testNew, fabcBinary), []byte("#!/bin/sh\necho \"fabc $*\" >&2\nexit 2\n"), 0o755); err != nil {
		t.Fatal(err)
	}
	home := t.TempDir()
	for _, help := range []string{"--help", "-h"} {
		out, stderr, code := runEntry(t, home, fab, helpHomeEnv(home), "work", "clone", help)
		if code != 0 || !strings.HasPrefix(out, workCloneUsage) || strings.Contains(stderr, "fabc") || strings.Contains(stderr+out, "unsupported read verb") {
			t.Errorf("fab work clone %s: code %d out %q stderr %q", help, code, out, stderr)
		}
	}
	// The usage page `fab work --help` answers names clone, the verb the same table's index row lists.
	if page := workverbs.HelpPage(); !strings.Contains(page, "clone SRC [DST]") {
		t.Errorf("the work usage page does not name clone:\n%s", page)
	}
}

func TestWorkCloneParsesTheReviewerRecipeAndNamesItsDestination(t *testing.T) {
	src, dst, rev, extra, err := workCloneParse([]string{"<repo>", "<work>/wt", "--", "--shared"})
	want, _ := filepath.Abs("<work>/wt")
	if err != nil || src != "<repo>" || dst != want || rev != "" || !reflect.DeepEqual(extra, []string{"--shared"}) {
		t.Fatalf("parse = %q %q %q %v %v", src, dst, rev, extra, err)
	}
	for src, name := range map[string]string{"https://example.invalid/a/repo.git": "repo", "host:path/repo/": "repo", "/x/y.git/": "y", "bare": "bare"} {
		_, dst, _, _, err := workCloneParse([]string{src})
		if want, _ := filepath.Abs(name); err != nil || dst != want {
			t.Errorf("%s: dst %q, want %q (%v)", src, dst, want, err)
		}
	}
	if _, _, rev, _, err := workCloneParse([]string{"--view", "origin/main", "s", "d"}); err != nil || rev != "origin/main" {
		t.Fatalf("--view: %q %v", rev, err)
	}
	for _, argv := range [][]string{{"--view", "-x", "s"}, {"--view", "main", "s", "--", "--shared"}, {}, {"a", "b", "c"}} {
		if _, _, _, _, err := workCloneParse(argv); err == nil {
			t.Errorf("%v parsed", argv)
		}
	}
}

func TestWorkCloneUndeclaredSourceIsAPlainCloneWithTheSourcesOrigin(t *testing.T) {
	f := newCloneFixture(t)
	dst := filepath.Join(f.base, "plain")
	rc, out, errw := f.clone("", f.src, dst)
	if rc != 0 {
		t.Fatalf("rc %d: %s", rc, errw)
	}
	if len(f.armCalls) != 0 || !strings.Contains(out, "plain clone") {
		t.Fatalf("armed %v; out %s", f.armCalls, out)
	}
	if got := f.config(dst, "remote.origin.url"); got != "https://example.invalid/src.git" {
		t.Fatalf("origin %s", got)
	}
	if got := f.config(dst, "remote.source.url"); got != f.src {
		t.Fatalf("source %s", got)
	}
	if got := f.config(dst, "fab.guard.birth"); got != "undeclared" {
		t.Fatalf("fab.guard.birth %s", got)
	}
}

func TestWorkCloneCarriesItsSourcesTrunkDeclaration(t *testing.T) {
	f := newCloneFixture(t)
	f.git(f.src, "config", "fab.trunkRef", "refs/heads/master")
	f.git(f.src, "config", "fab.trunkRemote", "origin")
	dst := filepath.Join(f.base, "declared")
	rc, out, errw := f.clone("", f.src, dst)
	if rc != 0 {
		t.Fatalf("rc %d: %s", rc, errw)
	}
	if ref, remote := f.config(dst, "fab.trunkRef"), f.config(dst, "fab.trunkRemote"); ref != "refs/heads/master" || remote != "origin" {
		t.Fatalf("declared %s on %s", ref, remote)
	}
	if !strings.Contains(out, "trunk refs/heads/master on origin, carried from "+f.src) {
		t.Fatal(out)
	}
}

func TestWorkCloneCarriesALocalTrunkAsTheSourceRemote(t *testing.T) {
	f := newCloneFixture(t)
	f.git(f.src, "config", "fab.trunkRef", "refs/heads/main")
	f.git(f.src, "config", "fab.trunkRemote", ".")
	dst := filepath.Join(f.base, "local")
	if rc, _, errw := f.clone("", f.src, dst); rc != 0 {
		t.Fatalf("rc %d: %s", rc, errw)
	}
	if ref, remote := f.config(dst, "fab.trunkRef"), f.config(dst, "fab.trunkRemote"); ref != "refs/heads/main" || remote != "source" {
		t.Fatalf("declared %s on %s", ref, remote)
	}
}

func TestWorkCloneOfAnUndeclaredSourceSaysItHasNoTrunk(t *testing.T) {
	f := newCloneFixture(t)
	dst := filepath.Join(f.base, "bare-trunk")
	rc, out, errw := f.clone("", f.src, dst)
	if rc != 0 {
		t.Fatalf("rc %d: %s", rc, errw)
	}
	if got := f.config(dst, "fab.trunkRef"); got != "<unset>" || !strings.Contains(out, "declares no trunk, so none is carried") {
		t.Fatalf("trunkRef %s; out %s", got, out)
	}
}

// Requires guardverify.patch for the shared verdict types; the fixture runs neither Git nor the installer/verifier.
func TestWorkCloneGuardVerdictControlsExit(t *testing.T) {
	for _, tc := range []struct {
		name   string
		armRC  int
		state  guardState
		reason string
		wantRC int
	}{
		{name: "armed", state: guardArmed},
		{name: "not armed", state: guardNotArmed, reason: "not armed in fixture", wantRC: 1},
		{name: "unknown", state: guardUnknown, reason: "unread in fixture", wantRC: 1},
		{name: "installer failure", armRC: 3, wantRC: 3},
	} {
		t.Run(tc.name, func(t *testing.T) {
			const dst = "/destination"
			var out, errw bytes.Buffer
			var calls []string
			rc := finishGuardedWorkClone(dst, &out, &errw, func(to string, _, _ io.Writer) int {
				calls = append(calls, "arm")
				if to != dst {
					t.Fatalf("arm received %q, want %q", to, dst)
				}
				return tc.armRC
			}, func(repo string) guardVerdict {
				calls = append(calls, "verify")
				if repo != dst {
					t.Fatalf("verified %q, want %q", repo, dst)
				}
				return guardVerdict{State: tc.state, Reason: tc.reason}
			})
			wantCalls := []string{"arm"}
			if tc.armRC == 0 {
				wantCalls = append(wantCalls, "verify")
			}
			if rc != tc.wantRC || !reflect.DeepEqual(calls, wantCalls) || strings.Contains(out.String(), "armed with the leak guard") != (rc == 0) {
				t.Fatalf("rc %d, calls %v, out %q, err %q", rc, calls, out.String(), errw.String())
			}
			if tc.reason != "" && (!strings.Contains(errw.String(), "("+string(tc.state)+"): "+tc.reason) || !strings.Contains(errw.String(), dst)) {
				t.Fatalf("refusal did not name the destination and verdict: %q", errw.String())
			}
			if tc.armRC != 0 && !strings.Contains(errw.String(), "leak guard did NOT take") {
				t.Fatalf("installer failure not reported: %q", errw.String())
			}
		})
	}
}

// A source declares a requirement but need not provide the executable used to satisfy it: the fleet home's live fleetd arms.
func TestWorkCloneArmsFromFleetHomeForSourceGuardDeclaration(t *testing.T) {
	productionArm := workCloneArm
	f := newCloneFixture(t)
	workCloneArm = productionArm
	f.git(f.src, "config", "--local", "fab.guard.profile", "leak")
	dst := filepath.Join(f.base, "dst")
	var guard *guardFixture
	guard, calls := installGuardFixture(t, func([]string, io.Writer) int {
		guard.arm(filepath.Join(dst, ".git", "hooks"), guard.guard)
		return 0
	})
	rc, out, errw := f.clone("", f.src, dst)
	if rc != 0 || !strings.Contains(out, "armed with the leak guard") {
		t.Fatalf("guarded clone: rc %d, out %q, err %q", rc, out, errw)
	}
	want := [][]string{{guard.fleetd, "commit-guard", "install", "--repo", dst, "--apply", "--profile", "leak"}}
	if !reflect.DeepEqual(*calls, want) || !verifyGuardChain(dst).armed() {
		t.Fatalf("installer calls: got %v, want %v; guard readback: %+v", *calls, want, verifyGuardChain(dst))
	}
}

func TestWorkCloneRefusalsByName(t *testing.T) {
	f := newCloneFixture(t)
	if rc, _, errw := f.clone("", "--scratch", f.src, filepath.Join(f.base, "x")); rc != 2 || !strings.Contains(errw, "--scratch is not carried") {
		t.Fatalf("--scratch: rc %d %s", rc, errw)
	}
	if rc, _, _ := f.clone("", "--depth", "1", f.src); rc != 2 {
		t.Fatalf("--depth: rc %d", rc)
	}
	mounts := filepath.Join(f.base, "mounts")
	f.write(mounts, "tmpfs "+f.base+" tmpfs rw 0 0\n")
	if got := volatileMount(filepath.Join(f.base, "y"), mounts); got != "tmpfs" {
		t.Fatalf("on the tmpfs: %q", got)
	}
	if got := volatileMount("/elsewhere/y", mounts); got != "" {
		t.Fatalf("elsewhere: %q", got)
	}
	workCloneMounts = mounts
	dst := filepath.Join(f.base, "on-ram")
	if rc, _, errw := f.clone("", f.src, dst); rc != 1 || !strings.Contains(errw, "RAM-backed tmpfs") {
		t.Fatalf("RAM destination: rc %d %s", rc, errw)
	}
	if _, err := os.Lstat(dst); err == nil {
		t.Fatal("a refused RAM clone left its destination")
	}
}

// A folder can sit on disk by name and in RAM by fact: the resolved path decides.
func TestWorkCloneRefusesALinkOntoRAMLikeTheRAMItself(t *testing.T) {
	f := newCloneFixture(t)
	ram := filepath.Join(f.base, "ram")
	if err := os.MkdirAll(ram, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.Symlink(ram, filepath.Join(f.base, "hot")); err != nil {
		t.Fatal(err)
	}
	real, _ := filepath.EvalSymlinks(ram)
	mounts := filepath.Join(f.base, "mounts")
	f.write(mounts, "tmpfs "+real+" tmpfs rw 0 0\n")
	if got := volatileMount(filepath.Join(f.base, "hot", "y"), mounts); got != "tmpfs" {
		t.Fatalf("through the link: %q", got)
	}
	if got := volatileMount(filepath.Join(f.base, "disk", "y"), mounts); got != "" {
		t.Fatalf("on disk: %q", got)
	}
}

// viewRelease is a release holding this tree's compiled fab client (the mirror's one writer) and the fab.store keys of
// its settings catalog, built once per test binary.
var viewReleaseDir string

func viewRelease(t *testing.T) string {
	t.Helper()
	if viewReleaseDir != "" {
		return viewReleaseDir
	}
	dir, err := os.MkdirTemp("", "workclone-release-")
	if err != nil {
		t.Fatal(err)
	}
	build := exec.Command("go", "build", "-o", filepath.Join(dir, "bin", "fabc-client"), "./cmd/fabc")
	build.Dir = filepath.Join("..", "..")
	if out, err := build.CombinedOutput(); err != nil {
		t.Fatalf("go build ./cmd/fabc: %v: %s", err, out)
	}
	catalog := `{"keys": {}}
`
	if err := os.MkdirAll(filepath.Join(dir, "fleetd"), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(dir, "fleetd", "fab-defaults.json"), []byte(catalog), 0o644); err != nil {
		t.Fatal(err)
	}
	viewReleaseDir = dir
	return dir
}

// viewOrigin gives the source a bare origin the mirror refreshes from.
func (f *cloneFixture) viewOrigin() string {
	remote := filepath.Join(f.base, "origin.git")
	f.git(f.base, "clone", "-q", "--bare", f.src, remote)
	f.git(f.src, "remote", "set-url", "origin", remote)
	return remote
}

// The publisher takes an inert tree builder here: no Git, mirror, or installer.
func TestWorkCloneViewPublication(t *testing.T) {
	for _, tc := range []struct {
		name     string
		preexist bool
		fail     bool
	}{
		{name: "publish"},
		{name: "retain existing directory", preexist: true},
		{name: "discard failed staging", fail: true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			base := t.TempDir()
			parent := filepath.Join(base, "parent")
			if err := os.Mkdir(parent, 0o700); err != nil {
				t.Fatal(err)
			}
			alias := filepath.Join(base, "alias")
			if err := os.Symlink(parent, alias); err != nil {
				t.Fatal(err)
			}
			mounts := filepath.Join(base, "mounts")
			if err := os.WriteFile(mounts, []byte("/dev/root / ext4 rw 0 0\n"), 0o600); err != nil {
				t.Fatal(err)
			}
			dst := filepath.Join(alias, "view")
			if tc.preexist {
				if err := os.Mkdir(dst, 0o700); err != nil {
					t.Fatal(err)
				}
			}
			err := publishWorkCloneView(dst, mounts, func(dir string) error {
				if tc.preexist {
					t.Fatal("populated despite a preexisting destination")
				}
				if err := os.Mkdir(dir, 0o700); err != nil {
					return err
				}
				if err := os.WriteFile(filepath.Join(dir, "marker"), []byte("complete"), 0o600); err != nil {
					return err
				}
				if tc.fail {
					return os.ErrInvalid
				}
				return nil
			})
			if (err != nil) != (tc.preexist || tc.fail) {
				t.Fatalf("publish: %v", err)
			}
			entries, err := os.ReadDir(parent)
			if err != nil {
				t.Fatal(err)
			}
			if tc.fail {
				if len(entries) != 0 {
					t.Fatalf("failed publish left entries: %v", entries)
				}
				return
			}
			if len(entries) != 1 || entries[0].Name() != "view" {
				t.Fatalf("unexpected publication entries: %v", entries)
			}
			files, err := os.ReadDir(dst)
			if err != nil {
				t.Fatal(err)
			}
			if tc.preexist {
				if len(files) != 0 {
					t.Fatalf("preexisting directory changed: %v", files)
				}
			} else if len(files) != 1 || files[0].Name() != "marker" {
				t.Fatalf("staged view did not publish: %v", files)
			}
		})
	}
}

func TestWorkCloneRefusesAmbiguousDestination(t *testing.T) {
	for _, flags := range [][]string{nil, {"--view", "main"}} {
		for _, dst := range []string{"", "../destination"} {
			if _, _, _, _, err := workCloneParse(append(append([]string(nil), flags...), "source", dst)); err == nil {
				t.Fatalf("accepted ambiguous destination %q with %v", dst, flags)
			}
		}
	}
}

func TestWorkCloneViewHasNoBytesPastTheRootAndIsDetached(t *testing.T) {
	f := newCloneFixture(t)
	release := viewRelease(t)
	f.viewOrigin()
	dst := filepath.Join(f.base, "view")
	rc, out, errw := f.clone(release, "--view", "main", f.src, dst)
	if rc != 0 {
		t.Fatalf("rc %d: %s", rc, errw)
	}
	if _, err := os.Stat(filepath.Join(dst, "top")); err != nil {
		t.Fatal("the root's own file is missing")
	}
	if _, err := os.Lstat(filepath.Join(dst, "deep", "inner")); err == nil {
		t.Fatal("a view holds bytes past the root")
	}
	if _, head, _ := strings.Cut(strings.TrimSpace(out), "\t"); head != f.git(f.src, "rev-parse", "HEAD") {
		t.Fatalf("view head %q", out)
	}
	if exec.Command("git", "-C", dst, "symbolic-ref", "-q", "HEAD").Run() == nil {
		t.Fatal("a view is on a branch, not detached")
	}
	alternates, err := os.ReadFile(filepath.Join(dst, ".git", "objects", "info", "alternates"))
	if err != nil || !strings.HasPrefix(strings.TrimSpace(string(alternates)), f.store) {
		t.Fatalf("alternates %q (%v): the view does not borrow the retained store under %s", alternates, err, f.store)
	}
}

func TestWorkCloneNamedViewReadsOriginNotTheSourcesStaleMain(t *testing.T) {
	f := newCloneFixture(t)
	release := viewRelease(t)
	remote := f.viewOrigin()
	other := filepath.Join(f.base, "writer")
	f.git(f.base, "clone", "-q", remote, other)
	f.git(other, "config", "user.name", "fixture")
	f.git(other, "config", "user.email", "fixture@example.invalid")
	f.write(filepath.Join(other, "top"), "new origin\n")
	f.git(other, "commit", "-qam", "two")
	f.git(other, "push", "-q", "origin", "main")
	dst := filepath.Join(f.base, "fresh")
	if rc, _, errw := f.clone(release, "--view", "origin/main", f.src, dst); rc != 0 {
		t.Fatalf("rc %d: %s", rc, errw)
	}
	if f.git(dst, "rev-parse", "HEAD") == f.git(f.src, "rev-parse", "HEAD") || f.git(dst, "show", "HEAD:top") != "new origin" {
		t.Fatal("the view read the source's stale main")
	}
}

func TestWorkCloneUnpublishedRevisionRefusesBeforeCreatingAView(t *testing.T) {
	f := newCloneFixture(t)
	release := viewRelease(t)
	f.viewOrigin()
	f.git(f.src, "commit", "--allow-empty", "-qm", "local only")
	dst := filepath.Join(f.base, "unpublished")
	rc, _, errw := f.clone(release, "--view", f.git(f.src, "rev-parse", "HEAD"), f.src, dst)
	if rc != 1 || !strings.Contains(errw, "push it to origin first") {
		t.Fatalf("rc %d: %s", rc, errw)
	}
	if _, err := os.Lstat(dst); err == nil {
		t.Fatal("an unpublished view left its destination")
	}
}

func TestWorkCloneSharedRefreshesOriginMain(t *testing.T) {
	f := newCloneFixture(t)
	remote := f.viewOrigin()

	// The source's local main is at the first commit.
	f.git(f.src, "push", "-q", "origin", "main")

	// The origin's main moves ahead: a commit that changes a file.
	writer := filepath.Join(f.base, "writer")
	f.git(f.base, "clone", "-q", remote, writer)
	f.git(writer, "config", "user.name", "fixture")
	f.git(writer, "config", "user.email", "fixture@example.invalid")
	f.write(filepath.Join(writer, "top"), "new origin\n")
	f.git(writer, "commit", "-qam", "two")
	f.git(writer, "push", "-q", "origin", "main")

	// The source's local main is still at the first commit, but its origin/main is at the newer commit.
	// Fetch to update the source's origin/main.
	f.git(f.src, "fetch", "-q", "origin")

	// Make a clone of the source with --shared as a clone argument.
	dst := filepath.Join(f.base, "shared")
	rc, _, errw := f.clone("", f.src, dst, "--", "--shared")
	if rc != 0 {
		t.Fatalf("rc %d: %s", rc, errw)
	}

	// The clone's origin/main should be the source's origin/main, not its local main.
	cloneOriginMain := f.git(dst, "rev-parse", "origin/main")
	sourceOriginMain := f.git(f.src, "rev-parse", "origin/main")
	sourceLocalMain := f.git(f.src, "rev-parse", "main")
	t.Logf("clone's origin/main: %s", cloneOriginMain)
	t.Logf("source's origin/main: %s", sourceOriginMain)
	t.Logf("source's local main: %s", sourceLocalMain)
	if cloneOriginMain != sourceOriginMain {
		t.Fatalf("clone's origin/main %s != source's origin/main %s", cloneOriginMain, sourceOriginMain)
	}

	// git diff --name-only origin/main...HEAD should say nothing.
	diff := f.git(dst, "diff", "--name-only", "origin/main...HEAD")
	if diff != "" {
		t.Fatalf("git diff --name-only origin/main...HEAD = %q, want empty", diff)
	}
}
