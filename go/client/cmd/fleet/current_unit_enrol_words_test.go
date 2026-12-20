package main


import (
	"net"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/akapug/fleet/client/internal/proto"
)

// unitFront answers settings.get (units.grants), the one call a dry `fleet unit enrol` makes.
func unitFront(t *testing.T) string {
	t.Helper()
	dir, err := os.MkdirTemp("/tmp", "enrolwords")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { os.RemoveAll(dir) })
	path := filepath.Join(dir, "front.sock")
	listener, err := net.Listen("unix", path)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { listener.Close() })
	go func() {
		for {
			conn, err := listener.Accept()
			if err != nil {
				return
			}
			go func(c net.Conn) {
				defer c.Close()
				c.SetDeadline(time.Now().Add(5 * time.Second))
				var hello, req map[string]any
				if proto.ReadFrame(c, &hello) != nil ||
					proto.WriteFrame(c, map[string]any{"ok": true, "proto": proto.Version, "min_proto": proto.Version,
						"max_proto": proto.Version, "domain_id": "synthetic", "challenge": "synthetic"}) != nil ||
					proto.ReadFrame(c, &req) != nil {
					return
				}
				answer := map[string]any{"ok": false, "error": "op_not_served"}
				if req["op"] == "settings.get" {
					answer = map[string]any{"ok": true, "data": map[string]any{"value": []any{"events.append"}}}
				}
				proto.WriteFrame(c, answer)
			}(conn)
		}
	}()
	return path
}

// enrolDryRun runs the `fleet unit enrol` command a refusal names, without --apply, and fails unless it dry-runs an
// enrolment and writes nothing.
func enrolDryRun(t *testing.T, words string) {
	t.Helper()
	at := strings.Index(words, "fleet unit enrol")
	if at < 0 {
		t.Fatalf("the refusal names no fleet unit enrol command: %q", words)
	}
	line := words[at:]
	if end := strings.IndexAny(line, ")"); end >= 0 {
		line = line[:end]
	}
	// The refusal names the real command, --apply and all; the test runs it AS a dry run, which is the same
	// command without --apply ("without it, says what it would do").
	argv := strings.Fields(line)
	if !strings.Contains(line, "--apply") {
		t.Fatalf("the refusal does not name the real command (unit enrol takes --apply to write): %q", line)
	}
	var dry []string
	for _, word := range argv {
		if word != "--apply" {
			dry = append(dry, word)
		}
	}
	argv = dry
	home := t.TempDir()
	if err := os.MkdirAll(filepath.Join(home, "_global"), 0o700); err != nil {
		t.Fatal(err)
	}
	t.Setenv("FLEET_HOME", home)
	t.Setenv("HOME", home)
	t.Setenv("FLEETD_KEY_FILE", writeSeatKey(t))
	t.Setenv("FLEET_CHAT_NAME", "")
	args := append(append(argv[2:], "--sock", unitFront(t)), "--timeout", "5000")
	// The route's spelling, as a release entry point runs it: isDomainVerb takes `unit` for fleetc too.
	out, errOut, code := runCLI(t, "", append([]string{"unit"}, args...)...)
	if code != 0 {
		t.Fatalf("the command the refusal names did not run: %q exited %d: %s%s", strings.Join(argv, " "), code, out, errOut)
	}
	if !strings.Contains(out, "WOULD MINT") || !strings.Contains(out, "writes nothing") {
		t.Fatalf("the command the refusal names did not dry-run an enrolment: %q", out)
	}
	for _, stray := range []string{"unit-keys", unitIdentities} {
		if _, err := os.Stat(filepath.Join(home, "_global", stray)); !os.IsNotExist(err) {
			t.Fatalf("the dry run wrote %s (%v)", stray, err)
		}
	}
}

// A unit that declares a seat's name and proves no unit key is refused with the enrol verb, and the verb runs.
func TestAUnitsSeatNameRefusalNamesACommandThatRuns(t *testing.T) {
	_, _, why := placeKey(unitCgroup, t.TempDir(), envOf(map[string]string{"FLEET_CHAT_NAME": "box-booking"}))
	if why == "" || strings.Contains(why, "unit_identity.py") {
		t.Fatalf("the refusal is %q, want one naming fleet unit enrol and no prior script", why)
	}
	enrolDryRun(t, why)
}

// A unit enrolled under one name that declares another is refused with the enrol verb, and the verb runs.
func TestAnEnrolledUnitsOtherNameRefusalNamesACommandThatRuns(t *testing.T) {
	record, _ := unitRig(t)
	_, _, why := unitKey(gcCgroup, record, envOf(map[string]string{"FLEET_CHAT_NAME": "box-booking"}))
	if why == "" || strings.Contains(why, "unit_identity.py") {
		t.Fatalf("the refusal is %q, want one naming fleet unit enrol and no prior script", why)
	}
	enrolDryRun(t, why)
}
