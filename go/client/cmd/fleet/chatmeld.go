// `fleet chat meld`: fleetd answers with lines and with the rows this seat owes, and each row is signed here and goes through chat.post
// like any other. A row holding a meld's outcome on a commit is also said to fleetd's agreement record from here, because only this process
// has the seat's checkout to name the tree and the seat's key to say it.
package main

import (
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"io"
	"os"
	"os/exec"
	"path/filepath"
	"slices"
	"strings"
	"time"

	"github.com/akapug/fleet/client/internal/fabd"
	"github.com/akapug/fleet/client/internal/proto"
	"github.com/akapug/fleet/client/internal/seatkey"
)

type chatRow struct {
	Row     map[string]any `json:"row"`
	Room    string         `json:"room"`
	SignHex string         `json:"sign_hex"`
	Block   *chatBlock     `json:"block"` // the block this row owes fleetd's agreement record, heard before the row posts
}

type chatBlock struct {
	Room   string `json:"room"`
	Tip    string `json:"tip"`
	Block  string `json:"block"`
	Author bool   `json:"author"`
	Key    string `json:"key"`
	Agree  string `json:"agree"` // the one closing recipe for this room and tip, which a refusal names
	// Unheard is fleetd's one line for a block its record has not heard (meld.json not_heard): the client prints it, never its own.
	Unheard string `json:"unheard"`
}

// chatCommitRow signs one row fleetd built and commits it. It exits on anything but a written row: rows after it would read out of order.
func chatCommitRow(t chatTransport, row chatRow, patch ...json.RawMessage) {
	scope, _ := chatResolveFabScope(chatFabScope{})
	chatCommitRowFor(t, row, scope, patch...)
}

func chatCommitRowFor(t chatTransport, row chatRow, scope chatFabScope, patch ...json.RawMessage) {
	key, err := seatkey.Load(chatKeyPath(t.keyFile))
	if err != nil {
		chatNotStored(err.Error(), 2)
	}
	body, err := hex.DecodeString(row.SignHex)
	if err != nil {
		chatNotStored("fleetd answered row bytes that are not hex", 2)
	}
	sig, err := key.SignRow(body)
	if err != nil {
		chatNotStored(err.Error(), 2)
	}
	commit := map[string]any{"row": row.Row, "room": row.Room, "sig": sig, "meld": true}
	resp, err := chatRetry(t.sock, t.keyFile, t.callTimeout(t.sock, "chat.post"), chatPatience, proto.Request{Op: "chat.post", Fields: commit})
	if err != nil {
		fmt.Fprintf(os.Stderr, "fleetc: row %v: outcome UNKNOWN (not posted, not rejected): %v — read back before retrying\n", row.Row["id"], err)
		os.Exit(2)
	}
	if !resp.OK {
		chatNotStored(resp.Text(), 2)
	}
	var data chatPosted
	if err := json.Unmarshal(resp.Data, &data); err != nil {
		fmt.Fprintln(os.Stderr, "fleetc: chat.post answer:", err)
		os.Exit(2)
	}
	chatPrint(data.chatAnswer)
	if data.refused() {
		chatNotStored(chatRefusedNote(data.Notes), data.RC)
	}
	if data.RC != 0 {
		os.Exit(data.RC)
	}
	if row.Block == nil { // a fleetd that names no block before the post: say it after, as before
		if !chatForwardBlockFor(t, data.Block, scope, patch...) && len(patch) != 0 {
			os.Exit(2)
		}
	}
}

// chatFabTarget is the fabd names this checkout works under: the same two the fab client binds with, and nothing at all when it has none.
func chatFabTarget() (project, repo string) {
	project, repo = os.Getenv("FABD_PROJECT"), os.Getenv("FABD_REPO")
	if root := os.Getenv("FABD_CLIENT_ROOT"); root != "" && (project == "" || repo == "") {
		if raw, err := os.ReadFile(filepath.Join(root, "fabd-client.json")); err == nil {
			var conf struct {
				Project string `json:"project"`
				Repo    string `json:"repo"`
			}
			if json.Unmarshal(raw, &conf) == nil {
				if project == "" {
					project = conf.Project
				}
				if repo == "" {
					repo = conf.Repo
				}
			}
		}
	}
	if repo == "" {
		repo = project
	}
	return project, repo
}

