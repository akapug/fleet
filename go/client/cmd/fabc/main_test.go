package main

import (
	"archive/tar"
	"encoding/base64"
	"encoding/json"
	"fmt"
	"io"
	"os"
	"os/exec"
	"path/filepath"
	"regexp"
	"strings"
	"testing"
	"time"

	"github.com/akapug/fleet/client/internal/fabd"
	"github.com/akapug/fleet/client/internal/fabdtest"
)

// ------------------------------------------------------------- argv parsing

func TestTakeRemovesAllPairsLastWins(t *testing.T) {
	argv := []string{"a", "--key", "one", "b", "--key", "two", "c"}
	value, found, rest, err := take(argv, "--key")
	if err != nil {
		t.Fatal(err)
	}
	if !found || value != "two" {
		t.Fatalf("value=%q found=%v", value, found)
	}
	if strings.Join(rest, " ") != "a b c" {
		t.Fatalf("rest = %v", rest)
	}
	// The caller's slice is not mutated — _take deletes in place, but the
	// port copies; what matters is rest is right.
	if argv[1] != "--key" {
		t.Fatalf("input argv mutated: %v", argv)
	}
}

func TestTakeAbsent(t *testing.T) {
	value, found, rest, err := take([]string{"x"}, "--key")
	if err != nil || found || value != "" {
		t.Fatalf("value=%q found=%v err=%v", value, found, err)
	}
	if strings.Join(rest, " ") != "x" {
		t.Fatalf("rest = %v", rest)
	}
}

func TestTakeMissingValue(t *testing.T) {
	_, _, _, err := take([]string{"--key"}, "--key")
	if err == nil || err.Error() != "fab: --key needs a value" {
		t.Fatalf("err = %v", err)
	}
	// A flag at the end errors even when an earlier pair was fine —
	// _take's `while name in argv` finds the first index each pass.
	_, _, _, err = take([]string{"--key", "a", "--key"}, "--key")
	if err == nil {
		t.Fatal("expected the trailing --key to error")
	}
}

func TestTakeFlagAsValue(t *testing.T) {
	// --key --project: "--project" is --key's VALUE, not a flag — _take
	// consumes argv[where+1] blindly.
	value, found, rest, err := take([]string{"--key", "--project", "p"}, "--key")
	if err != nil || !found || value != "--project" {
		t.Fatalf("value=%q found=%v err=%v", value, found, err)
	}
	if strings.Join(rest, " ") != "p" {
		t.Fatalf("rest = %v", rest)
	}
}

func TestTakeAllCollectsInOrder(t *testing.T) {
	values, rest, err := takeAll([]string{"--require", "a", "x", "--require", "b"}, "--require")
	if err != nil {
		t.Fatal(err)
	}
	if strings.Join(values, ",") != "a,b" {
		t.Fatalf("values = %v", values)
	}
	if strings.Join(rest, " ") != "x" {
		t.Fatalf("rest = %v", rest)
	}
}

func TestFlagRemovesOneOccurrence(t *testing.T) {
	argv := []string{"--json", "a", "--json"}
	found, rest := flag(argv, "--json")
	if !found {
		t.Fatal("flag not found")
	}
	if strings.Join(rest, " ") != "a --json" {
		t.Fatalf("rest = %v", rest)
	}
	// A second --json survives — cmd_test's leftover check then refuses it.
	if _, rest2 := flag(rest, "--json"); strings.Join(rest2, " ") != "a" {
		t.Fatalf("second flag removal: %v", rest2)
	}
}

// ------------------------------------------------------------- pyJSON

func TestPyJSONCompactMatchesPythonDumps(t *testing.T) {
	// json.dumps({"a": 1, "b": "x"}) — default separators have spaces.
	got := pyJSON(map[string]any{"a": json.Number("1"), "b": "x"}, 0)
	if got != `{"a": 1, "b": "x"}` {
		t.Fatalf("compact = %s", got)
	}
	// json.dumps([1, "a", None, True]) with Python's spellings.
	got = pyJSON([]any{json.Number("1"), "a", nil, true}, 0)
	if got != `[1, "a", null, true]` {
		t.Fatalf("list = %s", got)
	}
	// Nested objects and empty containers stay inline.
	got = pyJSON(map[string]any{"a": map[string]any{}, "b": []any{}}, 0)
	if got != `{"a": {}, "b": []}` {
		t.Fatalf("empty = %s", got)
	}
}

func TestPyJSONIndent1MatchesPython(t *testing.T) {
	// json.dumps({"jobs": [{"a": 1}]}, indent=1)
	got := pyJSON(map[string]any{
		"jobs": []any{map[string]any{"a": json.Number("1")}},
	}, 1)
	want := "{\n \"jobs\": [\n  {\n   \"a\": 1\n  }\n ]\n}"
	if got != want {
		t.Fatalf("indent=1:\n%s\nwant:\n%s", got, want)
	}
}

func TestPyJSONStringEscapesLikeEnsureASCII(t *testing.T) {
	// Python does NOT escape <, >, & (Go's json.Marshal does).
	if got := pyJSON("a<b>&\"q\"\\", 0); got != `"a<b>&\"q\"\\"` {
		t.Fatalf("html chars = %s", got)
	}
	// ensure_ascii: non-ASCII becomes \uXXXX, astral a surrogate pair.
	if got := pyJSON("→", 0); got != `"\u2192"` {
		t.Fatalf("arrow = %s", got)
	}
	if got := pyJSON("\U0001F600", 0); got != `"\ud83d\ude00"` {
		t.Fatalf("emoji = %s", got)
	}
	// Controls take their short escapes.
	if got := pyJSON("a\nb\tc", 0); got != `"a\nb\tc"` {
		t.Fatalf("controls = %s", got)
	}
}

func TestPyJSONOrderedKeepsLiteralOrder(t *testing.T) {
	// identify()'s dict order is principal, fleet, name, domain_id —
	// insertion order, which a sorted map would lose.
	got := pyJSON(pyOrdered{
		{"principal", "p"}, {"fleet", "f"}, {"name", "n"}, {"domain_id", "d"},
	}, 0)
	want := `{"principal": "p", "fleet": "f", "name": "n", "domain_id": "d"}`
	if got != want {
		t.Fatalf("ordered = %s", got)
	}
}

func TestPyJSONNullsAndNumbers(t *testing.T) {
	got := pyJSON(pyOrdered{{"revision", nil}, {"replayed", false}}, 0)
	if got != `{"revision": null, "replayed": false}` {
		t.Fatalf("nulls = %s", got)
	}
	// json.Number keeps the source literal — what Python's int does.
	if got := pyJSON(json.Number("18446744073709551615"), 0); got != "18446744073709551615" {
		t.Fatalf("bignum = %s", got)
	}
}

// ------------------------------------------------------------- resources

func TestTestResources(t *testing.T) {
	res, err := testResources("2", "1.5", "", "0.5")
	if err != nil {
		t.Fatal(err)
	}
	if res["cpu_millicores"] != int64(2000) {
		t.Fatalf("cpu = %v", res["cpu_millicores"])
	}
	if res["memory_bytes"] != int64(1.5*(1<<30)) {
		t.Fatalf("memory = %v", res["memory_bytes"])
	}
	if res["wall_ms"] != int64(30000) {
		t.Fatalf("wall = %v", res["wall_ms"])
	}
	if _, present := res["scratch_bytes"]; present {
		t.Fatal("empty --scratch-gb must not appear")
	}
	// float() whitespace and exponent forms.
	res, err = testResources(" 2 ", "", "", "1e-3")
	if err != nil {
		t.Fatal(err)
	}
	if res["cpu_millicores"] != int64(2000) || res["wall_ms"] != int64(60) {
		t.Fatalf("res = %v", res)
	}
	// "0" is truthy as a string: the key IS sent, as 0.
	res, err = testResources("0", "", "", "")
	if err != nil {
		t.Fatal(err)
	}
	if res["cpu_millicores"] != int64(0) {
		t.Fatalf("zero = %v", res)
	}
	for _, bad := range []string{"abc", "nan", "inf", "-inf", "1.2.3"} {
		if _, err := testResources(bad, "", "", ""); err == nil {
			t.Fatalf("--cores %q accepted", bad)
		}
	}
	if res, err := testResources("", "", "", ""); err != nil || res != nil {
		t.Fatalf("empty resources = %v, %v", res, err)
	}
}

func TestCoresRange(t *testing.T) {
	for word, want := range map[string][2]any{"12": {0, "12"}, "2:12": {2, "12"}, "": {0, ""}, "auto": {0, "auto"}} {
		least, most, err := coresRange(word)
		if err != nil || least != want[0] || most != want[1] {
			t.Fatalf("coresRange(%q) = %d, %q, %v; want %v", word, least, most, err, want)
		}
	}
	for _, bad := range []string{"0:4", "5:4", "a:4", "2:"} {
		if _, _, err := coresRange(bad); err == nil {
			t.Fatalf("--cores %q accepted", bad)
		}
	}
}

// ------------------------------------------------------------- run() e2e

// canned is a handler that answers the happy-path verbs a test drives.
type canned struct {
	t       *testing.T
	jobID   string
	project string
}

