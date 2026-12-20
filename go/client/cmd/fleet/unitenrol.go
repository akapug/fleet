package main


import (
	"encoding/json"
	"errors"
	"flag"
	"fmt"
	"os"
	"path/filepath"
	"regexp"
	"strconv"
	"strings"
	"syscall"
	"time"

	"github.com/akapug/fleet/client/internal/envhome"
	"github.com/akapug/fleet/client/internal/proto"
	"github.com/akapug/fleet/client/internal/seatkey"
)

const (
	unitEnrolKind = "human"
	unitGrantsKey = "units.grants"
	unitKeyDir = "unit-keys"
	unitHalfDir = "unit-halves"
)

// unitIdentitiesPath is unitkey.go's own file, from its own constant: the reader and this writer cannot drift.
func unitIdentitiesPath(global string) string { return filepath.Join(global, unitIdentities) }

var unitLabel = regexp.MustCompile(`^[A-Za-z0-9][A-Za-z0-9._:@-]{0,127}$`)

var unitNever = []string{"meld.block", "seats.manage", "settings.set", "settings.scoped_set", "settings.revert", "identity.add",
	"identity.revoke", "identity.bind", "identity.rename", "chat.read_any_lane", "history.rewind"}

// validUnitName is unitOf's own rule (unitkey.go): a leaf systemd .service name, the only shape the reader ever looks up. It is
// also a file name under unit-keys, so anything with a path separator, a NUL or another suffix is refused, never joined.
func validUnitName(unit string) bool {
	return !strings.ContainsAny(unit, "/\x00") && strings.HasSuffix(unit, ".service") && unit != ".service"
}

func unitKeyPublic(path string) (string, error) {
	info, err := os.Lstat(path)
	if err != nil {
		return "", err
	}
	if !info.Mode().IsRegular() {
		return "", fmt.Errorf("%s is not a regular file (a symlink or a special file): a unit's key is the file itself", path)
	}
	raw, err := os.ReadFile(path)
	if err != nil {
		return "", err
	}
	var doc struct {
		SeedHex string `json:"seed_hex"`
	}
	if err := json.Unmarshal(raw, &doc); err != nil {
		return "", fmt.Errorf("%s is not a key file", filepath.Base(path))
	}
	if doc.SeedHex == "" {
		return "", fmt.Errorf("%s holds only the public half of a revoked identity, kept so its rows still verify: "+
			"re-enrol under a new --name, or restore it first (mv %s.revoked %s)", filepath.Base(path), path, path)
	}
	key, err := seatkey.Load(path)
	if err != nil {
		return "", err
	}
	if !isLowerHex64(key.Public) {
		return "", fmt.Errorf("%s names no 64-hex public key", filepath.Base(path))
	}
	return key.Public, nil
}

// addRefused says identity.add answered a refusal the front decided: nothing was recorded, so a key minted for it is
// removed. A transport error and an answer whose outcome is unknown (handler_deadline, backend_outcome_unknown, as
// formatOpRefusal reads them) are not refusals: the front may hold the key, so it is kept for a rerun to reuse.
func addRefused(resp proto.Response, err error) bool {
	return err == nil && !resp.OK && resp.Error != "handler_deadline" && resp.Error != "backend_outcome_unknown"
}

// placeMinted moves a key minted beside its place into it: a hard link, which never lands over a key that appeared
// meanwhile (EEXIST), then the minting name goes. placed says the key is in its place, which stays true when only the
// minting name could not be removed afterwards.
func placeMinted(minting, keyPath string) (placed bool, err error) {
	if err := os.Link(minting, keyPath); err != nil {
		return false, err
	}
	return true, os.Remove(minting)
}

