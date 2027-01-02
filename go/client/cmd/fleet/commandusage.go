package main

import (
	"fmt"
	"strings"

	"github.com/akapug/fleet/client/internal/commandhelp"
	"github.com/akapug/fleet/client/internal/proto"
)

// commandUsage answers only a bare help selector, never a word in a message
// body or after --. Execution and authorization still belong to each handler.
func commandUsage(verb string, args []string) bool {
	if len(args) != 1 || args[0] != "--help" && args[0] != "-h" && args[0] != "help" {
		return false
	}
	usage := localUsage(verb)
	if usage == "" {
		return false
	}
	fmt.Print(commandhelp.Render(usage + "\n"))
	return true
}

// localUsage is the usage of a verb this client parses itself; "" for one whose service answers its help.
func localUsage(verb string) (usage string) {
	switch verb {
	case "fleet web read":
		usage = webReadUsage
	case "fleet programs":
		usage = programsUsage
	case "fab work clone":
		usage = workCloneHelp
	case "fab init-local":
		usage = initLocalUsage
	case "fleet door":
		usage = doorUsage
	case "fleet chat read":
		usage = "usage: fleet chat read [SEAT | --dm [SEAT] | --room ROOM] [--id ID[,ID]] [--last N] [--since N | --after ID] [--full] [--caught-up [--room ROOM]]\n" +
			"An agent reads a room one line a row, up to 500 characters of it; what is addressed to it stands whole. --full prints every row whole, --id ID --full one.\n" +
			"[n] numbers messages within one room and skips reactions. --json answers one object per row: id, room, from, at, text, reply-to, acts. It is not a time or wait cursor. --since N is a zero-based row offset including reactions.\n" +
			"Resume with --after ID using the exact row ID from the room's continuation command. For mentions, use fleet chat wait: confirming a ring advances the wake cursor, not the read cursor.\n" +
			"--dm alone is your inbox: your DM lane, then every row addressed to you in a room that you have not acked. A positional names a seat's DM lane, not a room. Use --room ROOM for a shared room.\n--caught-up MOVES your read position in every room you read (or the one --room names) to now and prints how many rows it passed over, by sender; it prints no row, and an ask among them stays yours to answer."
	case "fleet chat post":
		usage = "usage: fleet chat post [--idempotency-key KEY] [--room ROOM] [--dm SEAT] [--reply-to ID] [--hold-why design-fork|owner|large|in-progress] 'TEXT'\n--idempotency-key before the body binds one authenticated caller operation to the same body and room across process retries; changed requests refuse. Requires an upgraded signed-prepare handler; never falls back on an older server.\n--hold-why declares the allowed reason on a review HOLD verdict that names no cure sha; without it or a cure sha the post refuses.\nPass chat text on stdin or in single quotes (`<<'EOF'` or `'...'`). Use --stdin or --body-file PATH for a body, or -- before literal body flags. A service identity enrolled for it may name a foreign source with --foreign-service S --foreign-channel C --foreign-author A --foreign-id M [--foreign-owner OWNER]; a seat passing one is refused by name.\n" + tagsHowTo + "\nNothing is sent by help."
	case "fleet chat send":
		usage = "usage: fleet chat send ROOM TEXT...\nA seat's spelling of a post: the call goes out as `fleet chat post --room ROOM TEXT...`, the room its first word. A call that already names --room keeps it.\nNothing is sent by help.\n"
	case "fleet chat reply":
		usage = "usage: fleet chat reply ID TEXT... [--room ROOM]\nNothing is sent by help.\nAnswers one row, in the room where it stands.\nexample: fleet chat reply 39fcb662cf24 'yes, it is on main'"
	case "fleet chat dm", "fleet dm":
		usage = "usage: fleet chat dm SEAT 'TEXT'   (a text with quotes, brackets or more than a line: fleet chat dm SEAT <<'EOF')\n       fleet chat dm [SEAT] --read [--last N]\n" + askHowTo + "\n" + dmRepliesHowTo + "\nNothing is sent by help."
	case "fleet chat pending":
		usage = "usage: fleet chat pending [--seat SEAT] [--outbound]\nThe rows you owe an answer to, each with the command that ends it, then one line counting what YOU SENT; --outbound lists those. Read your whole inbox with fleet chat read --dm; list shared rooms with fleet chat rooms.\nexample: fleet chat pending"
	case "fleet chat join":
		usage = "usage: fleet chat join [--seat S] [--room R]\nPuts this seat on the chat roster, and in ROOM when one is named. Nothing joins by help."
	case "fleet chat rooms":
		usage = "usage: fleet chat rooms [--show-last]\nThe shared rooms on this host; --show-last adds each room's newest row.\nexample: fleet chat rooms --show-last"
	case "fleet chat wait":
		usage = "usage: fleet chat wait [--seat S] [--room R] [--ambient] [--timeout SECONDS] [--follow [--once]] [--bundle SECONDS] [--replace ROTATES your wait (an older wait of this seat stands down), needing seats.manage when --seat names another seat] [--down RETIRES this seat's wait and arms nothing, or with --waiter PID:START ONLY the wait of that one process incarnation, the one a census record judged]\n" +
			"Claude Code arms none: Fleet waits for it (setting chat.hook_wait). Every other program arms as `fleet seat boot-brief` says: " +
			"`fleet chat wait --seat S` as a harness background task (a Bash run_in_background task where the harness has one). It stays up through your working " +
			"turns, whose tool-boundary hook hands you each row, and prints and exits only to wake you idle (or for a row the hook " +
			"left past the 300 s busy-hook window); the exit is the wake, so re-arm once per wake.\n" +
			"--follow streams each row as it comes instead of exiting, under the harness's own streaming task (a Monitor on Claude Code); nothing in Fleet asks for it. " +
			"It is refused (follow_not_this_seats_beacon) for a program that is not Claude Code, and (no_reader) unless a streaming reader takes its output: never arm it as a " +
			"Bash background redirect, whose file is read only on exit and a follower never exits.\n" +
			"--bundle SECONDS holds plain rows and names them in one line (whole ids, senders and first words, for fleet chat read --id) that many seconds after the first, " +
			"with the next urgent row, or a minute before a Monitor ends; the owner's rows, DMs (not an [FYI] or a [NO REPLY]), asks of you, answers to you and [P0] come at once. The recipe of a Claude Code lead or expert has it.\n" +
			"Is my beacon armed? fleet beacons --seat SEAT --json reports the seat's verdict (covered, WAKING, DEAF, RESTING or UNPROVEN), " +
			"each live waiter's pid and state, and whether its output reaches a reader (a blind sink proves it refutes), and it changes " +
			"nothing. pgrep/ps are not a census: they match shell wrappers and other seats' waiters."
	case "fleet chat ack":
		usage = "usage: fleet chat ack ID [ID ...] [done|blocked] [--reply ROWID|--sha SHA|--task ID] [--note TEXT]\nMarks rows sent to you as handled (done by default). A done on an [ACT] ask needs one of --reply, --sha or --task, and closes one ask.\nNothing is acked by help.\nexample: fleet chat ack 39fcb662cf24 done"
	case "fleet chat react":
		usage = "usage: fleet chat react ID EMOJI [--room R] [--no-ack] [--sha SHA] [--task ID] [--reply ROWID] [--seat S]\nToggles a reaction (literal emoji or :shortcode:) on a chat or DM row, and settles addressed non-[ACT] rows as done unless --no-ack is set (an [ACT] ask still requires --sha/--task/--reply to settle). Nothing is reacted by help.\nexample: fleet chat react 39fcb662cf24 :eyes:"
	case "fleet chat redact":
		usage = "usage: fleet chat redact ID --because TEXT\nReplaces the row's body with a tombstone in the store, delivery queues, caches, indexes, and journal, keeping the row id and recording who redacted and why. Nothing is redacted by help."
	case "fleet chat search":
		usage = "usage: fleet chat search [PATTERN] [--room R] [--seat S] [--since DUR|ISO] [--until DUR|ISO] [--count seat,day] [--limit N] [--full] [--meaning]\n--room LINE:ROOM sends words to that joined home for exact search. Add --meaning to send them for a separate ranked meaning search instead.\nWith --room or --seat, omit PATTERN or use . for all matching rows. Put -- before a literal pattern, including . or one starting with -. Search changes nothing. --until drops every row at or after that instant; --count seat,day prints one line per seat and day over ALL matching rows, past the read budget, and a total; --limit N is this client's own cap on the lines it prints, and never drops the total.\nexample: fleet chat search 'joined tree' --since 2h"
	case "fleet chat verify":
		usage = "usage: fleet chat verify [--room R]\nRecomputes each row's signed payload and checks its key signature, a bot row's under this machine's key; exits 1 on any MISMATCH or BAD-SIG, 3 (UNKNOWN) when a row could not be read. Verify changes nothing."
	case "fleet chat transport":
		usage = "usage: fleet chat transport [status] | ack --profile NAME | ack --all ACKS every profile (a write of the old release's state)\nstatus prints the transport's state and the key census and exits 1 on DEGRADED, 3 on UNKNOWN; ack is the old release's. Help changes nothing."
	case "fleet chat log-flush":
		usage = "usage: fleet chat log-flush [--room R]\nWRITES the rooms' new rows to the disk journal, as fleetd's own flush timer does every chat.log_flush_interval_s; bare, it also checks signing and records the flush's health, and --room R flushes that room alone. Help flushes nothing."
	case "fleet chat retire-rooms":
		usage = "usage: fleet chat retire-rooms [--apply WRITES the retirement] [--idle-days N] [--json]\nRuns the resident garbage collector's retire-rooms step; without --apply it reports what would be retired and changes nothing. Help retires nothing."
	case "fleet chat restore-journal":
		usage = "usage: fleet chat restore-journal --positions | --apply WRITES the rebuild\nRebuilds pre-wipe room history from the disk journal, as fleetd does once a boot: each room gets the journal rows it lacks above a marker row, its live rows kept below. --positions reads only: which agents may hold asks a restart hid. Bare, it writes nothing. Help restores nothing."
	case "fleet chat seat rename":
		usage = "usage: fleet chat seat rename OLD NEW [--key K] [--dry-run]\nNothing is renamed by help."
	case "fleet chat seat disown":
		usage = "usage: fleet chat seat disown SEAT SESSION\nNothing is disowned by help."
	case "fleet map":
		usage = "usage: fleet map <query...> [--budget N] [--source S]... [--project P] [--region project:P|lanes:P] [--json]\n" +
			"       fleet map --trailhead [PROJECT] [--json] | fleet map --regions [--project P] [--json]\n" +
			"The agent map: one wide, shallow net over the store, tasks, journals, docs, chat rooms, cv and the verbs; addresses only. Help reads nothing."
	case "fleet loop":
		usage = "usage: fleet loop [SEAT] [--session ID] [--W N] [--F N] [--G N] [--M N] [--json]\n" +
			"One seat's context loop from its own transcript: requests, compactions, what every request re-sends, the inject budgets and a replay at another window. No SEAT lists the seats. Help reads nothing."
	case "fleet land meter":
		usage = "usage: fleet land meter [--json]\n" +
			"The land pass: task rows named by new commits on main, rows of gone seats, and the release lag against its own band (land.meter.history_*). Landings are counted by `fleet q lands`. Help reads nothing."
	case "fleet land lease":
		usage = "usage: fleet land lease pass SEAT [--fix TEXT] [--because TEXT]\n" +
			"       fleet land lease release [--because TEXT]\n" +
			"The live holder of the BNW lease (land.bnw_lease) hands it to one enrolled seat, or ends it. A pass keeps granted_by and expires, drops skips (only identity.add grants them again) and records who passed it to whom; any other seat is refused, naming the holder. Help reads nothing."
	case "fleet notify", "fleet notify push":
		usage = "usage: fleet notify push --title T [--kind K] [--priority P] [--dry-run]    (the body on stdin)\n" +
			"One push to the owner's phone (ntfy, and Telegram when bound). K is what he is asked to see (decision, release, login, storm, milestone, notice; none: unnamed): notify.phone_kinds decides which kinds reach the phone, any other is held for the digest (fleet q pushes), and every push is recorded. Exit 0 only when a transport (or the digest) accepted it, 1 with the reason when none did; --dry-run says whether a transport is configured and sends nothing. Needs events.append, which every seat and enrolled unit holds. Help reads nothing."
	case "fleet proxywatch addr":
		usage = "usage: fleet proxywatch addr [--json] [--configs]\n" +
			"       fleet proxywatch addr --restart SEAT\n" +
			"What the address watcher did: each local address that left this node, the seat proxies that held a socket on it, and what each restart answered. --configs also names the seat proxies whose upstream socket is unbounded. --restart SEAT restarts one seat's unit-backed proxy now. Help reads nothing and restarts nothing."
	case "fleet proxywatch proof":
		usage = "usage: fleet proxywatch proof SEAT [--json]\n" +
			"A proxy seat's runtime proof and canary result from the proxywatch pass's record; read-only, sends no request. Exit 0 only when the proof passes, 1 naming what missed, 3 when the record does not read. Help reads nothing."
	case "fleet q":
		usage = "usage: fleet q [PROJECTION [FILTER...]]\n" +
			"One read over fleetd's kernel (docs/bones.md): no PROJECTION lists them with owner and cursor; events [--since SEQ] [--type PREFIX] [--full], subscriptions, obligations [--all] and sources are the kernel's own. waits ranks every blocking wait over 10 minutes, longest first, from records fleet already keeps [--min S] [--hours H] [--seat S] [--json]. trace draws a period as one Chrome Trace Event JSON document (Perfetto, chrome://tracing) from records that already exist, no text [--since T] [--until T] [--seat S ...] [--session SEAT=ID ...] [--json]. Help reads nothing."
	case "fleet seat list":
		usage = "usage: fleet seat list [--all] [--review ROW | --missing-paths] [--json]\nBare, retired seats (Gone and Archived) are left out and counted on one closing line; --all lists every seat, --json included.\nWith --review, the existing seat list adds one review-context reason per seat. Missing canonical context is UNKNOWN, never eligible.\nWith --missing-paths, audit only canonical records under the serving state root: name missing recorded directory/config_home paths without importing seats or reading config contents. Remote paths are explicitly unchecked. Exit 1 on missing/invalid paths or an unreadable audit. Existing external homes remain supported. Help is local."
	case "fleet seat model":
		usage = "usage: fleet seat model [<seat> [<model>]] [--dry-run] [--json]\nBare, each seat's recorded launch model beside the model its transcript says it runs; a mismatch is flagged. With a seat and a model, the model is recorded as the seat's launch model, so relaunch, rehome and wake resume on it, and applied live when the window it moves to holds the session's tokens, else at the session's next compact boundary. Nothing is changed by help."
	case "fleet seat names":
		usage = "usage: fleet seat names [--check] [--json]\nEvery seat beside its canonical <project>-<family> name, read from its record (project, and the model-family word seats.name_families gives its model, upstream model, family, provider or harness: a Morph seat on morph-kimik31 is <project>-kimi, since Morph is a provider and the provider, account and exact model stay on the record), with -2, -3 only for a second seat of one family in a project. A Claude agent is named after its area, <project>-<area>-claude: no number is proposed for one, and a new one without an area is refused (fleet seat add --test takes any name). --check prints seats off the pattern as <current>: differs from pattern <canonical> (kept), owner-chosen names set with fleet seat rename as KEPT (not drift), and a seat whose canonical cannot be built as <current> -> UNKNOWN (<why>); nothing renames an existing seat, and --check exits 1 only when drift or UNKNOWN exists. fleet seat add, a seat's first fleet seat spawn and fleet chat seat rename refuse a new name off the canon. Help reads nothing."
	case "fleet chat council", "fleet chat council-abort", "fleet chat council-status", "fleet chat verdict", "fleet chat reveal":
		usage = "usage: fleet chat council    (consolidated into `fleet chat meld`)\n" +
			"The sealed vote this command carried is gone (owner, 11-06), and the spellings that served it -- council, council-abort, council-status, verdict, reveal -- all answer the same fold refusal. A team that meets as a council sets meeting.style=council in its project settings, and the meld runs it: `fleet chat meld standing PEER` opens the pair's room, `fleet chat meld invite SEATS TOPIC --tip SHA` invites several. The old vote's records are kept unchanged in <global>/councils/<room>.jsonl; nothing removes them. Help is local."
	case "fleet chat standup":
		usage = "usage: fleet chat standup    (consolidated into `fleet chat meld invite`)\n" +
			"One preset of the meld genus, not a command with its own process: a standing meeting is `fleet chat meld invite PEER[,PEER...] TOPIC`, which invites several seats to one room. Nothing is read, posted or invited by help. Help is local."
	case "fleet chat seats", "fleet chat roster":
		usage = "usage: fleet chat seats [--all] [--room R]\n       fleet chat seats --for <tip|meld room|review row> [--json]\nBare, the roster: each seat's presence, the rows addressed to it it has not been shown (pending), its home room and status; --all shows absent seats. fleet chat roster is the same.\nWith --for, each seat of the review's project with \"can take it\" or the one reason it can't: unreachable, busy, helped write it, or same AI family as the author.\nUnreachable and contributor refuse; busy and same family are shown and do not refuse. A meld invite with --tip refuses on the same answer. Help is local.\nexample: fleet chat seats --all"
	case "fleet chat claims":
		usage = "usage: fleet chat claims [--json]\nThe live lease board: each held resource, its holder, the seconds left on its lease and its fence, with a mark when the holder is dead (STALE, and the release that clears it) or unprovable (UNKNOWN, not releasable). The `lease` field is YOUR OWN token, shown only on rows this seat holds. --json is the same rows without the token. Help is local and reads nothing."
	case "fleet chat machine-key":
		usage = "usage: fleet chat machine-key\nPrints this Fleet's PUBLIC machine key, 64 letters and digits. Give it to a friend whose Fleet works in the same shared room: with it in chat.room_machines there, a question of yours says whose machine it comes from, and one that was changed on the way reaches no agent. The secret half stays here and is never shown. Help is local and reads nothing."
	case "fab task standdown":
		usage = commandhelp.StanddownUsage
	case "fab task place":
		usage = commandhelp.PlacePage
	case "fleet tuning":
		usage = "usage: fleet tuning [--json] [--dry]\n" +
			"Each bracketed knob (fleetd/defaults/tuning-brackets.json plus the tuning.overlay_file overlay): its live value and source, its strict and loose edges (PROVEN or UNPROVEN), the sensors that fire, and the next value a move would try. A read: it posts nothing and writes nothing. --install-timer is refused by name (the door renders fleet-tuning-watch from routes.json timers.tuning). Help reads nothing."
	case "fleet settings":
		usage = "usage: fleet settings get [KEY] | explain [KEY] | search WORDS... | history [KEY] [--last N]\n       fleet settings [--json]\n       fleet settings set KEY [--add WORD]... [--drop WORD]... --because TEXT [--until TIME]\n       fleet settings set KEY VALUE --because TEXT [--until TIME] [--replace] [--held-by HOLDER | --accept-loss WHY]\n       fleet settings revert KEY --because TEXT [--default] [--held-by HOLDER | --accept-loss WHY]\nAlone it lists the choices a person makes, by group, each in one sentence with its version; get lists every key.\nrevert puts back the value set before, when a write had set one; --default gives the shipped default.\n--until TIME (a span like 30m or an ISO instant) makes the write a dose: the clock reverts the key to its prior value, or the default, at the deadline.\n--add and --drop change those words of a list and no other word, and the list keeps its end.\nA VALUE is the whole list: one that takes out words another writer put there, or their end, is refused with the --add line to use; --replace writes it anyway.\nA write taking a key off the values that hold its duty (fleet settings explain KEY) names a live holder or accepts the loss.\nsearch finds a key by words in its name or description; bare explain lists every key with its description.\nhistory lists the writes fleet's and fab's settings ledgers recorded, merged by time, each naming its store; KEY may be a dotted prefix.\nNative diff and revert --all are not served; revert each key separately.\nHelp is local and grants no write authority."
	case "fleet session doctor":
		usage = "usage: fleet session doctor <sid-prefix>\nHelp is local."
	case "fleet store doctor":
		usage = "usage: fleet store doctor [--fix]\nHelp is local."
	case "fleet stale sweep":
		usage = "usage: fleet stale sweep [--dry-run] [--apply] [--quiet] [--json] [--ensure-timer]\n       fleet stale doctor\n  One housekeeping pass over the open task rows: every row untouched past 3 days (259200s) is named in ONE\n  digest per owner, posted to the alerts room, each line proposing a disposition (CONCUR keeps the row, OVERRULE\n  says why). The pass writes no ledger row: it proposes and never cancels, closes or claims. --dry-run decides and\n  writes nothing; --apply is the default; --quiet records the pass without posting. --ensure-timer reports the\n  cadence the door renders (routes.json timers.stale); nothing installs itself here.\nHelp is local."
	case "fleet offpeak":
		usage = "usage: fleet offpeak [--json] | --apply [--json] | --install-timer\n  Each gated seat provider's OPEN or CLOSED state now, the next change in UTC, and whether its proxy config agrees.\n  --apply writes or removes the marked `disabled:` line in each seat proxy's config.yaml (a close needs no clock\n  proof; an open does). The vendor windows live in offpeak.vendors for the gated deepseek-direct block.\nHelp is local."
	case "fleet landproj":
		usage = "usage: fleet landproj [--tick | --force | --status] [--json]\n  Whether fleet's land view is current: fleetd's land meter folds every land and keeper verdict on the kernel's own\n  clock (every 120 s), so --tick and --force write nothing and report its last pass; --status prints OK or\n  UNKNOWN with its age against 600 s. `fleet land meter` has the numbers.\nHelp is local."
	}
	return usage
}

