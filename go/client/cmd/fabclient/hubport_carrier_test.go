package fabclient


import (
	"bufio"
	"encoding/json"
	"fmt"
	"net"
	"os"
	"path/filepath"
	"slices"
	"strconv"
	"strings"
	"sync"
	"syscall"
	"testing"

	"github.com/akapug/fleet/client/internal/fabd"
)

// wantNames reads a placement list as the caller asked it, whatever the decoder kept it as ([]string from the go
// client, []any from a JSON reply), and fails the test when a named box is missing from it.
func wantNames(t *testing.T, v any, want ...string) []string {
	t.Helper()
	got := fabd.Names(v)
	for _, name := range want {
		if !slices.Contains(got, name) {
			t.Fatalf("exclude_hosts = %#v, want it to carry %s", got, name)
		}
	}
	return got
}

// fakeSSH writes an ssh that records its argv and pid, runs the remote command here (this host plays the node), and
// records its exit once the remote command ends (the client closed its stdin, or killed it).
const fakeSSH = "#!/bin/sh\n" +
	"d=\"$FAKE_SSH_DIR\"\n" +
	"printf '%s\\n' \"$@\" > \"$d/argv\"\n" +
	"echo $$ > \"$d/pid\"\n" +
	"eval \"remote=\\${$#}\"\n" +
	"sh -c \"$remote\"\n" +
	"rc=$?\n" +
	"echo \"$rc\" > \"$d/closed\"\n" +
	"exit $rc\n"

// loopbackListener listens on a loopback port that nothing else on this machine listens on, at any address. Asking for
// 127.0.0.1:0 is not enough: the kernel may hand out a port that another program holds on another address, and the proof
// then rightly refuses it. first holds ports to try before the kernel's own choice.
func loopbackListener(t *testing.T, first ...int) net.Listener {
	t.Helper()
	var last error
	for try := range 20 {
		want := 0
		if try < len(first) {
			want = first[try]
		}
		every, err := net.Listen("tcp", ":"+strconv.Itoa(want)) // every address: refused when anybody holds the port
		if err != nil {
			last = err
			continue
		}
		port := every.Addr().(*net.TCPAddr).Port
		_ = every.Close()
		ln, err := net.Listen("tcp", "127.0.0.1:"+strconv.Itoa(port))
		if err == nil {
			return ln
		}
		last = err
	}
	t.Fatalf("no port free on every address in 20 tries: %v", last)
	return nil
}

// danger: release: a port that another program holds on another address fails a test of a good build, and the
// checks after it never run
func TestTheRigTakesNoPortThatAnotherAddressHolds(t *testing.T) {
	addrs, err := net.InterfaceAddrs()
	if err != nil {
		t.Fatal(err)
	}
	for _, a := range addrs {
		ip, ok := a.(*net.IPNet)
		if !ok || ip.IP.To4() == nil || ip.IP.IsLoopback() {
			continue
		}
		other, err := net.Listen("tcp", net.JoinHostPort(ip.IP.String(), "0"))
		if err != nil {
			t.Fatal(err)
		}
		defer other.Close()
		held := other.Addr().(*net.TCPAddr).Port
		ln := loopbackListener(t, held)
		defer ln.Close()
		if got := ln.Addr().(*net.TCPAddr).Port; got == held {
			t.Fatalf("the rig took port %d, which %s holds", got, other.Addr())
		}
		return
	}
	t.Skip("this machine has no address but loopback, so no other address can hold a port")
}

// closedPort is a port nothing listens on.
func closedPort(t *testing.T) int {
	t.Helper()
	ln := loopbackListener(t)
	port := ln.Addr().(*net.TCPAddr).Port
	_ = ln.Close()
	return port
}

type hubPortRig struct {
	sshDir string
	bin    string // the PATH dir holding the fake ssh; a test may replace it
	ports  []int
}

// newHubPortRig serves n loopback listeners (each answers "hub-console") and puts the fake ssh first on PATH.
func newHubPortRig(t *testing.T, n int) *hubPortRig {
	t.Helper()
	rig := &hubPortRig{sshDir: t.TempDir(), bin: t.TempDir()}
	bin := rig.bin
	if err := os.WriteFile(filepath.Join(bin, "ssh"), []byte(fakeSSH), 0o755); err != nil {
		t.Fatal(err)
	}
	t.Setenv("PATH", bin+string(os.PathListSeparator)+os.Getenv("PATH"))
	t.Setenv("FAKE_SSH_DIR", rig.sshDir)
	for i := 0; i < n; i++ {
		ln := loopbackListener(t)
		t.Cleanup(func() { _ = ln.Close() })
		go func() {
			for {
				c, err := ln.Accept()
				if err != nil {
					return
				}
				_, _ = c.Write([]byte("hub-console\n"))
				_ = c.Close()
			}
		}()
		rig.ports = append(rig.ports, ln.Addr().(*net.TCPAddr).Port)
	}
	slices.Sort(rig.ports)
	return rig
}

