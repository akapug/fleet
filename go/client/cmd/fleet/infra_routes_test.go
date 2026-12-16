package main

import "testing"

func TestExplicitInfrastructureFlagRoute(t *testing.T) {
	table := routeTable{Routes: map[string]string{
		"fab release":                         routeNew,
		"fab release nightly run":             routeNew,
		"fab work peek":                       routeNew,
		"fab release nightly status":          routeNew,
		"fab release nightly --install-timer": routeNew,
		"fab scratch evicted":                 routeNew,
	}, NotYet: map[string]notYetRow{"fab work": {}, "fab scratch": {}}}
	for _, tc := range []struct {
		args  []string
		verb  string
		route string
	}{
		{[]string{"release", "nightly", "--install-timer", "--host", "fixture"}, "fab release nightly --install-timer", routeNew},
		{[]string{"release", "nightly", "run", "--timer"}, "fab release nightly run", routeNew},
		{[]string{"release", "nightly", "--repo", "fixture"}, "fab release", routeNew},
		{[]string{"release", "nightly", "--public", "/fixture/public.git", "--gh-repo", "fixture/product"}, "fab release", routeNew},
		{[]string{"release", "unknown"}, "fab release", routeNew},
		{[]string{"work", "peek", "HEAD"}, "fab work peek", routeNew},
		{[]string{"work", "peek", "--drop", "HEAD", "--seat", "fixture"}, "fab work peek", routeNew},
		{[]string{"work", "claim", "fixture"}, "fab work", routeNotYet},
		{[]string{"release", "nightly", "status", "--repo", "fixture"}, "fab release nightly status", routeNew},
		{[]string{"scratch", "evicted", "--session", "fixture", "--json"}, "fab scratch evicted", routeNew},
		{[]string{"scratch", "gc", "--apply"}, "fab scratch", routeNotYet},
	} {
		verb, route := table.route("fab", tc.args)
		if verb != tc.verb || route != tc.route {
			t.Errorf("%v: got %q/%q, want %q/%q", tc.args, verb, route, tc.verb, tc.route)
		}
	}
}
