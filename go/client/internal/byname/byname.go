// Package byname is the one reading of a test's name for both fab clients.
package byname


import (
	"cmp"
	"fmt"
	"os/exec"
	"path"
	"regexp"
	"slices"
	"sort"
	"strconv"
	"strings"
)

// programs are first words that mean a command whose `--` was forgotten: unknownTestArgs answers those.
var programs = []string{"bash", "cargo", "cd", "env", "go", "just", "make", "node", "npm", "npx", "pnpm", "pytest", "python", "python3", "python3.14", "sh", "timeout", "uv", "yarn"}

// CommitAsProgram is the one reading of "HEAD -- COMMAND" for both fab clients: when the first word is a git commit
// name and the second is `--`, the caller meant the commit, not a program, and the job must not go. It returns the
// refusal line, or "" when the words are no commit before `--`. No git call: the words say it.
func CommitAsProgram(words []string) string {
	if len(words) < 2 || words[1] != "--" {
		return ""
	}
	first := words[0]
	if first != "HEAD" && first != "ORIG_HEAD" && first != "FETCH_HEAD" && !strings.HasPrefix(first, "origin/") {
		return ""
	}
	quoted := make([]string, len(words[2:]))
	for i, w := range words[2:] {
		quoted[i] = Quote(w)
	}
	return "fab test: REFUSED, nothing sent: " + first +
		" is a commit, not a program: put it as --ref " + first + ", then -- COMMAND. This is the call that works:\n" +
		"  fab test --ref " + first + " -- " + strings.Join(quoted, " ")
}

// Asked reports whether the words left of a line with no command are test names.
func Asked(argv, command []string, kind string) bool {
	return kind == "TEST" && len(command) == 0 && len(argv) > 0 && !slices.Contains(programs, argv[0]) &&
		!slices.ContainsFunc(argv, func(w string) bool { return strings.HasPrefix(w, "-") || strings.ContainsAny(w, " \n") })
}

// Word reports whether the first bare word of a line is a test's name and not a program that starts a command: a
// program on this PATH, one of programs, or own-kernel (the node's) starts a command as before.
func Word(word string) bool {
	if _, err := exec.LookPath(word); err == nil {
		return false
	}
	return word != "own-kernel" && Asked([]string{word}, nil, "TEST")
}

// testRun is one runner start: what counts its tests, the folder, and the command.
type testRun struct {
	label, count, dir, file string
	argv                    []string
}

type testTree struct {
	repo, tip string
	files     []string
	has       map[string]bool
	crates    map[string]*crateTargets
	unmounted []string // why a .rs file under tests/ has no target

	// Each search reads the whole tree, so one call runs each once, for all its words.
	names  []string // what the words may call a test
	found  *hits
	all    map[string][]string // index(), once built
	bodies map[string]string   // show(), by file
	tested map[string]bool     // which .rs files hold a test attribute, once searched
	blocks map[string][]string // which .rs files hold a `mod NAME {` block, by NAME, once searched
}

// hits are the lines that define a searched name, by that name, in git grep's order.
type hits struct{ rust, golang, python map[string][]hit }

type hit struct{ file, text string }

func (t *testTree) git(args ...string) []string {
	cmd := exec.Command("git", append([]string{"-C", t.repo}, args...)...)
	// The patterns and names are ASCII, and a UTF-8 locale makes git's regex several times dearer.
	cmd.Env = append(cmd.Environ(), "LC_ALL=C")
	// Exit 1 is git grep's "no match".
	out, _ := cmd.Output()
	return strings.Split(strings.TrimRight(string(out), "\n"), "\n")
}

func (t *testTree) show(file string) string {
	body, ok := t.bodies[file]
	if !ok {
		body = strings.Join(t.git("show", t.tip+":"+file), "\n")
		t.bodies[file] = body
	}
	return body
}

func (t *testTree) above(file, marker string) (string, bool) {
	for dir := path.Dir(file); ; dir = path.Dir(dir) {
		if t.has[path.Join(dir, marker)] {
			return dir, true
		}
		if dir == "." {
			return "", false
		}
	}
}

var shellTest = regexp.MustCompile(`(^test[-_].*\.sh$)|([-_.]test(\.sh)?$)`)
var pyTest = regexp.MustCompile(`(^test_.*|_test)\.py$`)

