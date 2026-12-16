// fleetd/hooks/rungs/chat_delivery.py as a hosted rule: the tool boundary's chat delivery, answered here only where the
// Python rung's own published answer proves what it would say (meld-1795747162). Python stays the one renderer: this
// rule never says a chat line, and any call it cannot prove quiet goes to Python whole.
//
// Python's exits, in its order, and what this rule does with each:
//   noseat     no seat and no FLEETD_KEY_FILE a native context could name one by: abstain, as Python returns None.
//   held       the rest record is the one the entry says the hold read (absent, or that file unchanged), else the call
//              is Python's (`not_moved:chat-delivery.rest`). Read as a rest, the call is Python's too: a resting seat is
//              still said its lead's HOLD, STOP and [ACT] rows (`hold.admits`, incident 11-27 13:55Z). Only an entry a
//              native publisher wrote with no Python front carries a rest's quiet: no owed row the rest may admit, so
//              the call abstains with no beat (a subagent's or a sessionless boundary abstains on any such quiet).
//   (beat)     every call past the hold touches the seat's seen file: the `touch_seen` effect, on every answer below.
//   sidechain  a subagent's boundary: abstain when the echo's unswept span holds no line that may be an owner text
//              (`saecho.pending`); else abstain with the `saecho_sweep` effect, the native port of Python's
//              `saecho.sweep` after-work (same cursor file, flock and DM rows).
//   nosession  the conversation has no chat session: abstain.
//   deliver    a call whose tool result may have shown the seat chat rows is Python's (`boundary.discharge` crosses
//              what it showed). The rule runs discharge's own tests up to the first room it would read (`discharges`):
//              a call that is no whole same-estate `chat read` the harness showed, past `pull_delivery.hook_shown` or
//              its byte cap, that shows no row id, or that names only rooms with no log, crosses nothing, exactly as
//              Python's returns 0 there. Otherwise abstain only on the entry's `quiet`: Python's last pass said nothing and owed no after-work, the
//              room logs' heads are the ones it read before that pass, and the host's clock is before `valid_until`.
//
// The entry (`chatdelivery.entry`) is the one Python wrote for this conversation. It is answered from only while its
// `seat_until` holds, for the same FLEETD_KEY_FILE, the same chat dir, and (when no native context joined the caller)
// the same seat `seat.of` reads here; any other entry, or none, defers.
import type { ChatDeliveryEntry, Effect, Facts, Host, Json, RungDescriptor, Verdict } from "../host.d.ts";

export const descriptor: RungDescriptor = {
  id: "chat-delivery",
  events: ["PostToolUse", "PostToolUseFailure"],
  phase: "judge",
  cost: "cheap",
  facts: [
    "seat.of",
    "env:FLEETD_KEY_FILE",
    "payload:agent_id",
    "payload:tool_name",
    "payload:tool_input",
    "chatdelivery.entry",
    "chatdelivery.rest",
    "chatdelivery.heads",
    "saecho.pending",
    "payload:session_id",
    "payload:transcript_path",
    "payload:agent_transcript_path",
    "payload:tool_response",
    "setting:pull_delivery.hook_shown",
    "setting:pull_delivery.hook_shown_bytes",
    "path.stat",
  ],
  effects: ["touch_seen", "saecho_sweep"],
};

const ABSTAIN: Verdict = { kind: "abstain" };
/** The tools whose result `boundary.tool_result` reads for a chat read the seat was shown. */
const SHOWN_TOOLS = ["Bash", "Monitor"];

function defer(why: string): Verdict {
  return { kind: "cannot_decide", why: "not_moved:chat-delivery." + why };
}

function nonEmpty(value: Json | undefined): string | null {
  return typeof value === "string" && value !== "" ? value : null;
}

