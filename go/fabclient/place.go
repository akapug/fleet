package fabclient

import (
	"bytes"
	"encoding/json"
	"fmt"
	"io"
	"math"
	"os"
	"path/filepath"
	"strconv"
)

const maxSettingsBytes = 4 << 20

var (
	placeHostKeys = []string{"fabd_node.front_host", "fabd_node.host"}
	// placePortKey is the TCP port fabd's gateway sshd listens on where fabd runs.
	placePortKey = "fabd_node.gateway_port"
	defaultGatewayPort = 8724
)

func fleetSettings(keys []string) (map[string]any, error) {
	home, err := fleetHome()
	if err != nil {
		return nil, err
	}
	path := filepath.Join(home, "_global", "settings.json")
	out := map[string]any{}
	data, err := readRegularBounded(path, maxSettingsBytes)
	if err != nil {
		if os.IsNotExist(err) {
			return out, nil
		}
		return nil, err
	}
	dec := json.NewDecoder(bytes.NewReader(data))
	dec.UseNumber()
	var doc map[string]any
	if err := dec.Decode(&doc); err != nil {
		return nil, fmt.Errorf("%s: %w", path, err)
	}
	if doc == nil {
		return nil, fmt.Errorf("%s: settings must be a JSON object", path)
	}
	if _, err := dec.Token(); err != io.EOF {
		return nil, fmt.Errorf("%s: trailing data after JSON object", path)
	}
	for _, key := range keys {
		if v, ok := doc[key]; ok {
			out[key] = v
		}
	}
	return out, nil
}

// fleetHome is fleethome.resolve: FLEET_HOME when set and not empty, else MELD_HOME ditto, else <HOME>/.fleet.
func fleetHome() (string, error) {
	for _, name := range []string{"FLEET_HOME", "MELD_HOME"} {
		if v := os.Getenv(name); v != "" {
			return v, nil
		}
	}
	home, err := os.UserHomeDir()
	if err != nil {
		return "", fmt.Errorf("fab: no fleet home: FLEET_HOME, MELD_HOME and HOME are all unset")
	}
	return filepath.Join(home, ".fleet"), nil
}

// placeDoor resolves a door marked fabd_place to the host and port the fleet settings name, at each bind. It returns a COPY
// (the caller's conf is untouched), with host and port set and any hosts list dropped; every other field (user, identity,
// known_hosts, ssh_* settings, ...) passes through. `read` is fleetSettings, injectable for a test.
func placeDoor(door map[string]any, path string, read func([]string) (map[string]any, error)) (map[string]any, error) {
	if read == nil {
		read = fleetSettings
	}
	got, err := read(append(append([]string{}, placeHostKeys...), placePortKey))
	if err != nil {
		return nil, fmt.Errorf("fab: %s names fabd's place, and the fleet settings did not read: %w", path, err)
	}
	host := ""
	for _, key := range placeHostKeys {
		raw, exists := got[key]
		if !exists || raw == nil {
			continue
		}
		s, ok := raw.(string)
		if !ok {
			return nil, fmt.Errorf("fab: %s names fabd's place, and %s is not a string (%T)", path, key, raw)
		}
		if s != "" {
			host = s
			break
		}
	}
	if !hostWord.MatchString(host) {
		return nil, fmt.Errorf("fab: %s names fabd's place, and neither %s nor %s names a host fabd runs on (%q)",
			path, placeHostKeys[0], placeHostKeys[1], host)
	}
	port, err := gatewayPort(got[placePortKey])
	if err != nil {
		return nil, fmt.Errorf("fab: %s names fabd's place, and %s is no TCP port (%v)", path, placePortKey, got[placePortKey])
	}
	placed := make(map[string]any, len(door)+2)
	for k, v := range door {
		placed[k] = v
	}
	placed["host"] = host
	// A json.Number, the shape doorFromConf reads as the -p argument verbatim (an int would fall through its switch).
	placed["port"] = json.Number(strconv.Itoa(port))
	delete(placed, "hosts")
	return placed, nil
}

func gatewayPort(raw any) (int, error) {
	if raw == nil {
		return defaultGatewayPort, nil
	}
	var n int64
	switch v := raw.(type) {
	case json.Number:
		i, err := v.Int64()
		if err != nil {
			return 0, fmt.Errorf("not a whole number")
		}
		n = i
	case float64:
		if math.IsNaN(v) || math.IsInf(v, 0) || v != math.Trunc(v) {
			return 0, fmt.Errorf("not a whole number")
		}
		if v < 1 || v > 65535 {
			return 0, fmt.Errorf("out of range")
		}
		n = int64(v)
	case int:
		n = int64(v)
	case int64:
		n = v
	case string:
		i, err := strconv.ParseInt(v, 10, 64)
		if err != nil {
			return 0, fmt.Errorf("not a whole number")
		}
		n = i
	default:
		return 0, fmt.Errorf("not a number")
	}
	if n < 1 || n > 65535 {
		return 0, fmt.Errorf("out of range")
	}
	return int(n), nil
}
