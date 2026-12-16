package main

// A project's fab verbs to its fabd, one project at a time (meld-1794018186 P5).
//
// routes.json routes a verb for every project at once, and a fab verb routed here reaches fabd only for a caller whose
// environment already binds one (FABD_CLIENT_ROOT or FABD_SOCKET); every other caller gets the old release. So routing
// `fab land` new would move nobody, or, once briefs bind a client root, every project the brief reaches. The estate's
// enrollment file, <fleet home>/_global/fabd-routes.json, binds a project instead:
//
//	{"projects": {"project": {"remote": "github.com/example/project", "client_root": "/abs/dir", "verbs": ["fab land"]}}}
//
// A call of a listed verb from a checkout whose origin is that remote (host/owner/name, however the URL spells it) runs with
// that client root bound; any other checkout keeps the old release. This only picks a client root: the binding's project and
// repo, and fabd's own checks of who may land what where, stay the authority. The shape is the old tree's per-project
// `fabd.route` setting (fab/fabdroute.py), whose client roots this file names.
//
// It refuses rather than guess: a partial binding in the environment (FABD_TOKEN_FILE, FABD_PROJECT or FABD_REPO with no client
// root or socket, which fabd's bind would later mix with whatever root it is given), an enrollment that won't read, two projects
// naming one remote, or an enrolled client root with no fabd-client.json.

import (
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"regexp"
	"slices"
	"sort"
	"strings"

	"github.com/akapug/fleet/client/internal/envhome"
)

const fabRoutesFile = "fabd-routes.json"

// fabPartialEnv are the binding names fabd's bind honours beside a client root or socket, never alone.
var fabPartialEnv = []string{"FABD_TOKEN_FILE", "FABD_PROJECT", "FABD_REPO"}

type fabEnrollment struct {
	Remote     string   `json:"remote"`
	ClientRoot string   `json:"client_root"`
	Verbs      []string `json:"verbs"`
}

// fabBinding says whether a fab verb has a fabd to go to: a bound environment, or the checkout's enrolled project, whose client
// root it then binds. An error is a refusal the caller prints.
func fabBinding(product, verb, route string, args []string) (bool, error) {
	if product == "fab" && localFabVerb(verb) {
		return false, nil // these owners never need a fabd or its project enrollment
	}
	if fabBound() {
		return true, nil
	}
	// A verb this front serves by its own handler binds nothing, except one the compiled client serves too (`fab land`, whose
	// script, land/lander.py, hands a bound caller to fabd's land): its enrollment still picks the client root.
	_, here := routeHandlers[verb]
	if product != "fab" || route != routeNew || here && !fabVerbs[verb] || nativeCompute(verb) {
		// Compute's existing resolver owns project settings, remote/worktree
		// identity and box mappings. Do not substitute this land enrollment file.
		return false, nil
	}
	var partial []string
	for _, name := range fabPartialEnv {
		if os.Getenv(name) != "" {
			partial = append(partial, name)
		}
	}
	if len(partial) > 0 {
		return false, fmt.Errorf("%s is set with no FABD_CLIENT_ROOT or FABD_SOCKET, so which fabd it binds is not known: "+
			"set a client root, or unset it", strings.Join(partial, " and "))
	}
	// Exact fabc child routes still use their noun's project enrollment, as
	// they did before routes.json named the child separately. Script owners
	// such as fab ci trunk returned above and never borrow that enrollment.
	if fabVerbs[verb] {
		verb = strings.Join(strings.Fields(verb)[:2], " ")
	}
	root, err := enrolledRoot(verb, args)
	if err != nil || root == "" {
		return false, err
	}
	if err := os.Setenv("FABD_CLIENT_ROOT", root); err != nil {
		return false, err
	}
	return true, nil
}

// enrolledRoot is the client root of the project the checkout belongs to when it enrolled `verb`, "" when none did.
func enrolledRoot(verb string, args []string) (string, error) {
	global, err := envhome.GlobalDir()
	if err != nil {
		return "", nil
	}
	path := filepath.Join(global, fabRoutesFile)
	raw, err := os.ReadFile(path)
	if errors.Is(err, os.ErrNotExist) {
		return "", nil
	}
	if err != nil {
		return "", fmt.Errorf("%s does not read: %v", path, err)
	}
	var doc struct {
		Projects map[string]fabEnrollment `json:"projects"`
	}
	if err := json.Unmarshal(raw, &doc); err != nil {
		return "", fmt.Errorf("%s does not read: %v", path, err)
	}
	remote := repositoryOf(checkoutRemote(repoArg(args)))
	if remote == "" {
		return "", nil
	}
	var names []string
	for name, row := range doc.Projects {
		if repositoryOf(row.Remote) == remote && slices.Contains(row.Verbs, verb) {
			names = append(names, name)
		}
	}
	sort.Strings(names)
	switch {
	case len(names) == 0:
		return "", nil
	case len(names) > 1:
		return "", fmt.Errorf("%s enrolls %s for %s in projects %s; one remote is one project", path, verb, remote, strings.Join(names, ", "))
	}
	row := doc.Projects[names[0]]
	if !filepath.IsAbs(row.ClientRoot) {
		return "", fmt.Errorf("%s: project %s's client_root %q is not an absolute directory", path, names[0], row.ClientRoot)
	}
	if info, err := os.Stat(filepath.Join(row.ClientRoot, "fabd-client.json")); err != nil || !info.Mode().IsRegular() {
		return "", fmt.Errorf("%s routes %s for project %s to %s, which holds no fabd-client.json", path, verb, names[0], row.ClientRoot)
	}
	return row.ClientRoot, nil
}

// repoArg is the checkout a command line is about: --repo before any `--`, else the working directory.
func repoArg(args []string) string {
	for i, arg := range args {
		if arg == "--" {
			break
		}
		if arg == "--repo" && i+1 < len(args) {
			return args[i+1]
		}
		if v, ok := strings.CutPrefix(arg, "--repo="); ok {
			return v
		}
	}
	return "."
}

func checkoutRemote(dir string) string {
	out, err := exec.Command("git", "-C", dir, "remote", "get-url", "origin").Output()
	if err != nil {
		return ""
	}
	return strings.TrimSpace(string(out))
}

var (
	scpURL    = regexp.MustCompile(`^(?:[^@/]+@)?([^:/]+):(.+)$`)
	schemeURL = regexp.MustCompile(`^[a-z][a-z0-9+.-]*://(?:[^@/]+@)?([^/:]+)(?::\d+)?/(.+)$`)
)

// repositoryOf is host/owner/name, however a URL spells it (fabd/forges.py `repository`); "" for a path or anything else.
func repositoryOf(url string) string {
	url = strings.TrimSpace(url)
	var host, path string
	if m := schemeURL.FindStringSubmatch(url); m != nil {
		host, path = m[1], m[2]
	} else if m := scpURL.FindStringSubmatch(url); m != nil && !strings.Contains(m[1], "/") {
		host, path = m[1], m[2]
	} else if parts := strings.SplitN(url, "/", 2); len(parts) == 2 && strings.Contains(parts[0], ".") && !strings.HasPrefix(url, "/") {
		host, path = parts[0], parts[1]
	} else {
		return ""
	}
	path = strings.TrimSuffix(strings.TrimSuffix(path, "/"), ".git")
	segments := strings.Split(path, "/")
	if len(segments) != 2 || segments[0] == "" || segments[1] == "" || segments[0] == ".." || segments[1] == ".." {
		return ""
	}
	return strings.ToLower(host) + "/" + segments[0] + "/" + segments[1]
}
