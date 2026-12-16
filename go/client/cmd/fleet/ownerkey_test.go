package main

import (
	"os"
	"path/filepath"
	"testing"
)

// ownerRig is a fleet global dir and a front state root holding the owner's key file.
func ownerRig(t *testing.T) (global, root string) {
	t.Helper()
	global = placeRig(t, "muse")
	root = t.TempDir()
	if err := os.WriteFile(filepath.Join(root, ownerKeyFile), []byte(`{"public_key_hex": "00"}`), 0o600); err != nil {
		t.Fatal(err)
	}
	return global, root
}

// His own terminal, a login session or a pane no seat recorded, with no key named: it takes his key.
func TestTheOwnersTerminalTakesHisKeyWithNoFlag(t *testing.T) {
	global, root := ownerRig(t)
	for _, cgroup := range []string{loginSession, otherPane, ""} {
		if got := ownerKey(cgroup, global, root, envOf(nil), true); got != filepath.Join(root, ownerKeyFile) {
			t.Errorf("owner terminal in %q: got %q", cgroup, got)
		}
	}
}

// An agent's shell never takes it: any harness mark, no terminal, a unit, a seat's slice or a pane a seat recorded, or a key
// of its own already named.
func TestAnAgentsShellNeverTakesTheOwnersKey(t *testing.T) {
	global, root := ownerRig(t)
	for _, mark := range append([]string{"FLEETD_KEY_FILE"}, agentMarks...) {
		if got := ownerKey(loginSession, global, root, envOf(map[string]string{mark: "x"}), true); got != "" {
			t.Errorf("%s set: took %q", mark, got)
		}
	}
	if got := ownerKey(loginSession, global, root, envOf(nil), false); got != "" {
		t.Errorf("no terminal (an agent's pipe): took %q", got)
	}
	for _, cgroup := range []string{unitCgroup, movedCall} {
		if got := ownerKey(cgroup, global, root, envOf(nil), true); got != "" {
			t.Errorf("cgroup %q: took %q", cgroup, got)
		}
	}
	// The muse case: a seat's pane whose shell lost both variables is still the seat's, never the owner's.
	bindPlace(paneCgroup, global, envOf(map[string]string{"FLEET_CHAT_NAME": "muse", "FLEETD_KEY_FILE": keyOf(global, "muse")}))
	if got := ownerKey(paneCgroup, global, root, envOf(nil), true); got != "" {
		t.Errorf("a seat's recorded pane: took %q", got)
	}
	// No key minted (a front from before it): nothing, and the old refusal stands.
	if got := ownerKey(loginSession, global, t.TempDir(), envOf(nil), true); got != "" {
		t.Errorf("no key file: took %q", got)
	}
}

// `fleet launch --seat S` from his terminal starts the seat with its own key, so the owner's is never set for it.
func TestLaunchNeverCarriesTheOwnersKey(t *testing.T) {
	t.Setenv("FLEETD_KEY_FILE", "")
	ownerIdentity(nil, "fleet", []string{"launch", "--seat", "muse"})
	if got := os.Getenv("FLEETD_KEY_FILE"); got != "" {
		t.Fatalf("launch took %q", got)
	}
}

// A program fleetd answers with an exec (a seat's harness) never inherits the key his terminal took; a seat's own key stays.
func TestAnExecdHarnessNeverInheritsTheOwnersKey(t *testing.T) {
	ownerKeyTaken = "/root/owner-key.json"
	t.Cleanup(func() { ownerKeyTaken = "" })
	got := withoutOwnerKey([]string{"PATH=/bin", "FLEETD_KEY_FILE=/root/owner-key.json", "FLEET_KEY_SOURCE=owner", "HOME=/h"})
	if len(got) != 2 || got[0] != "PATH=/bin" || got[1] != "HOME=/h" {
		t.Fatalf("owner key carried into the child: %q", got)
	}
	// The source mark goes with the key it describes (task/12912): a child must never read 'owner'.
	if got := withoutOwnerKey([]string{"FLEET_KEY_SOURCE=place", "FLEET_KEY_SOURCE=owner"}); len(got) != 1 || got[0] != "FLEET_KEY_SOURCE=place" {
		t.Fatalf("the owner's source mark was not stripped alone: %q", got)
	}
	seat := []string{"FLEETD_KEY_FILE=/keys/muse.json"}
	if got := withoutOwnerKey(seat); len(got) != 1 || got[0] != seat[0] {
		t.Fatalf("a seat's own key was dropped: %q", got)
	}
}