func (c *canned) handle(op string, fields map[string]any) map[string]any {
	switch op {
	case "whoami":
		return map[string]any{"ok": true, "principal": "prn_1", "fleet": "fleet_a",
			"name": "seat", "domain_id": "dom_1"}
	case "config.get":
		return map[string]any{"ok": true, "doc": map[string]any{"k": "v"}, "revision": 3}
	case "config.set":
		return map[string]any{"ok": true, "revision": 4, "replayed": false}
	case "job.list":
		return map[string]any{"ok": true, "jobs": []any{
			fabdtest.Job("SUCCEEDED", map[string]any{"job_id": "job_a"}),
		}}
	case "job.get":
		return map[string]any{"ok": true, "job": fabdtest.Job("SUCCEEDED",
			map[string]any{"job_id": fields["job"]})}
	case "job.wait":
		return map[string]any{"ok": true, "job": fabdtest.Job("SUCCEEDED",
			map[string]any{"job_id": fields["job"], "revision": 9})}
	case "job.log":
		return map[string]any{"ok": true, "text": "b3V0", "next": 3, "eof": true} // "out"
	case "job.cancel":
		return map[string]any{"ok": true, "state": "CANCELLED"}
	case "job.resize":
		reply := map[string]any{"ok": true, "said": "RESIZED 4 -> 1 cores"}
		for _, name := range []string{"cores", "wall_ms"} {
			if v, ok := fields[name]; ok {
				reply[name] = v
			}
		}
		return reply
	case "job.top":
		return map[string]any{"ok": true, "top": map[string]any{"cgroup": "/cg"}, "text": "job_a on nodeA\n"}
	case "job.reconcile":
		return map[string]any{"ok": true, "state": "RECONCILED"}
	case "job.submit":
		return map[string]any{"ok": true,
			"receipt":    `{"outcome":"ACCEPTED","receipt_id":"rcp_1","commit_seq":7}`,
			"replayed":   false,
			"job":        c.jobID,
			"state":      "ACCEPTED",
			"project_id": c.project}
	case "source.check":
		tip, _ := fields["tip"].(string)
		return map[string]any{"ok": true, "tree": "tree_" + tip,
			"origin": "forge", "haves": []any{}, "pack_threads": 2}
	}
	return map[string]any{"ok": false, "error": "UNKNOWN_OPERATION", "detail": op}
}

func setupEnv(t *testing.T, handle func(string, map[string]any) map[string]any) *fabdtest.Server {
	t.Helper()
	s := fabdtest.New(t, handle)
	fabdtest.Env(t, s, "proj_env", "repo_env")
	return s
}

func TestRunWant(t *testing.T) {
	s := setupEnv(t, func(op string, fields map[string]any) map[string]any {
		return map[string]any{"ok": true, "label": fields["label"], "cores": fields["cores"], "waiting": 42}
	})
	if code := run([]string{"want", "lane-a", "8"}); code != 0 {
		t.Fatalf("want exit = %d", code)
	}
	if code := run([]string{"want", "lane-a", "0"}); code != 0 {
		t.Fatalf("want withdraw exit = %d", code)
	}
	seen := s.Seen()
	if len(seen) != 2 || seen[0].Op != "node.want" || seen[0].Fields["label"] != "lane-a" || seen[1].Fields["cores"] != float64(0) {
		t.Fatalf("seen = %+v", seen)
	}
	for _, argv := range [][]string{{"want"}, {"want", "x"}, {"want", "x", "abc"}, {"want", "x", "-1"}, {"want", "x", "08"}} {
		if got := run(argv); got != 1 {
			t.Fatalf("%v exit = %d, want 1", argv, got)
		}
	}
}

func TestRunWhoami(t *testing.T) {
	s := setupEnv(t, (&canned{t: t, jobID: "job_1", project: "proj_env"}).handle)
	if code := run([]string{"whoami"}); code != 0 {
		t.Fatalf("whoami exit = %d", code)
	}
	seen := s.Seen()
	if len(seen) != 1 || seen[0].Op != "whoami" {
		t.Fatalf("seen = %+v", seen)
	}
}

func TestRunJobVerbs(t *testing.T) {
	c := &canned{t: t, jobID: "job_1", project: "proj_env"}
	s := setupEnv(t, c.handle)
	for _, argv := range [][]string{
		{"job", "list"},
		{"job", "get", "job_a"},
		{"job", "wait", "job_a"},
		{"job", "log", "job_a"},
		{"job", "cancel", "job_a"},
		{"job", "resize", "job_a", "--cores", "1"},
		{"job", "resize", "job_a", "--wall-min", "1818"},
		{"job", "resize", "job_a", "--cores", "2", "--wall-min", "0.5"},
		{"job", "reconcile", "job_a", "not-started"},
		{"job", "top", "job_a"},
		{"job", "top", "job_a", "--json"},
		{"config", "get"},
	} {
		if code := run(argv); code != 0 {
			t.Fatalf("%v exit = %d", argv, code)
		}
	}
	ops := []string{}
	for _, r := range s.Seen() {
		ops = append(ops, r.Op)
	}
	want := "job.list job.get job.wait job.log job.get job.cancel job.resize job.resize job.resize job.reconcile job.top job.top config.get"
	if strings.Join(ops, " ") != want {
		t.Fatalf("ops = %q, want %q", strings.Join(ops, " "), want)
	}
	// --cores alone sends cores and no wall, --wall-min alone the wall in whole milliseconds and no cores, both both.
	seen := s.Seen()
	for i, want := range []map[string]any{{"cores": float64(1)}, {"wall_ms": float64(1818 * 60000)},
		{"cores": float64(2), "wall_ms": float64(30000)}} {
		got := seen[6+i].Fields
		for _, name := range []string{"cores", "wall_ms"} {
			if got[name] != want[name] {
				t.Fatalf("resize %d %s = %v, want %v (fields %v)", i, name, got[name], want[name], got)
			}
		}
	}
}

func TestJobListRunningAsksLiveAndRefusesOtherWords(t *testing.T) {
	c := &canned{t: t, jobID: "job_1", project: "proj_env"}
	s := setupEnv(t, c.handle)
	for _, argv := range [][]string{{"job", "list", "--running"}, {"job", "list"}} {
		if code := run(argv); code != 0 {
			t.Fatalf("%v exit = %d", argv, code)
		}
	}
	seen := s.Seen()
	if len(seen) != 2 || seen[0].Fields["live"] != true {
		t.Fatalf("--running sent %+v, want live true", seen)
	}
	if _, ok := seen[1].Fields["live"]; ok {
		t.Fatalf("a plain list sent live: %+v", seen[1].Fields)
	}
	for _, argv := range [][]string{{"job", "list", "--live"}, {"job", "list", "--runing"}, {"job", "list", "job_x"}} {
		if code := run(argv); code != 1 {
			t.Fatalf("%v exit = %d, want 1 (refused)", argv, code)
		}
	}
	if len(s.Seen()) != 2 {
		t.Fatalf("a refused list was sent: %+v", s.Seen())
	}
}

func TestResizeFields(t *testing.T) {
	for _, bad := range [][]string{{}, {"--cores", "0"}, {"--cores", "x"}, {"--wall-min", "0"}, {"--wall-min", "-3"},
		{"--wall-min", "nan"}, {"--wall-min", "inf"}, {"--wall-min", "x"}, {"--wall-min"}} {
		if _, _, err := resizeFields(bad); err == nil {
			t.Fatalf("resizeFields(%v) accepted", bad)
		}
	}
	if _, rest, err := resizeFields([]string{"--cores", "2", "--nope"}); err == nil || !strings.Contains(fmt.Sprint(err), "--nope") {
		t.Fatalf("resizeFields with an unknown option = %v %v, want a refusal naming --nope", rest, err)
	}
	got, _, err := resizeFields([]string{"--wall-min", "180"})
	if err != nil || len(got) != 1 || got["wall_ms"] != int64(180*60000) {
		t.Fatalf("--wall-min 180 = %v, %v", got, err)
	}
}

// TestResizeNamesAFabdThatDropsTheWall: a fabd from before --wall-min moves the cores and leaves wall_ms out of its reply;
// the client says it raised no wall rather than printing the cores line as if both moved.
func TestResizeNamesAFabdThatDropsTheWall(t *testing.T) {
	s := fabdtest.New(t, func(op string, fields map[string]any) map[string]any {
		return map[string]any{"ok": true, "cores": fields["cores"], "said": "RESIZED 4 -> 2 cores"}
	})
	fabdtest.Env(t, s, "p", "r")
	if got := run([]string{"job", "resize", "job_x", "--cores", "2", "--wall-min", "60"}); got == 0 {
		t.Fatal("a dropped wall exited 0")
	}
	if got := run([]string{"job", "resize", "job_x", "--cores", "2"}); got != 0 {
		t.Fatalf("--cores alone exit = %d", got)
	}
}

func TestRunJobWaitExitCodes(t *testing.T) {
	for _, tc := range []struct {
		state string
		code  int
		extra map[string]any
	}{
		{"SUCCEEDED", 0, nil},
		{"FAILED", 3, map[string]any{"exit_code": 3}},
		{"FAILED", 1, map[string]any{"exit_code": nil}},
		{"CANCELLED", 130, nil},
		// UNKNOWN is the only non-terminal follow() returns; exit_for
		// maps it to 94 like any other non-terminal state.
		{"UNKNOWN", 94, map[string]any{"terminal": false, "reason": "node lost"}},
	} {
		s := fabdtest.New(t, func(op string, fields map[string]any) map[string]any {
			if op == "job.wait" {
				doc := fabdtest.Job(tc.state, map[string]any{"job_id": fields["job"]})
				for k, v := range tc.extra {
					doc[k] = v
				}
				return map[string]any{"ok": true, "job": doc}
			}
			return map[string]any{"ok": true}
		})
		fabdtest.Env(t, s, "p", "r")
		if got := run([]string{"job", "wait", "job_x"}); got != tc.code {
			t.Fatalf("%s exit = %d, want %d", tc.state, got, tc.code)
		}
	}
}