// chatFabScope names the fabd project/repo target for a meld agreement. When explicit is true, the caller
// passed --project and/or --fabd-repo on the CLI to bind a foreign repository's existing fab source receipt.
type chatFabScope struct {
	project  string
	repo     string
	explicit bool
}

func chatValidFabTargetName(s string) bool {
	if len(s) == 0 || len(s) > 64 {
		return false
	}
	isAlnum := func(b byte) bool {
		return (b >= 'a' && b <= 'z') || (b >= 'A' && b <= 'Z') || (b >= '0' && b <= '9')
	}
	if !isAlnum(s[0]) {
		return false
	}
	for i := 0; i < len(s); i++ {
		b := s[i]
		if !isAlnum(b) && b != '.' && b != '_' && b != '-' {
			return false
		}
	}
	return true
}

// chatMeldVerb returns the first meld subcommand word in args, skipping leading
// transport and common meld flags (--sock, --key-file, --timeout, --body-file,
// --seat, --room, --stdin). Returns "" if none precedes `--` or another flag.
func chatMeldVerb(args []string) string {
	for i := 0; i < len(args); i++ {
		switch args[i] {
		case "--":
			return ""
		case "--sock", "--key-file", "--timeout", "--body-file", "--seat", "--room":
			i++
			continue
		case "--stdin":
			continue
		}
		if strings.HasPrefix(args[i], "-") {
			return ""
		}
		return args[i]
	}
	return ""
}

// chatMeldTarget extracts explicit local foreign-repository target flags (--project, --fabd-repo)
// before any `--` literal separator, leaving all other words untouched. On `meld cases`, `--project`
// is a server-side filter flag rather than a foreign fab target binding, so it passes through
// untouched while `--fabd-repo` is still extracted (and refused).
func chatMeldTarget(args []string) ([]string, chatFabScope, error) {
	keepProject := chatMeldVerb(args) == "cases"
	kept := make([]string, 0, len(args))
	var scope chatFabScope
	var sawProject, sawRepo bool
	for i := 0; i < len(args); i++ {
		word := args[i]
		if word == "--" {
			kept = append(kept, args[i:]...)
			break
		}
		var flagName, val string
		switch {
		case !keepProject && word == "--project":
			if i+1 >= len(args) {
				return nil, chatFabScope{}, fmt.Errorf("--project wants a project name")
			}
			i++
			flagName, val = "--project", args[i]
		case !keepProject && strings.HasPrefix(word, "--project="):
			flagName, val = "--project", strings.TrimPrefix(word, "--project=")
		case keepProject && word == "--project":
			kept = append(kept, word)
			if i+1 < len(args) && !strings.HasPrefix(args[i+1], "-") {
				i++
				kept = append(kept, args[i])
			}
			continue
		case word == "--fabd-repo":
			if i+1 >= len(args) {
				return nil, chatFabScope{}, fmt.Errorf("--fabd-repo wants a repository name")
			}
			i++
			flagName, val = "--fabd-repo", args[i]
		case strings.HasPrefix(word, "--fabd-repo="):
			flagName, val = "--fabd-repo", strings.TrimPrefix(word, "--fabd-repo=")
		default:
			kept = append(kept, word)
			continue
		}
		if !chatValidFabTargetName(val) {
			return nil, chatFabScope{}, fmt.Errorf("%s must name a valid fabd target, got %q", flagName, val)
		}
		if flagName == "--project" {
			if sawProject {
				return nil, chatFabScope{}, fmt.Errorf("--project may be given at most once")
			}
			sawProject = true
			scope.project = val
		} else {
			if sawRepo {
				return nil, chatFabScope{}, fmt.Errorf("--fabd-repo may be given at most once")
			}
			sawRepo = true
			scope.repo = val
		}
		scope.explicit = true
	}
	return kept, scope, nil
}

