package fabd

import (
	"maps"
	"net"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"testing"

	"github.com/akapug/fleet/client/internal/proto"
)

func serveScriptedSource(t *testing.T, onCheck func(n int) map[string]any) (*Binding, *int, *int) {
	t.Helper()
	dir, err := os.MkdirTemp("/tmp", "fab-empty-bundle-")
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
	checks, puts := 0, 0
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
					checks++
					n := checks
					mu.Unlock()
					_ = proto.WriteFrame(conn, onCheck(n))
				case "source.put":
					mu.Lock()
					puts++
					mu.Unlock()
					_ = proto.WriteFrame(conn, map[string]any{"ok": false, "error": "UNEXPECTED_PUT", "detail": "unexpected upload"})
				}
			}(c)
		}
	}()
	tok := "tok"
	return &Binding{Socket: sock, Token: &tok, Project: "p", Repo: "r"}, &checks, &puts
}

// danger: reached-people: concurrent landing parts shipping one new commit must not fail with "Refusing to create empty bundle" when a sibling upload finishes between source.check and git bundle create.
func TestShipSourceHandlesTipHeldBetweenCheckAndBundle(t *testing.T) {
	repo := t.TempDir()
	ancestorGit(t, repo, nil, "init", "-q", repo)
	writeCommit := func(body, msg string) (string, string) {
		if err := os.WriteFile(filepath.Join(repo, "a.txt"), []byte(body), 0o644); err != nil {
			t.Fatal(err)
		}
		ancestorGit(t, repo, nil, "add", "a.txt")
		ancestorGit(t, repo, nil, "commit", "-qm", msg)
		return ancestorGit(t, repo, nil, "rev-parse", "HEAD"), ancestorGit(t, repo, nil, "rev-parse", "HEAD^{tree}")
	}
	parent, parentTree := writeCommit("one\n", "parent")
	child, childTree := writeCommit("two\n", "child")
	unrelated := ancestorGit(t, repo, nil, "commit-tree", "-m", "u", ancestorGit(t, repo, nil, "mktree"))
	noRefs := func(t *testing.T) {
		t.Helper()
		if out := ancestorGit(t, repo, nil, "for-each-ref", "refs/fabc/"); out != "" {
			t.Fatalf("leftover refs/fabc: %s", out)
		}
	}
	miss := func(extra map[string]any) map[string]any {
		m := map[string]any{"ok": true, "tree": nil, "origin": "miss", "haves": []any{}, "pack_threads": 1}
		maps.Copy(m, extra)
		return m
	}
	held := func(tree string) map[string]any {
		return map[string]any{"ok": true, "tree": tree, "origin": "store", "pack_threads": 1}
	}
	for _, tc := range []struct {
		name      string
		tip, want string
		wantChk   int
		wantErr   bool
		reply     func(int) map[string]any
	}{
		{"haves names tip", child, childTree, 2, false, func(n int) map[string]any {
			if n == 1 {
				return miss(map[string]any{"haves": []any{child}})
			}
			return held(childTree)
		}},
		{"objects_held names tip", child, childTree, 3, false, func(n int) map[string]any {
			switch n {
			case 1:
				return miss(map[string]any{"object_haves_max": 64})
			case 2:
				return miss(map[string]any{"objects_held": []any{child}})
			default:
				return held(childTree)
			}
		}},
		{"object check returns tree", child, childTree, 2, false, func(n int) map[string]any {
			if n == 1 {
				return miss(map[string]any{"object_haves_max": 64})
			}
			return held(childTree)
		}},
		{"object check sets held flag", child, childTree, 3, false, func(n int) map[string]any {
			switch n {
			case 1:
				return miss(map[string]any{"object_haves_max": 64})
			case 2:
				return miss(map[string]any{"held": true})
			default:
				return held(childTree)
			}
		}},
		{"ancestor check returns tree", child, childTree, 2, false, func(n int) map[string]any {
			if n == 1 {
				return miss(map[string]any{"haves": []any{unrelated}, "ancestor_haves_max": 16})
			}
			return held(childTree)
		}},
		{"empty bundle descendant held", parent, parentTree, 2, false, func(n int) map[string]any {
			if n == 1 {
				return miss(map[string]any{"haves": []any{child}})
			}
			return held(parentTree)
		}},
		{"recheck still missing errors once", parent, "", 2, true, func(int) map[string]any {
			return miss(map[string]any{"haves": []any{child}})
		}},
	} {
		t.Run(tc.name, func(t *testing.T) {
			b, checks, puts := serveScriptedSource(t, tc.reply)
			var said []string
			got, err := ShipSource(b, repo, "p", "r", tc.tip, func(s string) { said = append(said, s) })
			if tc.wantErr {
				if err == nil || got != "" {
					t.Fatalf("got (%q, %v), want error", got, err)
				}
			} else if err != nil || got != tc.want {
				t.Fatalf("got (%q, %v), want (%q, nil)", got, err, tc.want)
			} else if !strings.Contains(strings.Join(said, "\n"), "held (store)") {
				t.Fatalf("missing held progress line: %q", said)
			}
			if *checks != tc.wantChk || *puts != 0 {
				t.Fatalf("checks=%d puts=%d, want %d/0", *checks, *puts, tc.wantChk)
			}
			noRefs(t)
		})
	}
}
