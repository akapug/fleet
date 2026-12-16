package main

import (
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"net"
	"os"
	"os/exec"
	"path/filepath"
	"reflect"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/akapug/fleet/client/internal/fabdtest"
	"github.com/akapug/fleet/client/internal/proto"
)

// meldFake is a fleetd that answers one `chat.meld` with a row that closes on `tip`, and records every op it is asked, in order.
func meldFake(t *testing.T, root, tip string, replies ...func(map[string]any, map[string]any)) (string, func() []string) {
	t.Helper()
	// A unix socket path holds 107 bytes, and a test's TempDir under a job's TMPDIR can be longer.
	short, err := os.MkdirTemp("/tmp", "mh")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { os.RemoveAll(short) })
	sockPath := filepath.Join(short, "fleetd.sock")
	ln, err := net.Listen("unix", sockPath)
	if err != nil {
		t.Fatalf("listen: %v", err)
	}
	var mu sync.Mutex
	var ops []string
	block := "MELD OUTCOME: AGREED | BAR: b | FALSIFIERS: f | FINDINGS: none | TIP: " + tip + " | NEXT: n [DONE]"
	go func() {
		for {
			conn, err := ln.Accept()
			if err != nil {
				return
			}
			go func(c net.Conn) {
				defer c.Close()
				var hello map[string]any
				if proto.ReadFrame(c, &hello) != nil {
					return
				}
				if proto.WriteFrame(c, map[string]any{"ok": true, "proto": proto.Version, "server": "fake/0.1", "min_proto": 1,
					"max_proto": 1, "domain_id": "fake-domain", "challenge": "fake-challenge"}) != nil {
					return
				}
				var req map[string]any
				if proto.ReadFrame(c, &req) != nil {
					return
				}
				op, _ := req["op"].(string)
				mu.Lock()
				ops = append(ops, op)
				mu.Unlock()
				data := map[string]any{"lines": []string{}, "notes": []string{}, "rc": 0}
				held := map[string]any{"room": "meld-1", "tip": tip, "block": block, "author": true,
					"key": "block:seat-a:abcdefabcdef", "agree": "fleet chat meld agree meld-1 " + tip + " --author"}
				if op == "chat.meld" {
					data["posts"] = []any{map[string]any{
						"row": map[string]any{"id": "abcdefabcdef", "from": "seat-a", "text": "[MELD e:1] " + block}, "room": "meld-1",
						"sign_hex": hex.EncodeToString([]byte("arc-chat-row/1\n{}")), "block": held}}
				} else if op == "chat.post" {
					data["block"] = held // must not be heard twice when chat.meld already supplied it
				}
				resp := map[string]any{"ok": true, "data": data}
				for _, reply := range replies {
					reply(req, resp)
				}
				_ = proto.WriteFrame(c, resp)
			}(conn)
		}
	}()
	t.Cleanup(func() { ln.Close() })
	return sockPath, func() []string {
		mu.Lock()
		defer mu.Unlock()
		return append([]string(nil), ops...)
	}
}

func gitIn(t *testing.T, dir string, args ...string) string {
	t.Helper()
	cmd := exec.Command("git", append([]string{"-C", dir}, args...)...)
	cmd.Env = append(os.Environ(), "GIT_AUTHOR_NAME=t", "GIT_AUTHOR_EMAIL=t@example.invalid", "GIT_COMMITTER_NAME=t",
		"GIT_COMMITTER_EMAIL=t@example.invalid", "GIT_CONFIG_GLOBAL=/dev/null", "GIT_CONFIG_NOSYSTEM=1")
	out, err := cmd.CombinedOutput()
	if err != nil {
		t.Fatalf("git %v: %v %s", args, err, out)
	}
	return strings.TrimSpace(string(out))
}

func inDir(t *testing.T, dir string) {
	t.Helper()
	was, err := os.Getwd()
	if err != nil {
		t.Fatal(err)
	}
	if err := os.Chdir(dir); err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = os.Chdir(was) })
}

