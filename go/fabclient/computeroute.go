package fabclient

// An unbound fab call (no FABD_CLIENT_ROOT, FABD_SOCKET or --client-root) resolves its client root
// in-process with zero Python hops:
//   - dispatch verbs (test, build, job, run, jest, js, vitest) and host-first forms (`NODE test ...`,
//     `NODE [FLAGS] -- CMD`) resolve their project (--project with own root -> checkout/worktree/clone
//     registry match -> fabd.unregistered_project), validate fabd.route, bind own or box root (calling
//     idempotent project.onboard when needed), apply fabd.module_runner and node.pin role rewriting;
//   - job reads (status, tail, kill, artifacts, log, logs, or `job` naming job_<24hex>) locate the
//     client root holding the job (the job-roots index first, bound to the project it recorded, then
//     caller's project root, then bounded parallel probing with fast+patience windows over per-root
//     project variants: the first routewrap.job_root_bound_max of them, and every one past that cap
//     only once a bound probe has shown the job exists on that fabd under another project);
//   - node reads (capacity, nodes, or bare status without a job) pick the project's root, box root,
//     or any enrolled root (one per distinct door);
//   - workflow/identity/node verbs (whoami, book, maint, gc, land, pr, agreement) bind the named --project or
//     registered checkout without runner dialect (and whoami without onboarding).
//
// Every misconfiguration (partial env, invalid setting, corrupt JSON, retired fabd.route=off,
// missing enrolled roots, sibling name collision, bad --client-root) fails closed with nothing sent.

import (
	"bytes"
	"crypto/sha256"
	"encoding/base32"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"maps"
	"math"
	"os"
	"os/exec"
	"os/user"
	"path/filepath"
	"reflect"
	"regexp"
	"slices"
	"strconv"
	"strings"
	"sync"
	"sync/atomic"
	"time"
)

var (
	RouteDispatchVerbs = []string{"test", "build", "job", "run", "jest", "js", "vitest"}
	RouteJobReads      = []string{"status", "tail", "kill", "artifacts", "log", "logs"}
	RouteNodeReads     = []string{"capacity", "nodes"}
	RouteSelfReads     = []string{"whoami"}
	RouteWorkflowVerbs = []string{"book", "maint", "gc", "land", "pr", "agreement"}

	routeRouted      = []string{"test", "land"}
	routeNotProjects = []string{"_global"}
	fabdJobID        = regexp.MustCompile(`^job_[0-9a-f]{24}$`)
	fabdAtom         = regexp.MustCompile(`^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$`)
	engineStep       = regexp.MustCompile(`FAB_GATESLICE_LEAKS=fail timeout ([0-9]+) ([A-Za-z0-9_./+-]+) "\$FAB_AUDIT_ENGINE" --serial "\$1"( >"\$2/\$1\.log" 2>&1; rc=\$\?;)`)
	runnerWord       = regexp.MustCompile(`^[A-Za-z0-9_./=:+,-]+$`)
	remoteSCP        = regexp.MustCompile(`^[\w.+-]+@([^:]+):(.+)$`)
	remoteScheme     = regexp.MustCompile(`^(?:https?|ssh|git)://`)
	routePartialEnv  = []string{"FABD_TOKEN_FILE", "FABD_PROJECT", "FABD_REPO"}
)

const (
	routeGlobalDir        = "_global"
	routeClientFile       = "fabd-client.json"
	routeOnboardedFile    = "fabd-onboarded.json"
	routeKey              = "fabd.route"
	clientRootKey         = "fabd.client_root"
	boxRootKey            = "fabd.box_client_root"
	unregisteredKey       = "fabd.unregistered_project"
	namePrefixKey         = "fabd.reserved_project_prefix"
	moduleRunnerKey       = "fabd.module_runner"
	probeWorkersKey       = "routewrap.job_root_probe_workers"
	boundMaxKey           = "routewrap.job_root_bound_max"
	computeUnknownExitKey = "fabd_route.unknown_exit"
	engineMark            = `"$FAB_AUDIT_ENGINE"`
	engineModuleRun       = engineMark + ` --serial "$1"`
	projectHops           = 4
	onboardTimeout        = 60 * time.Second
	nodePinTimeout        = 10 * time.Second
)

// Probe windows are vars so tests can shrink them without waiting 30 s.
var (
	probeFast     = 1500 * time.Millisecond
	probePatience = 30 * time.Second
)

// ----------------------------------------------------------------------------------------------- homes & settings law

type routeSettingLaw struct {
	Type    string       `json:"type"`
	Scope   string       `json:"scope"`
	Default any          `json:"default"`
	Choices []string     `json:"choices"`
	Min     json.Number  `json:"min"`
	Max     *json.Number `json:"max"`
	EmptyOK bool         `json:"empty_ok"`
	Was     []string     `json:"was"`
}

func jsonNumPtr(s string) *json.Number {
	n := json.Number(s)
	return &n
}

var shippedRouteLaws = map[string]*routeSettingLaw{
	routeKey:        {Type: "choice", Scope: "project", Default: "test", Choices: []string{"test", "land"}},
	clientRootKey:   {Type: "text", Scope: "project", Default: "", EmptyOK: true},
	boxRootKey:      {Type: "text", Default: "", EmptyOK: true},
	unregisteredKey: {Type: "text", Default: "scratch"},
	namePrefixKey:   {Type: "text", Default: "fabd-n-"},
	moduleRunnerKey: {Type: "words", Scope: "project", Default: []any{}, EmptyOK: true},
	probeWorkersKey: {Type: "int", Default: json.Number("4"), Min: json.Number("1"), Max: jsonNumPtr("64")},
	boundMaxKey:     {Type: "int", Default: json.Number("8"), Min: json.Number("0"), Max: jsonNumPtr("1024")},
	// The attached client's hub-port carrier (hubports.go).
	HubPortAllowedKey: {Type: "bool", Default: true},
	HubPortMinKey:     {Type: "int", Default: json.Number("1024"), Min: json.Number("1"), Max: jsonNumPtr("65535")},
	HubPortMaxKey:     {Type: "int", Default: json.Number("65535"), Min: json.Number("1"), Max: jsonNumPtr("65535")},
	HubPortWaitKey:    {Type: "int", Default: json.Number("20"), Min: json.Number("1"), Max: jsonNumPtr("3600")},
	HubPortProcNetKey: {Type: "text", Default: "/proc/net"},
	// Submission disk cushion (diskcushion.go).
	cushionEnabledKey: {Type: "bool", Default: true},
	cushionPathsKey:   {Type: "words", Default: []any{}, EmptyOK: true},
	cushionWarnKey:    {Type: "int", Default: json.Number("90"), Min: "0", Max: jsonNumPtr("100")},
	cushionRefuseKey:  {Type: "int", Default: json.Number("97"), Min: "0", Max: jsonNumPtr("100")},
	cushionWarnFree:   {Type: "int", Default: json.Number("60"), Min: "0", Max: jsonNumPtr("9223372036854775807")},
	cushionRefuseFree: {Type: "int", Default: json.Number("20"), Min: "0", Max: jsonNumPtr("9223372036854775807")},
	// The bounds on a folder's untracked files (untracked.go).
	looseWarnKey: {Type: "int", Default: json.Number("50"), Min: "0", Max: jsonNumPtr("1073741824")},
	looseMaxKey:  {Type: "int", Default: json.Number("1024"), Min: "0", Max: jsonNumPtr("1073741824")},
}

type routeSettingsFile struct {
	doc map[string]any
	why string
}

type routeSettingsReader struct {
	tree, fabHome string
	files         map[string]routeSettingsFile
	laws          map[string]*routeSettingLaw
}

func newRouteSettings(tree, fabHome string) *routeSettingsReader {
	return &routeSettingsReader{tree: tree, fabHome: fabHome, files: map[string]routeSettingsFile{}, laws: map[string]*routeSettingLaw{}}
}

func readJSONFile(path string, dst any) error {
	raw, err := os.ReadFile(path)
	if err != nil {
		return err
	}
	if err := json.Unmarshal(raw, dst); err != nil {
		return fmt.Errorf("%s: %v", path, err)
	}
	return nil
}

func decodeJSONNumbers(raw []byte, dst any) error {
	dec := json.NewDecoder(bytes.NewReader(raw))
	dec.UseNumber()
	return dec.Decode(dst)
}

func routeCatalogEntry(path, key string) (json.RawMessage, error) {
	var index struct {
		Keys  map[string]json.RawMessage `json:"keys"`
		Parts []string                   `json:"parts"`
	}
	if err := readJSONFile(path, &index); err != nil {
		return nil, err
	}
	if entry, ok := index.Keys[key]; ok {
		return entry, nil
	}
	base := filepath.Dir(path)
	for _, name := range index.Parts {
		files := []string{filepath.Join(base, name)}
		if strings.Contains(name, "*") {
			var err error
			if files, err = filepath.Glob(filepath.Join(base, name)); err != nil {
				return nil, err
			}
			slices.Sort(files)
		}
		for _, file := range files {
			var part struct {
				Keys map[string]json.RawMessage `json:"keys"`
			}
			if err := readJSONFile(file, &part); err != nil {
				return nil, err
			}
			if entry, ok := part.Keys[key]; ok {
				return entry, nil
			}
		}
	}
	return nil, errors.New(path + " ships no " + key)
}