const tagsHowTo = `Open a row with a tag and the door seals it, so readers act on the form, not your prose: <say>text</say> | <fact kind="landed" about="tip:SHA"/> | <claim about="task/N" state="taken"/> | <ask of="SEAT" wants="verdict:tip:SHA">text</ask> | <verdict re="ROWID" is="agree">text</verdict> | <finding breaks="verdict:tip:SHA" affects="PATH">text</finding>. A row that fails a check goes out as plain speech with a note.`

// askHowTo and doneHowTo are the two moves a newcomer could not find from any help (fleet/naive5 tasks 5
// and 12): asking a seat a question, and saying your work is ready for review. Each names a served verb.
const askHowTo = "Ask a seat a question: fleet chat dm SEAT '[ACT] which room gets the test results?' " +
	"([ACT] keeps it owed until SEAT answers; fleet chat pending shows it)."

const dmRepliesHowTo = "Where the answer arrives: a DM to a live seat that does not lead [FYI] goes to your pair's standing room " +
	"(meld-0-standing-..., the send names it) and SEAT answers there; an [FYI] row, or one to a seat that isn't live, stays a row in " +
	"SEAT's DM lane. Either way your inbox, " +
	"fleet chat read --dm, lists the answer with its room. --read with SEAT shows what was sent to that seat."

