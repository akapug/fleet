// fab node add NAME --ssh USER@ADDRESS[:PORT] --project P: a Linux machine that plain ssh reaches becomes a build machine
// for a time, and fab node remove NAME takes it out again. fabd keeps every rule (rust/crates/fleetd-fab/src/lent.rs, ops
// node.join and node.remove); this file carries fabd's three short scripts over the person's own ssh, one login for all of
// them, and says what came of it. fabd never sees that login: it makes a key for this one machine and signs in with it.
package main

import (
	"bufio"
	"bytes"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net"
	"os"
	"os/exec"
	"os/signal"
	"path/filepath"
	"regexp"
	"slices"
	"strconv"
	"strings"
	"syscall"
	"time"

	"github.com/akapug/fleet/client/internal/fabd"
	"github.com/akapug/fleet/client/internal/proto"
	"github.com/akapug/fleet/client/internal/terminal"
)

const nodeAddUsage = `usage: fab node add NAME --ssh USER@ADDRESS[:PORT] --project P [--ssh ...] [--project P2] [--hours N] [--idle MINUTES]
                    [--person yes|no] [--yes] [--json]
fab node add: make a Linux machine you can reach by plain ssh a build machine, for a time.
  It looks at the machine first and says what it is good for, which settings follow, and the one cheap part that would
  help. Your yes sets it up like that. If something is missing it changes nothing; what needs root there it names, with
  the command. It makes one folder in that login's home and adds one line to its authorized_keys, for a key fab makes
  for this machine alone.
  --ssh       the login, as you would give it to ssh; a name from your ssh config works too. More than once: several
              machines, called NAME-1, NAME-2 and so on. --ssh - reads a list from standard input, one login a line, or
              NAME USER@ADDRESS; it needs --yes. Each machine has its own result, and one that fails stops no other
  Looking takes a Fab domain admin, as adding does. On a Fab you set up with fab init-local that is you, in that
  project's folder; anywhere else the refusal names who to ask, and fab whoami says who you are.
  --project   by name or id, whose jobs may run there. The machine gets the source of these projects and of no other
  --hours     it leaves by itself after N hours
  --idle      it leaves by itself once no job has run there for this many minutes
  --person    whether somebody works at it: it then lends little and takes it back. Left out, the look judges
  --yes       the yes, given before. Without it and with nobody at the terminal it only looks, and exits 3
  --json      one JSON document: each machine's plan and how it ended. Without --yes it only looks
  With neither --hours nor --idle it stays until you take it out: fab node remove NAME. Both take everything of fab's off
  it again.
`

func nodeHelp(args []string) (string, bool) {
	if len(args) > 0 && args[0] == "add" {
		return nodeAddUsage, asksHelp(args)
	}
	return nodeUsage, asksHelp(args)
}

// sshLogin is how the person's own ssh reaches the machine: every call shares the first one's connection, so a password
// is asked once.
type sshLogin struct {
	dest string
	opts []string
	dir  string
	said string // what ssh and the machine wrote to stderr in the last run
}

var portTail = regexp.MustCompile(`^(.*[^:]):(\d{1,5})$`)

// openSSH reads USER@ADDRESS[:PORT] and makes the folder its shared connection's socket lies in.
func openSSH(target string) (*sshLogin, error) {
	dest, port := target, ""
	if m := portTail.FindStringSubmatch(target); m != nil && (strings.HasSuffix(m[1], "]") || !strings.Contains(m[1], ":")) {
		dest, port = m[1], m[2]
	}
	dest = strings.NewReplacer("[", "", "]", "").Replace(dest)
	if dest == "" || strings.HasPrefix(dest, "-") {
		return nil, fmt.Errorf("fab node add: --ssh takes USER@ADDRESS or USER@ADDRESS:PORT, not %q", target)
	}
	dir, err := os.MkdirTemp("", "fab-add-")
	if err == nil && len(dir) > 80 { // a socket's path holds about 100 bytes
		os.Remove(dir)
		dir, err = os.MkdirTemp("/tmp", "fab-add-")
	}
	if err != nil {
		return nil, err
	}
	opts := []string{"-o", "ControlMaster=auto", "-o", "ControlPath=" + filepath.Join(dir, "s"), "-o", "ControlPersist=600", "-o", "ConnectTimeout=20",
		"-o", "ForwardAgent=no", "-o", "ClearAllForwardings=yes", "-o", "RemoteCommand=none", "-o", "RequestTTY=no"}
	if port != "" {
		opts = append(opts, "-p", port)
	}
	return &sshLogin{dest: dest, opts: opts, dir: dir}, nil
}

