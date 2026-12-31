package main

import (
	"fmt"
	"net/http"
	"net/http/httptest"
	"net/url"
	"os"
	"path/filepath"
	"strings"
	"sync/atomic"
	"testing"
)

func TestOwnerSeatHandoffThroughReleaseFront(t *testing.T) {
	client := buildClient(t)
	var requests atomic.Int32
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		requests.Add(1)
		http.Error(w, "the terminal must not call this page", http.StatusForbidden)
	}))
	defer server.Close()
	address, _ := url.Parse(server.URL)
	table := testTable("new")
	table["routes"].(map[string]string)["fleet seat rest"] = "old"
	estate, entry := plantPair(t, client, table)
	home := t.TempDir()
	state := filepath.Join(home, "_global", "fleetd-front", "run", "ownerweb.json")
	if err := os.MkdirAll(filepath.Dir(state), 0o700); err != nil {
		t.Fatal(err)
	}
	before := []byte(fmt.Sprintf(`{"port":%s,"pid":123}`, address.Port()))
	if err := os.WriteFile(state, before, 0o600); err != nil {
		t.Fatal(err)
	}
	for _, test := range []struct {
		name   string
		args   []string
		env    []string
		action string
		why    string
		until  string
	}{
		{"rest", []string{"rest", "reader-a", "--because", "pause & check <notes> + café", "--until", "2h"}, nil,
			"rest", "pause & check <notes> + café", "2h"},
		{"no-expiry", []string{"rest", "reader-a", "--because=maintenance"}, nil, "rest", "maintenance", ""},
		{"end-rest", []string{"rest", "reader-a", "--end"}, nil, "end-rest", "", ""},
		{"keyed-explicit", []string{"rest", "reader-a", "--owner-page", "--because", "maintenance"},
			[]string{"FLEETD_KEY_FILE=" + filepath.Join(home, "no-such-key")}, "rest", "maintenance", ""},
		{"resume", []string{"resume", "reader-a", "--owner-page"}, nil, "resume", "", ""},
		{"relaunch", []string{"relaunch", "reader-a", "--owner-page"}, nil, "relaunch", "", ""},
	} {
		t.Run(test.name, func(t *testing.T) {
			out, errout, code := runEntry(t, home, entry, test.env, append([]string{"seat"}, test.args...)...)
			if code != 0 || errout != "" || !strings.HasPrefix(out, "Nothing changed.") {
				t.Fatalf("code=%d stdout=%q stderr=%q", code, out, errout)
			}
			lines := strings.Split(strings.TrimSpace(out), "\n")
			link, err := url.Parse(lines[len(lines)-1])
			if err != nil || link.Scheme != "http" || link.Host != address.Host || link.Path != "/" {
				t.Fatalf("not the local owner page: %q (%v)", out, err)
			}
			query := link.Query()
			if query.Get("seat") != "reader-a" || query.Get("action") != test.action ||
				query.Get("because") != test.why || query.Get("until") != test.until {
				t.Fatalf("wrong prefill: %v", query)
			}
			for field := range query {
				if field != "seat" && field != "action" && field != "because" && field != "until" {
					t.Fatalf("unexpected URL field: %s", field)
				}
			}
		})
	}
	if requests.Load() != 0 {
		t.Fatalf("terminal made %d HTTP requests", requests.Load())
	}
	after, err := os.ReadFile(state)
	if err != nil || string(after) != string(before) {
		t.Fatalf("address file changed: %v", err)
	}
	// There is deliberately no roster or rest record in this synthetic estate.
	if _, err := os.Stat(filepath.Join(estate, "roster.json")); !os.IsNotExist(err) {
		t.Fatal("handoff unexpectedly made a roster")
	}
	for _, args := range [][]string{
		{"seat", "rest", "reader-a", "--because", "self rest"},
		{"seat", "rest", "reader-a", "--because", "--owner-page"},
		{"seat", "resume", "reader-a"},
		{"seat", "relaunch", "reader-a"},
	} {
		// No owner-page spelling: the keyed route answers (not yet, or no seat key), exit 2, and never the tripwire.
		out, errout, code := runEntry(t, home, entry, []string{"FLEETD_KEY_FILE=" + filepath.Join(home, "no-such-key")}, args...)
		if code != 2 || ranTripwire(out, code) || errout == "" {
			t.Fatalf("keyed route for %v: code=%d stdout=%q stderr=%q", args, code, out, errout)
		}
	}
	for _, args := range [][]string{
		{"seat", "rest", "reader-a"},
		{"seat", "rest", "reader-a", "--because", " "},
		{"seat", "rest", "reader-a", "--until"},
		{"seat", "rest", "reader-a", "--because", "maintenance", "--surprise"},
		{"seat", "rest", "reader-a", "second-seat", "--because", "maintenance"},
		{"seat", "rest", "reader-a", "--end", "--until", "2h"},
		{"seat", "resume", "reader-a", "--owner-page", "--apply"},
		{"seat", "relaunch", "--owner-page"},
	} {
		out, errout, code := runEntry(t, home, entry, nil, args...)
		if code != 2 || out != "" || !strings.Contains(errout, "nothing changed") {
			t.Fatalf("bad handoff fell back for %v: code=%d stdout=%q stderr=%q", args, code, out, errout)
		}
	}
	// An explicitly selected missing address never guesses the other estate's port.
	out, errout, code := runEntry(t, home, entry, []string{"FLEETD_SOCK=" + filepath.Join(t.TempDir(), "absent.sock")},
		"seat", "rest", "reader-a", "--because", "maintenance")
	if code != 2 || out != "" || !strings.Contains(errout, "address unavailable") {
		t.Fatalf("missing selected estate fell through: code=%d stdout=%q stderr=%q", code, out, errout)
	}
	// Local help must work without an owner page, a key or the tripwire.
	if err := os.RemoveAll(filepath.Join(estate, "releases", testOld)); err != nil {
		t.Fatal(err)
	}
	if err := os.Remove(state); err != nil {
		t.Fatal(err)
	}
	for _, args := range [][]string{
		{"seat", "rest", "--help"},
		{"seat", "resume", "--owner-page", "--help"},
		{"seat", "relaunch", "--owner-page", "--help"},
	} {
		out, errout, code := runEntry(t, home, entry, nil, args...)
		if code != 0 || errout != "" || !strings.Contains(out, "--owner-page") {
			t.Fatalf("offline help failed: code=%d stdout=%q stderr=%q", code, out, errout)
		}
	}
}

