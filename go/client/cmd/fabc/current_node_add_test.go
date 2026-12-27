package main

import (
	"os"
	"path/filepath"
	"strings"
	"testing"
)

// A join fabd refuses in the end (it cannot sign in there itself) must not leave fab's key line on a machine that is not
// ours: the client runs fabd's leave script over the same login and has fabd forget the key.
func TestNodeAddThatFailsLeavesNoKeyBehind(t *testing.T) {
	dir := t.TempDir()
	log := filepath.Join(dir, "log")
	fake := "#!/bin/sh\ncase \" $* \" in\n*' -G '*) printf 'user me\\nhostname 192.0.2.7\\nport 2222\\n'; exit 0;;\n*' -O '*) exit 0;;\nesac\nIFS= read -r s; echo \"$s\" >> " + log +
		"\ncase $s in check) echo checked=yes;; setup) echo root=/home/op/fab-lent-rented;; leave) echo clean=yes;; esac\n"
	if err := os.WriteFile(filepath.Join(dir, "ssh"), []byte(fake), 0o755); err != nil {
		t.Fatal(err)
	}
	t.Setenv("PATH", dir+":"+os.Getenv("PATH"))
	var actions []string
	setupEnv(t, func(op string, fields map[string]any) map[string]any {
		action, _ := fields["action"].(string)
		actions = append(actions, action)
		switch action {
		case "ask":
			return map[string]any{"ok": true, "check_sh": "check\n"}
		case "key":
			return map[string]any{"ok": true, "tag": "fab-lent-rented-1", "setup_sh": "setup\n", "leave_sh": "leave\n"}
		case "join":
			if fields["address"] != "192.0.2.7" || fields["user"] != "me" {
				t.Errorf("joined with %v", fields)
			}
			return map[string]any{"ok": false, "error": "UNAVAILABLE", "detail": "fab itself cannot sign in"}
		}
		return map[string]any{"ok": true}
	})
	if code := run([]string{"node", "add", "rented", "--ssh", "me@somewhere:2222", "--project", "p"}); code == 0 {
		t.Fatal("a refused join exited 0")
	}
	ran, _ := os.ReadFile(log)
	if got := strings.Fields(string(ran)); strings.Join(got, " ") != "check setup leave" {
		t.Fatalf("ran there: %v", got)
	}
	if strings.Join(actions, " ") != "ask key join drop" {
		t.Fatalf("asked fabd: %v", actions)
	}
}
