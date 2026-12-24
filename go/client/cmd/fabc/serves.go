package main

import (
	"errors"
	"os"
	"strings"
)

func servesWords(words []string, repoDir, ref string) (map[string]any, error) {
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
	for name, value := range caller() {
		if _, named := out[name]; !named {
			out[name] = value
		}
	}
	if _, named := out["lane"]; !named {
		if lane, _ := submitLane(repoDir, ref); lane != "" {
			out["lane"] = lane
		}
	}
	if len(out) == 0 {
		return nil, nil
	}
	return out, nil
}

func caller() map[string]any {
	out := map[string]any{}
	for name, env := range map[string]string{"seat": "FLEET_CHAT_NAME", "session": "CLAUDE_CODE_SESSION_ID"} {
		if value := os.Getenv(env); value != "" {
			out[name] = value
		}
	}
	return out
}

func cancelFields(project, job, key, reason string) map[string]any {
	fields := map[string]any{"project": project, "job": job, "key": key}
	if by := caller(); len(by) > 0 {
		fields["by"] = by
	}
	if reason != "" {
		fields["reason"] = reason
	}
	return fields
}