function isObject(value: Json | undefined): value is { readonly [key: string]: Json } {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

// ---- `boundary.discharge`'s tests, in its order, up to the first room it reads ----

const PUNCT = ";&|<>()";
const SPACE = " \t\r\n";
/** Marks a harness leaves in a result it did not show whole (`boundary.HIDDEN`). */
const HIDDEN = [
  "<persisted-output>", "</persisted-output>", "<truncated-output>", "</truncated-output>", "Output too large (",
  "Full output saved to: ", "(output truncated", "exceeds maximum allowed tokens",
];
const CLI_NAMES = ["fleet", "fab"];
/** `boundary.SHOWN_IDS`: a rendered row's index and the first `read.ID_SHOWN` (8) hex of its id. */
const SHOWN_ID = /\[\d+\] +[0-9a-f]{8}/;
const LABELLED = /^fleet chat \[([^\]]+)\] /gm;

/** `shlex.shlex(command, posix=True, punctuation_chars=";&|<>()")` with `whitespace_split` and no commenters; null where
 *  it raises ValueError (an open quote, a trailing escape). */
function shlexWords(s: string): string[] | null {
  const out: string[] = [];
  let i = 0;
  while (i < s.length) {
    const c = s[i];
    if (SPACE.includes(c)) {
      i++;
      continue;
    }
    if (PUNCT.includes(c)) {
      let j = i;
      while (j < s.length && PUNCT.includes(s[j])) j++;
      out.push(s.slice(i, j));
      i = j;
      continue;
    }
    let word = "";
    while (i < s.length && !SPACE.includes(s[i]) && !PUNCT.includes(s[i])) {
      const ch = s[i];
      if (ch === "'") {
        const end = s.indexOf("'", i + 1);
        if (end < 0) return null;
        word += s.slice(i + 1, end);
        i = end + 1;
      } else if (ch === '"') {
        i++;
        let closed = false;
        while (i < s.length) {
          const d = s[i];
          if (d === '"') {
            closed = true;
            i++;
            break;
          }
          // Inside double quotes an escape only escapes the quote and itself; before anything else it stays.
          if (d === "\\" && i + 1 < s.length && (s[i + 1] === '"' || s[i + 1] === "\\")) {
            word += s[i + 1];
            i += 2;
            continue;
          }
          word += d;
          i++;
        }
        if (!closed) return null;
      } else if (ch === "\\") {
        if (i + 1 >= s.length) return null;
        word += s[i + 1];
        i += 2;
      } else {
        word += ch;
        i++;
      }
    }
    out.push(word);
  }
  return out;
}

/** Python's truthiness of a JSON value. */
function pyTruthy(v: Json | undefined): boolean {
  if (v === undefined || v === null || v === false || v === 0 || v === "") return false;
  if (Array.isArray(v)) return v.length > 0;
  if (typeof v === "object") return Object.keys(v).length > 0;
  return true;
}

function basename(p: string): string {
  const at = p.lastIndexOf("/");
  return at < 0 ? p : p.slice(at + 1);
}

/** `boundary.read_argv`: one same-estate read pipeline's words after the CLI's name, or null. */
function readArgv(raw: string): string[] | null {
  const command = raw.split("\\\n").join("");
  if (command.includes("\n") || command.includes("$") || command.includes("`")) return null;
  const words = shlexWords(command);
  if (words === null) return null;
  if (words.some((w) => w !== "" && w !== "|" && Array.from(w).every((c) => PUNCT.includes(c)))) return null;
  const stages: string[][] = [[]];
  for (const w of words) {
    if (w === "|") stages.push([]);
    else stages[stages.length - 1].push(w);
  }
  if (stages.some((st) => st.length === 0)) return null;
  for (const stage of stages.slice(1)) {
    const name = basename(stage[0]);
    const args = stage.slice(1).join(" ");
    if (name === "cat" && stage.length === 1) continue;
    if ((name === "head" || name === "tail") && /^(?:-\d+|-[nc] ?[+-]?\d+|--(?:lines|bytes)=?[+-]?\d+)$/.test(args)) continue;
    if (name === "cut" && /^-[cbf] ?[\d,\-]+$/.test(args)) continue;
    return null;
  }
  const argv = stages[0];
  if (!CLI_NAMES.includes(basename(argv[0]))) return null;
  const rest = argv.slice(1);
  if (rest[0] !== "chat" || rest[1] !== "read" || rest.some((w) => w === "--help" || w === "-h" || w === "--follow")) {
    return null;
  }
  return rest;
}

