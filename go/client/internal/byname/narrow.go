package byname

import (
	"fmt"
	"path"
	"regexp"
	"slices"
	"strings"
)

var (
	pkgNameRe     = regexp.MustCompile(`(?m)^[ \t]*name[ \t]*=[ \t]*"([^"]+)"`)
	testAttrRe    = regexp.MustCompile(`#\[(?:[a-zA-Z0-9_:]+::)?test(?:\s*\([^)]*\))?\]`)
	docFenceRe    = regexp.MustCompile("(?m)^\\s*//[/!]\\s*```")
	macroTestRe   = regexp.MustCompile(`\b(?:rstest|proptest!|test_case|test_each_file|datatest_stable)\b`)
	macroRulesRe  = regexp.MustCompile(`\bmacro_rules!\s+[a-zA-Z0-9_]+`)
	shellUnsafeRe = regexp.MustCompile(`[;|&$` + "`" + `()<>\\"\n]`)
)

func libtestTakesValue(flag string) bool {
	switch flag {
	case "--skip", "--test-threads", "--format", "--color", "--logfile", "--report-time", "--shuffle-seed", "-Z":
		return true
	}
	return false
}

func isTargetSelector(flag string) bool {
	switch flag {
	case "--lib", "--test", "--tests", "--bin", "--bins", "--doc", "--all-targets", "--example", "--examples", "--bench", "--benches", "--no-run", "--workspace", "--all":
		return true
	}
	return false
}

// NarrowCargoTest rewrites a plain `cargo test -p CRATE NAME` command (with no --lib/--test/--bin/--doc) to add the
// single matching target flag when NAME is declared in exactly one target of CRATE and the crate uses no test-generating
// macros. In every other case it returns command unchanged and an empty note.
func NarrowCargoTest(repo, tip string, command []string) ([]string, string) {
	if repo == "" || tip == "" || len(command) == 0 {
		return command, ""
	}
	if len(command) == 3 && (command[0] == "sh" || command[0] == "bash") && command[1] == "-c" {
		return narrowShellCargoTest(repo, tip, command)
	}
	narrowed, note := narrowCargoArgv(repo, tip, command)
	if note == "" {
		return command, ""
	}
	return narrowed, note
}

func narrowShellCargoTest(repo, tip string, command []string) ([]string, string) {
	script := strings.TrimSpace(command[2])
	prefix, body := "", script
	if cdPart, rest, ok := strings.Cut(script, "&&"); ok {
		cdPart = strings.TrimSpace(cdPart)
		if !strings.HasPrefix(cdPart, "cd ") || shellUnsafeRe.MatchString(cdPart) {
			return command, ""
		}
		prefix = cdPart + " && "
		body = strings.TrimSpace(rest)
	}
	if shellUnsafeRe.MatchString(body) || strings.Contains(body, "'") {
		return command, ""
	}
	words := strings.Fields(body)
	narrowed, note := narrowCargoArgv(repo, tip, words)
	if note == "" {
		return command, ""
	}
	return []string{command[0], command[1], prefix + strings.Join(narrowed, " ")}, note
}

func narrowCargoArgv(repo, tip string, argv []string) ([]string, string) {
	if len(argv) < 4 || argv[0] != "cargo" || argv[1] != "test" {
		return argv, ""
	}
	var pkg string
	pkgEndIdx := -1
	var filters []string
	afterDash := false
	for i := 2; i < len(argv); i++ {
		w := argv[i]
		if !afterDash && w == "--" {
			afterDash = true
			continue
		}
		if !afterDash {
			name, val, joined := strings.Cut(w, "=")
			if isTargetSelector(name) {
				return argv, ""
			}
			if name == "-p" || name == "--package" {
				if pkg != "" {
					return argv, "" // multiple packages
				}
				if joined {
					pkg, pkgEndIdx = val, i+1
				} else if i+1 < len(argv) {
					i++
					pkg, pkgEndIdx = argv[i], i+1
				} else {
					return argv, ""
				}
				continue
			}
			if strings.HasPrefix(w, "-") {
				if !joined && cargoTakesValue(name) && i+1 < len(argv) {
					i++
				}
				continue
			}
			filters = append(filters, w)
			continue
		}
		// After `--`: libtest flags and filters.
		name, _, joined := strings.Cut(w, "=")
		if strings.HasPrefix(w, "-") {
			if !joined && libtestTakesValue(name) && i+1 < len(argv) {
				i++
			}
			continue
		}
		filters = append(filters, w)
	}
	if pkg == "" || len(filters) == 0 || pkgEndIdx < 0 {
		return argv, ""
	}

	t := &testTree{repo: repo, tip: tip, has: map[string]bool{}, bodies: map[string]string{}, crates: map[string]*crateTargets{}}
	t.files = t.git("ls-tree", "-r", "--name-only", tip)
	for _, f := range t.files {
		t.has[f] = true
	}

	crateDir := findCrateDir(t, pkg)
	if crateDir == "" || hasTestMacros(t, crateDir) {
		return argv, ""
	}

	targets := crateTargetsDeclaring(t, crateDir, filters)
	if len(targets) != 1 || targets[0] == "--bin" || targets[0] == "" {
		return argv, ""
	}
	var insert []string
	flagLabel := targets[0]
	if targets[0] == "--lib" {
		insert = []string{"--lib"}
	} else {
		insert = []string{"--test", targets[0]}
		flagLabel = "--test " + targets[0]
	}
	out := slices.Concat(argv[:pkgEndIdx], insert, argv[pkgEndIdx:])
	note := fmt.Sprintf("narrowed cargo test -p %s to %s, the only target that declares %s", pkg, flagLabel, strings.Join(filters, ", "))
	return out, note
}