func (r *routeSettingsReader) law(key string) (*routeSettingLaw, error) {
	if law, ok := r.laws[key]; ok {
		return law, nil
	}
	if r.tree != "" {
		catPath := filepath.Join(r.tree, "fleetd", "fab-defaults.json")
		if _, statErr := os.Stat(catPath); statErr == nil {
			raw, err := routeCatalogEntry(catPath, key)
			if err != nil {
				return nil, err
			}
			law := &routeSettingLaw{}
			if err := decodeJSONNumbers(raw, law); err != nil {
				return nil, fmt.Errorf("fab setting %s: its catalog entry does not read: %v", key, err)
			}
			r.laws[key] = law
			return law, nil
		}
	}
	if law, ok := shippedRouteLaws[key]; ok {
		r.laws[key] = law
		return law, nil
	}
	return nil, fmt.Errorf("fab setting %s: unknown setting key", key)
}

func (l *routeSettingLaw) valueError(key string, value any) string {
	switch l.Type {
	case "int", "number":
		n, ok := value.(json.Number)
		if !ok {
			return fmt.Sprintf("%s must be a whole number, not %v", key, value)
		}
		v, err := n.Float64()
		if err != nil || math.IsInf(v, 0) || math.IsNaN(v) {
			return fmt.Sprintf("%s must be a finite number, not %v", key, value)
		}
		if l.Type == "int" && strings.ContainsAny(n.String(), ".eE") {
			return fmt.Sprintf("%s must be a whole number, not %v", key, value)
		}
		if l.Min != "" {
			if floor, err := l.Min.Float64(); err == nil && v < floor {
				return fmt.Sprintf("%s %v is under its floor of %v", key, value, l.Min)
			}
		}
		if l.Max != nil {
			if ceiling, err := l.Max.Float64(); err == nil && v > ceiling {
				return fmt.Sprintf("%s %v is over its ceiling of %v", key, value, *l.Max)
			}
		}
	case "bool":
		if _, ok := value.(bool); !ok {
			return fmt.Sprintf("%s must be true or false, not %v", key, value)
		}
	case "text":
		text, ok := value.(string)
		if !ok || strings.TrimSpace(text) == "" && !l.EmptyOK {
			return fmt.Sprintf("%s must be non-empty text, not %v", key, value)
		}
	case "choice":
		text, ok := value.(string)
		if !ok || !slices.Contains(l.Choices, text) {
			return fmt.Sprintf("%s must be one of %s, not %v", key, strings.Join(l.Choices, ", "), value)
		}
	case "words":
		words, ok := value.([]any)
		if !ok || len(words) == 0 && !l.EmptyOK {
			return fmt.Sprintf("%s must be a list of words, not %v", key, value)
		}
		for _, word := range words {
			if text, isText := word.(string); !isText || strings.TrimSpace(text) == "" {
				return fmt.Sprintf("%s must be a list of words, not %v", key, value)
			}
		}
	default:
		return fmt.Sprintf("%s names no known settings type (%q)", key, l.Type)
	}
	return ""
}

func (r *routeSettingsReader) file(path string) routeSettingsFile {
	if got, ok := r.files[path]; ok {
		return got
	}
	var got routeSettingsFile
	raw, err := os.ReadFile(path)
	switch {
	case errors.Is(err, os.ErrNotExist):
	case err != nil:
		got.why = "did not read: " + err.Error()
	default:
		var doc any
		if err := decodeJSONNumbers(raw, &doc); err != nil {
			got.why = "did not read: " + err.Error()
		} else if obj, ok := doc.(map[string]any); !ok {
			got.why = "is not a JSON object"
		} else {
			got.doc = obj
		}
	}
	r.files[path] = got
	return got
}

func resolveWordsDelta(base, raw any) ([]any, bool) {
	obj, ok := raw.(map[string]any)
	if !ok || len(obj) == 0 {
		return nil, false
	}
	for k := range obj {
		if k != "add" && k != "drop" {
			return nil, false
		}
	}
	parseList := func(key string) ([]string, bool) {
		v, exists := obj[key]
		if !exists {
			return nil, true
		}
		arr, ok := v.([]any)
		if !ok {
			return nil, false
		}
		out := make([]string, 0, len(arr))
		for _, item := range arr {
			s, ok := item.(string)
			if !ok || strings.TrimSpace(s) == "" {
				return nil, false
			}
			out = append(out, s)
		}
		return out, true
	}
	add, ok := parseList("add")
	if !ok {
		return nil, false
	}
	drop, ok := parseList("drop")
	if !ok {
		return nil, false
	}
	var baseWords []string
	if base != nil {
		arr, ok := base.([]any)
		if !ok {
			return nil, false
		}
		for _, item := range arr {
			s, ok := item.(string)
			if !ok {
				return nil, false
			}
			baseWords = append(baseWords, s)
		}
	}
	out := make([]any, 0, len(baseWords)+len(add))
	seen := make(map[string]struct{}, len(baseWords)+len(add))
	for _, w := range baseWords {
		if slices.Contains(drop, w) {
			continue
		}
		if _, dup := seen[w]; !dup {
			seen[w] = struct{}{}
			out = append(out, w)
		}
	}
	for _, w := range add {
		if slices.Contains(drop, w) {
			continue
		}
		if _, dup := seen[w]; !dup {
			seen[w] = struct{}{}
			out = append(out, w)
		}
	}
	return out, true
}

func (r *routeSettingsReader) pick(key, path string, law *routeSettingLaw, base any) (any, bool, error) {
	got := r.file(path)
	if got.why != "" {
		return nil, false, fmt.Errorf("fab setting %s: %s %s", key, path, got.why)
	}
	doc := got.doc
	if doc == nil {
		return nil, false, nil
	}
	value, named := doc[key]
	if records, ok := doc["_settings_until"].(map[string]any); ok && named {
		if rec, ok := records[key].(map[string]any); ok && reflect.DeepEqual(rec["value"], value) {
			if until, ok := rec["until"].(json.Number); ok {
				if at, err := until.Float64(); err == nil && at > 0 && !math.IsInf(at, 0) &&
					float64(time.Now().UnixNano())/1e9 >= at {
					if present, _ := rec["prior_present"].(bool); present {
						value = rec["prior"]
					} else {
						named = false
					}
				}
			}
		}
	}
	if !named {
		if _, held := doc[key]; !held {
			for _, old := range law.Was {
				if v, ok := doc[old]; ok {
					value, named = v, true
					break
				}
			}
		}
	}
	if !named {
		return nil, false, nil
	}
	if law.Type == "words" {
		if merged, ok := resolveWordsDelta(base, value); ok {
			value = merged
		}
	}
	if bad := law.valueError(key, value); bad != "" {
		return nil, false, fmt.Errorf("fab setting %s: %s refused: %s", key, path, bad)
	}
	return value, true, nil
}

// Setting reads the project override over the host override over the catalog default, enforcing law.
func (r *routeSettingsReader) Setting(key, project string) (any, error) {
	law, err := r.law(key)
	if err != nil {
		return nil, err
	}
	host, named, err := r.pick(key, filepath.Join(r.fabHome, routeGlobalDir, "settings.json"), law, law.Default)
	if err != nil {
		return nil, err
	}
	if project != "" && law.Scope == "project" {
		base := law.Default
		if named {
			base = host
		}
		value, own, err := r.pick(key, filepath.Join(r.fabHome, project, "settings.json"), law, base)
		if err != nil {
			return nil, err
		}
		if own {
			return value, nil
		}
	}
	if named {
		return host, nil
	}
	return law.Default, nil
}

// RouteUnknownExit reads fabd_route.unknown_exit (default 90, range 1..255) from <fleet home>/_global/settings.json.
func RouteUnknownExit(tree string) (int, error) {
	fallback, floor, ceiling := 90, 1, 255
	hasCeiling := true
	if tree != "" {
		catPath := filepath.Join(tree, "fleetd", "defaults.json")
		if _, statErr := os.Stat(catPath); statErr == nil {
			entry, err := routeCatalogEntry(catPath, computeUnknownExitKey)
			if err != nil {
				return 0, err
			}
			var law struct {
				Type    string       `json:"type"`
				Default json.Number  `json:"default"`
				Min     json.Number  `json:"min"`
				Max     *json.Number `json:"max"`
			}
			if err := decodeJSONNumbers(entry, &law); err != nil || law.Type != "int" {
				return 0, fmt.Errorf("its catalog entry is not an int setting")
			}
			parseInt := func(label string, num json.Number) (int, error) {
				v, err := strconv.Atoi(num.String())
				if err != nil {
					return 0, fmt.Errorf("its catalog %s %q is not a whole number", label, num)
				}
				return v, nil
			}
			if fallback, err = parseInt("default", law.Default); err != nil {
				return 0, err
			}
			if floor, err = parseInt("min", law.Min); err != nil {
				return 0, err
			}
			hasCeiling = false
			if law.Max != nil {
				if ceiling, err = parseInt("max", *law.Max); err != nil {
					return 0, err
				}
				hasCeiling = true
			}
		}
	}
	home, err := routeFleetHome()
	if err != nil {
		return fallback, nil
	}
	var flat map[string]json.RawMessage
	if readJSONFile(filepath.Join(home, routeGlobalDir, "settings.json"), &flat) != nil {
		return fallback, nil
	}
	value, err := strconv.Atoi(strings.TrimSpace(string(flat[computeUnknownExitKey])))
	if err != nil || value < floor || (hasCeiling && value > ceiling) {
		return fallback, nil
	}
	return value, nil
}