// discardMinted removes a key minted for an add the front refused, and the unit-keys directory this run made (rmdir: only
// when empty, never a key another enrolment put there meanwhile). It answers what it could not remove, naming the path,
// so a refusal never claims to have left nothing when it did.
func discardMinted(minting, keyDir string, madeDir bool) error {
	if err := os.Remove(minting); err != nil && !errors.Is(err, os.ErrNotExist) {
		return fmt.Errorf("the minted key at %s could not be removed (%v)", minting, err)
	}
	if madeDir {
		if err := os.Remove(keyDir); err != nil && !errors.Is(err, os.ErrNotExist) && !errors.Is(err, syscall.ENOTEMPTY) &&
			!errors.Is(err, syscall.EEXIST) {
			return fmt.Errorf("the unit-keys directory this run made at %s could not be removed (%v)", keyDir, err)
		}
	}
	return nil
}

// refusedOutcome is the line a refused identity.add ends on, after its minted key is discarded: "nothing minted or
// recorded" only when the discard left nothing; otherwise the path that needs reconciliation. The
// caller exits non-zero either way.
func refusedOutcome(refusal, minting, keyDir string, madeDir bool) string {
	if err := discardMinted(minting, keyDir, madeDir); err != nil {
		return refusal + "; " + err.Error() + ": nothing recorded, but it is left behind; reconcile before retrying"
	}
	return refusal + "; the minted key is removed: nothing minted or recorded"
}

// mintingPath is where a fresh key is minted, beside its place, until identity.add's answer decides it.
func mintingPath(keyDir, unit string, pid int) string {
	return filepath.Join(keyDir, fmt.Sprintf(".%s.json.%d.minting", unit, pid))
}

// mintingName matches mintingPath's file names and captures the unit and the minting run's pid.
var mintingName = regexp.MustCompile(`^\.(.+)\.json\.([0-9]{1,10})\.minting$`)

func pidRuns(pid int) bool {
	if pid <= 0 {
		return true // kill(0) and kill(-n) signal process groups: never a judgement about one writer
	}
	return !errors.Is(syscall.Kill(pid, 0), syscall.ESRCH)
}

// staleMinting runs before this process mints, so a staging name with our pid is from a previous run.
// A dead writer could have stopped on either side of the remote commit. Only a completed local link
// proves its staging name redundant. Never open either file or infer a refusal from a missing final file.
func staleMinting(keyDir string, apply bool) (stale, failed []string, err error) {
	// The directory itself, never through a symlink: unitKeyDirReady refuses one, and a sweep through it would remove
	// files somewhere this verb does not own.
	info, err := os.Lstat(keyDir)
	if errors.Is(err, os.ErrNotExist) {
		return nil, nil, nil
	}
	if err != nil {
		return nil, nil, err
	}
	if !info.IsDir() {
		return nil, nil, fmt.Errorf("not a directory (a symlink or a file)")
	}
	entries, err := os.ReadDir(keyDir)
	if err != nil {
		return nil, nil, err
	}
	for _, entry := range entries {
		found := mintingName.FindStringSubmatch(entry.Name())
		if found == nil {
			continue
		}
		pid, perr := strconv.Atoi(found[2])
		if perr != nil || (pid != os.Getpid() && pidRuns(pid)) {
			continue
		}
		path := filepath.Join(keyDir, entry.Name())
		stage, serr := os.Lstat(path)
		if errors.Is(serr, os.ErrNotExist) {
			continue // another sweep has already removed this name
		}
		final, ferr := os.Lstat(filepath.Join(keyDir, found[1]+".json"))
		if !validUnitName(found[1]) || serr != nil || ferr != nil || !stage.Mode().IsRegular() || !final.Mode().IsRegular() || !os.SameFile(stage, final) {
			failed = append(failed, path+" (placement unconfirmed; staging preserved)")
			continue
		}
		stale = append(stale, path)
		if !apply {
			continue
		}
		if rerr := os.Remove(path); rerr != nil && !errors.Is(rerr, os.ErrNotExist) {
			failed = append(failed, fmt.Sprintf("%s (%v)", path, rerr))
		}
	}
	return stale, failed, nil
}

func isLowerHex64(s string) bool {
	if len(s) != 64 {
		return false
	}
	for _, c := range s {
		if !(c >= '0' && c <= '9' || c >= 'a' && c <= 'f') {
			return false
		}
	}
	return true
}

