package fabd

import (
	"encoding/json"
	"errors"
	"net"
	"os"
	"os/exec"
	"path/filepath"
	"sync/atomic"
	"syscall"
	"time"
)

// `fab init-local` starts this machine's own fabd in the background and nothing else ever starts it again: after a reboot
// the next `fab test` waited client.door_restart_wait_s for a server nobody was starting, then failed on its socket's path.
// A client root init-local set up names its server in .init-local.json, so a call that finds that server's door closed
// starts it, the way init-local did, and is sent once it answers. A server somebody else runs (no marker, a gateway, a
// token file) is never started. client.door_restart_wait_s 0 turns this off with the wait.

// ownServerRoot is the state root of the fabd init-local set up for this binding, "" for any other binding.
func ownServerRoot(b *Binding) string {
	if b.Gateway != nil || b.Identity == "" {
		return ""
	}
	data, err := os.ReadFile(filepath.Join(filepath.Dir(b.Identity), ".init-local.json"))
	if err != nil {
		return ""
	}
	var marker struct {
		Fabd string `json:"fabd"`
	}
	if json.Unmarshal(data, &marker) != nil || marker.Fabd == "" || b.Socket != filepath.Join(marker.Fabd, "run", "fabd.sock") {
		return ""
	}
	if _, err := os.Stat(filepath.Join(marker.Fabd, "fabd.json")); err != nil {
		return ""
	}
	return marker.Fabd
}

// serveOwn runs `fabd --state-root ROOT serve` from this program's own release in a session of its own, its output in
// ROOT/fabd.log. Two clients may both start one: fabd holds its state root, so the second ends and both reach the first.
// A var so a test can stand in for it.
var serveOwn = func(root string) error {
	exe, err := os.Executable()
	if err != nil {
		return err
	}
	if resolved, err := filepath.EvalSymlinks(exe); err == nil {
		exe = resolved
	}
	log, err := os.OpenFile(filepath.Join(root, "fabd.log"), os.O_CREATE|os.O_WRONLY|os.O_APPEND, 0o600)
	if err != nil {
		return err
	}
	defer log.Close()
	cmd := exec.Command(filepath.Join(filepath.Dir(exe), "fabd"), "--state-root", root, "serve")
	cmd.Stdout, cmd.Stderr = log, log
	cmd.SysProcAttr = &syscall.SysProcAttr{Setsid: true}
	return cmd.Start()
}

var ownServerTried atomic.Bool

// startedOwnServer says whether err was this machine's own fabd not running and it answers now. One try per process.
func startedOwnServer(b *Binding, err error) bool {
	var un *Unreachable
	if !errors.As(err, &un) || !un.Unsent || !un.Closed {
		return false
	}
	wait := restartWait(b.Gateway)
	root := ownServerRoot(b)
	if wait <= 0 || root == "" || !ownServerTried.CompareAndSwap(false, true) {
		return false
	}
	logPath := filepath.Join(root, "fabd.log")
	errLine("your Fab server is not running; starting it (its log: %s)", logPath)
	if err := serveOwn(root); err != nil {
		errLine("could not start it: %v. Start it by hand: fab init-local", err)
		return false
	}
	for deadline := time.Now().Add(wait); time.Now().Before(deadline); time.Sleep(50 * time.Millisecond) {
		if c, err := net.Dial("unix", b.Socket); err == nil {
			c.Close()
			return true
		}
	}
	errLine("it did not answer within %d s; its log says why: %s", int64(wait/time.Second), logPath)
	return false
}
