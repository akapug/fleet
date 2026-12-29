import type { AngleWaitState, Effect, Facts, Host, Json, RungDescriptor, SessionState, Verdict } from "../host.d.ts";

export const descriptor: RungDescriptor = {
  id: "angle-wait",
  events: ["PreToolUse:Bash", "PreToolUse:Monitor", "PostToolUse", "PostToolUseFailure"],
  phase: "judge",
  cost: "costly",
  facts: [
    "setting:angles.wait_s",
    "setting:angles.min_used",
    "setting:angles.families",
    "payload:session_id",
    "payload:agent_id",
    "payload:tool_use_id",
    "payload:tool_input",
    "payload:tool_response",
    "seat.of",
    "state.session",
  ],
  effects: ["set_state"],
};

const WAIT_KEY = "angles.wait_s";
const WINDOW_S = 3600;
const MIN_USED_KEY = "angles.min_used";
const FAMILIES_KEY = "angles.families";
const OWN_DEFAULT = "claude";
const MAX_STARTED = 64;

const OBSERVED: readonly string[] = ["read", "history", "upstream", "other-family"];
const COMMANDS: { readonly [angle: string]: string } = {
  read: "read: `git grep -n '<suspect name>'`, then Read the file and its callers",
  history: "history: `git log --since=14.days --oneline -- <suspect path>` and `cv search '<symptom>'`",
  upstream: "upstream: mcp__exa__web_search_exa '<runtime or library> <version> <symptom>' (WebSearch only on a Claude account), cite the fixing version",
  "other-family": "other-family: `fleet chat meld invite <a seat of another family>` (or /x) to attack the suspect",
};
const RULE = "heuristic:diagnosis-is-a-portfolio-of-angles-not-one-slow-instrument";

const JOB_RE = /\bjob_[0-9a-f]{8,}\b|\/tasks\/[A-Za-z0-9_-]+\.output\b/;
const JOB_ALL_RE = /\bjob_[0-9a-f]{8,}\b/g;
const FAB_KILL_RE = /\bfab[ \t]+(?:job[ \t]+)?(?:kill|cancel)\b/;
const WAITS_RE = /\bsleep[ \t]+[0-9]|\b(?:until|while)\b[^\n]*?\bdo\b|\b(?:fab|fleet)[ \t]+(?:job[ \t]+)?wait\b|\btail[ \t]+-[A-Za-z]*[fF]|[ \t]--(?:follow|wait)\b/;
const SCRATCH_RE = /(?:^|\/)(?:tmp|scratch|scratchpad|tasks)(?:\/|$)|\.(?:output|log|jsonl)$/;
const SHELL_READ_RE = /\b(?:sed|cat|head|tail|less|nl|rg|grep|egrep|awk|bat)\b[^|;&\n]*?(?<![\w/.~-])([\w./~@+-]+\.(?:py|rs|go|ts|tsx|js|mjs|cjs|c|h|cc|cpp|hpp|java|kt|rb|sh|toml|json|ya?ml|md|sql))\b/g;
const GIT_READ_RE = /\bgit\b(?:[ \t]+-C[ \t]+\S+)?[ \t]+(?:grep\b|show[ \t]+\S+:\S)/;
const HISTORY_RE = /\bgit\b(?:[ \t]+-C[ \t]+\S+)?[ \t]+(?:blame\b|log\b[^|;&\n]*?(?:[ \t]-[SGLp]|--(?:grep|since|after|follow|all)\b|[ \t]--[ \t]))|\bcv[ \t]+(?:search|touched|pack|blame|events)\b/;
const UPSTREAM_RE = /\bgh[ \t]+(?:search\b|issue[ \t]+(?:list|view)\b[^|;&\n]*-R\b|api[ \t]+search\/)|\bcurl\b[^|;&\n]*(?:github\.com\/[^ ]*\/issues|bugs\.|\/issues\b)/;
const ASK_RE = /\bfleet[ \t]+(?:chat[ \t]+)?(?:meld[ \t]+(?:invite|pull|standing)|dm|post|council)\b/;
const SEATS_RE = /(?:@|--dm[ \t]+|\bdm[ \t]+|\bstanding[ \t]+|\bpull[ \t]+\S+[ \t]+)([a-z][a-z0-9-]{2,63})/g;
const INVITE_RE = /\binvite[ \t]+([a-z][a-z0-9,-]{2,255})/g;
const UPSTREAM_TOOLS_RE = /^WebSearch$|^WebFetch$|web_?search|web_?fetch/i;
const ABSTAIN: Verdict = { kind: "abstain" };
const EMPTY_STRINGS: string[] = [];
const EMPTY_ANGLES: [string[], string[]] = [EMPTY_STRINGS, EMPTY_STRINGS];
const HAS_OWN = Object.prototype.hasOwnProperty;

