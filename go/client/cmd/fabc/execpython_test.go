package main

import (
	"path/filepath"
	"testing"
)

// releaseScript is the one spelling of "this release's Python owner of a fabd script": the release root is two
// directories up from the binary's real path, and the script sits under fabd/. Every exec-python verb (mirror, src, work
// peek, release, storage-matrix, scratch) asks it, so a change to the layout lands in one place. This pins the layout.
func TestReleaseScriptIsTheFabdOwnerTwoDirectoriesUp(t *testing.T) {
	for _, c := range []struct{ binary, script, want string }{
		{"/r/releases/abc/bin/fabc-client", "mirror.py", "/r/releases/abc/fabd/mirror.py"},
		{"/r/releases/abc/bin/fab", "workverb.py", "/r/releases/abc/fabd/workverb.py"},
		{"/r/releases/abc/bin/fabc-client", "scratch_restore.py", "/r/releases/abc/fabd/scratch_restore.py"},
	} {
		if got := releaseScript(c.binary, c.script); got != filepath.FromSlash(c.want) {
			t.Errorf("releaseScript(%q, %q) = %q, want %q", c.binary, c.script, got, c.want)
		}
	}
}
