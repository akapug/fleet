package main

// The front of a release: this binary run as `fleet` or `fab`.
//
// A release is the whole program: there is no older release beside it to exec, wrap or fall back to (the cut, 11-11;
// changes/the-cut.md). routes.json at the top of the release says which verbs it serves. A routed verb goes to its
// service over the socket, the compiled fabd client or a release script. A spelling the table names as not yet ported
// (`not_yet`) answers one line, "<verb>: not in fleet 0.1 yet", exit 2. Anything else is an unknown command (diagnose).
//
// The table is data the door judged when it minted the release. This file reads it and does what it says, and holds
// no policy of its own.

import (
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"slices"
	"strconv"
	"strings"
	"syscall"
	"time"

	"github.com/akapug/fleet/client/internal/commandhelp"
	"github.com/akapug/fleet/client/internal/envhome"
	"github.com/akapug/fleet/client/internal/hookcount"
	"github.com/akapug/fleet/client/internal/proto"
	"github.com/akapug/fleet/client/internal/sock"
)

const (
	routesFile = "routes.json"
	routeNew   = "new"
	writerNew  = "new"
	// routeNotYet is what route() says of a spelling routes.json `not_yet` names: no 0.1 handler yet.
	routeNotYet = "not-yet"
	// routeRetired is what route() says of a spelling routes.json `retired` names: retired natively in the client.
	routeRetired = "retired"
	// routeNone is what route() says of a spelling no row names: an unknown command.
	routeNone = ""
	// exitNotYet is a not-yet spelling's exit code.
	exitNotYet = 2
	// exitRetired is a retired spelling's exit code.
	exitRetired = 2
	// fabcBinary is the compiled fabd client a release carries beside this one.
	fabcBinary = "bin/fabc-client"
	// bindHopFile binds a workflow call's project root (bindHop).
	bindHopFile = "fabd/routewrap.py"
	// exit126 matches the installed launcher's answer for a release it cannot run.
	exit126 = 126
)

type routeDomain struct {
	Subcommands bool     `json:"subcommands"`
	Doc         string   `json:"doc"`
	Prefix      string   `json:"prefix"`
	Writer      string   `json:"writer"`
	Reads       []string `json:"reads"`
	// WrittenBy are the verbs under this prefix that write. A verb in Reads and
	// not here is idempotent: repeating it changes nothing, so a dropped
	// connection may be retried. A verb here, or one in neither list, is not
	// (task/12265).
	WrittenBy []string `json:"written_by"`
	// Bare is the verb the prefix alone means: `fleet chat --last 5` is a read.
	Bare string `json:"bare"`
}

type routeService struct {
	Product string `json:"product"`
	Socket  string `json:"socket"`
	Timeout int    `json:"timeout_ms"`
	// VerbTimeouts are per-verb floors over the ordinary read budget. A selector
	// key ("fab task list --all-projects") applies only before the argv terminator.
	VerbTimeouts map[string]int `json:"verb_timeout_ms"`
}

func (s routeService) timeoutFor(verb string, args []string) time.Duration {
	ms := max(s.Timeout, s.VerbTimeouts[verb])
	for _, arg := range args {
		if arg == "--" {
			break
		}
		if strings.HasPrefix(arg, "--") {
			ms = max(ms, s.VerbTimeouts[verb+" "+arg])
		}
	}
	return time.Duration(ms) * time.Millisecond
}

// notYetRow is one routes.json `not_yet` row: who is porting the spelling, when known, and why it had no 0.1 handler at the
// cut (scripts/cut.py writes both). Successor is a local explanation of the replacement or its known absence, never a redirect.
type notYetRow struct {
	Owner     string `json:"owner"`
	Why       string `json:"why"`
	Successor string `json:"successor,omitempty"`
}

type routeTable struct {
	Routes   map[string]string       `json:"routes"`
	Domains  map[string]routeDomain  `json:"domains"`
	Services map[string]routeService `json:"services"`
	// Pins are the node and role words `fab WORD -- CMD` reaches a node with: they route as `fab run` does. They are this
	// host's inventory, so the shipped table names none: readRoutes adds the `fab-pins` words of the host's local-names
	// file (localPins).
	Pins []string `json:"pins"`
	// Wraps name the hop for a fab dispatch verb routed new, by the file whose rules it keeps (fabd/routewrap.py --serve): a
	// caller no fabd binds is bound by the front's port of it (computeroute.go computeServe), which normalizes a host-first
	// line, finds a named job's root or binds the call's project root, and execs this release's client (hopReady). No wrap
	// runs any other file, and none runs an older release's verb: there is none.
	Wraps map[string]string `json:"wraps"`
	// Scripts are verbs a file of this release serves in the caller's own process, with its working directory, environment
	// and credentials (a land's git push needs the caller's own, and a resident must not borrow them): the front execs the
	// file with the verb's spelling first, then the rest of the argv. Each routes new, to the serveScript handler; `routes
	// check` refuses a release that lacks the file or carries it not executable.
	Scripts map[string]string `json:"scripts"`
	// Aliases are a verb's other spellings, each naming its home's words. One whose target this release
	// serves runs as that target (aliasOf).
	Aliases map[string][]string `json:"aliases"`
	// NotYet are the spellings gen 1 served that have no 0.1 handler yet: each answers notYetLine, exit 2. A row ending in
	// flags (`fleet settings set --owner-said`) names only the spellings of a served verb that carry one of them.
	NotYet map[string]notYetRow `json:"not_yet"`
	// Retired are the spellings retired natively in this client: each answers retiredAnswer, exit 2, and writes nothing.
	Retired map[string]notYetRow `json:"retired"`
}

// routeCall is what a served verb needs to know about where it runs.
type routeCall struct {
	socket  string
	timeout time.Duration
	// verb and script: the routed verb, and the release file the table's `scripts` names for it ("" when none).
	verb, script string
	// release is the selected release's directory, whose enrol door a seat's first add or launch runs (seatenrol.go).
	release string
}

// serveScript execs the release file the table's `scripts` names for the verb, and returns only when that failed, which it says.
func serveScript(args []string, call routeCall) routeOutcome {
	if call.script == "" {
		routeFail("%s routes %q to a release script and its scripts table names none", routesFile, call.verb)
	}
	err := syscall.Exec(call.script, append([]string{call.script, call.verb}, args...), os.Environ())
	routeFail("cannot exec %s, which serves %s: %v", call.script, call.verb, err)
	return routeOutcome{}
}

// outcome of a served verb: served (printed, this is the exit code), not served
// (this shape of the verb has no 0.1 handler: notYetLine), or no answer from the service.
type routeOutcome struct {
	served bool
	exit   int
	miss   error
}

// frontEntrances are handled before route dispatch by ownerSeatHandoff.
// Discovery and release validation must count these real front entrances too.
var frontEntrances = map[string]bool{"fleet door": true}

