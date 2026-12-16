// Package proto defines the fleetd socket wire format — see ../PROTOCOL.md.
// v1: uint32 BE length prefix + one JSON body per connection.
package proto

import (
	"encoding/binary"
	"encoding/json"
	"errors"
	"fmt"
	"io"
)

// Protocol version this client speaks.
const Version = 1

// MaxFrameBytes bounds one message body (PROTOCOL.md v1.1). ReadFrame
// rejects on the 4-byte length prefix BEFORE allocating the body.
const MaxFrameBytes = 16 << 20

// ClientName is sent in hello for fleetd's logs/correlation.
const ClientName = "fleetc/0.1"

type hello struct {
	Op     string `json:"op"`
	Proto  int    `json:"proto"`
	Client string `json:"client"`
	BootID string `json:"boot_id,omitempty"`
}

type HelloAck struct {
	OK       bool   `json:"ok"`
	Proto    int    `json:"proto"`
	Server   string `json:"server"`
	MinProto int    `json:"min_proto"`
	MaxProto int    `json:"max_proto"`
	Error    string `json:"error,omitempty"`
	// DomainID and Challenge are what a proof signs: this domain, this connection.
	DomainID  string `json:"domain_id,omitempty"`
	Challenge string `json:"challenge,omitempty"`
}

// Auth is a request's proof (fleetd/seatauth.py): the caller's public key and
// its signature over this connection's challenge.
type Auth struct {
	Key string `json:"key"`
	Sig string `json:"sig"`
}

// Request is any post-handshake op. Event and Payload carry the hook
// verb's wire fields verbatim; Fields carries every other op's arguments,
// marshaled FLAT into the request object — {"op":..., <each Fields entry>,
// "event"?, "payload"?} — because server._dispatch admits exactly {"op"}
// union the handler's declared field names and refuses anything else.
// Fields values are ordinary JSON-able Go values (string, int, bool,
// []string, map[string]any, json.RawMessage for verbatim bytes); a Fields
// key naming a protocol field ("op", "event", "payload", "auth") is a marshal
// error, never a silent override. Auth rides the same frame as the op. Fields is marshal-only: a Request read
// back off the wire (the fleetd-stub's dispatch) sees Op/Event/Payload and
// drops the rest, which no client path needs.
type Request struct {
	Op      string          `json:"op"`
	Event   string          `json:"event,omitempty"`
	Payload json.RawMessage `json:"payload,omitempty"`
	Fields  map[string]any  `json:"-"`
	Auth    *Auth           `json:"-"`
}

// MarshalJSON emits the flat request shape. Hook keeps its exact v1 wire
// form ({"op":"hook","event":...,"payload":...}); domain ops carry their
// handler fields at top level.
func (r Request) MarshalJSON() ([]byte, error) {
	m := make(map[string]any, len(r.Fields)+3)
	for k, v := range r.Fields {
		switch k {
		case "op", "event", "payload", "auth":
			return nil, fmt.Errorf("proto: request field %q is protocol-owned", k)
		}
		m[k] = v
	}
	m["op"] = r.Op
	if r.Auth != nil {
		m["auth"] = r.Auth
	}
	if r.Event != "" {
		m["event"] = r.Event
	}
	if len(r.Payload) > 0 {
		m["payload"] = json.RawMessage(r.Payload)
	}
	return json.Marshal(m)
}

// Response is the single reply to a Request. Action is the only stdout
// material for hook ops. The hook.policy handler (ACT 040d19ce00fb) adds
// three optional members on top of ok/error/action: Exit and Stderr on an
// ok:true answer — the body child's own exit status and stderr, verbatim,
// so a gate denial arrives as exit:2 plus its stderr, never as a
// transport failure — and Detail on an ok:false, the machine reason's
// human tail (hook_unavailable's why, hook_deadline's overrun,
// hook_failed's stderr tail). All absent means the v1.1 behavior:
// action verbatim on stdout, exit 0, nothing on stderr.
type Response struct {
	OK     bool            `json:"ok"`
	Error  string          `json:"error,omitempty"`
	Action string          `json:"action,omitempty"`
	Exit   *int            `json:"exit,omitempty"`
	Stderr string          `json:"stderr,omitempty"`
	Detail string          `json:"detail,omitempty"`
	Data   json.RawMessage `json:"data,omitempty"`
}