func (l *sshLogin) argv(more ...string) []string {
	return append(append([]string{}, l.opts...), more...)
}

func (l *sshLogin) close() {
	_ = exec.Command("ssh", l.argv("-O", "exit", "--", l.dest)...).Run()
	os.RemoveAll(l.dir)
}

// resolve asks ssh itself where this login goes, since fabd goes there on its own, with no config of the person's.
func (l *sshLogin) resolve() (user, address string, port int64, err error) {
	out, err := exec.Command("ssh", l.argv("-G", "--", l.dest)...).Output()
	if err != nil {
		return "", "", 0, fmt.Errorf("fab node add: ssh does not take %s", l.dest)
	}
	said := map[string]string{}
	for _, line := range strings.Split(string(out), "\n") {
		if key, value, ok := strings.Cut(line, " "); ok {
			said[key] = value
		}
	}
	for _, way := range []string{"proxyjump", "proxycommand"} {
		if v := said[way]; v != "" && v != "none" {
			return "", "", 0, fmt.Errorf("fab node add: your ssh reaches %s through another machine (%s %s); fab goes straight to a machine and cannot use this one. The way on: %s", l.dest, way, v, tailnetWay)
		}
	}
	port, _ = strconv.ParseInt(said["port"], 10, 64)
	return said["user"], said["hostname"], port, nil
}

// tailnetWay is the way on to a machine no straight ssh reaches. docs/other-computers.md says how the network is made.
const tailnetWay = "put both computers on one Tailscale network (docs/other-computers.md, its first section). On both: sudo tailscale up. " +
	"On the other one: tailscale ip -4 prints its address for --ssh"

// whyNoAnswer says in plain words why ssh did not get there, from ssh's own last words, and the way on; "" when those name
// nothing known here.
func whyNoAnswer(said, address string) string {
	ip := net.ParseIP(address)
	switch has := func(words ...string) bool {
		return slices.ContainsFunc(words, func(w string) bool { return strings.Contains(said, w) })
	}; {
	case has("Permission denied", "Too many authentication failures"):
		return "it answers, and does not take this login. Try the same login with ssh first"
	case has("Host key verification failed"):
		return "ssh does not trust it yet, or it is another machine than last time. Sign in once with ssh and answer its question"
	case has("Could not resolve hostname"):
		return "no computer called " + address + " is known here. Give its address, or, if it is on another network: " + tailnetWay
	case has("Connection refused"):
		return "it answers, but no ssh server listens there. On that machine, on Debian or Ubuntu: sudo apt-get install -y openssh-server"
	case has("timed out", "No route to host", "Network is unreachable") && ip != nil && ip.IsPrivate():
		return address + " is an address inside a home or office network, and nothing answers there from here. It is switched off, or you are on another network than it is. For the second: " + tailnetWay
	case has("timed out", "No route to host", "Network is unreachable"):
		return "nothing answers at " + address + ". It is switched off, or a router or firewall keeps calls from outside away, as every home router does. For the second: " + tailnetWay
	}
	return ""
}

// run has the machine's shell read script; its words come back whole, its errors go to the person and are kept.
func (l *sshLogin) run(shell, script string) (string, error) {
	cmd := exec.Command("ssh", l.argv("--", l.dest, shell+" -s")...)
	var out, errs bytes.Buffer
	cmd.Stdin, cmd.Stdout, cmd.Stderr = strings.NewReader(script), &out, io.MultiWriter(os.Stderr, &errs)
	err := cmd.Run()
	l.said = errs.String()
	return out.String(), err
}

