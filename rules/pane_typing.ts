// Ported by hand, branch for branch: which programs send and where, the send's target and text, `hosts.draft_counts`
// (a Claude Code pane's autosuggest is never read), the box-keys pass, the person-present refusal, and the custody
// admit for an Enter-only send. The pane reads are the facts RULES.md already names (`pane.target`, `pane.agent`,
// `pane.composer`, `pane.present`); the reason texts (`_pane.holds_text`, `present_refusal`, `refusal`) are PURE and are
// ported below.
//
// CUSTODY. An allowed send that types text and leaves the Enter to a later call records it (`panecustody_record`), so the
// box it fills is known to be this seat's own. `pane.custody` answers whether the box holds exactly such a text, and every
// allowed send that submits drops the seat's records for the pane (`panecustody_spend`).
//
// NOT EXPRESSED, and named so a reader sees it: `_seat_of(call)` reads the calling seat (`_seat.of`) inside a try; an
// unreadable seat is no custody, never a refused send. The rule asks `seat.of` for it; a `not_moved` is no seat here.
// HOSTED, AND WHERE IT DEFERS. Non-pane-send calls (99.9%+ of Bash calls) abstain natively in QuickJS with zero
// external probes using the static `pane.tables` reader. A send's pane reads are native facts. A send that names no pane, or
// a pane the shell has yet to settle, is Python's CANT_TELL; a `watch` over a pane host defers, and writes no row.
import type { Effect, Facts, Host, Json, PaneGrammar, RungDescriptor, ShellWord, Verdict } from "../host.d.ts";

export const descriptor: RungDescriptor = {
  id: "pane-typing",
  events: ["PreToolUse:Bash", "PreToolUse:Monitor"],
  phase: "judge",
  cost: "costly",
  facts: ["pane.tables", "shell.parse", "seat.of", "pane.target", "pane.agent", "pane.composer",
          "pane.present", "pane.custody"],
  effects: ["panecustody_record", "panecustody_spend", "panetyped_record"],
};

/** `hosts.sends/texts/submits/targets()` over every pane host: one fact, since a rule reads no module. */
interface HostTable {
  readonly sends: { readonly [program: string]: readonly (readonly string[])[] };
  readonly texts: { readonly [program: string]: readonly string[] };
  readonly submits: { readonly [program: string]: readonly string[] };
  readonly targets: { readonly [program: string]: readonly string[] };
  readonly grammar: { readonly [program: string]: PaneGrammar };
}

function hostTable(host: Host): HostTable {
  const raw = host.fact("pane.tables");
  const copy = (value: readonly Json[]): string[] => value.map((v) => String(v));
  const sends: { [program: string]: string[][] } = {};
  for (const program of Object.keys(raw.sends)) sends[program] = raw.sends[program].map((row) => copy(row));
  const texts: { [program: string]: string[] } = {};
  for (const program of Object.keys(raw.texts)) texts[program] = copy(raw.texts[program]);
  const submits: { [program: string]: string[] } = {};
  for (const program of Object.keys(raw.submits)) submits[program] = copy(raw.submits[program]);
  const targets: { [program: string]: string[] } = {};
  for (const program of Object.keys(raw.targets)) targets[program] = copy(raw.targets[program]);
  const grammar: { [program: string]: PaneGrammar } = {};
  for (const program of Object.keys(raw.grammar ?? {})) grammar[program] = raw.grammar[program];
  return { sends, texts, submits, targets, grammar };
}

/** Python's str.isspace() set. */
const PY_S = "[\\t-\\r\\x1c-\\x20\\x85\\xa0\\u1680\\u2000-\\u200a\\u2028\\u2029\\u202f\\u205f\\u3000]";
const PY_RUNS = new RegExp(PY_S + "+");
function splitWords(text: string): string[] {
  return text.split(PY_RUNS).filter((p) => p !== "");
}

/** `presence.is_box_keys(text)`: the box's own keys pass. */
const OPEN = "⟦", CLOSE = "⟧", STASH = "\x13", BACKSPACE = "\x7f", CLEAR_LINE = "\x15", ENTER = "\r";
const BOX_KEYS = new Set([STASH, BACKSPACE, CLEAR_LINE, ENTER]);

