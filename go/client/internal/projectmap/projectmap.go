// Package projectmap is the shared agent view of fleetd's canonical registry.
// Both fleetc map and the compatibility command use this same authenticated call.
package projectmap

import (
	"encoding/json"
	"flag"
	"fmt"
	"io"
	"path/filepath"
	"sort"
	"time"

	"github.com/akapug/fleet/client/internal/proto"
	"github.com/akapug/fleet/client/internal/seatkey"
	"github.com/akapug/fleet/client/internal/sock"
)

const defaultTimeoutMS = 2000

// Run reads only explicitly bound records; no environment identity or path fallback.
func Run(args []string, out, errOut io.Writer) int {
	fs := flag.NewFlagSet("map", flag.ContinueOnError)
	fs.SetOutput(errOut)
	path := fs.String("socket", "", "explicit fleetd socket")
	keyPath := fs.String("key", "", "explicit caller identity key file")
	fs.StringVar(path, "sock", "", "explicit fleetd socket (native client spelling)")
	fs.StringVar(keyPath, "key-file", "", "explicit caller identity key file (native client spelling)")
	text := fs.Bool("text", false, "one registry key and path per line")
	timeoutMS := fs.Int("timeout", defaultTimeoutMS, "per-call deadline in milliseconds")
	if fs.Parse(args) != nil {
		return 2
	}
	tail := fs.Args()
	if len(tail) == 0 || (tail[0] != "list" && tail[0] != "get") ||
		(tail[0] == "list" && len(tail) != 1) || (tail[0] == "get" && len(tail) != 2) ||
		!filepath.IsAbs(*path) || !filepath.IsAbs(*keyPath) || *timeoutMS <= 0 {
		fmt.Fprintln(errOut, "usage: fleetc map --sock ABS --key-file ABS [--text] list|get KEY")
		return 2
	}
	key, err := seatkey.Load(*keyPath)
	if err != nil {
		fmt.Fprintln(errOut, "UNKNOWN: identity binding unavailable")
		return 1
	}
	timeout := time.Duration(*timeoutMS) * time.Millisecond
	client, err := sock.DialKey(*path, timeout, key)
	if err != nil {
		fmt.Fprintln(errOut, "UNKNOWN: registry service unavailable")
		return 1
	}
	defer client.Close()
	fields := map[string]any{}
	if tail[0] == "get" {
		fields["key"] = tail[1]
	}
	response, err := client.Call(proto.Request{Op: "registry.read", Fields: fields}, timeout)
	if err != nil {
		fmt.Fprintln(errOut, "UNKNOWN: registry service unavailable")
		return 1
	}
	if !response.OK {
		fmt.Fprintln(errOut, response.Text())
		return 1
	}
	var data struct {
		State    string                     `json:"state"`
		Projects map[string]json.RawMessage `json:"projects"`
	}
	if json.Unmarshal(response.Data, &data) != nil || data.State != "KNOWN" || data.Projects == nil {
		fmt.Fprintln(errOut, "UNKNOWN: invalid registry response")
		return 1
	}
	if *text {
		keys := make([]string, 0, len(data.Projects))
		for key := range data.Projects {
			keys = append(keys, key)
		}
		sort.Strings(keys)
		for _, key := range keys {
			var record struct {
				Path string `json:"path"`
			}
			if json.Unmarshal(data.Projects[key], &record) != nil {
				fmt.Fprintln(errOut, "UNKNOWN: invalid registry record")
				return 1
			}
			fmt.Fprintln(out, key+"\t"+record.Path)
		}
		return 0
	}
	var value any = json.RawMessage(response.Data)
	if tail[0] == "get" {
		record, found := data.Projects[tail[1]]
		if !found {
			fmt.Fprintln(errOut, "UNKNOWN: bound registry record absent")
			return 1
		}
		value = record
	}
	encoder := json.NewEncoder(out)
	encoder.SetIndent("", "  ")
	encoder.SetEscapeHTML(false)
	if encoder.Encode(value) != nil {
		return 1
	}
	return 0
}
