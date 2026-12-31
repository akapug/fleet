package main


import (
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
	"regexp"
	"slices"
	"sort"
	"strconv"
	"strings"
	"syscall"

	"github.com/akapug/fleet/client/internal/envhome"
	"github.com/akapug/fleet/client/internal/fabd"
	"github.com/akapug/fleet/client/internal/procs"
)

// The words routewrap.py names (VERBS, READS, NODE_READS, SELF_READS), the files and keys it reads, exported from
// internal/fabd; the forms and atoms only this front's refusals name stay here.
var (
	fabdProjectID    = regexp.MustCompile(`^prj_[0-9a-f]+$`)
	routeReadForms   = []string{"config", "job", "capacity"}
	routeNotProjects = []string{"_global"}
)

const (
	routeClientFile    = "fabd-client.json"
	routeOnboardedFile = "fabd-onboarded.json"
	boundMaxKey        = "routewrap.job_root_bound_max"
)

// ---------------------------------------------------------------------------------------- projects, roots and records

// namedProjectKnown reports whether a named --project is one the registry knows. A read of an
// unknown name answers "no project named X; known: ..." with exit 2 and writes nothing; it never
// onboards. A call that names no project is not checked here: it falls to the unregistered
// project and onboards that, as before (the first fab test in a new repository still onboards).
func namedProjectKnown(s *fabd.RouteState, project string) (bool, error) {
	records, err := s.Registered()
	if err != nil {
		return false, err
	}
	// No list (another machine, a new user): nothing to compare with, so fabd answers.
	if len(records) == 0 {
		return true, nil
	}
	for _, rec := range records {
		if rec.Name == project {
			return true, nil
		}
	}
	var authored struct {
		Projects map[string]struct{ Aliases []string } `json:"projects"`
	}
	raw, err := os.ReadFile(filepath.Join(s.FabHome, envhome.Global, "registry-authored.json"))
	if err == nil && json.Unmarshal(raw, &authored) == nil {
		for _, rec := range authored.Projects {
			if slices.Contains(rec.Aliases, project) {
				return true, nil
			}
		}
	}
	return false, nil
}

// knownProjectNames lists the registry's project names for a refusal's "known:" tail.
func knownProjectNames(s *fabd.RouteState) []string {
	records, err := s.Registered()
	if err != nil {
		return nil
	}
	names := make([]string, 0, len(records))
	for _, rec := range records {
		names = append(names, rec.Name)
	}
	return names
}

func readRefusesUnknownProject(s *fabd.RouteState, args []string) bool {
	if !slices.Contains(routeReadForms, args[0]) {
		return false
	}
	named := fabd.FlagValue(args, "project")
	// A project id is never refused here: the registry carries no ids, so fabd itself answers for it. The release
	// follower names its project so.
	if named == "" || fabdProjectID.MatchString(named) || slices.Contains(routeNotProjects, named) {
		return false
	}
	known, err := namedProjectKnown(s, named)
	if err != nil || known {
		return false
	}
	routeRefuse(2, "fab: no project named %s; known: %s", named, strings.Join(knownProjectNames(s), ", "))
	return true
}

// ------------------------------------------------------------------------------------------------ the three call kinds

// computeNative is routewrap.py native for an unbound compute call (execFabc's verbs): never returns.
func computeNative(release string, args []string) {
	s := routeStateOrExit(release)
	if stop := fabd.CheckRouteStart(args, os.Getenv); stop != nil {
		routeRefuse(stop.ExitCode, "%s", stop.Refusal)
	}
	if readRefusesUnknownProject(s, args) {
		return
	}
	if job := fabd.JobNamed(args); job != "" && (slices.Contains(fabd.RouteJobReads, args[0]) || args[0] == "job") {
		readJob(s, job, args)
	}
	if slices.Contains(fabd.RouteJobReads, args[0]) || slices.Contains(fabd.RouteNodeReads, args[0]) {
		nodeRead(s, args)
	}
	dispatch(s, args)
}

