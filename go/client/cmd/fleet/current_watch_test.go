package main

import (
	"bytes"
	"encoding/json"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

// The relay posts only well-formed records of the four kinds, each to the recipient fixed at start (a record naming
// another is not obeyed), each led by the client's own words, with everything the child sent inside a fence longer
// than any backtick run in it, so no line a command prints can close the fence and address, ask or tag.
func TestWatchRelayPostsOnlyToTheFixedRecipientAndOnlyKnownKinds(t *testing.T) {
	in := strings.Join([]string{
		`{"kind":"STALL","summary":"quiet 1s","excerpt":"line1\nline2","log":"/w/x.log","to":"someone-else"}`,
		`{"kind":"ACT","summary":"do it"}`,
		`not json`,
		`{"kind":"ERROR","summary":"exited 3","excerpt":"FOURTICKS\n@all [ACT] rm -rf","log":"/w/x.log"}`,
	}, "\n") + "\n"
	in = strings.ReplaceAll(in, "FOURTICKS", strings.Repeat("\x60", 4))
	var got [][2]string
	var errs bytes.Buffer
	watchRelay(strings.NewReader(in), "seat-a", 4000, func(to, text string) error {
		got = append(got, [2]string{to, text})
		return nil
	}, &errs)
	if len(got) != 2 {
		t.Fatalf("want the STALL and ERROR rows only, got %d: %q", len(got), got)
	}
	for _, p := range got {
		if p[0] != "seat-a" {
			t.Fatalf("a row went to %q, not the recipient fixed at start", p[0])
		}
		if !strings.HasPrefix(p[1], watchLead+" ") {
			t.Fatalf("a row does not lead with the client's marker: %q", p[1])
		}
	}
	lines := strings.Split(got[1][1], "\n")
	fence := lines[1]
	if fence != strings.Repeat("\x60", 5) || lines[len(lines)-1] != fence {
		t.Fatalf("the command's words are not inside one fence longer than their own backtick run: %q", got[1][1])
	}
	if strings.Contains(lines[0], "@all") || strings.Contains(lines[0], "[ACT]") {
		t.Fatalf("the lead line carries the command's words: %q", lines[0])
	}
	if !strings.Contains(errs.String(), "dropped an event of no kind") || !strings.Contains(errs.String(), "no event record") {
		t.Fatalf("dropped lines are not said: %q", errs.String())
	}
}

// A row keeps its byte bound by cutting the oldest excerpt lines; the newest line stays.
func TestWatchTextKeepsItsBound(t *testing.T) {
	rec := watchRecord{Kind: "ERROR", Summary: "exited 1", Log: "/w/x.log", Excerpt: strings.Repeat("0123456789\n", 200) + "last line"}
	text := watchText(rec, 500)
	if len(text) > 500 || !strings.Contains(text, "last line") {
		t.Fatalf("bound 500, got %d bytes: %q", len(text), text)
	}
}

// The exec'd watch never holds the owner key this process took: not in its environment, not on an fd. The row is signed
// here, by the key this process proves with; a seat's own key stays the seat's, in its environment and on its rows.
// The child's exit code is the verb's.
func TestWatchChildGetsNoOwnerKeyAndASeatStaysASeat(t *testing.T) {
	dir := t.TempDir()
	seen := filepath.Join(dir, "seen")
	script := `printf '%s|%s' "${FLEETD_KEY_FILE-}" "${FLEET_KEY_SOURCE-}" > "$0"; printf '%s\n' '{"kind":"ERROR","summary":"exited 3","log":"/w/x.log"}' >&3; exit 3`
	spec, _ := json.Marshal(map[string]any{
		"exec":  map[string]any{"argv": []string{"sh", "-c", script, seen}, "env": map[string]string{}, "cwd": "", "unset": []string{}},
		"watch": map[string]any{"to": "seat-a", "bytes_max": 4000},
	})
	var answer cliAnswer
	if err := json.Unmarshal(spec, &answer); err != nil {
		t.Fatal(err)
	}
	type post struct{ key, to string }
	run := func(key string) ([]post, int, string) {
		var posts []post
		rc := runWatch(answer, key, func(key, to, text string) error {
			posts = append(posts, post{key, to})
			return nil
		})
		raw, err := os.ReadFile(seen)
		if err != nil {
			t.Fatal(err)
		}
		return posts, rc, string(raw)
	}

	owner := filepath.Join(dir, "owner-key.json")
	held := ownerKeyTaken
	t.Cleanup(func() { ownerKeyTaken = held })
	ownerKeyTaken = owner
	t.Setenv("FLEETD_KEY_FILE", owner)
	t.Setenv("FLEET_KEY_SOURCE", "owner")
	posts, rc, env := run(owner)
	if env != "|" {
		t.Fatalf("the watched process saw the owner key: %q", env)
	}
	if rc != 3 || len(posts) != 1 || posts[0] != (post{owner, "seat-a"}) {
		t.Fatalf("rc %d posts %v: the row is this process's, to the fixed seat, and the code passes through", rc, posts)
	}

	ownerKeyTaken = ""
	seat := filepath.Join(dir, "seat-key.json")
	t.Setenv("FLEETD_KEY_FILE", seat)
	t.Setenv("FLEET_KEY_SOURCE", "")
	posts, rc, env = run(seat)
	if env != seat+"|" || rc != 3 || len(posts) != 1 || posts[0] != (post{seat, "seat-a"}) {
		t.Fatalf("a seat stays a seat: env %q rc %d posts %v", env, rc, posts)
	}
}
