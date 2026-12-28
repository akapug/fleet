// The file's seed never leaves this package. Key.Public is the only half
// anything prints.
package seatkey

import (
	"bytes"
	"crypto/ed25519"
	"encoding/binary"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"os"
	"path/filepath"
	"regexp"
)

// sdkKeyPath is keysig.SDK_KEY_PATH: the BLAKE3 context a profile seed derives under.
const sdkKeyPath = "dregg/0"

const proofPrefix = "fleetd-seat-auth/1\x00"

// Key is a seat's signing key, read once per call.
type Key struct {
	Public string
	signer ed25519.PrivateKey
}

// AdminFile is the administrator's key, which fleetd's first start writes in its state root beside its store.
const (
	AdminFile  = "admin-key.json"
	firstStore = "state.sqlite3"
)

// neverStarted reports whether the missing key at path is the one a first start writes, in a home with no store yet.
func neverStarted(path string) bool {
	if filepath.Base(path) != AdminFile {
		return false
	}
	_, err := os.Lstat(filepath.Join(filepath.Dir(path), firstStore))
	return errors.Is(err, os.ErrNotExist)
}

// notStarted is a key that is missing because no fleetd has started in its home. It still reads as the missing file.
type notStarted struct {
	path string
	err  error
}

func (e notStarted) Error() string {
	return "Fleet has not run here yet: start `fleetd` first, in another terminal, and leave it running (its first start writes " + e.path + ")"
}

func (e notStarted) Unwrap() error { return e.err }

// Load reads a <seat>.json and refuses one whose derived key differs from the
// public half it records, as fleet's own signer does.
func Load(path string) (*Key, error) {
	raw, err := os.ReadFile(path)
	if err != nil {
		if errors.Is(err, os.ErrNotExist) && neverStarted(path) {
			return nil, notStarted{path, err}
		}
		return nil, fmt.Errorf("seat key: %w", err)
	}
	var doc struct {
		SeedHex string `json:"seed_hex"`
		Public  string `json:"public_key_hex"`
	}
	if err := json.Unmarshal(raw, &doc); err != nil {
		return nil, fmt.Errorf("seat key %s: not JSON", path)
	}
	master, err := hex.DecodeString(doc.SeedHex)
	if err != nil || len(master) != 64 {
		return nil, fmt.Errorf("seat key %s: seed_hex is not 64 bytes", path)
	}
	signer := ed25519.NewKeyFromSeed(deriveKey(sdkKeyPath, master))
	public := hex.EncodeToString(signer.Public().(ed25519.PublicKey))
	if public != doc.Public {
		return nil, errors.New("seat key " + path + ": the seed does not derive the recorded public key")
	}
	return &Key{Public: public, signer: signer}, nil
}

// Sign is the sig of fleetd's auth member: this connection's challenge, under
// the domain the ack named.
func (k *Key) Sign(domainID, challenge string) string {
	message := proofPrefix + domainID + "\x00" + challenge + "\x00" + k.Public
	return hex.EncodeToString(ed25519.Sign(k.signer, []byte(message)))
}

const rowPrefix = "arc-chat-row/1\n"

// SignRow is the sig of a chat row's ksig: the canonical bytes fleetd answered. Bytes that do not open with the row domain are
// refused, so an answer from the socket can't turn this key into a signer of anything else.
func (k *Key) SignRow(body []byte) (string, error) {
	if len(body) < len(rowPrefix) || string(body[:len(rowPrefix)]) != rowPrefix {
		return "", errors.New("seat key: the bytes to sign are not a chat row")
	}
	return hex.EncodeToString(ed25519.Sign(k.signer, body)), nil
}

var landFamily = regexp.MustCompile(`^[A-Za-z0-9._-]{1,64}$`)

