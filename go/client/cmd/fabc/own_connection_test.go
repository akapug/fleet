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