func TestRunJobWaitNonTerminalLoops(t *testing.T) {
	// A non-terminal, non-UNKNOWN wait must loop on job.wait — the
	// server-side long-poll — never fall back to get+sleep. The second
	// reply is terminal.
	var n int
	s := fabdtest.New(t, func(op string, fields map[string]any) map[string]any {
		n++
		if op == "job.wait" {
			if n == 1 {
				return map[string]any{"ok": true, "job": fabdtest.Job("RUNNING",
					map[string]any{"job_id": fields["job"], "terminal": false, "revision": 2})}
			}
			return map[string]any{"ok": true, "job": fabdtest.Job("SUCCEEDED",
				map[string]any{"job_id": fields["job"], "revision": 3})}
		}
		return map[string]any{"ok": true}
	})
	fabdtest.Env(t, s, "p", "r")
	if got := run([]string{"job", "wait", "job_x"}); got != 0 {
		t.Fatalf("wait exit = %d", got)
	}
	waits := 0
	for _, r := range s.Seen() {
		if r.Op == "job.wait" {
			waits++
		}
		if r.Op == "job.get" {
			t.Fatal("follow polled job.get — it must long-poll job.wait")
		}
	}
	if waits != 2 {
		t.Fatalf("waits = %d", waits)
	}
}

// TestRunJobGetSaysAFallback: `fab job get` of a job that ran off its --host preference says so on stderr ahead of the
// record, so the summary cannot be read as the named node's; a job that ran where it was pinned says nothing extra.
func TestRunJobGetSaysAFallback(t *testing.T) {
	const note = "ran on node-b, not node-a (preference fell back after 61 s: node-a is held; node.pin_patience_s 60, --fallback)"
	for _, tc := range []struct {
		doc  map[string]any
		want string
	}{
		{map[string]any{"id": "job_x", "node": "node-b", "placement_note": note}, "fab: job job_x: " + note + "\n"},
		{map[string]any{"id": "job_x", "node": "node-a", "placement_note": nil}, ""},
		{map[string]any{"id": "job_x", "state": "RUNNING", "terminal": false, "placement_note": note}, "fab: job job_x: " + note + "\n"},
		{map[string]any{"id": "job_x", "state": "SUCCEEDED", "terminal": true, "placement_note": note}, ""},
	} {
		s := fabdtest.New(t, func(op string, fields map[string]any) map[string]any {
			return map[string]any{"ok": true, "job": tc.doc}
		})
		fabdtest.Env(t, s, "p", "r")
		said, code := captureStderr(t, []string{"job", "get", "job_x"})
		if code != 0 || said != tc.want {
			t.Fatalf("fab job get: exit %d stderr %q, want 0 and %q", code, said, tc.want)
		}
	}
}

func TestRunRefusedExit2(t *testing.T) {
	s := fabdtest.New(t, func(op string, fields map[string]any) map[string]any {
		return map[string]any{"ok": false, "error": "FORBIDDEN", "detail": "no grant"}
	})
	fabdtest.Env(t, s, "p", "r")
	if got := run([]string{"job", "get", "job_x"}); got != 2 {
		t.Fatalf("refused exit = %d, want 2", got)
	}
}

func TestRunUnreachableExit94(t *testing.T) {
	// The same attempts call_retrying and throughDrain make, milliseconds apart instead of the real 0.5-8 s backoff
	// and 60 s client.door_restart_wait_s closed-door wait.
	t.Cleanup(fabd.SetRetryDelays([]time.Duration{time.Millisecond, time.Millisecond, time.Millisecond, time.Millisecond, time.Millisecond}))
	t.Cleanup(fabd.SetRestartWait(5*time.Millisecond, time.Millisecond))
	tokenFile := filepath.Join(t.TempDir(), "token")
	os.WriteFile(tokenFile, []byte("t\n"), 0o600)
	t.Setenv("FABD_SOCKET", filepath.Join(t.TempDir(), "gone.sock"))
	t.Setenv("FABD_TOKEN_FILE", tokenFile)
	t.Setenv("FABD_PROJECT", "p")
	t.Setenv("FABD_REPO", "r")
	if got := run([]string{"job", "get", "job_x"}); got != 94 {
		t.Fatalf("unreachable exit = %d, want 94", got)
	}
	if got := run([]string{"whoami"}); got != 94 {
		t.Fatalf("whoami unreachable exit = %d, want 94", got)
	}
}

func TestRunUsageExits(t *testing.T) {
	if got := run(nil); got != 2 {
		t.Fatalf("empty argv exit = %d, want 2", got)
	}
	if got := run([]string{"bogus"}); got != 2 {
		t.Fatalf("unknown verb exit = %d, want 2", got)
	}
	if got := run([]string{"admin"}); got != 2 {
		t.Fatalf("out-of-scope verb exit = %d, want 2", got)
	}
	if got := run([]string{"job"}); got != 1 {
		t.Fatalf("fab job exit = %d, want 1", got)
	}
	if got := run([]string{"job", "bogus"}); got != 1 {
		t.Fatalf("fab job bogus exit = %d, want 1 (name a job first)", got)
	}
	if got := run([]string{"job", "bogus", "job_x"}); got != 1 {
		t.Fatalf("fab job bogus job_x exit = %d, want 1 (unknown verb)", got)
	}
}

func TestRunConfigSet(t *testing.T) {
	s := setupEnv(t, (&canned{t: t, jobID: "j", project: "proj_env"}).handle)
	doc := filepath.Join(t.TempDir(), "doc.json")
	if err := os.WriteFile(doc, []byte(`{"a": 1}`), 0o600); err != nil {
		t.Fatal(err)
	}
	if code := run([]string{"config", "set", "--file", doc}); code != 0 {
		t.Fatalf("config set exit = %d", code)
	}
	seen := s.Seen()
	last := seen[len(seen)-1]
	if last.Op != "config.set" {
		t.Fatalf("op = %s", last.Op)
	}
	// The doc went through as parsed JSON, and the key minted.
	if d, ok := last.Fields["doc"].(map[string]any); !ok || d["a"] != float64(1) {
		t.Fatalf("doc = %v", last.Fields["doc"])
	}
	if k, _ := last.Fields["key"].(string); !strings.HasPrefix(k, "fabc-") {
		t.Fatalf("key = %v", last.Fields["key"])
	}
}

func TestRunTestVerbEndToEnd(t *testing.T) {
	repo := makeGitRepo(t)
	c := &canned{t: t, jobID: "job_sub", project: "proj_env"}
	s := setupEnv(t, c.handle)
	code := run([]string{"test", "--repo", repo, "--quiet", "--key", "fabc-fixed",
		"--", "true"})
	if code != 0 {
		t.Fatalf("fab test exit = %d", code)
	}
	seen := s.Seen()
	ops := []string{}
	for _, r := range seen {
		ops = append(ops, r.Op)
	}
	// source.check (held) -> job.submit -> job.wait -> job.log.
	want := "source.check job.submit job.wait job.log"
	if strings.Join(ops, " ") != want {
		t.Fatalf("ops = %q, want %q", strings.Join(ops, " "), want)
	}
	var submit map[string]any
	for _, r := range seen {
		if r.Op == "job.submit" {
			submit = r.Fields
		}
	}
	if submit == nil {
		t.Fatal("no job.submit")
	}
	if submit["key"] != "fabc-fixed" || submit["project"] != "proj_env" ||
		submit["repo"] != "repo_env" || submit["kind"] != "TEST" {
		t.Fatalf("submit fields = %v", submit)
	}
	if argv, ok := submit["argv"].([]any); !ok || len(argv) != 1 || argv[0] != "true" {
		t.Fatalf("argv = %v", submit["argv"])
	}
	if submit["tip"] == "" || submit["tree"] == "" {
		t.Fatalf("tip/tree = %v %v", submit["tip"], submit["tree"])
	}
	// --quiet suppressed the key line; the receipt line too.
}

