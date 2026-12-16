package main

import (
	"errors"
	"os"
	"strings"
)

// servesWords is fabd/client.py serves_words (F8d, task/12590): the `serves` object a submit carries, the caller's own
// answer to "what does this job serve". `--serves NAME=VALUE` words come first and are the caller's exact claim
// (fabd/serves.py argv spells them for the trunk keeper and the push rung); then, for whatever it did not name, what this
// process already knows: the seat (FLEET_CHAT_NAME), the harness session (CLAUDE_CODE_SESSION_ID) and the lane branch the
// checkout is on (supersedeBranch). land_base and land_head are one pair and fold into serves.land. fabd/server.py _serves
// validates the names and values; nil when there is nothing to say. Rides outside the payload hash and kind, and an older
// fabd's UNKNOWN_FIELD drops it once (submitRetrying).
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
		if branch := supersedeBranch(repoDir); branch != "" {
			out["lane"] = branch
		}
	}
	if len(out) == 0 {
		return nil, nil
	}
	return out, nil
}
