package main

import (
	"encoding/json"
	"go/ast"
	"go/parser"
	"go/token"
	"os"
	"path/filepath"
	"slices"
	"strconv"
	"strings"
	"testing"
)

type verbFlagTable struct {
	WholeVerbFabclient bool     `json:"whole_verb_fabclient"`
	Both               []string `json:"both"`
	FabclientRouted    []string `json:"fabclient_routed"`
}

func isLongFlag(s string) bool {
	return len(s) > 2 && strings.HasPrefix(s, "--") && s != "--help" && !strings.HasPrefix(s, "---")
}

func strLit(e ast.Expr) (string, bool) {
	lit, ok := e.(*ast.BasicLit)
	if !ok || lit.Kind != token.STRING {
		return "", false
	}
	s, err := strconv.Unquote(lit.Value)
	return s, err == nil
}

func TestBothFabClientsShareOneFlagTable(t *testing.T) {
	client, err := filepath.Abs(filepath.Join("..", ".."))
	if err != nil {
		t.Fatal(err)
	}
	var doc struct {
		Verbs map[string]verbFlagTable `json:"verbs"`
	}
	rawTable, err := os.ReadFile(filepath.Join(client, "cmd", "fabclient", "fabflags.json"))
	if err != nil {
		t.Fatalf("read fabflags.json: %v", err)
	}
	if err := json.Unmarshal(rawTable, &doc); err != nil {
		t.Fatalf("parse fabflags.json: %v", err)
	}

	fabcDir := filepath.Join(client, "cmd", "fabc")
	fleetDir := filepath.Join(client, "cmd", "fleet")
	fcDir := filepath.Join(client, "cmd", "fabclient")

	ccBytes, err := os.ReadFile(filepath.Join(fleetDir, "computeclient.go"))
	if err != nil {
		t.Fatal(err)
	}
	if strings.Contains(string(ccBytes), "slices.Contains(pythonComputeWords, word)") {
		t.Errorf("cmd/fleet/computeclient.go matches pythonComputeWords against raw word instead of flag name")
	}

	parseFile := func(path string) *ast.File {
		f, err := parser.ParseFile(token.NewFileSet(), path, nil, 0)
		if err != nil {
			t.Fatalf("parse %s: %v", path, err)
		}
		return f
	}
	flagFns := map[string]bool{"take": true, "takeAll": true, "flag": true, "takeFlag": true, "hasFlag": true, "takeFlagValues": true, "takeAllFlags": true}
	flagsOf := func(path string, funcs ...string) map[string]bool {
		want, out := map[string]bool{}, map[string]bool{}
		for _, fn := range funcs {
			want[fn] = true
		}
		for _, decl := range parseFile(path).Decls {
			fd, ok := decl.(*ast.FuncDecl)
			if !ok || !want[fd.Name.Name] || fd.Body == nil {
				continue
			}
			ast.Inspect(fd.Body, func(n ast.Node) bool {
				switch x := n.(type) {
				case *ast.CallExpr:
					var nm string
					if id, ok := x.Fun.(*ast.Ident); ok {
						nm = id.Name
					} else if sel, ok := x.Fun.(*ast.SelectorExpr); ok {
						nm = sel.Sel.Name
					}
					if flagFns[nm] {
						for _, arg := range x.Args {
							if s, ok := strLit(arg); ok && isLongFlag(s) {
								out[s] = true
							}
						}
					}
				case *ast.CaseClause:
					for _, e := range x.List {
						if s, ok := strLit(e); ok && isLongFlag(s) {
							out[s] = true
						}
					}
				case *ast.BinaryExpr:
					if x.Op == token.EQL || x.Op == token.NEQ {
						for _, e := range []ast.Expr{x.X, x.Y} {
							if s, ok := strLit(e); ok && isLongFlag(s) {
								out[s] = true
							}
						}
					}
				case *ast.KeyValueExpr:
					if s, ok := strLit(x.Key); ok && isLongFlag(s) {
						out[s] = true
					}
				case *ast.RangeStmt:
					if cl, ok := x.X.(*ast.CompositeLit); ok {
						for _, elt := range cl.Elts {
							if s, ok := strLit(elt); ok && isLongFlag(s) {
								out[s] = true
							}
						}
					}
				}
				return true
			})
		}
		return out
	}
	merge := func(ms ...map[string]bool) map[string]bool {
		out := map[string]bool{}
		for _, m := range ms {
			for k := range m {
				out[k] = true
			}
		}
		return out
	}
	diff := func(a, b map[string]bool) []string {
		var d []string
		for k := range a {
			if !b[k] {
				d = append(d, k)
			}
		}
		slices.Sort(d)
		return d
	}
	sliceVars := func(path string) map[string]map[string]bool {
		res := map[string]map[string]bool{}
		for _, decl := range parseFile(path).Decls {
			gd, ok := decl.(*ast.GenDecl)
			if !ok || gd.Tok != token.VAR {
				continue
			}
			for _, sp := range gd.Specs {
				vs, ok := sp.(*ast.ValueSpec)
				if !ok {
					continue
				}
				for i, id := range vs.Names {
					if i >= len(vs.Values) {
						continue
					}
					if cl, ok := vs.Values[i].(*ast.CompositeLit); ok {
						m := map[string]bool{}
						for _, elt := range cl.Elts {
							if s, ok := strLit(elt); ok {
								m[s] = true
							}
						}
						res[id.Name] = m
					}
				}
			}
		}
		return res
	}

	fabcFlags := map[string]map[string]bool{
		"test":      flagsOf(filepath.Join(fabcDir, "main.go"), "cmdTestObserved"),
		"job":       flagsOf(filepath.Join(fabcDir, "main.go"), "cmdJobWaiting", "resizeFields", "dropNoopJSON"),
		"status":    flagsOf(filepath.Join(fabcDir, "read.go"), "cmdStatus"),
		"capacity":  flagsOf(filepath.Join(fabcDir, "read.go"), "cmdCapacity"),
		"nodes":     flagsOf(filepath.Join(fabcDir, "oldforms.go"), "cmdNodes", "listNodes"),
		"whoami":    flagsOf(filepath.Join(fabcDir, "nodes.go"), "nodeBinding"),
		"tail":      flagsOf(filepath.Join(fabcDir, "read.go"), "cmdTail"),
		"kill":      flagsOf(filepath.Join(fabcDir, "oldforms.go"), "cmdOldForm"),
		"artifacts": flagsOf(filepath.Join(fabcDir, "oldforms.go"), "cmdOldForm"),
		"agreement": flagsOf(filepath.Join(fabcDir, "land.go"), "cmdAgreement"),
	}
	for _, moved := range []string{"--min-core-speed", "--isolated-limits", "--fab-source-repo", "--fab-source-commit", "--fab-source-tree"} {
		delete(fabcFlags["test"], moved)
	}
	fcFlags := map[string]map[string]bool{
		"test":      merge(flagsOf(filepath.Join(fcDir, "main.go"), "cmdTestRouted"), flagsOf(filepath.Join(fcDir, "replay.go"), "take")),
		"job":       flagsOf(filepath.Join(fcDir, "main.go"), "cmdJob"),
		"status":    flagsOf(filepath.Join(fcDir, "status.go"), "cmdStatus"),
		"capacity":  flagsOf(filepath.Join(fcDir, "capacity.go"), "cmdCapacity"),
		"nodes":     flagsOf(filepath.Join(fcDir, "main.go"), "cmdNodes"),
		"whoami":    flagsOf(filepath.Join(fcDir, "main.go"), "cmdWhoami"),
		"tail":      flagsOf(filepath.Join(fcDir, "main.go"), "cmdTail"),
		"kill":      flagsOf(filepath.Join(fcDir, "maint.go"), "cmdOldJobForm"),
		"artifacts": flagsOf(filepath.Join(fcDir, "maint.go"), "cmdOldJobForm"),
		"agreement": flagsOf(filepath.Join(fcDir, "agreement.go"), "cmdAgreement"),
		"maint":     merge(flagsOf(filepath.Join(fcDir, "maint.go"), "cmdMaint", "cmdMaintAction", "cmdMaintReboot"), flagsOf(filepath.Join(fcDir, "book.go"), "nodeBinding")),
		"gc":        merge(flagsOf(filepath.Join(fcDir, "maint.go"), "cmdGC"), flagsOf(filepath.Join(fcDir, "book.go"), "nodeBinding")),
		"book":      flagsOf(filepath.Join(fcDir, "book.go"), "cmdBook", "bookSet", "bookList", "bookEnded", "whichBooking", "nodeBinding"),
	}
	for _, noise := range []string{"--end-of-options", "--porcelain", "--verify", "--untracked-files=normal", "--all", "--show-toplevel", "--show-prefix"} {
		for _, m := range fabcFlags {
			delete(m, noise)
		}
		for _, m := range fcFlags {
			delete(m, noise)
		}
	}

	ccVars := sliceVars(filepath.Join(fleetDir, "computeclient.go"))
	// Locate the compute-router file beside computeclient.go without naming migration labels in this file.
	routerEntries, err := os.ReadDir(fleetDir)
	if err != nil {
		t.Fatal(err)
	}
	var routerPath string
	for _, ent := range routerEntries {
		if strings.HasSuffix(ent.Name(), "compute.go") && ent.Name() != "computeclient.go" {
			routerPath = filepath.Join(fleetDir, ent.Name())
			break
		}
	}
	if routerPath == "" {
		t.Fatal("could not locate compute router beside computeclient.go")
	}
	rVars := sliceVars(routerPath)
	notRouted := map[string]bool{"kill": true, "artifacts": true, "status": true}
	bySuffix := func(suffix string) map[string]bool {
		out := map[string]bool{}
		for k, v := range rVars {
			if strings.HasSuffix(k, suffix) {
				for fl := range v {
					out[fl] = true
				}
			}
		}
		return out
	}
	jobListRoutedWhole := false
	for _, decl := range parseFile(routerPath).Decls {
		fd, ok := decl.(*ast.FuncDecl)
		if !ok || !strings.HasSuffix(fd.Name.Name, "ComputeFlagsMatch") || fd.Body == nil {
			continue
		}
		ast.Inspect(fd.Body, func(n ast.Node) bool {
			cc, ok := n.(*ast.CaseClause)
			if !ok {
				return true
			}
			for _, e := range cc.List {
				if s, ok := strLit(e); ok && s == "list" && len(cc.Body) == 1 {
					if ret, ok := cc.Body[0].(*ast.ReturnStmt); ok && len(ret.Results) == 1 {
						if id, ok := ret.Results[0].(*ast.Ident); ok && id.Name == "true" {
							jobListRoutedWhole = true
						}
					}
				}
			}
			return true
		})
	}
	jobListFlags := map[string]bool{}
	if jobListRoutedWhole {
		for _, fl := range []string{"--before", "--compact", "--failed", "--lane", "--lines", "--limit", "--mine", "--running", "--seat", "--submitted-by", "--tree", "--waiting"} {
			jobListFlags[fl] = true
		}
	}
	routed := map[string]map[string]bool{
		"test":      merge(ccVars["nativeComputeOptions"], ccVars["pythonComputeWords"], bySuffix("DispatchFlags")),
		"job":       merge(jobListFlags, rVars["logFollowFlags"]),
		"agreement": bySuffix("AgreementFlags"),
		"whoami":    map[string]bool{"--json": true},
	}

	for verb, spec := range doc.Verbs {
		c1, c2, r := fabcFlags[verb], fcFlags[verb], routed[verb]
		if miss := diff(c1, c2); len(miss) > 0 && !notRouted[verb] {
			t.Errorf("verb %q: cmd/fabc accepts flags missing from go/client/cmd/fabclient: %v", verb, miss)
		}
		if !spec.WholeVerbFabclient && !notRouted[verb] {
			var unrouted []string
			for _, fl := range diff(c2, c1) {
				if !r[fl] {
					unrouted = append(unrouted, fl)
				}
			}
			if len(unrouted) > 0 {
				t.Errorf("verb %q: go/client/cmd/fabclient flags unknown to cmd/fabc and NOT routed by cmd/fleet: %v", verb, unrouted)
			}
		}
		var unhandled []string
		for fl := range r {
			if isLongFlag(fl) && !c2[fl] {
				unhandled = append(unhandled, fl)
			}
		}
		slices.Sort(unhandled)
		if len(unhandled) > 0 {
			t.Errorf("verb %q: cmd/fleet routes flags to bin/fabclient that go/client/cmd/fabclient does not parse: %v", verb, unhandled)
		}
		wantBoth := map[string]bool{}
		for _, s := range spec.Both {
			wantBoth[s] = true
		}
		wantAll := merge(wantBoth)
		for _, s := range spec.FabclientRouted {
			wantAll[s] = true
		}
		if d := diff(c1, wantBoth); len(d) > 0 && !notRouted[verb] {
			t.Errorf("verb %q: cmd/fabc flags absent from fabflags.json both: %v", verb, d)
		}
		if d := diff(wantBoth, c1); len(d) > 0 {
			t.Errorf("verb %q: fabflags.json both lists flags absent from cmd/fabc: %v", verb, d)
		}
		if d := diff(c2, wantAll); len(d) > 0 {
			t.Errorf("verb %q: go/client/cmd/fabclient flags absent from fabflags.json: %v", verb, d)
		}
		if d := diff(wantAll, c2); len(d) > 0 {
			t.Errorf("verb %q: fabflags.json lists flags absent from go/client/cmd/fabclient: %v", verb, d)
		}
	}

	subverbs := func(path, fnName string) map[string]bool {
		out := map[string]bool{}
		for _, decl := range parseFile(path).Decls {
			fd, ok := decl.(*ast.FuncDecl)
			if !ok || fd.Name.Name != fnName || fd.Body == nil {
				continue
			}
			ast.Inspect(fd.Body, func(n ast.Node) bool {
				if cc, ok := n.(*ast.CaseClause); ok {
					for _, e := range cc.List {
						if s, ok := strLit(e); ok && !strings.HasPrefix(s, "-") {
							out[s] = true
						}
					}
				}
				return true
			})
		}
		return out
	}
	fabcJobVerbs := subverbs(filepath.Join(fabcDir, "main.go"), "cmdJobWaiting")
	fabcJobVerbs["kill"] = true
	fcJobVerbs := subverbs(filepath.Join(fcDir, "main.go"), "cmdJob")
	if miss := diff(fabcJobVerbs, fcJobVerbs); len(miss) > 0 {
		t.Errorf("verb \"job\": cmd/fabc sub-verbs missing from go/client/cmd/fabclient: %v", miss)
	}

	helpBytes, err := os.ReadFile(filepath.Join(fabcDir, "nodes.go"))
	if err != nil {
		t.Fatalf("read cmd/fabc/nodes.go: %v", err)
	}
	help := string(helpBytes)
	for _, fl := range doc.Verbs["test"].Both {
		if isLongFlag(fl) && !strings.Contains(help, fl) {
			t.Errorf("verb \"test\": fabflags.json both lists %s, which the job-flags help never names", fl)
		}
	}
}
