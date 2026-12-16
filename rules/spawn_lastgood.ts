// fleetd/hooks/rungs/spawn_lastgood.py as a hosted rule: a build or fix brief that names repository paths gets ONE note
// naming the last commits on each (a revert marked), and the spawn goes on.
//
// Ported line for line: the change-brief test (`change_brief`), the name sweep (`candidates`) and the text (`note_text`).
// The world read is one fact, `git.path_log` (rust/crates/fleetd-rulehost/src/path_log.rs, fleetd/whatchanged.py
// `path_log` on the Python side): the commits on the first names the caller's worktree has (or had), inside a hard
// budget. Its null (past the budget, a git failure) and its [] (no repository, no name resolved) both say nothing:
// this rule never refuses and never waits.
//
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
    "setting:spawn_door.lastgood.budget_ms", "git.path_log",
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
const SUBJECT_MAX = 100;
const HEAD = "[fleet spawn-door] last good: the last commits on the paths this brief names, newest first (read before building):";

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

function subject(value: string): string {
  const points = Array.from(value);
  return points.length <= SUBJECT_MAX ? value : points.slice(0, SUBJECT_MAX).join("") + "...";
}

function noteText(rows: readonly Map[]): string {
  const lines = [HEAD];
  const reverts: string[] = [];
  for (const row of rows) {
    const said: string[] = [];
    for (const commit of row["commits"] as readonly Map[]) {
      const sha = text(commit["sha"]), title = text(commit["subject"]);
      const revert = REVERT.test(lower(title));
      if (revert) reverts.push(sha);
      said.push(sha + " " + text(commit["ago"]) + " " + (revert ? "REVERT " : "") + subject(title));
    }
    lines.push("  " + text(row["path"]) + ": " + said.join(" | "));
  }
  if (reverts.length) {
    lines.push("  A REVERT took that change out on purpose: read why (git show " + reverts.join(" ") +
      ") before building it again.");
  }
  return lines.join("\n");
}

export function judge(facts: Facts, host: Host): Verdict {
  if (!truthy(host.fact("setting", "spawn_door.lastgood.enabled"))) return ABSTAIN;
  const raw = host.fact("payload", "tool_input");
  const inputs: Map = raw !== null && typeof raw === "object" && !Array.isArray(raw) ? (raw as Map) : {};
  const description = text(inputs["description"]);
  if (!changeBrief(host, text(inputs["subagent_type"]), description) || facts.cwd === null) return ABSTAIN;
  const limit = int(host.fact("setting", "spawn_door.lastgood.paths"), "spawn_door.lastgood.paths");
  const names = candidates(description + "\n" + text(inputs["prompt"]),
    words(host.fact("setting", "spawn_door.lastgood.crate_dirs")), limit * CANDIDATES_PER_PATH);
  if (!names.length || limit <= 0) return ABSTAIN;
  const rows = host.fact("git.path_log", {
    at: facts.cwd, paths: names, limit,
    commits: int(host.fact("setting", "spawn_door.lastgood.commits"), "spawn_door.lastgood.commits"),
    budget_ms: int(host.fact("setting", "spawn_door.lastgood.budget_ms"), "spawn_door.lastgood.budget_ms"),
  });
  if (rows === null || !rows.length) return ABSTAIN;
  return { kind: "note", text: noteText(rows as unknown as readonly Map[]) };
}