// saidWords is what the "key=" lines of a script's answer hold.
func saidWords(text, key string) (words []string) {
	for _, line := range strings.Split(text, "\n") {
		if v, ok := strings.CutPrefix(line, key+"="); ok {
			words = append(words, v)
		}
	}
	return words
}

// ownFabd binds as the admin of the fabd that fab init-local set up for this very login: that person's key may run jobs, and
// which machines there are is an admin's to say. Every other binding stays as it is.
func ownFabd(binding *fabd.Binding) *fabd.Binding {
	if binding.Gateway != nil || binding.Identity == "" {
		return binding
	}
	raw, err := os.ReadFile(filepath.Join(filepath.Dir(binding.Identity), ".init-local.json"))
	var made struct {
		Fabd string `json:"fabd"`
	}
	if err != nil || json.Unmarshal(raw, &made) != nil || made.Fabd == "" {
		return binding
	}
	token, err := os.ReadFile(filepath.Join(made.Fabd, "credentials", "domain-admin.token"))
	if err != nil {
		return binding
	}
	word := strings.TrimSpace(string(token))
	return &fabd.Binding{Socket: binding.Socket, Token: &word, Project: binding.Project, Repo: binding.Repo}
}

func wholeOf(argv []string, name, what string) (any, []string, error) {
	raw, found, rest, err := take(argv, name)
	if err != nil || !found {
		return nil, rest, err
	}
	n, err := strconv.ParseInt(raw, 10, 64)
	if err != nil || n < 1 {
		return nil, rest, fmt.Errorf("fab node add: %s takes %s, a whole number of 1 or more", name, what)
	}
	return n, rest, nil
}

// addMachine is one machine on its way in: what was said of it, and how far it came.
type addMachine struct {
	name, target string
	login        *sshLogin
	facts        string
	user         string
	address      string
	port         int64
	key          map[string]any // fabd's answer to the look: the plan, the setup and the way back
	lent         map[string]any
	notes        []string
	failed       string
	code         int
}

func (m *addMachine) plan() map[string]any {
	plan, _ := m.key["fit"].(map[string]any)
	return plan
}

// fail keeps why this machine is not in, and the exit it asks for. The others go on.
func (m *addMachine) fail(code int, format string, args ...any) {
	m.failed, m.code = fmt.Sprintf(format, args...), code
}

// failErr says fabd's answer the way every fab command does.
func (m *addMachine) failErr(err error) {
	m.fail(answerErr(err), "%s", err.Error())
}

func (m *addMachine) doc() map[string]any {
	doc := map[string]any{"name": m.name, "ssh": m.target, "joined": m.lent != nil}
	if plan := m.plan(); plan != nil {
		doc["plan"] = plan
	}
	if m.lent != nil {
		doc["machine"] = m.lent
	}
	if len(m.notes) > 0 {
		doc["notes"] = m.notes
	}
	if m.failed != "" {
		doc["error"] = m.failed
	}
	return doc
}

// joinCall asks fabd's node.join for one step of one machine.
type joinCall func(m *addMachine, action string, more map[string]any) (map[string]any, error)

// look reads the machine over the person's own ssh and has fabd judge it and make its plan. Nothing is changed there.
func (m *addMachine) look(join joinCall) {
	asked, err := join(m, "ask", nil)
	if err != nil {
		m.failErr(err)
		return
	}
	if m.login, err = openSSH(m.target); err == nil {
		m.user, m.address, m.port, err = m.login.resolve()
	}
	if err != nil {
		errf("%s", strings.TrimPrefix(err.Error(), "fab "))
		m.fail(1, "%s", err.Error())
		return
	}
	facts, err := m.login.run("sh", fabd.Str(asked["check_sh"]))
	if len(saidWords(facts, "checked")) == 0 {
		why := whyNoAnswer(m.login.said, m.address)
		if why == "" {
			why = errWord(err)
		}
		m.fail(1, "%s could not be looked at over ssh: %s. Nothing was changed there", m.target, why)
		errf("node add: %s", m.failed)
		return
	}
	m.facts = facts
	// The look asked the overlay question itself (rust/crates/fleetd-fab/src/ask_overlay.sh, the very text the node's probe
	// asks) and answered it in `layer`, as the probe answers `sandbox`. Said once here, and it refuses nothing: the machine
	// joins and builds in warm folders as it does today. A look that never asked says it was not looked at, never that it can.
	switch said := saidWords(facts, "layer"); {
	case len(said) == 1 && said[0] == "-":
		m.notes = append(m.notes, "it "+fabd.NoLayerWords)
	case len(said) != 1:
		m.notes = append(m.notes, "whether it lays a shared folder was not looked at")
	}
	if m.key, err = join(m, "key", map[string]any{"facts": facts, "preview": true}); err != nil {
		m.key = nil
		m.failErr(err)
	}
}

