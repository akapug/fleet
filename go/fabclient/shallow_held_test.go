package fabclient_test


import (
	"errors"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"

	"github.com/akapug/fleet/go/fabclient"
)

func gitT(t *testing.T, dir string, args ...string) string {
	t.Helper()
	cmd := exec.Command("git", append([]string{"-C", dir}, args...)...)
	cmd.Env = append(os.Environ(),
		"GIT_CONFIG_GLOBAL=/dev/null", "GIT_CONFIG_NOSYSTEM=1",
		"GIT_AUTHOR_NAME=test", "GIT_AUTHOR_EMAIL=test@example.com",
		"GIT_COMMITTER_NAME=test", "GIT_COMMITTER_EMAIL=test@example.com")
	out, err := cmd.CombinedOutput()
	if err != nil {
		t.Fatalf("git %v: %v: %s", args, err, out)
	}
	return strings.TrimSpace(string(out))
}

func commitFile(t *testing.T, dir, name, body string) {
	t.Helper()
	if err := os.WriteFile(filepath.Join(dir, name), []byte(body), 0o644); err != nil {
		t.Fatal(err)
	}
	gitT(t, dir, "add", name)
	gitT(t, dir, "commit", "-qm", name)
}

// origin with two commits; a file:// shallow clone of it (depth needs the transport, not --local).
func shallowPair(t *testing.T) (full, shallow, tip, tree string) {
	t.Helper()
	base := t.TempDir()
	origin := filepath.Join(base, "origin")
	if err := os.MkdirAll(origin, 0o755); err != nil {
		t.Fatal(err)
	}
	gitT(t, origin, "init", "-qb", "main")
	commitFile(t, origin, "a.txt", "a\n")
	commitFile(t, origin, "b.txt", "b\n")
	shallow = filepath.Join(base, "shallow")
	cmd := exec.Command("git", "clone", "-q", "--depth", "1", "file://"+origin, shallow)
	cmd.Env = append(os.Environ(), "GIT_CONFIG_GLOBAL=/dev/null", "GIT_CONFIG_NOSYSTEM=1")
	if out, err := cmd.CombinedOutput(); err != nil {
		t.Fatalf("shallow clone: %v: %s", err, out)
	}
	if got := gitT(t, shallow, "rev-parse", "--is-shallow-repository"); got != "true" {
		t.Fatalf("clone is not shallow: %s", got)
	}
	return origin, shallow, gitT(t, shallow, "rev-parse", "HEAD"), gitT(t, shallow, "rev-parse", "HEAD^{tree}")
}

func TestAShallowCheckoutsTipFabdHoldsShipsAsItself(t *testing.T) {
	full, shallow, tip, tree := shallowPair(t)

	// A full checkout asks fabd nothing and ships its tip.
	asked := false
	got, err := fabclient.ShallowSafe(full, tip, tree, func(string) (bool, error) { asked = true; return false, nil })
	if err != nil || got != tip || asked {
		t.Fatalf("full checkout: got %q err %v asked %v, want tip %q unasked", got, err, asked, tip)
	}

	// A shallow checkout's tip fabd holds ships as itself.
	got, err = fabclient.ShallowSafe(shallow, tip, tree, func(gotTip string) (bool, error) {
		if gotTip != tip {
			t.Fatalf("held asked about %q, want the tip %q", gotTip, tip)
		}
		return true, nil
	})
	if err != nil || got != tip {
		t.Fatalf("held tip: got %q err %v, want the tip %q", got, err, tip)
	}

	// A clean checkout takes HEAD by itself and writes nothing, so one the caller may not write still ships.
	if got, gotTree, err := fabclient.Snapshot(shallow); err != nil || got != tip || gotTree != tree {
		t.Fatalf("clean: got %q %q err %v, want %q %q", got, gotTree, err, tip, tree)
	}

	// Every loose object goes, so the tree object a snapshot of HEAD's own tree would write is not there already.
	readonly := func() {
		t.Helper()
		gitT(t, shallow, "gc", "-q", "--prune=now")
		for _, dir := range []string{".git/objects", ".git/objects/info", ".git/objects/pack"} {
			at := filepath.Join(shallow, dir)
			if err := os.Chmod(at, 0o555); err != nil {
				t.Fatal(err)
			}
			t.Cleanup(func() { os.Chmod(at, 0o755) })
		}
	}

	// One fabd lacks ships the parentless snapshot, stamped as the tip is.
	for name, held := range map[string]func(string) (bool, error){
		"lacks":     func(string) (bool, error) { return false, nil },
		"no answer": func(string) (bool, error) { return false, errors.New("fabd unreachable") },
	} {
		got, err := fabclient.ShallowSafe(shallow, tip, tree, held)
		if err != nil {
			t.Fatalf("%s: %v", name, err)
		}
		if got == tip || got == "" {
			t.Fatalf("%s: shipped the tip itself %q, want the snapshot", name, got)
		}
		if parents := gitT(t, shallow, "rev-list", "--parents", "-n", "1", got); len(strings.Fields(parents)) != 1 {
			t.Fatalf("%s: snapshot %q is not parentless: %q", name, got, parents)
		}
		if msg := gitT(t, shallow, "log", "-1", "--format=%s", got); !strings.HasPrefix(msg, "fab snapshot of ") || !strings.Contains(msg, "from a shallow checkout") {
			t.Fatalf("%s: snapshot message %q", name, msg)
		}
	}

	// A dirty checkout of one the caller may not write names the way on instead of git's own error.
	readonly()
	if err := os.WriteFile(filepath.Join(shallow, "untracked.txt"), []byte("x\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	if _, _, err := fabclient.Snapshot(shallow); err == nil || !strings.Contains(err.Error(), "this repository is read only here: name a commit, --ref SHA") {
		t.Fatalf("dirty and read only: %v", err)
	}
}