// rustRun is the cargo start for one .rs file; filter "" means the whole file.
func (t *testTree) rustRun(file, filter string) (testRun, bool) {
	crate, ok := t.above(file, "Cargo.toml")
	if !ok {
		return testRun{}, false
	}
	manifest := path.Join(crate, "Cargo.toml")
	rel := strings.TrimPrefix(file, strings.TrimPrefix(crate+"/", "./"))
	stem := strings.TrimSuffix(path.Base(file), ".rs")
	parts := strings.Split(rel, "/")
	var target []string
	switch {
	case parts[0] == "src" && len(parts) > 1 && parts[1] != "bin" && rel != "src/main.rs" && t.has[path.Join(crate, "src/lib.rs")]:
		target = []string{"--lib"}
		if filter == "" && rel != "src/lib.rs" {
			mod := strings.TrimSuffix(strings.TrimSuffix(strings.TrimPrefix(rel, "src/"), ".rs"), "/mod")
			filter = strings.ReplaceAll(mod, "/", "::") + "::"
		}
	case parts[0] == "src":
		target = []string{"--bins"}
	case parts[0] == "tests":
		names, module := t.targetsOf(crate, file)
		if len(names) == 0 {
			t.unmounted = append(t.unmounted, fmt.Sprintf("%s is in no test target: no [[test]] of %s and no mod, #[path] or include! reaches it. The full form: fab test -- cargo test --manifest-path %s --test TARGET -- %s",
				file, manifest, manifest, cmp.Or(filter, stem)))
			return testRun{}, false
		}
		for _, name := range names {
			if name == "--lib" {
				target = append(target, name)
			} else {
				target = append(target, "--test", name)
			}
		}
		if filter == "" {
			filter = module
		}
	default:
		return testRun{}, false
	}
	argv := append([]string{"cargo", "test", "--manifest-path", manifest}, target...)
	if filter != "" {
		argv = append(argv, "--", filter)
	}
	return testRun{count: "rust", dir: ".", argv: argv}, true
}

// crateTargets is a crate's test targets and which file mounts which under its tests/.
type crateTargets struct {
	roots  map[string]string // root file -> target name, or "--lib"
	mounts map[string][]mount
}

// mount is one file read into another: as the module name, or by include! ("").
type mount struct{ parent, name string }

var (
	testName  = regexp.MustCompile(`(?m)^[ \t]*name[ \t]*=[ \t]*"([^"]+)"`)
	testPath  = regexp.MustCompile(`(?m)^[ \t]*path[ \t]*=[ \t]*"([^"]+)"`)
	noAuto    = regexp.MustCompile(`(?m)^autotests\s*=\s*false`)
	pathAttr  = regexp.MustCompile(`#\[path\s*=\s*"([^"]+)"\]`)
	modDecl   = regexp.MustCompile(`^\s*(?:#\[[^\]]*\]\s*)*(?:pub(?:\([^)]*\))?\s+)?mod\s+(\w+)\s*;`)
	modBlock  = regexp.MustCompile(`^\s*(?:pub(?:\([a-z]+\))? )?mod\s+(\w+)\s*\{`)
	inclusion = regexp.MustCompile(`^\s*include!\s*\(\s*"([^"]+)"`)
)

// crate reads a crate's targets once: its manifest, and every mounting line of its tests/ in one git start.
func (t *testTree) crate(dir string) *crateTargets {
	if c := t.crates[dir]; c != nil {
		return c
	}
	c := &crateTargets{roots: map[string]string{}, mounts: map[string][]mount{}}
	t.crates[dir] = c
	body := t.show(path.Join(dir, "Cargo.toml"))
	tests := path.Join(dir, "tests") + "/"
	for _, block := range strings.Split(body, "[[test]]")[1:] {
		block, _, _ = strings.Cut(block, "\n[")
		name := testName.FindStringSubmatch(block)
		if name == nil {
			continue
		}
		root := tests + name[1] + ".rs"
		if m := testPath.FindStringSubmatch(block); m != nil {
			root = path.Join(dir, m[1])
		} else if !t.has[root] {
			root = tests + name[1] + "/main.rs"
		}
		c.roots[root] = name[1]
	}
	if !noAuto.MatchString(body) {
		for _, file := range t.files {
			rel, under := strings.CutPrefix(file, tests)
			stem, main := strings.CutSuffix(rel, "/main.rs")
			if !main {
				stem, main = strings.CutSuffix(rel, ".rs")
			}
			if under && main && !strings.Contains(stem, "/") && c.roots[file] == "" {
				c.roots[file] = stem
			}
		}
	}
	// A file under tests/ may be read into the library instead.
	if lib := path.Join(dir, "src/lib.rs"); t.has[lib] {
		c.roots[lib] = "--lib"
	}
	at, attr, attrLine, attrFile := 0, "", 0, ""
	for _, line := range t.git("grep", "-n", "-E", `#\[path[[:space:]]*=|(^|[^A-Za-z0-9_])mod[[:space:]]+[A-Za-z0-9_]+[[:space:]]*;|^[[:space:]]*include![[:space:]]*\(`, t.tip, "--", tests, path.Join(dir, "src")+"/") {
		file, rest, ok := strings.Cut(strings.TrimPrefix(line, t.tip+":"), ":")
		number, text, numbered := strings.Cut(rest, ":")
		if !ok || !numbered {
			continue
		}
		at, _ = strconv.Atoi(number)
		if m := pathAttr.FindStringSubmatch(text); m != nil {
			attr, attrLine, attrFile = m[1], at, file
		}
		here := path.Dir(file)
		add := func(child, name string) {
			if t.has[child] {
				c.mounts[child] = append(c.mounts[child], mount{file, name})
			}
		}
		if m := inclusion.FindStringSubmatch(text); m != nil {
			add(path.Join(here, m[1]), "")
		} else if m := modDecl.FindStringSubmatch(text); m != nil {
			if attrFile == file && at-attrLine <= 3 {
				add(path.Join(here, attr), m[1])
			} else {
				// A target's root and a mod.rs hold their modules beside them; any other file in a folder of its name.
				if base := path.Base(file); c.roots[file] == "" && base != "mod.rs" {
					here = path.Join(here, strings.TrimSuffix(base, ".rs"))
				}
				add(path.Join(here, m[1]+".rs"), m[1])
				add(path.Join(here, m[1], "mod.rs"), m[1])
			}
			attrFile = ""
		}
	}
	return c
}