// routeHandlers are the verbs this binary can serve. A table that routes any other
// verb here is refused when the door mints the release (`fleetc routes check`).
var routeHandlers = map[string]func(args []string, call routeCall) routeOutcome{
	"fab ci trunk":           serveScript,
	"fab gate":               serveScript,
	"fab land":               serveLand,
	"fab landmerge":          serveLand,
	"fab train":              serveScript,
	"fleet plainland":        serveLand,
	"fleet land":             serveLand,
	"fleet corpus backup":    serveScript,
	"fleet memory check":     serveScript,
	"fleet fire":             serveScript,
	"fleet toy witness":      serveScript,
	"fleet chat join":        servedBy(runChatJoin),
	"fleet chat seat rename": servedBy(chatSeatAs("rename")),
	"fleet chat seat disown": servedBy(chatSeatAs("disown")),
	"fleet chat read":        serveChatRead,
	"fleet chat pending":     servedBy(runChatPending),
	"fleet chat rooms":       servedBy(runChatRooms),
	"fleet chat post":        servedBy(chatPostAs("post")),
	"fleet chat reply":       servedBy(chatPostAs("reply")),
	"fleet chat dm":          servedBy(chatPostAs("dm")),
	"fleet chat meld":        servedBy(runChatMeld),
	"fleet chat standup":     serveCLI("chat", "standup"),
	// The sealed-vote council's spellings fold into the meld: fleetd answers each with the fold refusal that names the meld
	// (`fleetd/seats/ops.py` council).
	"fleet chat council":         serveCLI("chat", "council"),
	"fleet chat council-abort":   serveCLI("chat", "council-abort"),
	"fleet chat council-status":  serveCLI("chat", "council-status"),
	"fleet chat verdict":         serveCLI("chat", "verdict"),
	"fleet chat reveal":          serveCLI("chat", "reveal"),
	"fleet chat ack":             servedBy(runChatAck),
	"fleet chat redact":          servedBy(runChatRedact),
	"fleet chat wait":            serveChatWait,
	"fleet chat search":          serveChatSearch,
	"fleet chat verify":          serveChatVerify,
	"fleet chat transport":       serveChatTransport,
	"fleet chat log-flush":       serveChatLogFlush,
	"fleet chat restore-journal": serveChatRestoreJournal,
	"fleet chat retire-rooms":    serveCLI("chat", "retire-rooms"),
	"fleet chat seats":           serveChatSeats,
	"fleet chat claims":          serveCLI("chat", "claims"),
	"fleet chat roster":          serveChatSeats,
	"fleet dm":                   servedBy(chatPostAs("dm")),
	"fleet map":                  serveCLI("map"),
	"fleet loop":                 serveCLI("loop"),
	"fleet land meter":           serveCLI("landmeter"),
	"fleet land lease":           serveCLI("landlease"),
	"fleet precompute":           serveCLI("precompute"),
	"fleet landproj":             serveCLI("landproj"),
	"fleet offpeak":              serveCLI("offpeak"),
	"fleet undo":                 serveCLI("undo"),
	"fleet digest":               serveCLI("digest"),
	"fleet toggle":               serveCLI("toggle"),
	"fleet actuators":            serveCLI("actuators"),
	"fleet autoswitch":           serveCLI("autoswitch"),
	"fleet help":                 serveHelpTopicLate,
	"fleet q":                    serveCLI("q"),
	"fleet secrets":              serveCLI("secrets"),
	"fleet pause":                servedBy(runPause),
	"fleet decide":               servedBy(ownerVerb("fleet decide")),
	"fleet asks":                 servedBy(ownerVerb("fleet asks")),
	"fleet away":                 servedBy(ownerVerb("fleet away")),
	"fleet back":                 servedBy(ownerVerb("fleet back")),
	"fleet whoami":               servedBy(ownerVerb("fleet whoami")),
	"fleet step":                 servedBy(ownerVerb("fleet step")),
	"fleet plan":                 servedBy(ownerVerb("fleet plan")),
	"lab eval":                   servedBy(runLabEval),
	"fleet settings":             settingsAs(""),
	"fleet settings set":         settingsAs("set"),
	"fleet settings revert":      settingsAs("revert"),
	"fleet identity grant":       servedBy(runIdentityGrant),
	"fleet identity reconcile":   servedBy(runIdentityReconcile),
	"fleet identity free-slots":  serveCLI("identity", "free-slots"),
	// Fab's words whose record the fleet service holds: the fleet socket, never fabd.
	"fab goal":               servedBy(ownerVerb("fab goal")),
	"fab dispatch":           servedBy(ownerVerb("fab dispatch")),
	"fab owed":               servedBy(ownerVerb("fab owed")),
	"fab review":             servedBy(ownerVerb("fab review")),
	"fab preread":            servedBy(ownerVerb("fab preread")),
	"fab projections":        servedBy(ownerVerb("fab projections")),
	"fab work list":          serveWorkList,
	"fab work claim":         serveWorkVerb("claim"),
	"fab work release":       serveWorkVerb("release"),
	"fab work stash":         serveWorkVerb("stash"),
	"fab work gc":            serveWorkVerb("gc"),
	"fab work reap":          serveWorkVerb("reap"),
	"fab work":               serveWorkBare,
	"fab work install-guard": serveScript,
	"fab work clone":         serveScript,
	"fab test split":         serveScript,
	"fab task show":          serveTaskRead("show"),
	"fab task history":       serveTaskRead("history"),
	"fab task list":          serveTaskRead("list"),
	"fab task priorities":    serveTaskRead("priorities"),
	"fab task handoff":       serveTaskRead("handoff"),
	"fab task add":           serveTaskRead("add"),
	"fab task claim":         serveTaskRead("claim"),
	"fab task comment":       serveTaskRead("comment"),
	"fab task close":         serveTaskRead("close"),
	"fab task observed":      serveTaskRead("observed"),
	"fab task update":        serveTaskRead("update"),
	"fab task report":        serveTaskRead("report"),
	// The harness task lists' settle pass, over this release's own follow record (fleetd/taskmirror.py): served through
	// cli.run's task word, never the old release.
	"fab task mirror":        serveCLI("task", "mirror"),
	"fleet seat":             serveCLI("seat"),
	"fleet seat where":       serveCLI("seat", "where"),
	"fleet seat state":       serveCLI("seat", "state"),
	"fleet seat list":        serveSeatList,
	"fleet seat status":      serveCLI("seat", "status"),
	"fleet seat recipe":      serveCLI("seat", "recipe"),
	"fleet seat names":       serveCLI("seat", "names"),
	"fleet seat who":         serveCLI("seat", "who"),
	"fleet seat rest":        serveCLI("seat", "rest"),
	"fleet seat archive":     serveCLI("seat", "archive"),
	"fleet seat freeze":      serveCLI("seat", "freeze"),
	"fleet seat thaw":        serveCLI("seat", "thaw"),
	"fleet seat window":      serveCLI("seat", "window"),
	"fleet seat add":         serveSeatAdd,
	"fleet seat set":         serveCLI("seat", "set"),
	"fleet seat rehome":      serveCLI("seat", "rehome"),
	"fleet seat spawn":       serveCLI("seat", "spawn"),
	"fleet seat resume":      serveCLI("seat", "resume"),
	"fleet seat model":       serveCLI("seat", "model"),
	"fleet seat silent-drop": serveCLI("seat", "silent-drop"),
	"fleet seat relaunch":    serveCLI("seat", "relaunch"),
	"fleet seat stop":        serveCLI("seat", "stop"),
	"fleet seat up":          serveCLI("seat", "up"),
	"fleet seat down":        serveCLI("seat", "down"),
	"fleet seat launch":      serveSeatLaunch,
	"fleet seat supervise":   serveCLI("seat", "supervise"),
	"fleet seat rebind":      serveCLI("seat", "rebind"),
	"fleet seat succeed":     serveCLI("seat", "succeed"),
	"fleet launch":           serveLaunch,
	"fleet seat mood":        serveCLI("seat", "mood"),
	"fleet seat mood set":    serveCLI("seat", "mood", "set"),
	"fleet seat mood kudos":  serveCLI("seat", "mood", "kudos"),
	"fleet seat face":        serveCLI("seat", "face"),
	"fleet seat faces":       serveCLI("seat", "faces"),

	// The rest of `fleet seat` (fleetd/seats/seatwords.py): served reads, and gen 1 words answered by the 0.1 verb that does
	// their job, exit 2. Neither reaches the old release.
	"fleet seat board":            serveCLI("seat", "board"),
	"fleet seat catalog":          serveCLI("seat", "catalog"),
	"fleet seat composers":        serveCLI("seat", "composers"),
	"fleet seat key":              serveCLI("seat", "key"),
	"fleet seat key ctrl+b":       serveCLI("seat", "key"),
	"fleet seat key esc":          serveCLI("seat", "key"),
	"fleet seat key esc-esc":      serveCLI("seat", "key"),
	"fleet seat key enter":        serveCLI("seat", "key"),
	"fleet seat autocompact":      serveCLI("seat", "autocompact"),
	"fleet seat boot-brief":       serveCLI("seat", "boot-brief"),
	"fleet seat resume-turn":      serveCLI("seat", "resume-turn"),
	"fleet seat identity-status":  serveCLI("seat", "identity-status"),
	"fleet seat availability":     serveCLI("seat", "availability"),
	"fleet seat remint":           serveCLI("seat", "remint"),
	"fleet seat identity-enroll":  serveCLI("seat", "identity-enroll"),
	"fleet seat identity-revoke":  serveCLI("seat", "identity-revoke"),
	"fleet seat identity-enforce": serveCLI("seat", "identity-enforce"),
	"fleet seat shout":            serveCLI("seat", "shout"),
	"fleet seat doctor":           serveCLI("seat", "doctor"),
	"fleet seat check":            serveCLI("seat", "check"),
	"fleet seat smoke":            serveCLI("seat", "smoke"),
	"fleet seat idle-dispatch":    serveCLI("seat", "idle-dispatch"),
	"fleet seat families":         serveCLI("seat", "families"),
	"fleet seat fleet-home":       serveCLI("seat", "fleet-home"),
	"fleet seat handoff":          serveCLI("seat", "handoff"),
	"fleet seat info":             serveCLI("seat", "info"),
	"fleet seat pane":             serveCLI("seat", "pane"),
	"fleet seat runtime":          serveCLI("seat", "runtime"),
	"fleet seat show":             serveCLI("seat", "show"),
	"fleet seat usage":            serveCLI("seat", "usage"),
	"fleet seat wake":             serveCLI("seat", "wake"),
	"fleet lanes":                 serveCLI("lanes"),
	"fleet shared-ff":             serveCLI("shared-ff"),
	"fleet vitals":                serveCLI("vitals"),
	"fleet doctor":                serveCLI("doctor"),
	"fleet stale":                 serveCLI("stale"),
	"fleet stale sweep":           serveCLI("stale", "sweep"),
	"fleet stale doctor":          serveCLI("stale", "doctor"),
	"fleet superfan":              serveCLI("superfan"),
	"fleet upstream-watch":        serveCLI("upstream-watch"),
	"fleet throughput":            serveCLI("throughput"),
	"fleet jobs":                  serveCLI("jobs"),
	"fleet notary":                serveCLI("notary"),
	"fleet who":                   serveCLI("who"),
	"fleet fleet":                 serveCLI("fleet"),
	"fleet proc":                  serveCLI("proc"),
	"fleet proc env":              serveCLI("proc", "env"),
	"fleet handoff":               serveCLI("handoff"),
	"fleet handoff write":         serveCLI("handoff", "write"),
	"fleet handoff check":         serveCLI("handoff", "check"),
	"fleet handoff recover":       serveCLI("handoff", "recover"),
	"fleet now":                   serveCLI("now"),
	"fleet now show":              serveCLI("now", "show"),
	"fleet now capture":           serveCLI("now", "capture"),
	"fleet now carry":             serveCLI("now", "carry"),
	"fleet sessions":              serveCLI("sessions"),
	"fleet ship":                  serveCLI("ship"),
	"fleet search":                serveCLI("search"),
	"fleet session":               serveCLI("session"),
	"fleet session ls":            serveCLI("session", "ls"),
	"fleet session doctor":        serveCLI("session", "doctor"),
	"fleet session experts":       serveCLI("session", "experts"),
	"fleet session ask":           serveCLI("session", "ask"),
	"fleet expert":                serveCLI("expert"),
	"fleet expert ask":            serveCLI("expert", "ask"),
	"fleet expert open":           serveCLI("expert", "open"),
	"fleet expert list":           serveCLI("expert", "list"),
	"fleet expert build":          serveCLI("expert", "build"),
	"fleet expert for-files":      serveCLI("expert", "for-files"),
	"fleet expert expire":         serveCLI("expert", "expire"),
	"fleet expert rebuild":        serveCLI("expert", "rebuild"),
	"fleet cmd":                   serveCLI("cmd"),
	"fleet capsule":               serveCLI("capsule"),
	"fleet hooks":                 serveCLI("hooks"),
	"fleet skills":                serveCLI("skills"),
	"fleet interview":             serveCLI("interview"),
	"fleet elder":                 serveHistorical("elder"),
	"fleet note":                  serveHistorical("note"),
	"fleet store backup":          serveCLI("store", "backup"),
	"fleet configs edit":          serveCLI("configs", "edit"),
	"fleet configs restore":       serveCLI("configs", "restore"),
	"fleet store list":            storeVerb("list"),
	"fleet store get":             storeVerb("get"),
	"fleet store counts":          storeVerb("counts"),
	"fleet store coverage":        storeVerb("coverage"),
	"fleet store lint":            storeVerb("lint"),
	"fleet store resolve":         storeVerb("resolve"),
	"fleet store pinned":          storeVerb("pinned"),
	"fleet store keywords":        storeVerb("keywords"),
	"fleet store gates":           storeVerb("gates"),
	"fleet store gloss":           storeVerb("gloss"),
	"fleet store events":          storeVerb("events"),
	"fleet store add":             storeVerb("add"),
	"fleet store revise":          storeVerb("revise"),
	"fleet store confirm":         storeVerb("confirm"),
	"fleet store warrant":         storeVerb("warrant"),
	"fleet store evidence":        storeVerb("evidence"),
	"fleet store supersede":       storeVerb("supersede"),
	"fleet store retract":         storeVerb("retract"),
	"fleet store retire":          storeVerb("retire"),
	"fleet store demote":          storeVerb("demote"),
	"fleet store pin":             storeVerb("pin"),
	"fleet store rescope":         storeVerb("rescope"),
	"fleet store reject":          storeVerb("reject"),
	"fleet store xrev-clear":      storeVerb("xrev-clear"),
	"fleet store practice":        storeVerb("practice"),
	"fleet store noise":           storeVerb("noise"),
	"fleet store doctor":          storeVerb("doctor"),
	"fleet store miss":            storeVerb("miss"),
	"fleet store whispers":        storeVerb("whispers"),
	"fab ship":                    serveHistorical("ship"),
	"fab slice-limits":            serveCLI("slice-limits"),
	"fab score":                   serveCLI("score"),
	"fleet projects":              serveCLI("projects"),
	"fleet projects list":         serveCLI("projects", "list"),
	"fleet projects move":         serveCLI("projects", "move"),
	"fleet projects publish":      serveCLI("projects", "publish"),
	"fleet pieces":                serveCLI("pieces"),
	"fleet modules":               serveCLI("modules"),
	"fleet models":                serveCLI("models"),
	"fleet harness":               serveCLI("harness"),
	"fleet fixedtext":             serveCLI("fixedtext"),
	"fleet claude-changes":        serveCLI("claude-changes"),
	"fleet tools":                 serveCLI("tools"),
	"fleet capabilities":          serveCLI("capabilities"),
	"fleet w0 validate":           serveCLI("w0", "validate"),
	"fleet w0 dry-round":          serveCLI("w0", "dry-round"),
	"fleet incidents":             serveCLI("incidents"),
	"fleet heal":                  serveCLI("heal"),
	"fleet incidents dark":        serveCLI("incidents", "dark"),
	"fleet tmp-quota":             serveCLI("tmp-quota"),
	"fleet utilization":           serveCLI("utilization"),
	"fleet friction":              serveCLI("friction"),
	"fleet gc":                    serveCLI("gc"),
	"fleet reflex":                serveCLI("reflex"),
	"fleet inject":                serveInject,
	"fleet injectbudget":          serveCLI("injectbudget"),
	"fleet telegram":              serveCLI("telegram"),
	"fleet notify":                serveCLI("notify"),
	"fleet beacons":               serveCLI("beacons"),
	"fleet proxywatch":            serveCLI("proxywatch"),
	"fleet proxywatch addr":       serveCLI("proxywatch", "addr"),
	"fleet proxywatch proof":      serveCLI("proxywatch", "proof"),
	"fleet culture":               serveCLI("culture"),
	"fleet clarity":               serveCLI("clarity"),
	"fleet burn":                  serveCLI("burn"),
	// The capacity roster and the longtail certification door (fleetd/burnroster.py): the burn word's own subverbs.
	"fleet burn roster":    serveCLI("burn", "roster"),
	"fleet burn certify":   serveCLI("burn", "certify"),
	"fleet codex list":     serveCLI("codex", "list"),
	"fleet codex pooled":   serveCLI("codex", "pooled"),
	"fleet codex capacity": serveCLI("codex", "capacity"),
	"fleet codex pool":     serveCLI("codex", "pool"),
	"fleet codex unpool":   serveCLI("codex", "unpool"),
	"fleet creds":          serveCLI("creds"),
	"fleet costprobe":      serveCLI("costprobe"),
	"fleet prune":          serveCLI("prune"),
	"fleet transcript":     serveCLI("transcript"),
	"fleet tuning":         serveCLI("tuning"),
	"fleet accounts":       serveCLI("accounts"),
	"fleet accounts store": serveCLI("accounts", "store"),
	"fleet index":          serveCLI("index"),
	"fleet index cap":      serveCLI("index", "cap"),
	"fleet memory":         serveCLI("memory"),
	"fleet memory gc":      serveCLI("memory", "gc"),
	"fleet accounts short": serveCLI("accounts", "short"),
	"fleet accounts names": serveCLI("accounts", "names"),
	"fleet capacity":       serveCLI("capacity"),
}