// say prints the plan: what the machine is, what it gets, and what an administrator does or is asked to do there.
func (m *addMachine) say() {
	plan := m.plan()
	fmt.Printf("%s:\n", m.name)
	for _, line := range strWords(plan["lines"]) {
		fmt.Printf("  %s\n", line)
	}
	for _, command := range strWords(plan["runs_as_root"]) {
		fmt.Printf("  With your yes Fab runs this there as its administrator: %s\n", command)
	}
	for _, command := range strWords(plan["for_its_administrator"]) {
		fmt.Printf("  For its administrator, now or later: %s\n", command)
	}
}

// undo takes everything of fab's off a machine whose join did not end.
func (m *addMachine) undo(join joinCall) {
	left, err := m.login.run("bash", fabd.Str(m.key["leave_sh"]))
	if len(saidWords(left, "clean")) > 0 {
		errf("node add: %s is as it was before", m.name)
	} else {
		note := fmt.Sprintf("something of fab's may still be there (%v): %s", err, strings.Join(saidWords(left, "kept"), "; "))
		m.notes = append(m.notes, note)
		errf("node add: %s", note)
	}
	if _, err := join(m, "drop", nil); err != nil {
		answerErr(err)
	}
}

// apply sets the machine up as its plan says and has fabd take it in.
func (m *addMachine) apply(join joinCall, stopped <-chan os.Signal) {
	if fabd.Str(m.key["setup_sh"]) == "" {
		key, err := join(m, "key", map[string]any{"facts": m.facts})
		if err != nil {
			m.failErr(err)
			return
		}
		m.key = key
	}
	made, err := m.login.run("bash", fabd.Str(m.key["setup_sh"]))
	m.notes = append(m.notes, saidWords(made, "said")...)
	root := saidWords(made, "root")
	if err != nil || len(root) != 1 || len(stopped) > 0 {
		m.fail(1, "%s could not be set up: %s", m.name, strings.Join(append(saidWords(made, "refused"), errWord(err)), " "))
		errf("node add: %s", m.failed)
		m.undo(join)
		return
	}
	reply, err := join(m, "join", map[string]any{"facts": m.facts, "tag": m.key["tag"], "root": root[0], "user": m.user, "address": m.address, "port": m.port})
	if err != nil {
		m.failErr(err)
		var refused *fabd.Refused
		if !errors.As(err, &refused) {
			// No answer is no refusal: it may have joined, and a clean-up now would take its folder from under it.
			errf("node add: whether %s joined is not known: fab node status %s says it; fab node remove %s takes it out", m.name, m.name, m.name)
			return
		}
		m.undo(join)
		return
	}
	m.lent, _ = reply["lent"].(map[string]any)
}

// addNames gives each login its machine's name: NAME for one, NAME-1, NAME-2 and so on for more. A line of a list may name its own.
func addNames(name string, targets []string, list io.Reader) (machines []*addMachine, err error) {
	if len(targets) == 1 && targets[0] == "-" {
		targets = nil
		lines := bufio.NewScanner(list)
		for lines.Scan() {
			if line := strings.TrimSpace(lines.Text()); line != "" && !strings.HasPrefix(line, "#") {
				targets = append(targets, line)
			}
		}
		if err := lines.Err(); err != nil {
			return nil, fmt.Errorf("fab node add: the list on standard input does not read: %w", err)
		}
	}
	seen := map[string]bool{}
	for i, target := range targets {
		own := name
		if words := strings.Fields(target); len(words) == 2 {
			own, target = words[0], words[1]
		} else if len(words) != 1 {
			return nil, fmt.Errorf("fab node add: %q is no login: USER@ADDRESS, or NAME USER@ADDRESS in a list", target)
		} else if len(targets) > 1 && name != "" {
			own = fmt.Sprintf("%s-%d", name, i+1)
		}
		if own == "" {
			return nil, fmt.Errorf("fab node add: %s has no name: give NAME, or write NAME USER@ADDRESS in the list", target)
		}
		if seen[own] {
			return nil, fmt.Errorf("fab node add: two machines are called %s", own)
		}
		seen[own] = true
		machines = append(machines, &addMachine{name: own, target: target})
	}
	if len(machines) == 0 {
		return nil, errors.New("fab node add: no login was given")
	}
	return machines, nil
}