// chatResolveFabScope resolves an optional explicit target using Fab's project/repository semantics:
// --project P alone defaults repo to P (never leaking ambient FABD_REPO from another project);
// --fabd-repo R alone inherits ambient project and refuses if none is bound.
func chatResolveFabScope(scope chatFabScope) (chatFabScope, error) {
	if !scope.explicit {
		p, r := chatFabTarget()
		return chatFabScope{project: p, repo: r}, nil
	}
	if scope.project != "" {
		if scope.repo == "" {
			scope.repo = scope.project
		}
		return scope, nil
	}
	p, _ := chatFabTarget()
	if p == "" {
		return chatFabScope{}, fmt.Errorf("--fabd-repo requires --project (or FABD_PROJECT / FABD_CLIENT_ROOT)")
	}
	scope.project = p
	return scope, nil
}

// chatForwardBlock tells fleetd's agreement record what an already posted row said, for a fleetd that names no block before the post.
// A block that doesn't reach fleetd is named on stderr, and the land door refuses for want of the record.
func chatForwardBlock(t chatTransport, block *chatBlock, patch ...json.RawMessage) bool {
	scope, _ := chatResolveFabScope(chatFabScope{})
	return chatForwardBlockFor(t, block, scope, patch...)
}

func chatForwardBlockFor(t chatTransport, block *chatBlock, scope chatFabScope, patch ...json.RawMessage) bool {
	if block == nil {
		if len(patch) != 0 {
			fmt.Fprintln(os.Stderr, "fleet chat: explicit patch consent needs an outcome block on a commit")
			return false
		}
		return true
	}
	if err := chatHearBlockFor(t, block, scope, patch...); err != nil {
		fmt.Fprintln(os.Stderr, "fleet chat:", err)
		return false
	}
	return true
}

// chatHearBlock has fleetd's agreement record hear one block, carrying only the caller's explicit patch consent.
// It runs before the block's row posts when fleetd supplies that block: a refusal closes nothing.
func chatHearBlock(t chatTransport, block *chatBlock, patch ...json.RawMessage) error {
	scope, _ := chatResolveFabScope(chatFabScope{})
	return chatHearBlockFor(t, block, scope, patch...)
}

func chatHearBlockFor(t chatTransport, block *chatBlock, scope chatFabScope, patch ...json.RawMessage) error {
	tree, err := chatTipTreeFor(block.Tip, scope)
	if err != nil {
		return err
	}
	fields, err := chatBlockFields(block, tree, scope.project, scope.repo, patch...)
	if err != nil {
		return err
	}
	resp, err := chatRetry(t.sock, t.keyFile, t.callTimeout(t.sock, "meld.block"), chatPatience, proto.Request{Op: "meld.block", Fields: fields})
	if err != nil {
		return fmt.Errorf("the block did not reach fleetd: %v", err)
	}
	if !resp.OK {
		return fmt.Errorf("fleetd refused this block: %s", resp.Text())
	}
	return nil
}

// chatTipTreeFor resolves tip's tree. When scope.explicit is true, it checks fabd's existing source
// receipt for scope.project/scope.repo directly (never uploading and never bypassing a missing fab source).
func chatTipTreeFor(tip string, scope chatFabScope) (string, error) {
	if !scope.explicit {
		return chatTipTree(tip, scope.project, scope.repo)
	}
	b, err := fabd.Bind("")
	if err != nil {
		return "", fmt.Errorf("fabd could not be asked for %s/%s (%v), so fleetd can't hear this block", scope.project, scope.repo, err)
	}
	tree, err := fabd.HeldTree(b, scope.project, scope.repo, tip)
	if err != nil {
		return "", fmt.Errorf("fabd's copy of %s/%s could not be read (%v), so fleetd can't hear this block", scope.project, scope.repo, err)
	}
	if tree == "" {
		return "", fmt.Errorf("fabd's copy of %s/%s doesn't hold %s (`fab test --repo DIR --ref BRANCH` ships it), "+
			"so fleetd can't hear this block", scope.project, scope.repo, tip)
	}
	return tree, nil
}