// servedBy is a verb this binary's own client serves: on the table's socket. Each exits for itself; one that returns is a success.
func servedBy(run func(args []string)) func(args []string, call routeCall) routeOutcome {
	return func(args []string, call routeCall) routeOutcome {
		run(append([]string{"--sock", call.socket}, args...))
		return routeOutcome{served: true}
	}
}

// settingsAs serves `fleet settings [sub] ...` here for every key (fleetd settings_products.py), a write carrying
// --owner-said included: fleetd resolves the citation against the owner's decisions ledger (fleet/139). sub is the
// subverb the route's own words took off the argv.
func settingsAs(sub string) func(args []string, call routeCall) routeOutcome {
	return func(args []string, call routeCall) routeOutcome {
		if sub != "" {
			args = append([]string{sub}, args...)
		}
		runSettings(append([]string{"--sock", call.socket}, args...))
		return routeOutcome{served: true}
	}
}

func chatPostAs(verb string) func(args []string) {
	return func(args []string) { runChatPost(verb, args) }
}

// nativeCompute identifies the existing project/box binding owner, not a second enrollment table: fabd/routewrap.py's
// native resolver (`--native`) answers each of these words (its VERBS, READS and NODE_READS) for an unbound caller; a help
// ask or a bound call runs its client straight from the front (computeclient.go).
var nativeComputeVerbs = map[string]bool{
	"fab build": true, "fab capacity": true, "fab job": true, "fab kill": true,
	"fab nodes": true, "fab run": true, "fab status": true, "fab tail": true, "fab test": true,
	"fab artifacts": true, "fab jest": true, "fab js": true, "fab vitest": true,
	"fab log": true, "fab logs": true,
}

func nativeCompute(verb string) bool { return nativeComputeVerbs[verb] }

// fabVerbs are the words the compiled fabd client serves: every word fabc's run
// dispatches, whether or not routes.json routes it here (routing is routes.json's).
var fabVerbs = map[string]bool{"fab test": true, "fab build": true, "fab run": true, "fab job": true,
	"fab gate": true, "fab gate list": true, "fab gate show": true,
	"fab ci": true, "fab ci show": true, "fab cell status": true, "fab derive": true,
	"fab cell": true, "fab modules": true, "fab testset": true, "fab compose": true,
	"fab trunk": true, "fleet pr": true,
	"fab config": true, "fab catalog": true, "fab mirror": true, "fab src": true, "fab whoami": true, "fab maint": true, "fab maint ask": true, "fab maint deny": true, "fab maint share": true, "fab maint sync": true, "fab storage-matrix": true, "fab book": true, "fab gc": true, "fab disk": true, "fab wake": true, "fab want": true,
	"fab sleep": true, "fab down": true, "fab up": true,
	"fab scratch small": true, "fab scratch big": true, "fab scratch durable": true, "fab scratch restore": true, "fab scratch evicted": true,
	"fab release": true, "fab release nightly run": true, "fab work peek": true,
	"fab release nightly status": true, "fab release nightly --install-timer": true,
	"fab status": true, "fab tail": true, "fab kill": true, "fab nodes": true, "fab artifacts": true, "fab log": true, "fab logs": true, "fab capacity": true, "fab settings": true, "fab land": true, "fab agreement": true,
	"fab task": true, "fab work": true, "fab jest": true, "fab js": true, "fab vitest": true}

// routesProjection is the dispatch-only table scripts/routeclient.py derives from routes.json: the keys a
// routeTable decodes, without the prose (`domains[].doc`) or the tables no client reads. Every `fleet`/`fab`
// call pays these bytes, and the whole table had grown to 168 KB of which 120 KB was prose and dead tables
// (task/11906: 167,715 of `chat pending`'s 172,929 bytes was this one file). Absent, the whole table is read.
const routesProjection = "routes-client.json"

func readRoutes(release string) (*routeTable, error) {
	raw, err := os.ReadFile(filepath.Join(release, routesProjection))
	if err != nil {
		// A tree that ships no projection (a checkout, a hand-made bundle) is dispatched by its whole table.
		if raw, err = os.ReadFile(filepath.Join(release, routesFile)); err != nil {
			return nil, err
		}
	}
	var table routeTable
	if err := json.Unmarshal(raw, &table); err != nil {
		return nil, fmt.Errorf("%s: %w", routesFile, err)
	}
	table.Pins = append(table.Pins, localPins()...)
	if table.Routes == nil {
		table.Routes = map[string]string{}
	}
	// A verb this build's own client serves that the table names nowhere routes here: the table can't route a word it
	// doesn't know to anything else, and there is no older release to ask. A word under a not-yet spelling stays not yet,
	// and source-only/parent-only fabVerbs require an explicit routes row.
	for _, verbs := range []map[string]bool{handlerVerbs(), fabVerbs, nativeComputeVerbs} {
		for verb := range verbs {
			if _, listed := table.Routes[verb]; !listed && !table.underNotYet(verb) && !table.underRetired(verb) && !explicitOnlyFabVerbs[verb] {
				table.Routes[verb] = routeNew
			}
		}
	}
	return &table, nil
}

// explicitOnlyFabVerbs are fabc verbs that must be named explicitly in routes.json rather than auto-promoted when
// unlisted: `fab task` routes only its declared subverbs, and `fab scratch restore` stays source-only.
var explicitOnlyFabVerbs = map[string]bool{
	"fab scratch restore": true,
	"fab task":            true,
}

func handlerVerbs() map[string]bool {
	out := map[string]bool{}
	for verb := range routeHandlers {
		out[verb] = true
	}
	return out
}

// underNotYet says a flagless not-yet spelling is verb or one of its leading words.
func (t *routeTable) underNotYet(verb string) bool {
	return underRowSet(t.NotYet, verb)
}

// underRetired says a flagless retired spelling is verb or one of its leading words.
func (t *routeTable) underRetired(verb string) bool {
	return underRowSet(t.Retired, verb)
}

