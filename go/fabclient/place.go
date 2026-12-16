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

// A door that names fabd's PLACE instead of an address (`"fabd_place": true`): its host and port are read from the fleet
// settings at each bind, so a fabd that moves takes every such door with it. This is fabd/transport.py's place_door
// (gen3 e5c09413c8), the reader half of `fabc client-init ROOT --fabd-place`.
//
// 12-02 fabd moved from a build node to the hub and the cutover rewrote each fab client root's gateway addresses by hand
// (docs/fabd-on-hub-cutover.md step 5). The notary's two witness roots were not on that map: they kept the node's address,
// and every witness hand-off of the notary proxy since was refused (`ssh: connect to host <the node's address> port 8724:
// Connection refused`). A root written with `--fabd-place` holds no address; each bind dials where the settings say fabd
// runs.
var (
	// placeHostKeys is the host fabd runs on, in order: the front's own host when fabd runs beside the front, else the
	// node's. The same two keys scripts/fabd_node.py place() reads (rust/crates/fleetd-fab/src/fabd_node.rs place()).
	placeHostKeys = []string{"fabd_node.front_host", "fabd_node.host"}
	// placePortKey is the TCP port fabd's gateway sshd listens on where fabd runs.
	placePortKey = "fabd_node.gateway_port"
	// defaultGatewayPort is shipped_fleet.json's fabd_node.gateway_port default (rust/crates/fleetd-store/src/settings/
	// shipped_fleet.json), read when the fleet settings file names no value. The catalog's default is the one number this
	// client cannot embed (the Go client embeds client-settings.json, not the fleet catalog), so it is spelled here and
	// pinned on the Rust side by the catalog read case and the gen3 parity key-set test.
	defaultGatewayPort = 8724
)

// fleetSettings is fabd/settingsread.py fleet_settings over the fleet catalog: the flat <fleet home>/_global/settings.json
// the front writes, resolved through fleethome (FLEET_HOME, else MELD_HOME, else <HOME>/.fleet). A missing file reads as
// no overrides (the catalog defaults stand); an unreadable or malformed one is an error, never a silent default.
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

// gatewayPort reads fabd_node.gateway_port as a whole TCP port: the catalog default when the settings file names none, the
// named value when it is a whole number in 1..65535 (a JSON number with no fractional part, or a decimal string), an error
// otherwise. This is gen3's `type(port) is int and 0 < port < 65536`, kept exact: a fraction or a non-number refuses.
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