interface MutableState {
  seen: { [angle: string]: number };
  asked: { [seat: string]: number };
  jobs: { [job: string]: [number, number] };
  current: string | null;
  said: string[];
  started: { [toolUseId: string]: number };
  askedCount: number;
  startedCount: number;
  redAt: number | null;
}

function isObject(value: Json): value is { readonly [key: string]: Json } {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function pyFloat(value: Json, key: string): number {
  if (typeof value === "number" && Number.isFinite(value)) return value;
  if (typeof value === "boolean") return value ? 1 : 0;
  if (typeof value === "string") {
    const n = Number(value.trim());
    if (Number.isFinite(n)) return n;
  }
  throw new TypeError(key + " is not a float");
}

function pyInt(value: Json, key: string): number {
  if (typeof value === "number" && Number.isFinite(value)) return Math.trunc(value);
  if (typeof value === "boolean") return value ? 1 : 0;
  if (typeof value === "string") {
    const n = Number(value.trim());
    if (Number.isFinite(n)) return Math.trunc(n);
  }
  throw new TypeError(key + " is not an int");
}

function hydrate(raw: Json): MutableState {
  const out: MutableState = {
    seen: {},
    asked: {},
    jobs: {},
    current: null,
    said: [],
    started: {},
    askedCount: 0,
    startedCount: 0,
    redAt: null,
  };
  if (!isObject(raw)) return out;
  if (isObject(raw.seen)) {
    const src = raw.seen;
    for (const k in src) {
      if (!HAS_OWN.call(src, k)) continue;
      const v = src[k];
      if (typeof v === "number") out.seen[k] = v;
    }
  }
  if (isObject(raw.asked)) {
    const src = raw.asked;
    for (const k in src) {
      if (!HAS_OWN.call(src, k)) continue;
      const v = src[k];
      if (typeof v === "number") {
        out.asked[k] = v;
        out.askedCount += 1;
      }
    }
  }
  if (isObject(raw.jobs)) {
    const src = raw.jobs;
    for (const k in src) {
      if (!HAS_OWN.call(src, k)) continue;
      const pair = src[k];
      if (Array.isArray(pair) && pair.length === 2 && typeof pair[0] === "number" && typeof pair[1] === "number") {
        out.jobs[k] = [pair[0], pair[1]];
      }
    }
  }
  if (typeof raw.current === "string") out.current = raw.current;
  if (Array.isArray(raw.said)) {
    for (const s of raw.said) {
      if (typeof s === "string") out.said.push(s);
    }
  }
  if (isObject(raw.started)) {
    const src = raw.started;
    for (const k in src) {
      if (!HAS_OWN.call(src, k)) continue;
      const v = src[k];
      if (typeof v === "number") {
        out.started[k] = v;
        out.startedCount += 1;
      }
    }
  }
  if (typeof raw.red_at === "number" && Number.isFinite(raw.red_at)) {
    out.redAt = raw.red_at;
  }
  return out;
}

function serialize(state: MutableState): AngleWaitState {
  const out: {
    seen: { [angle: string]: number };
    asked: { [seat: string]: number };
    jobs: { [job: string]: [number, number] };
    current: string | null;
    said: string[];
    started: { [toolUseId: string]: number };
    red_at?: number;
  } = {
    seen: state.seen,
    asked: state.asked,
    jobs: state.jobs,
    current: state.current,
    said: state.said,
    started: state.started,
  };
  if (state.redAt !== null) out.red_at = state.redAt;
  return out;
}

function clearKilled(sess: MutableState, command: string | null): void {
  if (!command || !FAB_KILL_RE.test(command)) return;
  for (const part of command.split(/[;&|\n]+/)) {
    if (!FAB_KILL_RE.test(part)) continue;
    JOB_ALL_RE.lastIndex = 0;
    let m: RegExpExecArray | null;
    while ((m = JOB_ALL_RE.exec(part)) !== null) {
      const jid = m[0];
      delete sess.jobs[jid];
      if (sess.current === jid) sess.current = null;
      const idx = sess.said.indexOf(jid);
      if (idx >= 0) sess.said.splice(idx, 1);
    }
  }
}

/** The `fab|fleet … wait` word of WAITS_RE stands for a wait only when it names the job it waits on: `fab` takes a JOB
 *  on every one of its verbs (`fab job` usage: `fab job get|show|state|wait|log|… JOB`), so those words with no job
 *  after them are prose — a quoted criterion or a row description — and answer nothing. A bare `fab job wait` is no
 *  command, so there is no arm to lose. */
const FAB_WAIT_RE = /\b(?:fab|fleet)[ \t]+(?:job[ \t]+)?wait\b/;
/** The wait arms of WAITS_RE that are not the `fab|fleet … wait` words: a shell loop, a sleep, a tail -f, or a
 *  --follow/--wait flag. A command carrying one of these alongside bare `fab job wait` words is a real wait on the
 *  current job (the job id lives in a shell variable, e.g. `while ! fab job wait "$J"; do sleep 60; done`), not prose. */
const WAIT_ARM_RE = /\bsleep[ \t]+[0-9]|\b(?:until|while)\b[^\n]*?\bdo\b|\btail[ \t]+-[A-Za-z]*[fF]|[ \t]--(?:follow|wait)\b/;

function waitsOn(tool: string, command: string | null): string | null {
  const text = command ?? "";
  if (tool !== "Monitor" && !WAITS_RE.test(text)) return null;
  if (tool !== "Monitor" && FAB_WAIT_RE.test(text)) {
    JOB_RE.lastIndex = 0;
    if (!JOB_RE.test(text)) {
      // A bare `fab job wait` with no literal job id: prose when those words are the only wait signal (a quoted
      // criterion or row description), but a real wait on the current job when the command also carries another
      // wait arm (a shell loop or sleep beside it — the job id is in a shell variable, not a literal).
      if (!WAIT_ARM_RE.test(text)) return null;
    }
  }
  if (FAB_KILL_RE.test(text)) {
    for (const part of text.split(/[;&|\n]+/)) {
      if (tool !== "Monitor" && !WAITS_RE.test(part)) continue;
      const partJob = JOB_RE.exec(part);
      if (partJob) return partJob[0].replace(/^\/+/, "");
    }
  }
  const found = JOB_RE.exec(text);
  if (found) return found[0].replace(/^\/+/, "");
  return tool === "Monitor" ? null : "";
}

function waitJob(sess: MutableState, job: string, at: number, window: number): string | null {
  let target: string | null = job;
  if (!target) {
    if (sess.current !== null && Object.prototype.hasOwnProperty.call(sess.jobs, sess.current)) {
      const curRow = sess.jobs[sess.current];
      target = at - curRow[1] <= window ? sess.current : null;
    } else {
      target = null;
    }
  }
  if (!target) return null;
  let row = sess.jobs[target];
  if (!row || at - row[1] > window) {
    row = [at, at];
    sess.jobs[target] = row;
  }
  row[0] = Math.min(row[0], at);
  row[1] = Math.max(row[1], at);
  sess.current = target;
  return target;
}

function readable(path: Json): boolean {
  if (typeof path !== "string" || path === "") return false;
  return !SCRATCH_RE.test(path);
}

/** The tool_input, asked only by a Read tool (its path) and a Skill (its name): every other call's words are its command,
 *  a scalar (facts.command), so a Write's or an Edit's content never comes into this rule. */
function inputsOf(host: Host): { readonly [key: string]: Json } {
  const raw = host.fact("payload", "tool_input");
  return isObject(raw) ? raw : {};
}

function anglesUsed(tool: string, host: Host, command: string | null): [string[], string[]] {
  if (tool === "Read" || tool === "Grep" || tool === "Glob" || tool === "NotebookRead") {
    const tin = inputsOf(host);
    const path = tin.file_path || tin.path || tin.notebook_path || null;
    return [path === null || readable(path) ? ["read"] : EMPTY_STRINGS, EMPTY_STRINGS];
  }
  if (UPSTREAM_TOOLS_RE.test(tool)) return [["upstream"], EMPTY_STRINGS];
  if (tool === "Skill") {
    const tin = inputsOf(host);
    const raw = typeof tin.skill === "string" ? tin.skill : "";
    const skill = raw.trim().replace(/^\/+/, "").toLowerCase();
    return [skill === "x" || skill.startsWith("x:") ? ["other-family"] : EMPTY_STRINGS, EMPTY_STRINGS];
  }
  if (command === null || command === "" || command.trim() === "") return EMPTY_ANGLES;
  const shown: string[] = [];
  let hasRead = GIT_READ_RE.test(command);
  if (!hasRead) {
    SHELL_READ_RE.lastIndex = 0;
    let m: RegExpExecArray | null;
    while ((m = SHELL_READ_RE.exec(command)) !== null) {
      if (readable(m[1])) {
        hasRead = true;
        break;
      }
    }
  }
  if (hasRead) shown.push("read");
  if (HISTORY_RE.test(command)) shown.push("history");
  if (UPSTREAM_RE.test(command)) shown.push("upstream");
  if (!ASK_RE.test(command)) return [shown, EMPTY_STRINGS];
  const askedSet: { [seat: string]: boolean } = {};
  SEATS_RE.lastIndex = 0;
  let m: RegExpExecArray | null;
  while ((m = SEATS_RE.exec(command)) !== null) {
    askedSet[m[1]] = true;
  }
  INVITE_RE.lastIndex = 0;
  while ((m = INVITE_RE.exec(command)) !== null) {
    for (const peer of m[1].split(",")) {
      if (peer) askedSet[peer] = true;
    }
  }
  return [shown, Object.keys(askedSet)];
}

function familyOf(name: string | null, families: Json): string | null {
  const text = (name ?? "").toLowerCase();
  const parts = text.split(/[^a-z0-9]+/).filter((p) => p.length > 0);
  if (!Array.isArray(families)) return null;
  for (const entry of families) {
    const s = String(entry ?? "");
    const eq = s.indexOf("=");
    const word = (eq >= 0 ? s.slice(0, eq) : s).trim().toLowerCase();
    const fam = (eq >= 0 ? s.slice(eq + 1) : "").trim().toLowerCase();
    if (word && parts.some((p) => p.startsWith(word))) {
      return fam || word;
    }
  }
  return null;
}

function ownFamily(host: Host, families: Json): string {
  const ans = host.fact("seat.of");
  let seat: string | null = null;
  if (isObject(ans) && "seat" in ans && typeof ans.seat === "string") {
    seat = ans.seat;
  }
  return familyOf(seat, families) ?? OWN_DEFAULT;
}

function unusedAngles(sess: MutableState, now: number, window: number, host: Host): string[] {
  const shown: { [a: string]: boolean } = {};
  for (const a in sess.seen) {
    if (HAS_OWN.call(sess.seen, a) && now - sess.seen[a] <= window) shown[a] = true;
  }
  const recent: string[] = [];
  for (const seat in sess.asked) {
    if (HAS_OWN.call(sess.asked, seat) && now - sess.asked[seat] <= window) recent.push(seat);
  }
  if (recent.length > 0) {
    const families = host.fact("setting", FAMILIES_KEY);
    const mine = ownFamily(host, families);
    for (const seat of recent) {
      const fam = familyOf(seat, families);
      if (fam !== null && fam !== mine) {
        shown["other-family"] = true;
        break;
      }
    }
  }
  return OBSERVED.filter((a) => !shown[a]);
}

function dueLine(sess: MutableState, job: string, now: number, window: number, waitS: number, host: Host): string | null {
  if (!job || sess.said.indexOf(job) >= 0) return null;
  const row = sess.jobs[job];
  if (!row) return null;
  const waited = now - row[0];
  if (waited < waitS) return null;
  const missing = unusedAngles(sess, now, window, host);
  const minUsed = pyInt(host.fact("setting", MIN_USED_KEY), MIN_USED_KEY);
  if (OBSERVED.length - missing.length >= minUsed) return null;
  sess.said.push(job);
  const used = OBSERVED.filter((a) => missing.indexOf(a) < 0);
  const usedClause = used.length > 0 ? " (" + used.join(", ") + ")" : "";
  const commands = missing.map((a) => COMMANDS[a]).join("; ");
  return "[fleet angles] " + Math.floor(waited / 60) + " min waiting on " + job +
    ", and this hour's calls show " + used.length + " of " + OBSERVED.length + " angles" + usedClause +
    ". Start the rest beside it, in parallel: " + commands + ". (store " + RULE + ")";
}

function responseJob(resp: Json): string | null {
  let text = "";
  if (typeof resp === "string") {
    text = resp;
  } else if (isObject(resp) && resp.stdout !== undefined && resp.stdout !== null) {
    text = String(resp.stdout);
  }
  const found = JOB_RE.exec(text.slice(0, 65536));
  return found ? found[0].replace(/^\/+/, "") : null;
}

export function judge(facts: Facts, host: Host): Verdict {
  const event = typeof facts.event === "string" && facts.event !== "" ? facts.event : "PreToolUse";
  const tool = typeof facts.tool === "string" ? facts.tool : "";
  const isShell = tool === "Bash" || tool === "Monitor";
  if (event === "PreToolUse" && !isShell) return ABSTAIN;

  // tool_input.command when it is a string, read off the call's scalars: no payload fact is asked for it.
  const command = isShell ? facts.command : null;
  const rawUseId = host.fact("payload", "tool_use_id");
  const useId = rawUseId !== null && rawUseId !== undefined && rawUseId !== false && rawUseId !== 0 && rawUseId !== ""
    ? String(rawUseId)
    : "";

  const rawSession = host.fact("payload", "session_id");
  const session = typeof rawSession === "string" && rawSession !== "" ? rawSession : null;
  const rawAgent = host.fact("payload", "agent_id");
  const agent = typeof rawAgent === "string" && rawAgent.trim() !== "" ? rawAgent.trim() : null;

  const window = WINDOW_S;
  const snap = host.fact("state.session", "angle-wait") as SessionState;
  if (!isObject(snap as unknown as Json) || typeof snap.version !== "number" || typeof snap.now !== "number") {
    throw new TypeError("state.session is not a SessionState");
  }
  const now = snap.now;
  const sess = hydrate(snap.state);

  const finish = (line: string | null): Verdict => {
    const effects: Effect[] = [{
      op: "set_state",
      args: { rule: "angle-wait", session, agent, expect: snap.version, value: serialize(sess) as unknown as Json },
    }];
    return line ? { kind: "note", text: line, effects } : { kind: "abstain", effects };
  };

  if (event === "PreToolUse") {
    if (useId) {
      if (!HAS_OWN.call(sess.started, useId)) sess.startedCount += 1;
      sess.started[useId] = now;
      if (sess.startedCount > MAX_STARTED) {
        const keys = Object.keys(sess.started);
        for (let i = 0; i < keys.length - MAX_STARTED; i++) {
          delete sess.started[keys[i]];
        }
        sess.startedCount = MAX_STARTED;
      }
    }
    clearKilled(sess, command);
    const waiting = waitsOn(tool, command);
    const job = waiting !== null ? waitJob(sess, waiting, now, window) : null;
    if (!job) return finish(null);
    const waitS = pyFloat(host.fact("setting", WAIT_KEY), WAIT_KEY);
    return finish(dueLine(sess, job, now, window, waitS, host));
  }

  if (event === "PostToolUseFailure") {
    sess.redAt = now;
  }
  const [shown, asked] = anglesUsed(tool, host, facts.command);
  for (const a of shown) sess.seen[a] = now;
  for (const s of asked) {
    if (!HAS_OWN.call(sess.asked, s)) sess.askedCount += 1;
    sess.asked[s] = now;
  }
  if (sess.askedCount > MAX_STARTED) {
    const pruned: { [seat: string]: number } = {};
    let kept = 0;
    for (const s in sess.asked) {
      if (HAS_OWN.call(sess.asked, s) && now - sess.asked[s] <= window) {
        pruned[s] = sess.asked[s];
        kept += 1;
      }
    }
    sess.asked = pruned;
    sess.askedCount = kept;
  }
  if (!isShell) return finish(null);

  let started: number | null = null;
  if (useId && HAS_OWN.call(sess.started, useId)) {
    started = sess.started[useId];
    delete sess.started[useId];
    sess.startedCount -= 1;
  }
  clearKilled(sess, command);
  if (command && FAB_KILL_RE.test(command) && !WAITS_RE.test(command)) return finish(null);
  let job = waitsOn(tool, command);
  let waitS: number | null = null;
  if (job === null && started !== null) {
    waitS = pyFloat(host.fact("setting", WAIT_KEY), WAIT_KEY);
    if (now - started >= waitS) {
      const found = JOB_RE.exec(command ?? "");
      if (found) {
        job = found[0].replace(/^\/+/, "");
      } else {
        job = responseJob(host.fact("payload", "tool_response")) ?? ("call " + useId.slice(-12));
      }
    }
  }
  if (job === null) return finish(null);
  job = waitJob(sess, job, started !== null ? started : now, window);
  if (job) waitJob(sess, job, now, window);
  if (!job) return finish(null);
  if (waitS === null) waitS = pyFloat(host.fact("setting", WAIT_KEY), WAIT_KEY);
  return finish(dueLine(sess, job, now, window, waitS, host));
}