// targetsOf follows the files that mount file until it reaches targets: their names, and the module filter that names
// file inside them.
func (t *testTree) targetsOf(dir, file string) (names []string, module string) {
	c := t.crate(dir)
	var modules []string
	seen := map[string]bool{}
	var up func(file, inside string)
	up = func(file, inside string) {
		if name := c.roots[file]; name != "" {
			names, modules = append(names, name), append(modules, inside)
			return
		}
		if seen[file] {
			return
		}
		seen[file] = true
		for _, m := range c.mounts[file] {
			chain := inside
			if m.name != "" {
				chain = m.name + "::" + inside
			}
			up(m.parent, chain)
		}
		delete(seen, file)
	}
	up(file, "")
	slices.Sort(names)
	slices.Sort(modules)
	if modules = slices.Compact(modules); len(modules) == 1 {
		module = modules[0]
	} else if len(modules) > 1 {
		module = strings.TrimSuffix(path.Base(file), ".rs") + "::"
	}
	return slices.Compact(names), module
}

// pyRun runs a Python file, or one test in it (class "" for a plain function).
func (t *testTree) pyRun(file, class, name string) testRun {
	dir, base := path.Dir(file), path.Base(file)
	stem := strings.TrimSuffix(base, ".py")
	one := strings.Trim(class+"."+name, ".")
	body := t.show(file)
	switch {
	case t.has["tests/__main__.py"] && strings.HasPrefix(file, "tests/"):
		module := strings.ReplaceAll(strings.TrimSuffix(file, ".py"), "/", ".")
		return testRun{count: "python", dir: ".", argv: []string{"python3", "-B", "-m", "tests", strings.TrimSuffix(module+"."+one, ".")}}
	case !strings.Contains(body, "unittest"):
		target := base
		if name != "" {
			target += "::" + strings.ReplaceAll(one, ".", "::")
		} else if class != "" {
			target += "::" + class
		}
		return testRun{count: "python", dir: dir, argv: []string{"python3", "-B", "-m", "pytest", target}}
	}
	argv := []string{"python3", "-B", base}
	if !strings.Contains(body, "__main__") {
		argv = []string{"python3", "-B", "-m", "unittest", stem}
		if one != "" {
			argv[len(argv)-1] += "." + one
		}
	} else if one != "" {
		argv = append(argv, one)
	}
	return testRun{count: "python", dir: dir, argv: argv}
}

func (t *testTree) goRun(file string, funcs []string) (testRun, bool) {
	module, ok := t.above(file, "go.mod")
	if !ok || len(funcs) == 0 {
		return testRun{}, false
	}
	pkg := "./" + strings.TrimPrefix(strings.TrimPrefix(path.Dir(file), module), "/")
	if module == "." {
		pkg = "./" + path.Dir(file)
	}
	return testRun{count: "go", dir: module, argv: []string{"go", "test", "-count=1", "-v", "-run", "^(" + strings.Join(funcs, "|") + ")$", pkg}}, true
}

var goFunc = regexp.MustCompile(`(?m)^func (Test\w*)\(`)

