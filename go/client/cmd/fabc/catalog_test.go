package main

import (
	"encoding/json"
	"strings"
	"testing"
)

func TestCatalogMovedChecks(t *testing.T) {
	for _, tc := range []struct {
		section, body string
		errors        int
	}{
		{"lane_suite", `{"required":true,"hosts":["node-a"],"status_poll_ms":1}`, 0},
		{"lane_suite", `{"required":1,"hosts":["../escape"],"status_poll_ms":0}`, 3},
		{"wip_cap", `{"floor":2,"hours":3,"window_hours":12,"stale_hours":24}`, 0},
		{"wip_cap", `{"floor":true,"hours":1.0,"window_hours":73,"unknown":1}`, 4},
		{"wip_cap", `null`, 1},
	} {
		decoder := json.NewDecoder(strings.NewReader(tc.body))
		decoder.UseNumber()
		var body any
		if err := decoder.Decode(&body); err != nil {
			t.Fatal(err)
		}
		if got := catalogErrors(tc.section, body); len(got) != tc.errors {
			t.Errorf("%s: %v", tc.body, got)
		}
	}
}