// SignLandIntent is a closed additional purpose, NOT a general signing API.
// Chat's SignRow and its domain checks remain unchanged. Only a finalized
// intent bound to this very key can cross this boundary; a remote's result
// is deliberately absent from what the actor is asked to attest.
func (k *Key) SignLandIntent(body []byte) (string, error) {
	const prefix = "fleet-land-intent/1\n"
	bad := errors.New("seat key: not this key's closed finalized land intent")
	if !bytes.HasPrefix(body, []byte(prefix)) || len(body) > 24000 {
		return "", bad
	}
	var doc struct {
		V       int    `json:"v"`
		Purpose string `json:"purpose"`
		Actor   struct {
			Public      string `json:"public_key_hex"`
			Principal   string `json:"principal_id"`
			Project     string `json:"project_id"`
			Repo        string `json:"repo_id"`
			Session     string `json:"session_id"`
			Incarnation string `json:"incarnation_id"`
			Seat        string `json:"seat_id"`
			Name        string `json:"name"`
			Domain      string `json:"domain_id"`
		} `json:"actor"`
		Push struct {
			Tip      string  `json:"tip"`
			Old      *string `json:"old"`
			Remote   string  `json:"remote"`
			Branch   string  `json:"branch"`
			Seat     string  `json:"seat"`
			Via      string  `json:"via"`
			At       float64 `json:"at"`
			Identity struct {
				Seat     string  `json:"seat"`
				Family   *string `json:"family"`
				Harness  *string `json:"harness"`
				Provider *string `json:"provider"`
				Model    *string `json:"model"`
				Account  *string `json:"account"`
				Plan     *string `json:"plan"`
				At       float64 `json:"at"`
				Source   string  `json:"source"`
				Inferred bool    `json:"inferred"`
				Why      string  `json:"why"`
				// land.pushhook.commithooks.seat_snapshot: which fallback filled a provider/model/plan hole.
				FieldSources json.RawMessage `json:"field_sources"`
			} `json:"identity"`
			Cost landCost `json:"cost"`
		} `json:"push"`
	}
	decoder := json.NewDecoder(bytes.NewReader(body[len(prefix):]))
	decoder.DisallowUnknownFields()
	if err := decoder.Decode(&doc); err != nil {
		return "", bad
	}
	var extra any
	if decoder.Decode(&extra) != io.EOF {
		return "", bad
	}
	actor := doc.Actor
	if doc.V != 1 || doc.Purpose != "intent" || actor.Public != k.Public || actor.Name == "" ||
		actor.Principal == "" || actor.Project == "" || actor.Repo == "" || actor.Session == "" ||
		actor.Incarnation == "" || actor.Seat == "" || actor.Domain == "" ||
		doc.Push.Seat != actor.Name || doc.Push.Identity.Seat != actor.Name ||
		(doc.Push.Via != "plain push" && doc.Push.Via != "fleet land") || doc.Push.Remote == "" || doc.Push.Branch == "" {
		return "", bad
	}
	validSHA := func(s string) bool {
		raw, err := hex.DecodeString(s)
		return err == nil && (len(raw) == 20 || len(raw) == 32)
	}
	if family := doc.Push.Identity.Family; family != nil && !landFamily.MatchString(*family) {
		return "", bad
	}
	if raw := doc.Push.Identity.FieldSources; len(raw) != 0 {
		var sources map[string]string
		if err := json.Unmarshal(raw, &sources); err != nil || len(sources) == 0 {
			return "", bad
		}
		for field, source := range sources {
			if (field != "provider" && field != "model" && field != "plan") ||
				(source != "proxy-config" && source != "launch-record") {
				return "", bad
			}
		}
	}
	if !validSHA(doc.Push.Tip) || (doc.Push.Old != nil && !validSHA(*doc.Push.Old)) {
		return "", bad
	}
	if doc.Push.Cost.Verdict.Exit == nil || *doc.Push.Cost.Verdict.Exit != 0 || !doc.Push.Cost.valid() {
		return "", bad
	}
	return hex.EncodeToString(ed25519.Sign(k.signer, body)), nil
}


var iv = [8]uint32{0x6A09E667, 0xBB67AE85, 0x3C6EF372, 0xA54FF53A,
	0x510E527F, 0x9B05688C, 0x1F83D9AB, 0x5BE0CD19}

var perm = [16]int{2, 6, 3, 10, 7, 0, 4, 13, 1, 11, 12, 5, 9, 14, 15, 8}

const (
	chunkStart     = 1
	chunkEnd       = 2
	parent         = 4
	root           = 8
	deriveContext  = 32
	deriveMaterial = 64
	chunkLen       = 1024
)