func (t *testTree) fileRun(file, filter string) (testRun, bool) {
	base := path.Base(file)
	switch {
	case strings.HasSuffix(base, ".rs"):
		return t.rustRun(file, filter)
	case strings.HasSuffix(base, "_test.go"):
		var funcs []string
		for _, m := range goFunc.FindAllStringSubmatch(t.show(file), -1) {
			funcs = append(funcs, m[1])
		}
		return t.goRun(file, funcs)
	case strings.HasSuffix(base, ".py"):
		return t.pyRun(file, "", ""), true
	case shellTest.MatchString(base) || strings.HasSuffix(base, ".sh"):
		argv := []string{"./" + file}
		if !strings.HasPrefix(t.git("ls-tree", t.tip, "--", file)[0], "100755") {
			argv = []string{"bash", file}
		}
		return testRun{count: "shell", dir: ".", argv: argv}, true
	}
	return testRun{}, false
}

// moduleFiles are the .rs files a word ending in `::` names as a module: the last part's stem or its FOLDER/mod.rs,
// on a path the parts before it fit (`duty::rest_end_tests::` is src/duty/rest_end_tests.rs), that hold a test the way
// places() counts one (a test attribute, or modules tests are read in from). Several fit: all of them, as a name in
// several places gives all of them.
func (t *testTree) moduleFiles(whole string) []string {
	parts := strings.Split(whole, "::")
	last := parts[len(parts)-1]
	if last == "" {
		return nil
	}
	want := strings.Join(parts, "/")
	var out []string
	tested := t.rustTested()
	for _, f := range t.blockFiles(parts) {
		if tested[f] || t.declaresModules(f) {
			out = append(out, f)
		}
	}
	var cands []string
	for _, f := range t.files {
		if !strings.HasSuffix(f, ".rs") {
			continue
		}
		stem := strings.TrimSuffix(path.Base(f), ".rs")
		if stem != last && !(stem == "mod" && path.Base(path.Dir(f)) == last) {
			continue
		}
		mod := strings.TrimSuffix(strings.TrimSuffix(f, ".rs"), "/mod")
		if mod != want && !strings.HasSuffix(mod, "/"+want) {
			continue
		}
		cands = append(cands, f)
	}
	if len(cands) == 0 {
		return out
	}
	for _, f := range cands {
		if tested[f] || t.declaresModules(f) {
			out = append(out, f)
		}
	}
	return out
}

func (t *testTree) moduleFilter(whole string, file string) string {
	if slices.Contains(t.blockFiles(strings.Split(whole, "::")), file) {
		return whole + "::"
	}
	return ""
}

// blockFiles are the files whose `mod NAME {` block the word names: NAME is its last part, and the parts before it
// fit the file's own module path, so `modes::tests` is modes.rs's block and not every crate's `mod tests`.
func (t *testTree) blockFiles(parts []string) []string {
	before := strings.Join(parts[:len(parts)-1], "/")
	var out []string
	for _, f := range t.rustBlocks()[parts[len(parts)-1]] {
		mod := strings.TrimSuffix(f, ".rs")
		for _, root := range []string{"/mod", "/lib", "/main"} {
			mod = strings.TrimSuffix(mod, root)
		}
		if before == "" || mod == before || strings.HasSuffix(mod, "/"+before) {
			out = append(out, f)
		}
	}
	return out
}

// files named by word: a path (from the caller's folder or the root), or a test file's stem or base name.
func (t *testTree) named(word, prefix string) []string {
	if strings.Contains(word, "/") || strings.Contains(word, ".") {
		for _, p := range []string{path.Join(prefix, word), path.Clean(word)} {
			if t.has[p] {
				return []string{p}
			}
		}
	}
	var out []string
	for _, f := range t.files {
		base := path.Base(f)
		ext := path.Ext(base)
		stem := strings.TrimSuffix(base, ext)
		switch {
		case strings.HasSuffix("/"+f, "/"+word):
		case stem == word && ext == ".rs" && path.Base(path.Dir(f)) == "tests":
		case stem == word && ext == ".py" && pyTest.MatchString(base):
		case (stem == word || stem == word+"_test") && ext == ".go" && strings.HasSuffix(stem, "_test"):
		case stem == word && (ext == "" || ext == ".sh") && shellTest.MatchString(base):
		default:
			continue
		}
		out = append(out, f)
	}
	return out
}

func (t *testTree) rustBlocks() map[string][]string {
	if t.blocks == nil {
		t.blocks = map[string][]string{}
		for _, line := range t.git("grep", "-n", "-E", `^[[:space:]]*(pub(\([a-z]+\))? )?mod[[:space:]]+[A-Za-z0-9_]+[[:space:]]*\{`, t.tip, "--", "*.rs") {
			file, sep, text := t.grepLine(line)
			if m := modBlock.FindStringSubmatch(text); m != nil && sep == ':' {
				t.blocks[m[1]] = append(t.blocks[m[1]], file)
			}
		}
	}
	return t.blocks
}