// Naive r5 task 12: `meld agree` from a folder with no checkout printed "fleetd has not heard this block", closed the side and exited 0.
// Now fleetd hears the block before any row posts: from no checkout nothing is asked past chat.meld, and the line exits 2.
func TestAMeldCloseFleetdCannotHearPostsNothingAndExits2(t *testing.T) {
	state := t.TempDir()
	key := seatKey(t, state)
	t.Setenv("FABD_PROJECT", "")
	t.Setenv("FABD_REPO", "")
	t.Setenv("FABD_CLIENT_ROOT", "")
	sock, ops := meldFake(t, state, strings.Repeat("f", 40))
	inDir(t, t.TempDir())
	rc := chatMeldCall(chatTransport{sock: sock, keyFile: key, timeoutMs: 2000}, 2*time.Second, map[string]any{"via": "meld", "args": []string{"agree"}})
	if rc != 2 {
		t.Fatalf("rc %d, want 2", rc)
	}
	if got := strings.Join(ops(), ","); got != "chat.meld" {
		t.Fatalf("ops %q: a block fleetd could not hear reached a post", got)
	}
}

// From a checkout holding the tip: the block is heard first, then the row posts, and it isn't said a second time after.
func TestAMeldCloseIsHeardBeforeItsRowPosts(t *testing.T) {
	state := t.TempDir()
	key := seatKey(t, state)
	t.Setenv("FABD_PROJECT", "try")
	t.Setenv("FABD_REPO", "sample")
	repo := t.TempDir()
	gitIn(t, repo, "init", "-q", "-b", "main")
	if err := os.WriteFile(filepath.Join(repo, "a"), []byte("a\n"), 0o600); err != nil {
		t.Fatal(err)
	}
	gitIn(t, repo, "add", "a")
	gitIn(t, repo, "commit", "-qm", "one")
	tip := gitIn(t, repo, "rev-parse", "HEAD")
	sock, ops := meldFake(t, state, tip)
	inDir(t, repo)
	rc := chatMeldCall(chatTransport{sock: sock, keyFile: key, timeoutMs: 2000}, 2*time.Second, map[string]any{"via": "meld", "args": []string{"agree"}})
	if rc != 0 {
		t.Fatalf("rc %d, want 0", rc)
	}
	if got := strings.Join(ops(), ","); got != "chat.meld,meld.block,chat.post" {
		t.Fatalf("ops %q, want the block heard before the post and once", got)
	}
}

// Naive r9 task 12: the author ran `agree` from the folder they were in, not the sample checkout, and it refused. The commit was
// already fabd's (a `fab test` shipped it), so the client names its tree from fabd's copy for this project and repo and the
// block is heard; with neither holding it, the refusal says where it looked.
func TestAnAgreeOutsideTheCheckoutIsHeardFromFabdsCopy(t *testing.T) {
	tip, tree := strings.Repeat("a", 40), strings.Repeat("b", 40)
	held := true
	fake := fabdtest.New(t, func(op string, fields map[string]any) map[string]any {
		if op != "source.check" || fields["project"] != "try" || fields["repo"] != "sample" || fields["tip"] != tip {
			t.Errorf("fabd asked %s %v", op, fields)
		}
		if !held {
			return map[string]any{"ok": true, "tree": nil, "origin": "store", "haves": []any{}}
		}
		return map[string]any{"ok": true, "tree": tree, "origin": "store", "haves": []any{}}
	})
	fabdtest.Env(t, fake, "try", "sample")
	t.Setenv("FABD_CLIENT_ROOT", "")
	elsewhere := t.TempDir()
	inDir(t, elsewhere)
	for _, tc := range []struct {
		held bool
		rc   int
		ops  string
	}{{true, 0, "chat.meld,meld.block,chat.post"}, {false, 2, "chat.meld"}} {
		held = tc.held
		state := t.TempDir()
		key := seatKey(t, state)
		var heard any
		sock, ops := meldFake(t, state, tip, func(req, _ map[string]any) {
			if req["op"] == "meld.block" {
				heard = req["tree"]
			}
		})
		rc := chatMeldCall(chatTransport{sock: sock, keyFile: key, timeoutMs: 2000}, 2*time.Second, map[string]any{"via": "meld", "args": []string{"agree"}})
		if rc != tc.rc || strings.Join(ops(), ",") != tc.ops {
			t.Fatalf("held=%v: rc %d ops %q, want %d %q", tc.held, rc, strings.Join(ops(), ","), tc.rc, tc.ops)
		}
		if tc.held && heard != tree {
			t.Fatalf("heard tree %v, want fabd's %s", heard, tree)
		}
	}
	real, _ := filepath.EvalSymlinks(elsewhere)
	if err := func() error { _, err := chatTipTree(tip, "try", "sample"); return err }(); err == nil ||
		!strings.Contains(err.Error(), real) || !strings.Contains(err.Error(), "fabd's copy of try/sample doesn't hold it") {
		t.Fatalf("the refusal does not say where it looked: %v", err)
	}
}

