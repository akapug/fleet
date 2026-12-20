package main


import (
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"testing"

	"github.com/akapug/fleet/client/internal/fabdtest"
)

func TestMeldAgreeUsesExplicitForeignFabTarget(t *testing.T) {
	tip, tree := strings.Repeat("a", 40), strings.Repeat("b", 40)
	for _, tc := range []struct {
		name, repo, ops string
		rc              int
	}{
		{"held in named repository", "reviewed", "chat.meld,meld.block,chat.post", 0},
		{"not held in named repository", "missing", "chat.meld", 2},
	} {
		t.Run(tc.name, func(t *testing.T) {
			var mu sync.Mutex
			var queries []string
			var fabOps []string
			fake := fabdtest.New(t, func(op string, fields map[string]any) map[string]any {
				mu.Lock()
				fabOps = append(fabOps, op)
				mu.Unlock()
				if op != "source.check" || fields["tip"] != tip {
					t.Errorf("unexpected fab op (must only source.check, never upload): %s %v", op, fields)
				}
				project, repo := fields["project"], fields["repo"]
				mu.Lock()
				queries = append(queries, fmt.Sprintf("%s/%s", project, repo))
				mu.Unlock()
				var result any
				if project == "target" && repo == "reviewed" {
					result = tree
				}
				return map[string]any{"ok": true, "tree": result, "origin": "store", "haves": []any{}}
			})
			fabdtest.Env(t, fake, "seat", "primary")
			t.Setenv("FABD_CLIENT_ROOT", "")
			inDir(t, t.TempDir())
			state := t.TempDir()
			var meldArgs []any
			sock, ops := meldFake(t, state, tip, func(req, _ map[string]any) {
				if req["op"] == "chat.meld" {
					if a, ok := req["args"].([]any); ok {
						meldArgs = a
					}
				}
				if req["op"] == "meld.block" && (req["tree"] != tree || req["project"] != "target" || req["repo"] != tc.repo) {
					t.Errorf("heard an agreement outside the named source: %v", req)
				}
			})
			transport := chatTransport{sock: sock, keyFile: seatKey(t, state), timeoutMs: 2000}
			args := []string{"agree", "meld-1", tip, "--project", "target", "--fabd-repo", tc.repo}
			rc := chatMeldCall(transport, map[string]any{"via": "meld", "args": args})
			mu.Lock()
			gotQueries := append([]string(nil), queries...)
			gotFabOps := append([]string(nil), fabOps...)
			mu.Unlock()
			wantTarget := "target/" + tc.repo
			if len(gotQueries) != 1 || gotQueries[0] != wantTarget {
				t.Errorf("fab source.check queries = %v, want [%q]", gotQueries, wantTarget)
			}
			if len(gotFabOps) != 1 || gotFabOps[0] != "source.check" {
				t.Errorf("fab ops = %v, want only [source.check] (no duplicate upload)", gotFabOps)
			}
			for _, a := range meldArgs {
				if a == "--project" || a == "--fabd-repo" {
					t.Errorf("chat.meld received unstripped foreign target flag: %v", meldArgs)
				}
			}
			if got := strings.Join(ops(), ","); rc != tc.rc || got != tc.ops {
				t.Fatalf("rc %d ops %q, want %d %q", rc, got, tc.rc, tc.ops)
			}
		})
	}
}

