package fabclient

// The attached client's own hub-port carrier (gen3 fabd/hubports.py, a760f49072; a Rust port of it, 7d44ca40b2 on
// lane/gen5-duty3-hubports-neon, was never merged and had no Rust client to call it). A --hub-port job reaches the
// listener its client serves on the client's 127.0.0.1:P through one confirmed SSH reverse forward to the node the
// job is placed on: the client proves the listener before anything is sent, job.preview picks the node, the remote
// proof reads the node's kernel TCP tables and refuses any listener on P that is not loopback-only, the submit pins the
// job to that node, and the forward lives exactly as long as this attached client follows the job. One carrier for
// all ports, no shared SSH master, no detached mode, never a job launcher: only this process's own ssh child is stopped.

import (
	"bufio"
	"errors"
	"fmt"
	"io"
	"net"
	"os"
	"os/exec"
	"regexp"
	"slices"
	"strconv"
	"strings"
	"syscall"
	"time"
)

// The dispatch.hub_port_* settings (rust/crates/fleetd-store/src/settings/shipped_fab.json) and their per-call env
// overrides (FAB_HUB_PORT_ALLOWED, _MIN, _MAX, _WAIT_S, _PROC_NET).
const (
	HubPortAllowedKey = "dispatch.hub_port_allowed"
	HubPortMinKey     = "dispatch.hub_port_min"
	HubPortMaxKey     = "dispatch.hub_port_max"
	HubPortWaitKey    = "dispatch.hub_port_wait_s"
	HubPortProcNetKey = "dispatch.hub_port_proc_net"

	// hubPortReady is the remote proof's one line once every forwarded port is proven loopback-only.
	hubPortReady = "FAB-PORTS-READY"
)

// hubPortProof is the remote proof (gen3 hubports.py listeners + proof_script): python3 -I on the node, no installed
// runner. It reads <proc_net>/tcp (and tcp6 when present), refuses any LISTEN socket on a forwarded port that is not
// loopback, refuses a port with no listener, prints the ready line, then holds until the client closes its stdin.
const hubPortProof = `import ipaddress,os,sys
def listeners(root, ports):
    found = {port: [] for port in ports}
    for name, width in (("tcp", 4), ("tcp6", 16)):
        try:
            with open(os.path.join(root, name), encoding="ascii") as stream:
                lines = stream.read().splitlines()[1:]
        except FileNotFoundError:
            if width == 16:
                continue
            raise ValueError("node bind proof UNKNOWN: tcp table absent") from None
        for line in lines:
            fields = line.split()
            if len(fields) < 4 or fields[3] != "0A":
                continue
            address, port = fields[1].split(":")
            port = int(port, 16)
            if port not in found:
                continue
            raw = bytes.fromhex(address)
            if len(raw) != width:
                raise ValueError("node bind proof UNKNOWN: address width differs")
            raw = b"".join(int.from_bytes(raw[i:i + 4], "big").to_bytes(4, sys.byteorder) for i in range(0, width, 4))
            ip = ipaddress.ip_address(raw)
            if not ip.is_loopback:
                raise ValueError("node forward is not loopback-only: %s:%s" % (ip, port))
            found[port].append(str(ip))
    missing = [str(port) for port, addresses in found.items() if not addresses]
    if missing:
        raise ValueError("node bind proof UNKNOWN: no listener on " + ",".join(missing))
    return found
try:
 listeners(sys.argv[1], [int(p) for p in sys.argv[2:]])
except Exception as exc:
 print('REFUSED '+str(exc), flush=True); raise SystemExit(2)
print('FAB-PORTS-READY',flush=True)
sys.stdin.buffer.read()
`

// HubPortPolicy is one call's dispatch.hub_port_* reading.
type HubPortPolicy struct {
	Allowed  bool
	Min, Max int
	Wait     time.Duration
	ProcNet  string
}

// ReadHubPortPolicy reads dispatch.hub_port_* for project: FAB_HUB_PORT_<NAME> first (per call), then the fab settings
// the route reads (project file, host file, catalog default; computeroute.go's one reader), each held to its law.
func ReadHubPortPolicy(project string) (HubPortPolicy, error) {
	var p HubPortPolicy
	state, err := NewRouteState("")
	if err != nil {
		return p, err
	}
	got := map[string]string{}
	for _, key := range []string{HubPortAllowedKey, HubPortMinKey, HubPortMaxKey, HubPortWaitKey, HubPortProcNetKey} {
		if raw, ok := os.LookupEnv("FAB_HUB_PORT_" + strings.ToUpper(strings.TrimPrefix(key, "dispatch.hub_port_"))); ok {
			got[key] = raw
		} else if value, err := state.Setting(key, project); err != nil {
			return p, err
		} else {
			got[key] = fmt.Sprint(value)
		}
	}
	if p.Allowed = slices.Contains([]string{"1", "True", "true"}, got[HubPortAllowedKey]); !p.Allowed && !slices.Contains([]string{"0", "False", "false"}, got[HubPortAllowedKey]) {
		return p, errors.New("dispatch.hub_port_allowed / FAB_HUB_PORT_ALLOWED must be boolean")
	}
	var waitS int
	for key, n := range map[string]*int{HubPortMinKey: &p.Min, HubPortMaxKey: &p.Max, HubPortWaitKey: &waitS} {
		if *n, err = strconv.Atoi(strings.TrimSpace(got[key])); err != nil {
			return p, errors.New("hub-port range/wait policy must be whole numbers")
		}
	}
	if p.Min < 1 || p.Min > p.Max || p.Max > 65535 || waitS <= 0 {
		return p, errors.New("hub-port range/wait policy is invalid")
	}
	if p.Wait, p.ProcNet = time.Duration(waitS)*time.Second, got[HubPortProcNetKey]; !strings.HasPrefix(p.ProcNet, "/") {
		return p, errors.New("hub-port proc_net must be an absolute kernel table directory")
	}
	return p, nil
}