function isBoxKeys(text: string): boolean {
  let value = String(text ?? "");
  if (value.startsWith("$") && value.includes("\\")) {
    // The shell reader keeps an ANSI-C quoted word (`$'\x13'`) as written; bash hands the program its bytes.
    const decoded = decodeAnsiC(value.slice(1));
    if (decoded === null) return false;
    value = decoded;
  }
  if (!value) return false;
  if (value === "x") return true;
  if (Array.from(value).every((ch) => BOX_KEYS.has(ch))) return true;
  const flat = value.replace(new RegExp("^" + PY_S + "+|" + PY_S + "+$", "g"), "");
  return flat.startsWith(OPEN + "fleet") && flat.endsWith(CLOSE);
}

/** `codecs.decode(text, "unicode_escape")` for the subset `is_box_keys` sees: `\xNN`, `\n`, `\t`, `\r`, `\\`. Null on a
 *  decode error. */
function decodeAnsiC(text: string): string | null {
  let out = "";
  for (let i = 0; i < text.length; i++) {
    const ch = text[i];
    if (ch !== "\\") {
      out += ch;
      continue;
    }
    i += 1;
    const esc = text[i];
    if (esc === "x") {
      const hex = text.slice(i + 1, i + 3);
      if (!/^[0-9a-fA-F]{2}$/.test(hex)) return null;
      out += String.fromCharCode(parseInt(hex, 16));
      i += 2;
    } else if (esc === "n") out += "\n";
    else if (esc === "t") out += "\t";
    else if (esc === "r") out += "\r";
    else if (esc === "\\") out += "\\";
    else return null;
  }
  return out;
}

function getoptFlagValue(words: readonly string[], flags: readonly string[], values: ReadonlySet<string>,
                         start: number): string | null {
  let value: string | null = null;
  let i = start;
  while (i < words.length) {
    const word = words[i];
    if (word === "--" || word === "-" || !word.startsWith("-")) break;
    const chars = Array.from(word);
    for (let j = 1; j < chars.length; j++) {
      const ch = chars[j];
      if (flags.includes("-" + ch)) {
        if (j + 1 < chars.length) value = chars.slice(j + 1).join("");
        else if (i + 1 < words.length) {
          value = words[i + 1];
          if (values.has(ch)) i += 1;
        } else value = null;
        break;
      }
      if (values.has(ch)) {
        if (j + 1 >= chars.length) i += 1;
        break;
      }
    }
    i += 1;
  }
  return value;
}

function longFlagValue(words: readonly string[], flags: readonly string[]): string | null {
  const names = new Set(flags.filter((f) => f.startsWith("--")).map((f) => f.slice(2)));
  let value: string | null = null;
  let i = 0;
  while (i < words.length) {
    const word = words[i];
    if (word.startsWith("--")) {
      const body = word.slice(2);
      const eq = body.indexOf("=");
      if (eq >= 0) {
        if (names.has(body.slice(0, eq))) value = body.slice(eq + 1);
      } else if (names.has(body)) {
        const nxt = i + 1 < words.length ? words[i + 1] : null;
        if (nxt !== null && !nxt.startsWith("--")) {
          value = nxt;
          i += 1;
        } else value = null;
      }
    }
    i += 1;
  }
  return value;
}

function flagValue(program: string, words: readonly string[], flags: readonly string[],
                   hostTable_: HostTable): string | null {
  if (flags.length === 0) return null;
  const grammar = hostTable_.grammar[program] ?? {};
  const spelling = (hostTable_.sends[program] ?? []).find(
    (s) => words.length >= s.length && s.every((part, idx) => words[idx] === part)) ?? [];
  if (grammar.style === "getopt") {
    const values = new Set([...(grammar.values?.[spelling.join(" ")] ?? "")]);
    return getoptFlagValue(words, flags, values, spelling.length);
  }
  if (grammar.style === "long") return longFlagValue(words, flags);
  for (let i = 0; i < words.length; i++) {
    for (const f of flags) {
      if (words[i] === f && i + 1 < words.length) return words[i + 1];
      if (words[i].startsWith(f + "=")) return words[i].slice(f.length + 1);
      if (f.startsWith("-") && !f.startsWith("--") && words[i].startsWith(f) && words[i].length > f.length)
        return words[i].slice(f.length);
    }
  }
  return null;
}

/** `_text(c, words)`: the text a send types and whether it is dynamic, or (null, false) when it types none. The dynamic
 *  flag belongs to the custody record: a text the shell has yet to expand is never recorded, its words being unread. */
function textOf(program: string, argv: readonly ShellWord[], words: readonly string[],
                hostTable_: HostTable): [string | null, boolean] {
  const value = flagValue(program, words, hostTable_.texts[program] ?? [], hostTable_);
  if (!value) return [null, false];
  for (const w of argv) if (w.text === value) return [value, w.dynamic];
  return [value, false];
}