func TestMeldAgreeForeignBindingSemanticsAndNoUpload(t *testing.T) {
	tip, tree := strings.Repeat("c", 40), strings.Repeat("d", 40)

	t.Run("project only defaults repo to project not ambient FABD_REPO", func(t *testing.T) {
		var gotTarget string
		fake := fabdtest.New(t, func(op string, fields map[string]any) map[string]any {
			if op != "source.check" {
				t.Errorf("unexpected fab op: %s", op)
			}
			gotTarget = fmt.Sprintf("%s/%s", fields["project"], fields["repo"])
			var res any
			if fields["project"] == "target" && fields["repo"] == "target" {
				res = tree
			}
			return map[string]any{"ok": true, "tree": res, "origin": "store", "haves": []any{}}
		})
		fabdtest.Env(t, fake, "seat", "primary")
		t.Setenv("FABD_CLIENT_ROOT", "")
		inDir(t, t.TempDir())
		state := t.TempDir()
		key := seatKey(t, state)
		sock, ops := meldFake(t, state, tip, func(req, _ map[string]any) {
			if req["op"] == "meld.block" && (req["project"] != "target" || req["repo"] != "target" || req["tree"] != tree) {
				t.Errorf("meld.block bound wrong target: %v", req)
			}
		})
		_, stderr, rc := runCLI(t, "", "chat", "meld", "--sock", sock, "--key-file", key,
			"agree", "meld-1", tip, "--project", "target")
		if rc != 0 || strings.Join(ops(), ",") != "chat.meld,meld.block,chat.post" {
			t.Fatalf("rc=%d ops=%q stderr=%q", rc, strings.Join(ops(), ","), stderr)
		}
		if gotTarget != "target/target" {
			t.Fatalf("queried %q, want target/target", gotTarget)
		}
	})

	t.Run("works with no ambient fab project bound (unbound worktree case)", func(t *testing.T) {
		var gotTarget string
		fake := fabdtest.New(t, func(op string, fields map[string]any) map[string]any {
			if op != "source.check" {
				t.Errorf("unexpected fab op: %s", op)
			}
			gotTarget = fmt.Sprintf("%s/%s", fields["project"], fields["repo"])
			return map[string]any{"ok": true, "tree": tree, "origin": "store", "haves": []any{}}
		})
		fabdtest.Env(t, fake, "", "")
		t.Setenv("FABD_CLIENT_ROOT", "")
		inDir(t, t.TempDir())
		state := t.TempDir()
		key := seatKey(t, state)
		sock, ops := meldFake(t, state, tip, func(req, _ map[string]any) {
			if req["op"] == "meld.block" && (req["project"] != "target" || req["repo"] != "reviewed" || req["tree"] != tree) {
				t.Errorf("meld.block bound wrong target: %v", req)
			}
		})
		_, stderr, rc := runCLI(t, "", "chat", "meld", "--sock", sock, "--key-file", key,
			"agree", "meld-1", tip, "--project", "target", "--fabd-repo", "reviewed")
		if rc != 0 || strings.Join(ops(), ",") != "chat.meld,meld.block,chat.post" {
			t.Fatalf("rc=%d ops=%q stderr=%q", rc, strings.Join(ops(), ","), stderr)
		}
		if gotTarget != "target/reviewed" {
			t.Fatalf("queried %q, want target/reviewed", gotTarget)
		}
	})

	t.Run("fabd-repo without bound project refuses before any RPC", func(t *testing.T) {
		t.Setenv("FABD_PROJECT", "")
		t.Setenv("FABD_REPO", "")
		t.Setenv("FABD_CLIENT_ROOT", "")
		inDir(t, t.TempDir())
		state := t.TempDir()
		key := seatKey(t, state)
		sock, ops := meldFake(t, state, tip)
		_, stderr, rc := runCLI(t, "", "chat", "meld", "--sock", sock, "--key-file", key,
			"agree", "meld-1", tip, "--fabd-repo", "reviewed")
		if rc != 2 || len(ops()) != 0 || !strings.Contains(stderr, "--fabd-repo") {
			t.Fatalf("rc=%d ops=%v stderr=%q", rc, ops(), stderr)
		}
	})

	t.Run("explicit foreign target refuses missing fab source even if local repo holds commit", func(t *testing.T) {
		repo := t.TempDir()
		gitIn(t, repo, "init", "-q", "-b", "main")
		if err := os.WriteFile(filepath.Join(repo, "a"), []byte("a\n"), 0o600); err != nil {
			t.Fatal(err)
		}
		gitIn(t, repo, "add", "a")
		gitIn(t, repo, "commit", "-qm", "one")
		localTip := gitIn(t, repo, "rev-parse", "HEAD")

		fake := fabdtest.New(t, func(op string, fields map[string]any) map[string]any {
			if op != "source.check" {
				t.Errorf("unexpected fab op: %s", op)
			}
			return map[string]any{"ok": true, "tree": nil, "origin": "store", "haves": []any{}}
		})
		fabdtest.Env(t, fake, "seat", "primary")
		t.Setenv("FABD_CLIENT_ROOT", "")
		inDir(t, repo)
		state := t.TempDir()
		key := seatKey(t, state)
		sock, ops := meldFake(t, state, localTip)
		_, stderr, rc := runCLI(t, "", "chat", "meld", "--sock", sock, "--key-file", key,
			"agree", "meld-1", localTip, "--project", "target", "--fabd-repo", "missing")
		if rc != 2 || strings.Join(ops(), ",") != "chat.meld" {
			t.Fatalf("missing foreign source must refuse before post: rc=%d ops=%q stderr=%q", rc, strings.Join(ops(), ","), stderr)
		}
		if !strings.Contains(stderr, "target/missing") || !strings.Contains(stderr, "MELD-NOT-HEARD") {
			t.Fatalf("refusal must name target/missing and MELD-NOT-HEARD, got: %q", stderr)
		}
	})

	t.Run("sealed land step queries named foreign target not ambient seat/primary", func(t *testing.T) {
		var mu sync.Mutex
		var targets []string
		fake := fabdtest.New(t, func(op string, fields map[string]any) map[string]any {
			if op != "source.check" {
				t.Errorf("unexpected fab op: %s", op)
			}
			mu.Lock()
			targets = append(targets, fmt.Sprintf("%s/%s", fields["project"], fields["repo"]))
			mu.Unlock()
			var res any
			if fields["project"] == "target" && fields["repo"] == "reviewed" {
				res = tree
			}
			return map[string]any{"ok": true, "tree": res, "origin": "store", "haves": []any{}}
		})
		fabdtest.Env(t, fake, "seat", "primary")
		t.Setenv("FABD_CLIENT_ROOT", "")
		inDir(t, t.TempDir())
		state := t.TempDir()
		key := seatKey(t, state)
		sock, ops := meldFake(t, state, tip, func(req, resp map[string]any) {
			if req["op"] == "chat.meld" {
				data := resp["data"].(map[string]any)
				data["lines"] = []string{"next: land it: fab land --repo <checkout> --tip " + tip}
			}
		})
		stdout, stderr, rc := runCLI(t, "", "chat", "meld", "--sock", sock, "--key-file", key,
			"agree", "meld-1", tip, "--project", "target", "--fabd-repo", "reviewed")
		if rc != 0 || strings.Join(ops(), ",") != "chat.meld,meld.block,chat.post" {
			t.Fatalf("rc=%d ops=%q stderr=%q", rc, strings.Join(ops(), ","), stderr)
		}
		if !strings.Contains(stdout, "fab land --tip "+tip) {
			t.Fatalf("expected land step filled from foreign fab target, got stdout=%q", stdout)
		}
		mu.Lock()
		got := append([]string(nil), targets...)
		mu.Unlock()
		for _, tgt := range got {
			if tgt != "target/reviewed" {
				t.Fatalf("stray source.check against %q (all=%v)", tgt, got)
			}
		}
	})
}