// rustTested reads one search of the tree for every .rs file that holds a test attribute. The pattern has no bracket
// class: git's own ERE drops a match where a class follows a repetition (`#\[[A-Za-z_]+test[]]` finds nothing), so
// testAttr, which reads the attribute, weighs each line the grep returns.
func (t *testTree) rustTested() map[string]bool {
	if t.tested == nil {
		t.tested = map[string]bool{}
		for _, line := range t.git("grep", "-n", `#\[[A-Za-z_:]*test`, t.tip, "--", "*.rs") {
			file, sep, text := t.grepLine(line)
			if sep == ':' && testAttr.MatchString(text) {
				t.tested[file] = true
			}
		}
	}
	return t.tested
}

func (t *testTree) places(found []testRun, word string) ([]testRun, string) {
	if len(found) < 2 {
		return found, ""
	}
	tested := t.rustTested()
	kept, left := []testRun{}, []string{}
	for _, run := range found {
		// A source file that declares modules may hold tests read in from beside it: fleetd-hooks/src/duty.rs says
		// `mod tests;` and duty/tests.rs holds six. Its place stays, as does every place of a file that holds one.
		if strings.HasSuffix(run.file, ".rs") && !tested[run.file] && !t.declaresModules(run.file) {
			left = append(left, run.file)
		} else {
			kept = append(kept, run)
		}
	}
	if len(kept) == 0 || len(left) == 0 {
		return found, "" // none holds a test, or all do: each place stays, red or green as it runs
	}
	return kept, fmt.Sprintf("left out %s: a place of %s that holds no test", strings.Join(left, ", "), word)
}

// declaresModules reads a file for the modules it declares: such a file is where tests are mounted from.
func (t *testTree) declaresModules(file string) bool {
	for _, line := range strings.Split(t.show(file), "\n") {
		if modDecl.MatchString(line) {
			return true
		}
	}
	return false
}

var (
	identifier = regexp.MustCompile(`^\w+$`)
	testAttr   = regexp.MustCompile(`^\s*#\[([\w:]*::)?test[\]\(]`)
	rustFn     = regexp.MustCompile(`^[[:space:]]*(?:pub(?:\([a-z]+\))? )?(?:async )?fn (\w+)[[:space:]]*[(<]`)
	goTestFn   = regexp.MustCompile(`^func (\w+)\(`)
	pyDef      = regexp.MustCompile(`^[[:space:]]*(?:(?:async )?def (\w+)\(|class (\w+))`)
	pyClass    = regexp.MustCompile(`(?m)^class (\w+)`)
	grepSep    = regexp.MustCompile(`([:-])\d+([:-])`)
)

// search greps once per language for every name of the call.
func (t *testTree) search() *hits {
	if t.found != nil {
		return t.found
	}
	t.found = &hits{rust: map[string][]hit{}, golang: map[string][]hit{}, python: map[string][]hit{}}
	one := "(" + strings.Join(t.names, "|") + ")"
	attr := false
	for _, line := range t.git("grep", "-n", "-B6", "-E", `^[[:space:]]*(pub(\([a-z]+\))? )?(async )?fn `+one+`[[:space:]]*[(<]`, t.tip, "--", "*.rs") {
		file, sep, text := t.grepLine(line)
		switch {
		case line == "--":
			attr = false
		case sep == '-' && testAttr.MatchString(text):
			attr = true
		case sep == '-' && (strings.Contains(text, "fn ") || strings.HasSuffix(text, "}") || strings.HasSuffix(text, ";")):
			attr = false // the attribute above belonged to that item
		case sep == ':':
			if m := rustFn.FindStringSubmatch(text); m != nil && attr {
				t.found.rust[m[1]] = append(t.found.rust[m[1]], hit{file, text})
			}
			attr = false
		}
	}
	if slices.ContainsFunc(t.names, func(n string) bool { return strings.HasPrefix(n, "Test") }) {
		for _, line := range t.git("grep", "-n", "-E", "^func "+one+`\(`, t.tip, "--", "*_test.go") {
			file, sep, text := t.grepLine(line)
			if m := goTestFn.FindStringSubmatch(text); m != nil && sep == ':' {
				t.found.golang[m[1]] = append(t.found.golang[m[1]], hit{file, text})
			}
		}
	}
	for _, line := range t.git("grep", "-n", "-E", `^[[:space:]]*((async )?def `+one+`\(|class `+one+`\b)`, t.tip, "--", "*.py") {
		file, sep, text := t.grepLine(line)
		if m := pyDef.FindStringSubmatch(text); m != nil && sep == ':' && pyTest.MatchString(path.Base(file)) {
			name := cmp.Or(m[1], m[2])
			t.found.python[name] = append(t.found.python[name], hit{file, text})
		}
	}
	return t.found
}

