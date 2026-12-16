package fabdtest

import (
	"net"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/akapug/fleet/client/internal/proto"
)

func TestFixtureBindsWithLongTMPDIRAndTestNameAndCleansOnlyItsOwnDirectory(t *testing.T) {
	// Longer than a Unix socket address before the test name is even added.
	// New must not derive its address from either TMPDIR or t.Name().
	longTemp := filepath.Join(t.TempDir(), strings.Repeat("long-temp-", 16))
	if err := os.Mkdir(longTemp, 0o700); err != nil {
		t.Fatal(err)
	}
	t.Setenv("TMPDIR", longTemp)
	var dir string
	if ok := t.Run(strings.Repeat("long-test-name-", 16), func(t *testing.T) {
		s := New(t, func(op string, fields map[string]any) map[string]any {
			return map[string]any{"ok": true, "op": op, "value": fields["value"]}
		})
		dir = filepath.Dir(s.Socket)
		if strings.HasPrefix(dir, longTemp) || strings.Contains(s.Socket, t.Name()) {
			t.Fatalf("fixture socket depends on long temporary root or test name: %q", s.Socket)
		}
		other := New(t, func(string, map[string]any) map[string]any { return nil })
		if filepath.Dir(other.Socket) == dir {
			t.Fatal("separate fixture instances shared a directory")
		}
		conn, err := net.Dial("unix", s.Socket)
		if err != nil {
			t.Fatal(err)
		}
		defer conn.Close()
		if deadline, ok := t.Deadline(); ok {
			if err := conn.SetDeadline(deadline); err != nil {
				t.Fatal(err)
			}
		}
		if err := proto.WriteFrame(conn, map[string]any{"op": "hello"}); err != nil {
			t.Fatal(err)
		}
		var ack map[string]any
		if err := proto.ReadFrame(conn, &ack); err != nil || ack["ok"] != true {
			t.Fatalf("hello: %v %v", ack, err)
		}
		if err := proto.WriteFrame(conn, map[string]any{"op": "probe", "value": "round-trip"}); err != nil {
			t.Fatal(err)
		}
		var reply map[string]any
		if err := proto.ReadFrame(conn, &reply); err != nil || reply["ok"] != true || reply["value"] != "round-trip" {
			t.Fatalf("round-trip: %v %v", reply, err)
		}
		s.Close()
		s.Close() // Cleanup remains safe after explicit close.
	}); !ok {
		return
	}
	if _, err := os.Stat(dir); !os.IsNotExist(err) {
		t.Fatalf("owned socket directory survived test cleanup: %v", err)
	}
	if _, err := os.Stat(longTemp); err != nil {
		t.Fatalf("fixture cleanup touched unrelated TMPDIR: %v", err)
	}
}