// chatTipTree names tip's tree from the checkout the line runs in, else from the copy fabd holds for this client's project and repo
// (the one the land reads), so an author whose commit was tested or shipped from another folder needn't cd into it first
// (naive r9 task 12). Neither holding it is the one error, and it says where it looked.
func chatTipTree(tip, project, repo string) (string, error) {
	if tree, err := exec.Command("git", "rev-parse", "--verify", "-q", tip+"^{tree}").Output(); err == nil {
		return strings.TrimSpace(string(tree)), nil
	}
	cwd, _ := os.Getwd()
	here := fmt.Sprintf("the folder this ran in (%s) has no commit %s", cwd, tip)
	if project == "" {
		return "", fmt.Errorf("%s and no fab project is bound to ask fabd, so fleetd can't hear this block", here)
	}
	b, err := fabd.Bind("")
	if err != nil {
		return "", fmt.Errorf("%s, and fabd could not be asked (%v), so fleetd can't hear this block", here, err)
	}
	tree, err := fabd.HeldTree(b, project, repo, tip)
	if err != nil {
		return "", fmt.Errorf("%s, and fabd's copy of %s/%s could not be read (%v), so fleetd can't hear this block", here, project, repo, err)
	}
	if tree == "" {
		return "", fmt.Errorf("%s, and fabd's copy of %s/%s doesn't hold it either (`fab test --repo DIR --ref BRANCH` ships it), "+
			"so fleetd can't hear this block", here, project, repo)
	}
	return tree, nil
}

func chatBlockFields(block *chatBlock, tree, project, repo string, patch ...json.RawMessage) (map[string]any, error) {
	fields := map[string]any{"room": block.Room, "tree": tree, "block": block.Block, "author": block.Author, "key": block.Key}
	if project != "" {
		fields["project"], fields["repo"] = project, repo
	}
	if len(patch) != 0 {
		if project == "" || repo == "" {
			return nil, fmt.Errorf("patch consent requires explicit FABD_PROJECT and FABD_REPO (or FABD_CLIENT_ROOT)")
		}
		// Only an explicit local flag carries /2 consent. Never upgrade a normal
		// block from room history or metadata returned by fleetd.
		fields["agreement_v"], fields["patch"] = 2, patch[0]
		// A v2 affirmation of an existing row is a distinct idempotent operation.
		digest := sha256.Sum256(append([]byte(block.Key+"\x00"), patch[0]...))
		fields["key"] = fmt.Sprintf("block-patch:%x", digest)
	}
	return fields, nil
}

// chatHearFirst has fleetd hear every block a meld line owes before any of its rows post. On a failure nothing posts, the seat's side
// stays open to run again, and the line exits 2 naming the one recipe (naive r5 task 12: it closed the side and exited 0).
func chatHearFirst(t chatTransport, rows []chatRow, patch ...json.RawMessage) int {
	scope, _ := chatResolveFabScope(chatFabScope{})
	return chatHearFirstFor(t, rows, scope, patch...)
}

func chatHearFirstFor(t chatTransport, rows []chatRow, scope chatFabScope, patch ...json.RawMessage) int {
	for _, row := range rows {
		if row.Block == nil {
			continue
		}
		if err := chatHearBlockFor(t, row.Block, scope, patch...); err != nil {
			if row.Block.Unheard != "" {
				fmt.Fprintf(os.Stderr, "fleet chat: %v\n%s\n", err, row.Block.Unheard)
				return 2
			}
			fmt.Fprintf(os.Stderr, "fleet chat: MELD-NOT-HEARD room=%s: %v; nothing was posted and your side stays open. "+
				"Run the one recipe from a checkout that has %s, or ship it with `fab test --repo DIR --ref BRANCH` first (the reviewer drops --author): %s\n", row.Block.Room, err, row.Block.Tip, row.Block.Agree)
			return 2
		}
	}
	return 0
}

