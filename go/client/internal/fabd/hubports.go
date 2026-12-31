package fabd


import (
	"bufio"
	"errors"
	"fmt"
	"io"
	"maps"
	"net"
	"os"
	"os/exec"
	"regexp"
	"slices"
	"strconv"
	"strings"
	"sync"
	"syscall"
	"time"
)

// The one hub-port setting (rust/crates/fleetd-store/src/settings/shipped_fab.json) and its per-call env override
// FAB_HUB_PORT_ALLOWED.
const (
	HubPortAllowedKey = "dispatch.hub_port_allowed"

	// hubPortReady is the remote proof's one line once every forwarded port is proven loopback-only.
	hubPortReady = "FAB-PORTS-READY"

	// sshStderrTail is how much of ssh's own stderr a refusal quotes: its last 2 KiB.
	sshStderrTail = 2048
)

// HubPortRefusal is Start's refusal when the box refused the forward itself: ssh said so in its own words, or the
// remote proof answered REFUSED, so the caller may ask another box without reading the words. Only these refusals of
// the forward are marked; a timeout and every other end of ssh is not.
type HubPortRefusal struct {
	Host string
	Err  error
}

func (e *HubPortRefusal) Error() string { return e.Err.Error() }
func (e *HubPortRefusal) Unwrap() error { return e.Err }

// sshRefusesForward is ssh's own refusal of a port forward, under ExitOnForwardFailure: "Error: remote port forwarding
// failed for listen port P". Its words are the one answer a refused forward leaves behind.
var sshRefusesForward = regexp.MustCompile(`remote port forwarding failed`)

var proofRefusesForward = regexp.MustCompile(`^REFUSED `)

// tailWriter keeps the last sshStderrTail bytes of ssh's stderr, which never reaches the caller's terminal.
type tailWriter struct {
	sync.Mutex
	b []byte
}

func (t *tailWriter) Write(p []byte) (int, error) {
	t.Lock()
	defer t.Unlock()
	t.b = append(t.b, p...)
	t.b = t.b[max(0, len(t.b)-sshStderrTail):]
	return len(p), nil
}

// said is the tail on one line, " (ssh: ...)", or "" when ssh said nothing.
func (t *tailWriter) said() string {
	t.Lock()
	defer t.Unlock()
	if s := strings.Join(strings.Fields(string(t.b)), " "); s != "" {
		return " (ssh: " + s + ")"
	}
	return ""
}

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

// hubPortDefaults are the bounds of a forward nobody ever set another way: any unprivileged port, 20 s for the caller's
// listener and its SSH carrier, and the kernel's own TCP tables as the proof that every forward is loopback-only.
// FAB_HUB_PORT_MIN, _MAX, _WAIT_S and _PROC_NET change them for one call.
var hubPortDefaults = map[string]string{"MIN": "1024", "MAX": "65535", "WAIT_S": "20", "PROC_NET": "/proc/net"}

// HubPortPolicy is one call's hub-port reading.
type HubPortPolicy struct {
	Allowed  bool
	Min, Max int
	Wait     time.Duration
	ProcNet  string
}

// ReadHubPortPolicy reads one call's hub-port policy: FAB_HUB_PORT_<NAME> first, then for ALLOWED the fab setting for project
// (computeroute.go's one reader), for the bounds hubPortDefaults.
func ReadHubPortPolicy(project string) (HubPortPolicy, error) {
	var p HubPortPolicy
	allowed, ok := os.LookupEnv("FAB_HUB_PORT_ALLOWED")
	if !ok {
		state, err := NewRouteState("")
		if err != nil {
			return p, err
		}
		value, err := state.Setting(HubPortAllowedKey, project)
		if err != nil {
			return p, err
		}
		allowed = fmt.Sprint(value)
	}
	got := maps.Clone(hubPortDefaults)
	for name := range got {
		if raw, ok := os.LookupEnv("FAB_HUB_PORT_" + name); ok {
			got[name] = raw
		}
	}
	var err error
	if p.Allowed = slices.Contains([]string{"1", "True", "true"}, allowed); !p.Allowed && !slices.Contains([]string{"0", "False", "false"}, allowed) {
		return p, errors.New("dispatch.hub_port_allowed / FAB_HUB_PORT_ALLOWED must be boolean")
	}
	var waitS int
	for key, n := range map[string]*int{"MIN": &p.Min, "MAX": &p.Max, "WAIT_S": &waitS} {
		if *n, err = strconv.Atoi(strings.TrimSpace(got[key])); err != nil {
			return p, errors.New("hub-port range/wait policy must be whole numbers")
		}
	}
	if p.Min < 1 || p.Min > p.Max || p.Max > 65535 || waitS <= 0 {
		return p, errors.New("hub-port range/wait policy is invalid")
	}
	if p.Wait, p.ProcNet = time.Duration(waitS)*time.Second, got["PROC_NET"]; !strings.HasPrefix(p.ProcNet, "/") {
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
			return nil, fmt.Errorf("--hub-port %d is outside %d to %d", port, policy.Min, policy.Max)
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

// Start opens the forward to host and waits, up to policy.Wait, for the node's proof that every port
// listens on loopback only. Any other answer, or none, closes the carrier and refuses, naming host and the tail of
// ssh's stderr: nothing was submitted. When ssh itself refused the forward, or the remote proof answered REFUSED, the
// refusal is a *HubPortRefusal: the node forwards no port at all, and the caller may ask another box.
func (c *Carrier) Start(host string) error {
	c.Close()
	argv, err := c.SSHArgv(host)
	if err != nil {
		return err
	}
	cmd := exec.Command(argv[0], argv[1:]...)
	cmd.WaitDelay = time.Second // a stray holder of ssh's pipes never keeps Wait, and so Close, from returning
	sshErr := new(tailWriter)
	cmd.Stderr = sshErr
	stdin, err := cmd.StdinPipe()
	var stdout io.ReadCloser
	if err == nil {
		stdout, err = cmd.StdoutPipe()
	}
	if err == nil {
		err = cmd.Start()
	}
	if err != nil {
		return fmt.Errorf("hub-port carrier to %s not confirmed: %v; nothing was submitted", host, err)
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
		c.Close() // waits for ssh's end, so its stderr is all in sshErr
		if answer == "" {
			answer = "SSH ended"
		}
		err := fmt.Errorf("hub-port carrier to %s not confirmed: %s%s; nothing was submitted", host, answer, sshErr.said())
		if sshRefusesForward.MatchString(err.Error()) || proofRefusesForward.MatchString(answer) {
			return &HubPortRefusal{Host: host, Err: err}
		}
		return err
	case <-time.After(c.policy.Wait):
		c.Close()
		return fmt.Errorf("hub-port carrier to %s confirmation UNKNOWN: deadline exceeded%s; nothing was submitted", host, sshErr.said())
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
