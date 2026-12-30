package main


import (
	"encoding/json"
	"net"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/akapug/fleet/client/internal/proto"
)

func TestProgramStateWords(t *testing.T) {
	tru, fal := true, false
	for _, tc := range []struct {
		row  programRow
		want string
	}{
		{programRow{Off: true, Version: "9.9", Found: &tru}, "off"}, // off wins over everything, as on the page
		{programRow{Version: "1.2.3", Found: &tru}, "1.2.3"},        // a version read is the state
		{programRow{Found: &tru}, "found"},                          // found, no version read
		{programRow{Found: &fal}, "not here"},                       // looked, absent
		{programRow{}, "not known"},                                 // nobody could look (found: null)
		{programRow{Version: "", Found: nil}, "not known"},
	} {
		if got := programState(tc.row); got != tc.want {
			t.Errorf("programState(%+v) = %q, want %q", tc.row, got, tc.want)
		}
	}
}

func TestProgramsTextGroupsUnderTheirJob(t *testing.T) {
	tru, fal := true, false
	rows := []programRow{
		{Name: "Orca", Job: "Windows for agents", Found: &tru, Version: "1.2.3"},
		{Name: "herdr", Job: "Windows for agents"},
		{Name: "tmux", Job: "Windows for agents", Found: &fal},
		{Name: "Session search (cv)", Job: "Past work", Found: &tru},
		{Name: "age", Job: "Network and secrets", Off: true, Found: &tru, Version: "1.0"},
	}
	want := "Windows for agents\n" +
		"  Orca: 1.2.3\n" +
		"  herdr: not known\n" +
		"  tmux: not here\n" +
		"Past work\n" +
		"  Session search (cv): found\n" +
		"Network and secrets\n" +
		"  age: off\n"
	if got := programsText(rows); got != want {
		t.Errorf("programsText =\n%s\nwant\n%s", got, want)
	}
}

// programsRows is the op's answer as the front writes it: the same rows the Settings page draws, in job order.
var programsRows = []map[string]any{
	{"key": "orca", "job": "Windows for agents", "name": "Orca", "does": "windows", "found": true, "version": "1.2.3", "missing": "", "link": "", "off": false, "setting": "seats.pane_host"},
	{"key": "herdr", "job": "Windows for agents", "name": "herdr", "does": "windows", "found": nil, "version": "", "missing": "install herdr", "link": "", "off": false, "setting": "seats.pane_host"},
	{"key": "tmux", "job": "Windows for agents", "name": "tmux", "does": "windows", "found": false, "version": "", "missing": "install tmux", "link": "", "off": false, "setting": "seats.pane_host"},
	{"key": "cv", "job": "Past work", "name": "Session search (cv)", "does": "search", "found": true, "version": "", "missing": "", "link": "", "off": false, "setting": "sessions.cv_exe"},
	{"key": "age", "job": "Network and secrets", "name": "age", "does": "secrets", "found": true, "version": "1.0.0", "missing": "", "link": "", "off": true, "setting": ""},
}

// programsFront is a fleetd stand-in that answers optional_programs.list with programsRows and records each op it saw.
func programsFront(t *testing.T, sockPath string) (seen func() []string) {
	t.Helper()
	if err := os.MkdirAll(filepath.Dir(sockPath), 0o700); err != nil {
		t.Fatal(err)
	}
	ln, err := net.Listen("unix", sockPath)
	if err != nil {
		t.Fatal(err)
	}
	ops := make(chan string, 16)
	t.Cleanup(func() { ln.Close() })
	go func() {
		for {
			conn, err := ln.Accept()
			if err != nil {
				return
			}
			go func(c net.Conn) {
				defer c.Close()
				var hello, req map[string]any
				if proto.ReadFrame(c, &hello) != nil || proto.WriteFrame(c, map[string]any{"ok": true, "proto": proto.Version,
					"server": "fake/0.1", "min_proto": 1, "max_proto": 1, "domain_id": "fake-domain", "challenge": "fake-challenge"}) != nil ||
					proto.ReadFrame(c, &req) != nil {
					return
				}
				op, _ := req["op"].(string)
				ops <- op
				if op != programsOp {
					_ = proto.WriteFrame(c, map[string]any{"ok": false, "error": "unknown_op"})
					return
				}
				_ = proto.WriteFrame(c, map[string]any{"ok": true, "data": map[string]any{"programs": programsRows}})
			}(conn)
		}
	}()
	return func() []string {
		var out []string
		for {
			select {
			case op := <-ops:
				out = append(out, op)
			default:
				return out
			}
		}
	}
}

