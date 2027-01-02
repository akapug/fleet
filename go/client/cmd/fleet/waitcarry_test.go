package main

import (
	"os"
	"path/filepath"
	"strings"
	"testing"
)

// An estate with two releases, each with a client, and seat-a's front-seats pin on `pinned`.
func carryEstate(t *testing.T, pinned string) (root string) {
	t.Helper()
	root = t.TempDir()
	for _, name := range []string{"aaa", "bbb"} {
		bin := filepath.Join(root, "releases", name, "bin")
		if err := os.MkdirAll(bin, 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(filepath.Join(bin, "fleetc"), []byte("#!/bin/sh\n"), 0o755); err != nil {
			t.Fatal(err)
		}
	}
	if err := os.MkdirAll(filepath.Join(root, "front-seats"), 0o755); err != nil {
		t.Fatal(err)
	}
	if pinned != "" {
		if err := os.Symlink(filepath.Join("..", "releases", pinned), filepath.Join(root, "front-seats", "seat-a")); err != nil {
			t.Fatal(err)
		}
	}
	return root
}

// A seat with no pin runs the selected release, so its wait carries onto the release `front` names when fleetd named it too:
// no one moves a pin per seat at a release. A held seat's wait reads its own pin and stays where the hold put it.
func TestAWaitWithNoPinCarriesOntoTheSelectedRelease(t *testing.T) {
	root := carryEstate(t, "")
	if err := os.Symlink(filepath.Join("releases", "bbb"), filepath.Join(root, "front")); err != nil {
		t.Fatal(err)
	}
	old := filepath.Join(root, "releases", "aaa")
	if binary, why := carryBinary(old, []string{"", "seat-a"}, "bbb"); why != "" || binary != filepath.Join(root, "releases", "bbb", "bin", "fleetc") {
		t.Fatalf("no pin, front and fleetd both name bbb: got %q, %q", binary, why)
	}
	today := carryEstate(t, "")
	if err := os.Symlink(filepath.Join("releases", "bbb"), filepath.Join(today, "live")); err != nil {
		t.Fatal(err)
	}
	if binary, why := carryBinary(filepath.Join(today, "releases", "aaa"), []string{"seat-a"}, "bbb"); why != "" || binary != filepath.Join(today, "releases", "bbb", "bin", "fleetc") {
		t.Fatalf("an estate that selects by live: got %q, %q", binary, why)
	}
	if binary, why := carryBinary(old, []string{"seat-a"}, "ccc"); binary != "" || !strings.Contains(why, "front") || !strings.Contains(why, "names bbb, not ccc") {
		t.Errorf("fleetd named a release front does not select: got %q, %q", binary, why)
	}
	if binary, why := carryBinary(filepath.Join(root, "releases", "bbb"), []string{"seat-a"}, "bbb"); binary != "" || !strings.Contains(why, "already runs bbb") {
		t.Errorf("a wait already on the selected release: got %q, %q", binary, why)
	}
	if err := os.Symlink(filepath.Join("..", "releases", "aaa"), filepath.Join(root, "front-seats", "seat-a")); err != nil {
		t.Fatal(err)
	}
	if binary, why := carryBinary(old, []string{"seat-a"}, "bbb"); binary != "" || !strings.Contains(why, "the pin") || !strings.Contains(why, "names aaa, not bbb") {
		t.Errorf("a held seat's wait stays on its pin whatever front selects: got %q, %q", binary, why)
	}
}

func TestAPinThatIsNotALinkIsNeverReadAsNoPin(t *testing.T) {
	root := carryEstate(t, "")
	if err := os.Symlink(filepath.Join("releases", "bbb"), filepath.Join(root, "front")); err != nil {
		t.Fatal(err)
	}
	pin := filepath.Join(root, "front-seats", "seat-a")
	if err := os.WriteFile(pin, []byte("aaa"), 0o644); err != nil {
		t.Fatal(err)
	}
	binary, why := carryBinary(filepath.Join(root, "releases", "aaa"), []string{"seat-a"}, "bbb")
	if binary != "" || !strings.Contains(why, "the pin "+pin+" is not a link") {
		t.Fatalf("a pin that is a file: got %q, %q", binary, why)
	}
}

func TestAWaitCarriesOntoTheReleaseItsPinAndFleetdBothName(t *testing.T) {
	root := carryEstate(t, "bbb")
	binary, why := carryBinary(filepath.Join(root, "releases", "aaa"), []string{"", "seat-a"}, "bbb")
	if why != "" || binary != filepath.Join(root, "releases", "bbb", "bin", "fleetc") {
		t.Fatalf("got %q, %q", binary, why)
	}
}

func TestAWaitDoesNotCarryOnFleetdsWordAlone(t *testing.T) {
	for _, tc := range []struct{ name, pinned, release, to, want string }{
		{"the pin names another release than fleetd did", "aaa", "aaa", "bbb", "names aaa, not bbb"},
		{"it already runs the release", "bbb", "bbb", "bbb", "already runs bbb"},
		{"no pin and no front", "", "aaa", "bbb", "no pin for this seat and no front"},
		{"a release that is no directory name", "bbb", "aaa", "../bbb", "not ../bbb"},
	} {
		root := carryEstate(t, tc.pinned)
		binary, why := carryBinary(filepath.Join(root, "releases", tc.release), []string{"seat-a"}, tc.to)
		if binary != "" || !strings.Contains(why, tc.want) {
			t.Errorf("%s: got %q, %q; want a refusal saying %q", tc.name, binary, why, tc.want)
		}
	}
	root := carryEstate(t, "bbb")
	if err := os.Remove(filepath.Join(root, "releases", "bbb", "bin", "fleetc")); err != nil {
		t.Fatal(err)
	}
	if binary, why := carryBinary(filepath.Join(root, "releases", "aaa"), []string{"seat-a"}, "bbb"); binary != "" || !strings.Contains(why, "no client at") {
		t.Errorf("a release with no client: got %q, %q", binary, why)
	}
	if binary, why := carryBinary(filepath.Join(root, "somewhere", "aaa"), []string{"seat-a"}, "bbb"); binary != "" || !strings.Contains(why, "no estate") {
		t.Errorf("a client outside releases/: got %q, %q", binary, why)
	}
	outside := carryEstate(t, "")
	if err := os.Symlink(t.TempDir(), filepath.Join(outside, "front-seats", "seat-a")); err != nil {
		t.Fatal(err)
	}
	if binary, why := carryBinary(filepath.Join(outside, "releases", "aaa"), []string{"seat-a"}, "bbb"); binary != "" || !strings.Contains(why, "names no release of this estate") {
		t.Errorf("a pin outside the estate: got %q, %q", binary, why)
	}
}

// danger: release: a renamed wait carrying old FLEET_CHAT_NAME would miss its front-seats/<new> pin during release carry
func TestCarryBinaryResolvesRenamedSeatPin(t *testing.T) {
	root := carryEstate(t, "")
	if err := os.Symlink(filepath.Join("..", "releases", "bbb"), filepath.Join(root, "front-seats", "new-seat")); err != nil {
		t.Fatal(err)
	}
	home := t.TempDir()
	state := filepath.Join(home, "_global", ".state")
	if err := os.MkdirAll(state, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(state, "actors.json"),
		[]byte(`{"by_name":{"old-seat":"a1"},"actors":{"a1":{"canonical_name":"new-seat"}}}`), 0o644); err != nil {
		t.Fatal(err)
	}
	t.Setenv("FLEET_HOME", home)
	binary, why := carryBinary(filepath.Join(root, "releases", "aaa"), []string{"old-seat"}, "bbb")
	want := filepath.Join(root, "releases", "bbb", "bin", "fleetc")
	if why != "" || binary != want {
		t.Fatalf("renamed wait missed front-seats/new-seat pin: got %q, %q; want %q", binary, why, want)
	}
}