func (r *hubPortRig) file(name string) (string, bool) {
	raw, err := os.ReadFile(filepath.Join(r.sshDir, name))
	return strings.TrimSpace(string(raw)), err == nil
}

// sshAlive is whether the fake ssh this client started still runs.
func (r *hubPortRig) sshAlive() bool {
	raw, ok := r.file("pid")
	if !ok {
		return false
	}
	pid, err := strconv.Atoi(raw)
	if err != nil {
		return false
	}
	if _, closed := r.file("closed"); closed {
		return false
	}
	return syscall.Kill(pid, 0) == nil
}

// dialHub is the job on its node dialing the hub port: through the forward, the client's own listener answers.
func dialHub(port int) string {
	c, err := net.Dial("tcp", fmt.Sprintf("127.0.0.1:%d", port))
	if err != nil {
		return "dial: " + err.Error()
	}
	defer c.Close()
	line, _ := bufio.NewReader(c).ReadString('\n')
	return strings.TrimSpace(line)
}

type hubPortFabd struct {
	mu       sync.Mutex
	order    []string
	previews []map[string]any
	submits  []map[string]any
	reached  []string
	aliveAt  []bool
	hosts    []string
}

func (h *hubPortFabd) start(t *testing.T, rootDir, tree string, ports []int, rig *hubPortRig) {
	rcpt, _ := json.Marshal(map[string]any{"outcome": "ACCEPTED", "receipt_id": "rcpt_hub_1", "commit_seq": 1})
	startFakeServer(t, rootDir, "demo", "repo", func(_ net.Conn, req map[string]any) (map[string]any, bool) {
		h.mu.Lock()
		defer h.mu.Unlock()
		op := fmt.Sprint(req["op"])
		h.order = append(h.order, op)
		switch op {
		case "source.check":
			return map[string]any{"ok": true, "held": true, "tree": tree}, true
		case "job.preview", "hub.port.preview":
			h.previews = append(h.previews, req)
			if pl, ok := req["placement"].(map[string]any); ok {
				if hst, _ := pl["host"].(string); hst != "" {
					// A pinned node the caller or the carrier excluded is refused (as fabd does).
					for _, e := range fabd.Names(pl["exclude_hosts"]) {
						if e == hst {
							return map[string]any{"ok": false, "error": "PLACEMENT_ERROR", "detail": "pinned_host_excluded"}, true
						}
					}
				}
			}
			host := "node-a"
			if i := len(h.previews) - 1; i >= 0 && i < len(h.hosts) {
				host = h.hosts[i]
			}
			return map[string]any{"ok": true, "host": host, "transport_host": host, "hub_port_place_wait_s": 1800}, true
		case "job.submit":
			h.submits = append(h.submits, req)
			h.aliveAt = append(h.aliveAt, rig.sshAlive())
			return map[string]any{"ok": true, "job": "job_hub_1", "project_id": "demo", "state": "ACCEPTED",
				"receipt": string(rcpt), "replayed": false}, true
		case "job.wait":
			for _, p := range ports {
				h.reached = append(h.reached, dialHub(p))
			}
			h.aliveAt = append(h.aliveAt, rig.sshAlive())
			return map[string]any{"ok": true, "job": map[string]any{"job_id": "job_hub_1", "state": "SUCCEEDED",
				"node": "node-a", "terminal": true, "exit_code": 0, "revision": 2}}, true
		case "job.log":
			return map[string]any{"ok": true, "text": "", "next": 0, "eof": true, "total": 0, "stored": 0}, true
		default:
			return map[string]any{"ok": false, "error": "UNKNOWN_OPERATION", "detail": op}, true
		}
	})
}

func hubPortEnv(t *testing.T) string {
	home := t.TempDir()
	t.Setenv("FAB_HOME", home)
	t.Setenv("FLEET_CHAT_NAME", "")
	t.Setenv("CLAUDE_CODE_SESSION_ID", "")
	for _, name := range []string{"FAB_HUB_PORT_ALLOWED", "FAB_HUB_PORT_MIN", "FAB_HUB_PORT_MAX", "FAB_HUB_PORT_WAIT_S", "FAB_HUB_PORT_PROC_NET"} {
		t.Setenv(name, "")
		_ = os.Unsetenv(name)
	}
	return home
}

