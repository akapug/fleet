package fabclient

import (
	"crypto/sha256"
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
	"time"
)

// A door of two or more addresses of one gateway: fabd/transport.py's door_hosts, pick_host and _call_hosts. Every
// address reaches the same fabd (one port, one key, one pinned host key by HostKeyAlias), so a client that moves
// between networks dials the first that answers. 11-11: the hub moved between the wired LAN and a NATing mesh, and
// every door that named one address lost fabd on each move.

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

func holdHost(door *Door, host string) {
	path := heldPath(door)
	if path == "" {
		return
	}
	if os.MkdirAll(filepath.Dir(path), 0o700) != nil {
		return
	}
	part := fmt.Sprintf("%s.%d", path, os.Getpid())
	if os.WriteFile(part, []byte(host+"\n"), 0o600) != nil {
		return
	}
	if os.Rename(part, path) != nil {
		os.Remove(part)
	}
}

// forgetHost: a call through the remembered address got no answer, so the next call probes again, in order.
func forgetHost(door *Door) {
	if path := heldPath(door); path != "" {
		os.Remove(path)
	}
}

// probeHost is transport.py's _probe: "" when host accepts a TCP connect on the door's port within wait, else why not.
var probeHost = func(host, port string, wait time.Duration) string {
	conn, err := net.DialTimeout("tcp", net.JoinHostPort(host, port), wait)
	if err != nil {
		var ne net.Error
		if errors.As(err, &ne) && ne.Timeout() {
			return fmt.Sprintf("no TCP answer within %ds", int64(wait/time.Second))
		}
		return err.Error()
	}
	conn.Close()
	return ""
}

// refusedConnect is a probe's why for a TCP connect nothing listened for (ECONNREFUSED), as net.Dial words it.
func refusedConnect(why string) bool { return strings.HasSuffix(why, "connect: connection refused") }

type lostHost struct{ host, why string }

// pickHost is transport.py's pick_host for a door of two or more addresses: the one remembered within
// door_remember_s, else the first in order that accepts a TCP connect within door_probe_s, then remembered. failed
// holds the addresses this call already lost: they are skipped, and named. With none left it is Unreachable (Unsent)
// naming every address tried and why, and Closed when every one of them refused the connection: the door between two fabds.
func pickHost(door *Door, failed []lostHost) (string, error) {
	return pickHostClosed(door, failed, false)
}

func pickHostClosed(door *Door, failed []lostHost, failedClosed bool) (string, error) {
	tried := append([]lostHost(nil), failed...)
	gone := map[string]bool{}
	for _, lost := range tried {
		gone[lost.host] = true
	}
	if len(tried) == 0 {
		if held := heldHost(door); held != "" {
			return held, nil
		}
	}
	wait := time.Duration(door.DoorProbeS) * time.Second
	if wait <= 0 {
		wait = time.Second // as transport.py: a hand-written 0 never makes a probe that cannot pass
	}
	probedClosed := true
	for _, host := range door.Hosts {
		if gone[host] {
			continue
		}
		why := probeHost(host, door.Port, wait)
		if why == "" {
			holdHost(door, host)
			return host, nil
		}
		tried = append(tried, lostHost{host, why})
		probedClosed = probedClosed && refusedConnect(why)
	}
	named := make([]string, len(tried))
	for i, lost := range tried {
		named[i] = lost.host + ": " + lost.why
	}
	closed := len(tried) > 0 && probedClosed && (len(failed) == 0 || failedClosed)
	return "", &Unreachable{Msg: fmt.Sprintf("no address of the gateway answered on port %s: %s", door.Port,
		strings.Join(named, "; ")), Unsent: true, Closed: closed}
}

// atHost is transport.py's at_host: the door dialed at one of its addresses.
func atHost(door *Door, host string) *Door {
	one := *door
	one.Host = host
	one.Hosts = nil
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
// a second address. Any no-answer forgets the remembered address, so the next call probes again.
func callHosts[T any](b *Binding, one func(*Binding) (T, error)) (T, error) {
	var zero T
	var failed []lostHost
	failedClosed := true
	var drained *Unreachable // a stopping fabd at one address: the caller dials again through its stop
	for {
		host, err := pickHostClosed(b.Gateway, failed, failedClosed)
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
			return reply, err
		}
		forgetHost(b.Gateway)
		if !un.Unsent {
			return zero, err
		}
		if un.Draining && (drained == nil || un.DrainWait > drained.DrainWait) {
			drained = un
		}
		failedClosed = failedClosed && un.Closed
		failed = append(failed, lostHost{host, un.Msg})
	}
}
