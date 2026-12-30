package main

// `fab init-local`: one Fab set-up command for a fresh install, replacing the seven admin steps
// (fabd init, serve, project.add, repo.add, client-init, principal.add/key.add, grant.add).
//
//	fab init-local [--project NAME] [--state-root DIR]
//
// It keeps a fresh install's Fab where everything else of a fresh install lives, under ~/.fab:
//
//   - fabd's state root is ~/.fab/fabd (created with `fabd init --if-absent`; fabd's production-root
//     refusal lets exactly this one folder under ~/.fab through, daemon.rs installs_own_fabd);
//   - fabd is started serving it (detached, log ~/.fab/fabd/fabd.log) when nothing answers on its socket;
//   - a project and repository are added (PROJECT, else the registered project of the current checkout,
//     else unregisteredProject, scratch — the same project an unbound `fab test` routes to);
//   - a client root ~/.fab/<project>/fabd-client is bound by `fabd client-init` with a key of its own, and
//     that key is enrolled as the local principal with a grant on the project and repo. That client root is
//     where the compiled client looks for the project's fabd with no environment set (fabd.client_root
//     empty -> <fab home>/<project>/fabd-client), so `fab test -- CMD` works from the checkout at once.
//
// Running it twice changes nothing: a host already set up (the marker <client root>/.init-local.json is
// there and fabd answers) only checks that fabd answers.

import (
	"encoding/json"
	"flag"
	"fmt"
	"io"
	"os"
	"os/exec"
	"os/user"
	"path/filepath"
	"regexp"
	"strings"
	"syscall"
	"time"

	"github.com/akapug/fleet/client/internal/envhome"
	"github.com/akapug/fleet/client/internal/fabd"
	"github.com/akapug/fleet/client/internal/proto"
	"github.com/akapug/fleet/client/internal/terminal"
)

const initLocalUsage = `usage: fab init-local [--project NAME] [--state-root DIR] [--yes]
Sets up Fab on this machine in one command: creates fabd's data folder (~/.fab/fabd), starts it, adds this
checkout's project and a client key for it under ~/.fab/<project>/fabd-client, and prints the command that runs
a job. The first time it also looks at this computer (Linux) and says what it is good for: your yes, or --yes, sets how
much memory and how many threads Fab leaves to you and your agents. Safe to run again: nothing changes when the set up is
already there.`

// Test seams: the release this binary runs from, the process runner, the detached start and the clock.
var (
	initLocalRelease = ownRelease
	initLocalRun     = initLocalExec
	initLocalStart   = initLocalServe
	initLocalTimeout = 30 * time.Second
)

// initLocalExec runs one command with env, returning its combined output and error.
func initLocalExec(env []string, name string, args ...string) (string, error) {
	cmd := exec.Command(name, args...)
	cmd.Env = env
	cmd.Stdin = nil
	out, err := cmd.CombinedOutput()
	return string(out), err
}

// initLocalServe starts `fabd --state-root ROOT serve` detached (its own session, output to log), or nil when
// that already failed.
func initLocalServe(bin, root string, log io.Writer) error {
	cmd := exec.Command(bin, "--state-root", root, "serve")
	cmd.Stdin = nil
	cmd.Stdout = log
	cmd.Stderr = log
	cmd.Env = os.Environ()
	cmd.SysProcAttr = &syscall.SysProcAttr{Setsid: true}
	return cmd.Start()
}

// principalName is the local principal's name: the login user, cut to fabd's ATOM grammar (a letter or digit
// first, then letters, digits, dot, underscore or dash, at most 64), else "me".
func principalName(username string) string {
	var b strings.Builder
	for _, r := range username {
		switch {
		case r >= 'a' && r <= 'z' || r >= 'A' && r <= 'Z' || r >= '0' && r <= '9' || r == '.' || r == '_' || r == '-':
			b.WriteRune(r)
		default:
			b.WriteByte('-')
		}
	}
	out := strings.Trim(b.String(), "._-")
	if out == "" {
		return "me"
	}
	if len(out) > 64 {
		out = out[:64]
	}
	return out
}

// loginUser is the OS account name of this process, "" when it does not read.
func loginUser() string {
	if u, err := user.Current(); err == nil && u.Username != "" {
		name := u.Username
		if i := strings.LastIndexAny(name, `\/`); i >= 0 {
			name = name[i+1:]
		}
		return name
	}
	if v := os.Getenv("USER"); v != "" {
		return v
	}
	return os.Getenv("LOGNAME")
}