func cmdNodeAdd(argv []string) int {
	targets, argv, err := takeAll(argv, "--ssh")
	if err != nil {
		return die(err.Error())
	}
	projects, argv, err := takeAll(argv, "--project")
	if err != nil {
		return die(err.Error())
	}
	person, personSaid, argv, err := take(argv, "--person")
	if err != nil {
		return die(err.Error())
	}
	if personSaid && person != "yes" && person != "no" {
		return die("fab node add: --person takes yes or no")
	}
	yes, argv := flag(argv, "--yes")
	asJSON, argv := flag(argv, "--json")
	hours, argv, err := wholeOf(argv, "--hours", "hours")
	if err != nil {
		return die(err.Error())
	}
	idle, argv, err := wholeOf(argv, "--idle", "minutes")
	if err != nil {
		return die(err.Error())
	}
	binding, err := nodeBinding(&argv)
	if err != nil {
		return die(err.Error())
	}
	if len(argv) > 1 || len(argv) == 1 && strings.HasPrefix(argv[0], "-") || len(targets) == 0 || len(projects) == 0 {
		return die(nodeAddUsage)
	}
	name := ""
	if len(argv) == 1 {
		name = argv[0]
	}
	machines, err := addNames(name, targets, os.Stdin)
	if err != nil {
		return die(err.Error())
	}
	binding = ownFabd(binding)
	join := func(m *addMachine, action string, more map[string]any) (map[string]any, error) {
		fields := map[string]any{"action": action, "node": m.name, "projects": projects, "hours": hours, "idle_min": idle, "plan": true}
		if personSaid {
			fields["person"] = person == "yes"
		}
		for k, v := range more {
			fields[k] = v
		}
		return fabd.Call(binding, proto.Request{Op: "node.join", Fields: fields}, "", 0)
	}
	// A Ctrl-C must not leave half a join on a machine: it ends the step under way, and the ending below cleans up.
	stopped := make(chan os.Signal, 1)
	signal.Notify(stopped, os.Interrupt, syscall.SIGTERM)
	defer signal.Stop(stopped)
	defer func() {
		for _, m := range machines {
			if m.login != nil {
				m.login.close()
			}
		}
	}()

	var ready []*addMachine
	for _, m := range machines {
		if len(stopped) > 0 {
			m.fail(1, "stopped before it was looked at")
			continue
		}
		if m.look(join); m.failed != "" {
			continue
		}
		ready = append(ready, m)
		if !asJSON {
			m.say()
		}
	}
	asks := !asJSON && targets[0] != "-" && terminal.Person()
	if !yes && len(ready) > 0 && len(stopped) == 0 && asks {
		question := "Set it up like this?"
		if len(ready) > 1 {
			question = fmt.Sprintf("Set up these %d like this?", len(ready))
		}
		yes = terminal.Yes(question)
	}
	for _, m := range ready {
		if !yes || len(stopped) > 0 {
			if fabd.Str(m.key["tag"]) != "" {
				if _, err := join(m, "drop", nil); err != nil {
					answerErr(err)
				}
			}
			continue
		}
		m.apply(join, stopped)
	}
	return addSaid(machines, projects, yes, asJSON)
}

// exitNotSetUp: every machine was looked at and none was set up, for want of a yes.
const exitNotSetUp = 3

