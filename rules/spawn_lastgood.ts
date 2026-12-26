// Python's semantics travel with it: every pattern is ASCII and runs on ASCII-lowered text where Python's does, so no
// Unicode case folding parts the two; `[^\n]{0,40}` counts code points (the `u` flag), as Python's `re` does.
import type { Facts, Host, Json, RungDescriptor, Verdict } from "../host.d.ts";

export const descriptor: RungDescriptor = {
  id: "spawn-lastgood",
  events: ["PreToolUse:Agent", "PreToolUse:Task"],
  phase: "judge",
  cost: "cheap",
  facts: [
    "setting:spawn_door.lastgood.enabled", "payload:tool_input", "setting:spawn_door.lastgood.agent_types",
    "setting:spawn_door.lastgood.paths", "setting:spawn_door.lastgood.crate_dirs", "setting:spawn_door.lastgood.commits",
    "setting:spawn_door.lastgood.budget_ms", "git.path_log", "realm.of",
  ],
};

const ABSTAIN: Verdict = { kind: "abstain" };
/** class_brief.READ_ONLY_TYPES after the two reader kinds (Python `READ_TYPES`). */
const READ_TYPES: readonly string[] = ["reviewer", "fleet-scoped-reader", "explorer", "Explore", "research"];
const VERBS = /(?<![a-z0-9_])(?:fix|fixes|fixing|fixed|cure|cures|curing|repair|repairs|repairing|convert|converts|converting|port|ports|porting|build|builds|building|implement|implements|implementing|make[^\n]{0,40}?(?<![a-z0-9_])(?:fast|faster|native|quicker))(?![a-z0-9_])/u;
const WORD = /[A-Za-z0-9_./-]+/g;
const FILE = /^[A-Za-z0-9_-]+\.(?:py|rs|ts|js|mjs|md|json|toml|go|sh|yaml|yml)$/;
const MODULE = /^[a-z_][a-z0-9_]*(?:\.[a-z_][a-z0-9_]*)+$/;
const CRATE = /^[a-z][a-z0-9]*(?:-[a-z0-9]+)+$/;
const REVERT = /^[ \t]*(?:keeper[ \t]+)?revert(?![a-z0-9_])/;
const CANDIDATES_PER_PATH = 8;
// Where fleet's lines start in a brief. crates/fleetd-hooks/src/history/search.rs cuts a brief here (FLEET_MARK), so no
// reader of "what the caller asked" takes these for the caller's words.
const MARK = "[fleet wrote the lines below, not your caller]";
const ORDER = "Last good on the paths named above: read these before you build; name what changed since.";
/** Every character fleet adds to the brief, the blank line before the mark included. */
const ADDED_MAX = 600;

type Map = { readonly [key: string]: Json };

function text(value: Json | undefined): string {
  return typeof value === "string" ? value : "";
}

function lower(value: string): string {
  return value.replace(/[A-Z]/g, (c) => String.fromCharCode(c.charCodeAt(0) + 32));
}

/** Python's truth of a JSON value. */
function truthy(value: Json | undefined): boolean {
  if (value === null || value === undefined) return false;
  if (Array.isArray(value)) return value.length > 0;
  if (typeof value === "object") return Object.keys(value).length > 0;
  return value !== false && value !== 0 && value !== "";
}

/** Python's `int()` of a setting the catalog types as an int. */
function int(value: Json | undefined, what: string): number {
  if (typeof value === "number") return Math.trunc(value);
  if (typeof value === "boolean") return value ? 1 : 0;
  throw new TypeError(what + " is not a number: " + JSON.stringify(value ?? null));
}

/** `x or ()` as a list of its items. */
function words(value: Json | undefined): readonly Json[] {
  if (!truthy(value)) return [];
  if (Array.isArray(value)) return value;
  if (typeof value === "string") return Array.from(value);
  if (typeof value === "object" && value !== null) return Object.keys(value);
  throw new TypeError("object is not iterable");
}

function changeBrief(host: Host, kind: string, description: string): boolean {
  if (words(host.fact("setting", "spawn_door.lastgood.agent_types")).some((k) => k === kind)) return true;
  if (READ_TYPES.includes(kind)) return false;
  return VERBS.test(lower(description));
}

