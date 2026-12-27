// fab node add NAME --ssh USER@ADDRESS[:PORT] --project P: a Linux machine that plain ssh reaches becomes a build machine
// for a time, and fab node remove NAME takes it out again. fabd keeps every rule (rust/crates/fleetd-fab/src/lent.rs, ops
// node.join and node.remove); this file carries fabd's three short scripts over the person's own ssh, one login for all of
// them, and says what came of it. fabd never sees that login: it makes a key for this one machine and signs in with it.
package main

import (
	"bytes"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"os/exec"
	"os/signal"
	"path/filepath"
	"regexp"
	"strconv"
	"strings"
	"syscall"
	"time"

	"github.com/akapug/fleet/client/internal/fabd"
	"github.com/akapug/fleet/client/internal/proto"
)

const nodeAddUsage = `usage: fab node add NAME --ssh USER@ADDRESS[:PORT] --project P [--project P2] [--hours N] [--idle MINUTES]
fab node add: make a Linux machine you can reach by plain ssh a build machine, for a time.
  It looks at the machine first (system, cores, memory, disk, programs) and changes nothing if something is missing;
  what needs root there it names, with the command, and leaves to you. Then it makes one folder in that login's home and
  adds one line to its authorized_keys, for a key fab makes for this machine alone.
  --ssh       the login, as you would give it to ssh; a name from your ssh config works too
  --project   whose jobs may run there. The machine gets the source of these projects and of no other
  --hours     it leaves by itself after N hours
  --idle      it leaves by itself once no job has run there for this many minutes
  With neither it stays until you take it out: fab node remove NAME. Both take everything of fab's off it again.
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
	return &sshLogin{dest, opts, dir}, nil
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
			return "", "", 0, fmt.Errorf("fab node add: your ssh reaches %s through another machine (%s %s); fab goes straight to a machine and cannot use this one", l.dest, way, v)
		}
	}
	port, _ = strconv.ParseInt(said["port"], 10, 64)
	return said["user"], said["hostname"], port, nil
}

// run has the machine's shell read script; its words come back whole, its errors go to the person.
func (l *sshLogin) run(shell, script string) (string, error) {
	cmd := exec.Command("ssh", l.argv("--", l.dest, shell+" -s")...)
	var out bytes.Buffer
	cmd.Stdin, cmd.Stdout, cmd.Stderr = strings.NewReader(script), &out, os.Stderr
	err := cmd.Run()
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

func cmdNodeAdd(argv []string) int {
	target, _, argv, err := take(argv, "--ssh")
	if err != nil {
		return die(err.Error())
	}
	projects, argv, err := takeAll(argv, "--project")
	if err != nil {
		return die(err.Error())
	}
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
	if len(argv) != 1 || strings.HasPrefix(argv[0], "-") || target == "" || len(projects) == 0 {
		return die(nodeAddUsage)
	}
	name, binding := argv[0], ownFabd(binding)
	join := func(action string, more map[string]any) (map[string]any, error) {
		fields := map[string]any{"action": action, "node": name, "projects": projects, "hours": hours, "idle_min": idle}
		for k, v := range more {
			fields[k] = v
		}
		return fabd.Call(binding, proto.Request{Op: "node.join", Fields: fields}, "", 0)
	}
	asked, err := join("ask", nil)
	if err != nil {
		return answerErr(err)
	}
	login, err := openSSH(target)
	if err != nil {
		return die(err.Error())
	}
	defer login.close()
	user, address, port, err := login.resolve()
	if err != nil {
		return die(err.Error())
	}
	// From here a Ctrl-C must not leave half a join there: it ends the step under way, and the ending below cleans up.
	stopped := make(chan os.Signal, 1)
	signal.Notify(stopped, os.Interrupt, syscall.SIGTERM)
	defer signal.Stop(stopped)

	facts, err := login.run("sh", fabd.Str(asked["check_sh"]))
	if len(saidWords(facts, "checked")) == 0 {
		errf("node add: %s could not be looked at over ssh (%v); nothing was changed there", target, err)
		return 1
	}
	key, err := join("key", map[string]any{"facts": facts})
	if err != nil {
		return answerErr(err)
	}
	undo := func() int {
		left, err := login.run("bash", fabd.Str(key["leave_sh"]))
		if len(saidWords(left, "clean")) > 0 {
			errf("node add: %s is as it was before", name)
		} else {
			errf("node add: something of fab's may still be there (%v): %s", err, strings.Join(saidWords(left, "kept"), "; "))
		}
		if _, err := join("drop", nil); err != nil {
			answerErr(err)
		}
		return 1
	}
	made, err := login.run("bash", fabd.Str(key["setup_sh"]))
	for _, line := range saidWords(made, "said") {
		fmt.Printf("installed there: %s\n", line)
	}
	root := saidWords(made, "root")
	if err != nil || len(root) != 1 || len(stopped) > 0 {
		errf("node add: %s could not be set up: %s", name, strings.Join(append(saidWords(made, "refused"), errWord(err)), " "))
		return undo()
	}
	reply, err := join("join", map[string]any{"facts": facts, "tag": key["tag"], "root": root[0], "user": user, "address": address, "port": port})
	if err != nil {
		var refused *fabd.Refused
		if !errors.As(err, &refused) {
			// No answer is no refusal: it may have joined, and a clean-up now would take its folder from under it.
			code := answerErr(err)
			errf("node add: whether %s joined is not known: fab node status %s says it; fab node remove %s takes it out", name, name, name)
			return code
		}
		code := answerErr(err)
		undo()
		return code
	}
	lent, _ := reply["lent"].(map[string]any)
	fmt.Printf("JOINED %s: %s cores, %s GB memory, %s GB free disk, measured there; it takes jobs of %s only\n", name, fabd.PyStr(lent["cores"]), fabd.PyStr(lent["ram_gb"]), fabd.PyStr(lent["disk_free_gb"]), strings.Join(projects, ", "))
	fmt.Printf("  %s\n  its folder there: %s\n  a job on it: fab test --host %s --strict 'try it' -- COMMAND   take it out: fab node remove %s\n", fabd.Str(lent["end"]), fabd.Str(lent["root"]), name, name)
	return 0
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
