package main

// Job 25b fallback: the 93 old no-owner spellings measured through the built
// front on compose ac0dff31e4 (fab job_ef2ee50cecc815b074414883). 84 answer a
// "not in fleet 0.1 yet" notice; 9 still route to live fleetd-served domains
// (burn, projects gate, sessions resume*) whose handlers decline them (NotMoved),
// so all 93 answer the notice by name (retiredFallbackRouted says why). Source list: journal/2026-11-15-pr7-removals-no-owner-verbs-93.json.
import (
	"encoding/json"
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
	"fleet sessions resume",
	"fleet sessions resume-brief",
	"fleet swap",
	"fleet sweep",
	"fleet team",
	"fleet tidy",
	"fleet todos",
	"fleet toolsignal",
	"fleet velocity",
	"fleet w0",
	"fleet watchdog",
	"fleet weather",
	"fleet wiring",
}

// retiredFallbackRouted is every spelling of the 93 that a live fleetd serves. None does: the nine job 25b read as
// routed (burn calibrate|certify-local|declare|horizon anthropic|reset-seen|spend, projects gate, sessions
// resume|resume-brief) were measured on a table the rescue rollup c9906ff9e3 had stripped of their not_yet rows,
// with no seat key, so the front stopped at "no seat key". With a key, fleetd raises NotMoved for each
// (fleetd/burnverbs.py KEPT_OLD, fleetd/projectverbs.py KEPT_OLD, fleetd/sessions/verbs.py sessions_verb) and the
// front answered "fleet burn: not in fleet 0.1 yet", naming the parent verb, which is served. Their rows answer
// by the spelling. A spelling moves here only when its handler serves it, and then its not_yet row goes
// (tests/test_the_cut.py test_a_spelling_in_the_fronts_fallback_lists_has_one_answer).
var retiredFallbackRouted = []string{}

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
	root := filepath.Join("..", "..", "..")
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
