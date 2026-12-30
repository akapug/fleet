// Command checks is the push guard's scan: checks --pushed reads what a push would send and refuses a credential, an
// address or a private name in it.
//
// This file, gittree.go, leak.go and the pushed*.go files are the whole of that scan, and all of the program a public copy
// builds (export/manifest.json lists them, public_scan_test.go builds them alone). So they use nothing of the merge checks,
// which main.go adds where it stands beside them.
package main

import (
	"bytes"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"os"
	"regexp"
)

// defaultSettings is where the settings file lives, relative to the tree's root.
const defaultSettings = "checks/settings.json"

// Exit codes: every check passed, a check found something, the checks could not run (fail closed).
const (
	exitPass  = 0
	exitFound = 1
	exitError = 2
	// checks --pushed alone: found, and only what a private remote is not refused for: names in what commits and tags say of
	// themselves, and pushed.go notedKinds in a project held to fleet's defaults. The push hook refuses it unless the remote is private.
	exitFoundNoted = 3
)

// program is what the command line runs: the scan alone, unless main.go is built in.
var program = scanOnly

func main() {
	os.Exit(program(os.Args[1:], os.Stdout, os.Stderr))
}

// scanModes runs the scan's own words of the command line, and says whether args held one.
func scanModes(args []string, w io.Writer) (code int, ran bool) {
	if len(args) == 0 {
		return exitPass, false
	}
	switch args[0] {
	case "--pushed":
		return pushedChecks(args[1:], w), true
	case "--name-marks":
		return countNameMarks(args[1:], w), true
	}
	return exitPass, false
}

func scanOnly(args []string, stdout, stderr io.Writer) int {
	if code, ran := scanModes(args, stdout); ran {
		return code
	}
	fmt.Fprintln(stderr, "checks: this build holds the push scan alone (--pushed, --name-marks); it judges no commit and no edit")
	return exitError
}

// Finding is one violation: the check's code, where it is, and what to do.
type Finding struct {
	Code, Where, Say string
}

// Pattern is one shape a check looks for.
type Pattern struct {
	Class string `json:"class"`
	Name  string `json:"name"`
	Regex string `json:"regex"`
	Why   string `json:"why,omitempty"`
	re    *regexp.Regexp
	lits  []string // requiredLiterals of Regex
}

// scanSettings is what the scan reads of checks/settings.json.
type scanSettings struct {
	BaseRef       string       `json:"base_ref"`
	BaseEnv       string       `json:"base_env"`
	UnscannedDirs []string     `json:"unscanned_dirs"`
	Leak          LeakSettings `json:"-"`
}

// loadScanSettings reads the scan's part of the settings file, which may hold more: another check's setting that does not
// read stops that check, and not a push. An unknown word in the scan's own block is refused, and so is a file without a base.
func loadScanSettings(path string) (scanSettings, error) {
	var s scanSettings
	b, err := os.ReadFile(path)
	if err != nil {
		return s, err
	}
	var block struct {
		Leak json.RawMessage `json:"leak"`
	}
	if err := errors.Join(json.Unmarshal(b, &s), json.Unmarshal(b, &block)); err != nil {
		return s, fmt.Errorf("%s: %w", path, err)
	}
	if err := strictJSON(block.Leak, &s.Leak); err != nil {
		return s, fmt.Errorf("%s: leak: %w", path, err)
	}
	if s.BaseRef == "" {
		return s, fmt.Errorf("%s: base_ref names the main branch a push is compared with", path)
	}
	return s, s.Leak.compile(path)
}

// compile makes the patterns ready, and refuses a block that could not judge.
func (l *LeakSettings) compile(path string) error {
	for i := range l.Patterns {
		p := &l.Patterns[i]
		var err error
		if p.re, err = regexp.Compile(p.Regex); err != nil {
			return fmt.Errorf("%s: leak pattern %q: %w", path, p.Name, err)
		}
		if p.re.NumSubexp() > 1 || p.Class == "" {
			return fmt.Errorf("%s: leak pattern %q needs a class and at most one group (the token)", path, p.Name)
		}
		p.lits = requiredLiterals(p.Regex)
	}
	if len(l.Patterns) == 0 || l.NamesFileEnv == "" || l.AllowFile == "" || l.IDLen < 8 {
		return fmt.Errorf("%s: leak needs patterns, names_file_env, allow_file and an id_len of at least 8", path)
	}
	return nil
}

// strictJSON decodes, refusing a key the struct does not name or trailing data: a typo'd setting is an error, not a default.
func strictJSON(b []byte, v any) error {
	d := json.NewDecoder(bytes.NewReader(b))
	d.DisallowUnknownFields()
	if err := d.Decode(v); err != nil {
		return err
	}
	var trailing any
	if err := d.Decode(&trailing); err != io.EOF {
		if err == nil {
			return fmt.Errorf("unexpected trailing JSON value")
		}
		return fmt.Errorf("unexpected trailing data: %w", err)
	}
	return nil
}

// LeakSettings is settings.json's "leak" block: every pattern, synthetic token, key and path the leak check reads.
type LeakSettings struct {
	Patterns     []Pattern           `json:"patterns"`
	Quiet        []string            `json:"quiet"`
	PushPasses   []string            `json:"push_passes"` // classes that stop no push: said at the commit alone
	Synthetic    map[string][]string `json:"synthetic"`
	NamesFileEnv string              `json:"names_file_env"`
	NamesKeys    []string            `json:"names_keys"`
	AllowFile    string              `json:"allow_file"`
	IDLen        int                 `json:"id_len"`
}

func asciiLower(s string) string {
	b := []byte(s)
	for i, c := range b {
		if 'A' <= c && c <= 'Z' {
			b[i] = c + 'a' - 'A'
		}
	}
	return string(b)
}