// The composed boundary must carry local /2 consent on the FIRST hearing, never
// a /1 hearing followed by an upgrade. A refused pre-hear must precede every post,
// including non-block rows. Old servers with no pre-hear block still forward once
// after posting, and explicit consent must fail if that fallback cannot hear it.
func TestMeldHearingPreservesExplicitConsentAndRefusal(t *testing.T) {
	repo := t.TempDir()
	gitIn(t, repo, "init", "-q", "-b", "main")
	gitIn(t, repo, "commit", "--allow-empty", "-qm", "one")
	tip := gitIn(t, repo, "rev-parse", "HEAD")
	tree := gitIn(t, repo, "rev-parse", "HEAD^{tree}")
	inDir(t, repo)
	patch := json.RawMessage(`{"binding":"lane-patch","target_ref":"refs/heads/main","base":"original-base"}`)
	patchFile := filepath.Join(t.TempDir(), "patch.json")
	if err := os.WriteFile(patchFile, patch, 0o600); err != nil {
		t.Fatal(err)
	}
	var wantPatch any
	if err := json.Unmarshal(patch, &wantPatch); err != nil {
		t.Fatal(err)
	}
	for _, tc := range []struct {
		name                                                   string
		v2, legacy, refuse, noBlock, noScope, noRepo, extraRow bool
		reviewerRecipe                                         bool
		repeat                                                 int
		rc                                                     int
		ops, diagnostic                                        string
	}{
		{name: "ordinary never infers v2", repeat: 1, ops: "chat.meld,meld.block,chat.post"},
		{name: "explicit v2 first hearing and replay", v2: true, repeat: 2, ops: "chat.meld,meld.block,chat.post"},
		{name: "v2 first hearing keeps room reviewers", v2: true, reviewerRecipe: true, repeat: 1, ops: "chat.meld,meld.block,chat.post"},
		{name: "v2 refusal keeps resident reviewer remedy", v2: true, reviewerRecipe: true, refuse: true, repeat: 1, rc: 2, ops: "chat.meld,meld.block", diagnostic: "MELD-NOT-HEARD"},
		{name: "v2 auto join before outcome", v2: true, extraRow: true, repeat: 1, ops: "chat.meld,meld.block,chat.post,chat.post"},
		{name: "ordinary refusal before any post", refuse: true, repeat: 1, rc: 2, ops: "chat.meld,meld.block", diagnostic: "MELD-NOT-HEARD"},
		{name: "v2 refusal before any post", v2: true, refuse: true, repeat: 1, rc: 2, ops: "chat.meld,meld.block", diagnostic: "MELD-NOT-HEARD"},
		{name: "v2 missing scope posts nothing", v2: true, noScope: true, repeat: 1, rc: 2, ops: "chat.meld", diagnostic: "patch consent requires explicit FABD_PROJECT"},
		{name: "v2 missing checkout posts nothing", v2: true, noRepo: true, repeat: 1, rc: 2, ops: "chat.meld", diagnostic: "MELD-NOT-HEARD"},
		{name: "legacy ordinary fallback", legacy: true, repeat: 1, ops: "chat.meld,chat.post,meld.block"},
		{name: "legacy v2 fallback", v2: true, legacy: true, repeat: 1, ops: "chat.meld,chat.post,meld.block"},
		{name: "legacy v2 refusal exits 2", v2: true, legacy: true, refuse: true, repeat: 1, rc: 2, ops: "chat.meld,chat.post,meld.block", diagnostic: "fleetd refused this block"},
		{name: "legacy v2 missing block exits 2", v2: true, legacy: true, noBlock: true, repeat: 1, rc: 2, ops: "chat.meld,chat.post", diagnostic: "explicit patch consent needs an outcome block"},
		{name: "ordinary row without a block", legacy: true, noBlock: true, repeat: 1, ops: "chat.meld,chat.post"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			state := t.TempDir()
			key := seatKey(t, state)
			t.Setenv("FABD_PROJECT", "try")
			t.Setenv("FABD_REPO", "sample")
			t.Setenv("FABD_CLIENT_ROOT", "")
			if tc.noScope {
				t.Setenv("FABD_PROJECT", "")
				t.Setenv("FABD_REPO", "")
			}
			if tc.noRepo {
				t.Setenv("FABD_SOCKET", "") // no fabd to ask either: the one refusal
				inDir(t, t.TempDir())
			}
			wantBlock := "MELD OUTCOME: AGREED | BAR: b | FALSIFIERS: f | FINDINGS: none | TIP: " + tip + " | NEXT: n [DONE]"
			agree, unheard := "", ""
			if tc.reviewerRecipe {
				// The resident, not this client, derives participants and NEXT from the room.
				wantBlock = strings.Replace(wantBlock, "NEXT: n", "NEXT: reader-a,reader-b reads "+tip, 1)
				agree = "fleet chat meld agree meld-1 " + tip + " --bar 'main no redder' --falsifiers 'unit tests; route table' --findings none --next 'reader-a,reader-b reads " + tip + "'"
				unheard = "MELD-NOT-HEARD room=meld-1: resident-owned refusal; reviewer recipe: " + agree
			}
			sock, ops := meldFake(t, state, tip, func(req, resp map[string]any) {
				data := resp["data"].(map[string]any)
				switch req["op"] {
				case "chat.meld":
					posts := data["posts"].([]any)
					row := posts[0].(map[string]any)
					// Server/history metadata cannot authorize /2 without the flag.
					block := row["block"].(map[string]any)
					block["agreement_v"], block["patch"] = 2, wantPatch
					if tc.reviewerRecipe {
						block["block"], block["author"], block["agree"], block["unheard"] = wantBlock, false, agree, unheard
						row["row"].(map[string]any)["text"] = "[MELD e:1] " + wantBlock
					}
					if tc.legacy {
						delete(row, "block")
					} else if tc.refuse || tc.extraRow {
						plain := map[string]any{"row": map[string]any{"id": "plain"}, "room": "meld-1",
							"sign_hex": hex.EncodeToString([]byte("arc-chat-row/1\n{}"))}
						data["posts"] = append([]any{plain}, posts...)
					}
				case "chat.post":
					if tc.noBlock || req["row"].(map[string]any)["id"] == "plain" {
						delete(data, "block")
					}
				case "meld.block":
					if req["tree"] != tree || req["project"] != "try" || req["repo"] != "sample" || req["author"] != !tc.reviewerRecipe {
						t.Errorf("lost hearing scope: tree=%v project=%v repo=%v author=%v", req["tree"], req["project"], req["repo"], req["author"])
					}
					if req["block"] != wantBlock {
						t.Errorf("hearing changed reviewer identity or outcome: %v, want %s", req["block"], wantBlock)
					}
					wantKey := "block:seat-a:abcdefabcdef"
					if tc.v2 {
						digest := sha256.Sum256(append([]byte(wantKey+"\x00"), patch...))
						wantKey = fmt.Sprintf("block-patch:%x", digest)
						if req["agreement_v"] != float64(2) || !reflect.DeepEqual(req["patch"], wantPatch) {
							t.Errorf("explicit /2 consent lost on hearing: %v", req)
						}
					} else {
						if _, ok := req["agreement_v"]; ok {
							t.Error("ordinary hearing inferred /2 from server metadata")
						}
						if _, ok := req["patch"]; ok {
							t.Error("ordinary hearing inferred patch consent")
						}
					}
					if req["key"] != wantKey {
						t.Errorf("hearing key = %v, want %s", req["key"], wantKey)
					}
					if tc.refuse {
						resp["ok"], resp["error"], resp["detail"] = false, "block_refused", "synthetic hearing refusal"
					}
				}
			})
			args := []string{"chat", "meld", "--sock", sock, "--key-file", key, "agree", "meld-1", tip}
			if !tc.reviewerRecipe {
				args = append(args, "--author")
			}
			if tc.v2 {
				args = append(args, "--patch-metadata", patchFile)
			}
			for i := 0; i < tc.repeat; i++ {
				_, stderr, rc := runCLI(t, "", args...)
				if rc != tc.rc || (tc.diagnostic != "" && !strings.Contains(stderr, tc.diagnostic)) {
					t.Errorf("rc=%d, want %d; stderr=%q, want %q", rc, tc.rc, stderr, tc.diagnostic)
				}
				if tc.reviewerRecipe && tc.refuse {
					want := "fleet chat: fleetd refused this block: block_refused: synthetic hearing refusal\n" + unheard + "\n"
					if stderr != want {
						t.Errorf("resident remedy changed or duplicated: stderr=%q, want %q", stderr, want)
					}
				}
			}
			wantOps := strings.TrimSuffix(strings.Repeat(tc.ops+",", tc.repeat), ",")
			if got := strings.Join(ops(), ","); got != wantOps {
				t.Fatalf("ops %q, want %q", got, wantOps)
			}
		})
	}
}

