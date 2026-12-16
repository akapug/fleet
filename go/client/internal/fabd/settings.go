package fabd

import (
	_ "embed"
	"encoding/json"
	"strconv"
	"time"
)

// client-settings.json is fabd/defaults.json's client.* settings this client reads, value for value
// (tests/fabd/test_ssh_master.py fails when they differ): go:embed reads only inside the client module.
//
//go:embed client-settings.json
var shippedRaw []byte

// doorSettings are the door names that tune a call, each fabd's client.* service setting of the same tail, carried to a
// client at enrollment (transport.py DOOR_SETTINGS, plus client.py's follow_patience_s); a door enrolled before one
// existed reads the shipped default.
var doorSettings = map[string]string{
	"server_alive_s":        "client.ssh_server_alive_s",
	"server_alive_count":    "client.ssh_server_alive_count",
	"mux_answer_s":          "client.ssh_mux_answer_s",
	"follow_patience_s":     "client.follow_patience_s",
	"keep_on_loss":          "client.keep_on_loss",
	"door_probe_s":          "client.door_probe_s",
	"door_remember_s":       "client.door_remember_s",
	"submit_full_attempts":  "client.submit_full_attempts",
	"submit_full_backoff_s": "client.submit_full_backoff_s",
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
	var table map[string]any
	if err := json.Unmarshal(shippedRaw, &table); err != nil {
		panic("fabd: client-settings.json does not parse: " + err.Error())
	}
	value, ok := table["wait.max_ms"].(float64)
	if !ok {
		panic("fabd: client-settings.json has no wait.max_ms")
	}
	return int64(value)
}

// doorSetting is transport.py's door_setting: the door's own whole number when it names one, else the shipped default.
// A nil door (a local socket binding) reads the shipped default.
func doorSetting(door *Door, name string) int64 {
	if door != nil {
		if value, ok := door.Tuned[name]; ok {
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
func KeepOnLoss(b *Binding) bool { return doorSetting(b.Gateway, "keep_on_loss") != 0 }

// seconds is a whole-seconds setting as a duration.
func seconds(n int64) time.Duration { return time.Duration(n) * time.Second }