func underRowSet(rows map[string]notYetRow, verb string) bool {
	for spelling := range rows {
		if strings.Contains(spelling, " -") {
			continue
		}
		if verb == spelling || strings.HasPrefix(verb, spelling+" ") {
			return true
		}
	}
	return false
}

// localNamesFile is the host's local-names file in the fleet global dir: facts about one machine (fleetd/hooks/localnames.py
// declares its keys).
const localNamesFile = "local-names.json"

// localPins is the `fab-pins` key of the host's local-names file: the node and role words `fab WORD -- CMD` names. A file
// that is absent, doesn't read or doesn't list the key adds none, so `fab WORD` is then an unknown command.
func localPins() []string {
	global, err := envhome.GlobalDir()
	if err != nil {
		return nil
	}
	raw, err := os.ReadFile(filepath.Join(global, localNamesFile))
	if err != nil {
		return nil
	}
	var names struct {
		Pins []string `json:"fab-pins"`
	}
	if json.Unmarshal(raw, &names) != nil {
		return nil
	}
	return names.Pins
}

func loadRoutes(release string) (*routeTable, error) {
	return readRoutes(release)
}

// readWholeRoutes is the table with the prose the projection sheds: the routed rows and the not_yet rows
// whole (each carrying `why` and `provenance` beside `owner` and `successor`). Only a caller whose answer IS
// the prose reads it -- `fleetc routes notyet --json` prints the rows -- and no dispatch path does, because
// every `fleet`/`fab` call pays these bytes (routesProjection). A release that ships no routes.json falls
// back to the projection, which answers every dispatch question and prints the rows it carries.
func readWholeRoutes(release string) *routeTable {
	table, err := readRoutes(release)
	if err != nil {
		return nil
	}
	raw, err := os.ReadFile(filepath.Join(release, routesFile))
	if err != nil {
		return table
	}
	var whole struct {
		NotYet  map[string]notYetRow `json:"not_yet"`
		Retired map[string]notYetRow `json:"retired"`
	}
	if json.Unmarshal(raw, &whole) != nil {
		return table
	}
	if whole.NotYet != nil {
		table.NotYet = whole.NotYet
	}
	if whole.Retired != nil {
		table.Retired = whole.Retired
	}
	return table
}

// spelledOut is the argv with a bare domain prefix written as the verb it means.
func (t *routeTable) spelledOut(product string, args []string) []string {
	for _, d := range t.Domains {
		words := strings.Fields(d.Prefix)
		if d.Bare == "" || len(words) == 0 || words[0] != product || len(args) < len(words)-1 {
			continue
		}
		n := len(words) - 1
		if strings.Join(args[:n], " ") != strings.Join(words[1:], " ") {
			continue
		}
		if len(args) == n || strings.HasPrefix(args[n], "-") {
			return append(strings.Fields(d.Bare)[1:], args[n:]...)
		}
	}
	return args
}

// asksHelp is a `--help` or `-h` before any `--`; a word after -- remains literal.
func asksHelp(args []string) bool {
	for _, arg := range args {
		if arg == "--" {
			return false
		}
		if arg == "--help" || arg == "-h" {
			return true
		}
	}
	return false
}

// Where a call goes once local usage has had its say.
const (
	doorServe   = "serve"   // this release's handler, fabd's client, or the fleet socket
	doorNotYet  = "not-yet" // a spelling routes.json not_yet names: notYetLine, exit 2
	doorRetired = "retired" // a spelling routes.json retired names: retiredAnswer, exit 2
	doorUnknown = "unknown" // a spelling no row names: diagnose
	doorLab     = "lab"     // lab's own usage refusal
)

// door is the routing decision, made once, for runRouted and for the guard that pins it.
// A help flag never moves a verb served here off its own handler: `X --help` and `X -h`
// reach the writer bare `X` reaches, so a served verb answers its own help.
func (t *routeTable) door(product, verb, route string, args []string) string {
	if route == routeNew && !t.notYetSpelling(product, args) && !t.retiredSpelling(product, args) {
		return doorServe
	}
	return t.fallback(product, verb, args)
}

// fallback is where a call goes when nothing here served it: a not-yet or retired spelling answers so, anything else is unknown.
func (t *routeTable) fallback(product, verb string, args []string) string {
	if t.notYetSpelling(product, args) || t.Routes[verb] == "" && t.notYetVerb(product, args) != "" {
		return doorNotYet
	}
	if t.retiredSpelling(product, args) || t.Routes[verb] == "" && t.retiredVerb(product, args) != "" {
		return doorRetired
	}
	if product == "lab" {
		return doorLab
	}
	return doorUnknown
}

// notYetVerb is the longest flagless not-yet spelling made of the argv's leading words, or "".
func (t *routeTable) notYetVerb(product string, args []string) string {
	return matchRoute(func(w string) bool {
		_, ok := t.NotYet[w]
		return ok
	}, product, args)
}

// retiredVerb is the longest flagless retired spelling made of the argv's leading words, or "".
func (t *routeTable) retiredVerb(product string, args []string) string {
	return matchRoute(func(w string) bool {
		_, ok := t.Retired[w]
		return ok
	}, product, args)
}

// notYetSpelling says a flag row of not_yet names this call: its verb is the call's route and the call carries one of its
// flags before any `--` (`fleet settings set --owner-said`, as `--owner-said x` or `--owner-said=x`).
func (t *routeTable) notYetSpelling(product string, args []string) bool {
	return t.flaggedSpelling(t.NotYet, product, args)
}

// retiredSpelling says a flag row of retired names this call.
func (t *routeTable) retiredSpelling(product string, args []string) bool {
	return t.flaggedSpelling(t.Retired, product, args)
}

func (t *routeTable) flaggedSpelling(rows map[string]notYetRow, product string, args []string) bool {
	verb, _ := t.routeOf(product, args)
	for spelling := range rows {
		named, flags := keptSpelling(spelling)
		if len(flags) > 0 && named == verb && carriesAny(args, flags) {
			return true
		}
	}
	return false
}

// notYetLine is the one line a spelling with no 0.1 handler answers; scripts/cut.py LINE says the same words.
func notYetLine(spelling string) string {
	return spelling + ": not in fleet 0.1 yet"
}

func notYetAnswer(spelling string, successor ...string) string {
	line := notYetLine(spelling)
	if len(successor) > 0 && successor[0] != "" {
		line += "; " + successor[0]
	}
	return line
}

// answerNotYet prints notYetAnswer for the call and exits: 2, or 0 with the line on stdout when help was asked for, since
// asked-for help is not an error.
func answerNotYet(spelling string, args []string, successor ...string) {
	line := notYetAnswer(spelling, successor...)
	if asksHelp(args) {
		fmt.Println(line)
		os.Exit(0)
	}
	fmt.Fprintln(os.Stderr, line)
	os.Exit(exitNotYet)
}

// retiredLine is the one line a retired spelling answers natively in the client.
func retiredLine(spelling string) string {
	return spelling + ": retired"
}

func retiredAnswer(spelling string, successor ...string) string {
	line := retiredLine(spelling)
	if len(successor) > 0 && successor[0] != "" {
		line += "; " + successor[0]
	}
	return line
}

// answerRetired prints retiredAnswer for the call and exits: 2, or 0 with the line on stdout when help was asked for.
func answerRetired(spelling string, args []string, successor ...string) {
	line := retiredAnswer(spelling, successor...)
	if asksHelp(args) {
		fmt.Println(line)
		os.Exit(0)
	}
	fmt.Fprintln(os.Stderr, line)
	os.Exit(exitRetired)
}

// keptSpelling splits a not_yet spelling into its verb and its flags (scripts/deploy.py `_kept_spelling`).
func keptSpelling(kept string) (string, []string) {
	words := strings.Fields(kept)
	at := slices.IndexFunc(words, func(w string) bool { return strings.HasPrefix(w, "-") })
	if at < 0 {
		return kept, nil
	}
	return strings.Join(words[:at], " "), words[at:]
}

func carriesAny(args, flags []string) bool {
	for _, arg := range args {
		if arg == "--" {
			return false
		}
		name, _, _ := strings.Cut(arg, "=")
		if slices.Contains(flags, name) {
			return true
		}
	}
	return false
}

// ownRelease is the release this binary was minted into, from the kernel's answer
// and never the environment: bin/fleetc inside releases/<commit>/.
func ownRelease() (string, error) {
	exe, err := os.Readlink("/proc/self/exe")
	if err != nil {
		if exe, err = os.Executable(); err != nil {
			return "", err
		}
		if resolved, err := filepath.EvalSymlinks(exe); err == nil {
			exe = resolved
		}
	}
	return filepath.Dir(filepath.Dir(exe)), nil
}

// matchRoute is the longest table entry made of the argv's leading words.
// An explicitly declared flag route may own that flag; any other first flag
// stops the match, so undeclared spellings keep their current owner.
func matchRoute(entries func(string) bool, product string, args []string) string {
	best, words := "", product
	if entries(words) {
		best = words
	}
	for _, arg := range args {
		if strings.HasPrefix(arg, "-") {
			if entries(words + " " + arg) {
				best = words + " " + arg
			}
			break
		}
		words += " " + arg
		if entries(words) {
			best = words
		}
	}
	return best
}

// aliasOf is the argv an alias row names, when this release serves it: `fleet task show 7` is `fab task show 7`. One hop, the
// longest alias made of the argv's leading words. An alias whose target is not served here keeps its own argv.
func (t *routeTable) aliasOf(release, product string, args []string) (string, []string, bool) {
	name := matchRoute(func(w string) bool { _, ok := t.Aliases[w]; return ok && strings.Contains(w, " ") }, product, args)
	target := t.Aliases[name]
	if name == "" || len(target) < 2 {
		return product, args, false
	}
	words := append(append([]string{}, target[1:]...), args[len(strings.Fields(name))-1:]...)
	verb, route := t.route(target[0], words)
	// A target not in 0.1 yet or retired resolves too: the caller is told its target's line, never an unknown command.
	if !nativeReadHelp(target[0], words) && route != routeNotYet && route != routeRetired && (route != routeNew || !nativeRoute(release, verb)) {
		return product, args, false
	}
	return target[0], words, true
}