/** tmux key names, which press a key and type no words. */
const KEY_NAMES = /^(Enter|KPEnter|Escape|Tab|BTab|Space|BSpace|Up|Down|Left|Right|Home|End|PageUp|PageDown|PPage|NPage|IC|DC|F[0-9]+|[CMS]-.+)$/;

/** The prompts a send types, each as its words and whether the shell has yet to expand them or a key came that the words cannot
 *  follow: `textOf`'s for a host with a text flag, one prompt. `tmux send-keys` types its arguments after the options, run
 *  together; under `-l` a key name too. Without `-l` every key name is the key it names: Space is a blank and Enter ends one
 *  prompt, so a send that ends a prompt and types more is two prompts, and the words are read as the pane receives them. */
function typedPrompts(program: string, argv: readonly ShellWord[], words: readonly string[],
                      read: readonly [string | null, boolean]): [string | null, boolean][] {
  if (program !== "tmux") {
    const [text, dynamic] = read;
    // `--text="$m"` is one unsettled word ending in the value.
    return [[text, dynamic || argv.some((w) => w.dynamic && text !== null && w.text.endsWith("=" + text))]];
  }
  if (words[0] !== "send-keys") return [];
  let i = 1;
  let literal = false;
  while (i < words.length && words[i].length > 1 && words[i].startsWith("-") && words[i] !== "--") {
    const flags = words[i].slice(1);
    const valued = flags.search(/[tN]/);
    if ((valued < 0 ? flags : flags.slice(0, valued)).includes("l")) literal = true;
    i += valued >= 0 && valued === flags.length - 1 ? 2 : 1;
  }
  if (words[i] === "--") i += 1;
  const rest = argv.slice(i);
  if (literal) {
    const joined = rest.map((w) => w.text).join("");
    return [[joined === "" ? null : joined, rest.some((w) => w.dynamic)]];
  }
  // A row is one prompt's words, so a send that types two prompts asks for two.
  const prompts: [string | null, boolean][] = [];
  let text = "";
  let unread = false;
  for (const w of rest) {
    if (w.dynamic) { text += w.text; unread = true; continue; }
    if (w.text === "Enter" || w.text === "KPEnter") { if (text !== "") prompts.push([text, unread]); text = ""; unread = false; continue; }
    if (w.text === "Space") { text += " "; continue; }
    if (KEY_NAMES.test(w.text)) { unread = true; continue; }
    text += w.text;
  }
  if (text !== "") prompts.push([text, unread]);
  return prompts;
}

/** `pane_typing._ordinary_relay`: only static text and explicit Enter among target/text flags may pass the ordinary
 *  boolean into the hosted `pane.present` fact; a repeated target or text flag never does. The raw parked proof,
 *  caller identity and opt-in are that fact's STUB, not conditions proven by this pure argv classifier. */
function ordinaryRelay(program: string, words: readonly string[], text: string | null, dynamic: boolean,
                       hostTable_: HostTable): boolean {
  if (text === null || dynamic) return false;
  const values = [...(hostTable_.targets[program] ?? []), ...(hostTable_.texts[program] ?? [])];
  const submits = hostTable_.submits[program] ?? [];
  const start = (hostTable_.sends[program] ?? []).find(
    (s) => words.length >= s.length && s.every((part, idx) => words[idx] === part),
  );
  if (start === undefined) return false;
  let entered = false;
  const seen: Set<string> = new Set();
  let i = start.length;
  while (i < words.length) {
    const word = words[i];
    const flag = values.includes(word) ? word : (values.find((f) => word.startsWith(f + "=")) ?? null);
    if (flag !== null) {
      // A repeated target or text flag: no measured relay spells one, so it keeps the full presence read.
      if (seen.has(flag) || (word === flag && i + 1 >= words.length)) return false;
      seen.add(flag);
      i += word === flag ? 2 : 1;
    } else if (submits.includes(word)) {
      entered = true;
      i += 1;
    } else {
      return false;
    }
  }
  return entered;
}

/** `_submits(words, program)`: whether this send submits, leaving nothing in the box. */
function submits(program: string, words: readonly string[], hostTable_: HostTable): boolean {
  return words.some((w) => (hostTable_.submits[program] ?? []).includes(w));
}

