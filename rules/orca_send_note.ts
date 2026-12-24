// The orca-send note ([STANDING] [ACT], fleet-demohc-expert): when a fleet seat runs `orca-ide orchestration send
// --to HANDLE` (also `orca orchestration send`), and HANDLE is the pane of a registered fleet seat, the hook adds
// ONE NOTE — never a refusal: "this seat reads fleet chat; send it as: fleet chat dm SEAT ...".
//
// ORCA-SEND, AND WHY IT IS NOT A PANE-TYPING SEND. `orca orchestration send` is not one of the spellings
// `pane.tables` reads as a send (orca's sends are `terminal send` / `terminal write`, and `--to` is not one of its
// target flags), so pane_typing never sees it and this rule reads the spelling itself: the program (`orca` or
// `orca-ide`), its `orchestration send` path, and the handle its `--to` names. It asks no pane-host fact, because
// `orca orchestration send` is not a send into a pane's composer: it is a question the seat's CLI queues.
//
// THE NOTE, NEVER A REFUSAL. A send to a fleet seat's pane is answered with ONE note naming fleet chat dm and the
// seat; the call goes on. A send to a pane no seat record names, or to a seat record that will not read, gets no
// note: it is not this rule's business. A send naming no handle gets no note either.

import type { Facts, Host, RungDescriptor, Verdict } from "../host.d.ts";

export const descriptor: RungDescriptor = {
  id: "orca-send-note",
  events: ["PreToolUse:Bash", "PreToolUse:Monitor"],
  phase: "judge",
  cost: "costly",
  facts: ["shell.parse", "seat.holder"],
};

/** The programs whose `orchestration send` this rule reads. */
const ORCA_SEND_PROGRAMS = new Set(["orca", "orca-ide"]);

/** The note a send to a fleet seat's pane is answered with, naming the seat. */
function seatNote(seat: string): string {
  return "this seat reads fleet chat; send it as: fleet chat dm " + seat + " <one-line message>";
}

/** `_orca_send.target`: the handle an `orchestration send --to HANDLE` names, or null. The last `--to` wins, as the
 *  host's own parseArgs keeps the last of a non-repeatable flag. */
function orcaSendTarget(words: readonly string[]): string | null {
  let value: string | null = null;
  let i = 0;
  while (i < words.length) {
    const word = words[i];
    if (word === "--to") {
      const nxt = i + 1 < words.length ? words[i + 1] : null;
      value = nxt !== null && !nxt.startsWith("--") ? nxt : null;
      i += nxt !== null ? 2 : 1;
      continue;
    }
    if (word.startsWith("--to=")) {
      value = word.slice("--to=".length);
      i += 1;
      continue;
    }
    i += 1;
  }
  return value;
}

/** Whether `words` are an `orchestration send` past the program: the two words in order, help never being a send. */
function orcaSend(words: readonly string[]): boolean {
  if (words.some((w) => w === "--help" || w.startsWith("--help="))) return false;
  for (let i = 0; i + 1 < words.length; i++) {
    if (words[i] === "orchestration" && words[i + 1] === "send") return true;
  }
  return false;
}

export function judge(_facts: Facts, host: Host): Verdict {
  const commands = host.fact("shell.parse").commands.filter((c) => c.origin !== "remote");
  for (const c of commands) {
    if (!ORCA_SEND_PROGRAMS.has(c.program)) continue;
    const words = c.args.map((w) => w.text);
    if (!orcaSend(words)) continue;
    const handle = orcaSendTarget(words);
    if (handle === null || handle === "") continue;
    // The seat whose live record names this pane, else null: a pane no seat record names, and a record that
    // will not read, name none — no note.
    const holder = host.fact("seat.holder", handle);
    if (typeof holder === "string" && holder !== "") {
      return { kind: "note", text: seatNote(holder) };
    }
  }
  return { kind: "abstain" };
}