// Naive r11 #2: a sealed review's step read `fab land --repo <checkout> --tip SHA`, a placeholder the newcomer had to fill. The client
// fills it: the checkout this folder is in when it holds the tip, else no --repo when fabd holds the tip, else it stays as said.
func TestASealedReviewsLandStepNamesTheCallersCheckout(t *testing.T) {
	repo := t.TempDir()
	gitIn(t, repo, "init", "-q", "-b", "main")
	gitIn(t, repo, "commit", "-q", "--allow-empty", "-m", "x")
	tip := gitIn(t, repo, "rev-parse", "HEAD")
	step := func() string {
		return chatFillCheckout([]string{"next: land it: fab land --repo <checkout> --tip " + tip})[0]
	}
	held := false
	fake := fabdtest.New(t, func(op string, fields map[string]any) map[string]any {
		if op != "source.check" || fields["tip"] != tip {
			t.Errorf("fabd asked %s %v", op, fields)
		}
		if !held {
			return map[string]any{"ok": true, "tree": nil, "origin": "store", "haves": []any{}}
		}
		return map[string]any{"ok": true, "tree": strings.Repeat("b", 40), "origin": "store", "haves": []any{}}
	})
	fabdtest.Env(t, fake, "try", "sample")
	t.Setenv("FABD_CLIENT_ROOT", "")
	inDir(t, repo)
	top := gitIn(t, repo, "rev-parse", "--show-toplevel")
	if got, want := step(), "next: land it: fab land --repo "+top+" --tip "+tip; got != want {
		t.Fatalf("in the checkout: %q, want %q", got, want)
	}
	inDir(t, t.TempDir())
	if got := step(); got != "next: land it: fab land --repo <checkout> --tip "+tip {
		t.Fatalf("no checkout and fabd lacks it: %q, want the line as fleetd said it", got)
	}
	held = true
	if got, want := step(), "next: land it: fab land --tip "+tip; got != want {
		t.Fatalf("fabd holds it: %q, want %q", got, want)
	}
	// Anything else passes through untouched.
	for _, line := range []string{"next: nothing here", "fab land --repo <checkout> --tip short"} {
		if got := chatFillCheckout([]string{line})[0]; got != line {
			t.Fatalf("%q became %q", line, got)
		}
	}
}