// route is the longest row made of the argv's leading words and what it says: routeNew, routeNotYet (a not_yet spelling
// longer than any route), routeRetired (a retired spelling longer than any route), or routeNone.
func (t *routeTable) route(product string, args []string) (verb, route string) {
	verb, route = t.routeOf(product, args)
	if later := t.notYetVerb(product, args); later != "" && len(later) > len(verb) {
		verb, route = later, routeNotYet
	}
	if ret := t.retiredVerb(product, args); ret != "" && len(ret) > len(verb) {
		verb, route = ret, routeRetired
	}
	return verb, route
}

// routeOf is the longest `routes` row made of the argv's leading words; a pin word (`fab NODE -- CMD`) is `fab run`.
func (t *routeTable) routeOf(product string, args []string) (verb, route string) {
	verb = matchRoute(func(w string) bool {
		_, routed := t.Routes[w]
		return routed
	}, product, args)
	if verb == "" && product == "fab" && len(args) > 0 && slices.Contains(t.Pins, args[0]) {
		verb = "fab run"
	}
	if verb == "" {
		return "", routeNone
	}
	if t.Routes[verb] != routeNew {
		// No route but new serves anything: a table carrying another value (a release minted before the cut) is not yet.
		return verb, routeNotYet
	}
	return verb, routeNew
}

// servedUnder is the verbs under prefix this release routes new, each spelled after the prefix and sorted: the remedy a
// refused spelling prints, so a caller with a wrong or stale verb is one step from one that runs (11-07: `fleet chat say`
// read as a moved tree, with no way on).
func (t *routeTable) servedUnder(prefix string) []string {
	var out []string
	for verb, route := range t.Routes {
		if route == routeNew && prefix != "" && strings.HasPrefix(verb, prefix+" ") {
			out = append(out, strings.TrimPrefix(verb, prefix+" "))
		}
	}
	slices.Sort(out)
	return out
}

// domainOf is the domain whose prefix the argv's leading words start with.
func (t *routeTable) domainOf(product string, args []string) (string, routeDomain) {
	prefix := matchRoute(func(w string) bool {
		for _, d := range t.Domains {
			if d.Prefix == w {
				return true
			}
		}
		return false
	}, product, args)
	for name, d := range t.Domains {
		if prefix != "" && d.Prefix == prefix {
			return name, d
		}
	}
	return "", routeDomain{}
}

func (t *routeTable) serviceFor(product string) (routeService, bool) {
	for _, s := range t.Services {
		if s.Product == product {
			return s, true
		}
	}
	return routeService{}, false
}

// frontSocket is the fleet service's socket this release's table names, under the fleet global dir: the one every routed
// verb dials. It is the table's answer, never the home's default (<global>/run/fleetd.sock), which on a paired estate is
// the old release's hook resident. Each caller keeps its own failure policy: the error says which half was missing.
func (t *routeTable) frontSocket() (string, error) {
	service, ok := t.serviceFor("fleet")
	if !ok || service.Socket == "" {
		return "", fmt.Errorf("%s names no fleet service", routesFile)
	}
	global, err := envhome.GlobalDir()
	if err != nil {
		return "", fmt.Errorf("no fleet home: %w", err)
	}
	return filepath.Join(global, service.Socket), nil
}

func routeFail(format string, args ...any) {
	fmt.Fprintf(os.Stderr, "fleet front: "+format+"\n", args...)
	os.Exit(exit126)
}

// runRouted is main for a binary run as `fleet` or `fab`.
func runRouted(product string, args []string) {
	// Report this binary's version without a release tree, seat identity or resident.
	if product == "fleet" && len(args) == 1 && (args[0] == "--version" || args[0] == "version") {
		fmt.Println("fleet " + productVersion)
		return
	}
	if doorProbe(product, args) { // gen 1's runner asks what a word is before it snapshots (doorprobe.go)
		return
	}
	unitIdentity() // a systemd unit's enrolled key, before any call or exec reads FLEETD_KEY_FILE (unitkey.go)
	seatIdentity() // a seat's own key in a fresh shell, from its place; or its place recorded (seatplace.go)
	if product == "fleet" && len(args) >= 1 && args[0] == "routes" {
		runRoutes(args[1:]) // the release's own table, read where a user types: `fleet routes notyet` lists what is not in 0.1 yet
		return
	}
	if product == "fleet" && len(args) >= 1 && args[0] == "chat" &&
		(len(args) == 1 || len(args) == 2 && (args[1] == "--help" || args[1] == "-h" || args[1] == "help")) {
		fmt.Print(commandhelp.Render(chatUsage + "\n"))
		return
	}
	release, err := ownRelease()
	if err != nil {
		routeFail("cannot read which release this is: %v", err)
	}
	// Alias resolution and dispatch share this call's route snapshot. Re-reading the whole table after checking aliases
	// charged every inject turn twice for the release catalog; this is local to the call, never a cache across calls.
	table, err := loadRoutes(release)
	if err != nil {
		routeFail("%v", err)
	}
	ownerIdentity(table, product, args) // the owner's own key in his own terminal, never an agent's (ownerkey.go)
	// An alias row is the other program's spelling of a verb (`fleet task` for `fab task`): it runs as its target when this
	// release serves the target. A pinned seat's release answers the spelling as typed, so the pin is followed first.
	if !rootHelp(args) {
		if to, words, ok := table.aliasOf(release, product, args); ok {
			followPin(release, table, product, args)
			product, args = to, words
		}
	}
	// A correction never runs its replacement or rewrites an existing alias. It adds only one teaching line, and only
	// while the destination is registered in this actual release's route table. It is emitted BEFORE the retired-pointer
	// block below, which answers and exits: a not_yet row that also has a correction (`fleet cell` -> `fab cell`) would
	// otherwise never print its teaching line, and the caller would read a dead end where the table names a live verb.
	if correction := commandhelp.Find(product, args); correction != nil && correction.Target != nil &&
		commandhelp.Routed(*correction.Target, table.Routes, table.Aliases) {
		fmt.Fprintln(os.Stderr, commandhelp.Hint(correction))
	}
	// A retired pointer is local explanation, never an alias or execution path.
	// Resolve it before discovery: bare fab task --help would otherwise exec
	// fabc, and a domain's bare shorthand could hide the spelling being retired.
	// An explicitly served longer child still wins the normal longest match.
	if verb, route := table.route(product, args); route == routeNotYet || route == routeRetired {
		var row notYetRow
		if route == routeNotYet {
			row = table.NotYet[verb]
		} else {
			row = table.Retired[verb]
		}
		if row.Successor != "" {
			followPin(release, table, product, args)
			_, fabcErr := os.Stat(filepath.Join(release, fabcBinary))
			if table.nativeReadHelp(product, args) && fabcErr == nil {
				// Keep the bundled parser's useful help and unsupported-child
				// refusals. Only the retired group itself needs the pointer.
				if len(args) == len(strings.Fields(verb)) {
					if route == routeRetired {
						fmt.Println(retiredAnswer(verb, row.Successor))
					} else {
						fmt.Println(notYetAnswer(verb, row.Successor))
					}
				}
			} else if route == routeRetired {
				answerRetired(verb, args, row.Successor)
			} else {
				answerNotYet(verb, args, row.Successor)
			}
		}
	}
	// Local discovery precedes any service call.
	if rootHelp(args) || allHelp(args) || table.nativeReadHelp(product, args) {
		followPin(release, table, product, args)
		if rootHelp(args) {
			fmt.Print(productHelp(table, release, product))
		} else if allHelp(args) {
			fmt.Print(productHelpAll(table, release, product))
		} else {
			// Help is local: delegate usage/refusal to the bundled read client, never execution.
			execFabc(release, args[1:], args)
		}
		return
	}
	// Seat-list help is public even in an unpaired build, before door()'s operational routing.
	if product == "fleet" && len(args) == 3 && args[0] == "seat" && args[1] == "list" && rootHelp(args[2:]) {
		if table.Routes["fleet seat list"] == routeNew {
			followPin(release, table, product, args)
			commandUsage("fleet seat list", args[2:])
			return
		}
	}
	followPin(release, table, product, args)
	args = table.spelledOut(product, args)
	verb, route := table.route(product, args)
	if piece, run := uninstalled(release, product, args); piece != "" {
		fmt.Fprintf(os.Stderr, "fleet front: %q belongs to piece %s, uninstalled on this estate (run %s); "+
			"`fleet pieces restore %s --apply` puts it back\n", product+" "+strings.Join(args, " "), piece, run, run)
		os.Exit(1)
	}
	if table.unknownSubcommand(release, verb, args) {
		diagnose(table, release, product, args)
	}
	if offlineHelp(table, release, product, verb, args) {
		return
	}
	if outcome := ownerSeatHandoff(product, args, table); outcome.served {
		os.Exit(outcome.exit)
	}
	if _, native := routeHandlers[verb]; native && route == routeNew &&
		commandUsage(verb, args[len(strings.Fields(verb))-1:]) {
		return
	}
	_, domain := table.domainOf(product, args)
	if _, err := fabBinding(product, verb, route, args); err != nil { // a project's enrolled client root, fabroute.go
		fmt.Fprintf(os.Stderr, "fleet front: %s %s: %v\n", product, strings.Join(args, " "), err)
		os.Exit(2)
	}
	door := table.door(product, verb, route, args)
	_, script := table.Scripts[verb] // a release script answers its own help, and asks no service
	if door == doorServe && product == "fleet" && !fabVerbs[verb] && !script && asksHelp(args) && chatKeyPath("") == "" {
		// A cache-less front with no key cannot ask the resident parser. Keep
		// this existing keyless fallback local and budgeted, explicitly a
		// catalog summary; a keyed front still reaches the actual parser.
		if movedHelp(verb, domain) {
			page, _ := sourceHelpPage(table, release, verb, readHelpPages(release))
			fmt.Print(commandhelp.Render(page))
			os.Exit(0)
		}
		door = table.fallback(product, verb, args)
	} else if door == doorServe {
		serve(release, table, product, verb, domain, args)
		// The handler declined this spelling: this release has no handler for it yet.
		answerNotYet(table.declinedSpelling(verb, args[len(strings.Fields(verb))-1:]), args)
	}
	switch door {
	case doorNotYet:
		if table.notYetSpelling(product, args) {
			answerNotYet(table.declinedSpelling(verb, args[len(strings.Fields(verb))-1:]), args)
		}
		answerNotYet(verb, args, table.NotYet[verb].Successor)
	case doorRetired:
		if table.retiredSpelling(product, args) {
			answerRetired(table.declinedSpelling(verb, args[len(strings.Fields(verb))-1:]), args)
		}
		answerRetired(verb, args, table.Retired[verb].Successor)
	case doorLab:
		// Unsupported native shapes must never guess a fleet spelling.
		fmt.Fprintln(os.Stderr, "lab: command not served; "+labUsage)
		nearestHint(nearestCommand(table, release, product, args))
		os.Exit(2)
	}
	diagnose(table, release, product, args)
}

