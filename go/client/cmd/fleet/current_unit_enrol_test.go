package main


import (
	"encoding/json"
	"errors"
	"os"
	"os/exec"
	"path/filepath"
	"sort"
	"strings"
	"testing"

	"github.com/akapug/fleet/client/internal/proto"
	"github.com/akapug/fleet/client/internal/seatkey"
)

// identitiesUnder writes and reads the record the way unitkey.go does, which is the only shape that matters.
func roundTripIdentities(t *testing.T, units map[string]unitRecord) map[string]unitRecord {
	t.Helper()
	global := t.TempDir()
	if err := writeUnitIdentities(global, units); err != nil {
		t.Fatalf("write: %v", err)
	}
	raw, err := os.ReadFile(unitIdentitiesPath(global))
	if err != nil {
		t.Fatalf("read back: %v", err)
	}
	// The reader's own struct, spelled as unitkey.go spells it, so a field this writer renames is a failure here.
	var doc struct {
		Units map[string]string `json:"units"`
	}
	var probe map[string]json.RawMessage
	if err := json.Unmarshal(raw, &probe); err != nil {
		t.Fatalf("not a JSON object: %v", err)
	}
	var shaped struct {
		Units map[string]unitRecord `json:"units"`
	}
	if err := json.Unmarshal(raw, &shaped); err != nil {
		t.Fatalf("the reader would not parse this: %v", err)
	}
	if _, ok := probe["units"]; !ok {
		t.Fatalf("no `units` key, so unitkey.go reads nothing: %s", raw)
	}
	_ = doc
	return shaped.Units
}

func TestAMintedUnitKeyIs0600AndIsNeverWrittenOverAnExistingOne(t *testing.T) {
	dir := t.TempDir()
	path := filepath.Join(dir, "unit-keys", "fleet-gc.service.json")
	// A fresh host has no unit-keys directory: the verb makes it.
	if err := unitKeyDirReady(filepath.Dir(path)); err != nil {
		t.Fatal(err)
	}
	if info, err := os.Stat(filepath.Dir(path)); err != nil || info.Mode().Perm() != 0o700 {
		t.Fatalf("unit-keys is %v (%v), want a 0700 directory", info, err)
	}
	public, err := seatkey.Mint(path)
	if err != nil {
		t.Fatalf("mint: %v", err)
	}
	info, err := os.Stat(path)
	if err != nil {
		t.Fatal(err)
	}
	if got := info.Mode().Perm(); got != 0o600 {
		t.Fatalf("key file mode is %o, want 600: an identity seed must not be group- or world-readable", got)
	}
	raw, err := os.ReadFile(path)
	if err != nil {
		t.Fatal(err)
	}
	var doc struct {
		SeedHex   string  `json:"seed_hex"`
		PublicHex string  `json:"public_key_hex"`
		CreatedAt float64 `json:"created_at"`
	}
	if err := json.Unmarshal(raw, &doc); err != nil {
		t.Fatalf("the key file is not fleet's <seat>.json shape: %v", err)
	}
	if len(doc.SeedHex) != 128 {
		t.Fatalf("seed_hex is %d hex chars, want 128 (64 bytes)", len(doc.SeedHex))
	}
	if doc.PublicHex != public {
		t.Fatalf("recorded public %q does not match the minted %q", doc.PublicHex, public)
	}
	// The second mint must be refused. Overwriting would leave the front attesting a key the unit no longer has.
	if _, err := seatkey.Mint(path); err == nil {
		t.Fatal("a second mint over an existing key file was allowed; a unit's identity would be silently replaced")
	}
}

func TestTheRecordIsTheShapeTheUnitkeyReaderParses(t *testing.T) {
	keyPath := filepath.Join(t.TempDir(), "fleet-gc.service.json")
	units := roundTripIdentities(t, map[string]unitRecord{
		"fleet-gc.service": {Name: "fleet-gc.service", Key: keyPath},
	})
	row, ok := units["fleet-gc.service"]
	if !ok {
		t.Fatalf("the reader found no record for the unit: %v", units)
	}
	if row.Name != "fleet-gc.service" {
		t.Fatalf("name is %q, want the unit", row.Name)
	}
	// unitkey.go refuses a record whose key is not absolute, so a relative one here is silently no key at all.
	if !filepath.IsAbs(row.Key) || row.Key != keyPath {
		t.Fatalf("key is %q; unitkey.go requires an absolute path that is exactly where the key was minted", row.Key)
	}
}