func findCrateDir(t *testTree, pkg string) string {
	var found []string
	for _, f := range t.files {
		if path.Base(f) != "Cargo.toml" || vendoredFile(f) {
			continue
		}
		body := t.show(f)
		_, after, ok := strings.Cut(body, "[package]")
		if !ok {
			continue
		}
		sec, _, _ := strings.Cut(after, "\n[")
		if m := pkgNameRe.FindStringSubmatch(sec); m != nil && m[1] == pkg {
			found = append(found, path.Dir(f))
		}
	}
	if len(found) != 1 {
		return ""
	}
	return found[0]
}

func hasTestMacros(t *testTree, crateDir string) bool {
	if macroTestRe.MatchString(t.show(path.Join(crateDir, "Cargo.toml"))) {
		return true
	}
	prefix := strings.TrimPrefix(crateDir+"/", "./")
	for _, f := range t.files {
		if !strings.HasPrefix(f, prefix) || !strings.HasSuffix(f, ".rs") {
			continue
		}
		body := t.show(f)
		if macroTestRe.MatchString(body) {
			return true
		}
		if macroRulesRe.MatchString(body) && testAttrRe.MatchString(body) {
			return true
		}
	}
	return false
}

// crateTargetsDeclaring lists the targets of a crate where a test that one of filters matches can stand. A test's name is
// its modules and its function, so its file, or one that mounts it, declares the filter's last word: a file where that
// word is declared nowhere holds no such test, however the test is written. Where the words stand in one target, no
// match is lost by building that one alone; a word declared twice only costs the saving.
func crateTargetsDeclaring(t *testTree, crateDir string, filters []string) []string {
	var words []string
	for _, f := range filters {
		f = strings.TrimRight(f, ":")
		words = append(words, f[strings.LastIndex(f, ":")+1:])
	}
	names := func(text string) bool {
		return slices.ContainsFunc(words, func(w string) bool { return strings.Contains(text, w) })
	}
	prefix := strings.TrimPrefix(crateDir+"/", "./")
	hasLib := t.has[prefix+"src/lib.rs"]
	mainMounts := t.has[prefix+"src/main.rs"] && t.declaresModules(prefix+"src/main.rs")
	var targets []string
	for _, f := range t.files {
		rel, ok := strings.CutPrefix(f, prefix)
		if !ok || !strings.HasSuffix(f, ".rs") {
			continue
		}
		body := t.show(f)
		inDoc := strings.HasPrefix(rel, "src/") && docFenceRe.MatchString(body) && names(rel+body)
		tests := testAttrRe.MatchString(body)
		if !names(rel) && !slices.ContainsFunc(strings.Split(body, "\n"), func(line string) bool {
			return names(line) && (tests && strings.Contains(line, "fn ") || strings.Contains(line, "mod "))
		}) && !inDoc {
			continue
		}
		switch {
		case rel == "src/main.rs" || strings.HasPrefix(rel, "src/bin/") || strings.HasPrefix(rel, "src/") && !hasLib:
			targets = append(targets, "--bin")
		case strings.HasPrefix(rel, "src/"):
			targets = append(targets, "--lib")
			if mainMounts {
				targets = append(targets, "--bin")
			}
			if inDoc {
				targets = append(targets, "--doc")
			}
		case strings.HasPrefix(rel, "tests/"):
			mounted, _ := t.targetsOf(crateDir, f)
			if len(mounted) == 0 {
				mounted = []string{""} // no target known to mount it: it may stand in any
			}
			targets = append(targets, mounted...)
		}
	}
	slices.Sort(targets)
	return slices.Compact(targets)
}
