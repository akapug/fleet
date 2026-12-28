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
//   OTHER-COMMAND     the exit is a different command on the SAME surface the rule judges (a Bash rule's `fleet ...`
//                     exit nobody declared a try for): not mechanically testable here, listed
//   OTHER-SURFACE     the exit is a shell command but the rule judges another surface (a Stop event, a Task or Agent
//                     spawn, a Grep call): the command never reaches this rule, so it cannot be tried here, listed
//   SETTINGS-INFO     the text appends settings switches wholesale "(settings a.b c|d)": information, not an exit
//   SOCIAL-EXIT       the way out is asking someone: not mechanically testable, listed
//   NO-EXIT-NAMED     the refusal names no way out at all
//   PROSE-EXIT        every backtick token quotes the refused call, an example or a mention — the way out the text
//                     names is prose this slice does not parse, listed
//   EXIT-UNDECLARED   the text names a way out (an imperative clause points at the token) on a surface this walker
//                     can judge, but triggers.json declares no exit_tries row for it: a coverage hole, FAILED by
//                     the test — declare the try or fix the sentence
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

/** Run one rule once. Returns the verdict. `factOverrides` lays over the trigger's fact map for this call only;
 * `refreshShell` drops the fabricated shell.parse/shell.read first, so a retried command is parsed from ITS OWN text
 * (those facts describe the call, never the environment — a stale parse of the refused command would judge the wrong
 * argv). */
function runOnce(rule, trigger, toolInput, log, factOverrides = null, refreshShell = false) {
  const map = { ...(trigger.facts ?? {}) };
  if (refreshShell) {
    delete map["shell.parse"];
    delete map["shell.read"];
  }
  if (factOverrides !== null) Object.assign(map, factOverrides);
  const facts = {
    map,
    payloadToolInput: toolInput,
  };
  const scalars = factsScalars({ ...trigger, tool_input: toolInput });
  return rule.judge(scalars, fakeHost(facts, log));
}

/** The backtick-quoted tokens of a refusal reason, settings appendages "(settings ...)" removed first. Each token
 * carries its span in the reason so the exit-candidate read below can see the clause that points at it. */
