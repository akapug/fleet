package main

import (
	"encoding/json"
	"io"
	"net"
	"os"
	"path/filepath"
	"strconv"
	"strings"
	"syscall"
)

// Match fleetd-console's validate_name. Check ASCII before case folding.
func consoleLocalName(host string) string {
	if len(host) > 253 || !strings.HasSuffix(strings.ToLower(host), ".localhost") {
		return ""
	}
	for _, label := range strings.Split(host, ".") {
		if len(label) == 0 || len(label) > 63 || label[0] == '-' || label[len(label)-1] == '-' {
			return ""
		}
		for _, c := range label {
			if !consoleLabelChar(c) {
				return ""
			}
		}
	}
	return strings.ToLower(host)
}

func consoleLabelChar(c rune) bool {
	return c >= 'a' && c <= 'z' || c >= 'A' && c <= 'Z' || c >= '0' && c <= '9' || c == '-'
}

func installConsoleURL(global, hostname string) string {
	settings := installConsoleFields(filepath.Join(global, "settings.json"), false)
	enabled, port := true, uint16(7433)
	_ = json.Unmarshal(settings["console.enabled"], &enabled)
	_ = json.Unmarshal(settings["console.port"], &port)
	if !enabled {
		return ""
	}
	if port == 0 {
		// A kernel-selected port is known only after bind. Never substitute the door port.
		state := installConsoleFields(filepath.Join(global, "fleetd-front", "run", "ownerweb.json"), true)
		var pid int
		var host string
		if json.Unmarshal(state["pid"], &pid) != nil || pid <= 0 || syscall.Kill(pid, 0) != nil ||
			json.Unmarshal(state["console_port"], &port) != nil || port == 0 || json.Unmarshal(state["host"], &host) != nil {
			return ""
		}
		return "http://" + net.JoinHostPort(ownerLoopbackHost(host), strconv.Itoa(int(port))) + "/"
	}
	template := "fleet-{hostname}.localhost"
	_ = json.Unmarshal(settings["console.host_name"], &template)
	short, _, _ := strings.Cut(strings.TrimSpace(hostname), ".")
	short = strings.Trim(strings.Map(func(c rune) rune {
		if consoleLabelChar(c) {
			return c
		}
		return -1
	}, short), "-")
	if short == "" {
		short = "host"
	}
	host := consoleLocalName(strings.ReplaceAll(strings.TrimSpace(template), "{hostname}", short))
	if host == "" {
		var bind string
		_ = json.Unmarshal(settings["web.bind"], &bind)
		_ = json.Unmarshal(settings["console.canonical_host"], &bind)
		host = "127.0.0.1"
		switch strings.TrimSpace(bind) {
		case "::", "::1", "[::1]":
			host = "::1"
		}
	}
	return "http://" + net.JoinHostPort(host, strconv.Itoa(int(port))) + "/"
}

func installConsoleFields(path string, private bool) map[string]json.RawMessage {
	f, err := os.OpenFile(path, os.O_RDONLY|syscall.O_NOFOLLOW|syscall.O_NONBLOCK, 0)
	if err != nil {
		return nil
	}
	defer f.Close()
	info, err := f.Stat()
	if err != nil || !info.Mode().IsRegular() || private && info.Mode().Perm()&0o077 != 0 {
		return nil
	}
	const limit = 1 << 20
	var fields map[string]json.RawMessage
	raw, err := io.ReadAll(io.LimitReader(f, limit+1))
	if err != nil || len(raw) > limit || json.Unmarshal(raw, &fields) != nil {
		return nil
	}
	return fields
}