// addSaid says how each machine ended. 0: all are in, or --json asked for no more than the look and it read them all.
func addSaid(machines []*addMachine, projects []string, yes, asJSON bool) int {
	code, docs := 0, []any{}
	for _, m := range machines {
		if m.failed != "" && code == 0 {
			code = max(m.code, 1)
		}
		docs = append(docs, m.doc())
		if asJSON || m.lent == nil {
			if !asJSON && m.failed != "" && len(machines) > 1 {
				why, _, more := strings.Cut(m.failed, "\n")
				if more {
					why = strings.TrimSuffix(why, ":") + ", see above"
				}
				fmt.Printf("NOT JOINED %s (%s): %s\n", m.name, m.target, why)
			}
			continue
		}
		fmt.Printf("JOINED %s: %s cores, %s GB memory, %s GB free disk; it takes jobs of %s only\n", m.name, fabd.PyStr(m.lent["cores"]), fabd.PyStr(m.lent["ram_gb"]), fabd.PyStr(m.lent["disk_free_gb"]), strings.Join(projects, ", "))
		for _, note := range m.notes {
			fmt.Printf("  there now: %s\n", note)
		}
		fmt.Printf("  %s\n  its folder there: %s\n  a job on it: fab test --host %s --strict 'try it' -- COMMAND   take it out: fab node remove %s\n", fabd.Str(m.lent["end"]), fabd.Str(m.lent["root"]), m.name, m.name)
	}
	if asJSON {
		raw, _ := json.MarshalIndent(map[string]any{"machines": docs, "applied": yes}, "", " ")
		fmt.Println(string(raw))
	} else if !yes && code == 0 {
		fmt.Println("NOT SET UP, nothing was changed there. The same command with --yes sets it up like this.")
		return exitNotSetUp
	}
	return code
}

func errWord(err error) string {
	if err == nil {
		return ""
	}
	return "(" + err.Error() + ")"
}

func lentStatus(binding *fabd.Binding, node string) (map[string]any, error) {
	return fabd.CallRetrying(binding, proto.Request{Op: "node.join", Fields: map[string]any{"action": "status", "node": node}}, "")
}

// sayGone prints a lent machine's last word: what was taken off it, and what was not. 1 when something may be left.
func sayGone(node string, reply map[string]any) int {
	gone, _ := reply["gone"].(map[string]any)
	fmt.Printf("GONE %s (%s)\n", node, fabd.Str(gone["why"]))
	list := func(key, word string) int {
		rows, _ := gone[key].([]any)
		for _, row := range rows {
			fmt.Printf("  %s: %s\n", word, fabd.Str(row))
		}
		return len(rows)
	}
	list("removed", "removed")
	if list("kept", "NOT removed") > 0 {
		return 1
	}
	fmt.Println("  nothing of fab is left on it")
	return 0
}

// nodeLeaves waits out a lent machine's end and says it.
func nodeLeaves(binding *fabd.Binding, node string, reply map[string]any, noWait bool) int {
	running := runningRows(reply)
	fmt.Printf("LEAVING %s: it takes no new job\n", node)
	for _, line := range running {
		fmt.Println("  running " + line)
	}
	if len(running) > 0 {
		fmt.Printf("  they have %d min to finish and are moved after that; fab node remove %s --now moves them at once\n", fabd.NumInt(reply["wait_s"])/60, node)
	}
	if noWait {
		fmt.Printf("  how it went: fab node status %s\n", node)
		return 0
	}
	deadline := nodeNow().Add(time.Duration(fabd.NumInt(reply["wait_s"])+1200) * time.Second)
	for wait := 3 * time.Second; nodeNow().Before(deadline); wait = min(wait*2, 30*time.Second) {
		nodeSleep(wait)
		status, err := lentStatus(binding, node)
		if err != nil {
			return answerErr(err)
		}
		if fabd.Str(status["state"]) == "gone" {
			return sayGone(node, status)
		}
	}
	errf("node remove: %s is still leaving; fab goes on without this command: fab node status %s", node, node)
	return 2
}

func strWords(list any) (words []string) {
	rows, _ := list.([]any)
	for _, row := range rows {
		words = append(words, fabd.Str(row))
	}
	return words
}
