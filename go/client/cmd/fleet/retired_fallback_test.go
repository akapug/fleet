package main

import (
	"encoding/json"
	"github.com/akapug/fleet/client/internal/testdir"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

var retiredFallbackNotYet = []string{
	"fab approval-eval",
	"fab configs",
	"fab forge-records",
	"fab owed-push",
	"fab problem",
	"fab reassign",
	"fab rogue",
	"fab scratch restore",
	"fab work archive-refs",
	"fab work carry-authority",
	"fab work checkout-watch",
	"fab work clone-guard",
	"fab work correct-task",
	"fab work guard-template",
	"fab work handoff",
	"fab work map",
	"fab work propose",
	"fab work reassign",
	"fab work restore-shared",
	"fleet attribute",
	"fleet box-weight",
	"fleet burn calibrate",
	"fleet burn certify-local",
	"fleet burn declare",
	"fleet burn horizon anthropic",
	"fleet burn reset-seen",
	"fleet burn spend",
	"fleet cell",
	"fleet chat ask",
	"fleet chat claim",
	"fleet chat delegation-stop",
	"fleet chat deliver",
	"fleet chat fold-dupes",
	"fleet chat history",
	"fleet chat node",
	"fleet chat receipts",
	"fleet chat release",
	"fleet chat seat",
	"fleet chat stop-guard",
	"fleet chat transport ack",
	"fleet classify",
	"fleet coach",
	"fleet configs",
	"fleet console-rollup",
	"fleet corpus",
	"fleet cred",
	"fleet delegate",
	"fleet deps",
	"fleet evolve",
	"fleet goalloop",
	"fleet hold",
	"fleet homes",
	"fleet human",
	"fleet lineage",
	"fleet mcp",
	"fleet mcpd",
	"fleet mentor",
	"fleet nouncensus",
	"fleet office",
	"fleet ownership",
	"fleet pageparity",
	"fleet pi",
	"fleet pile",
	"fleet premise-check",
	"fleet projections",
	"fleet projects gate",
	"fleet promote",
	"fleet proxy-fork-watch",
	"fleet proxy-usage",
	"fleet punt",
	"fleet rearm",
	"fleet record",
	"fleet record install",
	"fleet refcensus",
	"fleet rehome",
	"fleet relevance",
	"fleet replay",
	"fleet roots",
	"fleet route",
	"fleet saguide",
	"fleet sessions resume-brief",
	"fleet swap",
	"fleet sweep",
	"fleet tidy",
	"fleet todos",
	"fleet toolsignal",
	"fleet velocity",
	"fleet w0",
	"fleet watchdog",
	"fleet weather",
	"fleet wiring",
}

var retiredFallbackRouted = []string{
	"fleet sessions resume",
	"fleet team",
}

func TestRetiredFallback93(t *testing.T) {
	if len(retiredFallbackNotYet)+len(retiredFallbackRouted) != 93 {
		t.Fatalf("fallback tooth must cover exactly 93 spellings, got %d",
			len(retiredFallbackNotYet)+len(retiredFallbackRouted))
	}
	// One spelling, one answer: a spelling in both lists is two declarations, and the not_yet row always answers first.
	listed := map[string]bool{}
	for _, spelling := range retiredFallbackNotYet {
		listed[spelling] = true
	}
	for _, spelling := range retiredFallbackRouted {
		if listed[spelling] {
			t.Errorf("spelling is both not-yet and live-routed: %s", spelling)
		}
	}
	client := buildClient(t)
	root := testdir.Dir(t)
	raw, err := os.ReadFile(filepath.Join(root, routesFile))
	if err != nil {
		t.Fatal(err)
	}
	var doc map[string]any
	if err := json.Unmarshal(raw, &doc); err != nil {
		t.Fatal(err)
	}
	_, entry := plantPair(t, client, doc)
	// Dispatch by the actual shipped projection, as the release carries it.
	projection, err := os.ReadFile(filepath.Join(root, routesProjection))
	if err != nil {
		t.Fatal(err)
	}
	release := filepath.Dir(filepath.Dir(entry))
	if err := os.WriteFile(filepath.Join(release, routesProjection), projection, 0o644); err != nil {
		t.Fatal(err)
	}
	home := t.TempDir()
	for _, spelling := range retiredFallbackNotYet {
		words := strings.Fields(spelling)
		program := filepath.Join(filepath.Dir(entry), words[0])
		out, stderr, code := runEntry(t, home, program, nil, words[1:]...)
		// By the spelling itself: a declined child answered under its parent's name ("fleet burn: retired")
		// tells the caller a served verb is missing.
		if code != exitRetired || !strings.Contains(stderr, spelling+": retired") || out != "" {
			t.Errorf("old spelling lost its retired notice: %s: code=%d out=%q err=%q",
				spelling, code, out, stderr)
		}
	}
	for _, spelling := range retiredFallbackRouted {
		words := strings.Fields(spelling)
		program := filepath.Join(filepath.Dir(entry), words[0])
		out, stderr, code := runEntry(t, home, program, nil, words[1:]...)
		if strings.Contains(stderr, "not in fleet 0.1 yet") || strings.Contains(out, "not in fleet 0.1 yet") ||
			strings.Contains(stderr, ": retired") || strings.Contains(out, ": retired") {
			t.Errorf("live routed spelling shadowed by retired notice: %s: code=%d out=%q err=%q",
				spelling, code, out, stderr)
		}
	}
}
