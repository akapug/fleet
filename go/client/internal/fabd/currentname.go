package fabd

import (
	"encoding/json"
	"os"
	"slices"

	"github.com/akapug/fleet/client/internal/envhome"
)

func CurrentName(project string) string {
	path, err := envhome.AuthoredPath()
	if err != nil {
		return project
	}
	raw, err := os.ReadFile(path)
	var authored struct {
		Projects map[string]struct{ Aliases []string } `json:"projects"`
	}
	if err != nil || json.Unmarshal(raw, &authored) != nil {
		return project
	}
	for name, rec := range authored.Projects {
		if slices.Contains(rec.Aliases, project) {
			return name
		}
	}
	return project
}