// computeServe is routewrap.py --serve, the call a wraps row gives the hop (a host-first line, a job read): never returns.
func computeServe(release string, args []string) {
	s := routeStateOrExit(release)
	if stop := fabd.CheckRouteStart(args, os.Getenv); stop != nil {
		routeRefuse(stop.ExitCode, "%s", stop.Refusal)
	}
	if readRefusesUnknownProject(s, args) {
		return
	}
	// These reports parse their own explicit root. Do not require a second, enrolled
	// box root or resolve a --job filter against a different server first.
	if args[0] == "status" && carriesAny(args[1:], []string{"--client-root"}) {
		runClient(s, args, map[string]string{})
	}
	if slices.Contains(fabd.RouteJobReads, args[0]) {
		if job := fabd.JobNamed(args); job != "" {
			readJob(s, job, args)
		}
	}
	if slices.Contains(fabd.RouteNodeReads, args[0]) || args[0] == "status" && !fabd.NamesAJob(args) {
		nodeRead(s, args)
	}
	line := args
	if !slices.Contains(fabd.RouteDispatchVerbs, args[0]) {
		line = fabd.HostForm(args)
	}
	if line == nil && slices.Contains(fabd.RouteJobReads, args[0]) {
		routeRefuse(2, "fab %s: name a fabd job (job_ and 24 hex); legacy runner jobs are not read here", args[0])
	}
	if line == nil {
		routeRefuse(2, "fab %s: not in fleet 0.1 yet", args[0])
	}
	dispatch(s, line)
}

// nodeAddTakesNoBinding reports whether this call is `fab node add`, whose --project words are the machine's list of
// whose jobs may run there and not this call's project: the binding is the folder one stands in's.
func nodeAddTakesNoBinding(args []string) bool {
	return args[0] == "node" && len(args) > 1 && args[1] == "add"
}

// computeBind is routewrap.py bind_workflow for an unbound workflow, node or identity verb (bindHops): the project the
// call names (--project), else its checkout's (`fab land`'s --repo), bound through resolve; never returns. A trunk
// declaration is the one form still written by Python, and says so.
func computeBind(release string, args []string) {
	if len(args) > 1 && args[0] == "trunk" && args[1] == "declare" {
		script := filepath.Join(release, bindHopFile)
		fmt.Fprintf(os.Stderr, "fab trunk declare: handled via %s --bind\n", bindHopFile)
		err := syscall.Exec(script, append([]string{script, "--bind", "--"}, args...), os.Environ())
		routeFail("cannot exec %s, which writes the trunk declaration: %v", script, err)
	}
	s := routeStateOrExit(release)
	word := "fab " + args[0]
	if args[0] == "pr" {
		word = "fleet pr"
	}
	project := fabd.FlagValue(args, "project")
	if nodeAddTakesNoBinding(args) {
		project = ""
	}
	if project == "" {
		var named []string
		if args[0] == "land" {
			if repo := fabd.FlagValue(args, "repo"); repo != "" {
				named = []string{"--repo", repo}
			}
		}
		if checkout := fabd.RepoOf(named); checkout != "" {
			found, err := s.ProjectOf(checkout)
			if err != nil {
				routeRefuse(2, "fab: REFUSED: the front could not read this call's project or client root (%v); nothing was sent", err)
			}
			project = found
		}
	}
	if project == "" {
		if args[0] == "book" {
			computeBoxBook(s, args)
		}
		cwd, _ := os.Getwd()
		if nodeAddTakesNoBinding(args) {
			// Its --project words are not a binding, so naming one here would only send the call on to be refused again.
			routeRefuse(2, "%s: REFUSED: %s is no registered project's checkout, so no fabd binds this call: run it from "+
				"the project's folder, or name --client-root. Its --project words say whose jobs may run on the machine, "+
				"not who asks", word, cwd)
		}
		routeRefuse(2, "%s: REFUSED: %s is no registered project's checkout, so no fabd binds this call: run it from the "+
			"project's checkout, or name --project or --client-root", word, cwd)
	}
	// A read of a named project the registry does not know says so and never onboards it.
	// computeBind serves every bindHop verb (fab book, fab gc, fab maint, ...), most of them writes;
	// readRefusesUnknownProject checks args[0] against routeReadForms, so only the reading forms
	// are refused here and a write keeps its path exactly as it was.
	if readRefusesUnknownProject(s, args) {
		return
	}
	canonical := !slices.Contains(fabd.RouteSelfReads, args[0])
	onboard := canonical && !isConfigRead(args)
	root, bound, refused, err := s.ResolveBinding(project, canonical, onboard)
	if err != nil {
		routeRefuse(2, "fab: REFUSED: the front could not read this call's project or client root (%v); nothing was sent", err)
	}
	if refused != "" {
		routeRefuse(2, "fab: REFUSED: %s", refused)
	}
	set := map[string]string{"FABD_CLIENT_ROOT": root}
	for name, value := range bound {
		set[name] = value
	}
	binary := filepath.Join(s.Tree, fabcBinary)
	err = syscall.Exec(binary, append([]string{"fabc"}, args...), procs.ForChild(routeEnv(set)))
	routeFail("cannot exec %s: %v", binary, err)
}

