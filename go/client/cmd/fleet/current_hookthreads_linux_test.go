package main

import (
	"fmt"
	"net"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"slices"
	"strings"
	"syscall"
	"testing"

	"github.com/akapug/fleet/client/internal/procs"
	"github.com/akapug/fleet/client/internal/proto"
)

// hookThreadSlack is what a hook call holds beyond its Ps once the runtime is up, while it waits on its answer: the main
// thread, sysmon, and the thread the runtime hands its P to while init parks the locked main goroutine. os/signal's
// threads are not in it: runHook arms them late.
const hookThreadSlack = 3

// preInitWakes is what the runtime itself births before any package init can cap the Ps (procs): with a P per CPU,
// the goroutines runtime.main starts (gcenable's sweeper and scavenger) each wake a spinning thread onto an idle
// P. Only an exported GOMAXPROCS reaches the runtime before them.
const preInitWakes = 2

func TestHookCallBirthsFewThreads(t *testing.T) {
	if runtime.NumCPU() < 3 {
		t.Skipf("%d CPUs: the runtime's own wakes are measured from 3 CPUs (preInitWakes)", runtime.NumCPU())
	}
	bin := buildClient(t)
	state := t.TempDir()
	sockPath := filepath.Join(state, "run", "fleetd.sock")
	if err := os.MkdirAll(filepath.Dir(sockPath), 0o700); err != nil {
		t.Fatal(err)
	}
	ln, err := net.Listen("unix", sockPath)
	if err != nil {
		t.Fatal(err)
	}
	defer ln.Close()
	counts := make(chan int, 16)
	go func() {
		for {
			c, err := ln.Accept()
			if err != nil {
				return
			}
			go func(c net.Conn) {
				defer c.Close()
				var hello map[string]any
				if proto.ReadFrame(c, &hello) != nil {
					return
				}
				_ = proto.WriteFrame(c, proto.HelloAck{OK: true, MinProto: proto.Version, MaxProto: proto.Version,
					Server: "fake", DomainID: "fake-domain", Challenge: "00112233"})
				var req map[string]any
				if proto.ReadFrame(c, &req) != nil {
					return
				}
				counts <- peerThreads(t, c)
				_ = proto.WriteFrame(c, proto.Response{OK: true, Action: "{}"})
			}(c)
		}
	}()
	// heldMedian runs seven hook calls with env added to a bare one and returns the median threads they held.
	heldMedian := func(env ...string) (int, []int) {
		var held []int
		for range 7 {
			cmd := exec.Command(bin, "hook", "--sock", sockPath, "--timeout", "5000")
			cmd.Env = append([]string{"PATH=" + os.Getenv("PATH"), "HOME=" + state}, env...)
			cmd.Stdin = strings.NewReader(`{"hook_event_name":"PreToolUse","session_id":"t-1","tool_name":"Bash","tool_input":{"command":"ls"}}`)
			out, err := cmd.CombinedOutput()
			if err != nil {
				t.Fatalf("hook call: %v: %s", err, out)
			}
			n := <-counts
			if n <= 0 {
				t.Fatalf("read no threads of the caller (%d): the instrument is broken, not the client", n)
			}
			held = append(held, n)
		}
		slices.Sort(held)
		return held[len(held)/2], held
	}
	own, ownHeld := heldMedian("GOMAXPROCS=1")
	if bound := 1 + hookThreadSlack; own > bound {
		t.Errorf("with the runtime capped at exec (GOMAXPROCS=1), a hook call held a median %d threads (%v); want at most %d "+
			"(1 P plus %d): the client births threads of its own while it waits", own, ownHeld, bound, hookThreadSlack)
	}
	got, gotHeld := heldMedian()
	if bound := procs.Default + hookThreadSlack + preInitWakes; got > bound {
		t.Errorf("a hook call held a median %d threads while it waited on its answer (%v); want at most %d (%s=%d plus %d, "+
			"plus the runtime's %d pre-init wakes)", got, gotHeld, bound, procs.Env, procs.Default, hookThreadSlack, preInitWakes)
	}
	t.Logf("threads a hook call held: GOMAXPROCS=1 %v, default %v", ownHeld, gotHeld)
}

// peerThreads counts the threads of the process on the far end of a unix connection.
func peerThreads(t *testing.T, c net.Conn) int {
	raw, err := c.(*net.UnixConn).SyscallConn()
	if err != nil {
		return -1
	}
	var cred *syscall.Ucred
	var credErr error
	if err := raw.Control(func(fd uintptr) {
		cred, credErr = syscall.GetsockoptUcred(int(fd), syscall.SOL_SOCKET, syscall.SO_PEERCRED)
	}); err != nil || credErr != nil {
		return -1
	}
	tasks, err := os.ReadDir(fmt.Sprintf("/proc/%d/task", cred.Pid))
	if err != nil {
		return -1
	}
	return len(tasks)
}