func TestOwnerSeatRestUsageNamesWall(t *testing.T) {
	page := ownerSeatUsage("rest")
	for _, want := range []string{"[--until T [--wall]]", "--wall: the seat walled", "seats.wall_rest_resume"} {
		if !strings.Contains(page, want) {
			t.Fatalf("rest usage lacks %q:\n%s", want, page)
		}
	}
}

func TestOwnerSeatURLUsesOnlySelectedAddress(t *testing.T) {
	home := t.TempDir()
	t.Setenv("FLEET_HOME", home)
	t.Setenv("FLEETD_SOCK", filepath.Join(home, "selected", "run", "fleetd.sock"))
	state := filepath.Join(home, "selected", "run", "ownerweb.json")
	if err := os.MkdirAll(filepath.Dir(state), 0o700); err != nil {
		t.Fatal(err)
	}
	for _, raw := range []string{`{`, `null`, `{}`, `{"port":true}`, `{"port":"7435"}`, `{"port":0}`, `{"port":65536}`} {
		if err := os.WriteFile(state, []byte(raw), 0o600); err != nil {
			t.Fatal(err)
		}
		if _, err := ownerSeatURL(&routeTable{}, url.Values{"seat": {"reader-a"}}); err == nil {
			t.Fatalf("accepted malformed address %s", raw)
		}
	}
	if err := os.WriteFile(state, []byte(`{"port":7435,"pid":123,"host":"elsewhere.invalid"}`), 0o600); err != nil {
		t.Fatal(err)
	}
	link, err := ownerSeatURL(&routeTable{}, url.Values{"seat": {"reader-a"}})
	if err != nil || link != "http://127.0.0.1:7435/?seat=reader-a" {
		t.Fatalf("wrong selected address %q (%v)", link, err)
	}
}

func TestOwnerDoorSignInThroughReleaseFront(t *testing.T) {
	client := buildClient(t)
	_, entry := plantPair(t, client, testTable("new"))
	home := t.TempDir()
	state := filepath.Join(home, "_global", "fleetd-front", "run", "ownerweb.json")
	if err := os.MkdirAll(filepath.Dir(state), 0o700); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(state, []byte(`{"port":7435,"bootstrap_token":"private + token&"}`), 0o600); err != nil {
		t.Fatal(err)
	}
	out, errout, code := runEntry(t, home, entry, nil, "door")
	if code != 0 || errout != "" {
		t.Fatalf("code=%d stdout=%q stderr=%q", code, out, errout)
	}
	lines := strings.Split(strings.TrimSpace(out), "\n")
	link, err := url.Parse(lines[len(lines)-1])
	if err != nil || link.Host != "127.0.0.1:7435" || link.Path != "/auth" || link.Query().Get("token") != "private + token&" {
		t.Fatalf("invalid sign-in URL %q (%v)", out, err)
	}
}