func TestHubPortCarrierForwardsToThePlacedNodeAndEndsWithTheJob(t *testing.T) {
	hubPortEnv(t)
	repoDir, tree := initGitBranchRepo(t, "main")
	rig := newHubPortRig(t, 1)
	port := rig.ports[0]
	rootDir := filepath.Join(t.TempDir(), "client-root")
	fabd := &hubPortFabd{}
	fabd.start(t, rootDir, tree, rig.ports, rig)

	code, _, stderr := captureRun([]string{"test", "--client-root", rootDir, "--repo", repoDir, "--no-snapshot",
		"--hub-port", strconv.Itoa(port), "--quiet", "--", "true"})
	if code != 0 {
		t.Fatalf("fab test --hub-port exit = %d, want 0; stderr=%q", code, stderr)
	}
	fabd.mu.Lock()
	defer fabd.mu.Unlock()
	if len(fabd.previews) != 1 || len(fabd.submits) != 1 {
		t.Fatalf("previews=%d submits=%d, want 1 and 1 (order %v)", len(fabd.previews), len(fabd.submits), fabd.order)
	}
	if slices.Index(fabd.order, "job.preview") > slices.Index(fabd.order, "job.submit") {
		t.Fatalf("the preview must pick the node before the submit: %v", fabd.order)
	}
	argv, ok := rig.file("argv")
	if !ok {
		t.Fatal("no ssh carrier was started")
	}
	words := strings.Split(argv, "\n")
	for _, want := range []string{"-T", "BatchMode=yes", "ExitOnForwardFailure=yes", "ControlMaster=no", "ControlPath=none",
		fmt.Sprintf("127.0.0.1:%d:127.0.0.1:%d", port, port), "node-a"} {
		if !slices.Contains(words, want) {
			t.Fatalf("ssh argv lacks %q: %q", want, words)
		}
	}
	placement, _ := fabd.submits[0]["placement"].(map[string]any)
	if placement["host"] != "node-a" || strings.TrimSpace(fmt.Sprint(placement["strict"])) == "" || placement["strict"] == nil {
		t.Fatalf("submit placement = %#v, want a strict pin to the previewed node-a", placement)
	}
	if ports, _ := fabd.submits[0]["hub_ports"].([]any); len(ports) != 1 || int(ports[0].(float64)) != port {
		t.Fatalf("submit hub_ports = %#v, want [%d]", fabd.submits[0]["hub_ports"], port)
	}
	if len(fabd.reached) != 1 || fabd.reached[0] != "hub-console" {
		t.Fatalf("the job's dial of 127.0.0.1:%d read %q, want the client's hub-console", port, fabd.reached)
	}
	if len(fabd.aliveAt) != 2 || !fabd.aliveAt[0] || !fabd.aliveAt[1] {
		t.Fatalf("the carrier must run from before the submit until the job ends: alive at submit, wait = %v", fabd.aliveAt)
	}
	if _, closed := rig.file("closed"); !closed {
		t.Fatal("the carrier still runs after the job ended: the forward must end with the job")
	}
}

// The forward holds the job to one node, so a pin that may move is refused where the flags are read. The preview took it,
// a carrier started, and only the submit refused the pair.
func TestHubPortWithFallbackIsRefusedBeforeAnythingIsAsked(t *testing.T) {
	hubPortEnv(t)
	repoDir, tree := initGitBranchRepo(t, "main")
	rig := newHubPortRig(t, 1)
	rootDir := filepath.Join(t.TempDir(), "client-root")
	fabd := &hubPortFabd{}
	fabd.start(t, rootDir, tree, rig.ports, rig)

	code, _, stderr := captureRun([]string{"test", "--client-root", rootDir, "--repo", repoDir, "--no-snapshot",
		"--hub-port", strconv.Itoa(rig.ports[0]), "--fallback", "--quiet", "--", "true"})
	if code != 1 || !strings.Contains(stderr, "--hub-port cannot be used with --fallback") {
		t.Fatalf("exit=%d stderr=%q, want 1 naming both flags", code, stderr)
	}
	fabd.mu.Lock()
	defer fabd.mu.Unlock()
	if len(fabd.previews) != 0 || len(fabd.submits) != 0 {
		t.Fatalf("previews=%d submits=%d, want none asked", len(fabd.previews), len(fabd.submits))
	}
}

