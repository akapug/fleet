package fabclient

import (
	"bytes"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"os"
	"path/filepath"
	"strconv"
	"strings"
)

// Bind resolves the client binding exactly as client.py's bind():
// --client-root (or FABD_CLIENT_ROOT) names a directory holding
// fabd-client.json; FABD_SOCKET/FABD_TOKEN_FILE env win over the file's
// socket/token_file; a conf "gateway" with no socket env binds through ssh.
// The returned error's text is what the caller prints before exit 1 — the
// no-binding case carries client.py's own "fab: no fabd bound" line.
func Bind(clientRoot string) (*Binding, error) {
	return bind(clientRoot, os.Getenv)
}

func bind(root string, getenv func(string) string) (*Binding, error) {
	if root == "" {
		root = getenv("FABD_CLIENT_ROOT")
	}
	var conf map[string]any
	if root != "" {
		data, err := os.ReadFile(filepath.Join(root, "fabd-client.json"))
		if err != nil {
			return nil, err
		}
		// UseNumber keeps a port written 22.0 spelled "22.0", the way
		// json.load's float str() does for ssh_argv's -p argument. The
		// More() check is json.load's "Extra data" refusal.
		dec := json.NewDecoder(bytes.NewReader(data))
		dec.UseNumber()
		if err := dec.Decode(&conf); err != nil {
			return nil, err
		}
		if conf == nil {
			return nil, errors.New("fabd-client.json must be a JSON object")
		}
		var extra any
		if err := dec.Decode(&extra); err != io.EOF {
			return nil, errors.New("fabd-client.json has trailing data")
		}
	}
	socketPath := firstNonEmpty(getenv("FABD_SOCKET"), Str(conf["socket"]))
	tokenFile := firstNonEmpty(getenv("FABD_TOKEN_FILE"), Str(conf["token_file"]))
	project := firstNonEmpty(getenv("FABD_PROJECT"), Str(conf["project"]))
	repo := firstNonEmpty(getenv("FABD_REPO"), Str(conf["repo"]))

	if gw, ok := conf["gateway"].(map[string]any); ok && len(gw) > 0 && socketPath == "" {
		// A door that names fabd's place (client-init ROOT --fabd-place) holds no address: resolve host and port from
		// the fleet settings at each bind, so a fabd that moves takes the door with it (fabd/transport.py place_door).
		if marked, _ := gw["fabd_place"].(bool); marked {
			resolved, err := placeDoor(gw, filepath.Join(root, "fabd-client.json"), nil)
			if err != nil {
				return nil, err
			}
			gw = resolved
		}
		door, err := doorFromConf(gw, root)
		if err != nil {
			return nil, err
		}
		return &Binding{Project: project, Repo: repo, Gateway: door}, nil
	}
	if identity := Str(conf["identity"]); socketPath != "" && identity != "" && tokenFile == "" {
		return &Binding{Socket: socketPath, Identity: joinUnder(root, identity), Project: project, Repo: repo}, nil
	}
	if socketPath == "" || tokenFile == "" {
		return nil, errors.New("fab: no fabd bound: set FABD_CLIENT_ROOT, or FABD_SOCKET and FABD_TOKEN_FILE")
	}
	if !filepath.IsAbs(tokenFile) && root != "" {
		tokenFile = filepath.Join(root, tokenFile)
	}
	data, err := os.ReadFile(tokenFile)
	if err != nil {
		return nil, err
	}
	token := strings.TrimSpace(string(data))
	return &Binding{Socket: socketPath, Token: &token, Project: project, Repo: repo}, nil
}

func firstNonEmpty(values ...string) string {
	for _, v := range values {
		if v != "" {
			return v
		}
	}
	return ""
}

// Door is the gateway half of a binding — client.py's conf["gateway"] plus
// the identity/known_hosts paths joined under the client root.
type Door struct {
	Host               string
	Hosts              []string // the gateway's addresses in order when the door names two or more (doorhosts.go)
	DoorProbeS         int64    // door_probe_s, else the shipped client.door_probe_s
	DoorRememberS      int64    // door_remember_s, else the shipped client.door_remember_s
	Port               string
	User               string
	Identity           string
	KnownHosts         string
	Alias              string
	SSHPersistS        int64
	SSHConnectTimeoutS int64
	IPQoS              string           // the door's ipqos, else transport.py's DEFAULT_IPQOS: unmarked
	Tuned              map[string]int64 // the doorSettings the door names (settings.go)
	NoMux              bool             // transport.py's multiplex False: this door shares no master
}