// Text is the refusal as a person reads it: the machine reason, then its
// Detail when fleetd sent one (an internal_error's layer, cause and id).
// fleetd's own refusals (fleetd/server.py Refusal) carry only the reason, so
// the reason's meaning and next step are said here: a refusal is never
// printed with nothing after its colon (fleet/naive5: "unsupported_operation: ").
func (r Response) Text() string {
	if r.Detail != "" {
		return r.Error + ": " + r.Detail
	}
	if r.Error == "" {
		return "the service answered ok:false and named no reason; run the same command again, and report it if it repeats"
	}
	if meaning, ok := RefusalMeaning[r.Error]; ok {
		return r.Error + ": " + meaning
	}
	return r.Error + " (the service sent no reason with this code)"
}

// RefusalMeaning is each reason fleetd's server refuses with by itself: what it means and what to do next.
// proto's test reads fleetd/server.py, so a new Refusal reason without a line here fails.
var RefusalMeaning = map[string]string{
	"unsupported_operation": "the fleetd you reached does not serve this operation (it was started without that part, " +
		"or it runs an older release than this client). Nothing changed; `fleet --help` lists what this build serves",
	"unsupported_field": "this fleetd does not take a field the client sent: the client is newer than the service. " +
		"Nothing changed; run the client from the same release as the service",
	"invalid_request":          "the request was not well formed for this operation. Nothing changed; the verb's --help shows its form",
	"invalid_hello":            "the client's handshake did not parse: client and service are from different releases. Nothing changed",
	"unsupported_version":      "this fleetd speaks another protocol version than the client. Nothing changed; use the client of the service's release",
	"unsupported_extension":    "the client asked for a protocol extension this fleetd lacks. Nothing changed; use the client of the service's release",
	"invalid_handler_response": "the service's handler answered in a shape it may not: a service fault. Nothing changed; report the command you ran",
	"authentication_required":  "this call needs a seat key. Nothing changed; pass --key-file PATH or set FLEETD_KEY_FILE",
	"authentication_failed":    "the seat key did not prove itself to this fleetd (wrong key, or not enrolled here). Nothing changed; `fleetc session-whoami` shows whom the key names",
	"authority_lost":           "your key, session or grant changed while the call ran, so its answer was withheld; run the command again",
	"too_many_waits":           "this fleetd already holds its limit of waiting calls. Nothing changed; retry when one of them ends",
	"work_saturated":           "this fleetd's worker threads are all busy and its queue past them is full, so the call never started. Nothing changed; retry when a call ends",
	"handler_deadline":         "this call exceeded fleetd's handler deadline before answering; its outcome may be unknown, so check state before retrying a write",
	"response_too_large":       "the answer was larger than one frame may carry; ask for less (a narrower selector or a smaller --last)",
	"page_expired":             "the next page of this answer was no longer held for you (followed already, dropped for room, or past fleetd.page_hold_s), so any output above is incomplete; run the command again",
	"hook_unavailable":         "no hook policy is loaded in this fleetd, so it gave no answer and the call ran unchecked",
	"secret_authority_denied": "your key no longer holds the tool_secrets.use capability (revoked, changed or never granted). " +
		"Nothing ran; `fleetc session-whoami` shows the key's capabilities",
	"secret_scope_denied": "no binding lets this seat, project and tool read that secret name. Nothing ran; " +
		"a key holding tool_secrets.grant can add it with `fleet secrets bind`",
	"secret_admission_denied": "the job's authenticated identity or requested secret bindings did not pass admission. " +
		"No secret value was released; check the job's identity and exact /fab/job bindings",
	"secret_authority_unbound": "this service has no trusted native job-secret authority configured. " +
		"No secret value was released; the service operator must supply that authority before jobs can use secrets",
	"secret_nonce_replayed": "this job generation's one-use secret request was already spent. " +
		"No secret value was released by this request; do not replay the spent request",
	"secret_release_refused": "the job-secret authority or vault could not safely complete the release. " +
		"No secret value was released; report the failed job without including secret values",
	"secret_unbound":  "the call carried no live use capability for a bound secret. Nothing ran; start the tool through `fleet secrets run`",
	"secret_expired":  "the one-use capability for this secret ran out (tool_secrets.ttl_s) before the tool used it. Nothing ran; run the command again",
	"secret_capacity": "this fleetd already holds its limit of secret bindings or waiting capabilities. Nothing changed; unbind one or raise the limit in settings",
	"secret_exists":   "a secret with that name is already stored. Nothing changed; use `fleet secrets rotate NAME` to replace its value",
	"secret_missing":  "no secret with that name is stored. Nothing changed; `fleet secrets put NAME` stores one",
	"secret_value_invalid": "the value given was empty, held a NUL byte or ran past tool_secrets.max_bytes. " +
		"Nothing changed; pass the value on stdin",
	"secret_policy_invalid": "fleetd's secret settings or binding records did not read as valid, so it refused rather than guess. " +
		"Nothing ran; check the tool_secrets.* settings, and report it if they look right",
	"secret_provider_unavailable": "this fleetd has no secret vault or provider configured, so it cannot hand out values. Nothing ran",
	"secret_vault_unsafe": "the secret vault's directory or a value file failed its owner, mode or write check, so fleetd refused to use it. " +
		"Nothing was read or changed; check the vault directory is owned by the service user with mode 0700",
}