func TestAllEightNativeTestOptions(t *testing.T) {
	for _, tc := range []struct {
		args  []string
		field string
		want  any
	}{
		{[]string{"--p0"}, "priority", "p0"},
		{[]string{"--research"}, "priority", "research"},
		{[]string{"--priority=p0"}, "priority", "p0"},
		{[]string{"--control", "main"}, "control", "main"},
		{[]string{"--cache-results"}, "cache_results", true},
		{[]string{"--rerun-since", "HEAD"}, "rerun_since", "HEAD"},
		{[]string{"--focus"}, "focus", true},
		{[]string{"--plan"}, "dry_run", true},
	} {
		t.Run(strings.Join(tc.args, " "), func(t *testing.T) {
			repo := makeGitRepo(t)
			c := &canned{t: t, jobID: "job_options", project: "proj_env"}
			s := setupEnv(t, func(op string, fields map[string]any) map[string]any {
				if op == "job.submit" && fields["dry_run"] == true {
					return map[string]any{"ok": true, "dry_run": true, "spec": map[string]any{"tip": fields["tip"]}}
				}
				return c.handle(op, fields)
			})
			args := append([]string{"test", "--repo", repo, "--quiet", "--detach"}, tc.args...)
			args = append(args, "--", "f.txt")
			if code := run(args); code != 0 {
				t.Fatalf("exit = %d", code)
			}
			want := tc.want
			if tc.field == "rerun_since" {
				sha, err := fabd.Git(repo, "rev-parse", "HEAD")
				if err != nil {
					t.Fatal(err)
				}
				want = sha
			}
			submits, follows := 0, 0
			for _, r := range s.Seen() {
				if r.Op == "job.wait" {
					follows++
				}
				if r.Op == "job.submit" {
					submits++
					if r.Fields[tc.field] != want {
						t.Fatalf("%s = %v, want %v", tc.field, r.Fields[tc.field], want)
					}
					argv := r.Fields["argv"].([]any)
					if len(argv) != 1 || argv[0] != "f.txt" {
						t.Fatalf("command flags were parsed: %v", argv)
					}
				}
			}
			if submits != 1 || follows != 0 {
				t.Fatalf("submits=%d follows=%d", submits, follows)
			}
		})
	}
}

func TestNativePriorityAliasesAreOneOption(t *testing.T) {
	for _, args := range [][]string{{"--p0", "--research"}, {"--priority", "normal", "--p0"}} {
		if code := run(append([]string{"test"}, args...)); code != 1 {
			t.Fatalf("conflict exit = %d", code)
		}
	}
}

func TestPositionalArgsWithoutSeparatorHintDashDash(t *testing.T) {
	for _, tc := range []struct {
		argv        []string
		defaultKind string
		want        string
	}{
		{
			[]string{"tests/sample/test_foo.py"},
			"TEST",
			"fab: unknown argument(s): tests/sample/test_foo.py (pass commands after `--`, e.g. `-- python3.14 -m tests tests.sample.test_foo`)",
		},
		{
			[]string{"python3.14", "-m", "tests", "tests.fleetd.test_foo"},
			"TEST",
			"fab: unknown argument(s): python3.14 -m tests tests.fleetd.test_foo (pass commands after `--`, e.g. `-- python3.14 -m tests tests.fleetd.test_foo`)",
		},
		{
			[]string{"--bogus", "tests.fleetd.test_foo"},
			"TEST",
			"fab: unknown argument(s): --bogus tests.fleetd.test_foo",
		},
	} {
		if got := unknownTestArgs(tc.argv, nil, tc.defaultKind); got != tc.want {
			t.Fatalf("got %q, want %q", got, tc.want)
		}
	}
}

func TestRunBuildVerbKind(t *testing.T) {
	repo := makeGitRepo(t)
	c := &canned{t: t, jobID: "job_b", project: "proj_env"}
	s := setupEnv(t, c.handle)
	if code := run([]string{"build", "--repo", repo, "--quiet", "--", "make"}); code != 0 {
		t.Fatalf("fab build exit = %d", code)
	}
	for _, r := range s.Seen() {
		if r.Op == "job.submit" && r.Fields["kind"] != "BUILD" {
			t.Fatalf("kind = %v, want BUILD", r.Fields["kind"])
		}
	}
}

// TestRunBuildVerbCargoSugar: `fab build` with no `--` runs cargo build plus the remaining words, and the job kind stays
// BUILD. `fab run` is the same verb without the sugar, and a word after `--` is the command's own, never cargo's.
func TestRunBuildVerbCargoSugar(t *testing.T) {
	for _, tc := range []struct {
		name string
		args []string
		argv []string
	}{
		{"sugar", []string{"build", "--release", "-p", "fixture"}, []string{"cargo", "build", "--release", "-p", "fixture"}},
		{"opaque", []string{"build", "--", "printf", "%s", "--release"}, []string{"printf", "%s", "--release"}},
		{"run has no sugar", []string{"run", "--", "make"}, []string{"make"}},
	} {
		t.Run(tc.name, func(t *testing.T) {
			repo := makeGitRepo(t)
			c := &canned{t: t, jobID: "job_sugar", project: "proj_env"}
			s := setupEnv(t, c.handle)
			args := append([]string{tc.args[0], "--repo", repo, "--quiet"}, tc.args[1:]...)
			if code := run(args); code != 0 {
				t.Fatalf("%v exit = %d", args, code)
			}
			var submit map[string]any
			for _, r := range s.Seen() {
				if r.Op == "job.submit" {
					submit = r.Fields
				}
			}
			if submit == nil {
				t.Fatal("no job.submit")
			}
			if submit["kind"] != "BUILD" {
				t.Fatalf("kind = %v, want BUILD", submit["kind"])
			}
			got, _ := submit["argv"].([]any)
			want := make([]any, len(tc.argv))
			for i, word := range tc.argv {
				want[i] = word
			}
			if fmt.Sprint(got) != fmt.Sprint(want) {
				t.Fatalf("argv = %v, want %v", got, want)
			}
		})
	}
}

// TestRunPinnedBuildVerbCargoSugar: `fab NODE build --release` is the same sugar, pinned.
func TestRunPinnedBuildVerbCargoSugar(t *testing.T) {
	repo := makeGitRepo(t)
	c := &canned{t: t, jobID: "job_pin_sugar", project: "proj_env"}
	s := setupEnv(t, func(op string, fields map[string]any) map[string]any {
		if op == "node.pin" {
			return map[string]any{"ok": true, "kind": "host", "word": fields["word"]}
		}
		return c.handle(op, fields)
	})
	if code := run([]string{"local", "build", "--repo", repo, "--quiet", "--release"}); code != 0 {
		t.Fatalf("fab local build exit = %d", code)
	}
	var submit map[string]any
	for _, r := range s.Seen() {
		if r.Op == "job.submit" {
			submit = r.Fields
		}
	}
	if submit == nil {
		t.Fatal("no job.submit")
	}
	if submit["kind"] != "BUILD" {
		t.Fatalf("kind = %v, want BUILD", submit["kind"])
	}
	if got := fmt.Sprint(submit["argv"]); got != "[cargo build --release]" {
		t.Fatalf("argv = %v", got)
	}
}

// TestRunNodeVerbIsAHardPin: `fab NODE VERB` holds the job to NODE (--strict, the verb's WHY), so a booked NODE makes
// it wait with the placer's reason instead of running elsewhere past node.pin_patience_s; --host stays a preference,
// the caller's --strict WHY stands, --fallback asks the preference back, and a ROLE word stays a role.
func TestRunNodeVerbIsAHardPin(t *testing.T) {
	repo := makeGitRepo(t)
	for _, tc := range []struct {
		name, kind string
		argv       []string
		want       string
	}{
		{"node run", "host", []string{"node-a", "run"}, "map[host:node-a strict:named node in the verb]"},
		{"node test", "host", []string{"node-a", "test"}, "map[host:node-a strict:named node in the verb]"},
		{"node flags", "host", []string{"node-a", "--isolated-home"}, "map[host:node-a strict:named node in the verb]"},
		{"own why", "host", []string{"node-a", "run", "--strict", "hardware A/B"}, "map[host:node-a strict:hardware A/B]"},
		{"fallback", "host", []string{"node-a", "run", "--fallback"}, "map[fallback:true host:node-a]"},
		{"role", "role", []string{"gpu", "run"}, "map[role:gpu]"},
		{"host flag", "", []string{"run", "--host", "node-a"}, "map[host:node-a]"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			c := &canned{t: t, jobID: "job_pin_strict", project: "proj_env"}
			s := setupEnv(t, func(op string, fields map[string]any) map[string]any {
				if op == "node.pin" {
					return map[string]any{"ok": true, "kind": tc.kind, "word": fields["word"]}
				}
				return c.handle(op, fields)
			})
			argv := append(append([]string(nil), tc.argv...), "--repo", repo, "--quiet", "--", "true")
			if code := run(argv); code != 0 {
				t.Fatalf("fab %v exit = %d", tc.argv, code)
			}
			var submit map[string]any
			for _, r := range s.Seen() {
				if r.Op == "job.submit" {
					submit = r.Fields
				}
			}
			if submit == nil {
				t.Fatal("no job.submit")
			}
			if got := fmt.Sprint(submit["placement"]); got != tc.want {
				t.Fatalf("placement = %s, want %s", got, tc.want)
			}
		})
	}
}

func TestRunTestDetachJSON(t *testing.T) {
	repo := makeGitRepo(t)
	c := &canned{t: t, jobID: "job_d", project: "proj_env"}
	setupEnv(t, c.handle)
	// --detach --json prints the receipt doc and exits before follow.
	if code := run([]string{"test", "--repo", repo, "--quiet", "--detach", "--json",
		"--key", "k", "--", "true"}); code != 0 {
		t.Fatalf("detach exit = %d", code)
	}
}

func TestRunTestRefusedExit2(t *testing.T) {
	repo := makeGitRepo(t)
	s := fabdtest.New(t, func(op string, fields map[string]any) map[string]any {
		if op == "source.check" {
			return map[string]any{"ok": false, "error": "FORBIDDEN", "detail": "no"}
		}
		return map[string]any{"ok": true}
	})
	fabdtest.Env(t, s, "p", "r")
	code := run([]string{"test", "--repo", repo, "--quiet", "--", "true"})
	if code != 2 {
		t.Fatalf("refused exit = %d, want 2", code)
	}
}