// declinedSpelling names a spelling of a served verb its handler declined: the verb, the child words the call led
// with that the table knows as verb words, and the flags it carried before any `--`, never the call's free text.
// A leading word joins the spelling only while it keeps the run a prefix of a spelling the table or this client
// knows (`fleet burn horizon` of `fleet burn horizon anthropic` is named; `fleet chat search QUERY` keeps QUERY
// out — a positional is a value, not a spelling). Words after the first flag are values too.
func (t *routeTable) declinedSpelling(verb string, rest []string) string {
	words := []string{verb}
	spelling := verb
	child := true
	for _, arg := range rest {
		if arg == "--" {
			break
		}
		if strings.HasPrefix(arg, "-") {
			child = false
			if arg != "--help" && arg != "-h" {
				name, _, _ := strings.Cut(arg, "=")
				words = append(words, name)
			}
			continue
		}
		if child && t.spellingPrefix(spelling+" "+arg) {
			spelling += " " + arg
			words = append(words, arg)
			continue
		}
		child = false
	}
	return strings.Join(words, " ")
}

// spellingPrefix says s is a spelling the table or this client knows, or a leading part of one: a route, a not_yet
// row, an alias, a script or a compiled handler.
func (t *routeTable) spellingPrefix(s string) bool {
	prefixed := func(w string) bool { return w == s || strings.HasPrefix(w, s+" ") }
	for w := range t.Routes {
		if prefixed(w) {
			return true
		}
	}
	for w := range t.NotYet {
		if prefixed(w) {
			return true
		}
	}
	for w := range t.Retired {
		if prefixed(w) {
			return true
		}
	}
	for w := range t.Aliases {
		if prefixed(w) {
			return true
		}
	}
	for w := range t.Scripts {
		if prefixed(w) {
			return true
		}
	}
	for w := range routeHandlers {
		if prefixed(w) {
			return true
		}
	}
	return false
}

// piecesOff is where `fleet pieces uninstall` (fleetd/pieces.py) records each uninstalled piece by name, under the fleet
// home's _global. Absent is the usual case: every piece installed. The verbs a piece serves are read from piecesTable,
// the running release's own table, so a release answers by its own table, not a stale record.
const (
	piecesOff   = "pieces/off.json"
	piecesTable = "fleetd/pieces.json"
)

type offPiece struct {
	Run string `json:"run"`
}

type piecesDoc struct {
	Pieces map[string]struct {
		Routes []string `json:"routes"`
	} `json:"pieces"`
}

// uninstalled names the piece, and the run that took it out, when the piece serving the argv's verb (the longest verb
// prefix of the release's table, as fleetd's pieces.route_owner reads it) is off; "" when none. A record or table that
// won't read is said and serves as installed: it must never stop `fleet pieces` itself.
func uninstalled(release, product string, args []string) (piece, run string) {
	global, err := envhome.GlobalDir()
	if err != nil {
		return "", ""
	}
	raw, err := os.ReadFile(filepath.Join(global, piecesOff))
	if err != nil {
		if !os.IsNotExist(err) {
			fmt.Fprintf(os.Stderr, "fleet front: %s does not read (%v); every piece serves as installed\n", piecesOff, err)
		}
		return "", ""
	}
	var off map[string]offPiece
	if err := json.Unmarshal(raw, &off); err != nil {
		fmt.Fprintf(os.Stderr, "fleet front: %s does not read (%v); every piece serves as installed\n", piecesOff, err)
		return "", ""
	}
	if len(off) == 0 {
		return "", ""
	}
	var table piecesDoc
	raw, err = os.ReadFile(filepath.Join(release, piecesTable))
	if err == nil {
		err = json.Unmarshal(raw, &table)
	}
	if err != nil {
		fmt.Fprintf(os.Stderr, "fleet front: %s does not read (%v); every piece serves as installed\n", piecesTable, err)
		return "", ""
	}
	owner := map[string]string{}
	for name, row := range table.Pieces {
		for _, prefix := range row.Routes {
			owner[strings.Join(strings.Fields(prefix), " ")] = name
		}
	}
	verb := matchRoute(func(w string) bool { _, ok := owner[w]; return ok }, product, args)
	row, ok := off[owner[verb]]
	if verb == "" || !ok {
		return "", ""
	}
	return owner[verb], row.Run
}

// serve runs a routed verb and only returns when its handler declined this spelling (runRouted answers not-yet).
func serve(release string, table *routeTable, product, verb string, domain routeDomain, args []string) {
	rest := args[len(strings.Fields(verb))-1:]
	if product == "fab" && verb == "fab settings" && os.Getenv("FLEETD_SOCK") == "" {
		// The native writer the compiled client runs dials FLEETD_SOCK or the home's default, so it asks the front.
		if front, err := table.frontSocket(); err == nil {
			os.Setenv("FLEETD_SOCK", front)
		}
	}
	handler, ok := routeHandlers[verb]
	if file, script := table.Scripts[verb]; ok && script && fabVerbs[verb] {
		// A release carrying no script for a verb the compiled client serves too (a try copy, scripts/try.py, ships its clients
		// and table only, as with bindHop) leaves the call to that client: `fab land`'s fabd forms then still answer.
		if _, err := os.Stat(filepath.Join(release, file)); err != nil {
			execFabc(release, args[1:], args)
			return
		}
	}
	if (product == "fab" || verb == "fleet pr") && !ok {
		if bindHop(release, verb, args) {
			computeBind(release, args)
		}
		if !fabBound() && table.hopReady(product, args) {
			// An unbound dispatch binds its project root here (computeroute.go); before 11-08 every such call refused
			// `no fabd bound`, and until 12-02 the binding was a Python start (fabd/routewrap.py --serve).
			computeServe(release, args)
		}
		execFabc(release, args[1:], args)
		return
	}
	if !ok {
		routeFail("%s routes %q here and this client has no handler; the door refuses that at mint", routesFile, verb)
	}
	service, ok := table.serviceFor("fleet")
	if !ok {
		routeFail("%s names no service for %s", routesFile, product)
	}
	socket, err := table.frontSocket()
	if err != nil {
		routeFail("%v", err)
	}
	timeout := service.timeoutFor(verb, rest)
	call := routeCall{socket: socket, timeout: timeout, verb: verb, release: release}
	if file, ok := table.Scripts[verb]; ok {
		call.script = filepath.Join(release, file)
	}
	outcome := handler(rest, call)
	if outcome.served {
		os.Exit(outcome.exit)
	}
	if outcome.miss == nil {
		if product == "fab" {
			// A fab read declined (no seat key, or a shape fleetd doesn't take) is this release's own fab client's:
			// it takes --key-file and says what it needs.
			execFabc(release, args[1:], args)
		}
		return // the handler declined this spelling: runRouted answers not-yet
	}
	// A connection the front dropped is a transport failure, not a refusal: the
	// front said nothing about the request. An idempotent verb is retried once,
	// because repeating it cannot apply anything twice; a verb that writes, or
	// one the table does not classify, is never retried and says its outcome is
	// unknown (task/12265: `fleet seat down` read a bare `read: EOF` under hub
	// load and succeeded on retry, and nothing could say whether the first try
	// had applied).
	if sock.IsTransportDrop(outcome.miss) && !sock.IsNativePostConnect(outcome.miss) {
		// A drop while the request was still going out cannot have run: the front
		// reads a whole frame before it dispatches. Say so instead of "unknown".
		var drop *sock.TransportDrop
		if errors.As(outcome.miss, &drop) && drop.Phase == "write" {
			outcome.miss = fmt.Errorf("%v; the request never reached the front, so nothing ran", outcome.miss)
		} else if idempotent(verb, domain) && !verbReadsStdin(verb, rest) {
			if retried := handler(rest, call); retried.served {
				os.Exit(retried.exit)
			} else if retried.miss == nil {
				if product == "fab" {
					execFabc(release, args[1:], args)
				}
				return
			} else {
				outcome.miss = fmt.Errorf("%v; retried once and the front dropped it again", retried.miss)
			}
		} else {
			outcome.miss = fmt.Errorf("%v; this verb writes, so it was NOT retried and its outcome is unknown: "+
				"check the seat's state before running it again", outcome.miss)
		}
	}
	hookcount.AppendDetail(socket, verb, "route_no_answer", outcome.miss.Error())
	fmt.Fprintf(os.Stderr, "fleet front: %s: %v\n", verb, outcome.miss)
	os.Exit(2)
}

// idempotent says repeating verb changes nothing, so a dropped connection may be
// retried. It is true only for a verb the table lists as a read and not as a
// write: a verb in neither list, or in both, is not idempotent, so the default
// is the safe side (task/12265).
func idempotent(verb string, domain routeDomain) bool {
	read := slices.Contains(domain.Reads, verb)
	write := slices.Contains(domain.WrittenBy, verb)
	return read && !write
}

// verbReadsStdin says the verb takes a body on stdin, which a retry cannot read
// again: the first try spent it. It mirrors the front's own readers (seat.go
// readsStdin) for the cli.run verbs, and is false for every other verb.
func verbReadsStdin(verb string, rest []string) bool {
	words := strings.Fields(verb)
	if len(words) < 2 || words[0] != "fleet" {
		return false
	}
	return readsStdin(append(words[1:], rest...))
}

// fabBound says this caller has a fabd: FABD_CLIENT_ROOT or FABD_SOCKET.
func fabBound() bool {
	return os.Getenv("FABD_CLIENT_ROOT") != "" || os.Getenv("FABD_SOCKET") != ""
}

