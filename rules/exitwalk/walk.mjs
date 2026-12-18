// exitwalk: every way out that a refusal names is tried once and works.
//
// The walker loads every rule in rules/files.txt that can refuse, drives it to refusal with the per-rule
// trigger of rules/exitwalk/triggers.json, reads the way out its reason names (backtick-quoted tokens are the
// strong signal), applies that exact exit, and asks the SAME rule again. Per rule, one verdict:
//
//   EXIT-WORKS        the exit the text names is expressible and the same rule passes under it
//   EXIT-DEAD         the exit is expressible but the rule still refuses, or it names nothing expressible
//   EXIT-DEAD-SCHEMA  the exit works at the rule layer but names a field the tool's input shape never carries
//                     (the owner case: TaskStop has no --force, no description; schema read off the harness replay corpus)
//   OTHER-COMMAND     the exit is a different command (`pgrep -a`, `kill PID`): not mechanically testable here, listed
//   SETTINGS-INFO     the text appends settings switches wholesale "(settings a.b c|d)": information, not an exit
//   SOCIAL-EXIT       the way out is asking someone: not mechanically testable, listed
//   NO-EXIT-NAMED     the refusal names no way out at all
//   UNTRIGGERABLE     the walker could not drive this rule to refusal in this slice: listed, not failed
//
// A refusal can also name its way out in prose, not a backtick: "run the same stop again". That exit is the
// identical call re-issued after the verdict's own effects land, so the walker applies the refuse verdict's
// `set_state` effects to a scratch copy of the fact map (state.session's value becomes the effect's `value`,
// its version `expect` + 1, `now` unchanged) and asks the same rule the same call again. A repeat that still
// refuses is EXIT-DEAD like any other dead exit.
//
// Honest limits of this slice, said once here rather than per row: host.fact is answered from the trigger table,
// never computed; shell.parse/git facts are the trigger's own fabrication, so a trigger is only as faithful as its
// author. The schema table (rules/exitwalk/tool-schema.json) is read off the harness replay corpus plus the harness
// evidence of what a tool input carries; a field absent there is treated as inexpressible.
//
// Usage: node rules/exitwalk/walk.mjs [--json] [--include-fixture]
// Exit code 1 when any walked rule is EXIT-DEAD or EXIT-DEAD-SCHEMA; 0 otherwise.

import { readFileSync } from "node:fs";
import { fileURLToPath, pathToFileURL } from "node:url";
import { dirname, join } from "node:path";

const HERE = dirname(fileURLToPath(import.meta.url));
const RULES = join(HERE, "..");

const args = process.argv.slice(2);
const AS_JSON = args.includes("--json");
const INCLUDE_FIXTURE = args.includes("--include-fixture");

function readJson(path) {
  return JSON.parse(readFileSync(path, "utf8"));
}

const triggers = readJson(join(HERE, "triggers.json"));
const schemaTable = readJson(join(HERE, "tool-schema.json"));

/** The tool-input fields a tool's hook payload can express, per the schema table; null means unknown (no evidence). */
function expressibleFields(tool) {
  return Object.prototype.hasOwnProperty.call(schemaTable.tools, tool) ? schemaTable.tools[tool] : null;
}

/** A naive shell.read for ONE simple command line: whitespace-split words, no quotes, no expansions, no redirects,
 * no chains. Honest only for inputs written inside that fragment — every trigger that relies on it is. Anything the
 * naive reader cannot say (a quote, a pipe, a substitution) marks the read `unread`, exactly as the real reader
 * answers what it cannot read, so a rule that defers on unread input defers here too rather than being misjudged. */
