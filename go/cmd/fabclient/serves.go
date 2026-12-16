package main

import (
	"errors"
	"os"
	"slices"
	"strconv"
	"strings"

	"github.com/akapug/fleet-gen5/go/fabclient"
)

// servesWords builds the `serves` object a job.submit carries (gen3 client/cmd/fabc/serves.go):
// explicit `--serves NAME=VALUE` words come first (folding land_base/land_head into serves.land),
// then defaults from FLEET_CHAT_NAME, CLAUDE_CODE_SESSION_ID, and the checkout's non-shared branch.
// Returns nil when nothing is known.
func servesWords(words []string, repoDir string) (map[string]any, error) {
	out := map[string]any{}
	land := map[string]any{}
	for _, word := range words {
		name, value, found := strings.Cut(word, "=")
		if !found || name == "" || value == "" {
			return nil, errors.New("fab: --serves needs NAME=VALUE")
		}
		if field, ok := strings.CutPrefix(name, "land_"); ok && (field == "base" || field == "head") {
			land[field] = value
		} else {
			out[name] = value
		}
	}
	if len(land) == 1 {
		return nil, errors.New("fab: --serves land_base and --serves land_head are one pair: name both")
	}
	if len(land) == 2 {
		out["land"] = land
	}
	for name, env := range map[string]string{"seat": "FLEET_CHAT_NAME", "session": "CLAUDE_CODE_SESSION_ID"} {
		if _, named := out[name]; !named && os.Getenv(env) != "" {
			out[name] = os.Getenv(env)
		}
	}
	if _, named := out["lane"]; !named {
		if branch := fabclient.SupersedeBranch(repoDir); branch != "" {
			out["lane"] = branch
		}
	}
	if len(out) == 0 {
		return nil, nil
	}
	return out, nil
}

// parseHubPorts validates repeatable --hub-port values as TCP ports 1..=65535, deduplicated and
// sorted ascending, matching rust/crates/fleetd-fab/src/compute_options.rs.
func parseHubPorts(raw []string) ([]int, error) {
	if len(raw) == 0 {
		return nil, nil
	}
	seen := map[int]bool{}
	ports := make([]int, 0, len(raw))
	for _, p := range raw {
		if len(p) == 0 || len(p) > 5 {
			return nil, errors.New("fab: --hub-port needs a TCP port from 1 to 65535")
		}
		for i := 0; i < len(p); i++ {
			if p[i] < '0' || p[i] > '9' {
				return nil, errors.New("fab: --hub-port needs a TCP port from 1 to 65535")
			}
		}
		n, err := strconv.Atoi(p)
		if err != nil || n < 1 || n > 65535 {
			return nil, errors.New("fab: --hub-port needs a TCP port from 1 to 65535")
		}
		if !seen[n] {
			seen[n] = true
			ports = append(ports, n)
		}
	}
	slices.Sort(ports)
	return ports, nil
}