function exitTokens(reason) {
  const stripped = reason.replace(/\(settings [^)]*\)/g, " ");
  const out = [];
  for (const m of stripped.matchAll(/`([^`]+)`/g)) out.push({ token: m[1], start: m.index, end: m.index + m[0].length });
  return { tokens: out, settingsAppendage: /\(settings [^)]*\)/.test(reason), stripped };
}

/** Clause boundaries inside a refusal reason: sentence ends and line breaks. A ";" splits a clause too — the text
 * after it governs the next token, not the one before. */
const CLAUSE_END = /[.!?\n;]/;

/** Does the clause before the token aim an imperative or an alternative at it? Verb cues in their common inflections
 * plus the connectives that introduce a way out ("or `x`", "with `x`", "instead: `x`"). Word-bounded on purpose:
 * "settings" must not cue through "set", "runs" must not cue through "run" — wait, "runs" IS a cue ("runs `fleet
 * away`"), so the list names the inflections outright rather than stemming. */
const PRE_CUE = /\b(?:runs?|uses?|used|using|does|did|done|sending|sends?|pass(?:es|ed|ing)?|adds?|added|writes?|writing|wrote|names?|naming|have|has|having|asks?|asked|reads?|reading|checks?|checked|waits?|waiting|holds?|holding|stops?|stopped|merges?|merged|push(?:es|ed|ing)?|rewrites?|rewrite|refers?|referred|cites?|calls?|called|tries?|tried|go(?:es|ne)?|takes?|taken|gives?|gave|sets?|setting|lets?|allowed?|creates?|created|instead|or|with|via|through|first|then|before|after|per|until|till|once|give|gave|let|make|makes|made|keep|keeps|kept|put|puts)\b/i;
/** A clause that opens ON the token can still be an exit when what follows says what it is for ("`git stash push -m
 * <tag>` is how the safe path creates one"). */
const POST_CUE = /\b(?:is|are|was|were|be|been|being)\s+(?:how|the|a|an|what|why|where|when)\b|\b(?:lets?|allows?|helps?|works?|pass(?:es|ed|ing)?|safe|right|instead|first|then|before|after|once|until|per)\b/i;
/** "never `stash@{N}`", "not the one you named": a cue word aimed AWAY from the token, so the backtick quotes the bad
 * form, not a way out. */
const NEGATION = /\b(?:never|not|no|without|don't|do not|doesn't|isn't|aren't|wasn't|werent|avoid|skip|except|rather than|instead of)\s*$/i;

/** Is this backtick token a way out the text names, or a quote of the refused call / an example / a mention? A token is
 * a candidate when its clause aims an imperative or alternative at it (before it, or — for a token that opens its
 * clause — a "is how/lets/allows" after it), and no negation stands between the cue and the token. Only a label: the
 * declared exit_tries run whatever this says, so a misread here under-covers, never fakes a pass. */
function exitCandidate(reason, start, end) {
  let cs = 0;
  for (let i = start - 1; i >= 0; i--) {
    if (CLAUSE_END.test(reason[i])) { cs = i + 1; break; }
  }
  let ce = reason.length;
  for (let i = end; i < reason.length; i++) {
    if (CLAUSE_END.test(reason[i])) { ce = i; break; }
  }
  const pre = reason.slice(cs, start);
  const post = reason.slice(end, ce);
  if (NEGATION.test(pre)) return false;
  return PRE_CUE.test(pre) || POST_CUE.test(post);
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

/** The declared tries of triggers.json `exit_tries`: the per-rule, per-token exits the walker runs verbatim. Each row
 * is { match, how, ... }: `match` is a substring of the backtick token it answers (first row in list order wins, so a
 * more specific form lists first); `how` is one of:
 *   command   the token names a shell command: tool_input.command becomes `command` (the concrete form — placeholders
 *             already substituted by the declaring author), shell.parse/shell.read are re-read off THAT text, and
 *             `facts` lays over the trigger's fact map for this call only (a fact that described the REFUSED command,
 *             like git.calls or pkill.matches_empty, is overridden here; environment facts are not).
 *   input     a same-call exit: `set` merges into tool_input (a Grep's `path`, a flag field).
 *   brief     a same-call exit on a spawn: `line` is appended to description (or prompt when there is none) — the
 *             PRIOR-ART:/OWNER-CLEARED-NEW:/FABLE: lines a spawn brief carries.
 *   memory-check  a same-call exit on a memory Write: `check` is written as the frontmatter `check:` line.
 *   skip          the author declares this token a mention, quote or component of another exit, not a way out of
 *             its own: it classifies QUOTED with the declared detail, and still counts as matched (a stale skip
 *             fails like a stale try).
 * `match` is a substring of the backtick token, or an exact match when it starts with "=" (`=fleet away` answers the
 * token `fleet away` and not `fleet away status`). First row in list order wins, so a more specific form lists first.
 * A declared try is the author's statement that this token IS a way out; a skip is the statement that it is NOT; both
 * run whatever the clause heuristic says, so a misread there under-covers, never fakes a pass. */
function applyTry(trigger, toolInput, spec) {
  const input = { ...(toolInput ?? {}) };
  const facts = spec.facts && typeof spec.facts === "object" ? spec.facts : null;
  if (spec.how === "command") {
    input.command = spec.command;
    return { input, facts, refreshShell: true };
  }
  if (spec.how === "input") {
    Object.assign(input, spec.set ?? {});
    return { input, facts, refreshShell: false };
  }
  if (spec.how === "brief") {
    const field = typeof input.description === "string" && input.description !== "" ? "description" : "prompt";
    input[field] = (typeof input[field] === "string" ? input[field] : "") + "\n" + spec.line;
    return { input, facts, refreshShell: false };
  }
  if (spec.how === "memory-check") {
    input.content = String(input.content ?? "").replace(/^---\n/, "---\ncheck: " + spec.check + "\n");
    return { input, facts, refreshShell: false };
  }
  return null;
}

/** Run one declared try against the rule. EXIT-WORKS when the same rule does not refuse the exit call (note and
 * abstain both pass: the exit is not blocked HERE), EXIT-DEAD when it still refuses, EXIT-UNTESTED when the judge
 * throws or the fabricated facts cannot carry the retry — a coverage hole the walk fails on, like EXIT-UNDECLARED. */
function tryExit(rule, trigger, spec) {
  const applied = applyTry(trigger, trigger.tool_input ?? {}, spec);
  if (applied === null) return { result: "EXIT-UNTESTED", detail: "unknown exit_tries how: " + spec.how };
  let again;
  try {
    again = runOnce(rule, trigger, applied.input, { missing: [] }, applied.facts, applied.refreshShell);
  } catch (e) {
    return { result: "EXIT-UNTESTED", detail: "judge threw on the exit call: " + e.message };
  }
  if (again && again.kind !== "refuse") {
    return { result: "EXIT-WORKS", detail: "passes as " + again.kind };
  }
  return {
    result: "EXIT-DEAD",
    detail: "the same rule still refuses the named exit" + (again && again.reason ? ": " + String(again.reason).slice(0, 140) : ""),
  };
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
  const { tokens, settingsAppendage, stripped } = exitTokens(reason);
  const social = /ask the owner|ask @|owner's go|owner ruling|ask someone|have the owner run|owner run\b/i.test(reason);
  const tries = Array.isArray(trigger.exit_tries) ? trigger.exit_tries : [];
  const exits = [];
  const matchedTries = new Set();
  let flagTested = false;
  for (const { token, start, end } of tokens) {
    const kind = classifyToken(token);
    const exit = { token, kind, result: null, detail: null };
    // A declared exit_tries row is the author's statement about this token: a try runs verbatim, a skip declares it a
    // mention or a component — whatever the clause heuristic would say. First matching row in list order wins.
    const spec = tries.find((t) => typeof t.match === "string" &&
      (t.match.startsWith("=") ? token === t.match.slice(1) : token.includes(t.match)));
    if (spec !== undefined) {
      matchedTries.add(spec);
      if (spec.how === "skip") {
        exit.result = "QUOTED";
        exit.detail = typeof spec.detail === "string" ? spec.detail : "declared a mention or a component of another exit, not a way out of its own";
      } else {
        const tried = tryExit(rule, trigger, spec);
        exit.result = tried.result;
        exit.detail = tried.detail;
      }
      exits.push(exit);
      continue;
    }
    // Not an exit at all: the backtick quotes the refused call, an example, or a mention. Honest label, not tried.
    if (!exitCandidate(stripped, start, end)) {
      exit.result = "QUOTED";
      exit.detail = "the backtick quotes the refused call, an example or a mention — the clause aims no way out at it";
      exits.push(exit);
      continue;
    }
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
      if (social) {
        exit.result = "SOCIAL-EXIT";
        exit.detail = "the way out asks the owner to run it";
      } else if (trigger.tool === "Bash") {
        // A shell command a Bash rule judges, named as a way out, with no declared try: the coverage hole this walk
        // exists to catch. Failed by the test until triggers.json declares the try (or the sentence changes).
        exit.result = "EXIT-UNDECLARED";
        exit.detail = "a Bash command the text names as a way out, with no exit_tries row — declare the try or fix the sentence";
      } else {
        exit.result = "OTHER-SURFACE";
        exit.detail = "a shell command, but this rule judges " + (trigger.tool ?? "a " + (trigger.event ?? "non-Bash") + " event") + " calls — the command never reaches it";
      }
    } else if (kind === "setting-key") {
      exit.result = "SETTINGS-INFO";
    } else if (kind === "path") {
      exit.result = "FILE-WRITE";
    } else if (social) {
      exit.result = "SOCIAL-EXIT";
      exit.detail = "the way out asks the owner";
    } else {
      // A way out the clause points at, of a shape no declared try and no built-in class covers: same coverage hole.
      exit.result = "EXIT-UNDECLARED";
      exit.detail = "a way out of unhandled shape (" + kind + ") with no exit_tries row — declare the try or fix the sentence";
    }
    exits.push(exit);
  }
  // Declared tries that matched no backtick token: the refusal text moved and the declaration is stale. Two-direction,
  // like admissions.json — reported so the test can fail on it.
  row.unmatched_tries = tries.filter((t) => !matchedTries.has(t)).map((t) => t.match);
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
  else if (results.includes("EXIT-UNDECLARED")) row.verdict = "EXIT-UNDECLARED";
  else if (results.includes("EXIT-WORKS")) row.verdict = "EXIT-WORKS";
  else if (results.includes("EXIT-UNTESTED")) row.verdict = "EXIT-UNTESTED";
  else if (exits.length === 0) {
    row.verdict = settingsAppendage ? "SETTINGS-INFO" : social ? "SOCIAL-EXIT" : "NO-EXIT-NAMED";
  } else if (results.includes("SOCIAL-EXIT")) row.verdict = "SOCIAL-EXIT";
  else if (results.every((r) => r === "QUOTED")) row.verdict = "PROSE-EXIT";
  else if (results.includes("OTHER-SURFACE")) row.verdict = "OTHER-SURFACE";
  else if (results.includes("OTHER-COMMAND")) row.verdict = "OTHER-COMMAND";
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
  // Coverage holes: a named way out nobody tried (EXIT-UNDECLARED), a declared try that matched no token (the refusal
  // text moved under it), or a declared try the facts could not carry (EXIT-UNTESTED). Listed, and the test fails on
  // the first two — an untested exit is the gap this walk exists to close.
  const uncovered = rows.flatMap((r) => [
    ...(r.verdict === "EXIT-UNDECLARED" ? [r.rule + ": " + (r.exits.find((e) => e.result === "EXIT-UNDECLARED")?.token ?? r.verdict)] : []),
    ...(r.unmatched_tries ?? []).map((m) => r.rule + ": stale exit_tries match " + JSON.stringify(m) + " — no backtick token carries it"),
    ...r.exits.filter((e) => e.result === "EXIT-UNTESTED").map((e) => r.rule + ": " + e.token + " untested: " + (e.detail ?? "")),
  ]);
  return { rows, dead, uncovered, ok: dead.length === 0 && uncovered.length === 0 };
}

const isMain = process.argv[1] && fileURLToPath(import.meta.url) === process.argv[1];
if (isMain) {
  const { rows, dead, uncovered, ok } = await walk({ includeFixture: INCLUDE_FIXTURE });
  if (AS_JSON) {
    // Into a pipe the write goes on after the call, and process.exit below would cut it: the report is awaited.
    await new Promise((done) => process.stdout.write(JSON.stringify({ rows, dead: dead.map((r) => r.rule), uncovered, ok }, null, 1) + "\n", done));
  } else {
    for (const r of rows) {
      const detail = r.reason ?? (r.exits.length
        ? r.exits.map((e) => e.result === null ? e.token : e.token + "=" + e.result + (e.detail ? " (" + e.detail + ")" : "")).join("; ")
        : "no backtick exit in refusal text");
      console.log(r.rule.padEnd(24) + " " + r.verdict.padEnd(17) + " " + detail.slice(0, 300));
    }
    console.log("");
    if (uncovered.length) {
      console.log("WALK RED: " + uncovered.length + " uncovered exit(s):");
      for (const u of uncovered) console.log("  " + u);
    }
    if (dead.length) console.log("WALK RED: " + dead.length + " dead exit(s): " + dead.map((r) => r.rule).join(", "));
    if (ok) console.log("WALK OK: every named exit tried once and works, or honestly classified");
  }
  process.exit(ok ? 0 : 1);
}