func TestOwnerDoorRequiresPrivateValidState(t *testing.T) {
	dir := t.TempDir()
	t.Setenv("FLEETD_SOCK", filepath.Join(dir, "fleetd.sock"))
	state := filepath.Join(dir, "ownerweb.json")
	for _, raw := range []string{`{`, `null`, `{}`, `{"port":7435}`, `{"port":0,"bootstrap_token":"secret"}`} {
		if err := os.WriteFile(state, []byte(raw), 0o600); err != nil {
			t.Fatal(err)
		}
		if _, err := ownerDoorURL(&routeTable{}); err == nil {
			t.Fatalf("accepted incomplete state %s", raw)
		}
	}
	if err := os.Chmod(state, 0o644); err != nil {
		t.Fatal(err)
	}
	if _, err := ownerDoorURL(&routeTable{}); err == nil {
		t.Fatal("accepted a public token file")
	}
}

func TestOwnerDoorIPv6LoopbackURL(t *testing.T) {
	dir := t.TempDir()
	t.Setenv("FLEETD_SOCK", filepath.Join(dir, "fleetd.sock"))
	if err := os.WriteFile(filepath.Join(dir, "ownerweb.json"), []byte(`{"host":"::1","port":7435,"bootstrap_token":"secret"}`), 0o600); err != nil {
		t.Fatal(err)
	}
	link, err := ownerDoorURL(&routeTable{})
	if err != nil || link != "http://[::1]:7435/auth?token=secret" {
		t.Fatalf("link=%q err=%v", link, err)
	}
	seat, err := ownerSeatURL(&routeTable{}, nil)
	if err != nil || seat != "http://[::1]:7435/" {
		t.Fatalf("seat=%q err=%v", seat, err)
	}
}

func TestOwnerDoorBusyPortSaysWhyNotLink(t *testing.T) {
	dir := t.TempDir()
	t.Setenv("FLEETD_SOCK", filepath.Join(dir, "fleetd.sock"))
	state := filepath.Join(dir, "ownerweb.json")
	if err := os.WriteFile(state, []byte(`{"host":"127.0.0.1","port":42111,"bootstrap_token":"secret","console_bind_error":"port 7433 is taken"}`), 0o600); err != nil {
		t.Fatal(err)
	}
	link, err := ownerDoorURL(&routeTable{})
	if err == nil {
		t.Fatalf("printed a link for a console that is not served: %q", link)
	}
	said := err.Error()
	if !strings.Contains(said, "port 7433 is taken") {
		t.Errorf("the why is not named: %q", said)
	}
	if !strings.Contains(said, "fleet settings set console.port") || !strings.Contains(said, "--because") {
		t.Errorf("the changing line is missing: %q", said)
	}
	if !strings.Contains(said, "start fleetd again") {
		t.Errorf("the restart word is missing: %q", said)
	}
	if strings.Contains(said, "http://") {
		t.Errorf("a dead link was printed: %q", said)
	}
	// The seat handoff opens the same console, so it says the same and prints no link.
	if link, err := ownerSeatURL(&routeTable{}, url.Values{"seat": {"alice"}}); err == nil || !strings.Contains(err.Error(), "port 7433 is taken") {
		t.Errorf("seat handoff to a console that is not served: link=%q err=%v", link, err)
	}
	// A bind that failed for another reason than a taken port is not cured by another port.
	if err := os.WriteFile(state, []byte(`{"host":"127.0.0.1","port":42111,"bootstrap_token":"secret","console_bind_error":"Cannot assign requested address (os error 99)"}`), 0o600); err != nil {
		t.Fatal(err)
	}
	if _, err := ownerDoorURL(&routeTable{}); err == nil || strings.Contains(err.Error(), "set console.port") || !strings.Contains(err.Error(), "web.bind") {
		t.Errorf("an unbindable address must name web.bind, not another port: %v", err)
	}
	// A served console keeps its link and its file untouched.
	if err := os.WriteFile(state, []byte(`{"host":"127.0.0.1","port":42111,"bootstrap_token":"secret"}`), 0o600); err != nil {
		t.Fatal(err)
	}
	if link, err := ownerDoorURL(&routeTable{}); err != nil || link != "http://127.0.0.1:42111/auth?token=secret" {
		t.Fatalf("served console link changed: %q (%v)", link, err)
	}
}