func TestHubPortCarrierRefusesANonLoopbackNodeListener(t *testing.T) {
	hubPortEnv(t)
	repoDir, tree := initGitBranchRepo(t, "main")
	rig := newHubPortRig(t, 1)
	port := rig.ports[0]
	// The node's kernel table shows the forwarded port bound on every address (0.0.0.0), as a GatewayPorts sshd would.
	procNet := t.TempDir()
	table := "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n" +
		fmt.Sprintf("   0: 00000000:%04X 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 1 1 0 100 0 0 10 0\n", port)
	if err := os.WriteFile(filepath.Join(procNet, "tcp"), []byte(table), 0o644); err != nil {
		t.Fatal(err)
	}
	t.Setenv("FAB_HUB_PORT_PROC_NET", procNet)
	rootDir := filepath.Join(t.TempDir(), "client-root")
	fabd := &hubPortFabd{}
	fabd.start(t, rootDir, tree, rig.ports, rig)

	code, _, stderr := captureRun([]string{"test", "--client-root", rootDir, "--repo", repoDir, "--no-snapshot",
		"--hub-port", strconv.Itoa(port), "--quiet", "--", "true"})
	if code != 1 || !strings.Contains(stderr, "not loopback-only") || !strings.Contains(stderr, "nothing was submitted") {
		t.Fatalf("exit=%d stderr=%q, want 1 naming a node forward that is not loopback-only", code, stderr)
	}
	fabd.mu.Lock()
	defer fabd.mu.Unlock()
	if len(fabd.submits) != 0 {
		t.Fatalf("a refused carrier submitted %d jobs, want 0", len(fabd.submits))
	}
	if rig.sshAlive() {
		t.Fatal("a refused carrier left its ssh running")
	}
}

func TestHubPortAllowedFalseRefusesBeforeSubmit(t *testing.T) {
	home := hubPortEnv(t)
	if err := os.MkdirAll(filepath.Join(home, "_global"), 0o700); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(home, "_global", "settings.json"), []byte(`{"dispatch.hub_port_allowed": false}`), 0o600); err != nil {
		t.Fatal(err)
	}
	repoDir, tree := initGitBranchRepo(t, "main")
	rig := newHubPortRig(t, 1)
	rootDir := filepath.Join(t.TempDir(), "client-root")
	fabd := &hubPortFabd{}
	fabd.start(t, rootDir, tree, rig.ports, rig)

	code, _, stderr := captureRun([]string{"test", "--client-root", rootDir, "--repo", repoDir, "--no-snapshot",
		"--hub-port", strconv.Itoa(rig.ports[0]), "--quiet", "--", "true"})
	if code != 1 || !strings.Contains(stderr, "dispatch.hub_port_allowed") {
		t.Fatalf("exit=%d stderr=%q, want 1 naming dispatch.hub_port_allowed", code, stderr)
	}
	fabd.mu.Lock()
	defer fabd.mu.Unlock()
	if len(fabd.submits) != 0 || len(fabd.previews) != 0 {
		t.Fatalf("a disabled hub port sent previews=%d submits=%d, want none", len(fabd.previews), len(fabd.submits))
	}
	if _, started := rig.file("argv"); started {
		t.Fatal("a disabled hub port started an ssh carrier")
	}
}

// The stub is ssh refusing the forward the way OpenSSH does under ExitOnForwardFailure.
func TestHubPortCarrierRefusalNamesTheNodeAndSSHsReason(t *testing.T) {
	hubPortEnv(t)
	repoDir, tree := initGitBranchRepo(t, "main")
	rig := newHubPortRig(t, 1)
	port := rig.ports[0]
	sshSays := fmt.Sprintf("Error: remote port forwarding failed for listen port %d", port)
	failing := "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"$FAKE_SSH_DIR/argv\"\necho '" + sshSays + "' >&2\nexit 255\n"
	if err := os.WriteFile(filepath.Join(rig.bin, "ssh"), []byte(failing), 0o755); err != nil {
		t.Fatal(err)
	}
	rootDir := filepath.Join(t.TempDir(), "client-root")
	fabd := &hubPortFabd{}
	fabd.start(t, rootDir, tree, rig.ports, rig)

	code, _, stderr := captureRun([]string{"test", "--client-root", rootDir, "--repo", repoDir, "--no-snapshot",
		"--hub-port", strconv.Itoa(port), "--quiet", "--", "true"})
	refusal := ""
	for _, line := range strings.Split(stderr, "\n") {
		if strings.Contains(line, "hub-port carrier") {
			refusal = line
		}
	}
	if code != 1 || !strings.Contains(refusal, "node-a") || !strings.Contains(refusal, sshSays) ||
		!strings.Contains(refusal, "nothing was submitted") {
		t.Fatalf("exit=%d refusal=%q (stderr=%q), want 1 and one refusal naming node-a, ssh's %q and nothing was submitted",
			code, refusal, stderr, sshSays)
	}
	if _, started := rig.file("argv"); !started {
		t.Fatal("the failing ssh was never started: the test proves nothing")
	}
	t.Logf("refusal: %s", refusal)
	fabd.mu.Lock()
	defer fabd.mu.Unlock()
	if len(fabd.submits) != 0 {
		t.Fatalf("a refused carrier submitted %d jobs, want 0", len(fabd.submits))
	}
}