// Carrier is the attached client's one SSH reverse forward for its job's hub ports.
type Carrier struct {
	ports  []int
	policy HubPortPolicy
	cmd    *exec.Cmd
	stdin  io.WriteCloser
	done   chan struct{}
}

// NewCarrier holds ports to the policy and proves each has a listener on the caller's loopback; nothing is sent yet.
func NewCarrier(ports []int, policy HubPortPolicy) (*Carrier, error) {
	if !policy.Allowed {
		return nil, errors.New("--hub-port is disabled by dispatch.hub_port_allowed; nothing was submitted")
	}
	for _, port := range ports {
		if port < policy.Min || port > policy.Max {
			return nil, fmt.Errorf("--hub-port %d is outside dispatch.hub_port_min/max", port)
		}
		conn, err := net.DialTimeout("tcp", net.JoinHostPort("127.0.0.1", strconv.Itoa(port)), policy.Wait)
		if err != nil {
			return nil, fmt.Errorf("--hub-port %d: no listener on the caller's loopback; nothing was submitted", port)
		}
		_ = conn.Close()
	}
	return &Carrier{ports: ports, policy: policy}, nil
}

// shellUnsafe is what Python's shlex.quote quotes: any byte outside [\w@%+=:,./-] (ASCII \w).
var shellUnsafe = regexp.MustCompile(`[^\w@%+=:,./-]`)

// shellQuote is Python's shlex.quote, so the remote words reach the node's shell as the proof's argv.
func shellQuote(word string) string {
	if word != "" && !shellUnsafe.MatchString(word) {
		return word
	}
	return "'" + strings.ReplaceAll(word, "'", "'\"'\"'") + "'"
}

// SSHArgv is the carrier's exact ssh line to host: BatchMode, ExitOnForwardFailure, no shared master, one
// -R 127.0.0.1:P:127.0.0.1:P per port, and the remote proof as one shell-quoted command.
func (c *Carrier) SSHArgv(host string) ([]string, error) {
	if host == "" || strings.HasPrefix(host, "-") || strings.ContainsAny(host, " \t\n\r\v\f") {
		return nil, errors.New("hub-port native placement returned no safe host")
	}
	argv := []string{"ssh", "-T", "-o", "BatchMode=yes", "-o", "ExitOnForwardFailure=yes", "-o", "ControlMaster=no",
		"-o", "ControlPath=none", "-o", fmt.Sprintf("ConnectTimeout=%d", int(c.policy.Wait/time.Second))}
	remote := "python3 -I -c " + shellQuote(hubPortProof) + " " + shellQuote(c.policy.ProcNet)
	for _, port := range c.ports {
		argv = append(argv, "-R", fmt.Sprintf("127.0.0.1:%d:127.0.0.1:%d", port, port))
		remote += " " + strconv.Itoa(port)
	}
	return append(argv, host, remote), nil
}

// Start opens the forward to host and waits, up to dispatch.hub_port_wait_s, for the node's proof that every port
// listens on loopback only. Any other answer, or none, closes the carrier and refuses: nothing was submitted.
func (c *Carrier) Start(host string) error {
	c.Close()
	argv, err := c.SSHArgv(host)
	if err != nil {
		return err
	}
	cmd := exec.Command(argv[0], argv[1:]...)
	cmd.WaitDelay = time.Second // a stray holder of ssh's pipes never keeps Wait, and so Close, from returning
	stdin, err := cmd.StdinPipe()
	var stdout io.ReadCloser
	if err == nil {
		stdout, err = cmd.StdoutPipe()
	}
	if err == nil {
		err = cmd.Start()
	}
	if err != nil {
		return fmt.Errorf("hub-port carrier not confirmed: %v; nothing was submitted", err)
	}
	c.cmd, c.stdin, c.done = cmd, stdin, make(chan struct{})
	answered := make(chan string, 1)
	go func() {
		line, _ := bufio.NewReader(io.LimitReader(stdout, 4096)).ReadString('\n')
		answered <- strings.TrimSpace(line)
		_, _ = io.Copy(io.Discard, stdout) // the proof says one line; keep the pipe drained until ssh ends
		_ = cmd.Wait()
		close(c.done)
	}()
	select {
	case answer := <-answered:
		if answer == hubPortReady && c.Alive() {
			return nil
		}
		c.Close()
		if answer == "" {
			answer = "SSH ended"
		}
		return fmt.Errorf("hub-port carrier not confirmed: %s; nothing was submitted", answer)
	case <-time.After(c.policy.Wait):
		c.Close()
		return errors.New("hub-port carrier confirmation UNKNOWN: deadline exceeded; nothing was submitted")
	}
}

// Alive is whether this carrier's own ssh still runs.
func (c *Carrier) Alive() bool {
	if c == nil || c.done == nil {
		return false
	}
	select {
	case <-c.done:
		return false
	default:
		return true
	}
}

// Close ends the forward: EOF on the proof's stdin ends it on the node and ssh with it; past the carrier's wait, a
// TERM and then a KILL to this process's own ssh child, never anything else. Each step waits at most the carrier's
// wait. Safe to call twice, or before Start.
func (c *Carrier) Close() {
	if c == nil || c.cmd == nil {
		return
	}
	proc := c.cmd.Process
	c.cmd = nil
	_ = c.stdin.Close()
	for _, step := range []func(){func() {}, func() { _ = proc.Signal(syscall.SIGTERM) }, func() { _ = proc.Kill() }} {
		step()
		select {
		case <-c.done:
			return
		case <-time.After(c.policy.Wait):
		}
	}
}