// defaultIPQoS is transport.py's DEFAULT_IPQOS: unmarked, so no network hop can drop the packets by their DSCP class.
const defaultIPQoS = "none"

// doorFromConf ports the gateway branch of bind(): identity and known_hosts
// are relative to the client root, the rest pass through. Missing keys fail
// here the way Python's door["port"] would fail at first ssh_argv call —
// the error surfaces at bind time instead, still exit 1.
func doorFromConf(gw map[string]any, root string) (*Door, error) {
	need := func(key string) (string, error) {
		s, ok := gw[key].(string)
		if !ok || s == "" {
			return "", fmt.Errorf("fabd-client.json gateway is missing %q", key)
		}
		return s, nil
	}
	door := &Door{Alias: "fabd"}
	var err error
	if raw, ok := gw["hosts"]; ok {
		if door.Hosts, err = hostsFromConf(raw); err != nil {
			return nil, err
		}
		door.Host = door.Hosts[0]
		if len(door.Hosts) < 2 {
			door.Hosts = nil
		}
	} else if door.Host, err = need("host"); err != nil {
		return nil, err
	}
	door.DoorProbeS = confSetting(gw, "door_probe_s", shippedDoorProbeS)
	door.DoorRememberS = confSetting(gw, "door_remember_s", shippedDoorRememberS)
	if door.User, err = need("user"); err != nil {
		return nil, err
	}
	if strings.HasPrefix(door.User, "-") || strings.ContainsAny(door.User, " \t\r\n\x00") {
		return nil, fmt.Errorf("fabd-client.json gateway has invalid user %q", door.User)
	}
	if strings.HasPrefix(door.Host, "-") || strings.ContainsAny(door.Host, " \t\r\n\x00") {
		return nil, fmt.Errorf("fabd-client.json gateway has invalid host %q", door.Host)
	}
	// port arrives as a JSON number or a string; str() of either is the -p arg.
	switch p := gw["port"].(type) {
	case string:
		door.Port = p
	case json.Number:
		door.Port = p.String()
	case float64:
		door.Port = strconv.FormatFloat(p, 'f', -1, 64)
	default:
		return nil, fmt.Errorf("fabd-client.json gateway is missing %q", "port")
	}
	if door.Port == "" {
		return nil, fmt.Errorf("fabd-client.json gateway is missing %q", "port")
	}
	identity, err := need("identity")
	if err != nil {
		return nil, err
	}
	knownHosts, err := need("known_hosts")
	if err != nil {
		return nil, err
	}
	// os.path.join(root, name): an absolute name wins over the root, which
	// filepath.Join does not do — it would prefix both.
	door.Identity = absJoinUnder(root, identity)
	door.KnownHosts = absJoinUnder(root, knownHosts)
	if alias, ok := gw["alias"].(string); ok && alias != "" {
		door.Alias = alias
	}
	door.SSHPersistS = confInt(gw, "ssh_persist_s")
	door.SSHConnectTimeoutS = confInt(gw, "ssh_connect_timeout_s")
	door.IPQoS = defaultIPQoS
	if ipqos, ok := gw["ipqos"].(string); ok {
		door.IPQoS = ipqos
	}
	door.Tuned = tunedFromConf(gw)
	return door, nil
}

// joinUnder is os.path.join(root, name): name absolute returns name.
func joinUnder(root, name string) string {
	if filepath.IsAbs(name) {
		return name
	}
	return filepath.Join(root, name)
}

func absJoinUnder(root, name string) string {
	joined := joinUnder(root, name)
	if abs, err := filepath.Abs(joined); err == nil {
		return abs
	}
	return joined
}

// confInt reads a JSON number field as int, the way "%d" formatting and
// truthiness checks in client.py consume it.
func confInt(m map[string]any, key string) int64 {
	if n, ok := NumIntOK(m[key]); ok {
		return n
	}
	if s, ok := m[key].(string); ok {
		if i, err := strconv.ParseInt(s, 10, 64); err == nil {
			return i
		}
	}
	return 0
}
