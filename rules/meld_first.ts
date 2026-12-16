// fleetd/hooks/rungs/meld_first.py as a hosted rule: a peer ask made as a row or a nudge gets the store's rule said at the ask.
//
// Ported by hand, line for line, in the rung's own order: help words first, then the pane-send spellings, then the
// `fab dispatch send --kind review` route, then `fleet dm` / `chat dm` / `chat post`. The world's two reads are facts:
// `hosts.sends()` is every pane host's `SENDS` table and `store.gloss(routes)` is the best-ranked store gloss for the
// routes an ask stands in. `needs_act.declared_fyi` is ported whole, its two patterns written as Python's `re` means
// them (the divergent-character rewrites are the ones `owner_door.ts` lists): `\s` is Python's str.isspace() set, and
// `re.match` anchors at the start.
//
// NOT EXPRESSED: nothing. This rung's work is the note it says; it writes no state. Its Python `reads=` hook (the routes
// a call stands in, for the store door) is a registration, not a decision: a rule's descriptor names the facts it asks,
// and a live door that wants the route set reads it from the same `_ask` this rule computes.
//
// WHICH CALLS ARE PANE SENDS: `hosts.typed_sends` (ported from pane_typing.ts, which ports it whole): every spelling the
// host itself reads as a send, from `pane.tables` (each host's SENDS and GRAMMAR), its route named by the spelling it
// resolves to. A rule reads no module, so the port is one text kept byte-equal in every rule that reads it: the
// `shared:pane-grammar` block (with pane_typing.ts and door_notes.ts) and the `shared:meld-route` block (with
// door_notes.ts, whose unread routes are this rule's `reads=`).
//
// READERS (Gate 6b met): `pane.tables` is `door_store::read_pane_tables`, held equal to Python `fleetd.seats.hosts` by
// tests/parity/test_rulehost_binding.py; `hosts.sends` was its predecessor here, read by
// tests/parity/test_rulehost_binding.py; `store.gloss` is `door_store::read_store_gloss` over the snapshot Python's
// `door_notes.publish_gloss_snapshot` publishes, cannot_decide (`not_moved:store.gloss_cold`) until one is warm.
import type { Facts, Host, PaneGrammar, RungDescriptor, ShellCommand, ShellWord, Verdict } from "../host.d.ts";

export const descriptor: RungDescriptor = {
  id: "meld-first",
  events: ["PreToolUse:Bash", "PreToolUse:Monitor"],
  phase: "judge",
  cost: "cheap",
  facts: ["shell.parse", "pane.tables", "store.gloss"],
};

const ABSTAIN: Verdict = { kind: "abstain" };
// BEGIN shared:meld-route. One text in meld_first.ts and door_notes.ts, held byte-equal by
// tests/parity/test_door_notes_review.py: the host loads no module (RULES.md), so an edit here lands in every copy.
/** fleetd/hooks/rungs/meld_first.py ROUTES. */
const DM = "act.fleet.dm";
const CHAT_DM = "act.fleet.chat.dm";
const CHAT_POST = "act.fleet.chat.post";
const DISPATCH_SEND = "act.fleet.dispatch.send";
/** The flags whose value is not part of a row's body (`_VALUED`). */
const VALUED: readonly string[] = ["--room", "--reply-to", "--seat", "--dm", "--body-file"];
const FYI_LEAD = "FYI, nothing to do: ";  // recorded-literal: classify.FYI_LEAD, imported by the rung (not spelled in meld_first.py); declared_fyi's FYI lead, not a fixture value
/** Python's str.isspace() set, as a character class body (no brackets). */
const PY_SPACE = "\\t-\\r\\x1c-\\x20\\x85\\xa0\\u1680\\u2000-\\u200a\\u2028\\u2029\\u202f\\u205f\\u3000";
// `_LEAD_TOKENS.match(text).group(0)`: leading @mentions and [TAG]s, each trailed by spaces/commas/colons. Anchored, so
// it answers the empty string as Python's re.match does when nothing leads.
const LEAD_TOKENS = new RegExp("^(?:(?:@[A-Za-z0-9._-]+|\\[[A-Za-z][A-Za-z0-9" + PY_SPACE + ";:.,/-]*\\])[" +
  PY_SPACE + ",:]*)*", "u");
// `_FYI_TAG.search(lead)`: `\[FYI(?:\]|[\s;:,/][^\]]*\])` under re.I.
const FYI_TAG = new RegExp("\\[FYI(?:\\]|[" + PY_SPACE + ";:,/][^\\]]*\\])", "iu");

/** `_body(words)`: the words past the valued flags (and their values), flags dropped, joined by one space. */
function body(words: readonly string[]): string {
  const out: string[] = [];
  let skip = false;
  for (const word of words) {
    if (skip) {
      skip = false;
    } else if (VALUED.includes(word)) {
      skip = true;
    } else if (!word.startsWith("--")) {
      out.push(word);
    }
  }
  return out.join(" ");
}