func resolveHomeDir(dotDir, label string, envNames ...string) (string, error) {
	for _, name := range envNames {
		if v := os.Getenv(name); v != "" {
			return filepath.Abs(ExpandUser(v))
		}
	}
	if h, ok := os.LookupEnv("HOME"); ok {
		return filepath.Join(strings.TrimRight(h, "/"), dotDir), nil
	}
	u, err := user.Current()
	if err != nil {
		return "", fmt.Errorf("no %s home: %s and HOME are all unset", label, strings.Join(envNames, ", "))
	}
	return filepath.Join(u.HomeDir, dotDir), nil
}

func routeFleetHome() (string, error) {
	return resolveHomeDir(".fleet", "fleet", "FLEET_HOME", "MELD_HOME")
}

func routeRegistryPath() (string, error) {
	home, err := routeFleetHome()
	if err != nil {
		return "", err
	}
	return filepath.Join(home, routeGlobalDir, "registry.json"), nil
}

// -------------------------------------------------------------------------------------- RouteState & resolution state

// RouteState holds one resolution's homes, registry path, optional release tree, and cached fab settings.
type RouteState struct {
	Tree               string
	FabHome            string
	Registry           string
	Stderr             io.Writer
	settings           *routeSettingsReader
	deferSubmitOnboard bool
}

func NewRouteState(release string) (*RouteState, error) {
	tree := ""
	if release != "" {
		resolved, err := filepath.EvalSymlinks(release)
		if err != nil {
			return nil, fmt.Errorf("this release (%s) does not resolve: %v", release, err)
		}
		tree = resolved
	}
	fab, err := FabHome()
	if err != nil {
		return nil, err
	}
	registry, err := routeRegistryPath()
	if err != nil {
		return nil, err
	}
	return &RouteState{Tree: tree, FabHome: fab, Registry: registry, Stderr: os.Stderr, settings: newRouteSettings(tree, fab)}, nil
}

func (s *RouteState) stderr() io.Writer {
	if s.Stderr != nil {
		return s.Stderr
	}
	return os.Stderr
}

// Setting reads one fab setting through the catalog-validated reader.
func (s *RouteState) Setting(key, project string) (any, error) {
	return s.settings.Setting(key, project)
}

func (s *RouteState) text(key, project string) (string, error) {
	value, err := s.Setting(key, project)
	if err != nil {
		return "", err
	}
	text, _ := value.(string)
	return text, nil
}

// ---------------------------------------------------------------------------------------- projects, roots and records

func (s *RouteState) rootSetting(key, project, fallbackDir string) (string, error) {
	named, err := s.text(key, project)
	if err != nil || named != "" {
		return ExpandUser(named), err
	}
	if fallbackDir == "" {
		return "", nil
	}
	return filepath.Join(s.FabHome, fallbackDir, "fabd-client"), nil
}

// RootOf returns the project's fabd.client_root setting, else <fab home>/<project>/fabd-client; "" for empty project and no host setting.
func (s *RouteState) RootOf(project string) (string, error) {
	return s.rootSetting(clientRootKey, project, project)
}

// BoxRoot returns fabd.box_client_root, else <fab home>/_global/fabd-client.
func (s *RouteState) BoxRoot() (string, error) {
	return s.rootSetting(boxRootKey, "", routeGlobalDir)
}

// HoldsClient reports whether root holds a regular fabd-client.json file.
func HoldsClient(root string) bool {
	if root == "" {
		return false
	}
	info, err := os.Stat(filepath.Join(root, routeClientFile))
	return err == nil && info.Mode().IsRegular()
}

// RecordedName returns the fabd project name the box root onboarded project as, or "" when none matches root.
func (s *RouteState) RecordedName(project, root string) (string, error) {
	raw, err := os.ReadFile(filepath.Join(s.FabHome, project, routeOnboardedFile))
	if errors.Is(err, os.ErrNotExist) {
		return "", nil
	}
	var held map[string]any
	if err == nil {
		err = json.Unmarshal(raw, &held)
	}
	if err != nil {
		return "", fmt.Errorf("onboarding record for %s does not read (%v)", project, err)
	}
	if held == nil {
		return "", fmt.Errorf("onboarding record for %s must be an object", project)
	}
	if at, _ := held["root"].(string); at != RealPath(root) {
		return "", nil
	}
	name, _ := held["project"].(string)
	if !fabdAtom.MatchString(name) {
		return "", fmt.Errorf("onboarding record for %s holds no valid fabd project", project)
	}
	return name, nil
}

// ProjectFiles returns existing <fab home>/*/tail and <fab home>/.*/tail paths.
func (s *RouteState) ProjectFiles(tail ...string) []string {
	var out []string
	for _, pattern := range []string{"*", ".*"} {
		hits, _ := filepath.Glob(filepath.Join(append([]string{s.FabHome, pattern}, tail...)...))
		for _, hit := range hits {
			dir := hit
			for range tail {
				dir = filepath.Dir(dir)
			}
			if base := filepath.Base(dir); base == "." || base == ".." {
				continue
			}
			out = append(out, hit)
		}
	}
	return out
}

// RegistryRecord is one live git project entry from registry.json.
type RegistryRecord struct {
	Key, Name, Path string
}

// Registered reads live git projects from registry.json in sorted key order; a missing registry returns nil, nil.
func (s *RouteState) Registered() ([]RegistryRecord, error) {
	raw, err := os.ReadFile(s.Registry)
	if errors.Is(err, os.ErrNotExist) {
		return nil, nil
	}
	if err != nil {
		return nil, err
	}
	var doc struct {
		Projects map[string]any `json:"projects"`
	}
	if err := json.Unmarshal(raw, &doc); err != nil {
		return nil, fmt.Errorf("%s does not read: %v", s.Registry, err)
	}
	var out []RegistryRecord
	for _, key := range slices.Sorted(maps.Keys(doc.Projects)) {
		rec, ok := doc.Projects[key].(map[string]any)
		if !ok || rec["kind"] != "git" || Truthy(rec["retired"]) {
			continue
		}
		name, _ := rec["name"].(string)
		if name == "" {
			name = key
		}
		path, _ := rec["path"].(string)
		out = append(out, RegistryRecord{Key: key, Name: name, Path: path})
	}
	return out, nil
}

// ProjectOf resolves the registered project served by root (direct checkout, linked worktree, or
// unambiguous remote identity, following up to 4 hops of local clones); "" when none matches.
func (s *RouteState) ProjectOf(root string) (string, error) {
	records, err := s.Registered()
	if err != nil {
		return "", err
	}
	type checkout struct{ real, name string }
	var checkouts []checkout
	byReal := map[string]string{}
	for _, rec := range records {
		if rec.Path == "" {
			continue
		}
		real := RealPath(rec.Path)
		if _, dup := byReal[real]; !dup {
			byReal[real] = rec.Name
			checkouts = append(checkouts, checkout{real, rec.Name})
		}
	}
	here := RealPath(root)
	for hop := 0; hop < projectHops; hop++ {
		if name, ok := byReal[here]; ok {
			return name, nil
		}
		common := CommonGitDir(here)
		if common != "" && filepath.Base(common) == ".git" {
			if name, ok := byReal[filepath.Dir(common)]; ok {
				return name, nil
			}
		}
		url := ""
		if common != "" {
			url = OriginURL(common)
		}
		norm := NormalizeRemote(url)
		if norm == "" {
			return "", nil
		}
		var same []string
		for _, c := range checkouts {
			if info, err := os.Stat(c.real); err == nil && info.IsDir() && ProjectIdentity(c.real) == norm {
				same = append(same, c.name)
			}
		}
		if len(same) == 0 && filepath.IsAbs(norm) {
			here = norm
			continue
		}
		if len(same) > 0 && !slices.ContainsFunc(same, func(n string) bool { return n != same[0] }) {
			return same[0], nil
		}
		return "", nil
	}
	return "", nil
}