/** Whether a send that types no text is an Enter resting on this seat's own unsent text. Keys that submit nothing never are,
 *  and a box this call already submitted explains no second Enter. */
function custodyAdmits(host: Host, seat: string | null, pane: string, draft: string, entered: boolean, effects: Effect[]): boolean {
  if (seat === null || !host.fact("pane.custody", seat, pane, draft) || !entered) return false;
  if (effects.some((e) => e.op === "panecustody_spend" && e.args.pane === pane)) return false;
  effects.push({ op: "panecustody_spend", args: { seat, pane, draft } });
  return true;
}

/** `hosts.draft_counts(agent)`: False for a Claude Code pane (SUGGESTING). */
const SUGGESTING = new Set(["claude", "claude-native", "claude-proxy"]);
function draftCounts(agent: string | null): boolean {
  return String(agent ?? "").trim().toLowerCase() !== "" ? !SUGGESTING.has(String(agent ?? "").trim().toLowerCase()) : true;
}

/** `_pane.holds_text(draft)`: `gate`'s composer, past placeholder chrome. */
const PLACEHOLDERS = ["press up to edit queued messages"];
function holdsText(draft: string): boolean {
  const flat = splitWords(String(draft ?? "")).join(" ");
  return flat !== "" && !PLACEHOLDERS.includes(flat.toLowerCase());
}

export function judge(_facts: Facts, host: Host): Verdict {
  const hostTable_ = hostTable(host);
  // The seat the caller is, or null when it cannot be read: `_seat_of`'s try/except in the rung.
  let seat: string | null = null;
  try {
    const said = host.fact("seat.of");
    if ("seat" in said) seat = said.seat;
  } catch (_err) {
    seat = null;
  }
  const effects: Effect[] = [];
  const commands = host.fact("shell.parse").commands.filter((c) => c.origin !== "remote");
  // The first send this rule could not decide: every later send is still judged, and the rows still asked for.
  let unsure: string | null = null;
  for (const c of commands) {
    // `pane_typing._commands`: a `watch` runs its command through `sh -c` on every tick, and Python reads that command with
    // `shellread.watch_text`. The rule host has no second shell read, so a watch whose words name a pane host defers.
    if (c.program === "watch" && c.args.some((w) => splitWords(w.text).some((t) => Object.prototype.hasOwnProperty.call(hostTable_.sends, t)))) {
      unsure = unsure ?? "not_moved:pane-typing.watch";
      continue;
    }
    const pairs: ShellWord[] = c.args.map((w) => ({ text: w.text, dynamic: w.dynamic }));
    for (const argv of typedSends(c.program, pairs, hostTable_)) {
      const said = judgeSend(host, c.program, argv, seat, hostTable_, effects);
      if (said === null) continue;
      if (said.kind !== "cannot_decide") return said;
      unsure = unsure ?? said.why;
    }
  }
  if (unsure !== null) {
    return effects.some((e) => e.op === "panetyped_record")
      ? { kind: "note", text: "pane-typing let this send through unread: " + unsure, effects }
      : { kind: "cannot_decide", why: unsure };
  }
  return effects.length > 0 ? { kind: "abstain", effects } : { kind: "abstain" };
}