// chatMeldTakeBody takes the body's own flags off a line whose options ended at its first word.
func chatMeldTakeBody(t *chatTransport) {
	var kept []string
	for i := 0; i < len(t.rest); i++ {
		word := t.rest[i]
		switch {
		case word == "--":
			kept = append(kept, t.rest[i:]...)
			t.rest = kept
			return
		case word == "--stdin":
			t.stdin = true
		case word == "--body-file" && i+1 < len(t.rest):
			i++
			t.bodyFile = t.rest[i]
		default:
			kept = append(kept, word)
		}
	}
	t.rest = kept
}

func chatMeldDashBody(t *chatTransport) {
	says := len(t.rest) > 0 && (t.rest[0] == "say" || chatMeldStandingSays(t.rest))
	if !says {
		return
	}
	start := 0
	skip := 2
	if slices.Contains(t.rest, "--room") {
		skip = 1
	}
	if chatMeldStandingSays(t.rest) {
		start = slices.Index(t.rest, "--say") + 1
		skip = 0
	}
	var text []string
	var at []int
	counted := 0
	for i := start; i < len(t.rest); i++ {
		word := t.rest[i]
		switch word {
		case "--marker", "--seat", "--room", "--class", "--hold-class", "--project", "--fabd-repo":
			if i+1 < len(t.rest) {
				i++
			}
			continue
		case "--":
			continue
		}
		if counted < skip {
			counted++
			continue
		}
		text = append(text, word)
		at = append(at, i)
	}
	if len(text) != 1 || text[0] != "-" {
		return
	}
	// The room is a word of the line, so the dash is not the whole line: chatStdinBody reads a line whose only word
	// is the dash. Cut the dash out, read the pipe for it, and put the body back where the dash was.
	keep := append([]string{}, t.rest[:at[0]]...)
	tail := append([]string{}, t.rest[at[0]+1:]...)
	t.rest = []string{"-"}
	chatStdinBody(t, "say")
	body := t.rest
	t.rest = append(append(keep, body...), tail...)
}

// chatMeldStandingSays is `standing PEER ... --say`: a say into the pair's room, whose text is on the line after --say or on stdin.
func chatMeldStandingSays(rest []string) bool {
	return len(rest) > 0 && rest[0] == "standing" && slices.Contains(rest, "--say")
}

// chatMeldNoText says a `say` line ends before its text: then the text is on stdin. `standing ... --say` ends before
// its text when nothing follows --say.
func chatMeldNoText(rest []string) bool {
	if chatMeldStandingSays(rest) {
		return slices.Index(rest, "--say") == len(rest)-1
	}
	skip := 2
	if slices.Contains(rest, "--room") {
		skip = 1
	}
	words := 0
	for i := 0; i < len(rest); i++ {
		switch rest[i] {
		case "--marker", "--seat", "--room":
			if i+1 < len(rest) {
				i++
			}
			continue
		case "--":
			continue
		}
		words++
	}
	return words <= skip
}

// chatMeldPatch reads a backend-produced patch object as data, without Git
// computation or implicit consent from an earlier speaker. Keep the JSON bytes
// intact so fleetd's duplicate-field check sees the original object.
func chatMeldPatch(args []string) ([]string, json.RawMessage, error) {
	var kept []string
	var patch json.RawMessage
	for i := 0; i < len(args); i++ {
		if args[i] == "--" {
			kept = append(kept, args[i:]...)
			break
		}
		if args[i] != "--patch-metadata" {
			kept = append(kept, args[i])
			continue
		}
		if patch != nil || i+1 == len(args) {
			return nil, nil, fmt.Errorf("--patch-metadata requires exactly one JSON file")
		}
		i++
		file, err := os.Open(args[i])
		if err != nil {
			return nil, nil, err
		}
		raw, err := io.ReadAll(io.LimitReader(file, proto.MaxFrameBytes+1))
		file.Close()
		if err != nil {
			return nil, nil, err
		}
		text := strings.TrimSpace(string(raw))
		if len(raw) > proto.MaxFrameBytes || !json.Valid(raw) || !strings.HasPrefix(text, "{") {
			return nil, nil, fmt.Errorf("--patch-metadata must contain one bounded JSON patch object")
		}
		patch = json.RawMessage(raw)
	}
	return kept, patch, nil
}