// defined is every test function called name: Rust under a test attribute, Go Test funcs, Python test methods.
func (t *testTree) defined(name string) []testRun {
	var out []testRun
	if !identifier.MatchString(name) {
		return nil
	}
	found := t.search()
	for _, h := range found.rust[name] {
		if run, ok := t.rustRun(h.file, name); ok {
			run.file = h.file
			out = append(out, run)
		}
	}
	if strings.HasPrefix(name, "Test") {
		for _, h := range found.golang[name] {
			if run, ok := t.goRun(h.file, []string{name}); ok {
				run.file = h.file
				out = append(out, run)
			}
		}
	}
	python := func(file, class, name string) {
		run := t.pyRun(file, class, name)
		run.file = file
		out = append(out, run)
	}
	for _, h := range found.python[name] {
		switch {
		case strings.HasPrefix(strings.TrimSpace(h.text), "class "):
			python(h.file, name, "")
		case strings.HasPrefix(name, "test"):
			within := ""
			before, _, _ := strings.Cut(t.show(h.file), strings.TrimRight(h.text, "\n"))
			if h.text != strings.TrimLeft(h.text, " \t") {
				if all := pyClass.FindAllStringSubmatch(before, -1); all != nil {
					within = all[len(all)-1][1]
				}
			}
			python(h.file, within, name)
		}
	}
	return out
}

// grepLine splits `tip:file:N:text` (a match) or `tip:file-N-text` (context), matching against t.has so filenames like x-2-y.rs do not split on `-2-`.
func (t *testTree) grepLine(line string) (string, byte, string) {
	if len(line) <= len(t.tip)+1 {
		return "", 0, ""
	}
	rest := line[len(t.tip)+1:]
	for _, loc := range grepSep.FindAllStringSubmatchIndex(rest, -1) {
		if rest[loc[2]] == rest[loc[4]] && t.has[rest[:loc[0]]] {
			return rest[:loc[0]], rest[loc[2]], rest[loc[1]:]
		}
	}
	return "", 0, ""
}

// split is a word's head and the name it may call a test by.
func split(whole string) (head, name string) {
	if i := strings.LastIndex(whole, "::"); i >= 0 {
		return whole[:i], whole[i+2:]
	}
	if i := strings.LastIndex(whole, "."); i >= 0 {
		return whole[:i], whole[i+1:]
	}
	return "", whole
}

// resolve turns one word into runner starts: a file, a test name, `module::`, `Class.test` or `file::name`.
func (t *testTree) resolve(word, prefix string) []testRun {
	var out []testRun
	whole := strings.TrimSuffix(word, "::")
	files := t.named(whole, prefix)
	if strings.HasSuffix(word, "::") {
		files = append(files, t.moduleFiles(whole)...)
	}
	seen := map[string]bool{}
	for _, file := range files {
		if seen[file] {
			continue
		}
		seen[file] = true
		filter := ""
		if strings.HasSuffix(word, "::") {
			filter = t.moduleFilter(whole, file)
		}
		if run, ok := t.fileRun(file, filter); ok {
			run.file = file
			out = append(out, run)
		}
	}
	if len(out) > 0 {
		return out
	}
	head, name := split(whole)
	class := head[strings.LastIndexAny(head, ".:")+1:]
	found := t.defined(name)
	if head == "" && len(found) == 0 {
		return t.parts(name)
	}
	if head == "" {
		return found
	}
	// The head narrows: a file that holds it, or a Python class.
	in := t.named(head, prefix)
	for _, run := range found {
		line := run.dir + " " + strings.Join(run.argv, " ")
		if slices.Contains(in, run.file) || strings.Contains("/"+run.file, "/"+strings.ReplaceAll(head, "::", "/")+"/") ||
			run.count == "python" && strings.Contains(line, class+"."+name) {
			out = append(out, run)
		}
	}
	// A head that names no file (an inline `mod tests`) is dropped only when the name is in one place.
	if len(out) == 0 && len(found) == 1 {
		return found
	}
	return out
}

var definition = regexp.MustCompile(`(?:\bfn|\bdef|^func) (\w+)`)

