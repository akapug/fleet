package main


import (
	"fmt"
	"os/exec"
	"path"
	"regexp"
	"slices"
	"sort"
	"strings"
)

// programs are first words that mean a command whose `--` was forgotten: unknownTestArgs answers those.
var programs = []string{"bash", "cargo", "cd", "env", "go", "just", "make", "node", "npm", "npx", "pnpm", "pytest", "python", "python3", "python3.14", "sh", "timeout", "uv", "yarn"}

func namesTests(argv, command []string, defaultKind string) bool {
	return defaultKind == "TEST" && len(command) == 0 && len(argv) > 0 && !slices.Contains(programs, argv[0]) &&
		!slices.ContainsFunc(argv, func(w string) bool { return strings.HasPrefix(w, "-") || strings.ContainsAny(w, " \n") })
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
}

func (t *testTree) git(args ...string) []string {
	// Exit 1 is git grep's "no match".
	out, _ := exec.Command("git", append([]string{"-C", t.repo}, args...)...).Output()
	return strings.Split(strings.TrimRight(string(out), "\n"), "\n")
}

func (t *testTree) show(file string) string {
	return strings.Join(t.git("show", t.tip+":"+file), "\n")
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
	case parts[0] == "tests" && len(parts) == 2:
		body := t.show(manifest)
		name := ""
		for _, block := range strings.Split(body, "[[test]]")[1:] {
			block, _, _ = strings.Cut(block, "\n[")
			if strings.Contains(block, `"`+rel+`"`) || regexp.MustCompile(`name\s*=\s*"`+regexp.QuoteMeta(stem)+`"`).MatchString(block) {
				if m := regexp.MustCompile(`name\s*=\s*"([^"]+)"`).FindStringSubmatch(block); m != nil {
					name = m[1]
				}
			}
		}
		switch {
		case name != "":
			target = []string{"--test", name}
		case !regexp.MustCompile(`(?m)^autotests\s*=\s*false`).MatchString(body):
			target = []string{"--test", stem}
		default: // a module of the crate's one suite
			target = []string{"--test", "suite"}
			if filter == "" && stem != "suite" {
				filter = stem + "::"
			}
		}
	case parts[0] == "tests":
		target = []string{"--tests"}
		if filter == "" {
			filter = stem + "::"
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

// fileRun is the start for a whole test file.
func (t *testTree) fileRun(file string) (testRun, bool) {
	base := path.Base(file)
	switch {
	case strings.HasSuffix(base, ".rs"):
		return t.rustRun(file, "")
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

// defined is every test function called name: Rust under a test attribute, Go Test funcs, Python test methods.
func (t *testTree) defined(name string) []testRun {
	var out []testRun
	if !regexp.MustCompile(`^\w+$`).MatchString(name) {
		return nil
	}
	attr := false
	for _, line := range t.git("grep", "-n", "-B6", "-E", `^[[:space:]]*(pub(\([a-z]+\))? )?(async )?fn `+name+`[[:space:]]*[(<]`, t.tip, "--", "*.rs") {
		file, sep, text := grepLine(line, t.tip)
		switch {
		case line == "--":
			attr = false
		case sep == '-' && regexp.MustCompile(`^\s*#\[([\w:]*::)?test[\]\(]`).MatchString(text):
			attr = true
		case sep == '-' && (strings.Contains(text, "fn ") || strings.HasSuffix(text, "}") || strings.HasSuffix(text, ";")):
			attr = false // the attribute above belonged to that item
		case sep == ':':
			if attr {
				if run, ok := t.rustRun(file, name); ok {
					run.file = file
					out = append(out, run)
				}
			}
			attr = false
		}
	}
	if strings.HasPrefix(name, "Test") {
		for _, line := range t.git("grep", "-n", "-E", "^func "+name+`\(`, t.tip, "--", "*_test.go") {
			if file, sep, _ := grepLine(line, t.tip); sep == ':' {
				if run, ok := t.goRun(file, []string{name}); ok {
					run.file = file
					out = append(out, run)
				}
			}
		}
	}
	python := func(file, class, name string) {
		run := t.pyRun(file, class, name)
		run.file = file
		out = append(out, run)
	}
	for _, line := range t.git("grep", "-n", "-E", `^[[:space:]]*((async )?def `+name+`\(|class `+name+`\b)`, t.tip, "--", "*.py") {
		file, sep, text := grepLine(line, t.tip)
		if sep != ':' || !pyTest.MatchString(path.Base(file)) {
			continue
		}
		switch {
		case strings.HasPrefix(strings.TrimSpace(text), "class "):
			python(file, name, "")
		case strings.HasPrefix(name, "test"):
			within := ""
			before, _, _ := strings.Cut(t.show(file), strings.TrimRight(text, "\n"))
			if text != strings.TrimLeft(text, " \t") {
				if all := regexp.MustCompile(`(?m)^class (\w+)`).FindAllStringSubmatch(before, -1); all != nil {
					within = all[len(all)-1][1]
				}
			}
			python(file, within, name)
		}
	}
	return out
}

// grepLine splits `tip:file:N:text` (a match) or `tip-file-N-text` (context).
func grepLine(line, tip string) (string, byte, string) {
	if len(line) <= len(tip)+1 {
		return "", 0, ""
	}
	rest := line[len(tip)+1:]
	m := regexp.MustCompile(`^(.*?)([:-])\d+[:-](.*)$`).FindStringSubmatch(rest)
	if m == nil {
		return "", 0, ""
	}
	return m[1], m[2][0], m[3]
}

// resolve turns one word into runner starts: a file, a test name, `module::`, `Class.test` or `file::name`.
func (t *testTree) resolve(word, prefix string) []testRun {
	var out []testRun
	whole := strings.TrimSuffix(word, "::")
	for _, file := range t.named(whole, prefix) {
		if run, ok := t.fileRun(file); ok {
			out = append(out, run)
		}
	}
	if len(out) > 0 {
		return out
	}
	head, name := "", whole
	if i := strings.LastIndex(whole, "::"); i >= 0 {
		head, name = whole[:i], whole[i+2:]
	} else if i := strings.LastIndex(whole, "."); i >= 0 {
		head, name = whole[:i], whole[i+1:]
	}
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
	all := map[string][]string{}
	test := false
	for _, line := range t.git("grep", "-n", "-A3", "-E", `#\[([A-Za-z_]+::)*test[](]`, t.tip, "--", "*.rs") {
		file, _, text := grepLine(line, t.tip)
		if strings.Contains(text, "#[") && strings.Contains(text, "test") {
			test = true
		}
		if m := definition.FindStringSubmatch(text); m != nil && test {
			all[m[1]], test = append(all[m[1]], file), false
		}
	}
	for _, line := range t.git("grep", "-n", "-E", `^[[:space:]]*(async )?def test|^func Test`, t.tip, "--", "*.py", "*_test.go") {
		file, _, text := grepLine(line, t.tip)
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
	if len(word) < 4 || !regexp.MustCompile(`^\w+$`).MatchString(word) {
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

// testsByName is the job's command for the words and the lines it will run, or why there is none (no job is sent then).
func testsByName(repo, tip, prefix string, words []string) ([]string, []string, error) {
	t := &testTree{repo: repo, tip: tip, has: map[string]bool{}}
	t.files = t.git("ls-tree", "-r", "--name-only", "--full-tree", tip)
	for _, f := range t.files {
		t.has[f] = true
	}
	var runs []testRun
	var said []string
	for _, word := range words {
		found := t.resolve(word, prefix)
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
		case len(lines) == 0:
			near := t.nearest(word)
			msg := fmt.Sprintf("fab test: no test or test file is called %s at %s (a new file must be committed); no job was sent.", word, tip[:min(10, len(tip))])
			if len(near) > 0 {
				msg += " Nearest names: " + strings.Join(near, ", ")
			}
			return nil, nil, fmt.Errorf("%s\nTo run a command instead: fab test -- COMMAND", msg)
		case len(lines) > manyPlaces:
			return nil, nil, fmt.Errorf("fab test: %s is in %d places; name the file too (FILE::%s):\n  %s", word, len(lines), word, strings.Join(lines, "\n  "))
		}
		said = append(said, lines...)
	}
	return []string{"bash", "-c", jobScript(runs)}, said, nil
}

var plain = regexp.MustCompile(`^[\w./=:-]+$`)

func shellQuote(s string) string {
	if plain.MatchString(s) {
		return s
	}
	return "'" + strings.ReplaceAll(s, "'", `'\''`) + "'"
}

// jobScript runs every start and fails the job on a red one, or on one that ran no test (a shell test prints no count).
// The starts come first, as written: fabd sizes a job by its script's first program (kind_identity::family_of).
func jobScript(runs []testRun) string {
	var starts, judged strings.Builder
	starts.WriteString("set -o pipefail\nroot=$PWD o=/tmp/fab-test.$$\n")
	for i, run := range runs {
		fmt.Fprintf(&starts, "cd \"$root\"/%s\n", shellQuote(run.dir))
		for j, a := range run.argv {
			if j > 0 {
				starts.WriteByte(' ')
			}
			starts.WriteString(shellQuote(a))
		}
		fmt.Fprintf(&starts, " 2>&1 | tee $o.%d; s%d=$?\n", i, i)
		fmt.Fprintf(&judged, "judge %s %d $s%d %s\n", run.count, i, i, shellQuote(run.label))
	}
	return starts.String() + judge + judged.String() + "exit $rc\n"
}

const judge = `rc=0
judge() {
  local n f=$o.$2
  case $1 in
    rust) n=$(awk '/^test result: /{n+=$4+$6} END{print n+0}' $f) ;;
    python) n=$(awk '/^Ran [0-9]+ tests? in /{n+=$2} /(^| )[0-9]+ (passed|failed)/{n+=1} END{print n+0}' $f) ;;
    go) n=$(grep -c '^=== RUN' $f) ;;
    *) n=1 ;;
  esac
  rm -f $f
  if [ "$3" != 0 ]; then rc=$3
  elif [ "$n" = 0 ]; then echo "fab test: FAILED: $4 ran 0 tests"; rc=3
  fi
}
`

// manifestNeed is the file a command's --manifest-path / -C points at, or `root` when it names none. asked says the
// command named one. pass is true when it points somewhere this cannot read — a folder in the path, a value built at
// run time, more than one, or a .go file named — and wrongRoot then says nothing.
func manifestNeed(args []string, root []string) (need []string, asked, pass bool) {
	file := ""
	for i, w := range args {
		if strings.HasSuffix(w, ".go") {
			return nil, false, true
		}
		var value string
		switch {
		case w == "-C" || w == "--manifest-path":
			if i+1 >= len(args) {
				return nil, false, true
			}
			value = args[i+1]
		case strings.HasPrefix(w, "--manifest-path="):
			value = strings.TrimPrefix(w, "--manifest-path=")
		case len(w) > 2 && strings.HasPrefix(w, "-C"):
			value = strings.TrimPrefix(w, "-C")
		default:
			continue
		}
		if strings.ContainsAny(value, "$*?") || file != "" || strings.Contains(value, "/") {
			return nil, false, true
		}
		file = value
	}
	if file != "" {
		return []string{file}, true, false
	}
	return root, false, false
}

// wrongRoot reads a `cargo test|check|clippy` or `go test` in a tree with nothing to build where the command points. A
// cargo command that names no manifest, over a tree with one workspace manifest one folder down, has its folder: the job
// runs there. Anything else could only fail and is refused. Its own --manifest-path is read too: `--manifest-path
// Cargo.toml` at a root with no Cargo.toml is the same fault, and says so with the path it named.
func wrongRoot(repo, tip string, command []string) (folder, why string) {
	if len(command) < 2 {
		return "", ""
	}
	var root []string
	switch {
	case command[0] == "cargo" && (command[1] == "test" || command[1] == "check" || command[1] == "clippy"):
		root = []string{"Cargo.toml"}
	case command[0] == "go" && command[1] == "test":
		root = []string{"go.mod", "go.work"}
	default:
		return "", ""
	}
	need, asked, pass := manifestNeed(command[2:], root)
	if pass {
		return "", ""
	}
	out, err := exec.Command("git", append([]string{"-C", repo, "ls-tree", "--name-only", "--full-tree", tip, "--"}, need...)...).Output()
	if err != nil || len(out) > 0 {
		return "", ""
	}
	verb := command[0] + " " + command[1]
	if asked {
		return "", fmt.Sprintf("fab test: REFUSED, nothing sent: --manifest-path names %s and the tree this job ships has no such file, so `%s` there fails; no job was sent. %s", need[0], verb, readyLine(command))
	}
	several := ""
	if command[0] == "cargo" {
		found := foldersWithManifest(repo, tip)
		if len(found) == 1 {
			return found[0], ""
		}
		if len(found) > 1 {
			several = " More than one folder has one: " + strings.Join(found, "/, ") + "/."
		}
	}
	return "", fmt.Sprintf("fab test: the job starts at the checkout's root, which has no %s, so `%s` there fails; no job was sent.%s "+
		"Run tests by name from any folder: fab test NAME|FILE... (or `cd` to it: fab test -- sh -c 'cd DIR && %s')", need[0], verb, several, strings.Join(command, " "))
}

// foldersWithManifest is the folders one level down whose Cargo.toml the command could mean: those that declare a
// workspace, or, when none does, every one that has a Cargo.toml (a lone package is its own workspace).
func foldersWithManifest(repo, tip string) []string {
	list := func(args ...string) (folders []string) {
		out, _ := exec.Command("git", append([]string{"-C", repo}, args...)...).Output()
		for _, line := range strings.Split(string(out), "\n") {
			// git grep names a hit TIP:PATH.
			if folder, file, ok := strings.Cut(strings.TrimPrefix(line, tip+":"), "/"); ok && file == "Cargo.toml" {
				folders = append(folders, folder)
			}
		}
		return folders
	}
	if workspaces := list("grep", "--full-name", "-l", "-E", `^\[workspace[].]`, tip, "--", ":(top,glob)*/Cargo.toml"); len(workspaces) > 0 {
		return workspaces
	}
	return list("ls-tree", "-r", "--name-only", "--full-tree", tip)
}

// inFolder is command run from folder, spelled as a seat would type it: fabd sizes a job by its script's first program.
func inFolder(folder string, command []string) []string {
	words := make([]string, len(command))
	for i, w := range command {
		words[i] = shellQuote(w)
	}
	return []string{"sh", "-c", "cd " + shellQuote(folder) + " && " + strings.Join(words, " ")}
}