func runChatMeld(args []string) {
	args, patch, err := chatMeldPatch(args)
	if err != nil {
		fmt.Fprintln(os.Stderr, "fleet chat:", err)
		os.Exit(2)
	}
	args, target, err := chatMeldTarget(args)
	if err != nil {
		fmt.Fprintln(os.Stderr, "fleet chat:", err)
		os.Exit(2)
	}
	t := chatScan(args, map[string]bool{"--seat": true, "--room": true}, false)
	if patch != nil && (len(t.rest) == 0 || (t.rest[0] != "agree" && t.rest[0] != "say")) {
		fmt.Fprintln(os.Stderr, "fleet chat: --patch-metadata is explicit /2 consent on meld agree or say only")
		os.Exit(2)
	}
	if target.explicit && (len(t.rest) == 0 || (t.rest[0] != "agree" && t.rest[0] != "say")) {
		fmt.Fprintln(os.Stderr, "fleet chat: --project/--fabd-repo is explicit foreign target binding on meld agree or say only")
		os.Exit(2)
	}
	resolved, err := chatResolveFabScope(target)
	if err != nil {
		fmt.Fprintln(os.Stderr, "fleet chat:", err)
		os.Exit(2)
	}
	chatMeldTakeBody(&t)
	chatMeldDashBody(&t)
	fields := map[string]any{"via": "meld", "args": t.rest, "client": chatClientFacts()}
	if session := chatSession(); session != "" {
		fields["session"] = session
	}
	if len(t.rest) > 0 && t.rest[0] == "rapid" && (t.stdin || t.bodyFile != "") {
		// A rapid line comes from stdin or a file only when asked: with no text the call just listens, and must never block on a tty.
		if body, given := chatBodyOrExit(t, "post"); given {
			fields["body"] = body
		}
	}
	if len(t.rest) > 0 && (t.rest[0] == "say" || chatMeldStandingSays(t.rest)) {
		probe := chatTransport{bodyFile: t.bodyFile, stdin: t.stdin}
		if !chatMeldNoText(t.rest) {
			probe.rest = []string{"text", "on", "the", "line"}
		}
		if body, given := chatBodyOrExit(probe, "post"); given {
			fields["body"] = body
		}
	}
	chatMeasureShas(fields, t.rest)
	chatMeasureStale(fields, t.rest)
	if patch != nil {
		os.Exit(chatMeldCallWithScope(t, fields, resolved, patch))
	}
	os.Exit(chatMeldCallWithScope(t, fields, resolved))
}

func chatMeldCall(t chatTransport, fields map[string]any, patch ...json.RawMessage) int {
	words, _ := fields["args"].([]string)
	kept, target, err := chatMeldTarget(words)
	if err != nil {
		fmt.Fprintln(os.Stderr, "fleet chat:", err)
		return 2
	}
	if target.explicit && (len(kept) == 0 || (kept[0] != "agree" && kept[0] != "say")) {
		fmt.Fprintln(os.Stderr, "fleet chat: --project/--fabd-repo is explicit foreign target binding on meld agree or say only")
		return 2
	}
	resolved, err := chatResolveFabScope(target)
	if err != nil {
		fmt.Fprintln(os.Stderr, "fleet chat:", err)
		return 2
	}
	if target.explicit {
		copied := make(map[string]any, len(fields))
		for k, v := range fields {
			copied[k] = v
		}
		copied["args"] = kept
		fields = copied
	}
	return chatMeldCallWithScope(t, fields, resolved, patch...)
}