// programsEstate is a planted pair whose table routes `fleet programs` new over a programs domain, and a run of its
// fleet entry under home. The front listens at the socket the table names.
func programsEstate(t *testing.T) (home string, run func(env []string, args ...string) (string, string, int), seen func() []string) {
	t.Helper()
	table := testTable("new")
	table["routes"] = map[string]string{"fleet programs": "new"}
	table["domains"] = map[string]any{"programs": map[string]any{"prefix": "fleet programs", "writer": "new",
		"reads": []string{"fleet programs"}, "written_by": []string{}}}
	table["services"] = map[string]any{"fleetd": map[string]any{"product": "fleet",
		"socket": "fleetd-front/run/fleetd.sock", "timeout_ms": 2000}}
	_, entry := plantPair(t, buildClient(t), table)
	home, err := os.MkdirTemp("", "pg")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { os.RemoveAll(home) })
	seen = programsFront(t, filepath.Join(home, "_global", "fleetd-front", "run", "fleetd.sock"))
	run = func(env []string, args ...string) (string, string, int) {
		return runEntry(t, home, entry, env, args...)
	}
	return home, run, seen
}

// danger: refusal: a wrong call must not dial, and a missing seat key must refuse before the dial, as every
// authenticated read does.
func TestFleetProgramsListsJobsAndStates(t *testing.T) {
	_, run, seen := programsEstate(t)
	key := []string{"FLEETD_KEY_FILE=" + writeSeatKey(t)}

	out, stderr, code := run(key, "programs")
	want := "Windows for agents\n" +
		"  Orca: 1.2.3\n" +
		"  herdr: not known\n" +
		"  tmux: not here\n" +
		"Past work\n" +
		"  Session search (cv): found\n" +
		"Network and secrets\n" +
		"  age: off\n"
	if code != 0 || out != want || stderr != "" {
		t.Fatalf("fleet programs: code %d\nstdout %q\nstderr %q\nwant stdout %q", code, out, stderr, want)
	}
	if got := seen(); len(got) != 1 || got[0] != programsOp {
		t.Fatalf("the front saw ops %v, want exactly [%s]", got, programsOp)
	}

	// --json prints the op's answer as it is.
	out, stderr, code = run(key, "programs", "--json")
	if code != 0 || stderr != "" {
		t.Fatalf("fleet programs --json: code %d stderr %q", code, stderr)
	}
	var answer struct {
		Programs []map[string]any `json:"programs"`
	}
	if err := json.Unmarshal([]byte(out), &answer); err != nil || len(answer.Programs) != len(programsRows) {
		t.Fatalf("fleet programs --json out %q: %v", out, err)
	}
	for i, row := range answer.Programs {
		for k, v := range programsRows[i] {
			got, _ := json.Marshal(row[k])
			wantV, _ := json.Marshal(v)
			if string(got) != string(wantV) {
				t.Fatalf("row %d field %q: got %s want %s", i, k, got, wantV)
			}
		}
	}

	// Help answers locally: no dial, the usage on stdout.
	out, _, code = run(key, "programs", "--help")
	if code != 0 || !strings.Contains(out, "usage: fleet programs") || !strings.Contains(out, "fleet programs --json") {
		t.Fatalf("fleet programs --help: code %d out %q", code, out)
	}

	// A word the verb does not take is a wrong call: usage on stderr, exit 2, nothing dialled.
	out, stderr, code = run(key, "programs", "bogus")
	if code != 2 || out != "" || !strings.Contains(stderr, "usage: fleet programs") {
		t.Fatalf("fleet programs bogus: code %d out %q stderr %q", code, out, stderr)
	}

	// No seat key refuses before the dial, naming what it needs.
	out, stderr, code = run(nil, "programs")
	if code != 2 || out != "" || !strings.Contains(stderr, "no seat key") {
		t.Fatalf("fleet programs with no key: code %d out %q stderr %q", code, out, stderr)
	}
	// The channel was drained after the first call: one op more, the --json call's. Help, the bad word and the
	// keyless call dialled nothing.
	if got := seen(); len(got) != 1 || got[0] != programsOp {
		t.Fatalf("the front saw ops %v after the --json call, want [%s] only", got, programsOp)
	}
}