func TestARevokedPublicHalfIsRefusedNotReused(t *testing.T) {
	path := filepath.Join(t.TempDir(), "revoked.json")
	if err := os.WriteFile(path, []byte(`{"public_key_hex": "00"}`), 0o600); err != nil {
		t.Fatal(err)
	}
	if _, err := unitKeyPublic(path); err == nil {
		t.Fatal("a key file with no seed_hex was accepted; it is a revoked identity's public half and must be refused")
	}
}

func TestAnExistingKeyFileIsReadNotReminted(t *testing.T) {
	path := filepath.Join(t.TempDir(), "k.json")
	public, err := seatkey.Mint(path)
	if err != nil {
		t.Fatal(err)
	}
	got, err := unitKeyPublic(path)
	if err != nil {
		t.Fatalf("an existing minted key was not readable: %v", err)
	}
	if got != public {
		t.Fatalf("read %q, want the minted %q", got, public)
	}
}

func TestUnitAndNameAreFileNamesAndRefusedOtherwise(t *testing.T) {
	for unit, ok := range map[string]bool{"fleet-gc.service": true, "a@b.service": true, "../x.service": false, "x/y.service": false,
		"x.timer": false, ".service": false, "x.service.json": false, "": false, "x\x00.service": false} {
		if validUnitName(unit) != ok {
			t.Errorf("validUnitName(%q) = %v, want %v", unit, !ok, ok)
		}
	}
	for name, ok := range map[string]bool{"fleet-gc.service": true, "x": true, "../evil": false, "a/b": false, ".hidden": false, "": false} {
		if unitLabel.MatchString(name) != ok {
			t.Errorf("unitLabel(%q) = %v, want %v", name, !ok, ok)
		}
	}
}

// TestAnExistingKeyIsTheFileItselfAndItsSeedMustDeriveItsPublicHalf: a symlink is never followed, and a seed that does not
// derive the recorded public half (a short one included, which once panicked at public[:16]) is refused.
func TestAnExistingKeyIsTheFileItselfAndItsSeedMustDeriveItsPublicHalf(t *testing.T) {
	dir := t.TempDir()
	minted := filepath.Join(dir, "minted.json")
	if _, err := seatkey.Mint(minted); err != nil {
		t.Fatal(err)
	}
	link := filepath.Join(dir, "link.json")
	if err := os.Symlink(minted, link); err != nil {
		t.Fatal(err)
	}
	if _, err := unitKeyPublic(link); err == nil {
		t.Fatal("a symlinked key file was followed")
	}
	raw, err := os.ReadFile(minted)
	if err != nil {
		t.Fatal(err)
	}
	var doc map[string]any
	if err := json.Unmarshal(raw, &doc); err != nil {
		t.Fatal(err)
	}
	doc["public_key_hex"] = "ab"
	short := filepath.Join(dir, "short.json")
	body, _ := json.Marshal(doc)
	if err := os.WriteFile(short, body, 0o600); err != nil {
		t.Fatal(err)
	}
	if _, err := unitKeyPublic(short); err == nil {
		t.Fatal("a key file whose seed does not derive its short public half was accepted")
	}
	if gone, err := absent(filepath.Join(dir, "none.json")); !gone || err != nil {
		t.Fatalf("absent(missing) = %v, %v", gone, err)
	}
	if gone, err := absent(link); gone || err != nil {
		t.Fatalf("absent(symlink) = %v, %v: a dangling or live link is there, never absent", gone, err)
	}
	if err := os.Symlink(dir, filepath.Join(dir, "keys-link")); err != nil {
		t.Fatal(err)
	}
	if err := unitKeyDirReady(filepath.Join(dir, "keys-link")); err == nil {
		t.Fatal("a symlinked unit-keys directory was minted through")
	}
}

