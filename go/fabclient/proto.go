// Copied from gen3 client/internal/proto/proto.go (wire framing and flat Request shape).
package fabclient

import (
	"encoding/binary"
	"encoding/json"
	"fmt"
	"io"
)

// MaxFrameBytes bounds one message body (PROTOCOL.md v1.1).
const MaxFrameBytes = 16 << 20

// Request is any post-handshake op. Fields carries the op's arguments,
// marshaled FLAT into the request object — {"op":..., <each Fields entry>}.
type Request struct {
	Op      string          `json:"op"`
	Event   string          `json:"event,omitempty"`
	Payload json.RawMessage `json:"payload,omitempty"`
	Fields  map[string]any  `json:"-"`
}

// MarshalJSON emits the flat request shape.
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
	if r.Event != "" {
		m["event"] = r.Event
	}
	if len(r.Payload) > 0 {
		m["payload"] = json.RawMessage(r.Payload)
	}
	return json.Marshal(m)
}

// WriteFrame sends one length-prefixed JSON message.
func WriteFrame(w io.Writer, v any) error {
	body, err := json.Marshal(v)
	if err != nil {
		return err
	}
	if len(body) == 0 || len(body) > MaxFrameBytes {
		return fmt.Errorf("bad frame length %d", len(body))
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

func readRawFrame(r io.Reader) ([]byte, error) {
	var hdr [4]byte
	if _, err := io.ReadFull(r, hdr[:]); err != nil {
		return nil, err
	}
	n := binary.BigEndian.Uint32(hdr[:])
	if n == 0 || n > MaxFrameBytes {
		return nil, fmt.Errorf("bad frame length %d", n)
	}
	body := make([]byte, n)
	if _, err := io.ReadFull(r, body); err != nil {
		return nil, err
	}
	return body, nil
}

// ReadFrame reads one length-prefixed JSON message into out.
func ReadFrame(r io.Reader, out any) error {
	body, err := readRawFrame(r)
	if err != nil {
		return err
	}
	return json.Unmarshal(body, out)
}
