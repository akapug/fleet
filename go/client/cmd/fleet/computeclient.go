package main


import (
	"fmt"
	"os"
	"path/filepath"
	"slices"
	"strconv"
	"strings"
)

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

// computeUnknownExitCode is the exit a routed call's UNKNOWN result ends on.
const computeUnknownExitCode = 90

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
	bound["FABD_DIALECT"] = "runner"
	bound["FABD_EXIT_UNKNOWN"] = strconv.Itoa(computeUnknownExitCode)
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
		fmt.Fprintf(os.Stderr, "fab: %s runs the Python client (bin/fabc): %s\n", line[0], why)
	}
	shim := filepath.Join(tree, "bin", "fabc")
	return shim, append([]string{shim}, line...), env, "", true
}

func computeAsksHelp(words []string) bool {
	return asksHelp(words) || len(words) > 0 && words[0] == "help"
}

func computeCompiledPrior(tree string, line []string, lookup func(string) string) (string, string) {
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
		if slices.Contains(nativeComputeOptions, name) || slices.Contains(pythonComputeWords, name) {
			return "", name + " is served by the Python client only (fabd/clientpick.py)"
		}
	}
	if info, err := os.Stat(binary); err != nil || !info.Mode().IsRegular() || info.Mode().Perm()&0o111 == 0 {
		return "", "this release carries no executable bin/fabc-client"
	}
	return binary, ""
}
