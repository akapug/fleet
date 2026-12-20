// Fixed-purpose land custody through the existing authenticated transport/key.
package main

import (
	"bytes"
	"encoding/hex"
	"encoding/json"
	"errors"
	"flag"
	"fmt"
	"io"
	"os"
	"reflect"
	"time"

	"github.com/akapug/fleet/client/internal/proto"
	"github.com/akapug/fleet/client/internal/seatkey"
)

func signPreparedLand(key *seatkey.Key, prepared json.RawMessage, requested json.RawMessage) (map[string]any, error) {
	var answer struct {
		Document json.RawMessage `json:"document"`
		SignHex  string          `json:"sign_hex"`
	}
	if err := json.Unmarshal(prepared, &answer); err != nil {
		return nil, err
	}
	body, err := hex.DecodeString(answer.SignHex)
	if err != nil {
		return nil, err
	}
	const prefix = "fleet-land-intent/1\n"
	if len(body) < len(prefix) || string(body[:len(prefix)]) != prefix {
		return nil, errors.New("wrong land signing purpose")
	}
	// Compare exact numeric claims, not float64 approximations. Validate the
	// whole input first so Decoder still refuses trailing JSON values.
	decode := func(raw []byte, target any) error {
		if !json.Valid(raw) {
			return errors.New("invalid land intent JSON")
		}
		decoder := json.NewDecoder(bytes.NewReader(raw))
		decoder.UseNumber()
		return decoder.Decode(target)
	}
	var fromBytes, document map[string]any
	var push any
	if decode(body[len(prefix):], &fromBytes) != nil || decode(answer.Document, &document) != nil ||
		decode(requested, &push) != nil || !reflect.DeepEqual(document, fromBytes) || !reflect.DeepEqual(document["push"], push) {
		return nil, errors.New("land preparation changed the requested finalized intent")
	}
	signature, err := key.SignLandIntent(body)
	if err != nil {
		return nil, err
	}
	return map[string]any{"document": answer.Document, "signature": signature}, nil
}

func runLandCustody(verb string, args []string) {
	fs := flag.NewFlagSet(verb, flag.ExitOnError)
	socket := fs.String("sock", "", "fleetd socket")
	keyFile := fs.String("key-file", "", "own seat key")
	timeout := fs.Int("timeout", -1, "deadline milliseconds (default: the op's client.op_deadline_ms, never under 20000)")
	fs.Parse(args)
	fail := func(err error) { fmt.Fprintln(os.Stderr, "fleetc: land custody:", err); os.Exit(2) }
	if fs.NArg() != 0 {
		fail(errors.New("land custody reads one JSON value from stdin"))
	}
	raw, err := io.ReadAll(io.LimitReader(os.Stdin, 30001))
	if err != nil {
		fail(err)
	}
	if len(raw) > 30000 || !json.Valid(raw) {
		fail(errors.New("invalid or oversized land input"))
	}
	var req proto.Request
	switch verb {
	case "land-intent":
		req = proto.Request{Op: "land.prepare", Fields: map[string]any{"push": json.RawMessage(raw)}}
	case "land-settle":
		req = proto.Request{Op: "land.settle", Fields: map[string]any{"intent": json.RawMessage(raw)}}
	case "land-admit":
		req = proto.Request{Op: "land.admit", Fields: map[string]any{"ticket": json.RawMessage(raw)}}
	case "land-admission-check":
		req = proto.Request{Op: "land.admission-check", Fields: map[string]any{"ticket": json.RawMessage(raw)}}
	default:
		fail(errors.New("unsupported land custody operation"))
	}
	timeoutMs := *timeout
	if timeoutMs < 0 {
		timeoutMs = opTimeoutMs(*socket, req.Op, timeoutMs)
		if timeoutMs < 20000 {
			timeoutMs = 20000 // the floor this verb always carried
		}
	}
	response, err := callOp(*socket, chatKeyPath(*keyFile), time.Duration(timeoutMs)*time.Millisecond, req)
	if err != nil {
		fail(err)
	}
	if !response.OK {
		fail(errors.New(response.Text()))
	}
	if verb != "land-intent" {
		fmt.Println(string(response.Data))
		return
	}
	key, err := seatkey.Load(chatKeyPath(*keyFile))
	if err != nil {
		fail(err)
	}
	signed, err := signPreparedLand(key, response.Data, raw)
	if err != nil {
		fail(err)
	}
	encoded, err := json.Marshal(signed)
	if err != nil {
		fail(err)
	}
	fmt.Println(string(encoded))
}
