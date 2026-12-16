package fabd

import (
	"crypto/sha1"
	"encoding/hex"
	"fmt"
	"path/filepath"
	"strings"
	"testing"
)

// task/49 (retired fabric task/4670): git 2.53.0 never returns from an ambiguous short id peeled to a commit when its
// candidates sit in two packs outside the multi-pack-index. git() resolves a short id on its own, with no hint, before any
// peel, so the looping command is never run. client.py's twin and the looping repository are tests/test_short_id_loop.py;
// here two loose blobs share the short id, which git answers at once whichever way it is asked, so a regression is a
// wrong message and never a test that hangs.

func shortIDRepo(t *testing.T) (repo, head string) {
	t.Helper()
	repo = filepath.Join(t.TempDir(), "repo")
	runGit(t, filepath.Dir(repo), "init", "-q", "-b", "main", repo)
	runGit(t, repo, "config", "user.name", "t")
	runGit(t, repo, "config", "user.email", "t@example.invalid")
	runGit(t, repo, "commit", "-q", "--allow-empty", "-m", "base")
	return repo, runGit(t, repo, "rev-parse", "HEAD")
}

// twoBlobsOnOnePrefix writes two blobs whose ids share four digits no object already in repo uses (task/50's rule: a
// prefix a commit or tree of the fixture shares would let the short id resolve), and returns that prefix.
func twoBlobsOnOnePrefix(t *testing.T, repo string) string {
	t.Helper()
	taken := map[string]bool{}
	for _, id := range strings.Fields(runGit(t, repo, "cat-file", "--batch-all-objects", "--batch-check=%(objectname)")) {
		taken[id[:4]] = true
	}
	first := map[string]string{}
	for n := 0; ; n++ {
		body := fmt.Sprintf("plant %d\n", n)
		sum := sha1.Sum([]byte(fmt.Sprintf("blob %d\x00%s", len(body), body)))
		prefix := hex.EncodeToString(sum[:])[:4]
		if taken[prefix] {
			continue
		}
		if other, ok := first[prefix]; ok {
			for _, b := range []string{other, body} {
				path := filepath.Join(t.TempDir(), "blob")
				write(t, path, b)
				runGit(t, repo, "hash-object", "-w", path)
			}
			return prefix
		}
		first[prefix] = body
	}
}

func TestAnAmbiguousShortIDIsRefusedBeforeItsPeel(t *testing.T) {
	repo, _ := shortIDRepo(t)
	prefix := twoBlobsOnOnePrefix(t, repo)
	for _, peel := range []string{"^{commit}", "^{tree}"} {
		_, err := Git(repo, "rev-parse", "--verify", prefix+peel)
		want := "fab: git rev-parse: the short id " + prefix + " names no single ref or object here; give the full id"
		if err == nil || err.Error() != want {
			t.Fatalf("%s%s: got %v, want %q", prefix, peel, err, want)
		}
	}
}

func TestAShortIDIsPeeledByItsFullIDAndARefPassesAsItIs(t *testing.T) {
	repo, head := shortIDRepo(t)
	runGit(t, repo, "branch", "cafe")
	args, err := unabbreviated(repo, nil, []string{"rev-parse", "--verify", head[:9] + "^{commit}"})
	if err != nil || args[2] != head+"^{commit}" {
		t.Fatalf("the short id was not replaced by its full id: %v %v", args, err)
	}
	for _, operand := range []string{head[:9] + "^{commit}", "cafe^{commit}", "HEAD^{commit}", head + "^{commit}"} {
		got, err := Git(repo, "rev-parse", "--verify", operand)
		if err != nil || got != head {
			t.Fatalf("%s: got %q %v, want %s", operand, got, err, head)
		}
	}
	same := []string{"log", "-1", head[:9] + "^{commit}"}
	if args, err := unabbreviated(repo, nil, same); err != nil || args[2] != same[2] {
		t.Fatalf("a command that is not a peeler was rewritten: %v %v", args, err)
	}
}
