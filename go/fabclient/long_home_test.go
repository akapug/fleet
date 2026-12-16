package fabclient

import (
	"fmt"
	"net"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"
)

// A home with a long path puts fabd's socket past the 107 bytes a Unix socket address holds (task/13918).
func TestLongHomeSocketIsDialed(t *testing.T) {
	dir := filepath.Join(t.TempDir(), strings.Repeat("long-home-", 14))
	if err := os.Mkdir(dir, 0o700); err != nil {
		t.Fatal(err)
	}
	held, err := os.Open(dir)
	if err != nil {
		t.Fatal(err)
	}
	defer held.Close()
	ln, err := net.Listen("unix", fmt.Sprintf("/proc/self/fd/%d/fabd.sock", held.Fd()))
	if err != nil {
		t.Fatal(err)
	}
	defer ln.Close()
	go func() {
		c, err := ln.Accept()
		if err != nil {
			return
		}
		defer c.Close()
		for range 2 { // the hello, then the one call
			doc, err := readDoc(c)
			if err != nil {
				return
			}
			_ = WriteFrame(c, map[string]any{"ok": true, "proto": 1, "server": "fabd", "echo": doc["op"]})
		}
	}()
	tok := "t"
	sock := filepath.Join(dir, "fabd.sock")
	if len(sock) <= 107 {
		t.Fatalf("%q fits a socket address", sock)
	}
	got, err := Call(&Binding{Socket: sock, Token: &tok, Project: "p", Repo: "r"}, Request{Op: "project.list"}, "", 5*time.Second)
	if err != nil || got["echo"] != "project.list" {
		t.Fatalf("Call over a %d-byte socket path: %v, %v", len(sock), got, err)
	}
}