func chatMeldCallWithScope(t chatTransport, fields map[string]any, scope chatFabScope, patch ...json.RawMessage) int {
	words, _ := fields["args"].([]string)
	says := len(words) > 0 && (words[0] == "say" || chatMeldStandingSays(words))
	resp, err := chatRetry(t.sock, t.keyFile, t.callTimeout(t.sock, "chat.meld"), chatPatience, proto.Request{Op: "chat.meld", Fields: fields})
	if err != nil {
		if says {
			chatNotStored("nothing was sent: "+err.Error(), 2)
		}
		fmt.Fprintln(os.Stderr, "fleetc: nothing was sent:", err)
		return 2
	}
	if !resp.OK {
		if says {
			chatNotStored(resp.Text(), 2)
		}
		fmt.Fprintln(os.Stderr, "fleetc:", resp.Text())
		return 2
	}
	var data struct {
		chatAnswer
		Posts     []chatRow `json:"posts"`
		RecvAfter *struct {
			Room string `json:"room"`
		} `json:"recv_after"`
		RapidWait *chatRapidWait `json:"rapid_wait"`
	}
	if err := json.Unmarshal(resp.Data, &data); err != nil {
		fmt.Fprintln(os.Stderr, "fleetc: chat.meld answer:", err)
		return 2
	}
	if args, _ := fields["args"].([]string); len(args) > 0 && args[0] == "contests" && slices.Contains(args, "--json") {
		// Preserve the server's typed projection verbatim: aggregate Nil/null is UNKNOWN,
		// never a zero or something whose format the CLI re-infers. Raw transport is the read.
		out, err := json.MarshalIndent(json.RawMessage(resp.Data), "", "  ")
		if err != nil {
			fmt.Fprintln(os.Stderr, "fleetc: contests answer:", err)
			return 2
		}
		fmt.Fprintln(os.Stdout, string(out))
		return data.RC
	}
	if says && len(data.Posts) == 0 && data.RC != 0 { // a say refused before it built a row: nothing is stored
		chatPrint(data.chatAnswer)
		chatNotStored(chatRefusedNote(data.Notes), data.RC)
	}
	if rc := chatHearFirstFor(t, data.Posts, scope, patch...); rc != 0 {
		return rc
	}
	postPatch := patch
	for _, row := range data.Posts {
		if row.Block != nil {
			// All outcome blocks were heard with consent above. An auto-join or
			// other plain row needs none; only an old server needs post forwarding.
			postPatch = nil
			break
		}
	}
	for _, row := range data.Posts {
		chatCommitRowFor(t, row, scope, postPatch...)
	}
	// Asked before the first line prints, while a `head` is still there to be seen, and only when a row was shown.
	cut := ""
	if len(data.Receipts) > 0 {
		cut = chatFiltered()
	}
	data.Lines, data.Notes = chatFillCheckoutFor(data.Lines, scope), chatFillCheckoutFor(data.Notes, scope)
	chatPrint(data.chatAnswer)
	chatMeldDeliver(t, data.Receipts, cut)
	if data.RC == 0 && data.RapidWait != nil {
		return chatRapidHold(t, *data.RapidWait, fields["client"])
	}
	if data.RC == 0 && data.RecvAfter != nil {
		fields["args"], fields["body"] = []string{"recv", data.RecvAfter.Room}, nil
		return chatMeldCall(t, fields)
	}
	return data.RC
}

// chatRapidWait is the wait a `meld rapid` call makes once its rows are in: fleetd holds it until the next line from another party,
// the rapid meld's end, or the hold (parts/rapid.py). One call, held by the server: nothing here sleeps or polls.
type chatRapidWait struct {
	Room   string `json:"room"`
	HoldMs int    `json:"hold_ms"`
}

// chatRapidHold asks fleetd for the lines this caller has not read, holding up to HoldMs, and prints them. The client's own timeout
// is the hold and a margin, so fleetd always answers first (its handler deadline is 175 s; a harness moves a call to the background
// at 180).
func chatRapidHold(t chatTransport, w chatRapidWait, client any) int {
	fields := map[string]any{"room": w.Room, "hold_ms": w.HoldMs, "client": client}
	if session := chatSession(); session != "" {
		fields["session"] = session
	}
	resp, err := callOp(t.sock, t.keyFile, time.Duration(w.HoldMs)*time.Millisecond+10*time.Second, proto.Request{Op: "chat.rapid_wait", Fields: fields})
	if err != nil {
		fmt.Fprintln(os.Stderr, "fleetc: the line is posted; the wait did not answer:", err)
		return 2
	}
	if !resp.OK {
		fmt.Fprintln(os.Stderr, "fleetc: the line is posted; the wait refused:", resp.Text())
		return 2
	}
	var data chatAnswer
	if err := json.Unmarshal(resp.Data, &data); err != nil {
		fmt.Fprintln(os.Stderr, "fleetc: chat.rapid_wait answer:", err)
		return 2
	}
	chatPrint(data)
	return data.RC
}