function utf8Bytes(s: string): number {
  let n = 0;
  for (const ch of s) {
    const cp = ch.codePointAt(0) ?? 0;
    n += cp < 0x80 ? 1 : cp < 0x800 ? 2 : cp < 0x10000 ? 3 : 4;
  }
  return n;
}

/** `pk.slug(s)` (cap 60). */
function slug(s: string): string {
  const cut = s.replace(/[^A-Za-z0-9_-]/g, "-").replace(/^-+|-+$/g, "").toLowerCase();
  return Array.from(cut).slice(0, 60).join("") || "default";
}

/** Whether `boundary.discharge` could cross a row for this call: false only where its own tests prove it returns 0
 *  before it reads a room's cursors. A room it would read (one with a log), the seat's own room, a dm lane, or a label it
 *  cannot place is Python's. */
function discharges(host: Host, command: string, chatDir: string, seat: string): boolean {
  const words = readArgv(command);
  if (words === null) return false;
  const resp = host.fact("payload", "tool_response");
  let text: Json | undefined;
  let stderr: Json | undefined = "";
  if (isObject(resp)) {
    if (pyTruthy(resp.persistedOutputPath) || pyTruthy(resp.interrupted) || pyTruthy(resp.truncated)) return false;
    text = resp.stdout;
    stderr = "stderr" in resp ? resp.stderr : "";
  } else if (typeof resp === "string") {
    text = resp;
  } else {
    return false;
  }
  if (typeof text !== "string" || typeof stderr !== "string") return false;
  if ([text, stderr].some((part) => HIDDEN.some((mark) => part.includes(mark)))) return false;
  if (host.fact("setting", "pull_delivery.hook_shown") === false) return false;
  const cap = Number(host.fact("setting", "pull_delivery.hook_shown_bytes"));
  if (utf8Bytes(text) + utf8Bytes(stderr) > cap) return false;
  if (!SHOWN_ID.test(text)) return false;
  // `_named_rooms`: a read of another seat's lane shows this seat nothing.
  const named: string[] = [];
  for (let i = 0; i < words.length; i++) {
    const w = words[i];
    if (w === "--seat" && i + 1 < words.length && words[i + 1].toLowerCase() !== seat.toLowerCase()) return false;
    if (w === "--room" && i + 1 < words.length) named.push(words[i + 1]);
    else if (w.startsWith("--room=")) named.push(w.slice("--room=".length));
  }
  if (words.includes("--dm") || words.includes("--seat")) return true;
  if (words.includes("--id")) {
    LABELLED.lastIndex = 0;
    for (const m of text.matchAll(LABELLED)) {
      if (m[1] === "dm") return true;
      named.push(m[1]);
    }
  }
  if (named.length === 0) return true;
  for (const name of named) {
    if (!name) continue;
    const key = slug(name);
    if (key.startsWith("dm-")) return true;
    if (host.fact("path.stat", { path: chatDir + "/" + key + ".jsonl", follow: true }).exists) return true;
  }
  return false;
}

/** A resting seat's boundary: silent where the entry's quiet holds (a subagent's boundary or a conversation with no chat
 *  session says nothing at all), else Python's. */
function restingQuiet(host: Host, now: number, entry: ChatDeliveryEntry): Verdict {
  const quiet = entry.quiet;
  if (quiet === null) return defer("rest");
  const agent = host.fact("payload", "agent_id");
  if (typeof agent === "string" && agent.trim() !== "") return ABSTAIN;
  if (entry.session === null || entry.session === "") return ABSTAIN;
  if (!(now < quiet.valid_until)) return defer("rest");
  const heads = host.fact("chatdelivery.heads", entry.chat_dir).heads;
  if (heads === null || heads !== quiet.heads) return defer("rest");
  return ABSTAIN;
}

