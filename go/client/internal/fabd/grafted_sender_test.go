package fabd

import (
	"path/filepath"
	"testing"
)

// danger: reached-people: a sender's refs/replace graft must not make the bundle ask the store for a parent no commit has.
func TestAGraftedSenderBundlesOnlyRealParents(t *testing.T) {
	dir := t.TempDir()
	s := &ancestorStore{work: filepath.Join(dir, "work"), store: filepath.Join(dir, "store")}
	ancestorGit(t, dir, nil, "init", "-q", s.work)
	ancestorGit(t, dir, nil, "init", "-q", "--bare", s.store)
	empty := ancestorGit(t, s.work, nil, "mktree")
	commit := func(message string, parents ...string) string {
		args := []string{"commit-tree", "-m", message, empty}
		for _, p := range parents {
			args = append(args, "-p", p)
		}
		return ancestorGit(t, s.work, nil, args...)
	}
	base := commit("base")
	lane, squash := commit("lane", base), commit("squash", base)
	s.tip = commit("more on the lane", lane)
	ancestorGit(t, s.work, nil, "push", "-q", s.store, squash+":refs/fab-tips/"+squash)
	ancestorGit(t, s.work, nil, "replace", "--graft", squash, base, lane) // as a squashing land does
	b, _ := s.serve(t, []any{squash}, nil, false)
	if _, err := ShipSource(b, s.work, "p", "r", s.tip, nil); err != nil {
		t.Fatalf("ShipSource: %v", err)
	}
	ancestorGit(t, s.store, nil, "cat-file", "-e", lane) // the real parent went with the tip
}