// chatMeldDeliver hands back what a meld call showed, as a read's client does: the rows it printed cross the seat's one delivery cursor,
// so `chat pending`, the inbox and the wake count a meld read once. A lost call leaves them owed; a call with no session delivers nothing.
func chatMeldDeliver(t chatTransport, receipts []json.RawMessage, cut string) {
	session := chatSession()
	if session == "" {
		return
	}
	for _, raw := range receipts {
		var held map[string]any
		if err := json.Unmarshal(raw, &held); err != nil {
			continue
		}
		held["session"] = session
		if cut != "" {
			held["cut"] = cut
		}
		for _, note := range chatDelivered(t.sock, t.keyFile, t.timeoutMs, held) {
			fmt.Fprintln(os.Stderr, note)
		}
	}
}

// chatCheckoutStep is the placeholder meld.json's land steps carry where only this process knows the answer: the checkout the caller
// runs in. fleetd may not see the caller's folders at all (a try copy's fleetd runs in a namespace of its own).
const chatCheckoutStep = "--repo <checkout> --tip "

// chatFillCheckout puts the caller's own checkout into each land step fleetd printed with the placeholder: the checkout this folder is
// in, when it holds the tip; else no --repo at all, when fabd holds the tip (a land of a held tip ships nothing); else the line stays
// as fleetd said it (naive r11 #2: `fab land --repo <checkout>` sent a newcomer to work out which folder).
func chatFillCheckout(lines []string) []string {
	scope, _ := chatResolveFabScope(chatFabScope{})
	return chatFillCheckoutFor(lines, scope)
}

func chatFillCheckoutFor(lines []string, scope chatFabScope) []string {
	for i, line := range lines {
		at := strings.Index(line, chatCheckoutStep)
		if at < 0 || len(line) < at+len(chatCheckoutStep)+40 {
			continue
		}
		tip := line[at+len(chatCheckoutStep) : at+len(chatCheckoutStep)+40]
		if strings.Trim(tip, "0123456789abcdef") != "" {
			continue
		}
		with := ""
		if scope.explicit {
			if chatFabdHoldsTarget(tip, scope.project, scope.repo) {
				with = "--tip "
			}
		} else if top, err := exec.Command("git", "rev-parse", "--show-toplevel").Output(); err == nil &&
			exec.Command("git", "cat-file", "-e", tip+"^{commit}").Run() == nil {
			with = "--repo " + chatShellWord(strings.TrimSpace(string(top))) + " --tip "
		} else if chatFabdHoldsTarget(tip, scope.project, scope.repo) {
			with = "--tip "
		}
		if with != "" {
			lines[i] = line[:at] + with + line[at+len(chatCheckoutStep):]
		}
	}
	return lines
}

// chatFabdHolds says whether fabd's copy for this client's project and repo holds tip; any failed read is no.
func chatFabdHolds(tip string) bool {
	project, repo := chatFabTarget()
	return chatFabdHoldsTarget(tip, project, repo)
}

func chatFabdHoldsTarget(tip, project, repo string) bool {
	if project == "" {
		return false
	}
	b, err := fabd.Bind("")
	if err != nil {
		return false
	}
	tree, err := fabd.HeldTree(b, project, repo, tip)
	return err == nil && tree != ""
}

// chatShellWord is word as a shell reads it back: bare when it holds only plain path characters, else single-quoted.
func chatShellWord(word string) string {
	if word != "" && strings.Trim(word, "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789/._-+@:,=") == "" {
		return word
	}
	return "'" + strings.ReplaceAll(word, "'", `'\''`) + "'"
}
