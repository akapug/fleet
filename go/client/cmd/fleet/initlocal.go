package main

// `fab init-local`: one Fab set-up command for a fresh install, replacing the seven admin steps
// (fabd init, serve, project.add, repo.add, client-init, principal.add/key.add, grant.add).
//
//	fab init-local [--project NAME] [--state-root DIR] [--as hub|both|node|none]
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
// there and fabd answers) only checks that fabd answers, and says which word stands for this computer. --as says the
// word: what the computer is for (fabd fit --as, rust/crates/fleetd-fab/src/this_computer.rs).

import (
	"context"
	"encoding/json"
	"flag"
	"fmt"
	"io"
	"net"
	"os"
	"os/exec"
	"os/user"
	"path/filepath"
	"regexp"
	"strconv"
	"strings"
	"syscall"
	"time"

	"github.com/akapug/fleet/client/internal/envhome"
	"github.com/akapug/fleet/client/internal/fabd"
	"github.com/akapug/fleet/client/internal/proto"
)

const initLocalUsage = `usage: fab init-local [--project NAME] [--state-root DIR] [--as hub|both|node|none [--jobs-memory GB]]
Sets up Fab on this machine in one command: creates fabd's data folder (~/.fab/fabd), starts it, adds this
checkout's project and a client key for it under ~/.fab/<project>/fabd-client, and prints the command that runs
a job. The first time it also says "both" (below) for this computer (Linux). Safe to run again: nothing changes when the set
up is already there.

--as says what this computer is for, now or at any later time, and asks nothing (Linux):
  hub    Fleet and its agents only. No test or build job runs here.
  both   Fleet and its agents, and jobs run here behind them: few at once, held to a part of the memory, on processor time
         nobody else wants. --jobs-memory GB gives them more or less of the memory.
  node   this computer runs jobs for a Fleet on another computer: says the line to type there, and sets nothing up here.
  none   takes the word back, with all it set.
Without --as it says which one stands.`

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

