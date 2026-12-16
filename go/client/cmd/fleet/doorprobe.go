package main

import (
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
	"slices"
	"strings"

	"github.com/akapug/fleet/client/internal/envhome"
)

// THE OLD RUNNER'S CLASSIFICATION READ IS ANSWERED BY ITS CONTRACT, NOT BY A HELP PAGE (11-07, a project seat in
// its standing room with the integrator). Gen 1's runner (runner/bin/fab, deployed as ~/.fab/fab-bin/fab) reads a
// first word that is neither one of its verbs nor a role or host in its node registry as a node pin, and snapshots the
// caller's tree before it finds that the pin names no node. Its one guard before that snapshot (fab_fleet_word, gen 1
// 48cb8b2 runner/bin/fab:236) runs `fleet WORD --help` with FLEET_DOOR_PROBE=1 and refuses only when that exits 0 with
// a first line `fleet WORD` or `fab WORD`. This front's pages begin `usage: fab work list ...` and `Create a task: ...`,
// so the guard matched nothing: `fab work` and `fab task` typed at the runner wrote loose objects into the caller's repo.
//
// doorProbeUnknownVerb is the probe's definitive "this word is a verb typo, not a node" answer (fleet/708). It is
// distinct from exit 2, which stays the ordinary "refused, possibly a real node" refusal: a runner that obeys this
// code refuses the word as an unknown verb BEFORE any snapshot, while exit 2 still lets the runner defer to the old
// release's node inventory.
const doorProbeUnknownVerb = 3

// So that read is answered here from this release's route table: `fleet WORD` when this release serves fleet's spelling
// (`fleet WORD ...` then runs as typed), `fab WORD` when it registers only fab's, and a refusal for a word it does not
// know. Nothing else runs: no pin is followed, no service is called, no page is built.
//
// fleet/708 (11-11): the refusal now DISCRIMINATES a verb typo from an unprojected node, because the runner snapshots
// a dirty tree on a blanket refusal and a word that is no verb may still be a real, unprojected node. Three outcomes:
//   - served: exit 0, first line `fleet WORD`/`fab WORD` (as before);
//   - definitive verb typo: exit doorProbeUnknownVerb — no verb of either product registers the word AND the host's
//     local-names projection is present and readable but lists no such pin, so the word provably names no node. A
//     runner that obeys this refuses as an unknown VERB and never snapshots;
//   - inventory unknown (no projection, an unreadable projection, or a projection without pin facts): exit 2, fleet's
//     ordinary refusal — the word MIGHT be a real node, so the runner defers to the old release's inventory (the
//     unprojected-node reach TestNodeWordsComeFromTheHostsLocalNamesNotTheTable and route_test's node-a pin preserve).
func doorProbe(product string, args []string) bool {
	if product != "fleet" || os.Getenv("FLEET_DOOR_PROBE") != "1" || len(args) != 2 || args[1] != "--help" || !plainWord(args[0]) {
		return false
	}
	release, err := ownRelease()
	if err != nil {
		return false
	}
	table, err := readRoutes(release)
	if err != nil {
		return false
	}
	for _, owner := range []string{"fleet", "fab"} {
		if table.registers(owner + " " + args[0]) {
			fmt.Println(owner + " " + args[0])
			os.Exit(0)
		}
	}
	// Node pins are not served verbs: exit 0 would make the runner refuse a valid node as a forge verb. Defer them
	// to its inventory with exit 2, without emitting the served-verb classification line.
	if slices.Contains(table.Pins, args[0]) {
		fmt.Fprintf(os.Stderr, "fleet: %q is a node pin; defer to the runner's inventory\n", args[0])
		os.Exit(2)
	}
	// No verb or known pin registers the word. It is a definitive typo only when the host's pin registry is
	// authoritative. Otherwise the inventory is unknown and the word defers as a possible unprojected node.
	if _, authoritative := pinRegistry(); authoritative {
		fmt.Fprintf(os.Stderr, "fleet: %q is no fleet or fab verb and no node pin this release registers (fleet --help, fab --help, fab nodes)\n", args[0])
		os.Exit(doorProbeUnknownVerb)
	}
	fmt.Fprintf(os.Stderr, "fleet: unknown verb %q (fleet --help)\n", args[0])
	os.Exit(2)
	return true
}

// pinRegistry is localPins plus the fact localPins alone cannot carry: whether the host's local-names projection is
// authoritative enough to DISPROVE a node. It returns the pin words and true only when the file reads cleanly AND
// carries the `fab-pins` key (even an empty list): a present key is a complete registry, so a word absent from it
// names no node. An absent file, an unreadable file, or a readable file with no `fab-pins` key returns false, so the
// caller treats the word as a possible unprojected node — the reach route_test's node-a and the unprojected-node
// route depend on.
func pinRegistry() (pins []string, authoritative bool) {
	global, err := envhome.GlobalDir()
	if err != nil {
		return nil, false
	}
	raw, err := os.ReadFile(filepath.Join(global, localNamesFile))
	if err != nil {
		return nil, false
	}
	var names struct {
		Pins *[]string `json:"fab-pins"`
	}
	if json.Unmarshal(raw, &names) != nil || names.Pins == nil {
		return nil, false
	}
	return *names.Pins, true
}

// registers says whether verb, or a longer verb under it, is a route, an alias, a domain or a handler of this release.
func (t *routeTable) registers(verb string) bool {
	under := func(name string) bool { return name == verb || strings.HasPrefix(name, verb+" ") }
	for name := range t.Routes {
		if under(name) {
			return true
		}
	}
	for name := range t.Aliases {
		if under(name) {
			return true
		}
	}
	for _, d := range t.Domains {
		if under(d.Prefix) {
			return true
		}
	}
	for name := range routeHandlers {
		if under(name) {
			return true
		}
	}
	for name := range fabVerbs {
		if under(name) {
			return true
		}
	}
	return false
}

// plainWord is the runner's own test of a word it will ask about: letters, digits, dot, underscore and dash.
func plainWord(w string) bool {
	if w == "" || strings.HasPrefix(w, "-") {
		return false
	}
	return strings.Trim(w, "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789._-") == ""
}
