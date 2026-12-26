package fabd

import (
	"encoding/json"
	"os"
	"path/filepath"
	"strings"

	"github.com/akapug/fleet/client/internal/envhome"
)

func LandingProject(project string) bool {
	if project == "" {
		return false
	}
	dir, err := envhome.GlobalDir()
	if err != nil {
		return false
	}
	raw, err := os.ReadFile(filepath.Join(dir, "settings.json"))
	if err != nil {
		return false
	}
	var doc map[string]any
	if json.Unmarshal(raw, &doc) != nil {
		return false
	}
	names := func(key string, row bool) bool {
		list, _ := doc[key].([]any)
		for _, v := range list {
			word, _ := v.(string)
			if row {
				if name, _, ok := strings.Cut(word, "="); ok && strings.TrimSpace(name) == project {
					return true
				}
				continue
			}
			if strings.TrimSpace(word) == project {
				return true
			}
		}
		return false
	}
	return names("land.next.on", false) && names("land.next.projects", true)
}
