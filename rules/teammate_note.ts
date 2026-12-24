// The teammate steer, on every spawn (a read and a fix included): work moves down the tier list, so a spawn that a free
// always-on seat could do is told where that seat is before a paced frontier seat spends its own lanes on it.
import type { Facts, Host, Json, RungDescriptor, Verdict } from "./host.d.ts";

export const descriptor: RungDescriptor = {
  id: "teammate-note",
  events: ["PreToolUse:Agent", "PreToolUse:Task", "PreToolUse:Workflow"],
  phase: "judge",
  cost: "cheap",
  facts: [
    "seat.of", "payload:tool_input", "payload:cwd", "capacity.read", "capacity.seat_record", "registry.cwd_project",
    "setting:capacity.teammate_steer", "setting:capacity.teammate_families", "setting:capacity.qc_only_families",
    "setting:capacity.pair_same_project", "setting:capacity.pair_read_agents", "setting:capacity.pair_read_words", "width.owing",
    "homed.waste",
  ],
};

const ABSTAIN: Verdict = { kind: "abstain" };
type Map = { readonly [key: string]: Json };

function dict(value: Json | undefined): Map | null {
  return value !== null && value !== undefined && typeof value === "object" && !Array.isArray(value) ? (value as Map) : null;
}

function text(value: Json | undefined): string {
  return typeof value === "string" ? value : "";
}

/** A setting, or `fallback` where it reads null. */
function setting(host: Host, key: string, fallback: Json): Json {
  const value = host.fact("setting", key);
  return value === null ? fallback : value;
}

function words(host: Host, key: string, fallback: string[]): string[] {
  const value = setting(host, key, fallback);
  return Array.isArray(value) ? value.map((w) => String(w).toLowerCase()) : fallback;
}

function seatsOf(reading: Map): Map[] {
  const room = dict(reading["seats_room"] ?? null);
  const listed = room === null ? null : room["seats"];
  return (Array.isArray(listed) ? listed : []).map(dict).filter((s): s is Map => s !== null);
}

function numberOf(value: Json | undefined): number {
  return typeof value === "number" ? value : 0;
}

const SPAWN_LINE = new RegExp("(?<![^\\n])[ \\t]*(?:[-*][ \\t]+)?`?SPAWN`?[ \\t]*:[ \\t]*[^\\t-\\r\\x1c-\\x20\\x85\\xa0\\u1680\\u2000-\\u200a\\u2028\\u2029\\u202f\\u205f\\u3000]", "iu");
const MELD_ROOM = /(?<![\p{L}\p{N}_])meld-[a-z0-9][a-z0-9-]*/u;

/** True when `word` stands alone (not inside a longer word) in `head`. */
function hasWord(head: string, word: string): boolean {
  const escaped = word.replace(/[\\^$.*+?()[\]{}|\/]/g, "\\$&");
  return new RegExp("(?<![\\p{L}\\p{N}_])" + escaped + "(?![\\p{L}\\p{N}_])", "iu").test(head);
}