function candidates(body: string, crateDirs: readonly Json[], cap: number): string[] {
  const paths: string[] = [];
  const modules: string[] = [];
  const crates: string[] = [];
  for (const m of body.matchAll(WORD)) {
    let word = m[0];
    if (word.startsWith("//") || word.includes("..")) continue;
    word = word.replace(/[./]+$/, "").replace(/^(?:\.\/)+/, "");
    if (!word) continue;
    if (word.includes("/") || FILE.test(word)) paths.push(word);
    else if (MODULE.test(word)) modules.push(word.split(".").join("/") + ".py");
    else if (CRATE.test(word)) {
      for (const d of crateDirs) {
        if (typeof d === "string" && d.replace(/^\/+|\/+$/g, "")) crates.push(d.replace(/\/+$/, "") + "/" + word);
      }
    }
  }
  const out: string[] = [];
  for (const name of [...paths, ...modules, ...crates]) {
    if (!out.includes(name)) out.push(name);
    if (out.length >= cap) break;
  }
  return out;
}

function cut(value: string, max: number): string {
  const points = Array.from(value);
  return points.length <= max ? value : points.slice(0, Math.max(0, max - 3)).join("") + "...";
}

/** The lines added to the brief: one a path, sha and subject a commit, subjects cut so all of it stays in ADDED_MAX. */
function addedText(rows: readonly Map[]): string {
  let kept = rows.slice();
  for (;;) {
    const commits = kept.reduce((n, row) => n + (row["commits"] as readonly Map[]).length, 0);
    const written = (subjectMax: number): string => ["", "", MARK, ORDER, ...kept.map((row) =>
      text(row["path"]) + ": " + (row["commits"] as readonly Map[]).map((commit) => {
        const title = text(commit["subject"]);
        return text(commit["sha"]) + " " + (REVERT.test(lower(title)) ? "REVERT " : "") + cut(title, subjectMax);
      }).join(" | "))].join("\n");
    const room = Math.floor((ADDED_MAX - Array.from(written(0)).length) / Math.max(1, commits));
    // Under 12 characters a subject says nothing: the last path goes instead.
    if (room >= 12 || kept.length === 1) return Array.from(written(Math.max(0, room))).slice(0, ADDED_MAX).join("");
    kept = kept.slice(0, -1);
  }
}

/** The caller's line on whose realm the named paths are, "" when they are its own or nobody's: three seats at most, each with
 * the first path of its own, so it stays under 300 characters. */
function realmLine(host: Host, at: string, paths: readonly string[]): string {
  const seats: string[] = [];
  const said: string[] = [];
  for (const row of host.fact("realm.of", { at, paths })) {
    if (seats.includes(row.seat) || seats.length === 3) continue;
    seats.push(row.seat);
    said.push(cut(row.seat, 32) + " (" + cut(row.path.split("/").pop() ?? "", 20) + ")");
  }
  if (!said.length) return "";
  return "realm of " + said.join(", ") + ". Look facts up; ask it only what stands nowhere: what was tried, why, what is under way.";
}

export function judge(facts: Facts, host: Host): Verdict {
  if (!truthy(host.fact("setting", "spawn_door.lastgood.enabled"))) return ABSTAIN;
  const raw = host.fact("payload", "tool_input");
  const inputs: Map = raw !== null && typeof raw === "object" && !Array.isArray(raw) ? (raw as Map) : {};
  const description = text(inputs["description"]);
  const prompt = text(inputs["prompt"]);
  // A brief that already carries the mark (a parent handing on a brief it was given) is left as it is.
  if (!changeBrief(host, text(inputs["subagent_type"]), description) || facts.cwd === null || prompt.includes(MARK)) return ABSTAIN;
  const limit = int(host.fact("setting", "spawn_door.lastgood.paths"), "spawn_door.lastgood.paths");
  const names = candidates(description + "\n" + prompt,
    words(host.fact("setting", "spawn_door.lastgood.crate_dirs")), limit * CANDIDATES_PER_PATH);
  if (!names.length || limit <= 0) return ABSTAIN;
  const rows = host.fact("git.path_log", {
    at: facts.cwd, paths: names, limit,
    commits: int(host.fact("setting", "spawn_door.lastgood.commits"), "spawn_door.lastgood.commits"),
    budget_ms: int(host.fact("setting", "spawn_door.lastgood.budget_ms"), "spawn_door.lastgood.budget_ms"),
  });
  const realm = realmLine(host, facts.cwd, names);
  // A call with no brief in words has no end to add to.
  if (rows === null || !rows.length || !prompt) return realm ? { kind: "note", text: "[fleet spawn-door] " + realm } : ABSTAIN;
  return {
    kind: "rewrite",
    fields: { prompt: prompt + addedText(rows as unknown as readonly Map[]) },
    note: "[fleet spawn-door] the last commits on the paths this brief names go to the helper, at the end of its brief." + (realm ? " " + realm : ""),
  };
}