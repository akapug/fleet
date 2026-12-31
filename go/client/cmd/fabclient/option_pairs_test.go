package fabclient

import (
	"encoding/base64"
	"encoding/json"
	"fmt"
	"net"
	"path/filepath"
	"slices"
	"strings"
	"testing"
)

// Every pair here was once read in one branch and dropped without a word in another: --json without --detach printed no
// job, and a caller read that as tests that never ran.
func TestFabTestReadsOrRefusesEveryOptionPair(t *testing.T) {
	t.Setenv("FAB_HOME", t.TempDir())
	t.Setenv("FLEET_CHAT_NAME", "")
	t.Setenv("CLAUDE_CODE_SESSION_ID", "")
	repoDir, tree := initGitBranchRepo(t, "main")
	receipt, _ := json.Marshal(map[string]any{"outcome": "ACCEPTED", "receipt_id": "rcpt_pair", "commit_seq": 1})
	rootDir := filepath.Join(t.TempDir(), "client-root")
	startFakeServer(t, rootDir, "demo", "repo", func(_ net.Conn, req map[string]any) (map[string]any, bool) {
		switch req["op"] {
		case "source.check":
			return map[string]any{"ok": true, "held": true, "tree": tree}, true
		case "job.submit":
			return map[string]any{"ok": true, "job": "job_pair", "project_id": "demo", "state": "ACCEPTED",
				"receipt": string(receipt), "replayed": false,
				"job_record": map[string]any{"job_id": "job_pair", "land_priority": false, "kind": "TEST"}}, true
		case "job.wait":
			return map[string]any{"ok": true, "job": map[string]any{"job_id": "job_pair", "terminal": true, "revision": 2,
				"state": "SUCCEEDED", "node": "n001", "exit_code": 0}}, true
		case "job.log":
			return map[string]any{"ok": true, "text": base64.StdEncoding.EncodeToString([]byte("ran")), "next": 3,
				"eof": true, "total": 3, "stored": 3}, true
		}
		return map[string]any{"ok": false, "error": "UNKNOWN_OPERATION", "detail": fmt.Sprint(req["op"])}, true
	})
	for _, pair := range []struct {
		words   []string
		refused string // what the refusal names; "" when the call runs and prints the job
	}{
		{words: []string{"--json"}},
		{words: []string{"--json", "--quiet"}},
		{words: []string{"--json", "--detach"}},
		{words: []string{"--snapshot", "--no-snapshot"}, refused: "--snapshot"},
		{words: []string{"--snapshot", "--ref", "HEAD"}, refused: "--snapshot"},
		{words: []string{"--open-home", "--isolated-home"}, refused: "--open-home"},
		{words: []string{"--supersede-key", "k", "--no-supersede"}, refused: "--supersede-key"},
		{words: []string{"--supersede-key", "k", "--kind", "LAND"}, refused: "--supersede-key"},
	} {
		args := append([]string{"test", "--client-root", rootDir, "--repo", repoDir}, pair.words...)
		code, out := captureMerged(append(args, "--", "true"))
		if pair.refused != "" {
			if code != 1 || !strings.Contains(out, pair.refused) || !strings.Contains(out, "Nothing was submitted") {
				t.Errorf("%v: exit=%d, want a refusal naming %s:\n%s", pair.words, code, pair.refused, out)
			}
			continue
		}
		said := strings.Contains(out, "fab job log job_pair --offset 0 --follow") && strings.Contains(out, "the failed tests stand at the end of that log")
		if quiet, detached := slices.Contains(pair.words, "--quiet"), slices.Contains(pair.words, "--detach"); said == (quiet || detached) {
			t.Errorf("%v: names the streaming read=%v:\n%s", pair.words, said, out)
		}
		lines := strings.Split(strings.TrimRight(out, "\n"), "\n")
		var doc map[string]any
		if err := json.Unmarshal([]byte(lines[len(lines)-1]), &doc); err != nil || code != 0 ||
			(doc["job_id"] != "job_pair" && doc["job"] != "job_pair") {
			t.Errorf("%v: exit=%d, want the job object last:\n%s", pair.words, code, out)
		}
	}
}