func rotr(x uint32, n uint) uint32 { return x>>n | x<<(32-n) }

func g(s *[16]uint32, a, b, c, d int, x, y uint32) {
	s[a] += s[b] + x
	s[d] = rotr(s[d]^s[a], 16)
	s[c] += s[d]
	s[b] = rotr(s[b]^s[c], 12)
	s[a] += s[b] + y
	s[d] = rotr(s[d]^s[a], 8)
	s[c] += s[d]
	s[b] = rotr(s[b]^s[c], 7)
}

func compress(cv [8]uint32, block []byte, counter uint64, length, flags uint32) [8]uint32 {
	var m [16]uint32
	for i := range m {
		m[i] = binary.LittleEndian.Uint32(block[i*4:])
	}
	s := [16]uint32{cv[0], cv[1], cv[2], cv[3], cv[4], cv[5], cv[6], cv[7],
		iv[0], iv[1], iv[2], iv[3], uint32(counter), uint32(counter >> 32), length, flags}
	for r := 0; r < 7; r++ {
		g(&s, 0, 4, 8, 12, m[0], m[1])
		g(&s, 1, 5, 9, 13, m[2], m[3])
		g(&s, 2, 6, 10, 14, m[4], m[5])
		g(&s, 3, 7, 11, 15, m[6], m[7])
		g(&s, 0, 5, 10, 15, m[8], m[9])
		g(&s, 1, 6, 11, 12, m[10], m[11])
		g(&s, 2, 7, 8, 13, m[12], m[13])
		g(&s, 3, 4, 9, 14, m[14], m[15])
		if r < 6 {
			var next [16]uint32
			for i, p := range perm {
				next[i] = m[p]
			}
			m = next
		}
	}
	var out [8]uint32
	for i := range out {
		out[i] = s[i] ^ s[i+8]
	}
	return out
}

func chunkCV(chunk []byte, counter uint64, key [8]uint32, mode uint32, isRoot bool) [8]uint32 {
	cv := key
	first := true
	for {
		size := min(len(chunk), 64)
		var block [64]byte
		copy(block[:], chunk[:size])
		flags := mode
		if first {
			flags |= chunkStart
		}
		if len(chunk) <= 64 {
			flags |= chunkEnd
			if isRoot {
				flags |= root
			}
		}
		cv = compress(cv, block[:], counter, uint32(size), flags)
		if len(chunk) <= 64 {
			return cv
		}
		chunk = chunk[64:]
		first = false
	}
}

func parentCV(left, right, key [8]uint32, mode uint32, isRoot bool) [8]uint32 {
	var block [64]byte
	for i, w := range left {
		binary.LittleEndian.PutUint32(block[i*4:], w)
	}
	for i, w := range right {
		binary.LittleEndian.PutUint32(block[32+i*4:], w)
	}
	flags := mode | parent
	if isRoot {
		flags |= root
	}
	return compress(key, block[:], 0, 64, flags)
}

func blake3(data []byte, key [8]uint32, mode uint32) [8]uint32 {
	if len(data) <= chunkLen {
		return chunkCV(data, 0, key, mode, true)
	}
	var stack [][8]uint32
	for idx := 0; idx*chunkLen < len(data); idx++ {
		end := min((idx+1)*chunkLen, len(data))
		cv := chunkCV(data[idx*chunkLen:end], uint64(idx), key, mode, false)
		total := idx + 1
		for total&1 == 0 {
			left := stack[len(stack)-1]
			stack = stack[:len(stack)-1]
			isRoot := end == len(data) && len(stack) == 0
			cv = parentCV(left, cv, key, mode, isRoot)
			total >>= 1
		}
		stack = append(stack, cv)
	}
	for len(stack) > 1 {
		right := stack[len(stack)-1]
		left := stack[len(stack)-2]
		stack = stack[:len(stack)-2]
		stack = append(stack, parentCV(left, right, key, mode, len(stack) == 0))
	}
	return stack[0]
}

func deriveKey(context string, material []byte) []byte {
	out := blake3(material, blake3([]byte(context), iv, deriveContext), deriveMaterial)
	seed := make([]byte, 32)
	for i, word := range out {
		binary.LittleEndian.PutUint32(seed[i*4:], word)
	}
	return seed
}