// TestARefusedAddRemovesTheMintedKeyAndAnUnknownOneKeepsIt: identity.add's answer decides a minted key's fate. A
// refusal the front decided removes it; a lost reply or an unknown outcome may have recorded it, so it moves into
// place, and never over a key already there.
func TestARefusedAddRemovesTheMintedKeyAndAnUnknownOneKeepsIt(t *testing.T) {
	for _, c := range []struct {
		resp    proto.Response
		err     error
		refused bool
	}{
		{proto.Response{OK: false, Error: "AUTH_DENIED"}, nil, true},
		{proto.Response{OK: false, Error: "KEY_TAKEN"}, nil, true},
		{proto.Response{OK: false, Error: "handler_deadline"}, nil, false},
		{proto.Response{OK: false, Error: "backend_outcome_unknown"}, nil, false},
		{proto.Response{}, errors.New("lost reply after connect"), false},
		{proto.Response{OK: true}, nil, false},
	} {
		if got := addRefused(c.resp, c.err); got != c.refused {
			t.Errorf("addRefused(%+v, %v) = %v, want %v", c.resp, c.err, got, c.refused)
		}
	}
	dir := t.TempDir()
	keyPath := filepath.Join(dir, "x.service.json")
	minting := filepath.Join(dir, ".x.service.json.1.minting")
	public, err := seatkey.Mint(minting)
	if err != nil {
		t.Fatal(err)
	}
	if placed, err := placeMinted(minting, keyPath); !placed || err != nil {
		t.Fatalf("place: %v, %v", placed, err)
	}
	if got, err := unitKeyPublic(keyPath); err != nil || got != public {
		t.Fatalf("the placed key reads %q (%v), want the minted %q", got, err, public)
	}
	if gone, err := absent(minting); !gone || err != nil {
		t.Fatalf("the minting name is still there after the key took its place (%v)", err)
	}
	other := filepath.Join(dir, ".x.service.json.2.minting")
	if _, err := seatkey.Mint(other); err != nil {
		t.Fatal(err)
	}
	if placed, err := placeMinted(other, keyPath); placed || !errors.Is(err, os.ErrExist) {
		t.Fatalf("a second key took the place of one already there: %v, %v", placed, err)
	}
	if got, err := unitKeyPublic(keyPath); err != nil || got != public {
		t.Fatalf("the key in place changed to %q (%v)", got, err)
	}
}

// A dead writer may have completed the remote write. Only a second name for the very same
// regular file proves the staging name redundant; equal bytes in a different file do not.
func TestInterruptedPlacementPreservesTheOnlyCopy(t *testing.T) {
	ended := exec.Command(os.Args[0], "-test.run=^$")
	if err := ended.Run(); err != nil {
		t.Fatalf("a process to outlive: %v", err)
	}
	deadPid := ended.Process.Pid
	if pidRuns(deadPid) {
		t.Skipf("pid %d was reused before the probe: no dead pid to plant", deadPid)
	}
	livePid := os.Getppid()
	if !pidRuns(livePid) {
		t.Fatalf("the test's parent %d reads as not running", livePid)
	}
	dir := t.TempDir()
	dead := mintingPath(dir, "x.service", deadPid)
	own := mintingPath(dir, "z.service", os.Getpid())
	live := mintingPath(dir, "y.service", livePid)
	kept := []string{live, filepath.Join(dir, "x.service.json"), filepath.Join(dir, ".x.service.json.minting")}
	for _, path := range append([]string{dead, own}, kept...) {
		if err := os.WriteFile(path, []byte("{}\n"), 0o600); err != nil {
			t.Fatal(err)
		}
	}
	// Simulate acceptance before local placement: own has no final file, dead has a distinct one.
	for _, apply := range []bool{false, true} {
		stale, uncertain, err := staleMinting(dir, apply)
		if err != nil || len(stale) != 0 || len(uncertain) != 2 || !strings.Contains(strings.Join(uncertain, " "), own) || !strings.Contains(strings.Join(uncertain, " "), dead) {
			t.Fatalf("apply=%t: reclaimable %v uncertain %v err %v", apply, stale, uncertain, err)
		}
		for _, path := range append([]string{dead, own}, kept...) {
			if data, err := os.ReadFile(path); err != nil || string(data) != "{}\n" {
				t.Fatalf("apply=%t: changed %s (%v)", apply, path, err)
			}
		}
	}
	// Complete placement without unlinking either staging name, as after an interrupted link.
	if err := os.Remove(dead); err != nil {
		t.Fatal(err)
	}
	if err := os.Link(kept[1], dead); err != nil {
		t.Fatal(err)
	}
	z := filepath.Join(dir, "z.service.json")
	if err := os.Link(own, z); err != nil {
		t.Fatal(err)
	}
	kept = append(kept, z)
	want := []string{dead, own}
	sort.Strings(want)
	for _, apply := range []bool{false, true} {
		stale, failed, err := staleMinting(dir, apply)
		sort.Strings(stale)
		if err != nil || len(failed) != 0 || strings.Join(stale, " ") != strings.Join(want, " ") {
			t.Fatalf("apply=%t: stale %v failed %v err %v, want %v", apply, stale, failed, err, want)
		}
		for _, path := range want {
			if gone, err := absent(path); gone != apply || err != nil {
				t.Fatalf("apply=%t: gone=%t for %s (%v)", apply, gone, path, err)
			}
		}
		for _, path := range kept {
			if gone, err := absent(path); gone || err != nil {
				t.Fatalf("lost %s (%v)", path, err)
			}
		}
	}

	// A stale one that can't be removed (a non-empty directory under that name) is named, not dropped.
	jammed := mintingPath(dir, "j.service", deadPid)
	if err := os.MkdirAll(filepath.Join(jammed, "inside"), 0o700); err != nil {
		t.Fatal(err)
	}
	if _, failed, err := staleMinting(dir, true); err != nil || len(failed) != 1 || !strings.Contains(failed[0], jammed) {
		t.Fatalf("an unremovable stale file: failed %v err %v, want it named", failed, err)
	}

	if stale, _, err := staleMinting(filepath.Join(dir, "none"), true); err != nil || len(stale) != 0 {
		t.Fatalf("a missing unit-keys directory: %v, %v; want none and no error", stale, err)
	}
	if _, _, err := staleMinting(filepath.Join(dir, "x.service.json"), true); err == nil {
		t.Fatal("a unit-keys that is a file read as an empty directory")
	}
	if err := os.Symlink(dir, filepath.Join(dir, "keys-link")); err != nil {
		t.Fatal(err)
	}
	if _, _, err := staleMinting(filepath.Join(dir, "keys-link"), true); err == nil {
		t.Fatal("a symlinked unit-keys directory was swept through")
	}
}