/** `needs_act.declared_fyi({"text": text})`: whether the typed row leads with FYI. */
function declaredFyi(text: string): boolean {
  if (!text) return false;
  const lead = (LEAD_TOKENS.exec(text) as RegExpExecArray)[0];
  return FYI_TAG.test(lead) || text.slice(lead.length).startsWith(FYI_LEAD);
}

/** The two tables of `pane.tables` this rule reads. */
interface Tables {
  readonly sends: { readonly [program: string]: readonly (readonly string[])[] };
  readonly grammar: { readonly [program: string]: PaneGrammar };
}

/** The pane-send route a command stands in, or undefined: `_route`'s `hosts.typed_sends` loop. */
function paneSend(c: ShellCommand, tables: Tables): string | undefined {
  const pairs: ShellWord[] = c.args.map((w) => ({ text: w.text, dynamic: w.dynamic }));
  const spellings = Object.prototype.hasOwnProperty.call(tables.sends, c.program) ? tables.sends[c.program] : [];
  for (const argv of typedSends(c.program, pairs, tables)) {
    const spelling = spelled(argv, spellings) as readonly string[];
    return "act.cmd." + c.program + "." + spelling.join(".");
  }
  return undefined;
}

/** `hosts.typed_sends(program, words)`: every send the call makes, each as the words it types with, its verb spelled as
 *  `sends` spells it; a send the host answers with help, or refuses before it types, is none. */
function typedSends(program: string, words: readonly ShellWord[], tables: Tables): ShellWord[][] {
  const spellings = Object.prototype.hasOwnProperty.call(tables.sends, program) ? tables.sends[program] : [];
  const grammar = Object.prototype.hasOwnProperty.call(tables.grammar, program) ? tables.grammar[program] : undefined;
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

/** `_route(c)`: the route an ask of a peer takes on this command, or undefined. A row that declares [FYI] asks nothing. */
function meldRoute(c: ShellCommand, tables: Tables): string | undefined {
  const words = c.args.map((w) => w.text);
  const pane = paneSend(c, tables);
  if (pane !== undefined) return pane;
  if (c.args.some((w) => w.text === "-h" || w.text === "--help")) return undefined;
  if (c.program === "fab") {
    const isSend = words.length >= 2 && words[0] === "dispatch" && words[1] === "send";
    if (!isSend) return undefined;
    return words.includes("review") && words.includes("--kind") ? DISPATCH_SEND : undefined;
  }
  if (c.program !== "fleet") return undefined;
  let chosen: string;
  let rest: readonly string[];
  if (words.length >= 1 && words[0] === "dm") {
    chosen = DM;
    rest = words.slice(2);
  } else if (words.length >= 2 && words[0] === "chat" && words[1] === "dm") {
    chosen = CHAT_DM;
    rest = words.slice(3);
  } else if (words.length >= 2 && words[0] === "chat" && words[1] === "post") {
    rest = words.slice(2);
    if (!(rest.includes("--dm") || lstripPy(body(rest)).startsWith("@"))) return undefined;
    chosen = CHAT_POST;
  } else {
    return undefined;
  }
  return declaredFyi(body(rest)) ? undefined : chosen;
}

/** Python's `str.lstrip()` with no argument: strip its str.isspace() set off the front. */
function lstripPy(text: string): string {
  return text.replace(new RegExp("^[" + PY_SPACE + "]+", "u"), "");
}
// END shared:meld-route

// BEGIN shared:pane-grammar. One text in pane_typing.ts, meld_first.ts and door_notes.ts, held byte-equal by
// tests/parity/test_door_notes_review.py: the host loads no module (RULES.md), so an edit here lands in every copy.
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

export function judge(_facts: Facts, host: Host): Verdict {
  const read = host.fact("shell.parse");
  // `_asks(call)`: the routes the call's local commands stand in, in order.
  let held: Tables | undefined;
  const tables = (): Tables => {
    if (held === undefined) {
      const got = host.fact("pane.tables");
      if (typeof got !== "object" || got === null || Array.isArray(got)) throw new TypeError("pane.tables is not a table");
      held = { sends: got.sends, grammar: got.grammar ?? {} };
    }
    return held;
  };
  const routes: string[] = [];
  for (const c of read.commands) {
    if (c.origin === "remote") continue;              // call.local()
    const found = meldRoute(c, tables());
    if (found !== undefined) routes.push(found);
  }
  if (routes.length === 0) return ABSTAIN;
  const gloss = host.fact("store.gloss", routes);
  if (gloss !== null && typeof gloss !== "string") throw new TypeError("store.gloss is not a line");
  return gloss ? { kind: "note", text: gloss } : ABSTAIN;
}