// bindHops are the workflow verbs the compiled client serves for whatever fabd its call binds, and which the front binds by
// the project-root resolution (computeroute.go computeBind) when the caller binds none (11-08: both refused `no fabd bound`
// on every seat).
// The node verbs the compiled client binds with nodeBinding are here too, as power is: 11-14 (task/12200) `fab gc`, `fab disk`,
// `fab maint` and `fab want` refused `no fabd bound` from a project's checkout where `fab whoami` bound.
var bindHops = map[string]bool{"fab trunk": true, "fleet pr": true,
	"fab sleep": true, "fab down": true, "fab up": true, "fab whoami": true,
	"fab gc": true, "fab disk": true, "fab book": true, "fab wake": true, "fab want": true,
	"fab maint": true, "fab maint ask": true, "fab maint deny": true, "fab maint share": true, "fab maint sync": true}

// bindHop: a workflow call with no fabd bound and no client root of its own is bound here (computeBind); a help ask binds
// nothing. `fab trunk declare` is bound even when bound: its writer puts the declaration into the call's checkout, the one
// store every trunk reader reads, and fabd is only read (routewrap.py trunk_declare); straight to the client it reached fabd
// alone (11-27). That writer is still Python, so a release carrying no fabd/routewrap.py (a try copy, scripts/try.py) leaves
// a declaration to the client.
func bindHop(release, verb string, args []string) bool {
	declaring := verb == "fab trunk" && len(args) > 1 && args[1] == "declare"
	if !bindHops[verb] || asksHelp(args) || (!declaring && (fabBound() || slices.ContainsFunc(args, func(a string) bool {
		return a == "--client-root" || strings.HasPrefix(a, "--client-root=")
	}))) {
		return false
	}
	if !declaring {
		return true
	}
	_, err := os.Stat(filepath.Join(release, bindHopFile))
	return err == nil
}

// hopReady: the call's wrap is the front's dispatch normalizer (computeServe) and the call asks no help.
func (t *routeTable) hopReady(product string, args []string) bool {
	return !asksHelp(args) && t.wrapOf(product, args) == bindHopFile
}

// hostVerb is the verb word of a dispatch line: its first word, or a host-first line's (`fab NODE test|build`, `fab NODE -- CMD`).
func hostVerb(args []string) string {
	if len(args) == 0 {
		return ""
	}
	if fabVerbs["fab "+args[0]] {
		return args[0]
	}
	if len(args) > 1 && (args[1] == "test" || args[1] == "build" || args[1] == "run") {
		return args[1]
	}
	return "test"
}

// execFabc hands a routed fab verb to the compiled fabd client; `fleetc routes check`
// refused a release that routes one and carries none.
func execFabc(release string, rest, args []string) {
	if nativeCompute("fab " + args[0]) {
		// A help ask, or a call binding its own fabd, resolves nothing: its client straight from here (computeclient.go).
		if binary, argv, env, refusal, ok := computeDirect(release, append([]string{args[0]}, rest...), os.Environ()); ok {
			if refusal != "" {
				fmt.Fprintln(os.Stderr, refusal)
				os.Exit(2)
			}
			err := syscall.Exec(binary, argv, env)
			routeFail("cannot exec %s: %v", binary, err)
		}
		// An unbound call: its project, job or node read resolved here (computeroute.go), warm or cold, no Python start.
		computeNative(release, append([]string{args[0]}, rest...))
		return
	}
	binary := filepath.Join(release, fabcBinary)
	if _, err := os.Stat(binary); err != nil {
		routeFail("this release routes fab %s and carries no %s", strings.Join(args, " "), fabcBinary)
	}
	argv := append([]string{"fabc", args[0]}, rest...)
	err := syscall.Exec(binary, argv, os.Environ())
	routeFail("cannot exec %s: %v", binary, err)
}

// wrapOf is the hop a fab dispatch line takes, or "": the longest wraps entry made of the argv's leading words, else the
// host form's (hostWrap).
func (t *routeTable) wrapOf(product string, args []string) string {
	if wrap := t.Wraps[matchRoute(func(w string) bool { _, ok := t.Wraps[w]; return ok }, product, args)]; wrap != "" {
		return wrap
	}
	return t.hostWrap(product, args)
}

// hostWrap is the wrap of a host-first fab line, or "": `fab NODE test|build ARGS` and `fab NODE -- CMD` spell
// `fab test|build --host NODE ARGS`, so they take that verb's wrap (fabd/routewrap.py host_form). NODE is any word no
// route names, or a pin (`fab run`).
func (t *routeTable) hostWrap(product string, args []string) string {
	if product != "fab" || len(args) < 2 || strings.HasPrefix(args[0], "-") {
		return ""
	}
	if verb, _ := t.route(product, args[:1]); (verb != "" && verb != "fab run") || len(t.servedUnder("fab "+args[0])) > 0 {
		return ""
	}
	verb := ""
	switch {
	case args[1] == "test" || args[1] == "build" || args[1] == "run":
		verb = "fab " + args[1]
	case args[1] == "--" || strings.HasPrefix(args[1], "-") && slices.Contains(args[2:], "--"):
		verb = "fab test"
	}
	if nativeCompute(verb) && t.Routes[verb] == routeNew {
		// The native resolver owns pinned forms too. --serve normalizes the host argv.
		return bindHopFile
	}
	return t.Wraps[verb]
}

// unwrapped names each wrap that is not the hop for a fab verb routed here: a wrap that runs anything else ran an older
// release's verb as its child, and there is none. The hop is the front's own (computeServe), so no file is asked of the
// release; the client it execs is (unbuilt).
func (t *routeTable) unwrapped(release string) []string {
	var bad []string
	for verb, file := range t.Wraps {
		words := strings.Fields(verb)
		if len(words) < 2 || words[0] != "fab" || file != bindHopFile {
			bad = append(bad, verb+" (a wrap is the hop, "+bindHopFile+", for a fab verb)")
		} else if _, route := t.route(words[0], words[1:]); route != routeNew {
			bad = append(bad, verb+" (a wrap's verb routes here)")
		}
	}
	slices.Sort(bad)
	return bad
}

// followPin moves a door-pinned seat onto its pin before any routing: front-seats/<seat> names a release. A pin that
// exists and does not read fails loudly, never falling back: that seat would run code its pin says it is not.
func followPin(release string, table *routeTable, product string, args []string) {
	seat := os.Getenv("FLEET_CHAT_NAME")
	root := filepath.Dir(filepath.Dir(release))
	if seat == "" || strings.ContainsAny(seat, "/\x00") || seat == "." || seat == ".." ||
		filepath.Base(filepath.Dir(release)) != "releases" {
		return
	}
	if target, ok := pinTarget(filepath.Join(root, "front-seats", seat), root); ok {
		if target != filepath.Clean(release) {
			binary := filepath.Join(target, "bin", "fleetc")
			err := syscall.Exec(binary, append([]string{product}, args...), os.Environ())
			routeFail("seat %s is pinned to %s: %v", seat, target, err)
		}
	}
}

// pinTarget is the release a pin link names. A link to current follows the selection,
// which is what running here already is.
func pinTarget(link, root string) (string, bool) {
	raw, err := os.Readlink(link)
	if errors.Is(err, os.ErrNotExist) {
		return "", false
	}
	if err != nil {
		routeFail("pin %s is not a link: %v", link, err)
	}
	resolved := filepath.Clean(filepath.Join(filepath.Dir(link), raw))
	if resolved == filepath.Join(root, "current") {
		return "", false
	}
	if filepath.Dir(resolved) != filepath.Join(root, "releases") {
		routeFail("pin %s points outside the estate: %s", link, raw)
	}
	return resolved, true
}

// serveChatWait serves every spelling of `fleet chat wait`: the three flags the tree folds have no live path of their own, so
// the client's own handler refuses each by name and names the one that serves it (chatWaitFolded, client/cmd/fleet/chatfacts.go).
func serveChatWait(args []string, call routeCall) routeOutcome {
	return servedBy(runChatWait)(args, call)
}

// serveChatSearch serves `chat search <pattern> [--room R] [--seat S]
// [--since DUR|ISO] [--full] [--no-discharge]`. Any other spelling (a second positional,
// an unknown flag, --help) is declined: not in fleet 0.1 yet.
func serveChatSearch(args []string, call routeCall) routeOutcome {
	fields := map[string]any{}
	pattern := ""
	for i := 0; i < len(args); i++ {
		word := args[i]
		if word == "--" && pattern == "" && i+1 < len(args) {
			pattern = args[i+1]
			fields["literal"] = true
			i++
			continue
		}
		name, value, joined := strings.Cut(word, "=")
		switch name {
		case "--room", "--seat", "--since":
			if !joined {
				if i+1 >= len(args) {
					return routeOutcome{}
				}
				i++
				value = args[i]
			}
			fields[strings.TrimPrefix(name, "--")] = value
		case "--full":
			if joined {
				return routeOutcome{}
			}
			fields["full"] = true
		case "--no-discharge":
			// "Spend none of my rows": this search never discharges, so it already doesn't.
			if joined {
				return routeOutcome{}
			}
		default:
			if strings.HasPrefix(word, "-") || pattern != "" {
				return routeOutcome{}
			}
			pattern = word
		}
	}
	if pattern == "" {
		return routeOutcome{}
	}
	fields["pattern"] = pattern
	resp, err := callOp(call.socket, "", call.timeout, proto.Request{Op: "chat.search", Fields: fields})
	if err != nil {
		return routeOutcome{miss: err}
	}
	if !resp.OK {
		return routeOutcome{miss: errors.New(firstErr(nil, resp.Text()))}
	}
	data, err := chatAnswerOf(resp)
	if err != nil {
		return routeOutcome{miss: err}
	}
	chatPrint(data)
	return routeOutcome{served: true, exit: data.RC}
}

// serveChatVerify serves `chat verify [--room R]`: each row's key signature and signed payload, checked by fleetd, whose
// reader knows this machine's bot key (fleetd/chatread/signing.py). With no --room, fleetd names the caller's home room as
// a read does. Any other spelling has not moved.
func serveChatVerify(args []string, call routeCall) routeOutcome {
	fields := map[string]any{"client": chatClientFacts()}
	for i := 0; i < len(args); i++ {
		name, value, joined := strings.Cut(args[i], "=")
		if name != "--room" || fields["room"] != nil {
			return routeOutcome{}
		}
		if !joined {
			if i+1 >= len(args) || strings.HasPrefix(args[i+1], "-") {
				return routeOutcome{}
			}
			i++
			value = args[i]
		}
		if value == "" {
			return routeOutcome{}
		}
		fields["room"] = value
	}
	return chatOpAnswer(call, "chat.verify", fields)
}

