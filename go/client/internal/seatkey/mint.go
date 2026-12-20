package seatkey

import (
	"crypto/ed25519"
	"crypto/rand"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
	"time"
)

// Mint writes a NEW key at path in fleet's own `<seat>.json` shape — `{"seed_hex", "public_key_hex", "created_at"}` —
// 0600 and created, never over a file that appeared meanwhile. It returns the public half as hex.
//
// `key.O_EXCL` is the point, not a detail: two enrolments racing must not have the second overwrite the first unit's
// key, which would silently orphan the identity the front already recorded.
func Mint(path string) (string, error) {
	master := make([]byte, 64)
	if _, err := rand.Read(master); err != nil {
		return "", fmt.Errorf("mint %s: %w", filepath.Base(path), err)
	}
	signer := ed25519.NewKeyFromSeed(deriveKey(sdkKeyPath, master))
	public := hex.EncodeToString(signer.Public().(ed25519.PublicKey))
	fd, err := os.OpenFile(path, os.O_WRONLY|os.O_CREATE|os.O_EXCL, 0o600)
	if err != nil {
		return "", fmt.Errorf("mint %s: %w", filepath.Base(path), err)
	}
	body, err := json.Marshal(map[string]any{"seed_hex": hex.EncodeToString(master), "public_key_hex": public, "created_at": float64(time.Now().Unix())})
	if err != nil {
		fd.Close()
		return "", err
	}
	if _, err := fd.Write(append(body, '\n')); err != nil {
		fd.Close()
		os.Remove(path)
		return "", err
	}
	if err := fd.Sync(); err != nil {
		fd.Close()
		os.Remove(path)
		return "", err
	}
	return public, fd.Close()
}