var initLocalAtom = regexp.MustCompile(`^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$`)

// registryProject is the registered git project the checkout at cwd serves, as the fab router answers it; "" when none.
func registryProject(globalDir, checkout string) string {
	records, err := (&fabd.RouteState{Registry: filepath.Join(globalDir, "registry.json")}).Registered()
	if err != nil {
		return ""
	}
	if top := fabd.RepoOf([]string{"--repo", checkout}); top != "" {
		checkout = top
	}
	if name, _ := fabd.MatchProject(records, checkout); initLocalAtom.MatchString(name) {
		return name
	}
	return ""
}

// initLocalProcesses is every process and its command, one a line (a test seam).
var initLocalProcesses = func() string {
	out, _ := exec.Command("ps", "-ax", "-o", "pid=", "-o", "args=").Output()
	return string(out)
}

// olderFabd is the process that serves root from another release than ours and that release's name, "" when none does. A
// fabd this client started names its release in its own command; one a service started from `live` does not, and is not told.
func olderFabd(root, release string) (pid, runs string) {
	for _, line := range strings.Split(initLocalProcesses(), "\n") {
		f := strings.Fields(line)
		if len(f) < 5 || !strings.HasSuffix(line, "/bin/fabd --state-root "+root+" serve") {
			continue
		}
		at := filepath.Dir(filepath.Dir(f[1]))
		if filepath.Base(filepath.Dir(at)) == "releases" && at != release {
			return f[0], filepath.Base(at)
		}
	}
	return "", ""
}

// initLocalFit says what this computer is good for and, on a yes, has fabd's first start keep the plan's settings. A computer
// it cannot read keeps the shipped ones: no plan stops a set up.
func initLocalFit(fabdBin, root string, yes bool, stdout, stderr io.Writer) {
	read := func(more ...string) (plan struct {
		Lines []string       `json:"lines"`
		Sets  map[string]any `json:"sets"`
	}, ok bool) {
		out, err := initLocalRun(os.Environ(), fabdBin, append([]string{"fit"}, more...)...)
		return plan, err == nil && json.Unmarshal([]byte(out), &plan) == nil && len(plan.Lines) > 0
	}
	plan, ok := read()
	if !ok {
		return
	}
	fmt.Fprintln(stdout, "This computer:")
	for _, line := range plan.Lines {
		fmt.Fprintln(stdout, "  "+line)
	}
	const question = "Leave that much to you and your agents?"
	if !yes {
		if terminal.CanAsk() {
			yes = terminal.Yes(question)
		} else {
			fmt.Fprintln(stdout, question)
		}
	}
	if !yes {
		// A second init-local skips fit once fabd.json exists. Give the actual opt-in instead.
		fmt.Fprintf(stdout, "Fab keeps its own defaults. To recalculate and use the plan at Fab's next start, run:\n  %s fit --state-root %s --apply\n", shellWord(fabdBin), shellWord(root))
		return
	}
	sets, _ := json.Marshal(plan.Sets)
	if _, ok := read("--state-root", root, "--apply"); !ok {
		fmt.Fprintln(stderr, "fab init-local: the plan's settings were not written; Fab keeps its own defaults")
		return
	}
	fmt.Fprintf(stdout, "Set: %s, in %s.\n", sets, filepath.Join(root, "fabd.json"))
}

