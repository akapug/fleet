package main

import (
	"context"
	"encoding/json"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"strconv"
	"time"

	"github.com/akapug/fleet/client/internal/fabd"
	"github.com/akapug/fleet/client/internal/proto"
)

const maintenanceUsage = "usage: fab maint ask HOST | share HOST SEAT [HOURS] | deny HOST ASKER | sync HOST | started HOST"

func maintenanceDM(seat, text string) error {
	binary, err := os.Executable()
	if err != nil {
		return err
	}
	binary, err = filepath.EvalSymlinks(binary)
	if err != nil {
		return err
	}
	// The very same sealed release's signed chat writer, never PATH or an old
	// poster. A missing identity or failed delivery starts no ask clock.
	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()
	cmd := exec.CommandContext(ctx, filepath.Join(filepath.Dir(binary), "fleetc"), "chat", "dm", seat, "--", text)
	cmd.Env = os.Environ()
	out, err := cmd.CombinedOutput()
	if err != nil {
		return fmt.Errorf("native DM to %s: %s (%w)", seat, out, err)
	}
	return nil
}

func cmdMaintenance(binding *fabd.Binding, argv []string) int {
	action := argv[0]
	if len(argv) < 2 || len(argv) > 4 || (action == "share" && len(argv) < 3) || (action == "deny" && len(argv) != 3) || ((action == "ask" || action == "sync" || action == "started") && len(argv) != 2) {
		return die(maintenanceUsage)
	}
	fields := map[string]any{"action": action, "node": argv[1]}
	if len(argv) > 2 {
		fields["target"] = argv[2]
	}
	if len(argv) > 3 {
		hours, err := strconv.Atoi(argv[3])
		if err != nil || hours < 1 {
			return die(maintenanceUsage)
		}
		fields["hours"] = hours
	}
	reply, err := fabd.Call(binding, proto.Request{Op: "node.maintenance", Fields: fields}, "", 0)
	if err != nil {
		return answerErr(err)
	}
	if action == "ask" && fabd.Truthy(reply["held"]) && !fabd.Truthy(reply["already_holder"]) {
		reached := []string{}
		holders, _ := reply["holders"].([]any)
		for _, one := range holders {
			h, _ := one.(map[string]any)
			seat := fabd.Str(h["name"])
			text := "[ACT] " + fabd.Str(reply["requester"]) + " asks to co-hold " + argv[1] + ". To share without removing a holder: fab maint share " + argv[1] + " " + fabd.Str(reply["requester"]) + " [hours]"
			if err := maintenanceDM(seat, text); err != nil {
				errf("%v", err)
				continue
			}
			reached = append(reached, fabd.Str(h["principal"]))
		}
		if len(reached) == 0 {
			return die("maint ask: no holder received a native DM; no ask recorded and no override clock started")
		}
		fields["action"], fields["token"], fields["reached"] = "record", reply["token"], reached
		reply, err = fabd.Call(binding, proto.Request{Op: "node.maintenance", Fields: fields}, "", 0)
		if err != nil {
			return answerErr(err)
		}
	}
	if action == "deny" && fabd.Truthy(reply["recorded"]) {
		if err := maintenanceDM(argv[2], "[FYI] Your request to co-hold "+argv[1]+" was denied; the maintenance window stays shut."); err != nil {
			errf("denial recorded, but %v", err)
		}
	}
	raw, err := json.Marshal(reply)
	if err != nil {
		return die(err.Error())
	}
	fmt.Println(string(raw))
	return 0
}