// CommonGitDir returns the real path of the shared .git directory for root, resolving linked worktrees.
func CommonGitDir(root string) string {
	dot := filepath.Join(RealPath(root), ".git")
	info, err := os.Stat(dot)
	if err != nil {
		return ""
	}
	if info.IsDir() {
		return dot
	}
	if !info.Mode().IsRegular() {
		return ""
	}
	raw, err := routeReadHead(dot, 4096)
	if err != nil || !strings.HasPrefix(raw, "gitdir: ") {
		return ""
	}
	gitdir := strings.TrimSpace(strings.SplitN(strings.TrimPrefix(raw, "gitdir: "), "\n", 2)[0])
	if !filepath.IsAbs(gitdir) {
		gitdir = filepath.Join(filepath.Dir(dot), gitdir)
	}
	gitdir = RealPath(gitdir)
	if rel, err := routeReadHead(filepath.Join(gitdir, "commondir"), 4096); err == nil {
		return RealPath(filepath.Join(gitdir, strings.TrimSpace(rel)))
	}
	return gitdir
}

func routeReadHead(path string, n int) (string, error) {
	f, err := os.Open(path)
	if err != nil {
		return "", err
	}
	defer f.Close()
	buf := make([]byte, n)
	got, err := f.Read(buf)
	if err != nil && got == 0 {
		return "", err
	}
	return string(buf[:got]), nil
}

// OriginURL reads remote.origin.url from <common>/config.
func OriginURL(common string) string {
	raw, err := os.ReadFile(filepath.Join(common, "config"))
	if err != nil {
		return ""
	}
	wanted := false
	for _, line := range strings.Split(string(raw), "\n") {
		line = strings.TrimSpace(line)
		if strings.HasPrefix(line, "[") {
			wanted = line == `[remote "origin"]`
			continue
		}
		if name, value, _ := strings.Cut(line, "="); wanted && strings.TrimSpace(name) == "url" {
			return strings.TrimSpace(value)
		}
	}
	return ""
}

// NormalizeRemote normalizes git remote URLs (https/http/ssh/git, SCP user@host:path, local paths).
func NormalizeRemote(url string) string {
	u := strings.TrimSpace(url)
	if u == "" {
		return ""
	}
	u = remoteScheme.ReplaceAllString(u, "")
	if m := remoteSCP.FindStringSubmatch(u); m != nil {
		u = m[1] + "/" + m[2]
	}
	if at := strings.LastIndex(u, "@"); at >= 0 {
		u = u[at+1:]
	}
	if strings.HasPrefix(u, "/") || strings.HasPrefix(u, ".") || strings.HasPrefix(u, "~") {
		u = RealPath(ExpandUser(u))
	}
	u = strings.TrimRight(u, "/")
	u = strings.TrimSuffix(u, ".git")
	return strings.ToLower(u)
}

// ProjectIdentity returns the normalized origin URL, else the common gitdir, else RealPath(root).
func ProjectIdentity(root string) string {
	real := RealPath(root)
	common := CommonGitDir(real)
	if common != "" {
		if norm := NormalizeRemote(OriginURL(common)); norm != "" {
			return norm
		}
		return common
	}
	return real
}

// RealPath resolves symlinks where path exists, returning the absolute path otherwise.
func RealPath(path string) string {
	abs, err := filepath.Abs(path)
	if err != nil {
		return path
	}
	if real, err := filepath.EvalSymlinks(abs); err == nil {
		return real
	}
	return abs
}

// ExpandUser mirrors os.path.expanduser over HOME and os/user.
func ExpandUser(path string) string {
	if path == "" || path[0] != '~' {
		return path
	}
	i := strings.IndexByte(path, '/')
	if i < 0 {
		i = len(path)
	}
	var home string
	if i == 1 {
		if h, ok := os.LookupEnv("HOME"); ok {
			home = h
		} else if u, err := user.Current(); err == nil {
			home = u.HomeDir
		} else {
			return path
		}
	} else {
		u, err := user.Lookup(path[1:i])
		if err != nil {
			return path
		}
		home = u.HomeDir
	}
	home = strings.TrimRight(home, "/")
	if out := home + path[i:]; out != "" {
		return out
	}
	return "/"
}

// RepoOf returns the git toplevel of --repo (before --), else the working directory; "" outside a git repo.
func RepoOf(args []string) string {
	here := "."
	for i, word := range args {
		if word == "--" {
			break
		}
		if word == "--repo" && i+1 < len(args) {
			here = args[i+1]
		} else if v, ok := strings.CutPrefix(word, "--repo="); ok {
			here = v
		}
	}
	cmd := exec.Command("git", "-C", here, "rev-parse", "--show-toplevel")
	cmd.Env = append(os.Environ(), "GIT_CONFIG_GLOBAL=/dev/null")
	out, err := cmd.Output()
	if err != nil {
		return ""
	}
	return strings.TrimSpace(string(out))
}

// FlagValue returns the word after --name (or the value of --name=value) in args before any --.
func FlagValue(args []string, name string) string {
	prefix := "--" + name
	for i, word := range args {
		if word == "--" {
			break
		}
		if word == prefix && i+1 < len(args) {
			return args[i+1]
		}
		if v, ok := strings.CutPrefix(word, prefix+"="); ok {
			return v
		}
	}
	return ""
}

// ------------------------------------------------------------------------------------------------- binding a project

// FabdName computes the canonical fabd project name for a new box-root enrollment.
func (s *RouteState) FabdName(project string) (string, error) {
	sum := sha256.Sum256([]byte(project))
	digest := strings.ToLower(strings.TrimRight(base32.StdEncoding.EncodeToString(sum[:]), "="))
	prefix, err := s.text(namePrefixKey, "")
	if err != nil {
		return "", err
	}
	if !fabdAtom.MatchString(prefix) || !fabdAtom.MatchString(prefix+digest) {
		return "", fmt.Errorf("%s must be an ATOM prefix that leaves room for a full SHA-256 digest", namePrefixKey)
	}
	if fabdAtom.MatchString(project) && !strings.HasPrefix(project, prefix) {
		return project, nil
	}
	return prefix + digest, nil
}

// BoxName returns the recorded fabd project name for project on root, else a new FabdName after
// checking that no sibling project on this box already recorded that same fabd name.
func (s *RouteState) BoxName(project, root string) (string, error) {
	held, err := s.RecordedName(project, root)
	if err != nil || held != "" {
		return held, err
	}
	name, err := s.FabdName(project)
	if err != nil {
		return "", err
	}
	others := map[string]bool{}
	for _, mark := range s.ProjectFiles(routeOnboardedFile) {
		others[filepath.Base(filepath.Dir(mark))] = true
	}
	records, err := s.Registered()
	if err != nil {
		return "", err
	}
	for _, rec := range records {
		others[rec.Name] = true
	}
	for _, other := range slices.Sorted(maps.Keys(others)) {
		if other == project {
			continue
		}
		if held, err := s.RecordedName(other, root); err != nil {
			return "", err
		} else if held == name {
			return "", fmt.Errorf("fabd project %s is already recorded for %s on this box; %s was not enrolled", name, other, project)
		}
	}
	return name, nil
}

func writeFileAtomic(path, tmpPrefix string, dirMode os.FileMode, data []byte) {
	dir := filepath.Dir(path)
	if os.MkdirAll(dir, dirMode) != nil {
		return
	}
	tmp, err := os.CreateTemp(dir, tmpPrefix)
	if err != nil {
		return
	}
	_, werr := tmp.Write(data)
	if cerr := tmp.Close(); werr != nil || cerr != nil || os.Rename(tmp.Name(), path) != nil {
		os.Remove(tmp.Name())
	}
}

// Onboard calls fabd's idempotent project.onboard through root and writes fabd-onboarded.json on success.
// Returns a non-empty refusal message on failure.
func (s *RouteState) Onboard(project, root, name string) string {
	binding, err := Bind(root)
	if err != nil {
		return fmt.Sprintf("the fabd the box root %s binds did not onboard %s (%v); nothing was sent", root, project, err)
	}
	reply, err := Call(binding, Request{Op: "project.onboard", Fields: map[string]any{"project": name, "repo": name}},
		"", onboardTimeout)
	var refused *Refused
	var already *Unchanged
	if errors.As(err, &refused) {
		return fmt.Sprintf("fabd refused to onboard %s through the box root %s: %v", project, root, refused)
	}
	if errors.As(err, &already) {
		reply, err = map[string]any{"unchanged": already.Line}, nil
	}
	if err != nil {
		return fmt.Sprintf("the fabd the box root %s binds did not onboard %s (%v); nothing was sent", root, project, err)
	}
	mark := filepath.Join(s.FabHome, project, routeOnboardedFile)
	doc, _ := json.Marshal(map[string]any{
		"root":      RealPath(root),
		"project":   name,
		"t":         float64(time.Now().UnixNano()) / 1e9,
		"onboarded": Truthy(reply["onboarded"]),
	})
	writeFileAtomic(mark, ".onboarded-", 0o755, doc)
	return ""
}

// Resolve resolves (root, bound env, refusal, error) for project, onboarding through box root when onboardProject is true.
func (s *RouteState) Resolve(project string, onboardProject bool) (string, map[string]string, string, error) {
	return s.ResolveBinding(project, onboardProject, onboardProject)
}