func TestHubPortCarrierRefusedForwardMovesToAnotherBox(t *testing.T) {
	hubPortEnv(t)
	repoDir, tree := initGitBranchRepo(t, "main")
	rig := newHubPortRig(t, 1)
	port := rig.ports[0]
	sshSays := fmt.Sprintf("Error: remote port forwarding failed for listen port %d", port)
	// ssh answers the first box by refusing the forward, every other by the ordinary proof script (the "node" is this
	// host, so its loopback is the client's).
	fwdRefusal := "#!/bin/sh\n" +
		"d=\"$FAKE_SSH_DIR\"\n" +
		"printf '%s\\n' \"$@\" > \"$d/argv\"\n" +
		"echo $$ > \"$d/pid\"\n" +
		"eval \"host=\\${$#}\" 2>/dev/null || true\n" +
		"for a in \"$@\"; do case \"$a\" in node-a) host=\"$a\";; esac; done\n" +
		"if [ \"$host\" = node-a ]; then echo '" + sshSays + "' >&2; exit 255; fi\n" +
		"eval \"remote=\\${$#}\"\n" +
		"sh -c \"$remote\"\n" +
		"rc=$?\n" +
		"echo \"$rc\" > \"$d/closed\"\n" +
		"exit $rc\n"
	if err := os.WriteFile(filepath.Join(rig.bin, "ssh"), []byte(fwdRefusal), 0o755); err != nil {
		t.Fatal(err)
	}
	rootDir := filepath.Join(t.TempDir(), "client-root")
	fabd := &hubPortFabd{}
	fabd.mu.Lock()
	fabd.hosts = []string{"node-a", "node-b"}
	fabd.mu.Unlock()
	fabd.start(t, rootDir, tree, rig.ports, rig)

	code, _, stderr := captureRun([]string{"test", "--client-root", rootDir, "--repo", repoDir, "--no-snapshot",
		"--hub-port", strconv.Itoa(port), "--quiet", "--", "true"})
	if code != 0 {
		t.Fatalf("fab test --hub-port exit = %d, want 0 (the second box took the carrier); stderr=%q", code, stderr)
	}
	fabd.mu.Lock()
	defer fabd.mu.Unlock()
	if len(fabd.previews) != 2 || len(fabd.submits) != 1 {
		t.Fatalf("previews=%d submits=%d, want 2 and 1 (order %v)", len(fabd.previews), len(fabd.submits), fabd.order)
	}
	// The first preview carried no exclusion; the second carried the refused box's name.
	firstPl, _ := fabd.previews[0]["placement"].(map[string]any)
	if got := firstPl["exclude_hosts"]; got != nil {
		t.Fatalf("first preview carried exclude_hosts=%#v, want none", got)
	}
	secondPl, _ := fabd.previews[1]["placement"].(map[string]any)
	if got := wantNames(t, secondPl["exclude_hosts"], "node-a"); !slices.Equal(got, []string{"node-a"}) {
		t.Fatalf("second preview exclude_hosts = %#v, want [node-a]", secondPl["exclude_hosts"])
	}
	if secondPl["host"] != nil || secondPl["strict"] != nil {
		t.Fatalf("second preview carried host=%#v strict=%#v, want neither pinned after refusal", secondPl["host"], secondPl["strict"])
	}
	// The submit is hard-pinned to the box that DID forward, and ran there.
	subPl, _ := fabd.submits[0]["placement"].(map[string]any)
	if subPl["host"] != "node-b" || fmt.Sprint(subPl["strict"]) == "" {
		t.Fatalf("submit placement = %#v, want a strict pin to node-b", subPl)
	}
	if key := fabd.submits[0]["key"]; key == nil || fabd.previews[0]["key"] != key || fabd.previews[1]["key"] != key {
		t.Fatalf("keys: previews %v and %v, submit %v, want the submit's one identity on all", fabd.previews[0]["key"], fabd.previews[1]["key"], key)
	}
	if got := wantNames(t, subPl["exclude_hosts"], "node-a"); !slices.Equal(got, []string{"node-a"}) {
		t.Fatalf("submit exclude_hosts = %#v, want the refused box carried into the submit", subPl["exclude_hosts"])
	}
	if len(fabd.reached) != 1 || fabd.reached[0] != "hub-console" {
		t.Fatalf("the job's dial of 127.0.0.1:%d read %q, want hub-console", port, fabd.reached)
	}
	argv, ok := rig.file("argv")
	if !ok {
		t.Fatal("no ssh carrier was started")
	}
	if !strings.Contains(argv, "node-b") {
		t.Fatalf("the last ssh argv does not name node-b: %q", argv)
	}
	if _, started := rig.file("pid"); !started {
		t.Fatal("the refusing ssh was never started: the test proves nothing")
	}
}