// initLocal is the command body: returns the exit status (never os.Exit itself, so tests drive it).
func initLocal(args []string, stdout, stderr io.Writer) int {
	fs := flag.NewFlagSet("fab init-local", flag.ContinueOnError)
	fs.SetOutput(io.Discard)
	projectFlag := fs.String("project", "", "")
	stateRootFlag := fs.String("state-root", "", "")
	yesFlag := fs.Bool("yes", false, "")
	help := fs.Bool("help", false, "")
	fs.BoolVar(help, "h", false, "")
	if err := fs.Parse(args); err != nil {
		fmt.Fprintf(stderr, "fab init-local: %v\n%s\n", err, initLocalUsage)
		return 2
	}
	if *help {
		fmt.Fprintln(stdout, initLocalUsage)
		return 0
	}
	if fs.NArg() > 0 {
		fmt.Fprintf(stderr, "fab init-local: unexpected argument %q\n%s\n", fs.Arg(0), initLocalUsage)
		return 2
	}
	release, err := initLocalRelease()
	if err != nil {
		fmt.Fprintf(stderr, "fab init-local: cannot tell which release this is: %v\n", err)
		return 1
	}
	fabdBin := filepath.Join(release, "bin", "fabd")
	if st, err := os.Stat(fabdBin); err != nil || st.IsDir() || st.Mode()&0o111 == 0 {
		fmt.Fprintf(stderr, "fab init-local: this release (%s) carries no bin/fabd; run fab from an installed release (scripts/install)\n", release)
		return 1
	}
	fabHome, err := envhome.FabHome()
	if err != nil {
		fmt.Fprintf(stderr, "fab init-local: %v\n", err)
		return 1
	}
	globalDir, err := envhome.GlobalDir()
	if err != nil {
		fmt.Fprintf(stderr, "fab init-local: %v\n", err)
		return 1
	}
	root := *stateRootFlag
	if root == "" {
		root = filepath.Join(fabHome, "fabd")
	}
	if abs, err := filepath.Abs(root); err == nil {
		root = abs
	}
	cwd, _ := os.Getwd()
	project := *projectFlag
	if project == "" {
		project = registryProject(globalDir, cwd)
	}
	if project == "" {
		project = fabd.UnregisteredProject
	}
	if !initLocalAtom.MatchString(project) {
		fmt.Fprintf(stderr, "fab init-local: project %q is no plain project name (a letter or digit, then letters, digits, dot, underscore or dash)\n", project)
		return 2
	}
	repo := project
	principal := principalName(loginUser())

	// 1. fabd's data folder: init --if-absent when no config is there yet (each step prints nothing on a rerun).
	if _, err := os.Stat(filepath.Join(root, "fabd.json")); err != nil {
		if out, err := initLocalRun(os.Environ(), fabdBin, "--state-root", root, "init", "--if-absent"); err != nil {
			fmt.Fprintf(stderr, "fab init-local: fabd init failed: %v\n%s\n", err, strings.TrimSpace(out))
			return 1
		}
		initLocalFit(fabdBin, root, *yesFlag, stdout, stderr)
	}
	sock := filepath.Join(root, "run", "fabd.sock")
	token := filepath.Join(root, "credentials", "domain-admin.token")
	adminEnv := append(append([]string{}, os.Environ()...), "FABD_SOCKET="+sock, "FABD_TOKEN_FILE="+token)
	admin := func(parts ...string) (string, error) {
		return initLocalRun(adminEnv, fabdBin, append([]string{"admin"}, parts...)...)
	}

	// 2. fabd serving this folder: start it when nothing answers, and wait until it does.
	if _, err := admin("stats", "{}"); err != nil {
		if err := os.MkdirAll(root, 0o700); err != nil {
			fmt.Fprintf(stderr, "fab init-local: %s: %v\n", root, err)
			return 1
		}
		logPath := filepath.Join(root, "fabd.log")
		logFile, lerr := os.OpenFile(logPath, os.O_CREATE|os.O_WRONLY|os.O_APPEND, 0o600)
		if lerr != nil {
			fmt.Fprintf(stderr, "fab init-local: cannot open %s: %v\n", logPath, lerr)
			return 1
		}
		if err := initLocalStart(fabdBin, root, logFile); err != nil {
			logFile.Close()
			fmt.Fprintf(stderr, "fab init-local: could not start fabd: %v\n", err)
			return 1
		}
		logFile.Close()
		deadline := time.Now().Add(initLocalTimeout)
		for {
			if _, err := admin("stats", "{}"); err == nil {
				break
			}
			if time.Now().After(deadline) {
				tail := ""
				if b, err := os.ReadFile(logPath); err == nil && len(b) > 0 {
					t := string(b)
					if len(t) > 600 {
						t = t[len(t)-600:]
					}
					tail = "\n" + strings.TrimSpace(t)
				}
				fmt.Fprintf(stderr, "fab init-local: fabd started but did not answer %s within %s; see %s%s\n", sock, initLocalTimeout, logPath, tail)
				return 1
			}
			time.Sleep(100 * time.Millisecond)
		}
	}
	clientRoot := filepath.Join(fabHome, project, "fabd-client")
	marker := filepath.Join(clientRoot, ".init-local.json")
	if _, err := os.Stat(marker); err == nil {
		fmt.Fprintf(stdout, "Fab is already set up: fabd at %s, project %s, client root %s; nothing changed.\n", root, project, clientRoot)
		if pid, runs := olderFabd(root, release); pid != "" {
			fmt.Fprintf(stdout, "It still runs the release from before your update (%.12s). Once its jobs have ended: kill %s, then run this again.\n", runs, pid)
		}
		fmt.Fprintf(stdout, "Run a job from this checkout: fab test -- sh -c 'echo hello from fab'\n")
		return 0
	}

	// 3. project and repo on this fabd (adding an existing one replaces it with the same row).
	if out, err := admin("project.add", fmt.Sprintf(`{"name":%q}`, project)); err != nil {
		fmt.Fprintf(stderr, "fab init-local: fabd admin project.add failed: %v\n%s\n", err, strings.TrimSpace(out))
		return 1
	}
	if out, err := admin("repo.add", fmt.Sprintf(`{"project":%q,"name":%q}`, project, repo)); err != nil {
		fmt.Fprintf(stderr, "fab init-local: fabd admin repo.add failed: %v\n%s\n", err, strings.TrimSpace(out))
		return 1
	}

	// 4. the client root and its key (client-init makes the key once and writes fabd-client.json).
	pub := ""
	if _, err := os.Stat(filepath.Join(clientRoot, "fabd-client.json")); err != nil {
		out, err := initLocalRun(os.Environ(), fabdBin, "client-init", clientRoot, "--socket", sock, "--project", project, "--repo", repo)
		if err != nil {
			fmt.Fprintf(stderr, "fab init-local: fabd client-init failed: %v\n%s\n", err, strings.TrimSpace(out))
			return 1
		}
		pub = strings.TrimSpace(out)
	} else {
		raw, err := os.ReadFile(filepath.Join(clientRoot, "id_ed25519.pub"))
		if err != nil {
			fmt.Fprintf(stderr, "fab init-local: %s holds fabd-client.json but no reading id_ed25519.pub: %v\n", clientRoot, err)
			return 1
		}
		fields := strings.Fields(string(raw))
		if len(fields) >= 2 {
			pub = fields[0] + " " + fields[1]
		}
	}
	if pub == "" {
		fmt.Fprintf(stderr, "fab init-local: no public key came back for %s\n", clientRoot)
		return 1
	}

	// 5. the principal with this key and its grant (an existing principal only gets the key bound).
	if out, err := admin("principal.add", fmt.Sprintf(`{"fleet":"local","name":%q,"public_key":%q}`, principal, pub)); err != nil {
		if !strings.Contains(out, "already exists") {
			fmt.Fprintf(stderr, "fab init-local: fabd admin principal.add failed: %v\n%s\n", err, strings.TrimSpace(out))
			return 1
		}
		if out2, err2 := admin("key.add", fmt.Sprintf(`{"principal":%q,"public_key":%q}`, principal, pub)); err2 != nil {
			fmt.Fprintf(stderr, "fab init-local: fabd admin key.add failed: %v\n%s\n", err2, strings.TrimSpace(out2))
			return 1
		}
	}
	if out, err := admin("grant.add", fmt.Sprintf(`{"principal":%q,"project":%q,"repos":[%q],"capabilities":["*"]}`, principal, project, repo)); err != nil {
		fmt.Fprintf(stderr, "fab init-local: fabd admin grant.add failed: %v\n%s\n", err, strings.TrimSpace(out))
		return 1
	}

	// 6. prove the client root answers as the principal, then mark the set-up done.
	if err := initLocalWhoami(clientRoot); err != nil {
		fmt.Fprintf(stderr, "fab init-local: the new client binding %s did not answer as %s: %v\n", clientRoot, principal, err)
		return 1
	}
	_ = os.MkdirAll(clientRoot, 0o700)
	rec, _ := json.MarshalIndent(map[string]any{"fabd": root, "project": project, "repo": repo, "principal": principal}, "", " ")
	_ = os.WriteFile(marker, append(rec, '\n'), 0o600)

	fmt.Fprintf(stdout, "Fab is set up: fabd at %s, project %s, principal %s, client root %s.\n", root, project, principal, clientRoot)
	fmt.Fprintf(stdout, "Run a job from this checkout: fab test -- sh -c 'echo hello from fab'\n")
	return 0
}

// initLocalWhoami asks the new binding who it is through the same transport `fab whoami` uses (a test seam).
var initLocalWhoami = whoamiThroughBinding

func whoamiThroughBinding(clientRoot string) error {
	b, err := fabd.Bind(clientRoot)
	if err != nil {
		return err
	}
	_, err = fabd.Call(b, proto.Request{Op: "whoami", Fields: map[string]any{}}, "", 10*time.Second)
	return err
}

// initLocalHandler is the routed verb's entry.
func initLocalHandler(args []string, _ routeCall) routeOutcome {
	return routeOutcome{served: true, exit: initLocal(args, os.Stdout, os.Stderr)}
}
