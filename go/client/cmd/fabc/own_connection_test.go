package main

import (
	"encoding/json"
	"os"
	"path/filepath"
	"reflect"
	"testing"
)

func TestOwnConnectionIsLocalToNodeBinding(t *testing.T) {
	root := t.TempDir()
	doc, err := json.Marshal(map[string]any{"gateway": map[string]any{
		"host": "127.0.0.1", "port": 8724, "user": "fixture", "identity": "id", "known_hosts": "kh", "ssh_persist_s": 30,
	}, "project": "fixture-project", "repo": "fixture-repo"})
	if err != nil {
		t.Fatal(err)
	}
	path := filepath.Join(root, "fabd-client.json")
	if err := os.WriteFile(path, doc, 0o600); err != nil {
		t.Fatal(err)
	}
	for _, key := range []string{"FABD_SOCKET", "FABD_TOKEN_FILE", "FABD_PROJECT", "FABD_REPO"} {
		t.Setenv(key, "")
	}
	t.Setenv("FABD_CLIENT_ROOT", root)
	for _, explicit := range []bool{false, true} {
		argv := []string{"node-a", "--own-connection"}
		if explicit {
			argv = append(argv, "--client-root", root)
		}
		binding, err := nodeBinding(&argv)
		if err != nil || binding.Gateway == nil || !binding.Gateway.NoMux {
			t.Fatalf("explicit=%t: binding=%+v, err=%v", explicit, binding, err)
		}
		if !reflect.DeepEqual(argv, []string{"node-a"}) || binding.Project != "fixture-project" || binding.Repo != "fixture-repo" {
			t.Fatalf("explicit=%t: argv=%v, binding=%+v", explicit, argv, binding)
		}
		// A later call of the same binding still shares by default: no environment
		// or enrolled-door change carries this invocation's choice into it.
		next := []string{"node-a"}
		usual, err := nodeBinding(&next)
		if err != nil || usual.Gateway.NoMux || usual.Gateway == binding.Gateway {
			t.Fatalf("private mode leaked: next=%+v, err=%v", usual, err)
		}
	}
	if got, err := os.ReadFile(path); err != nil || string(got) != string(doc) {
		t.Fatalf("enrolled configuration changed: %q, %v", got, err)
	}
}

func TestOwnConnectionKeepsSocketBindingAndDryRequest(t *testing.T) {
	s := setupEnv(t, func(op string, fields map[string]any) map[string]any {
		if op == "node.gc" {
			return map[string]any{"ok": true, "report": "DRY fixture: no deletion\n", "exit_code": 0}
		}
		return map[string]any{"ok": true, "principal": "fixture"}
	})
	t.Setenv("FAB_GC_DRY", "1")
	if code := run([]string{"whoami", "--own-connection"}); code != 0 {
		t.Fatalf("private socket whoami exit=%d", code)
	}
	if code := run([]string{"gc", "node-a", "--own-connection"}); code != 0 {
		t.Fatalf("private socket dry gc exit=%d", code)
	}
	seen := s.Seen()
	if len(seen) != 2 || seen[0].Op != "whoami" || seen[1].Op != "node.gc" || seen[1].Fields["dry"] != true || seen[1].Fields["node"] != "node-a" {
		t.Fatalf("requests=%+v", seen)
	}
	if _, carried := seen[1].Fields["own_connection"]; carried {
		t.Fatal("a local transport option leaked into the RPC")
	}
	if len(s.Hellos()) != 2 {
		t.Fatalf("hellos=%d, want two real connections", len(s.Hellos()))
	}
}