// serveChatTransport serves `chat transport [status]`: the transport's state and the key census (fleetd/chatread/signing.py).
// Other transport subcommands are unknown.
func serveChatTransport(args []string, call routeCall) routeOutcome {
	if len(args) > 1 || len(args) == 1 && args[0] != "status" {
		return routeOutcome{}
	}
	return chatOpAnswer(call, "chat.transport", map[string]any{})
}

// chatOpAnswer is one keyed read op whose answer is lines, notes and an exit code.
func chatOpAnswer(call routeCall, op string, fields map[string]any) routeOutcome {
	resp, err := callOp(call.socket, "", call.timeout, proto.Request{Op: op, Fields: fields})
	if err != nil {
		return routeOutcome{miss: err}
	}
	if !resp.OK {
		return routeOutcome{miss: errors.New(firstErr(nil, resp.Text()))}
	}
	data, err := chatAnswerOf(resp)
	if err != nil {
		return routeOutcome{miss: err}
	}
	chatPrint(data)
	return routeOutcome{served: true, exit: data.RC}
}

// serveChatRead serves every spelling of `chat read`: chat's only writer is here, and a delivering read writes through fleetd.
func serveChatRead(args []string, call routeCall) routeOutcome {
	return servedBy(runChatRead)(args, call)
}

// runRoutes is `fleetc routes check`, `fleetc routes which WORD...` and `fleetc routes notyet [--json]`.
func runRoutes(args []string) {
	release, err := ownRelease()
	if err != nil {
		routeFail("%v", err)
	}
	if discovery(release, args) {
		return
	}
	table, err := loadRoutes(release)
	if err != nil {
		routeFail("%v", err)
	}
	if len(args) >= 1 && args[0] == "help-catalog" && (len(args) == 1 || len(args) == 2 && args[1] == "--uncached") {
		cache := cachedHelp{}
		if len(args) == 1 {
			cache = readHelpCache(release)
		}
		json.NewEncoder(os.Stdout).Encode(helpCatalogWithCache(table, release, cache))
		return
	}
	if len(args) > 0 && args[0] == "check" {
		bad := append(table.unserved(release), table.unwrapped(release)...)
		if len(bad) > 0 {
			fmt.Fprintln(os.Stderr, "fleetc routes: no way to serve: "+strings.Join(bad, ", "))
			os.Exit(1)
		}
		fmt.Printf("routes ok: %d served, %d not in fleet 0.1 yet\n", len(table.Routes), len(table.NotYet))
		return
	}
	if len(args) > 0 && args[0] == "notyet" {
		// This verb's answer IS the rows, `why` included, which the dispatch projection sheds (routeclient.py
		// DROPPED_ROW_KEYS). It reads the release's whole table; every other call keeps the projection.
		if whole := readWholeRoutes(release); whole != nil {
			table = whole
		}
		printNotYet(table, len(args) > 1 && args[1] == "--json")
		return
	}
	if len(args) > 0 && args[0] == "unbuilt" {
		printUnbuilt(table, release, len(args) > 1 && args[1] == "--json")
		return
	}
	if len(args) < 2 || args[0] != "which" {
		fmt.Fprintln(os.Stderr, "usage: fleetc routes check | notyet [--json] | unbuilt [--json] | help-catalog [--uncached] | which fleet|fab WORD...")
		os.Exit(2)
	}
	// An alias answers as the verb it runs as (`fleet eval status` is `lab eval status`), the dispatch's own one hop.
	product, words, _ := table.aliasOf(release, args[1], args[2:])
	verb, route := table.route(product, words)
	if table.notYetSpelling(product, words) {
		route = routeNotYet
	} else if table.retiredSpelling(product, words) {
		route = routeRetired
	}
	answer := map[string]string{"route": route, "verb": verb}
	if route == routeNotYet {
		answer["answer"] = notYetAnswer(verb, table.NotYet[verb].Successor)
		answer["owner"] = table.NotYet[verb].Owner
	} else if route == routeRetired {
		answer["answer"] = retiredAnswer(verb, table.Retired[verb].Successor)
		answer["owner"] = table.Retired[verb].Owner
	} else if service, ok := table.serviceFor(product); ok && route == routeNew {
		answer["service"] = service.Socket
	}
	out, _ := json.Marshal(answer)
	fmt.Println(string(out))
}

// printNotYet lists the release's not-yet spellings, one a line with its owner when known, or as the table's JSON.
func printNotYet(table *routeTable, asJSON bool) {
	if asJSON {
		out, _ := json.Marshal(table.NotYet)
		fmt.Println(string(out))
		return
	}
	names := make([]string, 0, len(table.NotYet))
	for spelling := range table.NotYet {
		names = append(names, spelling)
	}
	slices.Sort(names)
	for _, spelling := range names {
		if owner := table.NotYet[spelling].Owner; owner != "" {
			fmt.Printf("%s\t%s\n", spelling, owner)
		} else {
			fmt.Println(spelling)
		}
	}
	fmt.Printf("%d spellings not in fleet 0.1 yet\n", len(names))
}

// unbuiltRow is one spelling the table says this release serves but that has no way to be served: "routed, counted, never
// built". The same judgement `routes check` refuses a mint on, exposed as a list a reader can ask for. A spelling in
// routes.json `not_yet` is NOT here: its row already says no handler exists, and `routes notyet` prints it.
type unbuiltRow struct {
	Verb   string `json:"verb"`
	Reason string `json:"reason"`
}

// unbuilt lists every routed verb this client cannot reach, as {verb, reason}, sorted by verb. `unserved` is this list's
// verbs with their reasons folded into one string; both read the same judgement so they cannot disagree.
func (t *routeTable) unbuilt(release string) []unbuiltRow {
	var rows []unbuiltRow

	add := func(verb, reason string) { rows = append(rows, unbuiltRow{Verb: verb, Reason: reason}) }

	for verb, route := range t.Routes {
		if route != routeNew {
			add(verb, "routes "+strconv.Quote(route)+": a route is new, and a spelling with no handler yet is a not_yet row")
			continue
		}
		if _, later := t.NotYet[verb]; later {
			add(verb, "routes new and is not_yet")
			continue
		}
		if _, ret := t.Retired[verb]; ret {
			add(verb, "routes new and is retired")
			continue
		}
		if _, here := routeHandlers[verb]; (strings.HasPrefix(verb, "fab ") || verb == "fleet pr") && !here {
			if !fabVerbs[verb] && !nativeCompute(verb) {
				add(verb, "no route handler serves it")
			} else if nativeCompute(verb) {
				if info, err := os.Stat(filepath.Join(release, fabcBinary)); err != nil || !info.Mode().IsRegular() || info.Mode()&0111 == 0 {
					add(verb, "no executable "+fabcBinary)
				}
			} else if _, err := os.Stat(filepath.Join(release, fabcBinary)); err != nil {
				add(verb, "no "+fabcBinary)
			}
			continue
		}
		if _, ok := routeHandlers[verb]; !ok && !frontEntrances[verb] {
			add(verb, "no route handler serves it")
		}
	}
	for verb, file := range t.Scripts {
		_, here := routeHandlers[verb]
		if t.Routes[verb] != routeNew || !here || file == "" || strings.HasPrefix(file, "/") || slices.Contains(strings.Split(file, "/"), "..") {
			add(verb, "a script verb routes new to a handler here, and names a file inside the release")
		} else if info, err := os.Stat(filepath.Join(release, file)); err != nil || !info.Mode().IsRegular() || info.Mode()&0o111 == 0 {
			add(verb, "no executable "+file)
		}
	}
	slices.SortFunc(rows, func(a, b unbuiltRow) int { return strings.Compare(a.Verb, b.Verb) })
	return rows
}

// printUnbuilt prints `routes unbuilt`: every routed spelling with no way to be served, or the table's JSON.
func printUnbuilt(table *routeTable, release string, asJSON bool) {
	rows := table.unbuilt(release)
	if asJSON {
		out, _ := json.Marshal(rows)
		fmt.Println(string(out))
		return
	}
	for _, row := range rows {
		fmt.Printf("%s\t%s\n", row.Verb, row.Reason)
	}
	fmt.Printf("%d routed spellings with no implementation\n", len(rows))
}

// unserved names each routed verb this client cannot reach, as "verb (reason)": the mint's refusal, read from the same
// judgement `routes unbuilt` lists, so the two cannot disagree.
func (t *routeTable) unserved(release string) []string {
	var bad []string
	for _, row := range t.unbuilt(release) {
		if row.Reason == "no route handler serves it" {
			bad = append(bad, row.Verb)
		} else {
			bad = append(bad, row.Verb+" ("+row.Reason+")")
		}
	}
	return bad
}

// logFlushPatience is how long `chat log-flush` waits for the pass: the resident's timer may be mid-pass, and a pass after a
// restart reads every room whole once. The service's own deadline is for reads that answer in milliseconds.
const logFlushPatience = 120 * time.Second

// serveChatLogFlush serves `chat log-flush [--room R]`: the resident's journal flush pass (fleetd/chatread/flushwatch.py), the
// one its timer runs, so the verb and the timer share one cursor. fleetd parses the words and refuses what it does not take.
func serveChatLogFlush(args []string, call routeCall) routeOutcome {
	if call.timeout < logFlushPatience {
		call.timeout = logFlushPatience
	}
	return chatOpAnswer(call, "chat.log_flush", map[string]any{"args": append([]string{}, args...)})
}

// restoreJournalPatience is how long `chat restore-journal` waits: it reads the whole journal (386 MB on the hub, 11-08) and,
// applied, rewrites each room the bus lacks rows of, behind any flush pass already holding the flusher's lock.
const restoreJournalPatience = 600 * time.Second

// serveChatRestoreJournal serves `chat restore-journal [--apply]`: fleetd's restore of the bus from the journal
// (fleetd/chatread/restorejournal.py), the one its flush pass runs once a boot. fleetd parses the words and refuses what it does not take.
func serveChatRestoreJournal(args []string, call routeCall) routeOutcome {
	if call.timeout < restoreJournalPatience {
		call.timeout = restoreJournalPatience
	}
	return chatOpAnswer(call, "chat.restore_journal", map[string]any{"args": append([]string{}, args...)})
}

// movedHelp says this release has a handler for the verb, so a keyless help ask says where its usage is.
func movedHelp(verb string, domain routeDomain) bool {
	_, here := routeHandlers[verb]
	return here && verb != "fleet pr"
}