/** `pane_typing._judge_send`: one send's answer, or null when it may type. */
function judgeSend(host: Host, program: string, argv: readonly ShellWord[], seat: string | null,
                   hostTable_: HostTable, effects: Effect[]): Verdict | null {
  const words = argv.map((w) => w.text);
  const target = host.fact("pane.target", program, words);
  // A host that takes its text as plain words says where they stand (`text_at`), and types them with one blank between.
  const plain = target.text_at?.map((at) => argv[at]);
  const [text, dynamic]: [string | null, boolean] = plain === undefined ? textOf(program, argv, words, hostTable_)
    : [plain.map((w) => w.text).join(" ") || null, plain.some((w) => w.dynamic)];
  const typed = typedPrompts(program, argv, words, [text, dynamic]);
  // One row for each prompt the send types, into `to` (null when the call names no settled pane); a prompt whose words did not
  // read is a row with no digest, and the pane's prompts in its window are passed over.
  const record = (to: string | null): void => {
    for (const [text, unread] of typed) {
      if (text === null) continue;
      effects.push({ op: "panetyped_record", args: { via: "hand/" + program, to: to === "" ? null : to, text: unread ? null : text } });
    }
  };
  // `if why or any(d for t, d in argv if t == handle)`: an unsettled handle is no handle. Read before the deferral a
  // handle carries, so a send naming no pane is answered here as Python answers it.
  if (target.why !== null || (target.handle !== null && argv.some((w) => w.dynamic && w.text === target.handle))) {
    record(null);
    return { kind: "cannot_decide", why: target.why ?? "the pane handle is unsettled" };
  }
  if ("not_moved" in target && target.not_moved) {
    return { kind: "cannot_decide", why: "not_moved:" + target.not_moved };
  }
  if (target.handle === null) return { kind: "cannot_decide", why: "it names no pane (the host types into its active terminal)" };
  const handle = target.handle;
  const entered = submits(program, words, hostTable_);
  // Custody is a named seat's over a named pane; an empty handle (`--terminal ''`) names none.
  const sender = handle === "" ? null : seat;
  const agent = host.fact("pane.agent", program, handle);
  if (!draftCounts(agent)) {
    if (!(text !== null && isBoxKeys(text))) {
      const person = host.fact("pane.present", program, handle, ordinaryRelay(program, words, text, dynamic, hostTable_));
      const held = person && text === null ? host.fact("pane.composer", program, handle).text : "";
      if (person && !(text === null && custodyAdmits(host, seat, handle, held, entered, effects))) {
        return { kind: "refuse", reason: presentRefusal(program, handle, person) + pasteWayOut(text, held) };
      }
    }
    record(handle);
    if (sender !== null && entered) effects.push({ op: "panecustody_spend", args: { seat: sender, pane: handle, draft: null } });
    return null;
  }
  const draft = host.fact("pane.composer", program, handle);
  if (draft.why) {
    record(handle);
    return { kind: "cannot_decide", why: draft.why };
  }
  if (text === null && custodyAdmits(host, seat, handle, draft.text, entered, effects)) return null;
  const said = refusal(program, handle, draft.text);
  if (said) return { kind: "refuse", reason: said + pasteWayOut(text, draft.text) };
  record(handle);
  if (sender !== null && entered) {
    effects.push({ op: "panecustody_spend", args: { seat: sender, pane: handle, draft: null } });
  } else if (sender !== null && text !== null && !dynamic) {
    effects.push({ op: "panecustody_record", args: { seat: sender, pane: handle, text } });
  }
  return null;
}

/** `hosts.typed_sends(program, words)`: every send the call makes, each as the words it types with, its verb spelled as
 *  `sends` spells it; a send the host answers with help, or refuses before it types, is none. */
function typedSends(program: string, words: readonly ShellWord[], hostTable_: HostTable): ShellWord[][] {
  const spellings = hostTable_.sends[program] ?? [];
  const grammar = hostTable_.grammar[program];
  let found: (ShellWord[] | null)[];
  if (grammar && grammar.style === "getopt") {
    found = getoptSequence(words, grammar).map((command) => getoptSend(command, grammar, spellings));
  } else if (grammar && grammar.style === "long") {
    found = [longSend(words, spellings)];
  } else {
    const helps = words.some((w) => w.text === "-h" || w.text === "--help");
    found = [helps || spelled(words, spellings) === null ? null : [...words]];
  }
  return found.filter((argv): argv is ShellWord[] => argv !== null && argv.length > 0);
}

/** `hosts._spelled`: the spelling `words` start with, or null. */
function spelled(words: readonly ShellWord[], spellings: readonly (readonly string[])[]): readonly string[] | null {
  return spellings.find((s) => words.length >= s.length && s.every((part, idx) => words[idx].text === part)) ?? null;
}

/** `hosts._getopt_sequence`: past the program's own options, split at each separator word or trailing separator. */
function getoptSequence(words: readonly ShellWord[], grammar: PaneGrammar): ShellWord[][] {
  const options = grammar.options ?? "";
  const sep = grammar.separator ?? "";
  let i = 0;
  while (i < words.length) {
    const text = words[i].text;
    if (text === "--") {
      i += 1;
      break;
    }
    if (!text.startsWith("-") || text === "-") break;
    i += 1;
    const chars = Array.from(text);
    for (let k = 1; k < chars.length; k++) {
      if (options.includes(chars[k])) {
        if (k + 1 >= chars.length) i += 1;
        break;
      }
    }
  }
  const commands: ShellWord[][] = [[]];
  for (const w of words.slice(i)) {
    if (sep && w.text === sep) {
      commands.push([]);
    } else if (sep && w.text.endsWith(sep) && !w.text.endsWith("\\" + sep)) {
      commands[commands.length - 1].push({ text: w.text.slice(0, w.text.length - sep.length), dynamic: w.dynamic });
      commands.push([]);
    } else {
      commands[commands.length - 1].push(w);
    }
  }
  return commands;
}

