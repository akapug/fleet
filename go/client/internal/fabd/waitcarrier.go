// The follower's half of the wait carrier (go/fabclient/waitcarrier.go): this client's follows wait on the same carriers
// the compiled fabclient's do, and start that binary, which stands beside this one in a release, where none runs.
package fabd

import (
	"bytes"
	"context"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"net"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"slices"
	"strings"
	"syscall"
	"time"

	"github.com/akapug/fleet/client/internal/sock"
)

const (
	waitCarrierVerb = "wait-carrier"
	carrierDial     = 20 * time.Millisecond // between two looks for a carrier that is starting
	carrierSays     = 10 * time.Second      // a carrier that does not say hello within this is passed by
)

// carrierExe is the fabclient beside this program, the one binary that carries waits, or "" where none stands. The kept
// client starts the same one. A var so a test names its own.
var carrierExe = func() string {
	self, err := os.Executable()
	if err != nil {
		return ""
	}
	exe := filepath.Join(filepath.Dir(self), "fabclient")
	if st, err := os.Stat(exe); err != nil || !st.Mode().IsRegular() || st.Mode().Perm()&0o111 == 0 {
		return ""
	}
	return exe
}

// carrierSpec is what a carrier is started with, one JSON object on its stdin.
type carrierSpec struct {
	Project string
	Door    *Door
}

// carrierPath names the carrier of b's key, door and project for the release exe is of, or "" when none may be shared. A
// release has carriers of its own, so a flip never leaves new clients on an old one.
func carrierPath(b *Binding, exe string) string {
	door := b.Gateway
	if door == nil || door.NoMux || doorSetting(door, "wait_carrier_s") <= 0 || ending.Load() {
		return ""
	}
	control, name := controlDir(), masterName(door.Identity)
	if control == "" || name == "" {
		return ""
	}
	sum := sha256.Sum256([]byte(strings.Join([]string{door.User, door.Host, strings.Join(door.Hosts, ","), door.Port,
		b.Project, os.Getenv("FAB_DOOR_MASTER"), exe}, "|")))
	path := fmt.Sprintf("%s/wait-%s-%s", control, name, hex.EncodeToString(sum[:])[:16])
	if len(path) > 107 {
		return ""
	}
	return path
}

// carried opens a wait stream on the carrier, starting one when none stands; nil where the follow must reach fabd itself.
func (m *waitMuxBinding) carried(ctx context.Context) *waitNegotiation {
	exe := carrierExe()
	if exe == "" || runtime.GOOS != "linux" { // no carrier runs where it could not tell who is asking
		return nil
	}
	path := carrierPath(&m.binding, exe)
	if path == "" || !carrierStands(ctx, path) && !startCarrier(ctx, path, exe, &m.binding) {
		return nil
	}
	got, err := negotiateWait(ctx, &Binding{Project: m.binding.Project, Socket: path}, m.need, carrierSays)
	if err != nil {
		return nil
	}
	if got.maxJobs == 0 { // its fabd offers no stream
		got.conn.close()
		return nil
	}
	return got
}

func carrierStands(ctx context.Context, path string) bool {
	conn, err := sock.DialUnix(ctx, net.Dialer{Timeout: time.Second}, path)
	if err != nil {
		return false
	}
	conn.Close()
	return true
}

// startCarrier starts the carrier at path and says whether it answers within client.ssh_master_unit_s. Of the follows
// that find none at once, one starts it and the others wait for it.
func startCarrier(ctx context.Context, path, exe string, b *Binding) bool {
	end := time.Now().Add(max(seconds(doorSetting(b.Gateway, "master_unit_s")), time.Second))
	start, err := os.OpenFile(path+".start", os.O_CREATE|os.O_RDWR|syscall.O_CLOEXEC, 0o600)
	if err != nil {
		return false
	}
	defer start.Close()
	if syscall.Flock(int(start.Fd()), syscall.LOCK_EX|syscall.LOCK_NB) == nil && !carrierStands(ctx, path) {
		runCarrier(path, exe, carrierSpec{Project: b.Project, Door: b.Gateway})
	}
	for !carrierStands(ctx, path) {
		if ctx.Err() != nil || time.Now().After(end) {
			return false
		}
		time.Sleep(carrierDial)
	}
	return true
}

// runCarrier runs exe as the carrier at path, in a unit of its own where there is one (masterUnit), so the end of the
// call that needed it first ends no other follow. A var so a test runs it in process.
var runCarrier = func(path, exe string, spec carrierSpec) {
	body, err := json.Marshal(spec)
	if err != nil {
		return
	}
	run := func(unit []string) error {
		argv := append(slices.Clip(unit), exe, waitCarrierVerb, path)
		cmd := exec.Command(argv[0], argv[1:]...)
		cmd.Dir, cmd.Stdin = "/", bytes.NewReader(body)
		cmd.SysProcAttr = &syscall.SysProcAttr{Setsid: true}
		return cmd.Run()
	}
	go func() {
		if unit := masterUnit(); unit != nil && !masterUnitOff.Load() {
			began := time.Now()
			if run(unit) == nil || time.Since(began) > carrierSays {
				return // it served, or another one does
			}
		}
		_ = run(nil)
	}()
}