// index is every test function's name, with the files that hold one.
func (t *testTree) index() map[string][]string {
	if t.all != nil {
		return t.all
	}
	all := map[string][]string{}
	t.all = all
	test := false
	for _, line := range t.git("grep", "-n", "-A3", "-E", `#\[([A-Za-z_]+::)*test[](]`, t.tip, "--", "*.rs") {
		file, _, text := t.grepLine(line)
		if strings.Contains(text, "#[") && strings.Contains(text, "test") {
			test = true
		}
		if m := definition.FindStringSubmatch(text); m != nil && test {
			all[m[1]], test = append(all[m[1]], file), false
		}
	}
	for _, line := range t.git("grep", "-n", "-E", `^[[:space:]]*(async )?def test|^func Test`, t.tip, "--", "*.py", "*_test.go") {
		file, _, text := t.grepLine(line)
		if m := definition.FindStringSubmatch(text); m != nil {
			all[m[1]] = append(all[m[1]], file)
		}
	}
	return all
}

// holds: part is whole words of name (`land_red` in `land_red_since`, `TestUnwired` in `TestUnwiredTeeth`), never half of one.
func holds(name, part string) bool {
	for at := 0; ; at++ {
		i := strings.Index(name[at:], part)
		if i < 0 {
			return false
		}
		at += i
		end := at + len(part)
		if (at == 0 || name[at-1] == '_') && (end == len(name) || name[end] == '_' || name[end] >= 'A' && name[end] <= 'Z') {
			return true
		}
	}
}

// parts runs a word the way cargo's and go's own filters read it: every Rust or Go test with it in its name.
func (t *testTree) parts(word string) []testRun {
	if len(word) < 4 || !identifier.MatchString(word) {
		return nil
	}
	var files []string
	for name, in := range t.index() {
		if holds(name, word) {
			files = append(files, in...)
		}
	}
	slices.Sort(files)
	var out []testRun
	for _, file := range slices.Compact(files) {
		switch {
		case strings.HasSuffix(file, ".rs"):
			if run, ok := t.rustRun(file, word); ok {
				out = append(out, run)
			}
		case strings.HasSuffix(file, "_test.go") && strings.HasPrefix(word, "Test"):
			if run, ok := t.goRun(file, []string{word}); ok {
				run.argv[len(run.argv)-2] = "^" + word
				out = append(out, run)
			}
		}
	}
	return out
}

// nearest lists the test names and test files closest to a word nothing is called.
func (t *testTree) nearest(word string) []string {
	seen := map[string]bool{}
	for _, f := range t.files {
		base := path.Base(f)
		if (path.Ext(base) == ".rs" && path.Base(path.Dir(f)) == "tests") || pyTest.MatchString(base) || strings.HasSuffix(base, "_test.go") || shellTest.MatchString(base) {
			seen[strings.TrimSuffix(base, path.Ext(base))] = true
		}
	}
	for name := range t.index() {
		seen[name] = true
	}
	want := word[strings.LastIndexAny(strings.TrimSuffix(word, "::"), "./:")+1:]
	want = strings.TrimSuffix(want, "::")
	names := make([]string, 0, len(seen))
	far := map[string]int{}
	for n := range seen {
		d := editDistance(strings.ToLower(want), strings.ToLower(n))
		if len(want) > 3 && strings.Contains(n, want) {
			d = 1
		}
		if d <= max(2, len(want)/3) {
			names, far[n] = append(names, n), d
		}
	}
	sort.Slice(names, func(i, j int) bool {
		if far[names[i]] != far[names[j]] {
			return far[names[i]] < far[names[j]]
		}
		return names[i] < names[j]
	})
	return names[:min(8, len(names))]
}

func editDistance(a, b string) int {
	row := make([]int, len(b)+1)
	for j := range row {
		row[j] = j
	}
	for i := 1; i <= len(a); i++ {
		diag := row[0]
		row[0] = i
		for j := 1; j <= len(b); j++ {
			cost := 1
			if a[i-1] == b[j-1] {
				cost = 0
			}
			diag, row[j] = row[j], min(row[j]+1, row[j-1]+1, diag+cost)
		}
	}
	return row[len(b)]
}

const manyPlaces = 8