// tasksHowTo answers "where are the tasks?" (fleet/naive-r5). A task's home is fab (`fab task`); `fleet task` is the same verb
// through routes.json's alias row (naive r7 task 11), and `fleet step` creates the row.
const tasksHowTo = "Tasks: fab task list | fab task show ID | fab task handoff ID SEAT (fleet task is the same verb); " +
	"fab task add TITLE --act TEXT --due WHEN mints one, and fleet step task/N --act TEXT --due WHEN files a step on a known id."

const doneHowTo = "Done, review please: fleet chat meld invite REVIEWER 'review TOPIC' --tip SHA prints the ROOM; then post your side:\n" +
	"  fleet chat meld agree ROOM SHA --author --bar 'main no redder' --falsifiers 'unit tests' --findings none\n" +
	"  (SHA is the full 40-hex commit; --falsifiers names at least one class, and 'none' is refused; --next, left off, names the room's reviewers).\n" +
	"  The reviewer runs the same line without --author. Either side runs agree from a checkout that has SHA, or from any folder\n" +
	"  once fabd holds SHA (a `fab test --repo DIR` of that commit ships it); fleet chat meld status then says state=agreed."

func chatRefusal(op string, fields map[string]any, reply proto.Response) string {
	text := reply.Text()
	if op == "chat.read" && reply.Error == "not_your_lane" {
		if _, ok := fields["positional"].(string); ok {
			text += "; a positional names a seat's DM lane, not a room; for a shared room use `fleet chat read --room ROOM`"
		}
	}
	return strings.TrimSpace(text)
}
