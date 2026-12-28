package fabd

import (
	"crypto/rand"
	"fmt"
	"io"
	"net"
	"os"
	"os/exec"
	"path/filepath"
	"regexp"
	"strconv"
	"strings"
	"sync"
	"testing"

	"github.com/akapug/fleet/client/internal/proto"
)

// These teeth hold a store with an old ancestor outside the newest haves and more unrelated newer tips than one
// check names.

func ancestorGit(t *testing.T, dir string, env []string, args ...string) string {
	t.Helper()
	cmd := exec.Command("git", append([]string{"-C", dir}, args...)...)
	cmd.Env = append(append(os.Environ(), "GIT_CONFIG_GLOBAL=/dev/null", "GIT_CONFIG_NOSYSTEM=1",
		"GIT_AUTHOR_NAME=t", "GIT_AUTHOR_EMAIL=t@t", "GIT_COMMITTER_NAME=t", "GIT_COMMITTER_EMAIL=t@t"), env...)
	out, err := cmd.Output()
	if err != nil {
		t.Fatalf("git %v: %v", args, err)
	}
	return strings.TrimSpace(string(out))
}

type ancestorStore struct {
	work, store, tip, old string
	unrelated             []any
}

// newAncestorStore: a checkout whose tip is four commits past an old ancestor carrying 1 MB that does not compress, and
// 33 unrelated parentless tips the checkout also holds; the store holds the ancestor and every unrelated tip.
func newAncestorStore(t *testing.T) *ancestorStore {
	t.Helper()
	base := t.TempDir()
	s := &ancestorStore{work: filepath.Join(base, "work"), store: filepath.Join(base, "store")}
	ancestorGit(t, base, nil, "init", "-q", s.work)
	ancestorGit(t, base, nil, "init", "-q", "--bare", s.store)
	bulk := make([]byte, 1<<20)
	if _, err := rand.Read(bulk); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(s.work, "bulk.bin"), bulk, 0o644); err != nil {
		t.Fatal(err)
	}
	ancestorGit(t, s.work, nil, "add", "bulk.bin")
	old := []string{"GIT_COMMITTER_DATE=2001-01-01T00:00:00Z", "GIT_AUTHOR_DATE=2001-01-01T00:00:00Z"}
	ancestorGit(t, s.work, old, "commit", "-qm", "old")
	s.old = ancestorGit(t, s.work, nil, "rev-parse", "HEAD")
	ancestorGit(t, s.work, nil, "push", "-q", s.store, "HEAD:refs/fab-tips/old")
	empty := ancestorGit(t, s.work, nil, "mktree")
	for n := 0; n < 33; n++ {
		unrelated := ancestorGit(t, s.work, nil, "commit-tree", "-m", "unrelated "+strconv.Itoa(n), empty)
		ref := "refs/heads/unrelated-" + strconv.Itoa(n)
		ancestorGit(t, s.work, nil, "update-ref", ref, unrelated)
		ancestorGit(t, s.work, nil, "push", "-q", s.store, ref+":refs/fab-tips/"+unrelated)
		if n < 32 {
			s.unrelated = append(s.unrelated, unrelated)
		}
	}
	for n := 1; n <= 4; n++ {
		if err := os.WriteFile(filepath.Join(s.work, "step.txt"), []byte(strconv.Itoa(n)+"\n"), 0o644); err != nil {
			t.Fatal(err)
		}
		ancestorGit(t, s.work, nil, "add", "step.txt")
		ancestorGit(t, s.work, nil, "commit", "-qm", "step "+strconv.Itoa(n))
	}
	s.tip = ancestorGit(t, s.work, nil, "rev-parse", "HEAD")
	return s
}

