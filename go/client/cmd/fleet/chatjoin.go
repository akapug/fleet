package main

// Join and identity edits are native fleetd calls. Env labels are testimony,
// never the identity: the service resolves the enrolled key on every call.
import (
	"crypto/rand"
	"encoding/hex"
	"flag"
	"fmt"
	"os"
	"slices"
	"strings"
)

// chatJoinFields is the one join request there is: what `fleet chat join` sends, and what a wait sends when fleetd
// answers it no_roster (chatWaitNoRoster). One builder, so the two cannot drift. The runtime labels are the caller's own
// testimony from its environment, never the identity: fleetd resolves the enrolled key on every call. `seat` is empty for
// a wait's join (the key is the identity); `source` is what fleetd records for the room (fleetd/chatread/parts/join.py).
func chatJoinFields(seat, room, source string) map[string]any {
	runtime := map[string]any{"source": "self-reported"}
	for field, env := range map[string]string{"agent_harness": "FLEET_AGENT_HARNESS", "family": "FLEET_MODEL_FAMILY", "backend": "FLEET_MODEL_BACKEND", "model": "FLEET_MODEL_ID"} {
		if value := os.Getenv(env); value != "" {
			runtime[field] = value
		}
	}
	fields := map[string]any{"runtime": runtime}
	if cwd, err := os.Getwd(); err == nil {
		fields["cwd"] = cwd
	}
	if seat != "" {
		fields["seat"] = seat
	}
	if room != "" {
		fields["room"], fields["room_source"] = room, source
	}
	return fields
}

func runChatJoin(args []string) {
	fs := flag.NewFlagSet("chat join", flag.ExitOnError)
	sockPath, timeoutMs, keyFile := domainFlags(fs)
	seat := fs.String("seat", "", "explicit named admission (may clear a disown veto)")
	room := fs.String("room", "", "explicit home room")
	fs.Parse(args)
	noPositional(fs, "usage: fleet chat join [--seat S] [--room R]")
	fields := chatJoinFields(*seat, *room, "explicit")
	data := chatCall(*sockPath, *keyFile, *timeoutMs, "chat.join", fields)
	chatPrint(data)
	os.Exit(data.RC)
}

func runChatSeat(args []string) {
	// The transport scan permits the normal route prefix flags before the verb.
	t := chatScan(args, map[string]bool{"--key": true}, false)
	if len(t.rest) == 0 {
		fmt.Fprintln(os.Stderr, chatSeatUsage)
		os.Exit(2)
	}
	verb, rest := t.rest[0], t.rest[1:]
	fields := map[string]any{}
	if verb == "rename" {
		var positional []string
		for i := 0; i < len(rest); i++ {
			switch rest[i] {
			case "--dry-run":
				fields["dry_run"] = true
			case "--key":
				if i+1 >= len(rest) {
					fmt.Fprintln(os.Stderr, "fleet chat seat rename: --key wants a value\n"+chatSeatUsage)
					os.Exit(2)
				}
				i++
				fields["key"] = rest[i]
			default:
				if strings.HasPrefix(rest[i], "-") {
					fmt.Fprintf(os.Stderr, "unknown flag %s for 'fleet chat seat rename'; it takes --key, --dry-run\n%s\n", rest[i], chatSeatUsage)
					os.Exit(2)
				}
				positional = append(positional, rest[i])
			}
		}
		if len(positional) != 2 {
			fmt.Fprintln(os.Stderr, "fleet chat seat rename: name OLD and NEW\n"+chatSeatUsage)
			os.Exit(2)
		}
		fields["old"], fields["new"] = positional[0], positional[1]
		if _, given := fields["key"]; !given {
			id := make([]byte, 16)
			if _, err := rand.Read(id); err != nil {
				fmt.Fprintln(os.Stderr, "fleet chat seat rename: no random key:", err)
				os.Exit(2)
			}
			fields["key"] = hex.EncodeToString(id)
		}
	} else if i := slices.IndexFunc(rest, func(w string) bool { return strings.HasPrefix(w, "-") }); verb == "disown" && i >= 0 {
		fmt.Fprintf(os.Stderr, "unknown flag %s for 'fleet chat seat disown'; it takes no flags\n%s\n", rest[i], chatSeatUsage)
		os.Exit(2)
	} else if verb == "disown" && len(rest) == 2 {
		fields["seat"], fields["session"] = rest[0], rest[1]
	} else {
		fmt.Fprintln(os.Stderr, "fleet chat seat: unsupported native identity operation\n"+chatSeatUsage)
		os.Exit(2)
	}
	data := chatCall(t.sock, t.keyFile, t.timeoutMs, "chat."+verb, fields)
	chatPrint(data)
	os.Exit(data.RC)
}

const chatSeatUsage = "usage: fleet chat seat rename OLD NEW [--key K] [--dry-run] | disown SEAT SESSION"

func chatSeatAs(verb string) func([]string) {
	// servedBy leads with the route's `--sock PATH`: a transport flag, read only before the verb, so the verb goes after it.
	return func(args []string) {
		head := 0
		if len(args) >= 2 && args[0] == "--sock" {
			head = 2
		}
		runChatSeat(append(append(slices.Clone(args[:head]), verb), args[head:]...))
	}
}