// computeBoxBook is the one binding a booking takes: a box, not a project. `fab book` reserves cores on a node, and its
// op reads no project at all (rust/crates/fleetd-fab/src/server.rs op_node_book takes host and params only), so a booking
// belongs to the one fabd of this hub: the box root (fabd.box_client_root, else <fab home>/_global/fabd-client). The pure
// Go client's own routing resolves `fab book` that way already (fabd.ResolveBind); this gives the front the same answer, and
// never returns.
func computeBoxBook(s *fabd.RouteState, args []string) {
	root, err := s.BoxRoot()
	if err != nil {
		routeRefuse(2, "fab: REFUSED: the front could not read this box's fabd client root (%v); nothing was sent", err)
	}
	if !fabd.HoldsClient(root) {
		routeRefuse(2, "%s", fabd.BoxBookRefusal(root))
	}
	set := map[string]string{"FABD_CLIENT_ROOT": root}
	binary := filepath.Join(s.Tree, fabcBinary)
	err = syscall.Exec(binary, append([]string{"fabc"}, args...), procs.ForChild(routeEnv(set)))
	routeFail("cannot exec %s: %v", binary, err)
}

// settingsRoot is the client root `fab whoami` binds here (the checkout's project, else the box), for the fab settings only
// fabd reads; "" when none is found: every other key needs none, so nothing is refused here.
func settingsRoot(release string) string {
	if slices.ContainsFunc(fabd.RoutePartialEnv, func(name string) bool { return os.Getenv(name) != "" }) {
		return ""
	}
	s, err := routeStateOrErr(release)
	if err != nil {
		return ""
	}
	if checkout := fabd.RepoOf(nil); checkout != "" {
		if project, err := s.ProjectOf(checkout); err != nil {
			return ""
		} else if project != "" {
			root, _, refused, err := s.Resolve(project, false)
			if err != nil || refused != "" {
				return ""
			}
			return root
		}
	}
	if box, err := s.BoxRoot(); err == nil && fabd.HoldsClient(box) {
		return box
	}
	return ""
}

func routeStateOrExit(release string) *fabd.RouteState {
	s, err := routeStateOrErr(release)
	if err != nil {
		routeRefuse(2, "fab: REFUSED: the front could not read this call's homes (%v); nothing was sent", err)
	}
	s.OnboardViaFront = frontOnboard
	return s
}

func routeStateOrErr(release string) (*fabd.RouteState, error) {
	return fabd.NewRouteState(release)
}

func routeRefuse(code int, format string, args ...any) {
	fmt.Fprintf(os.Stderr, format+"\n", args...)
	os.Exit(code)
}

// isConfigRead reports whether a `fab config ...` call is read-only (`get` or bare `fab config`),
// so binding a known project through the box root never triggers `project.onboard`.
func isConfigRead(args []string) bool {
	if len(args) == 0 || args[0] != "config" {
		return false
	}
	for i := 1; i < len(args); i++ {
		w := args[i]
		if w == "--" {
			break
		}
		if strings.HasPrefix(w, "--") {
			if !strings.Contains(w, "=") && i+1 < len(args) {
				i++
			}
			continue
		}
		return w == "get"
	}
	return true
}

// ------------------------------------------------------------------------------------------------- binding a project

// dispatch is routewrap.py dispatch: the line's project (its --project with a root of its own, its checkout's, else the
// unregistered project) bound through resolve; never returns.
func dispatch(s *fabd.RouteState, line []string) {
	project := s.NamedOwnProject(line)
	var err error
	if project == "" {
		var why *fabd.NoProject
		checkout := fabd.RepoOf(line)
		if checkout != "" {
			project, why, err = matchProject(s, checkout)
		}
		if err == nil && project == "" {
			project = fabd.UnregisteredProject
			if why != nil && fabd.FlagValue(line, "project") == "" {
				why.SayOnce(os.Stderr, s.FabHome, checkout)
			}
		}
	}
	var root, refused string
	var bound map[string]string
	if err == nil {
		broker := len(line) == 4 && line[0] == "test" && line[1] == "--repo" && line[3] == "--rung-wait-broker"
		root, bound, refused, err = s.ResolveBinding(project, true, !broker)
	}
	if err != nil {
		routeRefuse(2, "fab: REFUSED: the front could not read this call's project, route or client root (%v); nothing was sent", err)
	}
	if refused == "" {
		if line, refused, err = s.ModuleRunner(line, project); err != nil {
			routeRefuse(2, "fab: %s for %s does not read (%v); nothing was sent", fabd.ModuleRunnerKey, project, err)
		}
	}
	if refused != "" {
		routeRefuse(2, "fab: REFUSED: %s", refused)
	}
	if role := fabd.RoleForm(line, root); role != nil {
		line = role
	}
	set := map[string]string{"FABD_CLIENT_ROOT": root}
	for name, value := range bound {
		set[name] = value
	}
	runClient(s, line, set)
}