func TestRunTestUnknownArgument(t *testing.T) {
	if code := run([]string{"test", "--bogus"}); code != 1 {
		t.Fatalf("unknown arg exit = %d, want 1", code)
	}
	// DATA and artifacts are the Python client's; this one says so rather than drop them.
	for _, flag := range []string{"--input", "--artifact"} {
		if code := run([]string{"test", flag, "x", "--", "true"}); code != 1 {
			t.Fatalf("%s exit = %d, want 1", flag, code)
		}
	}
	if code := run([]string{"test", "--compiler-use", "maybe", "--", "true"}); code != 1 {
		t.Fatalf("bad compiler use exit = %d, want 1", code)
	}
}

// A bare `fab run -- true` outside a checkout said git's own "fatal: not a git repository ... GIT_DISCOVERY_ACROSS_FILESYSTEM"
// (fleet/naive-r5). The answer says what is wrong in fab's terms and the next step, for both spellings, and sends nothing.
func TestRunOutsideACheckoutNamesTheNextStep(t *testing.T) {
	c := &canned{t: t, jobID: "job_never", project: "proj_env"}
	s := setupEnv(t, c.handle)
	outside := t.TempDir()
	t.Setenv("GIT_CEILING_DIRECTORIES", filepath.Dir(outside))
	before, err := os.Getwd()
	if err != nil {
		t.Fatal(err)
	}
	if err := os.Chdir(outside); err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { os.Chdir(before) })
	for _, argv := range [][]string{{"run", "--", "true"}, {"test", "--repo", outside, "--", "true"}} {
		code, _, stderr := captureLogCommand(t, argv...)
		if code != 1 {
			t.Fatalf("%v exit = %d, want 1", argv, code)
		}
		for _, raw := range []string{"fatal:", "rev-parse", "GIT_DISCOVERY"} {
			if strings.Contains(stderr, raw) {
				t.Fatalf("%v passed git's stderr through: %q", argv, stderr)
			}
		}
		if !strings.Contains(stderr, "not inside a git checkout") && !strings.Contains(stderr, "is not a git checkout") ||
			!strings.Contains(stderr, "--repo") || !strings.Contains(stderr, "Nothing was sent") {
			t.Fatalf("%v answer names no next step: %q", argv, stderr)
		}
	}
	for _, r := range s.Seen() {
		if r.Op == "job.submit" {
			t.Fatalf("a job was submitted from outside a checkout: %v", r.Fields)
		}
	}
}

// makeGitRepo builds the smallest repo snapshot() can freeze: one commit.
func makeGitRepo(t *testing.T) string {
	t.Helper()
	dir := t.TempDir()
	run := func(args ...string) {
		cmd := exec.Command("git", append([]string{"-C", dir}, args...)...)
		cmd.Env = append(os.Environ(),
			"GIT_AUTHOR_NAME=t", "GIT_AUTHOR_EMAIL=t@t",
			"GIT_COMMITTER_NAME=t", "GIT_COMMITTER_EMAIL=t@t")
		if out, err := cmd.CombinedOutput(); err != nil {
			t.Fatalf("git %v: %v\n%s", args, err, out)
		}
	}
	run("init", "-q")
	if err := os.WriteFile(filepath.Join(dir, "f.txt"), []byte("x\n"), 0o600); err != nil {
		t.Fatal(err)
	}
	run("add", "-A")
	run("commit", "-qm", "init")
	return dir
}

func TestRunHelpNeedsNoBinding(t *testing.T) {
	t.Setenv("FABD_SOCKET", "")
	t.Setenv("FABD_CLIENT_ROOT", "")
	for _, argv := range [][]string{{"--help"}, {"help"}, {"run", "--help"}, {"test", "-h"}, {"maint", "--help"}, {"book", "--help"}, {"gc", "--help"}, {"wake", "--help"}, {"want", "--help"}, {"node-b", "--help", "--", "x"}} {
		if got := run(argv); got != 0 {
			t.Fatalf("%v exit = %d, want 0", argv, got)
		}
	}
}

// TestEachJobVerbHasItsOwnHelpNamingTheTree: naive r11 #4. `fab run --help` was fab --help, word for word the same as
// `fab test --help`, and said "any command" with nothing of the checkout every job ships.
func TestEachJobVerbHasItsOwnHelpNamingTheTree(t *testing.T) {
	t.Setenv("FABD_SOCKET", "")
	t.Setenv("FABD_CLIENT_ROOT", "")
	pages := map[string]string{}
	for _, verb := range []string{"test", "build", "run"} {
		text, code := captureStdout(t, []string{verb, "--help"})
		if code != 0 || !strings.HasPrefix(text, "usage: fab "+verb+" ") || !strings.Contains(text, "Every job runs in a git checkout's tree") ||
			!strings.Contains(text, "outside a checkout fab refuses and sends nothing") || !strings.Contains(text, "fab test|build|run") ||
			!strings.Contains(text, "job flags:") {
			t.Fatalf("fab %s --help = %q exit %d", verb, text, code)
		}
		pages[verb] = text
	}
	if pages["run"] == pages["test"] || pages["run"] == helpText {
		t.Fatal("fab run --help is another page word for word")
	}
	// The refusal it warns of is the one a job outside a checkout gets.
	if !strings.Contains(notACheckout(""), "is not inside a git checkout") {
		t.Fatalf("the refusal changed: %q", notACheckout(""))
	}
}

func TestRunPinAsksFabdFirst(t *testing.T) {
	asked := []string{}
	setupEnv(t, func(op string, fields map[string]any) map[string]any {
		asked = append(asked, op)
		return map[string]any{"ok": false, "error": "NOT_FOUND", "detail": "'nosuch' is no verb, node or role here"}
	})
	if got := run([]string{"nosuch", "--", "true"}); got != 2 {
		t.Fatalf("exit = %d, want 2", got)
	}
	if len(asked) != 1 || asked[0] != "node.pin" {
		t.Fatalf("asked %v: a typo must cost one question and no snapshot", asked)
	}
	if got := run([]string{"nosuch", "cargo", "test"}); got != 1 {
		t.Fatalf("a word with no -- exit = %d, want 1", got)
	}
}

func TestRunCutFlagsSaySo(t *testing.T) {
	setupEnv(t, func(string, map[string]any) map[string]any { return map[string]any{"ok": true} })
	for _, name := range []string{"--min-core-speed", "--isolated-limits", "--fab-source-repo"} {
		if got := run([]string{"run", name, "--", "true"}); got != 1 {
			t.Fatalf("%s exit = %d, want 1", name, got)
		}
	}
}

func TestRunMaintAndBookRead(t *testing.T) {
	setupEnv(t, func(op string, fields map[string]any) map[string]any {
		if op == "node.reboot" && fields["action"] == "status" {
			return map[string]any{"ok": true, "nodes": []any{}} // `fab maint` lists the reboot lines under the holds
		}
		if op != "node.holds" {
			t.Errorf("a list asked %s", op)
		}
		return map[string]any{"ok": true, "holds": []any{}, "displaced": []any{}, "read_at": 100}
	})
	if got := run([]string{"maint"}); got != 0 {
		t.Fatalf("maint exit = %d", got)
	}
	if got := run([]string{"book"}); got != 0 {
		t.Fatalf("book exit = %d", got)
	}
}

func TestRunMaintRefusesWhatItCannot(t *testing.T) {
	setupEnv(t, func(string, map[string]any) map[string]any { return map[string]any{"ok": true} })
	for _, argv := range [][]string{{"maint", "n", "x"}, {"maint", "n", "0"}, {"book", "n", "--hours", "0"}} {
		if got := run(argv); got != 2 {
			t.Fatalf("%v exit = %d, want 2", argv, got)
		}
	}
	for _, argv := range [][]string{{"maint", "n", "1", "book: mine"}, {"maint", "share", "n"}, {"book", "--hours", "1"}, {"book", "n", "touch"}, {"gc"}, {"gc", "n", "x"}, {"wake"}} {
		if got := run(argv); got != 1 {
			t.Fatalf("%v exit = %d, want 1", argv, got)
		}
	}
}

