package main

import (
	"os"
	"path/filepath"
	"regexp"
	"slices"
	"strings"
	"testing"

	"github.com/akapug/fleet/client/internal/fabdtest"
)

func submittedArgs(t *testing.T, args ...string) (map[string]any, int) {
	t.Helper()
	repo := makeGitRepo(t)
	c := &canned{t: t, jobID: "job_strict", project: "proj_env"}
	s := setupEnv(t, c.handle)
	t.Setenv("FAB_EXCLUDE_HOSTS", "")
	code := run(append(append([]string{"test", "--repo", repo, "--quiet", "--detach"}, args...), "--", "true"))
	for _, request := range s.Seen() {
		if request.Op == "job.submit" {
			placement, _ := request.Fields["placement"].(map[string]any)
			return placement, code
		}
	}
	return nil, code
}

func TestStrictPinCarriesItsReason(t *testing.T) {
	placement, code := submittedArgs(t, "--host", "node-a", "--strict", "hardware A/B")
	if code != 0 || placement["host"] != "node-a" || placement["strict"] != "hardware A/B" {
		t.Fatalf("exit=%d placement=%v", code, placement)
	}
}

func TestPlainPinSendsNoStrict(t *testing.T) {
	placement, code := submittedArgs(t, "--host", "node-a")
	if _, ok := placement["strict"]; code != 0 || ok {
		t.Fatalf("exit=%d placement=%v", code, placement)
	}
}

// The release build asks a least and no node (fleetd-release release_follower_build.rs plan); refused, no release is built.
func TestStrictHoldsTheLeastOfACoresRange(t *testing.T) {
	placement, code := submittedArgs(t, "--cores", "8:64", "--strict", "a release build's least is its need")
	if code != 0 || placement["strict"] != "a release build's least is its need" {
		t.Fatalf("exit=%d placement=%v", code, placement)
	}
}

// The line the release follower hands in (fleetd-release release_follower_build.rs plan), whole, through this
// client: a word of it the client loses stops every release, and the cure with them.
func TestTheReleaseBuildsOwnLineIsHandedIn(t *testing.T) {
	src, err := os.ReadFile(filepath.Join("..", "..", "..", "..", "rust", "crates", "fleetd-release", "src", "release_follower_build.rs"))
	if err != nil {
		t.Skip("the follower's source is not beside this client: ", err)
	}
	_, plan, _ := strings.Cut(string(src), "\nfn plan(")
	plan, _, _ = strings.Cut(plan, "\nfn submit_once(")
	values := map[string]string{"--repo": makeGitRepo(t), "--ref": "HEAD", "--key": "follow-x", "--compiler-use": "rust", "--artifact": "out",
		"--priority": "p0", "--cores": "8:64", "--min-core-speed": "0.3", "--strict": "a release build's least is its need"}
	bare := []string{"--detach", "--json", "--quiet", "--no-supersede"}
	line := []string{"test"}
	for _, m := range regexp.MustCompile(`"(--[a-z-]+)"`).FindAllStringSubmatch(plan, -1) {
		word := m[1]
		if value, takes := values[word]; takes {
			line = append(line, word, value)
		} else if slices.Contains(bare, word) {
			line = append(line, word)
		} else {
			t.Fatalf("the follower sends %s, which this test does not know: give it a value here", word)
		}
	}
	if len(line) < 18 {
		t.Fatalf("read only %v from the follower's plan", line)
	}
	speed := slices.Index(line, "--min-core-speed")
	for _, words := range [][]string{line, slices.Concat(line[:speed], line[speed+2:])} {
		c := &canned{t: t, jobID: "job_release", project: "proj_env"}
		s := setupEnv(t, c.handle)
		t.Setenv("FAB_EXCLUDE_HOSTS", "")
		code := run(append(slices.Clone(words), "--", "bash", "-c", "true"))
		if code != 0 || !slices.ContainsFunc(s.Seen(), func(r fabdtest.Seen) bool { return r.Op == "job.submit" }) {
			t.Errorf("exit %d, no job handed in: fab %s", code, strings.Join(words, " "))
		}
	}
}

func TestStrictWithoutHostIsRefusedBeforeSubmit(t *testing.T) {
	placement, code := submittedArgs(t, "--strict", "why")
	if code == 0 || placement != nil {
		t.Fatalf("exit=%d placement=%v", code, placement)
	}
}

func TestFallbackRidesThePin(t *testing.T) {
	placement, code := submittedArgs(t, "--host", "node-a", "--fallback")
	if code != 0 || placement["host"] != "node-a" || placement["fallback"] != true {
		t.Fatalf("exit=%d placement=%v", code, placement)
	}
	placement, code = submittedArgs(t, "--host", "node-a")
	if _, ok := placement["fallback"]; code != 0 || ok {
		t.Fatalf("a plain pin sent fallback: exit=%d placement=%v", code, placement)
	}
}

func TestFallbackWithoutHostOrWithStrictIsRefusedBeforeSubmit(t *testing.T) {
	for _, args := range [][]string{{"--fallback"}, {"--host", "node-a", "--strict", "A/B", "--fallback"}} {
		placement, code := submittedArgs(t, args...)
		if code == 0 || placement != nil {
			t.Fatalf("%v: exit=%d placement=%v", args, code, placement)
		}
	}
}
