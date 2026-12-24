package fabclient

import (
	"os"
	"testing"
)

func TestCallsThatNameAMasterShareOneApart(t *testing.T) {
	door := &Door{User: "u", Host: "127.0.0.1", Port: "1", Identity: t.TempDir() + "/id", SSHPersistS: 30}
	if err := os.WriteFile(door.Identity+".pub", []byte("ssh-ed25519 AAAA me\n"), 0o600); err != nil {
		t.Fatal(err)
	}
	oldBase := controlBase
	controlBase = "/tmp"
	t.Cleanup(func() { controlBase = oldBase })
	t.Setenv("FAB_DOOR_MASTER", "")
	shared := controlPath(door)
	t.Setenv("FAB_DOOR_MASTER", "land")
	land := controlPath(door)
	if shared == "" || land == "" || shared == land || land != controlPath(door) {
		t.Fatalf("shared %q, land %q: want two standing paths", shared, land)
	}
}