export function judge(_facts: Facts, host: Host): Verdict {
  if (setting(host, "capacity.teammate_steer", true) === false) return ABSTAIN;
  const of = host.fact("seat.of");
  if ("not_moved" in of) return ABSTAIN;
  const seat = of.seat;
  if (!seat) return ABSTAIN;
  const reading = dict(host.fact("capacity.read", seat));
  if (reading === null) return ABSTAIN;
  const input = dict(host.fact("payload", "tool_input")) ?? {};
  const brief = (text(input["description"]) + " " + text(input["prompt"])).toLowerCase();
  const mates = words(host, "capacity.teammate_families", ["savant", "qwen4", "devin"]);
  const qc = words(host, "capacity.qc_only_families", ["codex"]);
  const seats = seatsOf(reading);
  const familyOf = (s: Map): string => (text(s["family"]) || text(s["name"])).toLowerCase();
  const inFamily = (s: Map, families: string[]): boolean => families.some((f) => familyOf(s).includes(f));
  const ownRow = seats.find((s) => s["name"] === seat);
  const record = dict(host.fact("capacity.seat_record", seat));
  const own: Json = text(record?.["project"]) || host.fact("registry.cwd_project", host.fact("payload", "cwd")) ||
    (ownRow === undefined ? null : (ownRow["project"] ?? null));
  const sameProject = setting(host, "capacity.pair_same_project", true) !== false;
  // A row's explicit project decides; only a row naming none falls back to the seat's name prefix.
  const inProject = (s: Map): boolean => {
    if (!sameProject) return true;
    if (own === null || own === "") return false;
    const explicit = text(s["project"]);
    return explicit !== "" ? explicit === own : text(s["name"]).startsWith(String(own) + "-");
  };
  if (seats.filter(inProject).some((s) => text(s["name"]) !== "" && brief.includes(text(s["name"]).toLowerCase()))) return ABSTAIN;
  // THE eligibility: a seat duty 2 calls live (a memo's room outlives a seat that died), with room, of the spawner's
  // project, and not a QC-only family. Every line below that offers work offers only these.
  const eligible = (s: Map): boolean => s["live"] === true && s["name"] !== seat && numberOf(s["room"]) > 0 && inProject(s) &&
    inFamily(s, mates) && !inFamily(s, qc);
  const team = seats.filter(eligible);
  const label = (rows: Map[]): string => rows.slice(0, 6).map((s) => text(s["name"]) + " x" + String(Math.trunc(numberOf(s["room"])))).join(", ");
  const lines: string[] = [];
  const spawnerIsTeammate = ownRow !== undefined ? inFamily(ownRow, mates) : mates.some((f) => String(seat).toLowerCase().includes(f));
  if (!spawnerIsTeammate) {
    // Width and capacity refresh separately. After a move, offer the seat but not its former project's task.
    const owes = host.fact("width.owing").filter((d) => (!sameProject || d.project === own) &&
      team.some((s) => s["name"] === d.seat && (!text(s["project"]) || d.project === s["project"])));
    if (owes.length > 0) {
      lines.push("[fleet steer] " + owes.slice(0, 6).map((d) => d.seat + " owes " + String(d.owes) + " idle lanes, oldest held " + d.task).join("; ") +
        ". Give that held build to them before any frontier seat builds it.");
    }
  }
  if (team.length > 0) {
    const review = seats.filter((s) => s["live"] === true && s["name"] !== seat && numberOf(s["room"]) > 0 && inProject(s) && inFamily(s, qc));
    const qcWord = review.length > 0 ? " (" + qc.join("/") + ": QC only, " + label(review) + ")" : "";
    lines.push("[fleet steer] always-on teammates have free lanes: " + label(team) + qcWord + ". A review or fix fits them: " +
      "`fab dispatch send <seat> <lane>` or @-name them in the brief.");
    const first = team[0];
    const name = text(first["name"]);
    const kind = text(input["subagent_type"]);
    const readKinds = setting(host, "capacity.pair_read_agents", ["Explore", "claude-code-guide", "statusline-setup"]);
    const readWords = setting(host, "capacity.pair_read_words", ["read", "review", "audit", "explore", "research", "survey",
      "investigate", "summarize", "summarise", "diagnose", "look up"]);
    const head = (text(input["description"]) + " " + Array.from(text(input["prompt"])).slice(0, 160).join("")).toLowerCase();
    const isRead = (Array.isArray(readKinds) && readKinds.some((k) => k === kind)) ||
      (Array.isArray(readWords) && readWords.some((w) => hasWord(head, String(w)))) || MELD_ROOM.test(brief);
    if (!isRead) {
      lines.push("[fleet steer] a build spawn with no pair: hand the build half to " + name + " (" + label([first]) +
        ", `fab dispatch send " + name + " <lane>`). Keep it pair-less when it is a release, land or core-process fix you must see land now.");
    }
    const lanes = dict(reading["family_lanes"] ?? null) ?? {};
    const family = text(lanes["family"]).toLowerCase();
    const running = lanes["running"];
    const budget = lanes["budget"];
    const own_ctx = SPAWN_LINE.test(text(input["description"]) + "\n" + text(input["prompt"]));
    const over = text(lanes["override"]);
    const limit = reading["limit"];
    if (family !== "" && Number.isSafeInteger(running) && Number.isSafeInteger(budget) && (running as number) >= (budget as number) && over !== "") {
      lines.push("[fleet note] " + family + " runs " + String(running) + " child lanes, over the " + String(budget) + " its pace names; " +
        over + ": a fact, not a reason to hold or hand off this spawn" +
        (Number.isSafeInteger(limit) && (limit as number) >= 0 ? " (this seat's door admits " + String(limit) + ")" : "") + ".");
    } else if (family !== "" && Number.isSafeInteger(running) && Number.isSafeInteger(budget) && (running as number) >= (budget as number) && !own_ctx) {
      const other = team.find((s) => text(s["family_word"]).toLowerCase() !== family);
      if (other !== undefined) {
        const who = text(other["name"]);
        lines.push("[fleet note] this spawn is same-family while " + family + " is at " + String(running) + "/" + String(budget) +
          " lanes, and a teammate in this project has room: " + who + " (" + label([other]) + "). Next time, hand such work over:\n" +
          "    fleet chat dm " + who + " '[ACT] <the work, in one line>'\n" +
          "That seat returns by the same ask, so nothing new is opened. Work that needs " +
          "THIS seat's own context says so in one brief line starting `SPAWN: own-context | <why>`.");
      }
    }
  }
  // The homed project's own pool: when its dated walk strands room at a near refill, the lead is told the lane budget
  // that spends it (the planner reads the walk; the rule only prints its clause). The project's codex seat is the
  // advisor/QC, never the builder of it: work-moves-down-the-tier-list, applied per project.
  const owned = text(host.fact("homed.waste", seat));
  if (owned !== "") lines.push("[fleet steer] " + owned);
  return lines.length === 0 ? ABSTAIN : { kind: "note", text: lines.join("\n") };
}