// Command is the job's command for the words and the lines it will run, or why there is none (no job is sent then).
// tip is the commit that will run, so a test that comes with --patch or --ref is found.
func Command(repo, tip, prefix string, words []string) ([]string, []string, error) {
	t := &testTree{repo: repo, tip: tip, has: map[string]bool{}, crates: map[string]*crateTargets{}, bodies: map[string]string{}}
	for _, word := range words {
		if _, name := split(strings.TrimSuffix(word, "::")); identifier.MatchString(name) {
			t.names = append(t.names, name)
		}
	}
	slices.Sort(t.names)
	t.names = slices.Compact(t.names)
	t.files = t.git("ls-tree", "-r", "--name-only", "--full-tree", tip)
	for _, f := range t.files {
		t.has[f] = true
	}
	var runs []testRun
	var said []string
	for _, word := range words {
		t.unmounted = nil
		found, note := t.places(t.resolve(word, prefix), word)
		var lines []string
		for i := range found {
			found[i].label = word
			line := strings.Join(found[i].argv, " ")
			if found[i].dir != "." {
				line = "cd " + found[i].dir + " && " + line
			}
			if !slices.Contains(lines, line) {
				lines = append(lines, line)
				runs = append(runs, found[i])
			}
		}
		switch {
		case len(lines) == 0 && len(t.unmounted) > 0:
			slices.Sort(t.unmounted)
			return nil, nil, fmt.Errorf("fab test: %s: no job was sent.\n  %s", word, strings.Join(slices.Compact(t.unmounted), "\n  "))
		case len(lines) == 0:
			near := t.nearest(word)
			msg := fmt.Sprintf("fab test: no test or test file is called %s in the tree this job ships (%s), and it is no program here; no job was sent.", word, tip[:min(10, len(tip))])
			if len(near) > 0 {
				msg += " Nearest names: " + strings.Join(near, ", ")
			}
			return nil, nil, fmt.Errorf("%s\nTo run a command instead: fab test -- COMMAND", msg)
		case len(lines) > manyPlaces:
			return nil, nil, fmt.Errorf("fab test: %s is in %d places; name the file too (FILE::%s):\n  %s", word, len(lines), word, strings.Join(lines, "\n  "))
		}
		said = append(said, lines...)
		if note != "" {
			said = append(said, note)
		}
	}
	return []string{"bash", "-c", jobScript(runs)}, said, nil
}

var plain = regexp.MustCompile(`^[\w./=:-]+$`)

// Quote is one word of a shell script.
func Quote(s string) string {
	if plain.MatchString(s) {
		return s
	}
	return "'" + strings.ReplaceAll(s, "'", `'\''`) + "'"
}

// jobScript runs every start and fails the job on a red one, or on a word whose places together ran no test (a shell
// test prints no count). The starts come first, as written: fabd sizes a job by its script's first program
// (kind_identity::family_of).
func jobScript(runs []testRun) string {
	var starts, judged strings.Builder
	starts.WriteString("set -o pipefail\nroot=$PWD o=/tmp/fab-test.$$\n")
	groups := map[string][]int{}
	var labels []string
	for i, run := range runs {
		fmt.Fprintf(&starts, "cd \"$root\"/%s\n", Quote(run.dir))
		for j, a := range run.argv {
			if j > 0 {
				starts.WriteByte(' ')
			}
			starts.WriteString(Quote(a))
		}
		fmt.Fprintf(&starts, " 2>&1 | tee $o.%d; s%d=$?\n", i, i)
		place := run.file
		if place == "" {
			place = run.label
		}
		fmt.Fprintf(&judged, "judge %s %d $s%d %s\n", run.count, i, i, Quote(place))
		if _, ok := groups[run.label]; !ok {
			labels = append(labels, run.label)
		}
		groups[run.label] = append(groups[run.label], i)
	}
	for _, label := range labels {
		indexes := groups[label]
		args := make([]string, len(indexes))
		for j, i := range indexes {
			args[j] = strconv.Itoa(i)
		}
		fmt.Fprintf(&judged, "group %s %s\n", Quote(label), strings.Join(args, " "))
	}
	return starts.String() + judge + judged.String() + "exit $rc\n"
}

const judge = `rc=0
declare -A N F S
judge() {
  local n f=$o.$2
  case $1 in
    rust) n=$(awk '/^test result: /{n+=$4+$6} END{print n+0}' $f) ;;
    python) n=$(awk '/^Ran [0-9]+ tests? in /{n+=$2} /(^| )[0-9]+ (passed|failed)/{n+=1} END{print n+0}' $f) ;;
    go) n=$(grep -c '^=== RUN' $f) ;;
    *) n=1 ;;
  esac
  rm -f $f
  N[$2]=$n F[$2]=$4 S[$2]=$3
  if [ "$3" != 0 ]; then rc=$3
  fi
}
group() {
  local label=$1 sum=0 i n red=0 zeros=""
  shift
  for i in "$@"; do
    n=${N[$i]:-0}
    sum=$((sum+n))
    if [ "${S[$i]:-0}" != 0 ]; then red=1
    elif [ "$n" = 0 ]; then zeros="$zeros $i"; fi
  done
  if [ "$red" != 0 ]; then return; fi
  if [ "$sum" = 0 ]; then
    echo "fab test: FAILED: $label ran 0 tests"
    rc=3
  else
    for i in $zeros; do echo "fab test: $label ran 0 tests in ${F[$i]}, counted elsewhere"; done
  fi
}
`