export function judge(_facts: Facts, host: Host): Verdict {
  const of = host.fact("seat.of");
  if ("not_moved" in of) return { kind: "cannot_decide", why: "not_moved:" + of.not_moved };
  const keyFile = nonEmpty(host.fact("env", "FLEETD_KEY_FILE"));
  if ((of.seat === null || of.seat === "") && keyFile === null) return ABSTAIN;

  const read = host.fact("chatdelivery.entry");
  const entry = read.entry;
  if (entry === null) return defer("unpublished");
  if (nonEmpty(entry.key_file) !== keyFile) return defer("key");
  if (read.chat_dir === null || entry.chat_dir !== read.chat_dir) return defer("chat-dir");
  if (!(read.now < entry.seat_until)) return defer("stale");
  if (!entry.native_joined && entry.seat !== of.seat) return defer("seat");
  // The rest record must be the one the hold read as not held: absent then and now, or the same file unchanged.
  const rest = host.fact("chatdelivery.rest", entry.seat);
  if ("not_moved" in rest) return { kind: "cannot_decide", why: "not_moved:" + rest.not_moved };
  if (rest.sig !== (entry.rest ?? null)) return defer("rest");
  // The same record the hold read as a rest. Python's, which still says the rows the rest admits, unless the entry
  // carries a quiet: only a native publisher with no Python front writes one for a rest, where nothing the rest admits
  // is owed. Python's `_resting` then says nothing and touches no seen file.
  if (entry.held) return restingQuiet(host, read.now, entry);
  const effects: Effect[] = [{ op: "touch_seen", args: { path: entry.seen } }];

  const agent = host.fact("payload", "agent_id");
  if (typeof agent === "string" && agent.trim() !== "") {
    const pending = host.fact("saecho.pending", entry.chat_dir);
    if ("not_moved" in pending) return { kind: "cannot_decide", why: "not_moved:" + pending.not_moved };
    if (pending.lines === 0) return { kind: "abstain", effects };
    // The echo sweep is an effect now: same cursor file, flock and DM rows as Python's
    // `caller.after(lambda: saecho.sweep(call.payload, seat))`.
    const session = host.fact("payload", "session_id");
    const transcript = host.fact("payload", "transcript_path");
    const agentTranscript = host.fact("payload", "agent_transcript_path");
    return {
      kind: "abstain",
      effects: [
        ...effects,
        {
          op: "saecho_sweep",
          args: {
            agent_id: agent,
            // The chat dir `saecho.pending` read the cursor in: the sweep writes that cursor and no other.
            chat_dir: entry.chat_dir,
            session_id: session ?? null,
            transcript_path: typeof transcript === "string" && transcript !== "" ? transcript : null,
            agent_transcript_path:
              typeof agentTranscript === "string" && agentTranscript.trim() !== "" ? agentTranscript : null,
            seat: entry.seat,
          },
        },
      ],
    };
  }
  if (entry.session === null || entry.session === "") return { kind: "abstain", effects };

  const tool = host.fact("payload", "tool_name");
  if (typeof tool === "string" && SHOWN_TOOLS.includes(tool)) {
    const input = host.fact("payload", "tool_input");
    const command = isObject(input) ? input.command : null;
    if (typeof command === "string" && discharges(host, command, entry.chat_dir, entry.seat)) return defer("discharge");
  }
  const quiet = entry.quiet;
  if (quiet === null) return defer("owed");
  if (!(read.now < quiet.valid_until)) return defer("ripe");
  const now = host.fact("chatdelivery.heads", entry.chat_dir).heads;
  if (now === null || now !== quiet.heads) return defer("heads");
  return { kind: "abstain", effects };
}
