package main

import (
	"os"
	"path/filepath"
	"strings"
	"testing"
)

func TestHelpWithoutAUsableKeySaysHowToGetTheRest(t *testing.T) {
	home := t.TempDir()
	for _, c := range []struct{ key, says string }{
		{"", "No seat key is named"},
		{filepath.Join(home, "admin-key.json"), "Fleet has not run here yet: start `fleetd` first"},
		{filepath.Join(home, "seat-a.json"), "seat key: "},
	} {
		t.Setenv("FLEETD_KEY_FILE", c.key)
		why := helpKeyError()
		if why == nil || !strings.Contains(why.Error(), c.says) {
			t.Fatalf("%q: %v", c.key, why)
		}
		page := unkeyedHelp("usage: fleet x [args]\nCatalog summary only: build it.\n", why)
		if !strings.HasPrefix(page, "usage: fleet x [args]\nThe full usage comes from the running server. ") || strings.Contains(page, "build it") {
			t.Fatalf("%q: %q", c.key, page)
		}
	}
	good := filepath.Join(home, "good.json")
	doc := `{"seed_hex":"000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f` +
		`202122232425262728292a2b2c2d2e2f303132333435363738393a3b3c3d3e3f",` +
		`"public_key_hex":"335840a9ca2a7a62bcfb83e3df15933c7e091c2dfd9083c26d93a8c468058b9a"}`
	if err := os.WriteFile(good, []byte(doc), 0o600); err != nil {
		t.Fatal(err)
	}
	t.Setenv("FLEETD_KEY_FILE", good)
	if why := helpKeyError(); why != nil {
		t.Fatalf("a key that loads asks the server: %v", why)
	}
}
