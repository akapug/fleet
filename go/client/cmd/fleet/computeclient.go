package main

// The native compute verbs' own client, chosen here for every call that needs no project resolved: a help ask, and a call
// that binds its own fabd (FABD_CLIENT_ROOT, FABD_SOCKET, or --client-root DIR). Until 12-02 each of these started
// fabd/routewrap.py --native, a Python start whose only work was to exec this same client (the removal witness counted 13
// such starts, one per native verb's --help). The hop still resolves an unbound call's project, job or node read.

import (
	"bytes"
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
	"slices"
	"strconv"
	"strings"

	"github.com/akapug/fleet/client/internal/envhome"
	"github.com/akapug/fleet/client/internal/fabsettings"
)

// compiledComputeVerbs, nativeComputeOptions and pythonComputeWords are fabd/clientpick.py's COMPILED_VERBS,
// NATIVE_OPTIONS and PYTHON_WORDS: which client a fab call runs. tests/fabd/test_compute_client_front.py holds them equal.
var (
	compiledComputeVerbs = []string{"test", "build", "run", "jest", "vitest", "js", "land", "agreement", "job", "config",
		"status", "tail", "capacity", "whoami", "log", "logs", "kill", "nodes", "artifacts"}
	nativeComputeOptions = []string{"--min-core-speed", "--isolated-limits", "--isolated-toolchain", "--isolated-sockets",
		"--hub-port", "--fab-source", "--fab-source-repo", "--fab-source-commit", "--fab-source-tree", "--gate-authority",
		"--gate-request-key", "--gate-expected-tree", "--gate-identity-json", "--gate-queue-s", "--gate-execution-s",
		"--gate-label", "--gate-class"}
	pythonComputeWords = []string{"--input", "--input-follow-outside", "--artifact", "--state", "--patch",
		"--again", "--steps", "--only"}
)

// computeUnknownExitKey is the fleet setting a routed call's UNKNOWN result exits on (fabd/routewrap.py UNKNOWN_EXIT_KEY).
const computeUnknownExitKey = "fabd_route.unknown_exit"

// computeDirect is what the front execs for a native compute call that resolves nothing (fabd/routewrap.py native's
// first answers): ok false leaves the call to the hop; refusal non-empty is a usage refusal, exit 2, nothing sent.
func computeDirect(release string, line []string, environ []string) (binary string, argv, env []string, refusal string, ok bool) {
	if len(line) == 0 {
		return "", nil, nil, "", false
	}
	found := envLookup(environ)
	lookup := func(name string) string { value, _ := found(name); return value }
	bound := map[string]string{}
	if !computeAsksHelp(line[1:]) {
		root, explicit := lookup("FABD_CLIENT_ROOT"), false
		for i := 1; i < len(line) && line[i] != "--"; i++ {
			if line[i] != "--client-root" {
				continue
			}
			if i+1 >= len(line) || strings.HasPrefix(line[i+1], "--") {
				return "", nil, nil, "fab: --client-root needs a directory; nothing was sent", true
			}
			root, explicit = line[i+1], true
		}
		if explicit {
			bound["FABD_CLIENT_ROOT"] = root
		}
		if root == "" && lookup("FABD_SOCKET") == "" {
			return "", nil, nil, "", false // unbound: the hop resolves its project (or refuses a partial binding by name)
		}
	}
	tree, err := filepath.EvalSymlinks(release)
	if err != nil {
		return "", nil, nil, fmt.Sprintf("fab: this release (%s) does not resolve: %v; nothing was sent", release, err), true
	}
	unknown, err := computeUnknownExit(tree)
	if err != nil {
		return "", nil, nil, fmt.Sprintf("fab: %s does not read: %v; nothing was sent", computeUnknownExitKey, err), true
	}
	bound["FABD_DIALECT"] = "runner"
	bound["FABD_EXIT_UNKNOWN"] = strconv.Itoa(unknown)
	env = make([]string, 0, len(environ)+len(bound))
	for _, kv := range environ {
		if name, _, _ := strings.Cut(kv, "="); bound[name] == "" {
			env = append(env, kv)
		}
	}
	for _, name := range []string{"FABD_CLIENT_ROOT", "FABD_DIALECT", "FABD_EXIT_UNKNOWN"} {
		if value := bound[name]; value != "" {
			env = append(env, name+"="+value)
		}
	}
	if compiled, why := computeCompiled(tree, line, lookup); compiled != "" {
		return compiled, append([]string{compiled}, line...), env, "", true
	} else {
		// The Python client serves the rest (fabd/client.py through bin/fabc): a job carrying DATA or artifacts, a rare option.
		fmt.Fprintf(os.Stderr, "fab: %s runs the Python client (bin/fabc): %s\n", line[0], why)
	}
	shim := filepath.Join(tree, "bin", "fabc")
	return shim, append([]string{shim}, line...), env, "", true
}

