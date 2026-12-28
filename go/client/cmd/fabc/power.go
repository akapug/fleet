package main

// The server owns safety and state. The client never guesses OFF from a lost
// connection. main.go registers these native spellings; deployment stays separate.
import (
	"encoding/json"
	"fmt"

	"github.com/akapug/fleet/client/internal/fabd"
	"github.com/akapug/fleet/client/internal/proto"
)

func cmdPower(mode string, argv []string) int {
	binding, err := nodeBinding(&argv)
	if err != nil {
		return die(err.Error())
	}
	noPower, id := false, ""
	words := []string{}
	for i := 0; i < len(argv); i++ {
		word := argv[i]
		if word == "--no-poweroff" && mode == "down" && !noPower {
			noPower = true
		} else if word == "--id" && mode == "sleep" && id == "" && i+1 < len(argv) && argv[i+1] != "" {
			i++
			id = argv[i]
		} else {
			words = append(words, word)
		}
	}
	if len(words) != 1 || len(words[0]) == 0 || words[0][0] == '-' {
		return die("usage: fab " + mode + " HOST" + " (sleep also accepts --id B, your own whole booking to sleep it inside; down also accepts --no-poweroff; drain/kill/firmware flags are not served here)")
	}
	fields := map[string]any{"node": words[0], "no_poweroff": noPower}
	if mode == "sleep" {
		// A booked node sleeps for its holder alone: say which seat asks, as fab book says which seat booked.
		if from := fabd.Caller(); len(from) > 0 {
			fields["from"] = from
		}
		if id != "" {
			fields["id"] = id
		}
	}
	reply, err := fabd.Call(binding, proto.Request{Op: "node." + mode, Fields: fields}, "", wakeCallTimeout)
	if err != nil {
		return answerErr(err)
	}
	data, err := json.Marshal(reply)
	if err != nil {
		return die(err.Error())
	}
	fmt.Println(string(data))
	return 0
}