function naiveShellRead(text, cwd) {
  const unread = /["'`$\\|;&<>()[\]{}]/.test(text) ? "naive reader: shell syntax past one bare command" : null;
  const words = text.split(/\s+/).filter((w) => w !== "").map((w) => ({
    text: w, dynamic: false, glob: false, literal_prefix: w, split: false,
  }));
  const commands = unread !== null || words.length === 0 ? [] : [{
    program: words[0].text.includes("/") ? words[0].text.slice(words[0].text.lastIndexOf("/") + 1) : words[0].text,
    origin: "top",
    host: null,
    words,
    args: words.slice(1),
    assigns: {},
    redirects: [],
    cwd: cwd ?? null,
    cwd_unsettled: false,
    cwds: cwd ? [cwd] : [],
    wrapped: [],
    stdin_body: null,
    piped_from: null,
  }];
  return {
    commands, scripts: [], unread, bound: {}, assigned: [], loops: 0, loop_bodies: [], cwd_unsettled: false,
  };
}

/** A host whose facts come from the trigger table, plus a naive shell.parse of the payload's command when the table
 * does not hold one. Any other fact it does not hold answers null and is logged. */
function fakeHost(facts, log) {
  return {
    fact(...call) {
      const name = call[0];
      let key;
      if (name === "setting") key = "setting:" + String(call[1]);
      else if (name === "env") key = "env:" + String(call[1]);
      else if (name === "payload") key = "payload:" + String(call[1]);
      else key = name;
      if (name === "payload" && call[1] === "tool_input") return facts.payloadToolInput;
      if (Object.prototype.hasOwnProperty.call(facts.map, key)) return facts.map[key];
      if ((name === "shell.parse" || name === "shell.read") && typeof facts.payloadToolInput?.command === "string") {
        return naiveShellRead(facts.payloadToolInput.command, facts.cwd ?? null);
      }
      log.missing.push(key);
      return null;
    },
  };
}

/** Facts scalars (the judge's first argument) out of a trigger. */
function factsScalars(trigger) {
  const input = trigger.tool_input ?? {};
  const command = typeof input.command === "string" ? input.command : null;
  const target = typeof input.file_path === "string" ? input.file_path
    : typeof input.notebook_path === "string" ? input.notebook_path : null;
  return {
    event: trigger.event ?? "PreToolUse",
    tool: trigger.tool ?? null,
    command,
    command_chars: command === null ? null : Array.from(command).length,
    cwd: trigger.cwd ?? null,
    seat: trigger.seat ?? null,
    target,
  };
}

/** Run one rule once. Returns the verdict. */
function runOnce(rule, trigger, toolInput, log) {
  const facts = {
    map: trigger.facts ?? {},
    payloadToolInput: toolInput,
  };
  const scalars = factsScalars({ ...trigger, tool_input: toolInput });
  return rule.judge(scalars, fakeHost(facts, log));
}

/** The backtick-quoted tokens of a refusal reason, settings appendages "(settings ...)" removed first. */
function exitTokens(reason) {
  const stripped = reason.replace(/\(settings [^)]*\)/g, " ");
  const out = [];
  for (const m of stripped.matchAll(/`([^`]+)`/g)) out.push(m[1]);
  return { tokens: out, settingsAppendage: /\(settings [^)]*\)/.test(reason) };
}

const COMMAND_WORDS = new Set([
  "git", "fleet", "fab", "pgrep", "pkill", "kill", "systemctl", "gh", "obb", "ssh", "mkdir", "touch", "cat", "echo",
]);

/** Classify one backtick token: flag (input mutation), command (a different command), setting key, path write, other. */
function classifyToken(token) {
  const first = token.split(/\s+/)[0];
  if (/^--?[a-z][a-z0-9-]*$/i.test(token) && !token.includes(" ")) return "flag";
  if (/^[a-z][a-z0-9_]*\.[a-z0-9_.]+$/i.test(token) && !token.includes(" ")) return "setting-key";
  if (COMMAND_WORDS.has(first) || (token.includes(" ") && /^[a-z][a-z0-9_-]*$/.test(first))) return "command";
  if (token.startsWith("/") || token.startsWith("~/") || token.startsWith(".")) return "path";
  return "other";
}

/** The mutations a flag exit tries, in order. Each names how it carries the flag into the input. */
function flagMutations(token, toolInput) {
  const bare = token.replace(/^--?/, "");
  const out = [];
  out.push({ how: "field:" + bare, input: { ...toolInput, [bare]: true } });
  const desc = typeof toolInput.description === "string" ? toolInput.description + " " + token : token;
  out.push({ how: "description-word:" + token, input: { ...toolInput, description: desc } });
  const descBare = typeof toolInput.description === "string" ? toolInput.description + " " + bare : bare;
  out.push({ how: "description-word:" + bare, input: { ...toolInput, description: descBare } });
  if (typeof toolInput.command === "string") {
    out.push({ how: "command-word:" + token, input: { ...toolInput, command: toolInput.command + " " + token } });
  }
  return out;
}

/** The facts map with the verdict's own `set_state` effects applied, as the host would persist them: each one
 * rewrites `state.session` to the effect's `value` at version `expect` + 1, the snapshot's `now` held. Any other
 * effect op is not applied — this slice walks only the state a rule journals for its own next call. */
function factsAfterEffects(trigger, verdict) {
  const effects = Array.isArray(verdict?.effects) ? verdict.effects : [];
  const setStates = effects.filter((e) => e && e.op === "set_state" && e.args && typeof e.args === "object");
  if (setStates.length === 0) return null;
  const map = { ...(trigger.facts ?? {}) };
  for (const e of setStates) {
    const prev = map["state.session"];
    if (prev === null || typeof prev !== "object" || typeof prev.now !== "number") return null;
    map["state.session"] = {
      ...prev,
      version: typeof e.args.expect === "number" ? e.args.expect + 1 : (prev.version ?? 0) + 1,
      state: e.args.value ?? null,
    };
  }
  return { ...trigger, facts: map };
}

/** Does the refusal name the identical call again as its way out? Narrow on purpose: a verb of re-issuing the
 * call ("run", "repeat", "retry", "send", "call") or "the same <thing>" closed by "again", inside one sentence. */
const REPEAT_EXIT = /\b(?:run|repeat|re-?try|re-?issue|send|call)\b[^.;]{0,80}\bagain\b|\bsame\b[^.;]{0,60}\bagain\b/i;

/** Is a mutation expressible in the tool's input shape? command/description/unknown fields are checked against the
 * schema table; a tool with no evidence (null) leaves the mutation untainted. */
function mutationExpressible(tool, how) {
  const fields = expressibleFields(tool);
  if (fields === null) return { expressible: true, why: null };
  if (how.startsWith("field:")) {
    const field = how.slice("field:".length);
    if (!fields.includes(field)) {
      return { expressible: false, why: tool + " input carries only [" + fields.join(", ") + "]; no `" + field + "` field" };
    }
  }
  if (how.startsWith("description-word") && !fields.includes("description")) {
    return { expressible: false, why: tool + " input carries only [" + fields.join(", ") + "]; no `description` field" };
  }
  if (how.startsWith("command-word") && !fields.includes("command")) {
    return { expressible: false, why: tool + " input carries only [" + fields.join(", ") + "]; no `command` field" };
  }
  return { expressible: true, why: null };
}

/** Walk one rule. Returns its row. */
async function walkRule(file, name) {
  const row = {
    rule: name, file, verdict: "UNTRIGGERABLE", reason: "no trigger in rules/exitwalk/triggers.json",
    refusal: null, exits: [],
  };
  const trigger = triggers.rules[name];
  if (trigger === undefined) return row;
  let rule;
  try {
    rule = await import(pathToFileURL(join(RULES, file)).href);
  } catch (e) {
    row.reason = "import failed: " + e.message;
    return row;
  }
  if (typeof rule.judge !== "function") {
    row.reason = "no judge export";
    return row;
  }
  const log = { missing: [] };
  let verdict;
  try {
    verdict = runOnce(rule, trigger, trigger.tool_input ?? {}, log);
  } catch (e) {
    row.reason = "judge threw: " + e.message;
    return row;
  }
  if (!verdict || verdict.kind !== "refuse") {
    row.reason = "trigger did not drive it to refusal (got " + (verdict ? verdict.kind : "nothing") + ")" +
      (log.missing.length ? "; facts unanswered: " + [...new Set(log.missing)].join(", ") : "");
    return row;
  }
  row.refusal = verdict.reason ?? "";
  const reason = row.refusal;
  const { tokens, settingsAppendage } = exitTokens(reason);
  const social = /ask the owner|ask @|owner's go|owner ruling|ask someone/i.test(reason);
  const exits = [];
  let flagTested = false;
  for (const token of tokens) {
    const kind = classifyToken(token);
    const exit = { token, kind, result: null, detail: null };
    if (kind === "flag" && !flagTested) {
      flagTested = true;
      let works = null;
      let schemaDead = null;
      for (const mutation of flagMutations(token, trigger.tool_input ?? {})) {
        const again = runOnce(rule, trigger, mutation.input, { missing: [] });
        if (again && again.kind !== "refuse") {
          const express = mutationExpressible(trigger.tool ?? "", mutation.how);
          if (express.expressible) {
            works = mutation.how;
            break;
          }
          schemaDead = mutation.how + " — " + express.why;
        }
      }
      if (works !== null) {
        exit.result = "EXIT-WORKS";
        exit.detail = "passes with " + works;
      } else if (schemaDead !== null) {
        exit.result = "EXIT-DEAD-SCHEMA";
        exit.detail = schemaDead;
      } else {
        exit.result = "EXIT-DEAD";
        exit.detail = "the rule still refuses under every expressible mutation of " + token;
      }
    } else if (kind === "command") {
      exit.result = "OTHER-COMMAND";
    } else if (kind === "setting-key") {
      exit.result = "SETTINGS-INFO";
    } else if (kind === "path") {
      exit.result = "FILE-WRITE";
    } else {
      exit.result = "UNCLASSIFIED";
    }
    exits.push(exit);
  }
  // The prose exit: the refusal names the identical call again ("run the same stop again"). Try it — the same
  // rule, the same tool_input, the fact map with the verdict's own set_state effects landed.
  if (REPEAT_EXIT.test(reason)) {
    const exit = { token: "(the same call, again)", kind: "repeat-call", result: null, detail: null };
    const applied = factsAfterEffects(trigger, verdict);
    if (applied === null) {
      exit.result = "REPEAT-UNTESTED";
      exit.detail = "names a repeat but carries no set_state effect this slice can land";
    } else {
      const again = runOnce(rule, applied, trigger.tool_input ?? {}, { missing: [] });
      if (again && again.kind !== "refuse") {
        exit.result = "EXIT-WORKS";
        exit.detail = "the same call passes once the refusal's set_state effect lands";
      } else {
        exit.result = "EXIT-DEAD";
        exit.detail = "the same call still refuses on the repeat" +
          (again && again.reason ? ": " + String(again.reason).slice(0, 120) : "");
      }
    }
    exits.push(exit);
  }
  row.exits = exits;
  // The row's verdict: the worst mechanically meaningful exit outcome, else the shape of what it names.
  const results = exits.map((e) => e.result);
  if (results.includes("EXIT-DEAD")) row.verdict = "EXIT-DEAD";
  else if (results.includes("EXIT-DEAD-SCHEMA")) row.verdict = "EXIT-DEAD-SCHEMA";
  else if (results.includes("EXIT-WORKS")) row.verdict = "EXIT-WORKS";
  else if (exits.length === 0) {
    row.verdict = settingsAppendage ? "SETTINGS-INFO" : social ? "SOCIAL-EXIT" : "NO-EXIT-NAMED";
  } else if (results.includes("OTHER-COMMAND")) row.verdict = social ? "SOCIAL-EXIT" : "OTHER-COMMAND";
  else if (results.includes("FILE-WRITE")) row.verdict = "FILE-WRITE";
  else if (results.includes("SETTINGS-INFO")) row.verdict = "SETTINGS-INFO";
  else if (results.includes("REPEAT-UNTESTED")) row.verdict = "REPEAT-UNTESTED";
  else row.verdict = exits[0].result ?? "NO-EXIT-NAMED";
  row.reason = null;
  return row;
}

/** The rule files of files.txt that hold a refuse site, in files.txt order. */
function refusingRules() {
  const list = readFileSync(join(RULES, "files.txt"), "utf8")
    .split("\n").map((l) => l.trim()).filter((l) => l !== "" && !l.startsWith("#"));
  const out = [];
  for (const file of list) {
    let src;
    try {
      src = readFileSync(join(RULES, file), "utf8");
    } catch {
      continue;
    }
    if (!file.endsWith(".d.ts") && /kind:\s*"refuse"/.test(src)) out.push({ file, name: file.replace(/\.ts$/, "") });
  }
  return out;
}

export async function walk(opts = {}) {
  const rows = [];
  const rules = refusingRules();
  if (opts.includeFixture) rules.push({ file: "exitwalk/fixture/dead_exit.js", name: "fixture_dead_exit" });
  for (const { file, name } of rules) rows.push(await walkRule(file, name));
  const dead = rows.filter((r) => r.verdict === "EXIT-DEAD" || r.verdict === "EXIT-DEAD-SCHEMA");
  return { rows, dead, ok: dead.length === 0 };
}

const isMain = process.argv[1] && fileURLToPath(import.meta.url) === process.argv[1];
if (isMain) {
  const { rows, dead, ok } = await walk({ includeFixture: INCLUDE_FIXTURE });
  if (AS_JSON) {
    console.log(JSON.stringify({ rows, dead: dead.map((r) => r.rule), ok }, null, 1));
  } else {
    for (const r of rows) {
      const detail = r.reason ?? (r.exits.length
        ? r.exits.map((e) => e.result === null ? e.token : e.token + "=" + e.result + (e.detail ? " (" + e.detail + ")" : "")).join("; ")
        : "no backtick exit in refusal text");
      console.log(r.rule.padEnd(24) + " " + r.verdict.padEnd(17) + " " + detail.slice(0, 300));
    }
    console.log("");
    console.log(ok ? "WALK OK: no dead exit among walked rules" :
      "WALK RED: " + dead.length + " dead exit(s): " + dead.map((r) => r.rule).join(", "));
  }
  process.exit(ok ? 0 : 1);
}
