package fabclient

import (
	"crypto/sha256"
	"encoding/binary"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"net"
	"os"
	"path/filepath"
	"regexp"
	"strconv"
	"strings"
	"sync/atomic"
	"time"
)


// The shipped client.door_probe_s and client.door_remember_s are client-settings.json's, read when a door enrolled
// before the settings existed carries neither.
var (
	shippedDoorProbeS    = shipped["door_probe_s"]
	shippedDoorRememberS = shipped["door_remember_s"]
)

// hostWord is transport.py's HOST_WORD: a host name or an IP address, never an ssh option.
var hostWord = regexp.MustCompile(`\A[A-Za-z0-9][A-Za-z0-9._:-]{0,252}\z`)

// hostsFromConf reads a door's "hosts": a non-empty list of addresses, as transport.py bind() requires.
func hostsFromConf(raw any) ([]string, error) {
	list, ok := raw.([]any)
	bad := errors.New("fabd-client.json gateway hosts must be a list of host names or IP addresses")
	if !ok || len(list) == 0 {
		return nil, bad
	}
	hosts := make([]string, 0, len(list))
	for _, item := range list {
		host, ok := item.(string)
		if !ok || !hostWord.MatchString(host) {
			return nil, bad
		}
		hosts = append(hosts, host)
	}
	return hosts, nil
}

// confSetting is transport.py's door_setting: a whole number >= 0 in the door, else the shipped default.
func confSetting(gw map[string]any, key string, shipped int64) int64 {
	switch v := gw[key].(type) {
	case json.Number:
		if value, err := strconv.ParseInt(v.String(), 10, 64); err == nil && value >= 0 {
			return value
		}
	case int:
		if v >= 0 {
			return int64(v)
		}
	case int64:
		if v >= 0 {
			return v
		}
	}
	return shipped
}

// heldPath is transport.py's _held_path: the file naming the address that answered last, shared by every client
// process on this key and with the Python client. "" with no private control directory or no readable key.
func heldPath(door *Door) string {
	control := controlDir()
	if control == "" {
		return ""
	}
	name := masterName(door.Identity)
	if name == "" {
		return ""
	}
	sum := sha256.Sum256([]byte(fmt.Sprintf("%s|%s|%s", door.User, door.Port, strings.Join(door.Hosts, ","))))
	return filepath.Join(control, "door", name+"-"+hex.EncodeToString(sum[:])[:16])
}

func heldHost(door *Door) string {
	path := heldPath(door)
	if path == "" || door.DoorRememberS == 0 {
		return ""
	}
	st, err := os.Stat(path)
	if err != nil || time.Since(st.ModTime()) >= time.Duration(door.DoorRememberS)*time.Second {
		return ""
	}
	data, err := os.ReadFile(path)
	if err != nil {
		return ""
	}
	host := strings.TrimSpace(string(data))
	for _, h := range door.Hosts {
		if h == host {
			return host
		}
	}
	return ""
}

var holdSeq atomic.Uint64

func holdHost(door *Door, host string) {
	if door.DoorRememberS <= 0 {
		return
	}
	path := heldPath(door)
	if path == "" {
		return
	}
	if os.MkdirAll(filepath.Dir(path), 0o700) != nil {
		return
	}
	part := fmt.Sprintf("%s.%d.%d", path, os.Getpid(), holdSeq.Add(1))
	if os.WriteFile(part, []byte(host+"\n"), 0o600) != nil {
		return
	}
	if os.Rename(part, path) != nil {
		os.Remove(part)
	}
}

// forgetHost: a call through the remembered address got no answer, so the next call looks again, in order.
func forgetHost(door *Door) {
	if path := heldPath(door); path != "" {
		os.Remove(path)
	}
}

// procNet holds the kernel's tables of this machine's sockets; a var so a test reads its own.
var procNet = "/proc/net"