// addressHoldsSecret: a password or token may stand in it. Such an address is not handed to a command: its arguments stand
// in /proc/PID/cmdline for every user to read, before fabd could refuse it. In doubt it does; a plain ssh user does not.
func addressHoldsSecret(address string) bool {
	if strings.ContainsAny(address, "?#") || strings.Contains(address, "::") {
		return true
	}
	scheme, rest, ok := strings.Cut(address, "://")
	if !ok {
		_, path, _ := strings.Cut(address, ":")
		return strings.Contains(path, "@")
	}
	at := strings.LastIndex(rest, "@")
	return at >= 0 && (!strings.EqualFold(scheme, "ssh") || strings.ContainsAny(rest[:at], ":/"))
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

// initLocalFirst is the first set up's own word: "both", for a computer that Fleet, its agents and their tests share is what
// nearly every new one is, and jobs beside agents with no limit starve them. It can be said again at any time, so nobody is
// asked. A computer that cannot hold a job to a limit keeps Fab as shipped, and the words say so.
func initLocalFirst(fabdBin, root string, stdout io.Writer) {
	if initLocalWord(fabdBin, root, "both", "", stdout, stdout) != 0 {
		fmt.Fprintln(stdout, "So nothing is set: Fab runs jobs on this computer with no limit of their own beside you and your agents.")
		return
	}
	fmt.Fprintln(stdout, "No jobs here at all: fab init-local --as hub. All of this taken back: fab init-local --as none.")
}

// initLocalFleet are Fleet's own settings that go with "hub" and "both": the agents' windows in Orca weigh as much
// as Fleet itself (shipped as 1, for a desktop where a person types), and each command of an agent runs in a group
// of its own, so that one which takes too much ends alone. Not at the 2 GB from which our own hub slows one down:
// with no swap a test that needs 3 GB came to a halt there instead.
var initLocalFleet = [][2]string{{"box_weight.pane_slices", "orca_ptys_*.slice=100"}, {"box_weight.tool_memory_high_mb", "0"}, {"hub_compute.scope", "limits"}}

func initLocalFleetSettings(fleet, word string, stdout io.Writer) {
	const because = "fab init-local --as"
	for _, want := range initLocalFleet {
		key, value := want[0], want[1]
		out, err := initLocalRun(os.Environ(), fleet, "settings", "get", key, "--json")
		var is struct {
			Value  any    `json:"value"`
			Source string `json:"source"`
		}
		if err != nil || json.Unmarshal([]byte(out), &is) != nil {
			fmt.Fprintf(stdout, "Fleet's server did not answer, and it keeps a part of this. Once fleetd runs: fab init-local --as %s\n", word)
			return
		}
		ours := strings.Trim(fmt.Sprint(is.Value), "[]") == value
		on := word == "hub" || word == "both"
		switch {
		case on && is.Source == "default":
			out, err = initLocalRun(os.Environ(), fleet, "settings", "set", key, value, "--replace", "--because", because+" "+word)
		case on && !ours:
			fmt.Fprintf(stdout, "Fleet's own setting %s = %v was there before and stays.\n", key, is.Value)
		case !on && ours && is.Source != "default":
			out, err = initLocalRun(os.Environ(), fleet, "settings", "revert", key, "--default", "--because", because+" "+word)
		}
		if err != nil {
			fmt.Fprintf(stdout, "Fleet's own setting %s was not changed: %s\n", key, strings.TrimSpace(out))
		}
	}
}

// initLocalWord is "--as": fabd fit works out what the word means on this computer and sets it. The exit status.
func initLocalWord(fabdBin, root, word, jobsMemory string, stdout, stderr io.Writer) int {
	args := []string{"fit", "--state-root", root, "--as", word, "--apply"}
	if jobsMemory != "" {
		args = append(args, "--jobs-memory", jobsMemory)
	}
	out, err := initLocalRun(os.Environ(), fabdBin, args...)
	var said struct {
		Lines []string `json:"lines"`
	}
	if err != nil || json.Unmarshal([]byte(out), &said) != nil || len(said.Lines) == 0 {
		fmt.Fprintf(stderr, "fab init-local --as %s: %s\n", word, strings.TrimPrefix(strings.TrimSpace(out), "fabd: fit: "))
		return 1
	}
	var more strings.Builder
	initLocalFleetSettings(filepath.Join(filepath.Dir(filepath.Dir(fabdBin)), "entry-points", "fleet"), word, &more)
	initLocalKept(&more)
	for _, line := range said.Lines {
		fmt.Fprintln(stdout, line)
	}
	fmt.Fprint(stdout, more.String())
	return 0
}

// initLocalSync puts what was written on the drive itself (a test seam).
var initLocalSync = func() error {
	ctx, cancel := context.WithTimeout(context.Background(), 2*time.Minute)
	defer cancel()
	return exec.CommandContext(ctx, "sync").Run()
}

// initLocalKept comes before every "done": a computer whose plug was pulled right after the word had none of it in
// force, for new folders and Fleet's own settings were still only in memory.
func initLocalKept(stdout io.Writer) {
	if err := initLocalSync(); err != nil {
		fmt.Fprintf(stdout, "The drive did not confirm that it keeps this (sync: %v): do not cut the power for the next minute.\n", err)
	}
}

// initLocalStands is the line that says which word stands for this computer, "" where none can (a Mac, an older fabd).
func initLocalStands(fabdBin, root string) string {
	var said struct {
		Stands struct {
			Line string `json:"line"`
		} `json:"stands"`
	}
	if out, err := initLocalRun(os.Environ(), fabdBin, "fit", "--state-root", root); err != nil || json.Unmarshal([]byte(out), &said) != nil {
		return ""
	}
	return said.Stands.Line
}

// initLocalAddress is this computer's address as another one in the same house reaches it, else its name (a test seam).
var initLocalAddress = func() string {
	// No packet goes out: connecting a UDP socket only asks the kernel which of its addresses it would use.
	if c, err := net.Dial("udp4", "192.0.2.1:9"); err == nil {
		defer c.Close()
		if a, ok := c.LocalAddr().(*net.UDPAddr); ok && !a.IP.IsLoopback() {
			return a.IP.String()
		}
	}
	name, _ := os.Hostname()
	return name
}

// initLocalNode says how another Fleet takes this computer as a node. A Fab of its own that is here already must run no job
// beside that Fleet's, so it gets the word; where none is, nothing is set up.
func initLocalNode(fabdBin, root string, stdout, stderr io.Writer) int {
	if _, err := os.Stat(filepath.Join(root, "fabd.json")); err == nil {
		if code := initLocalWord(fabdBin, root, "node", "", stdout, stderr); code != 0 {
			return code
		}
	} else {
		fmt.Fprintln(stdout, "This computer will run jobs for a Fleet on another computer. Nothing was set up or changed here.")
	}
	name, _ := os.Hostname()
	name, _, _ = strings.Cut(name, ".")
	if !initLocalAtom.MatchString(name) {
		name = "NAME"
	}
	fmt.Fprintf(stdout, "Type this on the computer where that Fleet runs, in the folder of your project:\n  fab node add %s --ssh %s@%s\n", name, loginUser(), initLocalAddress())
	fmt.Fprintln(stdout, "It looks at this computer over ssh, says what it is good for, and asks before it sets anything up.")
	if c, err := net.DialTimeout("tcp", "127.0.0.1:22", time.Second); err != nil {
		fmt.Fprintln(stdout, "First let it in: no ssh server answers here yet (on Ubuntu: sudo apt install openssh-server).")
	} else {
		c.Close()
	}
	return 0
}

// initLocal is the command body: returns the exit status (never os.Exit itself, so tests drive it).
func initLocal(args []string, stdout, stderr io.Writer) int {
	fs := flag.NewFlagSet("fab init-local", flag.ContinueOnError)
	fs.SetOutput(io.Discard)
	projectFlag := fs.String("project", "", "")
	stateRootFlag := fs.String("state-root", "", "")
	fs.Bool("yes", false, "") // said by scripts from when the first set up asked
	asFlag := fs.String("as", "", "")
	jobsMemory := fs.String("jobs-memory", "", "")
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
	switch *asFlag {
	case "", "hub", "both", "node", "none":
	default:
		fmt.Fprintf(stderr, "fab init-local: --as takes hub, both, node or none, not %q\n%s\n", *asFlag, initLocalUsage)
		return 2
	}
	if gb, err := strconv.Atoi(*jobsMemory); *jobsMemory != "" && (err != nil || gb < 1 || *asFlag != "both") {
		fmt.Fprintln(stderr, "fab init-local: --jobs-memory takes a whole number of GB, with --as both")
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
	if *asFlag == "node" {
		return initLocalNode(fabdBin, root, stdout, stderr)
	}

	// 1. fabd's data folder: init --if-absent when no config is there yet (each step prints nothing on a rerun).
	if _, err := os.Stat(filepath.Join(root, "fabd.json")); err != nil {
		if out, err := initLocalRun(os.Environ(), fabdBin, "--state-root", root, "init", "--if-absent"); err != nil {
			fmt.Fprintf(stderr, "fab init-local: fabd init failed: %v\n%s\n", err, strings.TrimSpace(out))
			return 1
		}
		if *asFlag == "" {
			initLocalFirst(fabdBin, root, stdout)
		}
	}
	// Before fabd starts, so that its first start knows the word; one that runs takes it at once.
	if *asFlag != "" {
		if code := initLocalWord(fabdBin, root, *asFlag, *jobsMemory, stdout, stderr); code != 0 {
			return code
		}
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
	grant := func() (string, error) {
		if out, err := admin("grant.add", fmt.Sprintf(`{"principal":%q,"project":%q,"repos":[%q],"capabilities":["*"]}`, principal, project, repo)); err != nil {
			return out, err
		}
		// Named with no repository: a right to the settings that is held for one repository does not reach them.
		return admin("grant.add", fmt.Sprintf(`{"principal":%q,"project":%q,"capabilities":%s}`, principal, project, initLocalRights))
	}
	// Its client file may name another repository than this set up's: every test is refused then, and "set up" is not true.
	var names struct{ Project, Repo string }
	if raw, err := os.ReadFile(filepath.Join(clientRoot, "fabd-client.json")); err == nil && json.Unmarshal(raw, &names) == nil &&
		(names.Repo != "" && names.Repo != repo || names.Project != "" && names.Project != project) {
		if _, err := os.Stat(marker); err != nil {
			fmt.Fprintf(stderr, "fab init-local: Fab is NOT set up for this project: %s names project %q and repository %q, not %q and %q, so its tests would be refused.\nThis command did not write that file, so it stays as it is. If nothing uses it: mv %s %s.old, then run this again.\n",
				filepath.Join(clientRoot, "fabd-client.json"), names.Project, names.Repo, project, repo, clientRoot, clientRoot)
			return 1
		}
		if out, err := initLocalRun(os.Environ(), fabdBin, "client-init", clientRoot, "--socket", sock, "--project", project, "--repo", repo); err != nil {
			fmt.Fprintf(stderr, "fab init-local: fabd client-init failed: %v\n%s\n", err, strings.TrimSpace(out))
			return 1
		}
		fmt.Fprintf(stdout, "Put right: %s named project %q and repository %q; it names %q and %q again.\n",
			filepath.Join(clientRoot, "fabd-client.json"), names.Project, names.Repo, project, repo)
	}
	if _, err := os.Stat(marker); err == nil {
		if *asFlag != "" {
			if out, err := grant(); err != nil {
				fmt.Fprintf(stderr, "fab init-local: fabd admin grant.add failed: %v\n%s\n", err, strings.TrimSpace(out))
				return 1
			}
			return 0
		}
		if line := initLocalStands(fabdBin, root); line != "" {
			fmt.Fprintln(stdout, line)
		}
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
	// Where Fab may read this project's main by itself (ci.shared_base). A second call: an address fabd refuses, one with a
	// password in it, must not stop the set up.
	if from, err := initLocalRun(os.Environ(), "git", "remote", "get-url", "origin"); err == nil && strings.TrimSpace(from) != "" {
		body, _ := json.Marshal(map[string]string{"project": project, "name": repo, "origin": strings.TrimSpace(from)})
		sent := !addressHoldsSecret(strings.TrimSpace(from))
		if sent {
			_, err = admin("repo.add", string(body))
		}
		if sent && err == nil {
			fmt.Fprintf(stdout, "Fab reads this project's main from its origin: on build machines you add (fab node add), Rust jobs with memory to spare share one folder of it (fab config set ci.shared_base false --client-root %s turns that off).\n", clientRoot)
		} else {
			fmt.Fprintln(stdout, "Fab keeps no address of this project's main: origin is not one it takes (no password or token in it).")
		}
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
	if out, err := grant(); err != nil {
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
	initLocalKept(stdout)

	fmt.Fprintf(stdout, "Fab is set up: fabd at %s, project %s, principal %s, client root %s.\n", root, project, principal, clientRoot)
	fmt.Fprintf(stdout, "Run a job from this checkout: fab test -- sh -c 'echo hello from fab'\n")
	return 0
}

// initLocalRights are the person's own who set this Fab up, whose files and admin key it is anyway: the project's, and with
// them Fab's own settings and its list of computers, which "*" leaves out.
const initLocalRights = `["config.read","config.write","settings.write","node.operate"]`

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
