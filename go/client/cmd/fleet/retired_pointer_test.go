package main

// The exact population is the not_yet rows classified CORE or LONGTAIL in
// journal/2026-11-15-path-usage-census.md (one CORE, 34 LONGTAIL), not every
// historic not_yet row. Line numbers below bind this frozen census, whose
// source table is ebdcc3352345:routes.json. Unknown successors are deliberate:
// docs/old-verbs.md records demand, not equivalence to a newer command.
import (
	"encoding/json"
	"os"
	"os/exec"
	"path/filepath"
	"strconv"
	"strings"
	"testing"
)

var censusRetired35 = map[string]int{
	"fab task": 70, "fleet chat argv-guard": 115, "fleet chat status": 128,
	"fleet chat catchup": 130, "fleet identity": 171, "fleet seam-receipt": 172,
	"fleet web": 179, "fab lr": 184, "fleet reviewers": 209,
	"fleet drain": 216, "fleet records": 218, "fab records": 224, "fleet env": 229,
	"fleet feature": 231, "fleet pressure-watch": 238, "fleet ready": 239,
	"fab board": 244, "fab scratch": 246, "fab work guard-census": 249,
	"fleet brief": 252, "fleet chat react": 254, "fleet chat room": 256,
	"fleet codex": 260, "fleet console-lite": 263, "fleet constraint": 264,
	"fleet drift": 265, "fleet health": 267, "fleet premise": 271,
	"fleet reboot": 274, "fleet remote": 275, "fleet router": 276,
	"fleet strand": 284, "fleet sync": 286, "fleet worktree": 289,
}

const unavailableSuccessor = "no known successor in this release; legacy behavior remains unavailable"

// These are pointers, never redirects or claims of full legacy parity.
// Evidence: routes.json domains.task.reads, domains.fab-scratch-small,
// domains.codex.bare, and commandhelp/corrections.json's reviewers entry.
var censusSuccessors = map[string]string{
	"fab task":        "use `fab task list` for native task reads; the bare legacy group remains unavailable",
	"fab scratch":     "use `fab scratch small` for small scratch allocation; the bare legacy group remains unavailable",
	"fleet codex":     "use `fleet codex list` for the native list; the bare legacy group remains unavailable",
	"fleet reviewers": "use `fleet chat seats --for TIP` to select a reviewer",
}

func TestRetired35FrontPointers(t *testing.T) {
	if len(censusRetired35) != 34 {
		t.Fatal("the retired-route census tooth must exercise exactly 34 spellings")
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
	release := filepath.Dir(filepath.Dir(entry))
	// Unlike the generic fixture, dispatch by the actual shipped projection.
	projection, err := os.ReadFile(filepath.Join(root, routesProjection))
	if err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(release, routesProjection), projection, 0o644); err != nil {
		t.Fatal(err)
	}
	// No resident or real account exists. The older release is only a tripwire.
	home := t.TempDir()
	for spelling, line := range censusRetired35 {
		t.Run(spelling, func(t *testing.T) {
			want := censusSuccessors[spelling]
			if want == "" {
				want = unavailableSuccessor
			}
			if ny, ok := doc["not_yet"].(map[string]any); ok && len(ny) != 0 {
				t.Fatalf("routes.json still has %d not_yet rows; expected 0", len(ny))
			}
			rows, ok := doc["retired"].(map[string]any)
			if !ok {
				t.Fatal("retired-route pointer missing: no retired table")
			}
			row, ok := rows[spelling].(map[string]any)
			if !ok {
				t.Fatalf("retired-route pointer missing: %s (census line %d)", spelling, line)
			}
			if source, _ := row["provenance"].(string); !strings.Contains(source, "2026-11-15-path-usage-census.md:"+strconv.Itoa(line)+";") {
				t.Fatalf("retired-route census provenance missing: %s: %v", spelling, row)
			}
			words := strings.Fields(spelling)
			program := filepath.Join(filepath.Dir(entry), words[0])
			for _, suffix := range [][]string{nil, {"--help"}, {"-h"}, {"--", "--help"}, {"--apply"}} {
				name := strings.Join(suffix, " ")
				if name == "" {
					name = "bare"
				}
				t.Run(name, func(t *testing.T) {
					args := append(append([]string{}, words[1:]...), suffix...)
					out, stderr, code := runEntry(t, home, program, nil, args...)
					if ranTripwire(out, code) {
						t.Fatalf("retired-route gen1 fallback: %s %v", spelling, suffix)
					}
					text := stderr
					wantCode := 2
					if asksHelp(args) {
						text, wantCode = out, 0
					}
					if code != wantCode || !strings.Contains(text, retiredLine(spelling)+"; "+want) {
						t.Fatalf("retired-route pointer missing: %s %v: code=%d out=%q err=%q; want %q", spelling, suffix, code, out, stderr, want)
					}
					if !asksHelp(args) && out != "" || asksHelp(args) && strings.Contains(stderr, "no seat key") {
						t.Fatalf("retired-route pointer executed a handler: %s: %q %q", spelling, out, stderr)
					}
				})
			}
		})
	}
}