// serve answers source.check as fabd does on a miss (the haves given, objects_held of the asked objects the store holds
// when readsObjects) and source.put by unbundling the upload into the store. checkExtra is laid over each check reply.
// haves, when not nil, is asked of the store on every check, the way sources.rs held_tips reads the pins it set.
func (s *ancestorStore) serve(t *testing.T, haves []any, checkExtra map[string]any, readsObjects bool, havesFromStore ...bool) (*Binding, *[]map[string]any) {
	t.Helper()
	live := len(havesFromStore) > 0 && havesFromStore[0]
	dir, err := os.MkdirTemp("/tmp", "fab-ancestors-")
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
	var mu sync.Mutex
	checks := []map[string]any{}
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
				_ = proto.WriteFrame(conn, map[string]any{"ok": true, "proto": 1, "server": "fake-fabd"})
				req, err := readDoc(conn)
				if err != nil {
					return
				}
				switch req["op"] {
				case "source.check":
					mu.Lock()
					checks = append(checks, req)
					mu.Unlock()
					named := haves
					if live {
						named = pinnedTips(t, s.store)
						// sources.rs source_check answers a tip the store already holds with its tree, and Held reads
						// that tree to say the box has it.
						tip := fmt.Sprint(req["tip"])
						if out, err := exec.Command("git", "--git-dir", s.store, "rev-parse", tip+"^{tree}").Output(); err == nil {
							tree := map[string]any{"ok": true, "tree": strings.TrimSpace(string(out)), "origin": "store",
								"haves": named, "pack_threads": 1, "object_haves_max": 0}
							_ = proto.WriteFrame(conn, tree)
							return
						}
					}
					reply := map[string]any{"ok": true, "tree": nil, "origin": "miss", "haves": named, "pack_threads": 1, "object_haves_max": 0}
					for k, v := range checkExtra {
						reply[k] = v
					}
					if asked, ok := req["objects"].([]any); ok && readsObjects {
						held := []any{}
						for _, id := range asked {
							if exec.Command("git", "--git-dir", s.store, "cat-file", "-e", fmt.Sprint(id)).Run() == nil {
								held = append(held, id)
							}
						}
						reply["objects_held"] = held
					}
					_ = proto.WriteFrame(conn, reply)
				case "source.put":
					size, _ := NumIntOK(req["size"])
					path := filepath.Join(dir, "upload.bundle")
					f, err := os.Create(path)
					if err == nil {
						_, err = io.CopyN(f, conn, size)
						f.Close()
					}
					if err == nil {
						var said []byte
						if said, err = exec.Command("git", "--git-dir", s.store, "bundle", "unbundle", path).CombinedOutput(); err != nil {
							err = fmt.Errorf("git bundle unbundle failed: %s", said)
						}
					}
					if err == nil && live {
						// sources.rs source_put pins every tip it took, and held_tips reads those pins back.
						tip := fmt.Sprint(req["tip"])
						err = exec.Command("git", "--git-dir", s.store, "update-ref", "--", "refs/fab-tips/"+tip, tip).Run()
					}
					if err != nil {
						_ = proto.WriteFrame(conn, map[string]any{"ok": false, "error": "BAD_REQUEST", "detail": fmt.Sprint(err)})
						return
					}
					tree, _ := exec.Command("git", "--git-dir", s.store, "rev-parse", fmt.Sprint(req["tip"])+"^{tree}").Output()
					_ = proto.WriteFrame(conn, map[string]any{"ok": true, "tree": strings.TrimSpace(string(tree))})
				}
			}(c)
		}
	}()
	tok := "tok"
	return &Binding{Socket: sock, Token: &tok, Project: "p", Repo: "r"}, &checks
}

var uploadedBytes = regexp.MustCompile(`source: uploading (\d+) bytes`)

func (s *ancestorStore) ship(t *testing.T, b *Binding) int64 {
	t.Helper()
	var said []string
	if _, err := ShipSource(b, s.work, "p", "r", s.tip, func(line string) { said = append(said, line) }); err != nil {
		t.Fatalf("ShipSource: %v (said %q)", err, said)
	}
	m := uploadedBytes.FindStringSubmatch(strings.Join(said, "\n"))
	if m == nil {
		t.Fatalf("no upload size said: %q", said)
	}
	n, _ := strconv.ParseInt(m[1], 10, 64)
	t.Logf("uploaded %d bytes: %q", n, said)
	return n
}

func TestAnUploadPastUnrelatedHavesCarriesOnlyItsDeltaOverAHeldAncestor(t *testing.T) {
	s := newAncestorStore(t)
	b, checks := s.serve(t, s.unrelated, map[string]any{"ancestor_haves_max": 16}, true)
	size := s.ship(t, b)
	if size > 64<<10 {
		t.Fatalf("the upload carried %d bytes: the held ancestor's history (1 MiB) was shipped again", size)
	}
	if len(*checks) != 2 {
		t.Fatalf("source.check asked %d times, want the miss and one ancestor ask", len(*checks))
	}
	asked, _ := (*checks)[1]["objects"].([]any)
	if len(asked) != 3 || asked[2] != s.old {
		t.Fatalf("the ancestor ask named %v, want tip~1, ~2 and ~4 (the old ancestor %s)", asked, s.old)
	}
}