func TestBookMemGb(t *testing.T) {
	var sets []map[string]any
	setupEnv(t, func(op string, fields map[string]any) map[string]any {
		switch op {
		case "node.book":
			sets = append(sets, fields)
			return map[string]any{"ok": true, "until": 7300, "book": map[string]any{"holder": "lab-server", "id": "b1",
				"state": "ACTIVE", "prio": 0, "mem_gb": fields["mem_gb"]}}
		case "node.holds":
			return map[string]any{"ok": true, "read_at": 100, "displaced": []any{}, "holds": []any{map[string]any{
				"executor": "nodes", "node": "node-a", "until": 7300, "reason": "book",
				"book": map[string]any{"holder": "lab-server", "id": "b1", "state": "ACTIVE", "prio": 0, "cores": 8, "mem_gb": 120}}}}
		case "capacity.read":
			return map[string]any{"ok": true, "queued": []any{}, "nodes": []any{map[string]any{
				"host": "node-a", "state": "UP", "free": map[string]any{"cores": 8},
				"running": map[string]any{"jobs": 0, "cores": 0}, "reserve_cores": 0, "budget_cores": 32,
				"booked_mem_gb": 120, "booked_mem_holder": "lab-server"}}}
		}
		return map[string]any{"ok": true}
	})
	for _, value := range []string{"0", "-1", "x", "1.5"} {
		if got := run([]string{"book", "node-a", "--hours", "1", "--mem-gb", value}); got != 1 {
			t.Fatalf("--mem-gb %s exit = %d, want 1", value, got)
		}
	}
	if len(sets) != 0 {
		t.Fatalf("a refused --mem-gb called node.book: %v", sets)
	}
	code, out, _ := captureLogCommand(t, "book", "node-a", "--hours", "1", "--mem-gb", "120")
	if code != 0 || len(sets) != 1 || sets[0]["mem_gb"] != float64(120) {
		t.Fatalf("--mem-gb 120: exit %d, sent %v", code, sets)
	}
	if !strings.Contains(out, "120 GiB of node-a's memory") {
		t.Fatalf("the set did not say its memory:\n%s", out)
	}
	if code, out, _ = captureLogCommand(t, "book", "list"); code != 0 || !strings.Contains(out, " cores=8 mem=120GB") {
		t.Fatalf("book list exit %d:\n%s", code, out)
	}
	if code, out, _ = captureLogCommand(t, "capacity"); code != 0 || !strings.Contains(out, "node-a booked mem=120GB holder=lab-server") {
		t.Fatalf("capacity exit %d:\n%s", code, out)
	}
}

// A whole-node booking names why: the flag rides node.book as whole; fabd judges it.
func TestBookWholeRidesNodeBook(t *testing.T) {
	var sets []map[string]any
	setupEnv(t, func(op string, fields map[string]any) map[string]any {
		if op == "node.book" {
			sets = append(sets, fields)
			return map[string]any{"ok": true, "until": 7300, "jobs": []any{}, "book": map[string]any{"holder": "h", "id": "b1",
				"state": "DRAINING", "prio": 0, "whole": fields["whole"]}}
		}
		return map[string]any{"ok": true}
	})
	if code, _, _ := captureLogCommand(t, "book", "node-a", "--hours", "1", "--whole", "quiet host A/B"); code != 0 || len(sets) != 1 || sets[0]["whole"] != "quiet host A/B" {
		t.Fatalf("--whole: exit %d, sent %v", code, sets)
	}
	if code, _, _ := captureLogCommand(t, "book", "node-a", "--hours", "1", "--cores", "12", "--purpose", "cards=b70-1 w33"); code != 0 || len(sets) != 2 || sets[1]["whole"] != nil {
		t.Fatalf("--cores: exit %d, sent %v", code, sets)
	}
}

func TestRunMaintRefusalExitsNonzeroAndHoldsNothing(t *testing.T) {
	s := setupEnv(t, func(string, map[string]any) map[string]any { return map[string]any{"ok": true} })
	for _, tc := range []struct {
		argv []string
		want int
		says string
	}{
		{[]string{"maint", "n", "0.5", "window"}, 2, "HOURS must be a positive integer"},
		{[]string{"maint", "n", "set", "0.5", "window"}, 2, "HOURS must be a positive integer"},
		{[]string{"maint", "n", "1.5"}, 2, "HOURS must be a positive integer"},
		{[]string{"maint", "n", "-1", "window"}, 2, "HOURS must be a positive integer"},
		{[]string{"maint", "n"}, 1, "usage: fab maint"},
		{[]string{"maint", "n", "set"}, 1, "usage: fab maint"},
		{[]string{"maint", "clear"}, 1, "usage: fab maint"},
		{[]string{"maint", "n", "clear", "extra"}, 1, "usage: fab maint"},
		{[]string{"maint", "n", "--hours", "1"}, 1, "unknown flag --hours"},
		{[]string{"maint", "n", "1", "book: mine"}, 1, "a booking's"},
		{[]string{"maint", "--if-reason-prefix", "p"}, 1, "requires a set or clear"},
		{[]string{"maint", "share", "n", "seat", "0.5"}, 1, "usage"},
	} {
		said, got := captureStderr(t, tc.argv)
		if got != tc.want || !strings.Contains(said, tc.says) {
			t.Fatalf("%v: exit %d, stderr %q; want exit %d naming %q", tc.argv, got, said, tc.want, tc.says)
		}
	}
	for _, one := range s.Seen() {
		if one.Op == "admin.node.hold" || one.Op == "node.maintenance" {
			t.Fatalf("a refused maint asked fabd to write: %+v", one)
		}
	}
}

// fabd's own refusal of a hold (a node it does not know) exits nonzero too, never the success line.
func TestRunMaintServerRefusalExitsNonzero(t *testing.T) {
	setupEnv(t, func(op string, _ map[string]any) map[string]any {
		return map[string]any{"ok": false, "error": "INVALID", "detail": "executor, node and hours"}
	})
	said, got := captureStderr(t, []string{"maint", "no-such-node", "1", "window"})
	if got != fabd.ExitRefused || !strings.Contains(said, "REFUSED") {
		t.Fatalf("exit %d, stderr %q; want %d and REFUSED", got, said, fabd.ExitRefused)
	}
}

