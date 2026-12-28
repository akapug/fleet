package fabd

import (
	"context"
	"encoding/json"
	"errors"
	"os"
	"os/exec"
	"strings"
	"syscall"
	"time"

	"github.com/akapug/fleet/client/internal/proto"
)

// proofNamespace and the NUL-separated text below are agreements.py's
// PROOF_NAMESPACE and proof_text, not fleetd's different seatkey contract.
// The real-daemon tests verify this representation with the canonical owner.
const proofNamespace = "fabd-socket/1"

type socketProof struct {
	PublicKey string `json:"public_key"`
	Signature string `json:"signature"`
}

// provedRequest keeps fabd's SSHSIG auth local to this transport. proto.Auth
// belongs to fleetd (key/sig), and is deliberately not reused for this wire.
// Marshal the original first to retain its protocol-owned field checks; neither
// the request nor its Fields map is mutated, including across reconnects.
type provedRequest struct {
	Request proto.Request
	Auth    *socketProof
}

func (r provedRequest) MarshalJSON() ([]byte, error) {
	if r.Auth == nil || r.Auth.PublicKey == "" || r.Auth.Signature == "" {
		return nil, errors.New("fab: proved request requires non-empty auth")
	}
	body, err := json.Marshal(r.Request)
	if err != nil {
		return nil, err
	}
	var doc map[string]json.RawMessage
	if err := json.Unmarshal(body, &doc); err != nil {
		return nil, err
	}
	auth, err := json.Marshal(r.Auth)
	if err != nil {
		return nil, err
	}
	doc["auth"] = auth
	return json.Marshal(doc)
}

func proofFailure(detail string) error {
	return &Refused{Code: "UNAUTHENTICATED", Detail: detail}
}

// prove uses canonical client.py's ssh-keygen -Y sign, never custom crypto.
// Its input is THIS connection's hello, and no signature or key is cached.
// Diagnostics never include key contents, signer stderr, or challenge bytes.
func prove(identity string, ack map[string]any, timeout time.Duration) (*socketProof, error) {
	domain, domainOK := ack["domain_id"].(string)
	challenge, challengeOK := ack["challenge"].(string)
	if !domainOK || domain == "" || strings.ContainsRune(domain, '\x00') ||
		!challengeOK || challenge == "" || strings.ContainsRune(challenge, '\x00') {
		return nil, proofFailure("local key proof needs domain_id and challenge in hello")
	}
	if identity == "" || strings.HasPrefix(identity, "-") || strings.ContainsRune(identity, '\x00') {
		return nil, proofFailure("local identity path is invalid")
	}
	public, err := readRegularBounded(identity+".pub", maxPubKeyBytes)
	if err != nil {
		return nil, proofFailure("local identity public key is unreadable")
	}
	fields := strings.Fields(string(public))
	if len(fields) < 2 {
		return nil, proofFailure("local identity public key is malformed")
	}
	publicKey := strings.Join(fields[:2], " ")
	if strings.ContainsRune(publicKey, '\x00') {
		return nil, proofFailure("local identity public key is malformed")
	}
	// Do not let ssh-keygen satisfy an unreadable private identity through an
	// inherited agent, ask for a different credential interactively, or block
	// forever on a FIFO before the signer timeout even starts.
	key, err := os.OpenFile(identity, os.O_RDONLY|syscall.O_NONBLOCK, 0)
	if err != nil {
		return nil, proofFailure("local identity private key is unreadable")
	}
	st, err := key.Stat()
	key.Close()
	if err != nil || !st.Mode().IsRegular() {
		return nil, proofFailure("local identity private key is unreadable")
	}
	if timeout <= 0 {
		timeout = callTimeout
	}
	ctx, cancel := context.WithTimeout(context.Background(), timeout)
	defer cancel()
	cmd := exec.CommandContext(ctx, "ssh-keygen", "-q", "-Y", "sign", "-f", identity, "-n", proofNamespace)
	cmd.Stdin = strings.NewReader(domain + "\x00" + challenge + "\x00" + publicKey)
	cmd.Env = askingNobody()
	cmd.SysProcAttr = &syscall.SysProcAttr{Setsid: true}
	cmd.WaitDelay = 2 * time.Second
	signature, err := cmd.Output()
	if err != nil || strings.TrimSpace(string(signature)) == "" {
		return nil, proofFailure("ssh-keygen -Y sign failed for local identity")
	}
	return &socketProof{PublicKey: publicKey, Signature: string(signature)}, nil
}

// askingNobody is this program's environment for an ssh program that holds its key in a file: it reaches no agent and opens
// no window for a passphrase.
func askingNobody() []string {
	var kept []string
	for _, env := range os.Environ() {
		if !strings.HasPrefix(env, "SSH_AUTH_SOCK=") && !strings.HasPrefix(env, "SSH_ASKPASS=") &&
			!strings.HasPrefix(env, "SSH_ASKPASS_REQUIRE=") && !strings.HasPrefix(env, "DISPLAY=") {
			kept = append(kept, env)
		}
	}
	return append(kept, "SSH_ASKPASS_REQUIRE=never")
}