func TestAnOldFabdThatNamesNoAncestorBoundOrReadsNoObjectsShipsAsBefore(t *testing.T) {
	s := newAncestorStore(t)
	// A fabd without the setting is asked nothing more.
	b, checks := s.serve(t, s.unrelated, nil, false)
	if size := s.ship(t, b); size < 1<<20 {
		t.Fatalf("the upload carried %d bytes, want the whole history (no ancestor held is known)", size)
	}
	if len(*checks) != 1 {
		t.Fatalf("source.check asked %d times, want once", len(*checks))
	}
	// One that names the bound but answers no objects_held leaves the upload whole and sound.
	s2 := newAncestorStore(t)
	b2, checks2 := s2.serve(t, s2.unrelated, map[string]any{"ancestor_haves_max": 16}, false)
	if size := s2.ship(t, b2); size < 1<<20 {
		t.Fatalf("the upload carried %d bytes, want the whole history", size)
	}
	if len(*checks2) != 2 {
		t.Fatalf("source.check asked %d times, want twice", len(*checks2))
	}
}

func TestAHeldHaveThatIsAnAncestorAsksNothingMore(t *testing.T) {
	s := newAncestorStore(t)
	parent := ancestorGit(t, s.work, nil, "rev-parse", "HEAD~1")
	ancestorGit(t, s.work, nil, "push", "-q", s.store, parent+":refs/fab-tips/"+parent)
	b, checks := s.serve(t, append([]any{parent}, s.unrelated[:31]...), map[string]any{"ancestor_haves_max": 16}, true)
	if size := s.ship(t, b); size > 64<<10 {
		t.Fatalf("the upload carried %d bytes past its held parent", size)
	}
	if len(*checks) != 1 {
		t.Fatalf("source.check asked %d times, want once: the held parent is an ancestor", len(*checks))
	}
}

// pinnedTips names the tips a store pins, in committerdate order, the way sources.rs held_tips reads them back.
func pinnedTips(t *testing.T, store string) []any {
	out, err := exec.Command("git", "--git-dir", store, "for-each-ref", "--count=32",
		"--format=%(objectname)", "--sort=-committerdate", "refs/fab-tips").Output()
	if err != nil {
		t.Fatalf("the store names no tip: %v", err)
	}
	var named []any
	for _, line := range strings.Split(string(out), "\n") {
		if len(named) == 32 {
			break // SOURCE_HAVES_MAX, the most a check names
		}
		if strings.TrimSpace(line) != "" {
			named = append(named, strings.TrimSpace(line))
		}
	}
	return named
}

func TestASecondJobFromAShallowCheckoutSendsUnderOneMegabyte(t *testing.T) {
	base := t.TempDir()
	origin := filepath.Join(base, "origin")
	ancestorGit(t, base, nil, "init", "-q", origin)
	for i := 1; i <= 320; i++ {
		// 4 KB that does not compress, as newAncestorStore's 1 MiB bulk.bin is: a bundle packs what it can.
		body := make([]byte, 4096)
		if _, err := rand.Read(body); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(filepath.Join(origin, "fill"+strconv.Itoa(i)+".txt"), []byte(body), 0o644); err != nil {
			t.Fatal(err)
		}
		ancestorGit(t, origin, nil, "add", "fill"+strconv.Itoa(i)+".txt")
	}
	ancestorGit(t, origin, nil, "commit", "-qm", "sixty files")
	work := filepath.Join(base, "shallow")
	clone := exec.Command("git", "clone", "-q", "--depth", "1", "file://"+origin, work)
	clone.Env = append(os.Environ(), "GIT_CONFIG_GLOBAL=/dev/null", "GIT_CONFIG_NOSYSTEM=1")
	if out, err := clone.CombinedOutput(); err != nil {
		t.Fatalf("shallow clone: %v: %s", err, out)
	}
	if got := ancestorGit(t, work, nil, "rev-parse", "--is-shallow-repository"); got != "true" {
		t.Fatalf("the checkout is not shallow: %q", got)
	}
	s := &ancestorStore{work: work, store: filepath.Join(base, "store")}
	ancestorGit(t, base, nil, "init", "-q", "--bare", s.store)
	b, _ := s.serve(t, nil, nil, false, true)

	job := func(change string) int64 {
		t.Helper()
		if change != "" {
			if err := os.WriteFile(filepath.Join(work, "fill1.txt"), []byte(change), 0o644); err != nil {
				t.Fatal(err)
			}
		}
		tip, _, err := SnapshotSafe(s.work, Held(b, "p", "r")) // the ask main.go:1151 makes
		if err != nil {
			t.Fatalf("SnapshotSafe: %v", err)
		}
		s.tip = tip
		return s.ship(t, b)
	}
	whole := job("")
	if whole < 1<<20 {
		t.Fatalf("the first job carried %d bytes: the tree under 1 MB proves nothing about the second", whole)
	}
	delta := job("changed\n")
	if delta >= 1<<20 {
		t.Fatalf("the second job carried %d bytes against a first job of %d: a shallow checkout sends the whole tree again", delta, whole)
	}
	t.Logf("first %d bytes, second %d bytes", whole, delta)
}