// ReadAnswer is the shell-shaped reply a script verb answers with: the command it ran's own
// streams and exit status. It is the answer of every script read (`fab task …`, `fab work …`,
// `fab task add`, `fab work claim`) and of the pair of readers that print it, one on the release
// front (`cmd/fleet/taskread.go`, `cmd/fleet/workread.go`) and one in the compiled fabd client
// (`cmd/fabc/reads.go`). The three used to decode and validate it in three byte-identical blocks,
// and the copies could drift on the 0..255 bound.
//
// Every member is a pointer because a reply must carry ALL THREE: a missing stdout/stderr/exit is
// not an empty one, it is an unreadable answer. Print writes the two streams to their owners and
// answers the exit status.
type ReadAnswer struct {
	Stdout *string `json:"stdout"`
	Stderr *string `json:"stderr"`
	Exit   *int    `json:"exit"`
}

// ErrInvalidRead is the one refusal DecodeReadAnswer answers: the reply was not a readable
// {stdout, stderr, exit}. It is a single value so every caller prints the same words.
var ErrInvalidRead = errors.New("invalid read response")

// DecodeReadAnswer reads one {stdout, stderr, exit} reply. It refuses anything else: invalid JSON,
// any missing member, or an exit outside 0..255 (a signal or a negative code is not an exit status
// this client may pass on). A refusal answers ErrInvalidRead; the caller owns what to print and
// which exit code says so (the front's two readers answer exit 2, the fabd client answers 1).
func DecodeReadAnswer(data []byte) (ReadAnswer, error) {
	var a ReadAnswer
	if err := json.Unmarshal(data, &a); err != nil {
		return ReadAnswer{}, ErrInvalidRead
	}
	if a.Stdout == nil || a.Stderr == nil || a.Exit == nil || *a.Exit < 0 || *a.Exit > 255 {
		return ReadAnswer{}, ErrInvalidRead
	}
	return a, nil
}

// Print writes the command's own stdout and stderr, in that order, and answers its exit status.
func (a ReadAnswer) Print(stdout, stderr io.Writer) int {
	io.WriteString(stdout, *a.Stdout)
	io.WriteString(stderr, *a.Stderr)
	return *a.Exit
}

// WriteFrame sends one length-prefixed JSON message.
func WriteFrame(w io.Writer, v any) error {
	body, err := json.Marshal(v)
	if err != nil {
		return err
	}
	var hdr [4]byte
	binary.BigEndian.PutUint32(hdr[:], uint32(len(body)))
	for _, data := range [][]byte{hdr[:], body} {
		n, err := w.Write(data)
		if err != nil {
			return err
		}
		if n != len(data) {
			return io.ErrShortWrite
		}
	}
	return nil
}

// ReadFrame reads one length-prefixed JSON message into out.
func ReadFrame(r io.Reader, out any) error {
	var hdr [4]byte
	if _, err := io.ReadFull(r, hdr[:]); err != nil {
		return err
	}
	n := binary.BigEndian.Uint32(hdr[:])
	if n == 0 || n > MaxFrameBytes {
		return fmt.Errorf("bad frame length %d", n)
	}
	body := make([]byte, n)
	if _, err := io.ReadFull(r, body); err != nil {
		return err
	}
	return json.Unmarshal(body, out)
}

// HelloMsg builds the handshake request.
func HelloMsg(bootID string) hello {
	return hello{Op: "hello", Proto: Version, Client: ClientName, BootID: bootID}
}