func TestHubPortCarrierRefusalKeepsTheCallersExclusions(t *testing.T) {
	hubPortEnv(t)
	t.Setenv("FAB_EXCLUDE_HOSTS", "node-y")
	repoDir, tree := initGitBranchRepo(t, "main")
	rig := newHubPortRig(t, 1)
	port := rig.ports[0]
	sshSays := fmt.Sprintf("Error: remote port forwarding failed for listen port %d", port)
	// ssh refuses the forward on node-a only; every other box runs the ordinary proof script.
	fwdRefusal := "#!/bin/sh\n" +
		"d=\"$FAKE_SSH_DIR\"\n" +
		"printf '%s\\n' \"$@\" > \"$d/argv\"\n" +
		"echo $$ > \"$d/pid\"\n" +
		"eval \"host=\\${$#}\" 2>/dev/null || true\n" +
		"for a in \"$@\"; do case \"$a\" in node-a) host=\"$a\";; esac; done\n" +
		"if [ \"$host\" = node-a ]; then echo '" + sshSays + "' >&2; exit 255; fi\n" +
		"eval \"remote=\\${$#}\"\n" +
		"sh -c \"$remote\"\n" +
		"rc=$?\n" +
		"echo \"$rc\" > \"$d/closed\"\n" +
		"exit $rc\n"
	if err := os.WriteFile(filepath.Join(rig.bin, "ssh"), []byte(fwdRefusal), 0o755); err != nil {
		t.Fatal(err)
	}
	rootDir := filepath.Join(t.TempDir(), "client-root")
	fake := &hubPortFabd{}
	fake.mu.Lock()
	fake.hosts = []string{"node-a", "node-b"}
	fake.mu.Unlock()
	fake.start(t, rootDir, tree, rig.ports, rig)

	code, _, stderr := captureRun([]string{"test", "--client-root", rootDir, "--repo", repoDir, "--no-snapshot",
		"--hub-port", strconv.Itoa(port), "--exclude-host", "node-z", "--quiet", "--", "true"})
	if code != 0 {
		t.Fatalf("fab test --hub-port exit = %d, want 0 (the second box took the carrier); stderr=%q", code, stderr)
	}
	fake.mu.Lock()
	defer fake.mu.Unlock()
	if len(fake.previews) != 2 || len(fake.submits) != 1 {
		t.Fatalf("previews=%d submits=%d, want 2 and 1 (order %v)", len(fake.previews), len(fake.submits), fake.order)
	}
	// The first preview carried the caller's own list; the second carried it beside the refused box.
	firstPl, _ := fake.previews[0]["placement"].(map[string]any)
	if got := wantNames(t, firstPl["exclude_hosts"], "node-z", "node-y"); len(got) != 2 {
		t.Fatalf("first preview exclude_hosts = %#v, want the caller's [node-y node-z] only", got)
	}
	secondPl, _ := fake.previews[1]["placement"].(map[string]any)
	if got := wantNames(t, secondPl["exclude_hosts"], "node-z", "node-y", "node-a"); len(got) != 3 {
		t.Fatalf("second preview exclude_hosts = %#v, want the caller's list beside node-a", got)
	}
	subPl, _ := fake.submits[0]["placement"].(map[string]any)
	if got := wantNames(t, subPl["exclude_hosts"], "node-z", "node-y", "node-a"); len(got) != 3 {
		t.Fatalf("submit exclude_hosts = %#v, want the caller's list beside node-a", got)
	}
}

