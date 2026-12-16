package main

import (
	"crypto/sha256"
	"encoding/hex"
	"os"
	"path/filepath"
	"strings"
)

// A ring this key's wait PRINTED and could not get recorded (its chat.rung never landed: a saturated front refused it past
// the wait's patience) is kept on disk, one file per key, so the NEXT wait of the seat knows it. Without it a one-shot
// wait exits with the ring unrecorded, fleetd offers the same rows again to every later wait, each wait returns at once,
// and a seat whose acks failed can never park (12-02: a vendor seat rang the same rows twice in a minute and went DEAF
// for an hour; another seat's wait returned at once ~15 times in 30 min with "+157 waiting").
//
// A wait offered exactly the ring this key already printed records it and waits on, never printing it twice: a wait wakes
// on rows newer than what it delivered. The record runs only there, inside the wait loop's cutoffs (main.go runChatWait). The file is written only after the
// line printed, so a ring is never dropped that was not shown; a wait killed between print and write rings again, a
// repeat and never a loss, as before.

// chatPrintedRingPath is the file for keyFile's printed-and-unrecorded ring, or "" when there is no key or no cache home.
func chatPrintedRingPath(keyFile string) string {
	if keyFile == "" {
		keyFile = os.Getenv("FLEETD_KEY_FILE")
	}
	dir, err := os.UserCacheDir()
	if err != nil || keyFile == "" {
		return ""
	}
	if abs, err := filepath.Abs(keyFile); err == nil {
		keyFile = abs
	}
	sum := sha256.Sum256([]byte(keyFile))
	return filepath.Join(dir, "fleet", "printed-rings", hex.EncodeToString(sum[:8]))
}

// chatPrintedRing reads the ring kept at path; "" when none is kept.
func chatPrintedRing(path string) string {
	if path == "" {
		return ""
	}
	raw, err := os.ReadFile(path)
	if err != nil {
		return ""
	}
	return strings.TrimSpace(string(raw))
}

// chatKeepPrintedRing keeps ring at path ("" forgets it). A keep that cannot be written leaves the old behaviour: the ring
// rings again.
func chatKeepPrintedRing(path, ring string) {
	if path == "" {
		return
	}
	if ring == "" {
		_ = os.Remove(path)
		return
	}
	if err := os.MkdirAll(filepath.Dir(path), 0o700); err != nil {
		return
	}
	tmp := path + ".tmp"
	if os.WriteFile(tmp, []byte(ring+"\n"), 0o600) == nil {
		_ = os.Rename(tmp, path)
	}
}