// ResolveBinding resolves (root, bound env, refusal, error) for project. canonicalName computes FABD_PROJECT/FABD_REPO
// for a box root; onboardProject additionally calls project.onboard.
func (s *RouteState) ResolveBinding(project string, canonicalName, onboardProject bool) (string, map[string]string, string, error) {
	route, err := s.text(routeKey, project)
	if err != nil {
		return "", nil, "", err
	}
	if !slices.Contains(routeRouted, route) {
		return "", nil, fmt.Sprintf("%s's fabd.route reads %q, which no door serves now: set test or land", project, route), nil
	}
	own, err := s.RootOf(project)
	if err != nil {
		return "", nil, "", err
	}
	if HoldsClient(own) {
		return own, nil, "", nil
	}
	box, err := s.BoxRoot()
	if err != nil {
		return "", nil, "", err
	}
	if !HoldsClient(box) {
		return "", nil, fmt.Sprintf("%s has no fabd client root of its own (%s), and the box root %s holds no %s: enroll this box "+
			"once (`python3 -I scripts/fabd_enroll.py enroll --fleet-home FLEET_HOME` from the release, with "+
			"fabd_node.onboard_fleets naming its fleet), or enroll %s by hand", project, own, box, routeClientFile, project), nil
	}
	if !canonicalName {
		return box, nil, "", nil
	}
	name, err := s.BoxName(project, box)
	if err != nil {
		return "", nil, "", err
	}
	if onboardProject {
		if refused := s.Onboard(project, box, name); refused != "" {
			return "", nil, refused, nil
		}
	}
	return box, map[string]string{"FABD_PROJECT": name, "FABD_REPO": name}, "", nil
}

// --------------------------------------------------------------------------------------- call rewrites & classifiers

// CheckPartialEnv returns a refusal message if FABD_TOKEN_FILE, FABD_PROJECT or FABD_REPO is set with no root or socket.
func CheckPartialEnv(lookup func(string) string) string {
	var partial []string
	for _, name := range routePartialEnv {
		if lookup(name) != "" {
			partial = append(partial, name)
		}
	}
	if len(partial) > 0 {
		return fmt.Sprintf("fab: REFUSED: %s is set with no FABD_CLIENT_ROOT or FABD_SOCKET; nothing was sent", strings.Join(partial, ", "))
	}
	return ""
}

func beforeDash(args []string) []string {
	if at := slices.Index(args, "--"); at >= 0 {
		return args[:at]
	}
	return args
}

// JobNamed returns the first fabd job id (job_<24hex>) in args[1:] before any --.
func JobNamed(args []string) string {
	words := beforeDash(args)
	for _, word := range words[min(1, len(words)):] {
		if fabdJobID.MatchString(word) {
			return word
		}
	}
	return ""
}

// NamesAJob reports whether a status command names one job (--job ID, or a second positional word).
func NamesAJob(args []string) bool {
	var words []string
	for i := 1; i < len(args); i++ {
		word := args[i]
		if word == "--job" || strings.HasPrefix(word, "--job=") {
			return true
		}
		// fab status --waits --window-min M --until T: each flag's value is no job word.
		if word == "--limit" || word == "--client-root" || word == "--project" || word == "--window-min" || word == "--until" {
			i++
			continue
		}
		if !strings.HasPrefix(word, "-") {
			words = append(words, word)
		}
	}
	return len(words) >= 2
}

// HostForm rewrites `NODE test|build|run ARGS` and `NODE [FLAGS] -- CMD` to `VERB --host NODE [--strict WHY] ...`.
// Returns nil for any other argument line.
func HostForm(args []string) []string {
	if len(args) < 2 || strings.HasPrefix(args[0], "-") || slices.Contains(RouteDispatchVerbs, args[0]) ||
		slices.Contains(RouteJobReads, args[0]) || slices.Contains(RouteNodeReads, args[0]) ||
		slices.Contains(RouteSelfReads, args[0]) || slices.Contains(RouteWorkflowVerbs, args[0]) {
		return nil
	}
	var verb string
	var rest []string
	switch {
	case args[1] == "test" || args[1] == "build" || args[1] == "run":
		verb, rest = args[1], args[2:]
	case args[1] == "--" || strings.HasPrefix(args[1], "-") && slices.Contains(args[2:], "--"):
		verb, rest = "test", args[1:]
	default:
		return nil
	}
	return append(append([]string{verb}, RouteNodePin(args[0], rest)...), rest...)
}

// RouteNodePin returns the --host pin flags for a host-first verb, adding --strict unless --strict or --fallback is present.
func RouteNodePin(node string, rest []string) []string {
	flags := beforeDash(rest)
	if slices.Contains(flags, "--strict") || slices.Contains(flags, "--fallback") {
		return []string{"--host", node}
	}
	return []string{"--host", node, "--strict", "named node in the verb"}
}

// RoleForm asks fabd's node.pin whether --host WORD (before --) is a role; if so, replaces --host WORD (and --strict WHY before --) with --role WORD.
func RoleForm(line []string, root string) []string {
	if len(line) == 0 || (line[0] != "test" && line[0] != "build" && line[0] != "run") {
		return nil
	}
	rest := line[1:]
	beforeDash, tail := rest, []string(nil)
	if cut := slices.Index(rest, "--"); cut >= 0 {
		beforeDash, tail = rest[:cut], rest[cut:]
	}
	at := slices.Index(beforeDash, "--host")
	if at < 0 || at+1 >= len(beforeDash) {
		return nil
	}
	word := beforeDash[at+1]
	binding, err := Bind(root)
	if err != nil {
		return nil
	}
	reply, err := Call(binding, Request{Op: "node.pin", Fields: map[string]any{"word": word}}, "", nodePinTimeout)
	if err != nil || Str(reply["kind"]) != "role" {
		return nil
	}
	kept := append(append([]string(nil), beforeDash[:at]...), beforeDash[at+2:]...)
	if s := slices.Index(kept, "--strict"); s >= 0 {
		kept = append(kept[:s:s], kept[min(s+2, len(kept)):]...)
	}
	out := append([]string{line[0], "--role", word}, kept...)
	return append(out, tail...)
}

func (s *RouteState) ModuleRunner(line []string, project string) ([]string, string, error) {
	cut := slices.Index(line, "--")
	if cut < 0 {
		return line, "", nil
	}
	command := line[cut+1:]
	if len(command) != 3 || command[0] != "bash" || command[1] != "-c" || !strings.Contains(command[2], engineMark) {
		return line, "", nil
	}
	value, err := s.Setting(moduleRunnerKey, project)
	if err != nil {
		return nil, "", err
	}
	list, _ := value.([]any)
	if len(list) == 0 {
		return line, "", nil
	}
	words := make([]string, 0, len(list))
	for _, w := range list {
		word, _ := w.(string)
		if !runnerWord.MatchString(word) {
			return nil, fmt.Sprintf("%s for %s holds %q, which early's module step cannot carry unquoted; set words of %s only",
				moduleRunnerKey, project, word, runnerWord.String()), nil
		}
		words = append(words, word)
	}
	found := len(engineStep.FindAllStringIndex(command[2], -1))
	if found != 1 || strings.Count(command[2], engineModuleRun) != 1 {
		return nil, fmt.Sprintf("%s is set for %s, and this early module job's engine step is not the one shape the hop swaps "+
			"(%d found), so its engine's verdict would stand for the project's tests. Nothing ran. Roll back: drop %s from "+
			"<fab home>/%s/settings.json", moduleRunnerKey, project, found, moduleRunnerKey, project), nil
	}
	runner := strings.Join(words, " ")
	script := engineStep.ReplaceAllStringFunc(command[2], func(hit string) string {
		m := engineStep.FindStringSubmatch(hit)
		return "timeout " + m[1] + " " + m[2] + " " + runner + ` "$1"` + m[3]
	})
	fmt.Fprintf(s.stderr(), "fab: %s for %s: each module runs under `%s`, not early's engine (its LANDFAST-ENGINE line names "+
		"what was shipped and checked, not what ran)\n", moduleRunnerKey, project, runner)
	return append(append(append([]string(nil), line[:cut+1]...), "bash", "-c"), script), "", nil
}

// NamedOwnProject returns --project P (before --) when P is a valid project ATOM (not _global) holding its own client root.
func (s *RouteState) NamedOwnProject(line []string) string {
	named := FlagValue(line, "project")
	if named == "" || !fabdAtom.MatchString(named) || slices.Contains(routeNotProjects, named) {
		return ""
	}
	own, err := s.RootOf(named)
	if err != nil || !HoldsClient(own) {
		return ""
	}
	return named
}

// --------------------------------------------------------------------------------------- root discovery & job probing

// ReadRoot returns the first enrolled root for node-wide reads: project's own root, box root, then any enrolled door.
func (s *RouteState) ReadRoot(project string) (string, error) {
	var roots []string
	if project != "" {
		own, err := s.RootOf(project)
		if err != nil {
			return "", err
		}
		roots = append(roots, own)
	}
	box, err := s.BoxRoot()
	if err != nil {
		return "", err
	}
	roots = append(append(roots, box), s.EnrolledRoots()...)
	if i := slices.IndexFunc(roots, HoldsClient); i >= 0 {
		return roots[i], nil
	}
	return "", nil
}

