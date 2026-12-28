package fabd

import (
	"testing"

	"github.com/akapug/fleet/client/internal/fabdtest"
	"github.com/akapug/fleet/client/internal/proto"
)

// A submit's placement.quiet (`fab test --quiet-node`) reaches only a fabd whose hello names PlacementQuiet: an older fabd
// refuses an unknown placement field, so a client released before its fabd would refuse every rung and keeper job.
func TestQuietPlacementReachesOnlyAFabdNamingTheFeature(t *testing.T) {
	for _, tc := range []struct {
		name     string
		features []string
		want     bool
	}{
		{"old fabd", nil, false},
		{"new fabd", []string{PlacementQuiet}, true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			s := fabdtest.New(t, func(op string, fields map[string]any) map[string]any {
				return map[string]any{"ok": true}
			})
			s.Features = tc.features
			placement := map[string]any{"quiet": true, "host": "n1"}
			request := proto.Request{Op: "job.submit", Fields: map[string]any{"placement": placement}}
			if _, err := Call(testBinding(t, s), request, "", 0); err != nil {
				t.Fatal(err)
			}
			seen := s.Seen()
			got, _ := seen[len(seen)-1].Fields["placement"].(map[string]any)
			if _, sent := got["quiet"]; sent != tc.want || got["host"] != "n1" {
				t.Fatalf("placement sent %v, want quiet sent=%v beside its host", got, tc.want)
			}
			if placement["quiet"] != true {
				t.Fatalf("the caller's placement changed: %v", placement)
			}
		})
	}
}

func TestOldFabdKeepsSpeedFloorWithoutItsSource(t *testing.T) {
	placement := map[string]any{"min_core_speed_milli": 500, "min_core_speed_source": "project"}
	req := proto.Request{Op: "job.submit", Fields: map[string]any{"placement": placement}}
	got := fitted(req, map[string]any{"features": []any{PlacementQuiet}}).Fields["placement"].(map[string]any)
	if _, sent := got["min_core_speed_source"]; sent || got["min_core_speed_milli"] != 500 || placement["min_core_speed_source"] != "project" {
		t.Fatalf("old fabd got %v; original placement now %v", got, placement)
	}
}

func TestExpectSpeedsReachOnlyAFabdNamingTheFeature(t *testing.T) {
	for _, tc := range []struct {
		name     string
		features []string
		want     bool
	}{
		{"old fabd", []string{PlacementQuiet}, false},
		{"new fabd", []string{PlacementQuiet, ExpectSpeeds}, true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			s := fabdtest.New(t, func(op string, fields map[string]any) map[string]any {
				expect, _ := fields["expect"].(map[string]any)
				for key := range expect {
					if key != "wall_s" && key != "replace_x_milli" && !(tc.want && key == "speeds_milli") {
						return map[string]any{"ok": false, "error": "INVALID", "detail": "expect must be {wall_s, replace_x_milli}"}
					}
				}
				return map[string]any{"ok": true, "job_id": "job_part"}
			})
			s.Features = tc.features
			expect := map[string]any{"wall_s": 12, "replace_x_milli": 2000, "speeds_milli": map[string]any{"node-d": 180}}
			request := proto.Request{Op: "job.submit", Fields: map[string]any{"expect": expect}}
			if _, err := Call(testBinding(t, s), request, "", 0); err != nil {
				t.Fatalf("the part was not accepted: %v", err)
			}
			seen := s.Seen()
			got, _ := seen[len(seen)-1].Fields["expect"].(map[string]any)
			if _, sent := got["speeds_milli"]; sent != tc.want || got["wall_s"] != float64(12) || got["replace_x_milli"] != float64(2000) {
				t.Fatalf("expect sent %v, want speeds_milli sent=%v beside its wall", got, tc.want)
			}
			if _, kept := expect["speeds_milli"]; !kept {
				t.Fatalf("the caller's expect changed: %v", expect)
			}
		})
	}
}