// absent says path is not there, and refuses anything it cannot prove absent: an Lstat error other than ErrNotExist (a
// permission, an I/O fault) is never read as "no file", so it can't lead to a mint beside a key that is there.
func absent(path string) (bool, error) {
	_, err := os.Lstat(path)
	switch {
	case err == nil:
		return false, nil
	case errors.Is(err, os.ErrNotExist):
		return true, nil
	default:
		return false, err
	}
}

// unitKeyDirReady makes <global>/unit-keys 0700 when a fresh host has none, and refuses one that is a symlink or not a
// directory: a key is minted only into the directory this verb owns.
func unitKeyDirReady(dir string) error {
	if err := os.MkdirAll(dir, 0o700); err != nil {
		return err
	}
	info, err := os.Lstat(dir)
	if err != nil {
		return err
	}
	if !info.IsDir() {
		return fmt.Errorf("%s is not a directory (a symlink or a file): no key is minted through it", dir)
	}
	return nil
}

// readUnitIdentities is the units map, empty when the file is not there yet.
func readUnitIdentities(global string) (map[string]unitRecord, error) {
	raw, err := os.ReadFile(unitIdentitiesPath(global))
	if errors.Is(err, os.ErrNotExist) {
		return map[string]unitRecord{}, nil
	}
	if err != nil {
		return nil, err
	}
	var doc struct {
		Units map[string]unitRecord `json:"units"`
	}
	if err := json.Unmarshal(raw, &doc); err != nil {
		return nil, fmt.Errorf("%s is not JSON", unitIdentities)
	}
	if doc.Units == nil {
		doc.Units = map[string]unitRecord{}
	}
	return doc.Units, nil
}

func writeUnitIdentities(global string, units map[string]unitRecord) error {
	if err := os.MkdirAll(global, 0o700); err != nil {
		return err
	}
	body, err := json.MarshalIndent(struct {
		Units map[string]unitRecord `json:"units"`
	}{units}, "", " ")
	if err != nil {
		return err
	}
	path := unitIdentitiesPath(global)
	tmp := fmt.Sprintf("%s.%d.tmp", path, os.Getpid())
	fd, err := os.OpenFile(tmp, os.O_WRONLY|os.O_CREATE|os.O_EXCL, 0o600)
	if err != nil {
		return err
	}
	if _, err := fd.Write(append(body, '\n')); err == nil {
		err = fd.Sync()
	}
	if cerr := fd.Close(); err == nil {
		err = cerr
	}
	if err != nil {
		os.Remove(tmp)
		return err
	}
	return os.Rename(tmp, path)
}

func unitGrants(sockPath, keyFile string, timeoutMs int) ([]string, error) {
	timeout := time.Duration(opTimeoutMs(sockPath, "settings.get", timeoutMs)) * time.Millisecond
	resp, err := callOp(sockPath, keyFile, timeout, proto.Request{Op: "settings.get", Fields: map[string]any{"key": unitGrantsKey}})
	if err != nil {
		return nil, fmt.Errorf("%s is unreadable: %v", unitGrantsKey, err)
	}
	if !resp.OK {
		return nil, fmt.Errorf("%s is unreadable: %s", unitGrantsKey, resp.Text())
	}
	var answer struct {
		Value any `json:"value"`
	}
	if err := json.Unmarshal(resp.Data, &answer); err != nil {
		return nil, fmt.Errorf("%s is unreadable: settings.get answer: %v", unitGrantsKey, err)
	}
	items, ok := answer.Value.([]any)
	if !ok || len(items) == 0 {
		return nil, fmt.Errorf("%s isn't a non-empty list of fleetd capabilities: %v", unitGrantsKey, answer.Value)
	}
	seen := map[string]bool{}
	var out []string
	for _, item := range items {
		word, ok := item.(string)
		if !ok || word == "" || strings.ContainsAny(word, ", \t\n") {
			return nil, fmt.Errorf("%s isn't a non-empty list of fleetd capabilities: %v", unitGrantsKey, answer.Value)
		}
		if !seen[word] {
			seen[word] = true
			out = append(out, word)
		}
	}
	var wider []string
	for _, word := range out {
		for _, never := range unitNever {
			if word == never {
				wider = append(wider, word)
			}
		}
	}
	if len(wider) > 0 {
		return nil, fmt.Errorf("%s names %s, which a unit never holds: a unit did none of that on the old release",
			unitGrantsKey, strings.Join(wider, ", "))
	}
	return out, nil
}

