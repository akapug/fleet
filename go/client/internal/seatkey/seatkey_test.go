package seatkey

import (
	"encoding/hex"
	"encoding/json"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

// The vector is fleet/keysig.py's own output for seed bytes 0..63, so this port
// signs what fleetd verifies.
const (
	vectorMaster = "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f" +
		"202122232425262728292a2b2c2d2e2f303132333435363738393a3b3c3d3e3f"
	vectorPublic = "335840a9ca2a7a62bcfb83e3df15933c7e091c2dfd9083c26d93a8c468058b9a"
)

func writeKey(t *testing.T, master, public string) string {
	t.Helper()
	path := filepath.Join(t.TempDir(), "seat.json")
	body, _ := json.Marshal(map[string]string{"seed_hex": master, "public_key_hex": public})
	if err := os.WriteFile(path, body, 0o600); err != nil {
		t.Fatal(err)
	}
	return path
}

func TestDerivationMatchesKeysig(t *testing.T) {
	key, err := Load(writeKey(t, vectorMaster, vectorPublic))
	if err != nil {
		t.Fatal(err)
	}
	if key.Public != vectorPublic {
		t.Fatalf("public %s", key.Public)
	}
	sig := key.Sign("dom", "chal")
	if raw, err := hex.DecodeString(sig); err != nil || len(raw) != 64 {
		t.Fatalf("sig is not 64 bytes of hex: %q", sig)
	}
	if key.Sign("dom", "other") == sig || key.Sign("other", "chal") == sig {
		t.Fatal("the signature does not bind the domain and the challenge")
	}
}

func TestLoadRefusesAKeyThatIsNotWhatItSays(t *testing.T) {
	for name, path := range map[string]string{
		"wrong public": writeKey(t, vectorMaster, strings.Repeat("0", 64)),
		"short seed":   writeKey(t, "00", vectorPublic),
		"absent":       filepath.Join(t.TempDir(), "none.json"),
	} {
		if _, err := Load(path); err == nil {
			t.Fatalf("%s: loaded", name)
		}
	}
}

func TestDeriveKeyMultiChunkVectors(t *testing.T) {
	// Cross-language parity with a BLAKE3 reference at 1024B, 1025B, 2048B, 2500B, 3072B, 4096B, 5120B, and >1024B
	// context strings. The 3072B and 5120B inputs are 3 and 5 chunks: they are the first sizes whose tree is unbalanced,
	// so they pin the fold of a leftover chunk left of the root (every power-of-two input folds only pairs). 2500B ends
	// in a partial chunk, checked against keysig.blake3_derive_key.
	// The other vectors were produced by a from-spec reference checked against the official BLAKE3 test vectors, all 35 cases.
	vectors := []struct {
		n    int
		want string
	}{
		{1024, "7aca5731354dcc20a7d53c5d310aec6aa6826c19fb2e57852a3d690e422e67f3"},
		{1025, "e441b08be376e7dfd949aab84d9c594405cb9d54a8547b004f42fd76a839a2ff"},
		{2048, "aa77cc30649173553e64a89a82cb5fa384ac3619e498bf9305da236f20b32b8a"},
		{2500, "33bf52ae531d978e01490f418b4f7a8e965934e075d4532485aecfdd338bc990"},
		{3072, "2335f78d8c6d4d24299458bce227a83216138e3c9425d66dd0912a909ca5e366"},
		{4096, "596758230566eab402990e4a10154eb06d4f882eb6a05a6531971500e4206982"},
		{5120, "bf504a252de4d9422154cb644b34b1b3634eaf430f3bd795f5db24e286f322c3"},
	}
	for _, tc := range vectors {
		mat := make([]byte, tc.n)
		for i := range mat {
			mat[i] = byte((i*17 + 3) & 0xFF)
		}
		got := hex.EncodeToString(deriveKey("fleet-seatkey-test", mat))
		if got != tc.want {
			t.Fatalf("deriveKey(n=%d) = %s want %s", tc.n, got, tc.want)
		}
	}
	longCtx := strings.Repeat("ctx-", 300)
	gotCtx := hex.EncodeToString(deriveKey(longCtx, []byte("material")))
	wantCtx := "672f6be77d3b4d130bbc368faee5d61c16a506dd35e4441601242888c14b0b8e"
	if gotCtx != wantCtx {
		t.Fatalf("deriveKey(longCtx) = %s want %s", gotCtx, wantCtx)
	}
}
