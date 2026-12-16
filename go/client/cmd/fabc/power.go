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
	noPower := false
	words := []string{}
	for _, word := range argv {
		if word == "--no-poweroff" && mode == "down" && !noPower {
			noPower = true
		} else {
			words = append(words, word)
		}
	}
	if len(words) != 1 || len(words[0]) == 0 || words[0][0] == '-' {
		return die("usage: fab " + mode + " HOST" + " (down also accepts --no-poweroff; drain/kill/firmware flags are not served here)")
	}
	reply, err := fabd.Call(binding, proto.Request{Op: "node." + mode,
		Fields: map[string]any{"node": words[0], "no_poweroff": noPower}}, "", wakeCallTimeout)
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