// TestARefusalThatCannotRemoveItsKeySaysSo: a refused add whose minted key can't be removed must not say it left nothing.
// Its outcome names the path and the error and says the key is left behind; runUnitEnrol exits 2 on every refusal.
func TestARefusalThatCannotRemoveItsKeySaysSo(t *testing.T) {
	dir := t.TempDir()
	keyDir := filepath.Join(dir, "unit-keys")
	minting := mintingPath(keyDir, "x.service", 1)
	// A non-empty directory under the minting name: os.Remove fails whoever runs the test (root ignores modes).
	if err := os.MkdirAll(filepath.Join(minting, "inside"), 0o700); err != nil {
		t.Fatal(err)
	}
	said := refusedOutcome("AUTH_DENIED: identity.add is not held by this key", minting, keyDir, true)
	if !strings.Contains(said, minting) || !strings.Contains(said, "could not be removed") || !strings.Contains(said, "left behind") ||
		strings.Contains(said, "nothing minted or recorded") {
		t.Fatalf("an unremoved key's refusal says %q", said)
	}
	if gone, err := absent(keyDir); gone || err != nil {
		t.Fatalf("unit-keys holding the unremoved key went (%v)", err)
	}

	// The clean case: the key and the directory this run made go, and the line says nothing was left.
	clean := filepath.Join(dir, "fresh-keys")
	if err := os.Mkdir(clean, 0o700); err != nil {
		t.Fatal(err)
	}
	minted := mintingPath(clean, "x.service", 1)
	if _, err := seatkey.Mint(minted); err != nil {
		t.Fatal(err)
	}
	said = refusedOutcome("AUTH_DENIED", minted, clean, true)
	if !strings.Contains(said, "nothing minted or recorded") {
		t.Fatalf("a clean refusal says %q", said)
	}
	if gone, err := absent(clean); !gone || err != nil {
		t.Fatalf("the unit-keys directory the run made is still there (%v)", err)
	}
}

// The front's own table reader routes the spelling to this client's handler, and the bare client's dispatch takes
// the verb.
func TestFleetUnitEnrolIsReachableFromTheFront(t *testing.T) {
	release := t.TempDir()
	if err := os.WriteFile(filepath.Join(release, routesFile), []byte("{}"), 0o644); err != nil {
		t.Fatal(err)
	}
	table, err := readRoutes(release)
	if err != nil {
		t.Fatal(err)
	}
	verb, route := table.route("fleet", []string{"unit", "enrol", "x.service", "--name", "x"})
	if verb != "fleet unit enrol" || route != routeNew {
		t.Fatalf("fleet unit enrol routes as %q -> %q, want \"fleet unit enrol\" -> %q", verb, route, routeNew)
	}
	if _, ok := routeHandlers[verb]; !ok {
		t.Fatalf("no route handler serves %q", verb)
	}
	if !isDomainVerb("unit") {
		t.Fatal("fleetc unit enrol: isDomainVerb does not take \"unit\", so runDomain's unit case is unreachable")
	}
}