// EnrolledRoots returns enrolled client roots under FabHome, deduplicated to one root per distinct fabd door.
func (s *RouteState) EnrolledRoots() []string {
	paths := s.ProjectFiles("fabd-client", routeClientFile)
	slices.Sort(paths)
	var out []string
	seen := map[string]bool{}
	for _, path := range paths {
		var conf map[string]any
		if readJSONFile(path, &conf) != nil {
			continue
		}
		var where string
		if door, ok := conf["gateway"].(map[string]any); ok {
			where = fmt.Sprintf("gateway\x00%v\x00%v", door["host"], door["port"])
		} else {
			where = fmt.Sprintf("socket\x00%v", conf["socket"])
		}
		if !seen[where] {
			seen[where] = true
			out = append(out, filepath.Dir(path))
		}
	}
	return out
}

// OwnProject returns the calling working directory's registered project, or "".
func (s *RouteState) OwnProject() string {
	if checkout := RepoOf(nil); checkout != "" {
		if project, err := s.ProjectOf(checkout); err == nil {
			return project
		}
	}
	return ""
}

// AskedProjects returns candidate projects in discovery order: own, projects with default roots,
// settings files or onboarding records, registered projects, and "" (host default).
func (s *RouteState) AskedProjects(own string) []string {
	dirOf := func(paths []string, up int) []string {
		var out []string
		for _, path := range paths {
			dir := path
			for i := 0; i < up; i++ {
				dir = filepath.Dir(dir)
			}
			out = append(out, filepath.Base(dir))
		}
		slices.Sort(out)
		return out
	}
	list := []string{own}
	list = append(list, dirOf(s.ProjectFiles("fabd-client", routeClientFile), 2)...)
	list = append(list, dirOf(s.ProjectFiles("settings.json"), 1)...)
	list = append(list, dirOf(s.ProjectFiles(routeOnboardedFile), 1)...)
	var registered []string
	if records, err := s.Registered(); err == nil {
		for _, rec := range records {
			registered = append(registered, rec.Name)
		}
	}
	slices.Sort(registered)
	list = append(list, registered...)
	var out []string
	seen := map[string]bool{}
	for _, project := range list {
		if project != "" && !slices.Contains(routeNotProjects, project) && !seen[project] {
			seen[project] = true
			out = append(out, project)
		}
	}
	return append(out, "")
}

// JobRootBinding is one candidate (root, FABD_PROJECT/FABD_REPO env overlay) for job-root discovery.
type JobRootBinding struct {
	Root  string
	Bound map[string]string
}

type routeRootGroup struct {
	root     string
	variants []JobRootBinding
	lead     *JobRootBinding
}

const (
	probeHeld = iota
	probeRefused
	probeSilent
	probeAbsent
	probeNotFound
)

// RootHolding finds the enrolled client root (and optional box-root project binding) holding job.
// Asks the job-roots index's root and project first, then named's binding (the call's --project; "" asks the calling
// checkout's project), then bounded parallel probes over remaining distinct roots (retrying silent roots with
// patience), recording each hit in the index on return.
func (s *RouteState) RootHolding(job, named string) (string, map[string]string) {
	own := named
	if own == "" {
		own = s.OwnProject()
	}
	type candidate struct {
		real string
		JobRootBinding
	}
	var ordered []candidate
	seen := map[[2]string]bool{}
	for _, project := range s.AskedProjects(own) {
		root, err := s.RootOf(project)
		if err != nil {
			name := project
			if name == "" {
				name = "the host"
			}
			fmt.Fprintf(s.stderr(), "fab: %s's %s does not read (%v), so its client root is not asked for %s\n", name, clientRootKey, err, job)
			continue
		}
		candidates := []JobRootBinding{{Root: root, Bound: map[string]string{}}}
		if box, err := s.BoxRoot(); err == nil {
			if project == "" {
				candidates = append(candidates, JobRootBinding{Root: box, Bound: map[string]string{}})
			} else if name, err := s.RecordedName(project, box); err == nil && name != "" {
				candidates = append(candidates, JobRootBinding{Root: box, Bound: map[string]string{"FABD_PROJECT": name, "FABD_REPO": name}})
			}
		}
		for _, c := range candidates {
			if !HoldsClient(c.Root) {
				continue
			}
			key := [2]string{RealPath(c.Root), c.Bound["FABD_PROJECT"]}
			if seen[key] {
				continue
			}
			seen[key] = true
			ordered = append(ordered, candidate{key[0], c})
		}
	}
	if len(ordered) == 0 {
		return "", nil
	}
	groups := map[string]*routeRootGroup{}
	var order []string
	for _, c := range ordered {
		g, ok := groups[c.real]
		if !ok {
			g = &routeRootGroup{root: c.Root}
			groups[c.real] = g
			order = append(order, c.real)
		}
		if len(c.Bound) > 0 {
			g.variants = append(g.variants, c.JobRootBinding)
		}
	}
	split := -1
	index := jobIndexAt(s.FabHome)
	cachedRec, cachedOK, cachedFresh := lookupJobRootFreshAt(index, job)
	if cachedOK {
		rec := cachedRec
		if real := RealPath(rec.Root); groups[real] != nil {
			order = append([]string{real}, slices.DeleteFunc(order, func(r string) bool { return r == real })...)
			split = 1
			// The index's project is asked as it was recorded, whether or not a discovered variant spells it the same:
			// the submit path records fabd's canonical prj_ id, the variants carry onboarding names, and fabd reads both.
			if g := groups[real]; rec.Project != "" {
				g.lead = &JobRootBinding{Root: g.root, Bound: map[string]string{"FABD_PROJECT": rec.Project, "FABD_REPO": firstNonEmpty(rec.Repo, rec.Project)}}
				g.variants = slices.DeleteFunc(g.variants, func(v JobRootBinding) bool { return v.Bound["FABD_PROJECT"] == rec.Project })
			}
		}
	}
	if split < 0 && len(order) > 1 && own != "" {
		if root, err := s.RootOf(own); err == nil && order[0] == RealPath(root) {
			split = 1
		}
	}
	// A --project bound only through the box root is that root's lead, asked before its unbound ask and the other
	// bindings, as an index record is: the caller named where the job lives.
	if split < 0 && named != "" {
		if box, err := s.BoxRoot(); err == nil {
			real := RealPath(box)
			if g := groups[real]; g != nil {
				if name, err := s.RecordedName(named, box); err == nil && name != "" {
					if i := slices.IndexFunc(g.variants, func(v JobRootBinding) bool { return v.Bound["FABD_PROJECT"] == name }); i >= 0 {
						lead := g.variants[i]
						g.lead = &lead
						g.variants = slices.Delete(g.variants, i, i+1)
						order = append([]string{real}, slices.DeleteFunc(order, func(r string) bool { return r == real })...)
						split = 1
					}
				}
			}
		}
	}
	roots := make([]*routeRootGroup, 0, len(order))
	for _, real := range order {
		roots = append(roots, groups[real])
	}
	workers := s.probeLimit(probeWorkersKey, 4, 1)
	boundMax := s.probeLimit(boundMaxKey, 8, 0)
	batches := [][]*routeRootGroup{roots}
	if split >= 0 {
		batches = [][]*routeRootGroup{roots[:split], roots[split:]}
	}
	var hit *JobRootBinding
	var silent []*routeRootGroup
	var notes []string
	for _, batch := range batches {
		found, quiet, said := probeOrdered(batch, job, probeFast, workers, boundMax)
		silent = append(silent, quiet...)
		notes = append(notes, said...)
		if hit = found; hit != nil {
			break
		}
	}
	if hit == nil && len(silent) > 0 {
		found, _, said := probeOrdered(silent, job, probePatience, workers, boundMax)
		hit = found
		notes = append(notes, said...)
	}
	if hit != nil {
		hitAbs, absErr := filepath.Abs(hit.Root)
		if !(cachedOK && cachedFresh && absErr == nil && jobRecordMatches(cachedRec, hitAbs, hit.Bound["FABD_PROJECT"], hit.Bound["FABD_REPO"])) {
			if err := recordJobRootAt(index, job, hit.Root, hit.Bound["FABD_PROJECT"], hit.Bound["FABD_REPO"]); err != nil {
				fmt.Fprintf(s.stderr(), "fab: %s found under %s, but the job-roots index did not take it (%v)\n", job, hit.Root, err)
			}
		}
		return hit.Root, hit.Bound
	}
	said := map[string]bool{}
	for _, note := range notes {
		if !said[note] {
			said[note] = true
			fmt.Fprintln(s.stderr(), note)
		}
	}
	return "", nil
}

func (s *RouteState) probeLimit(key string, fallback, floor int) int {
	value, err := s.Setting(key, "")
	if err != nil {
		fmt.Fprintf(s.stderr(), "fab: %s does not read (%v), so job-root discovery takes %d\n", key, err, fallback)
		return fallback
	}
	n, ok := value.(json.Number)
	if !ok {
		return fallback
	}
	v, err := strconv.Atoi(n.String())
	if err != nil || v < floor {
		return fallback
	}
	return v
}