/** `hosts._getopt_send`: one command as the send it is, its alias resolved and each flag cluster split, or null. */
function getoptSend(command: readonly ShellWord[], grammar: PaneGrammar,
                    spellings: readonly (readonly string[])[]): ShellWord[] | null {
  if (command.length === 0) return null;
  const aliases = grammar.aliases ?? {};
  const head = command[0].text;
  const verb = Object.prototype.hasOwnProperty.call(aliases, head) ? aliases[head] : head;
  const cmd: ShellWord[] = [{ text: verb, dynamic: command[0].dynamic }, ...command.slice(1)];
  const spelling = spelled(cmd, spellings);
  if (spelling === null) return null;
  const valuesTable = grammar.values ?? {};
  const key = spelling.join(" ");
  const values = Object.prototype.hasOwnProperty.call(valuesTable, key) ? valuesTable[key] : "";
  const out: ShellWord[] = cmd.slice(0, spelling.length);
  let i = spelling.length;
  while (i < cmd.length) {
    const { text, dynamic } = cmd[i];
    if (text === "-h" || (text.startsWith("--") && text !== "--")) return null;
    if (text === "--" || !text.startsWith("-") || text === "-") break;
    i += 1;
    const chars = Array.from(text);
    for (let k = 1; k < chars.length; k++) {
      out.push({ text: "-" + chars[k], dynamic });
      if (values.includes(chars[k])) {
        const rest = chars.slice(k + 1).join("");
        if (rest) {
          out.push({ text: rest, dynamic });
        } else if (i < cmd.length) {
          out.push(cmd[i]);
          i += 1;
        }
        break;
      }
    }
  }
  return [...out, ...cmd.slice(i)];
}

/** `hosts._long_send`: a long-flag CLI's reading of its command path past its flags, or null for help or no send. */
function longSend(words: readonly ShellWord[], spellings: readonly (readonly string[])[]): ShellWord[] | null {
  if (words.some((w) => w.text === "--help" || w.text.startsWith("--help="))) return null;
  for (const spelling of spellings) {
    const at: number[] = [];
    let i = 0;
    while (i < words.length && at.length < spelling.length) {
      const text = words[i].text;
      if (text.startsWith("--")) {
        const follows = i + 1 < words.length ? words[i + 1].text : null;
        const takes = !text.includes("=") && follows !== null && !follows.startsWith("--") && follows !== spelling[at.length];
        i += takes ? 2 : 1;
        continue;
      }
      if (text !== spelling[at.length]) break;
      at.push(i);
      i += 1;
    }
    if (at.length === spelling.length) {
      return [...at.map((k) => words[k]), ...words.filter((_w, k) => !at.includes(k))];
    }
  }
  return null;
}
// END shared:pane-grammar

/** The way out an Enter refused beside a paste placeholder is told: the placeholder shows nobody's words, so no record of the
 *  seat's own send admits it. */
function pasteWayOut(text: string | null, draft: string): string {
  if (text !== null || !splitWords(draft).join(" ").toLowerCase().startsWith("[pasted text #")) return "";
  return " A paste placeholder does not show whose text it is: once the box is empty, send the text and its Enter in one call.";
}

/** `_pane.present_refusal(program, handle, person)`. */
function presentRefusal(program: string, handle: string, person: string): string {
  return program + " would type into pane " + handle + ", and a person is in it: " + person + ". A raw send lands in their typing and is submitted as their words. Ask through the one gated typer instead: `fleet seat type <seat> --text \"<line>\"` types your line as `[from <you>]` once the box is empty, and says so and types nothing while their text stands in it; ask again later.";
}

/** `_pane.refusal(program, handle, draft)`: the composer-holds-text refusal, never naming the text. */
function refusal(program: string, handle: string, draft: string): string | null {
  if (!holdsText(draft)) return null;
  const flat = splitWords(String(draft ?? "")).join(" ");
  return program + " would type into pane " + handle + ", whose composer holds " + Array.from(flat).length +
    " characters of text, and its agent is not Claude Code (whose box text is only its autosuggest), so a person may be " +
    "typing there. A raw send over a draft is refused. Wait for the composer to clear, then send the line with `fleet seat type <seat> --text \"<line>\"`, which types nothing while a person's text stands in the box.";
}