// A box that refused is never tried a second time, and each one is named with its reason. danger: release: the
// live release is never walked.
func TestHubPortARefusedBoxNamedAgainIsNotTriedAgain(t *testing.T) {
	hubPortEnv(t)
	repoDir, tree := initGitBranchRepo(t, "main")
	rig := newHubPortRig(t, 1)
	// ssh refuses every forward and counts its own starts.
	refusesAll := "#!/bin/sh\necho x >> \"$FAKE_SSH_DIR/starts\"\necho 'Error: remote port forwarding failed' >&2\nexit 255\n"
	if err := os.WriteFile(filepath.Join(rig.bin, "ssh"), []byte(refusesAll), 0o755); err != nil {
		t.Fatal(err)
	}
	rootDir := filepath.Join(t.TempDir(), "client-root")
	fake := &hubPortFabd{hosts: []string{"node-a", "node-b", "node-b", "node-b"}}
	fake.start(t, rootDir, tree, rig.ports, rig)

	code, _, stderr := captureRun([]string{"test", "--client-root", rootDir, "--repo", repoDir, "--no-snapshot",
		"--hub-port", strconv.Itoa(rig.ports[0]), "--quiet", "--", "true"})
	for _, want := range []string{"carrier to node-a not confirmed", "carrier to node-b not confirmed", "named node-b again"} {
		if code != 1 || !strings.Contains(stderr, want) {
			t.Fatalf("exit=%d stderr=%q, want 1 saying %q", code, stderr, want)
		}
	}
	if starts, _ := rig.file("starts"); len(strings.Fields(starts)) != 2 {
		t.Fatalf("ssh started %q times, want once for each of two boxes", starts)
	}
	fake.mu.Lock()
	defer fake.mu.Unlock()
	if len(fake.submits) != 0 {
		t.Fatalf("submits=%d, want none", len(fake.submits))
	}
}

// The bound on waiting for a box is also the bound on moving off boxes that forward no port: names that keep changing
// never ran out, and each got the whole wait anew.
// danger: release: the live release is never walked.
func TestHubPortMovingOffRefusedBoxesEndsWithinItsBound(t *testing.T) {
	hubPortEnv(t)
	repoDir, tree := initGitBranchRepo(t, "main")
	rig := newHubPortRig(t, 1)
	// ssh refuses every forward, slower than the whole bound, and counts its own starts.
	slow := "#!/bin/sh\necho x >> \"$FAKE_SSH_DIR/starts\"\nsleep 1\necho 'Error: remote port forwarding failed' >&2\nexit 255\n"
	if err := os.WriteFile(filepath.Join(rig.bin, "ssh"), []byte(slow), 0o755); err != nil {
		t.Fatal(err)
	}
	rootDir := filepath.Join(t.TempDir(), "client-root")
	fake := &hubPortFabd{hosts: []string{"node-b", "node-c", "node-d"}}
	fake.start(t, rootDir, tree, rig.ports, rig)

	code, _, stderr := captureRun([]string{"test", "--client-root", rootDir, "--repo", repoDir, "--no-snapshot",
		"--hub-port", strconv.Itoa(rig.ports[0]), "--wall-min", "0.01", "--quiet", "--", "true"})
	for _, want := range []string{"carrier to node-b not confirmed", "its --wall", "nothing was submitted"} {
		if code != 1 || !strings.Contains(stderr, want) {
			t.Fatalf("exit=%d stderr=%q, want 1 saying %q", code, stderr, want)
		}
	}
	if starts, _ := rig.file("starts"); len(strings.Fields(starts)) != 1 {
		t.Fatalf("ssh started %q times, want once: the bound had passed", starts)
	}
}

func TestHubPortAProofRefusedBoxMovesToAnother(t *testing.T) {
	hubPortEnv(t)
	repoDir, tree := initGitBranchRepo(t, "main")
	rig := newHubPortRig(t, 1)
	port := rig.ports[0]
	// The proof refuses the forward on node-a (its table shows the port on every address) and answers ready on node-b.
	refusingProof := "#!/bin/sh\n" +
		"d=\"$FAKE_SSH_DIR\"\n" +
		"printf '%s\\n' \"$@\" > \"$d/argv\"\n" +
		"echo $$ > \"$d/pid\"\n" +
		"host=\"\"\n" +
		"for a in \"$@\"; do case \"$a\" in node-a) host=\"$a\";; esac; done\n" +
		"if [ \"$host\" = node-a ]; then echo 'REFUSED node forward is not loopback-only: 192.168.1.202:" + strconv.Itoa(port) + "' ; exit 2; fi\n" +
		"eval \"remote=\\${$#}\"\n" +
		"sh -c \"$remote\"\n" +
		"rc=$?\n" +
		"echo \"$rc\" > \"$d/closed\"\n" +
		"exit $rc\n"
	if err := os.WriteFile(filepath.Join(rig.bin, "ssh"), []byte(refusingProof), 0o755); err != nil {
		t.Fatal(err)
	}
	rootDir := filepath.Join(t.TempDir(), "client-root")
	fabd := &hubPortFabd{}
	fabd.mu.Lock()
	fabd.hosts = []string{"node-a", "node-b"}
	fabd.mu.Unlock()
	fabd.start(t, rootDir, tree, rig.ports, rig)

	code, _, stderr := captureRun([]string{"test", "--client-root", rootDir, "--repo", repoDir, "--no-snapshot",
		"--hub-port", strconv.Itoa(port), "--quiet", "--", "true"})
	if code != 0 {
		t.Fatalf("fab test --hub-port exit = %d, want 0 (the second box took the carrier); stderr=%q", code, stderr)
	}
	fabd.mu.Lock()
	defer fabd.mu.Unlock()
	if len(fabd.previews) != 2 || len(fabd.submits) != 1 {
		t.Fatalf("previews=%d submits=%d, want 2 and 1 (order %v)", len(fabd.previews), len(fabd.submits), fabd.order)
	}
	firstPl, _ := fabd.previews[0]["placement"].(map[string]any)
	if got := firstPl["exclude_hosts"]; got != nil {
		t.Fatalf("first preview carried exclude_hosts=%#v, want none", got)
	}
	secondPl, _ := fabd.previews[1]["placement"].(map[string]any)
	if got := wantNames(t, secondPl["exclude_hosts"], "node-a"); !slices.Equal(got, []string{"node-a"}) {
		t.Fatalf("second preview exclude_hosts = %#v, want [node-a]", secondPl["exclude_hosts"])
	}
	subPl, _ := fabd.submits[0]["placement"].(map[string]any)
	if subPl["host"] != "node-b" || fmt.Sprint(subPl["strict"]) == "" {
		t.Fatalf("submit placement = %#v, want a strict pin to node-b", subPl)
	}
}