func probeOrdered(roots []*routeRootGroup, job string, timeout time.Duration, workers, boundMax int) (*JobRootBinding, []*routeRootGroup, []string) {
	type result struct {
		hit     *JobRootBinding
		verdict int
		note    string
	}
	results := make([]result, len(roots))
	var wg sync.WaitGroup
	slots := make(chan struct{}, max(1, min(workers, len(roots))))
	for i, g := range roots {
		wg.Add(1)
		go func() {
			defer wg.Done()
			slots <- struct{}{}
			defer func() { <-slots }()
			hit, verdict, note := probeRoot(g, job, timeout, workers, boundMax)
			results[i] = result{hit, verdict, note}
		}()
	}
	wg.Wait()
	var silent []*routeRootGroup
	var notes []string
	for i, r := range results {
		if r.hit != nil {
			return r.hit, silent, notes
		}
		if r.verdict == probeSilent {
			silent = append(silent, roots[i])
		}
		if r.note != "" {
			notes = append(notes, r.note)
		}
	}
	return nil, silent, notes
}

func probeRoot(g *routeRootGroup, job string, timeout time.Duration, workers, boundMax int) (*JobRootBinding, int, string) {
	// missing: every binding asked so far answered NOT_FOUND, so the note says not found, never refused.
	quiet, elsewhere, missing := false, false, true
	if g.lead != nil {
		verdict := probeJobRoot(*g.lead, job, timeout)
		switch verdict {
		case probeHeld:
			return g.lead, probeHeld, ""
		case probeSilent:
			return nil, probeSilent, ""
		case probeRefused:
			elsewhere = true
		}
		missing = missing && verdict == probeNotFound
		// An indexed binding still counts toward the per-root budget on a miss: a responsive root is asked at most
		// 1 + routewrap.job_root_bound_max times a pass before any sweep (a silent root's patience pass asks again).
		boundMax = max(0, boundMax-1)
	}
	unbound := JobRootBinding{Root: g.root, Bound: map[string]string{}}
	verdict := probeJobRoot(unbound, job, timeout)
	missing = missing && verdict == probeNotFound
	switch verdict {
	case probeHeld:
		return &unbound, probeHeld, ""
	case probeSilent:
		return nil, probeSilent, ""
	}
	asked := g.variants[:min(boundMax, len(g.variants))]
	for _, v := range asked {
		verdict := probeJobRoot(v, job, timeout)
		missing = missing && verdict == probeNotFound
		switch verdict {
		case probeHeld:
			held := v
			return &held, probeHeld, ""
		case probeSilent:
			quiet = true
		case probeRefused:
			elsewhere = true
		}
	}
	rest := g.variants[len(asked):]
	note := ""
	switch {
	case len(rest) > 0 && elsewhere:
		// fabd said the job exists under a project none of the first boundMax bindings names: ask the rest.
		hit, silent := sweepVariants(rest, job, timeout, workers)
		if hit != nil {
			return hit, probeHeld, ""
		}
		quiet = quiet || silent
		note = fmt.Sprintf("fab: %s holds %s under a project none of its %d project bindings can read", g.root, job, len(g.variants))
	case len(rest) > 0 && missing:
		note = fmt.Sprintf("fab: %s: %s not found under %d of its %d project bindings; the other %d are not asked (%s)",
			g.root, job, len(asked), len(g.variants), len(rest), boundMaxKey)
	case len(rest) > 0:
		note = fmt.Sprintf("fab: %s refused %s unbound and under %d of its %d project bindings; the other %d are not asked (%s)",
			g.root, job, boundMax, len(g.variants), len(rest), boundMaxKey)
	}
	if quiet {
		return nil, probeSilent, note
	}
	return nil, probeRefused, note
}

// sweepVariants asks every variant, workers at a time, and stops at the first that holds the job.
func sweepVariants(variants []JobRootBinding, job string, timeout time.Duration, workers int) (*JobRootBinding, bool) {
	var next atomic.Int64
	var found atomic.Pointer[JobRootBinding]
	var silent atomic.Bool
	var wg sync.WaitGroup
	for range max(1, min(workers, len(variants))) {
		wg.Add(1)
		go func() {
			defer wg.Done()
			for found.Load() == nil {
				i := int(next.Add(1)) - 1
				if i >= len(variants) {
					return
				}
				switch probeJobRoot(variants[i], job, timeout) {
				case probeHeld:
					held := variants[i]
					found.CompareAndSwap(nil, &held)
				case probeSilent:
					silent.Store(true)
				}
			}
		}()
	}
	wg.Wait()
	return found.Load(), silent.Load()
}

func probeJobRoot(b JobRootBinding, job string, timeout time.Duration) int {
	if !HoldsClient(b.Root) {
		return probeAbsent
	}
	binding, err := Bind(b.Root)
	if err != nil {
		return probeAbsent
	}
	if len(b.Bound) > 0 {
		binding.Project, binding.Repo = b.Bound["FABD_PROJECT"], b.Bound["FABD_REPO"]
	}
	_, err = Call(binding, Request{Op: "job.get", Fields: map[string]any{"project": binding.Project, "job": job}}, "", timeout)
	var unreachable *Unreachable
	var refused *Refused
	switch {
	case err == nil:
		return probeHeld
	case errors.As(err, &unreachable):
		return probeSilent
	case binding.Project != "" && errors.As(err, &refused) && refused.Code == "FORBIDDEN" && refused.Detail == "DENIED":
		return probeRefused
	case binding.Project != "" && errors.As(err, &refused) && refused.Code == "NOT_FOUND":
		return probeNotFound
	}
	return probeAbsent
}

// --------------------------------------------------------------------------------------- unified routing decision API

type RouteOptions struct {
	ReleaseTree string
	LookupEnv   func(string) string
	Stderr      io.Writer
	// DeferSubmitOnboard lets the native submission parser refuse before onboarding a box project.
	DeferSubmitOnboard bool
}

// RouteDecision is the outcome of front routing for one fab invocation.
// If ExitCode != 0, nothing should be dispatched: print Refusal to stderr and exit ExitCode.
// Otherwise Line is the (possibly host/role/module-runner rewritten) argument list and Env holds
// the environment overlays (FABD_CLIENT_ROOT, optional FABD_PROJECT/FABD_REPO, FABD_DIALECT, FABD_EXIT_UNKNOWN).
type RouteDecision struct {
	Line     []string
	Root     string
	Bound    map[string]string
	Env      map[string]string
	ExitCode int
	Refusal  string
	// Onboard is non-nil when a native submit must onboard after its local admission checks.
	Onboard func() string
}

func routeRefusal(code int, format string, args ...any) *RouteDecision {
	return &RouteDecision{ExitCode: code, Refusal: fmt.Sprintf(format, args...)}
}

func routeAsksHelp(words []string) bool {
	head := beforeDash(words)
	return (len(words) > 0 && words[0] == "help") || slices.Contains(head, "--help") || slices.Contains(head, "-h")
}

// RouteEnv overlays set onto baseEnv (removing replaced keys and appending sorted non-empty entries).
func RouteEnv(baseEnv []string, set map[string]string) []string {
	env := make([]string, 0, len(baseEnv)+len(set))
	for _, kv := range baseEnv {
		if name, _, _ := strings.Cut(kv, "="); set[name] == "" {
			env = append(env, kv)
		}
	}
	for _, name := range slices.Sorted(maps.Keys(set)) {
		if set[name] != "" {
			env = append(env, name+"="+set[name])
		}
	}
	return env
}

func (s *RouteState) clientDecision(line []string, root string, bound map[string]string, runnerDialect bool) *RouteDecision {
	env := map[string]string{}
	if root != "" {
		env["FABD_CLIENT_ROOT"] = root
	}
	for name, value := range bound {
		if value != "" {
			env[name] = value
		}
	}
	if runnerDialect {
		unknown, err := RouteUnknownExit(s.Tree)
		if err != nil {
			return routeRefusal(2, "fab: %s does not read: %v; nothing was sent", computeUnknownExitKey, err)
		}
		env["FABD_DIALECT"] = "runner"
		env["FABD_EXIT_UNKNOWN"] = strconv.Itoa(unknown)
	}
	return &RouteDecision{Line: line, Root: root, Bound: bound, Env: env}
}

func (s *RouteState) resolveDispatch(line []string) *RouteDecision {
	project := s.NamedOwnProject(line)
	var err error
	if project == "" {
		if checkout := RepoOf(line); checkout != "" {
			project, err = s.ProjectOf(checkout)
		}
	}
	if err == nil && project == "" {
		project, err = s.text(unregisteredKey, "")
	}
	var root, refused string
	var bound map[string]string
	deferOnboard := s.deferSubmitOnboard && slices.Contains([]string{"test", "build", "run"}, line[0])
	if err == nil {
		broker := len(line) == 4 && line[0] == "test" && line[1] == "--repo" && line[3] == "--rung-wait-broker"
		root, bound, refused, err = s.ResolveBinding(project, true, !broker && !deferOnboard)
		deferOnboard = deferOnboard && !broker
	}
	if err != nil {
		return routeRefusal(2, "fab: REFUSED: the front could not read this call's project, route or client root (%v); nothing was sent", err)
	}
	if refused == "" {
		if line, refused, err = s.ModuleRunner(line, project); err != nil {
			return routeRefusal(2, "fab: %s for %s does not read (%v); nothing was sent", moduleRunnerKey, project, err)
		}
	}
	if refused != "" {
		return routeRefusal(2, "fab: REFUSED: %s", refused)
	}
	if role := RoleForm(line, root); role != nil {
		line = role
	}
	decision := s.clientDecision(line, root, bound, true)
	if decision.ExitCode == 0 && deferOnboard && bound != nil {
		decision.Onboard = func() string { return s.Onboard(project, root, bound["FABD_PROJECT"]) }
	}
	return decision
}

