package fabdtest

import (
	"net"
	"strings"
	"testing"
)

func TestFixtureSocketDoesNotIncludeLongTestName(t *testing.T) {
	t.Run(strings.Repeat("long-wire-scope-", 12), func(t *testing.T) {
		s := New(t, func(string, map[string]any) map[string]any { return nil })
		conn, err := net.Dial("unix", s.Socket)
		if err != nil {
			t.Fatal(err)
		}
		conn.Close()
	})
}