func TestHubPortAllProofRefusedEndsNamingEach(t *testing.T) {
	hubPortEnv(t)
	repoDir, tree := initGitBranchRepo(t, "main")
	rig := newHubPortRig(t, 1)
	port := rig.ports[0]
	refusesAll := "#!/bin/sh\necho x >> \"$FAKE_SSH_DIR/starts\"\necho 'REFUSED node forward is not loopback-only: 192.168.1.202:" + strconv.Itoa(port) + "'\nexit 2\n"
	if err := os.WriteFile(filepath.Join(rig.bin, "ssh"), []byte(refusesAll), 0o755); err != nil {
		t.Fatal(err)
	}
	rootDir := filepath.Join(t.TempDir(), "client-root")
	fake := &hubPortFabd{hosts: []string{"node-a", "node-b", "node-b", "node-b"}}
	fake.start(t, rootDir, tree, rig.ports, rig)

	code, _, stderr := captureRun([]string{"test", "--client-root", rootDir, "--repo", repoDir, "--no-snapshot",
		"--hub-port", strconv.Itoa(port), "--quiet", "--", "true"})
	for _, want := range []string{"carrier to node-a not confirmed", "carrier to node-b not confirmed", "named node-b again"} {
		if code != 1 || !strings.Contains(stderr, want) {
			t.Fatalf("exit=%d stderr=%q, want 1 saying %q", code, stderr, want)
		}
	}
	if starts, _ := rig.file("starts"); len(strings.Fields(starts)) != 2 {
		t.Fatalf("ssh started %q times, want once for each of two boxes", starts)
	}
	fake.mu.Lock()
	defer fake.mu.Unlock()
	if len(fake.submits) != 0 {
		t.Fatalf("submits=%d, want none", len(fake.submits))
	}
}

func TestHubPortACallerNamedBoxIsNotMovedOff(t *testing.T) {
	hubPortEnv(t)
	repoDir, tree := initGitBranchRepo(t, "main")
	rig := newHubPortRig(t, 1)
	port := rig.ports[0]
	refusesAll := "#!/bin/sh\necho 'REFUSED node forward is not loopback-only: 192.168.1.202:" + strconv.Itoa(port) + "'\nexit 2\n"
	if err := os.WriteFile(filepath.Join(rig.bin, "ssh"), []byte(refusesAll), 0o755); err != nil {
		t.Fatal(err)
	}
	rootDir := filepath.Join(t.TempDir(), "client-root")
	fake := &hubPortFabd{hosts: []string{"node-a", "node-b"}}
	fake.start(t, rootDir, tree, rig.ports, rig)

	code, _, stderr := captureRun([]string{"test", "--client-root", rootDir, "--repo", repoDir, "--no-snapshot",
		"--host", "node-a", "--hub-port", strconv.Itoa(port), "--quiet", "--", "true"})
	if code != 1 || !strings.Contains(stderr, "not loopback-only") || !strings.Contains(stderr, "nothing was submitted") {
		t.Fatalf("exit=%d stderr=%q, want 1 naming the refusal of the caller's own box", code, stderr)
	}
	fake.mu.Lock()
	defer fake.mu.Unlock()
	if len(fake.previews) != 1 || len(fake.submits) != 0 {
		t.Fatalf("previews=%d submits=%d, want one preview and no submit (order %v)", len(fake.previews), len(fake.submits), fake.order)
	}
}