func (s *RouteState) resolveNodeRead(args []string) *RouteDecision {
	project := ""
	var err error
	if checkout := RepoOf(args); checkout != "" {
		project, err = s.ProjectOf(checkout)
	}
	root := ""
	if err == nil {
		root, err = s.ReadRoot(project)
	}
	if err != nil {
		return routeRefusal(2, "fab: REFUSED: the front could not read a fabd client root (%v)", err)
	}
	if root == "" {
		return routeRefusal(2, "fab: REFUSED: no fabd client root under this box's fab home binds a fabd, so `fab %s` has nothing to "+
			"read: enroll the box root (%s) or a project", args[0], boxRootKey)
	}
	return s.clientDecision(args, root, nil, true)
}

func (s *RouteState) resolveReadJob(job string, args []string) *RouteDecision {
	named := FlagValue(args, "project")
	if !fabdAtom.MatchString(named) || slices.Contains(routeNotProjects, named) {
		named = ""
	}
	held, bound := s.RootHolding(job, named)
	if held != "" {
		return s.clientDecision(args, held, bound, true)
	}
	unknown, err := RouteUnknownExit(s.Tree)
	if err != nil {
		unknown = 2
	}
	return routeRefusal(unknown, "fab: UNKNOWN: no enrolled fabd client root could read %s; nothing was sent", job)
}

func checkRouteStart(args []string, lookup func(string) string) *RouteDecision {
	if len(args) == 0 {
		return &RouteDecision{ExitCode: 2}
	}
	if lookup == nil {
		lookup = os.Getenv
	}
	if msg := CheckPartialEnv(lookup); msg != "" {
		return &RouteDecision{ExitCode: 2, Refusal: msg}
	}
	return nil
}

func (s *RouteState) ResolveNative(args []string, lookup func(string) string) *RouteDecision {
	if stop := checkRouteStart(args, lookup); stop != nil {
		return stop
	}
	if job := JobNamed(args); job != "" && (slices.Contains(RouteJobReads, args[0]) || args[0] == "job") {
		return s.resolveReadJob(job, args)
	}
	if slices.Contains(RouteJobReads, args[0]) || slices.Contains(RouteNodeReads, args[0]) {
		return s.resolveNodeRead(args)
	}
	return s.resolveDispatch(args)
}

func (s *RouteState) resolveJobRead(args []string) *RouteDecision {
	if job := JobNamed(args); job != "" {
		return s.resolveReadJob(job, args)
	}
	if args[0] == "status" && !NamesAJob(args) {
		return s.resolveNodeRead(args)
	}
	return routeRefusal(2, "fab %s: name a fabd job (job_ and 24 hex); a early runner's job is not read in fleet 0.1", args[0])
}

func (s *RouteState) ResolveServe(args []string, lookup func(string) string) *RouteDecision {
	if stop := checkRouteStart(args, lookup); stop != nil {
		return stop
	}
	if slices.Contains(RouteJobReads, args[0]) {
		return s.resolveJobRead(args)
	}
	if slices.Contains(RouteNodeReads, args[0]) {
		return s.resolveNodeRead(args)
	}
	line := args
	if !slices.Contains(RouteDispatchVerbs, args[0]) {
		if line = HostForm(args); line == nil {
			return routeRefusal(2, "fab %s: not in fleet 0.1 yet", args[0])
		}
	}
	return s.resolveDispatch(line)
}

func (s *RouteState) ResolveBind(args []string, lookup func(string) string) *RouteDecision {
	if stop := checkRouteStart(args, lookup); stop != nil {
		return stop
	}
	word := "fab " + args[0]
	if args[0] == "pr" {
		word = "fleet pr"
	}
	project := FlagValue(args, "project")
	if project == "" {
		var named []string
		if args[0] == "land" {
			if repo := FlagValue(args, "repo"); repo != "" {
				named = []string{"--repo", repo}
			}
		}
		if checkout := RepoOf(named); checkout != "" {
			found, err := s.ProjectOf(checkout)
			if err != nil {
				return routeRefusal(2, "fab: REFUSED: the front could not read this call's project or client root (%v); nothing was sent", err)
			}
			project = found
		}
	}
	if project == "" {
		if args[0] == "book" {
			root, err := s.BoxRoot()
			if err != nil {
				return routeRefusal(2, "fab: REFUSED: the front could not read this box's fabd client root (%v); nothing was sent", err)
			}
			if !HoldsClient(root) {
				return routeRefusal(2, "fab book: REFUSED: the box root %s holds no %s: enroll this box once (`python3 -I "+
					"scripts/fabd_enroll.py enroll --fleet-home FLEET_HOME` from the release, with fabd_node.onboard_fleets "+
					"naming its fleet), or bind a root with --client-root", root, routeClientFile)
			}
			return s.clientDecision(args, root, nil, false)
		}
		cwd, _ := os.Getwd()
		return routeRefusal(2, "%s: REFUSED: %s is no registered project's checkout, so no fabd binds this call: run it from the "+
			"project's checkout, or name --project or --client-root", word, cwd)
	}
	if !validProjectSegment(project) || slices.Contains(routeNotProjects, project) {
		return routeRefusal(2, "%s: REFUSED: invalid project name %q; nothing was sent", word, project)
	}
	root, bound, refused, err := s.Resolve(project, !slices.Contains(RouteSelfReads, args[0]))
	if err != nil {
		return routeRefusal(2, "fab: REFUSED: the front could not read this call's project or client root (%v); nothing was sent", err)
	}
	if refused != "" {
		return routeRefusal(2, "fab: REFUSED: %s", refused)
	}
	return s.clientDecision(args, root, bound, false)
}

func ResolveCall(args []string, opts RouteOptions) *RouteDecision {
	if len(args) == 0 || routeAsksHelp(args[1:]) {
		return &RouteDecision{Line: args, Env: map[string]string{}}
	}
	lookup := opts.LookupEnv
	if lookup == nil {
		lookup = os.Getenv
	}
	root, explicit := lookup("FABD_CLIENT_ROOT"), false
	for i := 1; i < len(args) && args[i] != "--"; i++ {
		if args[i] == "--client-root" {
			if i+1 >= len(args) || strings.HasPrefix(args[i+1], "--") {
				return routeRefusal(2, "fab: --client-root needs a directory; nothing was sent")
			}
			root, explicit = args[i+1], true
			i++
		} else if v, ok := strings.CutPrefix(args[i], "--client-root="); ok {
			if v == "" || strings.HasPrefix(v, "--") {
				return routeRefusal(2, "fab: --client-root needs a directory; nothing was sent")
			}
			root, explicit = v, true
		}
	}
	if explicit || root != "" || lookup("FABD_SOCKET") != "" {
		line := args
		if hf := HostForm(args); hf != nil {
			line = hf
			if root != "" {
				if rf := RoleForm(line, root); rf != nil {
					line = rf
				}
			}
		}
		env := map[string]string{}
		if explicit {
			env["FABD_CLIENT_ROOT"] = root
		}
		return &RouteDecision{Line: line, Root: root, Env: env}
	}
	if msg := CheckPartialEnv(lookup); msg != "" {
		return &RouteDecision{ExitCode: 2, Refusal: msg}
	}
	s, err := NewRouteState(opts.ReleaseTree)
	if err != nil {
		return routeRefusal(2, "fab: REFUSED: the front could not read this call's homes (%v); nothing was sent", err)
	}
	if opts.Stderr != nil {
		s.Stderr = opts.Stderr
	}
	s.deferSubmitOnboard = opts.DeferSubmitOnboard
	verb := args[0]
	switch {
	case slices.Contains(RouteSelfReads, verb) || slices.Contains(RouteWorkflowVerbs, verb):
		return s.ResolveBind(args, lookup)
	case slices.Contains(RouteNodeReads, verb):
		return s.resolveNodeRead(args)
	case slices.Contains(RouteJobReads, verb):
		return s.resolveJobRead(args)
	case verb == "job":
		if job := JobNamed(args); job != "" {
			return s.resolveReadJob(job, args)
		}
		return s.resolveDispatch(args)
	case slices.Contains(RouteDispatchVerbs, verb):
		return s.resolveDispatch(args)
	default:
		if hf := HostForm(args); hf != nil {
			return s.resolveDispatch(hf)
		}
		return &RouteDecision{Line: args, Env: map[string]string{}}
	}
}
