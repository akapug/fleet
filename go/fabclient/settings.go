package fabclient

import (
	_ "embed"
	"encoding/json"
	"math"
	"strconv"
	"time"
)

const maxDurationSeconds = int64(math.MaxInt64 / time.Second)

// client-settings.json is fabd/defaults.json's client.* settings this client reads, value for value
// (tests/fabd/test_ssh_master.py fails when they differ): go:embed reads only inside the client module.
//
//go:embed client-settings.json
var shippedRaw []byte

// doorSettings are the door names that tune a call, each fabd's client.* service setting of the same tail, carried to a
// client at enrollment (transport.py DOOR_SETTINGS, plus client.py's follow_patience_s); a door enrolled before one
// existed reads the shipped default.
var doorSettings = map[string]string{
	"artifact_cushion_bytes":     "client.artifact_cushion_bytes",
	"artifact_max_bytes":         "client.artifact_max_bytes",
	"server_alive_s":             "client.ssh_server_alive_s",
	"server_alive_count":         "client.ssh_server_alive_count",
	"mux_answer_s":               "client.ssh_mux_answer_s",
	"follow_patience_s":          "client.follow_patience_s",
	"follow_reconnect_window_ms": "client.follow_reconnect_window_ms",
	"follow_reconnect_lead_ms":   "client.follow_reconnect_lead_ms",
	"follow_reconnect_cap_ms":    "client.follow_reconnect_cap_ms",
	"keep_on_loss":               "client.keep_on_loss",
	"door_probe_s":               "client.door_probe_s",
	"door_remember_s":            "client.door_remember_s",
	"door_restart_wait_s":        "client.door_restart_wait_s",
	"submit_full_attempts":       "client.submit_full_attempts",
	"submit_full_backoff_s":      "client.submit_full_backoff_s",
	"hub_port_place_wait_s":      "client.hub_port_place_wait_s",
	"data_host_timeout_s":        "node.data_host_timeout_s",
	"data_host_send_bytes_per_s": "node.data_host_send_bytes_per_s",
	"data_host_read_bytes_per_s": "node.data_host_read_bytes_per_s",
}

var shipped = func() map[string]int64 {
	var table map[string]any
	if err := json.Unmarshal(shippedRaw, &table); err != nil {
		panic("fabd: client-settings.json does not parse: " + err.Error())
	}
	out := map[string]int64{}
	for name, key := range doorSettings {
		value, ok := table[key].(float64)
		if !ok {
			panic("fabd: client-settings.json has no " + key)
		}
		out[name] = int64(value)
	}
	return out
}()

// ShippedWaitMaxMS is fabd/defaults.json's service wait.max_ms, the longest one job.wait holds (client.py's
// _withdrawal_stands waits at most one such window).
func ShippedWaitMaxMS() int64 {
	return shippedService("wait.max_ms")
}

// ShippedArgvItems is fabd/defaults.json's service operation.max_argv_items, the longest argv fabd takes before it refuses
// TOO_LARGE (client.py's fold_modules reads the same key).
func ShippedArgvItems() int {
	return int(shippedService("operation.max_argv_items"))
}

func shippedService(key string) int64 {
	var table map[string]any
	if err := json.Unmarshal(shippedRaw, &table); err != nil {
		panic("fabd: client-settings.json does not parse: " + err.Error())
	}
	value, ok := table[key].(float64)
	if !ok {
		panic("fabd: client-settings.json has no " + key)
	}
	return int64(value)
}

// doorSetting is transport.py's door_setting: the door's own whole number when it names one, else the shipped default.
// A nil door (a local socket binding) reads the shipped default.
func doorSetting(door *Door, name string) int64 {
	if door != nil {
		if value, ok := door.Tuned[name]; ok && value >= 0 {
			return value
		}
	}
	return shipped[name]
}

// tunedFromConf keeps the door's settings that are whole numbers of zero or more (transport.py's `type(value) is int
// and value >= 0`); any other value reads the shipped default.
func tunedFromConf(gw map[string]any) map[string]int64 {
	tuned := map[string]int64{}
	for name := range doorSettings {
		if n, ok := gw[name].(json.Number); ok {
			if value, err := strconv.ParseInt(n.String(), 10, 64); err == nil && value >= 0 {
				tuned[name] = value
			}
		}
	}
	return tuned
}

// PatienceKey and PatienceEnv are client.py's PATIENCE_KEY and PATIENCE_ENV.
const (
	PatienceKey = "client.follow_patience_s"
	PatienceEnv = "FABD_FOLLOW_PATIENCE_S"
)

// KeepOnLoss distinguishes a follower from an explicitly bounded caller. Client
// death alone is never evidence that the caller requested job cancellation.
func KeepOnLoss(b *Binding) bool {
	var gw *Door
	if b != nil {
		gw = b.Gateway
	}
	return doorSetting(gw, "keep_on_loss") != 0
}

// ChunkTimeout computes the byte-scaled deadline for one input chunk upload
// (gen3 3517c212d4 DataHost._deadline): node.data_host_timeout_s plus sentBytes at
// node.data_host_send_bytes_per_s plus readBytes (the completing chunk's full-object
// verify read) at node.data_host_read_bytes_per_s.
func ChunkTimeout(b *Binding, sentBytes, readBytes int64) time.Duration {
	var gw *Door
	if b != nil {
		gw = b.Gateway
	}
	baseS := float64(max(doorSetting(gw, "data_host_timeout_s"), 1))
	sendBps := float64(max(doorSetting(gw, "data_host_send_bytes_per_s"), 1))
	readBps := float64(max(doorSetting(gw, "data_host_read_bytes_per_s"), 1))
	secs := baseS
	if sentBytes > 0 {
		secs += float64(sentBytes) / sendBps
	}
	if readBytes > 0 {
		secs += float64(readBytes) / readBps
	}
	if math.IsNaN(secs) || math.IsInf(secs, 0) || secs >= float64(maxDurationSeconds) {
		return time.Duration(math.MaxInt64)
	}
	d := time.Duration(secs * float64(time.Second))
	if d <= 0 {
		return time.Duration(math.MaxInt64)
	}
	return d
}

// seconds is a whole-seconds setting as a duration, clamped to [0, math.MaxInt64].
func seconds(n int64) time.Duration {
	if n <= 0 {
		return 0
	}
	if n >= maxDurationSeconds {
		return time.Duration(math.MaxInt64)
	}
	return time.Duration(n) * time.Second
}
