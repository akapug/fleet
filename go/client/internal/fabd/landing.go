package fabd

import (
	"path/filepath"
	"strings"

	"github.com/akapug/fleet/client/internal/envhome"
	"github.com/akapug/fleet/client/internal/fabsettings"
)

func LandingProject(project string) bool {
	if project == "" {
		return false
	}
	home, err := envhome.FleetHome()
	if err != nil {
		return false
	}
	var doc map[string]any
	if readJSONFile(filepath.Join(home, routeGlobalDir, "settings.json"), &doc) != nil {
		return false
	}
	names := func(key string, row bool) bool {
		list, ok := doc[key].([]any)
		if !ok {
			if merged, isDelta := fabsettings.ResolveWordsDelta(nil, doc[key]); isDelta {
				list = merged
			}
		}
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