// computeAsksHelp is fabd/clientpick.py asks_help: --help or -h before any --, or help as the first word.
func computeAsksHelp(words []string) bool {
	return asksHelp(words) || len(words) > 0 && words[0] == "help"
}

// computeCompiled is fabd/clientpick.py compiled: the compiled client's path for `fab LINE`, or "" and why the Python client
// serves it.
func computeCompiled(tree string, line []string, lookup func(string) string) (string, string) {
	binary := filepath.Join(tree, "bin", "fabc-client")
	flags := line[1:]
	if at := slices.Index(line, "--"); at >= 0 {
		flags = line[1:at]
	}
	if !slices.Contains(compiledComputeVerbs, line[0]) {
		return "", "the compiled client serves no " + line[0]
	}
	if lookup("FAB_MIN_CORE_SPEED") != "" {
		return "", "FAB_MIN_CORE_SPEED is set, and only the Python client reads it"
	}
	for _, word := range flags {
		name, _, _ := strings.Cut(word, "=")
		if slices.Contains(nativeComputeOptions, name) || slices.Contains(pythonComputeWords, word) {
			return "", name + " is served by the Python client only (fabd/clientpick.py)"
		}
	}
	if info, err := os.Stat(binary); err != nil || !info.Mode().IsRegular() || info.Mode().Perm()&0o111 == 0 {
		return "", "this release carries no executable bin/fabc-client"
	}
	return binary, ""
}

// computeUnknownExit is fabd/routewrap.py setting(UNKNOWN_EXIT_KEY): the fleet home's flat override when the catalog's
// law takes it (a whole number within the entry's floor and ceiling), else the catalog's default.
func computeUnknownExit(tree string) (int, error) {
	entry, err := fabsettings.CatalogEntry(filepath.Join(tree, "fleetd", "defaults.json"), computeUnknownExitKey)
	if err != nil {
		return 0, err
	}
	var law struct {
		Type    string       `json:"type"`
		Default json.Number  `json:"default"`
		Min     json.Number  `json:"min"`
		Max     *json.Number `json:"max"`
	}
	decoder := json.NewDecoder(bytes.NewReader(entry))
	decoder.UseNumber()
	if err := decoder.Decode(&law); err != nil || law.Type != "int" {
		return 0, fmt.Errorf("its catalog entry is not an int setting")
	}
	fallback, err := strconv.Atoi(law.Default.String())
	if err != nil {
		return 0, fmt.Errorf("its catalog default %q is not a whole number", law.Default)
	}
	global, err := envhome.GlobalDir()
	if err != nil {
		return fallback, nil
	}
	raw, err := os.ReadFile(filepath.Join(global, "settings.json"))
	if err != nil {
		return fallback, nil
	}
	var flat map[string]json.RawMessage
	if json.Unmarshal(raw, &flat) != nil {
		return fallback, nil
	}
	value, err := strconv.Atoi(strings.TrimSpace(string(flat[computeUnknownExitKey])))
	if err != nil {
		return fallback, nil // absent, or not a whole number: the catalog's law refuses it
	}
	if floor, err := strconv.Atoi(law.Min.String()); err != nil || value < floor {
		return fallback, nil
	}
	if law.Max != nil {
		if ceiling, err := strconv.Atoi(law.Max.String()); err != nil || value > ceiling {
			return fallback, nil
		}
	}
	return value, nil
}