// unitAttested is the name the front attests keyFile as, through the same session.whoami the chat facts use.
func unitAttested(sockPath string, timeoutMs int, keyFile string) (string, string) {
	// timeoutMs is the flag's value, -1 unless --timeout was given: the op's own deadline resolves it, as callAndPrint does.
	timeout := time.Duration(opTimeoutMs(sockPath, "session.whoami", timeoutMs)) * time.Millisecond
	resp, err := callOp(sockPath, keyFile, timeout, proto.Request{Op: "session.whoami", Fields: map[string]any{}})
	if err != nil {
		return "", err.Error()
	}
	if !resp.OK {
		return "", resp.Text()
	}
	var who struct {
		Name string `json:"name"`
	}
	if err := json.Unmarshal(resp.Data, &who); err != nil {
		return "", "session.whoami answer: " + err.Error()
	}
	return who.Name, ""
}

func runUnitEnrol(args []string) {
	fs := flag.NewFlagSet("unit-enrol", flag.ExitOnError)
	sockPath, timeoutMs, keyFile := domainFlags(fs)
	name := fs.String("name", "", "the name to enrol the unit under (default: the unit's own name)")
	apply := fs.Bool("apply", false, "mint the key and record it (without it, says what it would do)")
	unit := positionalArg(fs, args, "usage: fleet unit enrol <unit> [--name N] [--apply]")
	if *name == "" {
		*name = unit
	}
	fail := func(format string, a ...any) {
		fmt.Fprintf(os.Stderr, "fleet unit enrol: "+format+"\n", a...)
		os.Exit(2)
	}
	// Both words become file names (unit-keys/<unit>.json, unit-halves/<name>.json): refused before any path is built.
	if !validUnitName(unit) {
		fail("%q is not a systemd service unit's name (a leaf NAME.service, the name unitkey.go looks up); nothing written", unit)
	}
	if !unitLabel.MatchString(*name) {
		fail("--name %q is no plain name for an identity (%s); nothing written", *name, unitLabel)
	}
	global, err := envhome.GlobalDir()
	if err != nil {
		fail("%v", err)
	}
	keyDir := filepath.Join(global, unitKeyDir)
	keyPath := filepath.Join(keyDir, unit+".json")

	// A kept public half means this unit's key lives on another host. Minting one here would give the unit a second
	// identity, and its rows on the other host would stop verifying. Anything that can't be proved absent refuses too.
	kept := filepath.Join(global, unitHalfDir, *name+".json")
	if gone, err := absent(kept); err != nil {
		fail("%s can't be read (%v): nothing minted", kept, err)
	} else if !gone {
		fail("%s keeps a public half for %s: its key lives on another host, so no key is minted here; move the half aside first", kept, *name)
	}

	missing, err := absent(keyPath)
	if err != nil {
		fail("%s can't be read (%v): nothing minted", keyPath, err)
	}
	exists := !missing
	var public string
	if exists {
		if public, err = unitKeyPublic(keyPath); err != nil {
			fail("%v", err)
		}
	}
	grants, err := unitGrants(*sockPath, *keyFile, *timeoutMs)
	if err != nil {
		fail("%v; nothing minted or recorded", err)
	}
	// Stop before any new enrolment if an interrupted write still needs reconciliation.
	stale, failed, err := staleMinting(keyDir, *apply)
	if err != nil {
		fail("%s can't be read (%v): nothing minted", keyDir, err)
	}
	if len(failed) > 0 {
		fail("reconcile interrupted enrolment before retrying: %s; nothing minted", strings.Join(failed, ", "))
	}
	for _, path := range stale {
		if *apply {
			fmt.Printf("RECLAIMED %s: a redundant staging link\n", path)
		} else {
			fmt.Printf("WOULD RECLAIM %s: a redundant staging link\n", path)
		}
	}

	if !*apply {
		verb := "WOULD MINT a key for"
		if exists {
			verb = "WOULD USE its existing key for"
		}
		fmt.Printf("%s %s as %s: %s, identity.add kind %s with %s; writes nothing\n",
			verb, unit, *name, keyPath, unitEnrolKind, strings.Join(grants, ","))
		return
	}

	// A fresh key is minted beside its place and moves into it only once the front has taken it (step 1 and 2 above).
	minting, madeDir := "", false
	if !exists {
		if madeDir, err = absent(keyDir); err != nil {
			fail("%s can't be read (%v): nothing minted", keyDir, err)
		}
		if err := unitKeyDirReady(keyDir); err != nil {
			fail("%v", err)
		}
		minting = mintingPath(keyDir, unit, os.Getpid())
		if public, err = seatkey.Mint(minting); err != nil {
			fail("%v", err)
		}
	}

	// identity.add is the front's own door, the one `fleet identity add` calls. The key is the operation's idempotence
	// key: asking again after a lost reply is the same enrolment, not a second identity.
	req := proto.Request{Op: "identity.add", Fields: map[string]any{
		"kind": unitEnrolKind, "name": *name, "public_key": public, "capabilities": grants,
		"key": "unit:" + unit + ":" + public[:16],
	}}
	resp, err := callOp(*sockPath, *keyFile, time.Duration(opTimeoutMs(*sockPath, req.Op, *timeoutMs))*time.Millisecond, req)
	if minting != "" {
		if addRefused(resp, err) {
			fmt.Fprintln(os.Stderr, refusedOutcome(formatOpRefusal(req, resp), minting, keyDir, madeDir))
			os.Exit(2)
		}
		if placed, perr := placeMinted(minting, keyPath); perr != nil {
			if placed {
				fail("the key took its place at %s, but its minting name %s could not be removed (%v): nothing recorded; "+
					"a rerun reclaims the name and records the key", keyPath, minting, perr)
			}
			fail("the front took (or may have taken) the key minted at %s, but it can't take its place (%v): nothing recorded; "+
				"staging preserved; reconcile before retrying", minting, perr)
		}
	}
	if err != nil {
		fmt.Fprintln(os.Stderr, formatOpError(req, err))
		os.Exit(2)
	}
	if !resp.OK {
		fmt.Fprintln(os.Stderr, formatOpRefusal(req, resp))
		os.Exit(2)
	}
	if len(resp.Data) > 0 {
		fmt.Println(string(resp.Data))
	}

	// The record must name the identity the front knows. A mismatch here would be recorded and then silently refuse every
	// post the unit makes, which is the failure this whole verb exists to end.
	attested, why := unitAttested(*sockPath, *timeoutMs, keyPath)
	if attested == "" || !strings.EqualFold(attested, *name) {
		fmt.Fprintf(os.Stderr, "fleet unit enrol: enrolled, but the front attests the key as %q (%s); nothing recorded\n", attested, why)
		os.Exit(2)
	}

	units, err := readUnitIdentities(global)
	if err != nil {
		fmt.Fprintf(os.Stderr, "fleet unit enrol: %v\n", err)
		os.Exit(2)
	}
	units[unit] = unitRecord{Name: *name, Key: keyPath}
	if err := writeUnitIdentities(global, units); err != nil {
		fmt.Fprintf(os.Stderr, "fleet unit enrol: %v\n", err)
		os.Exit(2)
	}
	fmt.Printf("ENROLLED %s: the front attests %s; recorded in %s\n", unit, attested, unitIdentitiesPath(global))
}