func TestStageInputIsDeterministic(t *testing.T) {
	data := t.TempDir()
	if err := os.WriteFile(filepath.Join(data, "a.txt"), []byte("a"), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.Mkdir(filepath.Join(data, "sub"), 0o755); err != nil {
		t.Fatal(err)
	}
	_, one, err := stageInput(data, t.TempDir())
	if err != nil {
		t.Fatal(err)
	}
	_, two, err := stageInput(data, t.TempDir())
	if err != nil || one != two {
		t.Fatalf("digests %s %s, err %v", one, two, err)
	}
	if _, _, err := stageInput(filepath.Join(data, "none"), t.TempDir()); err == nil {
		t.Fatal("a missing path staged")
	}
	if err := os.Mkdir(filepath.Join(data, ".git"), 0o755); err != nil {
		t.Fatal(err)
	}
	if _, _, err := stageInput(data, t.TempDir()); err == nil {
		t.Fatal("a Git directory staged")
	}
}

func TestStageInputCarriesLinksInsideAndRefusesLinksOut(t *testing.T) {
	data := t.TempDir()
	for _, dir := range []string{"jdk/lib", "languages/js"} {
		if err := os.MkdirAll(filepath.Join(data, dir), 0o755); err != nil {
			t.Fatal(err)
		}
	}
	if err := os.WriteFile(filepath.Join(data, "jdk/lib/libjvm.so"), []byte("jvm"), 0o644); err != nil {
		t.Fatal(err)
	}
	for name, target := range map[string]string{"languages/js/lib": "../../jdk/lib", "LIBJVM": "languages/js/lib/libjvm.so"} {
		if err := os.Symlink(target, filepath.Join(data, name)); err != nil {
			t.Fatal(err)
		}
	}
	tarPath, _, err := stageInput(data, t.TempDir())
	if err != nil {
		t.Fatal(err)
	}
	stream, err := os.Open(tarPath)
	if err != nil {
		t.Fatal(err)
	}
	defer stream.Close()
	links := map[string]string{}
	reader := tar.NewReader(stream)
	for {
		header, err := reader.Next()
		if err == io.EOF {
			break
		} else if err != nil {
			t.Fatal(err)
		}
		if header.Typeflag == tar.TypeSymlink {
			links[header.Name] = header.Linkname
		}
	}
	if links["languages/js/lib"] != "../../jdk/lib" || links["LIBJVM"] != "languages/js/lib/libjvm.so" || len(links) != 2 {
		t.Fatalf("links carried: %v", links)
	}
	if err := os.MkdirAll(filepath.Join(data, "a/b"), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.Symlink("../..", filepath.Join(data, "a/b/up")); err != nil { // the root itself: inside
		t.Fatal(err)
	}
	if _, _, err := stageInput(data, t.TempDir()); err != nil {
		t.Fatalf("a link to the root itself refused: %v", err)
	}
	aside := t.TempDir()
	for i, bad := range [][2]string{{"abs", "/etc/passwd"}, {"up", "../x"}, {"z", "a/b/up/.."}} {
		if err := os.Symlink(bad[1], filepath.Join(data, bad[0])); err != nil {
			t.Fatal(err)
		}
		if _, _, err := stageInput(data, t.TempDir()); err == nil || !strings.Contains(err.Error(), bad[0]+" -> "+bad[1]) {
			t.Fatalf("%s -> %s: %v", bad[0], bad[1], err)
		}
		if err := os.Rename(filepath.Join(data, bad[0]), filepath.Join(aside, fmt.Sprint(i))); err != nil {
			t.Fatal(err)
		}
	}
}

func TestInputLinkRefusalMatchesTheKernelWalk(t *testing.T) {
	for _, c := range []struct {
		entries []inputEntry
		want    string
	}{
		{[]inputEntry{{"d", "dir", ""}, {"d/l", "link", "../d"}}, ""},
		{[]inputEntry{{"l1", "link", "l2"}, {"l2", "link", "l1"}}, "a loop"},
		{[]inputEntry{{"d", "link", "."}, {"d/f", "file", ""}}, "sits under d"},
		{[]inputEntry{{"d", "dir", ""}, {"d/", "link", "."}}, "comes twice"},
		{[]inputEntry{{"e", "link", ""}}, "not a relative link"},
	} {
		got := inputLinkRefusal(c.entries)
		if (c.want == "") != (got == "") || !strings.Contains(got, c.want) {
			t.Fatalf("%v: %q, want %q", c.entries, got, c.want)
		}
	}
}

// ------------------------------------------------------------- JS shortcuts

func makeJSRepo(t *testing.T) string {
	t.Helper()
	dir := makeGitRepo(t)
	pkg := `{"scripts": {"hello": "node hello.js", "test": "jest"}}` + "\n"
	if err := os.WriteFile(filepath.Join(dir, "package.json"), []byte(pkg), 0o600); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(dir, "package-lock.json"), []byte("{}\n"), 0o600); err != nil {
		t.Fatal(err)
	}
	return dir
}

func submitArgv(t *testing.T, s *fabdtest.Server) []any {
	t.Helper()
	for _, r := range s.Seen() {
		if r.Op == "job.submit" {
			argv, _ := r.Fields["argv"].([]any)
			if r.Fields["kind"] != "TEST" {
				t.Fatalf("kind = %v, want TEST", r.Fields["kind"])
			}
			return argv
		}
	}
	t.Fatal("no job.submit")
	return nil
}

func TestRunJSVerbsSubmitTheOldJob(t *testing.T) {
	repo := makeJSRepo(t)
	for _, tc := range []struct {
		argv []string
		want []string
	}{
		{[]string{"jest", "--repo", repo, "--quiet", "--key", "k1", "--", "--ci"}, []string{"sh", "-c", jsSteps, "fab-jest", "jest", "--ci"}},
		{[]string{"vitest", "--repo", repo, "--quiet", "--key", "k2"}, []string{"sh", "-c", jsSteps, "fab-vitest", "vitest"}},
		{[]string{"js", "--repo", repo, "--quiet", "--key", "k3", "hello", "--", "--x"}, []string{"sh", "-c", jsSteps, "fab-script", "script", "hello", "--x"}},
	} {
		c := &canned{t: t, jobID: "job_js", project: "proj_env"}
		s := setupEnv(t, c.handle)
		if code := run(tc.argv); code != 0 {
			t.Fatalf("%v exit = %d", tc.argv, code)
		}
		got := submitArgv(t, s)
		if len(got) != len(tc.want) {
			t.Fatalf("%v argv = %v, want %v", tc.argv, got, tc.want)
		}
		for i := range tc.want {
			if got[i] != tc.want[i] {
				t.Fatalf("%v argv[%d] = %v, want %v", tc.argv, i, got[i], tc.want[i])
			}
		}
	}
	// The runner lines are the old CLI's, word for word.
	for _, line := range []string{"exec npx --no-install jest --ci \"$@\"", "exec npx --no-install vitest run \"$@\"",
		"exec npm run \"$s\" -- \"$@\"", "exec pnpm run \"$s\" \"$@\""} {
		if !strings.Contains(jsSteps, line) {
			t.Fatalf("jsSteps lost the old runner line %q", line)
		}
	}
	// The spelling submits the identical job to the explicit `fab test` form.
	c := &canned{t: t, jobID: "job_js", project: "proj_env"}
	s := setupEnv(t, c.handle)
	if code := run([]string{"test", "--repo", repo, "--quiet", "--key", "k1", "--",
		"sh", "-c", jsSteps, "fab-jest", "jest", "--ci"}); code != 0 {
		t.Fatalf("explicit fab test exit = %d", code)
	}
	explicit := submitArgv(t, s)
	c2 := &canned{t: t, jobID: "job_js", project: "proj_env"}
	s2 := setupEnv(t, c2.handle)
	if code := run([]string{"jest", "--repo", repo, "--quiet", "--key", "k1", "--", "--ci"}); code != 0 {
		t.Fatalf("jest exit = %d", code)
	}
	spelled := submitArgv(t, s2)
	if len(explicit) != len(spelled) {
		t.Fatalf("explicit %v vs spelled %v", explicit, spelled)
	}
	for i := range explicit {
		if explicit[i] != spelled[i] {
			t.Fatalf("argv[%d]: explicit %v vs spelled %v", i, explicit[i], spelled[i])
		}
	}
}

func TestRunJSRefusals(t *testing.T) {
	plain := makeGitRepo(t) // no package.json
	c := &canned{t: t, jobID: "job_js", project: "proj_env"}
	setupEnv(t, c.handle)
	if code := run([]string{"jest", "--repo", plain, "--quiet"}); code != 1 {
		t.Fatalf("no package.json exit = %d, want 1", code)
	}
	repo := makeJSRepo(t)
	if code := run([]string{"js", "--repo", repo, "--quiet"}); code != 1 {
		t.Fatalf("js with no script exit = %d, want 1", code)
	}
	if code := run([]string{"js", "--repo", repo, "--quiet", "nope"}); code != 1 {
		t.Fatalf("js unknown script exit = %d, want 1", code)
	}
	if code := run([]string{"jest", "--help"}); code != 0 {
		t.Fatalf("jest --help exit = %d, want 0", code)
	}
}

func TestPublishArtifactsNeverReplacesOtherBytes(t *testing.T) {
	base := t.TempDir()
	tree := filepath.Join(base, "tree")
	if err := os.Mkdir(tree, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(tree, "f"), []byte("x"), 0o644); err != nil {
		t.Fatal(err)
	}
	final := filepath.Join(base, "final")
	if !publishArtifacts(tree, final) {
		t.Fatal("first publish refused")
	}
	again := filepath.Join(base, "again")
	if err := os.Mkdir(again, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(again, "f"), []byte("x"), 0o644); err != nil {
		t.Fatal(err)
	}
	if !publishArtifacts(again, final) {
		t.Fatal("the same delivery twice refused")
	}
	if err := os.WriteFile(filepath.Join(again, "f"), []byte("y"), 0o644); err != nil {
		t.Fatal(err)
	}
	if publishArtifacts(again, final) {
		t.Fatal("other bytes took the name")
	}
}

// The client names the job's own exit on that line, after the log and on a line of its own, and names none for a
// job without one.
func TestRunTestPrintsTheRunnersExitFooter(t *testing.T) {
	oldExit := regexp.MustCompile(`(?m)^fab: exit=(-?\d+)\s+LOG: `)
	oldJob := regexp.MustCompile(`(?m)^fab: exit=-?\d+\s+LOG: ([A-Za-z0-9][A-Za-z0-9._-]*:\S+)\s+id=([A-Za-z0-9][A-Za-z0-9._-]*)\s*$`)
	for _, tc := range []struct {
		name, state, log string
		exit             any
		want             string
	}{
		{"red", "FAILED", "GATE-END-UTC 2026-11-07T19:42:45Z OVERALL=1\n", 1, "1"},
		{"green", "SUCCEEDED", "GATE-END-UTC 2026-11-07T19:01:33Z OVERALL=0\n", 0, "0"},
		{"no newline", "FAILED", "OVERALL=1", 1, "1"},
		{"no exit", "FAILED", "lost\n", nil, ""},
	} {
		t.Run(tc.name, func(t *testing.T) {
			repo := makeGitRepo(t)
			c := &canned{t: t, jobID: "job_14259b6cc8ec4b128614d09e", project: "proj_env"}
			setupEnv(t, func(op string, fields map[string]any) map[string]any {
				switch op {
				case "job.wait":
					return map[string]any{"ok": true, "job": fabdtest.Job(tc.state, map[string]any{
						"job_id": fields["job"], "node": "node-b", "exit_code": tc.exit})}
				case "job.log":
					return map[string]any{"ok": true, "next": len(tc.log), "eof": true,
						"text": base64.StdEncoding.EncodeToString([]byte(tc.log))}
				}
				return c.handle(op, fields)
			})
			code, out, said := captureLogCommand(t, "test", "--repo", repo, "--", "true")
			if !strings.Contains(said, "fab job log job_14259b6cc8ec4b128614d09e --offset 0 --follow") {
				t.Fatalf("a followed job does not name the command that streams its log: %q", said)
			}
			if !strings.HasPrefix(out, tc.log) {
				t.Fatalf("the log is not first on stdout: %q", out)
			}
			got := oldExit.FindAllStringSubmatch(out, -1)
			if tc.want == "" {
				if len(got) != 0 || code != 1 {
					t.Fatalf("a job with no exit named one: code=%d out=%q", code, out)
				}
				return
			}
			if len(got) != 1 || got[0][1] != tc.want || fmt.Sprint(code) != tc.want {
				t.Fatalf("old reader got %v (client exit %d), want %s: %q", got, code, tc.want, out)
			}
			job := oldJob.FindStringSubmatch(out)
			if job == nil || job[2] != "job_14259b6cc8ec4b128614d09e" || job[1] != "node-b:fabd/job_14259b6cc8ec4b128614d09e" {
				t.Fatalf("old job_of read %v: %q", job, out)
			}
		})
	}
}

func TestRunTestSpeaksTheRunnersLinesUnderTheHop(t *testing.T) {
	banner := regexp.MustCompile(`(?m)^fab: id=([A-Za-z0-9][A-Za-z0-9._-]{0,191})  LOG: fab job log ([^ ]+)  \(it runs on ([A-Za-z0-9][A-Za-z0-9._-]{0,191});`)
	nodeOf := regexp.MustCompile(`\bLOG: ([A-Za-z0-9][A-Za-z0-9._-]*):fabd/`)
	grant := regexp.MustCompile(`node admission acquired \(priority=\S+ policy=\S+ slots=\S+ cores=(\d+)`)
	oldExit := regexp.MustCompile(`(?m)^fab: exit=(-?\d+)\s+LOG: `)
	oldJob := regexp.MustCompile(`(?m)^fab: exit=-?\d+\s+LOG: ([A-Za-z0-9][A-Za-z0-9._-]*:\S+)\s+id=([A-Za-z0-9][A-Za-z0-9._-]*)\s*$`)
	const id = "job_14259b6cc8ec4b128614d09e"
	for _, tc := range []struct {
		name, last string
		exit       any
		want       int
	}{
		{"red", "FAILED", 1, 1},
		{"green", "SUCCEEDED", 0, 0},
		{"lost", "UNKNOWN", nil, 90},
	} {
		t.Run(tc.name, func(t *testing.T) {
			t.Setenv(fabd.DialectEnv, "runner")
			t.Setenv(fabd.UnknownExitEnv, "90")
			repo := makeGitRepo(t)
			head, _ := exec.Command("git", "-C", repo, "rev-parse", "HEAD").Output()
			c := &canned{t: t, jobID: id, project: "proj_env"}
			waits := 0
			setupEnv(t, func(op string, fields map[string]any) map[string]any {
				switch op {
				case "job.wait":
					waits++
					state, extra := "RUNNING", map[string]any{"job_id": fields["job"], "node": "node-b", "grant": 3, "revision": waits,
						"terminal": false, "exit_code": nil}
					if waits == 1 {
						state = "DISPATCHED"
					} else if waits > 2 {
						state, extra["exit_code"], extra["terminal"] = tc.last, tc.exit, tc.last != "UNKNOWN"
					}
					return map[string]any{"ok": true, "job": fabdtest.Job(state, extra)}
				case "job.log":
					return map[string]any{"ok": true, "next": 4, "eof": true, "text": base64.StdEncoding.EncodeToString([]byte("log\n"))}
				}
				return c.handle(op, fields)
			})
			code, out, _ := captureLogCommand(t, "test", "--repo", repo, "--quiet", "--", "true")
			if code != tc.want {
				t.Fatalf("exit %d, want %d: %q", code, tc.want, out)
			}
			b := banner.FindAllStringSubmatch(out, -1)
			if len(b) != 1 || b[0][1] != id || b[0][2] != id || b[0][3] != "node-b" {
				t.Fatalf("banner %v: %q", b, out)
			}
			if !strings.Contains(out, "\nfab-run: "+id+" sha="+strings.TrimSpace(string(head))+"\n") {
				t.Fatalf("no fab-run sha line for the head: %q", out)
			}
			if n := nodeOf.FindAllStringSubmatch(out, -1); len(n) == 0 || n[len(n)-1][1] != "node-b" {
				t.Fatalf("node_of read %v: %q", n, out)
			}
			if g := grant.FindAllStringSubmatch(out, -1); len(g) != 1 || g[0][1] != "3" {
				t.Fatalf("grant read %v: %q", g, out)
			}
			got := oldExit.FindAllStringSubmatch(out, -1)
			if len(got) != 1 || got[0][1] != fmt.Sprint(tc.want) {
				t.Fatalf("old exit read %v, want %d: %q", got, tc.want, out)
			}
			if job := oldJob.FindStringSubmatch(out); job == nil || job[2] != id {
				t.Fatalf("old job_of read %v: %q", job, out)
			}
		})
	}
}

// Outside the hop the client prints none of the runner's lines, and its own UNKNOWN exit is 94.
func TestRunTestSaysNoRunnerLinesOutsideTheHop(t *testing.T) {
	repo := makeGitRepo(t)
	c := &canned{t: t, jobID: "job_14259b6cc8ec4b128614d09e", project: "proj_env"}
	setupEnv(t, func(op string, fields map[string]any) map[string]any {
		if op == "job.wait" {
			return map[string]any{"ok": true, "job": fabdtest.Job("UNKNOWN", map[string]any{"job_id": fields["job"], "node": "node-b",
				"terminal": false, "exit_code": nil})}
		}
		return c.handle(op, fields)
	})
	code, out, _ := captureLogCommand(t, "test", "--repo", repo, "--quiet", "--", "true")
	if code != 94 || strings.Contains(out, "fab: id=") || strings.Contains(out, "fab: exit=") || strings.Contains(out, "admission") {
		t.Fatalf("code=%d out=%q", code, out)
	}
}

// `fab status --job` under the hop reads as the old keeper (landfast fab_job_status) and autoland (audit_follow) read it.
func TestStatusJobRowUnderTheHop(t *testing.T) {
	row := regexp.MustCompile(`^([A-Z][A-Z0-9-]*)\s+priority=\S+\s+(\S+)\s+\(pgid \d+\)\s+—\s+(.*)$`)
	const id = "job_14259b6cc8ec4b128614d09e"
	for state, want := range map[string]string{"RUNNING": "RUNNING", "ACCEPTED": "QUEUED-SLOT", "DISPATCHED": "QUEUED-SLOT",
		"UNKNOWN": "UNKNOWN", "CANCELLED": "CANCELLED"} {
		t.Run(state, func(t *testing.T) {
			t.Setenv(fabd.DialectEnv, "runner")
			c := &canned{t: t, jobID: id, project: "proj_env"}
			setupEnv(t, func(op string, fields map[string]any) map[string]any {
				if op == "status.read" {
					return map[string]any{"ok": true, "job": fabdtest.Job(state, map[string]any{"job_id": id, "reason": "r", "exit_code": nil})}
				}
				return c.handle(op, fields)
			})
			code, out, errout := captureLogCommand(t, "status", "--job", id, "node-b")
			m := row.FindStringSubmatch(strings.TrimSpace(out))
			reason := "r"
			if state == "ACCEPTED" {
				reason += "; queued age unknown; next attempt unknown; placement ETA unknown"
			}
			if code != 0 || errout != "" || m == nil || m[1] != want || m[2] != id || m[3] != reason {
				t.Fatalf("code=%d out=%q err=%q", code, out, errout)
			}
			if want == "RUNNING" && !strings.HasPrefix(out, "RUNNING ") || strings.HasPrefix(want, "QUEUED-") && !strings.HasPrefix(out, want+" ") {
				t.Fatalf("autoland reads the row's first word: %q", out)
			}
		})
	}
}

// A node's measured speed (fabd executors.measured_speeds) prints beside its declared one; a node with none prints no line.
func TestCapacityPrintsMeasuredSpeed(t *testing.T) {
	setupEnv(t, func(op string, fields map[string]any) map[string]any {
		if op == "capacity.read" {
			return map[string]any{"ok": true, "queued": []any{}, "nodes": []any{
				map[string]any{"host": "node-a", "state": "UP", "free": map[string]any{"cores": 8},
					"running": map[string]any{"jobs": 0, "cores": 0}, "reserve_cores": 0, "budget_cores": 34,
					"measured_speed": map[string]any{"declared": 0.35, "speed": 0.1109, "factor": 0.3169, "comparisons": 3,
						"weight": 1.5}},
				map[string]any{"host": "node-b", "state": "UP", "free": map[string]any{"cores": 8},
					"running": map[string]any{"jobs": 0, "cores": 0}, "reserve_cores": 0, "budget_cores": 44,
					"measured_speed": nil}}}
		}
		return map[string]any{"ok": true}
	})
	code, out, _ := captureLogCommand(t, "capacity")
	if code != 0 || !strings.Contains(out, "node-a speed declared=0.35 measured=0.1109 (factor 0.3169 over 3 comparisons, weight 1.5)") {
		t.Fatalf("capacity exit %d:\n%s", code, out)
	}
	if strings.Contains(out, "node-b speed") {
		t.Fatalf("a node with no measured speed printed one:\n%s", out)
	}
}
func TestFlagFirstCommandIsRefusedBeforeAJob(t *testing.T) {
	repo := makeGitRepo(t)
	c := &canned{t: t, jobID: "job_flag_first", project: "proj_env"}
	s := setupEnv(t, func(op string, fields map[string]any) map[string]any {
		return c.handle(op, fields)
	})
	// The line a seat typed by mistake: the first word after -- is a flag.
	args := append([]string{"test", "--repo", repo, "--quiet", "--detach"}, "--", "--test", "suite", "--", "a_row")
	if code := run(args); code == 0 {
		t.Fatal("exit = 0, want a refusal")
	}
	for _, r := range s.Seen() {
		if r.Op == "job.submit" {
			t.Fatalf("a job was sent for a command that cannot run: %v", r.Fields["argv"])
		}
	}
}


func TestJobArtifactsHelpNamesHowFilesComeBack(t *testing.T) {
	text, code := captureStdout(t, []string{"job", "artifacts", "--help"})
	if code != 0 {
		t.Fatalf("fab job artifacts --help exit %d: %q", code, text)
	}
	for _, want := range []string{".fab-artifacts/JOB", "--artifact PATH", "when the job started", "one --artifact per file or folder"} {
		if !strings.Contains(text, want) {
			t.Errorf("fab job artifacts --help leaves out %q:\n%s", want, text)
		}
	}
}