func TestRetired35DoesNotHideServedChildren(t *testing.T) {
	table := shippedTable(t)
	for _, spelling := range []string{"fab task list", "fab task show", "fab scratch small", "fleet codex list", "fleet chat seats"} {
		words := strings.Fields(spelling)
		verb, route := table.route(words[0], words[1:])
		if verb != spelling || route != routeNew || table.door(words[0], verb, route, words[1:]) != doorServe {
			t.Fatalf("pointer hid served child: %s -> %q %q", spelling, verb, route)
		}
	}
	children := 0
	for spelling := range table.Routes {
		for parent := range censusRetired35 {
			if !strings.HasPrefix(spelling, parent+" ") {
				continue
			}
			words := strings.Fields(spelling)
			verb, route := table.route(words[0], words[1:])
			if verb != spelling || route != routeNew {
				t.Fatalf("pointer hid an existing declared child: %s -> %q %q", spelling, verb, route)
			}
			children++
		}
	}
	if children == 0 {
		t.Fatal("no direct importer children were checked")
	}
	t.Logf("checked %d existing declared children", children)
	// The served-check must reject a fake implementation, not let a retired
	// row legitimize reviving a retired command as routes:new.
	table.Routes["fleet seam-receipt"] = routeNew
	if bad := strings.Join(table.unserved(t.TempDir()), "\n"); !strings.Contains(bad, "fleet seam-receipt (routes new and is retired)") {
		t.Fatalf("served-check accepted a revived retired command: %s", bad)
	}
}

func TestRetired35PointerTargetsHaveRealLocalHelp(t *testing.T) {
	client := buildClient(t)
	table := shippedTable(t)
	doc := map[string]any{"routes": table.Routes, "domains": table.Domains, "services": table.Services, "not_yet": table.NotYet, "retired": table.Retired}
	_, entry := plantPair(t, client, doc)
	release := filepath.Dir(filepath.Dir(entry))
	// Build the actual bundled parser too: a source route label is not proof
	// that the fab pointers have a working front path. Help accesses no account,
	// scratch allocation, resident socket or real engineering state.
	build := exec.Command("go", "build", "-o", filepath.Join(release, fabcBinary), "../fabc")
	build.Env = startEnv
	if out, err := build.CombinedOutput(); err != nil {
		t.Fatalf("build real fabc: %v\n%s", err, out)
	}
	for _, words := range [][]string{
		{"fleet", "chat", "seats", "--for", "TIP", "--help"},
		{"fleet", "codex", "list", "--help"},
		{"fab", "task", "list", "--help"},
		{"fab", "scratch", "small", "--help"},
	} {
		program := filepath.Join(filepath.Dir(entry), words[0])
		out, stderr, code := runEntry(t, t.TempDir(), program, nil, words[1:]...)
		if code != 0 || !strings.Contains(out, "usage:") || strings.Contains(out, "not in fleet 0.1 yet") || ranTripwire(out, code) {
			t.Fatalf("pointer target lacks real help: %v: code=%d out=%q err=%q", words, code, out, stderr)
		}
	}
	fab := filepath.Join(filepath.Dir(entry), "fab")
	for _, help := range []string{"--help", "-h", "help"} {
		out, stderr, code := runEntry(t, t.TempDir(), fab, nil, "task", help)
		if code != 0 || stderr != "" || !strings.Contains(out, censusSuccessors["fab task"]) || !strings.Contains(out, "usage: fab task") {
			t.Fatalf("native group help lost its pointer or useful usage: %s: %d %q %q", help, code, out, stderr)
		}
		out, stderr, code = runEntry(t, t.TempDir(), fab, nil, "task", "unknown", help)
		if code != 1 || out != "" || !strings.Contains(stderr, "unsupported") {
			t.Fatalf("parent pointer hid native unsupported-child refusal: %s: %d %q %q", help, code, out, stderr)
		}
	}
}