// matchProject is fabd.MatchProject over this front's registry read (its fleetd.sock fallback included).
func matchProject(s *fabd.RouteState, root string) (string, *fabd.NoProject, error) {
	records, err := s.Registered()
	if err != nil {
		return "", nil, err
	}
	name, why := fabd.MatchProject(records, root)
	return name, why, nil
}

// nodeRead is routewrap.py node_read: capacity, nodes or a bare status through one root that binds a fabd.
func nodeRead(s *fabd.RouteState, args []string) {
	project := ""
	var err error
	if checkout := fabd.RepoOf(args); checkout != "" {
		project, err = s.ProjectOf(checkout)
	}
	root := ""
	if err == nil {
		root, err = s.ReadRoot(project)
	}
	if err != nil {
		routeRefuse(2, "fab: REFUSED: the front could not read a fabd client root (%v)", err)
	}
	if root == "" {
		routeRefuse(2, "fab: REFUSED: no fabd client root under this box's fab home binds a fabd, so `fab %s` has nothing to "+
			"read: enroll the box root (%s) or a project", args[0], fabd.BoxRootKey)
	}
	runClient(s, args, map[string]string{"FABD_CLIENT_ROOT": root})
}

// runClient is routewrap.py run_client: the one client a release carries with the runner dialect and the setting's
// unknown exit; never returns. (The Python client this used to name for "what only it serves" left the release:
// cmd/fabclient serves that grammar, and scripts/stage-fleetd stages no second fab client.)
func runClient(s *fabd.RouteState, line []string, set map[string]string) {
	set["FABD_DIALECT"] = "runner"
	set["FABD_EXIT_UNKNOWN"] = strconv.Itoa(fabd.RouteUnknownExitCode)
	env := routeEnv(set)
	binary := filepath.Join(s.Tree, fabcBinary)
	err := syscall.Exec(binary, append([]string{binary}, line...), procs.ForChild(env))
	routeFail("cannot exec %s: %v", binary, err)
}

// routeEnv is the process environment with the names in set laid over it.
func routeEnv(set map[string]string) []string {
	env := make([]string, 0, len(os.Environ())+len(set))
	for _, kv := range os.Environ() {
		if name, _, _ := strings.Cut(kv, "="); set[name] == "" {
			env = append(env, kv)
		}
	}
	names := make([]string, 0, len(set))
	for name := range set {
		names = append(names, name)
	}
	sort.Strings(names)
	for _, name := range names {
		if set[name] != "" {
			env = append(env, name+"="+set[name])
		}
	}
	return env
}

// envLookup reads an environment list as os.LookupEnv reads the process's.
func envLookup(environ []string) func(string) (string, bool) {
	vars := make(map[string]string, len(environ))
	for _, kv := range environ {
		if name, value, found := strings.Cut(kv, "="); found {
			if _, seen := vars[name]; !seen {
				vars[name] = value
			}
		}
	}
	return func(name string) (string, bool) {
		v, ok := vars[name]
		return v, ok
	}
}

// ------------------------------------------------------------------------------------------------ a job's own root

// readJob is routewrap.py's job read: the root holding the job, its client bound there; UNKNOWN when none reads it.
func readJob(s *fabd.RouteState, job string, args []string) {
	named := fabd.FlagValue(args, "project")
	if !fabd.IsValidProjectAtom(named) || slices.Contains(routeNotProjects, named) {
		named = ""
	}
	// The index says where this job was sent or last found, and a job does not move: the client's own read is the ask.
	// Asking first cost one more ssh, its bridge on the server and the threads for both, on every job verb.
	held, bound, indexed := s.IndexedRoot(job, named)
	if !indexed {
		held, bound = s.RootHolding(job, named)
	}
	if held != "" {
		set := map[string]string{"FABD_CLIENT_ROOT": held}
		for name, value := range bound {
			set[name] = value
		}
		runClient(s, args, set)
	}
	fmt.Fprintf(os.Stderr, "fab: UNKNOWN: no enrolled fabd client root could read %s; nothing was sent\n", job)
	os.Exit(fabd.RouteUnknownExitCode)
}