func ownListener(host, port string) (listens, known bool) {
	ip, want := net.ParseIP(host), 0
	if _, err := fmt.Sscanf(port, "%d", &want); err != nil || ip == nil {
		return false, false
	}
	own := ip.IsLoopback()
	if addrs, err := net.InterfaceAddrs(); !own && err == nil {
		for _, addr := range addrs {
			at, ok := addr.(*net.IPNet)
			own = own || ok && at.IP.Equal(ip)
		}
	}
	if !own {
		return false, false
	}
	for _, table := range []string{"tcp", "tcp6"} {
		data, err := os.ReadFile(filepath.Join(procNet, table))
		if err != nil {
			if table == "tcp" || !errors.Is(err, os.ErrNotExist) {
				return false, false // a table nobody could read says nothing of the door
			}
			break // a machine with no IPv6
		}
		for _, line := range strings.Split(string(data), "\n") {
			// "  12: 0100007F:2214 00000000:0000 0A ...": the local address in the machine's byte order, a word at a time.
			at := strings.Fields(line)
			if len(at) < 4 || at[3] != "0A" {
				continue
			}
			addr, hexPort, _ := strings.Cut(at[1], ":")
			raw, err := hex.DecodeString(addr)
			if n, perr := strconv.ParseUint(hexPort, 16, 16); err != nil || perr != nil || int(n) != want {
				continue
			}
			for i := 0; i+4 <= len(raw); i += 4 {
				binary.BigEndian.PutUint32(raw[i:], binary.NativeEndian.Uint32(raw[i:]))
			}
			if bound := net.IP(raw); bound.Equal(ip) || bound.IsUnspecified() {
				return true, true
			}
		}
	}
	return false, true
}

// lostHost is an address this call got no answer from before its request went out; closed when nothing listens there.
type lostHost struct {
	host, why string
	closed    bool
}

// pickHost is the address a call dials next on a door of two or more: the one that answered within
// door_remember_s, else one a shared connection stands to, else the first in order; failed holds those this call
// already lost. Nothing is connected here: ssh's own dial finds out whether the address answers (ConnectTimeout).
// A bare connection given up is a login given up to the door's sshd, which past 15 s of them drops every login
// from that address (PerSourcePenalties). With none left it is Unreachable (Unsent) naming every address and why,
// Closed when nothing listens at any of them.
func pickHost(door *Door, failed []lostHost) (string, error) {
	if len(failed) == 0 {
		if held := heldHost(door); held != "" {
			return held, nil
		}
	}
	gone, closed, named := map[string]bool{}, true, []string(nil)
	for _, lost := range failed {
		gone[lost.host], closed = true, closed && lost.closed
		named = append(named, lost.host+": "+lost.why)
	}
	next := ""
	for _, host := range door.Hosts {
		if gone[host] {
			continue
		}
		if path := controlPath(atHost(door, host)); path != "" && masterStands(path) {
			return host, nil
		}
		next = firstNonEmpty(next, host)
	}
	if next != "" {
		return next, nil
	}
	return "", &Unreachable{Msg: fmt.Sprintf("no address of the gateway answered on port %s: %s", door.Port,
		strings.Join(named, "; ")), Unsent: true, Closed: closed && len(failed) > 0}
}

// atHost is transport.py's at_host: the door dialed at one of its addresses.
func atHost(door *Door, host string) *Door {
	one := *door
	one.Host = host
	one.Hosts = nil
	if one.SSHConnectTimeoutS <= 0 { // another address waits: ssh's own two minutes would hold the call from it
		one.SSHConnectTimeoutS = max(door.DoorProbeS, 1)
	}
	return &one
}

// unsent marks a call failure from before the request frame went out; a Refused passes as it is.
func unsent(err error) error {
	var un *Unreachable
	if errors.As(err, &un) {
		un.Unsent = true
	}
	return err
}

// callHosts is transport.py's _call_hosts: through the address pickHost gives, and when no answer came before the
// request went out, through the next in order. Once the request went out, no answer is UNKNOWN and is never sent down
// a second address. An answer remembers its address for every client on this key; a loss forgets only the address lost,
// so the one another call has just moved to stays remembered.
func callHosts[T any](b *Binding, one func(*Binding) (T, error)) (T, error) {
	var zero T
	var failed []lostHost
	var drained *Unreachable // a stopping fabd at one address: the caller dials again through its stop
	for {
		host, err := pickHost(b.Gateway, failed)
		if err != nil {
			var un *Unreachable
			if drained != nil && errors.As(err, &un) {
				un.Draining, un.DrainWait = true, drained.DrainWait
			}
			return zero, err
		}
		at := *b
		at.Gateway = atHost(b.Gateway, host)
		reply, err := one(&at)
		var un *Unreachable
		if err == nil || !errors.As(err, &un) {
			var refused *Refused
			if (err == nil || errors.As(err, &refused)) && heldHost(b.Gateway) != host {
				holdHost(b.Gateway, host)
			}
			return reply, err
		}
		if heldHost(b.Gateway) == host {
			forgetHost(b.Gateway)
		}
		if !un.Unsent {
			return zero, err
		}
		if un.Draining && (drained == nil || un.DrainWait > drained.DrainWait) {
			drained = un
		}
		failed = append(failed, lostHost{host, un.Msg, un.Closed})
	}
}
