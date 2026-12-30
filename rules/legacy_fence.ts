// legacy-fence (native-only): the retired legacy release door is closed by hand from any seat.
import type { Effect, Facts, Host, Json, RungDescriptor, ShellCommand, ShellReadWord, Verdict } from "../host.d.ts";

export const descriptor: RungDescriptor = {
  id: "legacy-fence",
  events: ["PreToolUse:Bash", "PreToolUse:Monitor", "PreToolUse:Read", "PreToolUse:read_file", "PreToolUse:view_file", "PreToolUse:Grep", "PreToolUse:Glob"],
  phase: "judge",
  cost: "cheap",
  facts: [
    "setting:legacy_fence.enabled",
    "shell.parse",
    "path.realpath",
    "path.stat",
    "env:PATH",
    "env:HOME",
    "friction.bypass_prefix",
    "payload:session_id",
    "payload:agent_id",
    "payload:tool_input",
    "copy.old",
    "door.said",
  ],
  effects: ["friction_record", "mark_scope_note"],
};

const TAG = "[fleet legacy-fence]";
const ABSTAIN: Verdict = { kind: "abstain" };
const SHELL_TOOLS: readonly string[] = ["Bash", "Monitor"];
/** The words that read and write nothing in every legacy door and follow verb (argparse's help, the door's dry run). */
const READ_ONLY: readonly string[] = ["-h", "--help", "--dry-run"];
/** The legacy door's own scripts, by their path in a legacy tree, and the module name python -m runs each as. */
const DEPLOY = "scripts/deploy.py";
const RELEASEVERB = "fabd/releaseverb.py";
const RELEASEFOLLOW = "fabd/releasefollow.py";
const BREAKGLASS = "fabd/releasebreakglass.py";
const SCRIPTS: readonly string[] = [DEPLOY, RELEASEVERB, RELEASEFOLLOW, BREAKGLASS];
/** Legacy fab client: a release's entry-points/fab, a link to its bin/fleetc. */
const ENTRY_FAB = "entry-points/fab";
/** systemctl verbs that start a unit's work now or at its next trigger. */
const UNIT_STARTS: readonly string[] = ["start", "restart", "try-restart", "reload-or-restart", "try-reload-or-restart", "enable", "reenable"];
/** Cheap words one of which a call that can reach the door must hold, so most calls never parse. */
const TRIGGERS: readonly string[] = ["deploy", "release"];
const PATH_DIRS_MAX = 64;
/** The tools that read by a path of their own, and where each keeps it. */
const READ_TOOLS: readonly string[] = ["Read", "read_file", "view_file", "Grep", "Glob"];
const PATH_KEYS: readonly string[] = ["file_path", "Path", "AbsolutePath", "path"];
/** A shell command's text is searched for paths this far, and for this many. */
const COPY_TEXT_MAX = 8000;
const COPY_PATHS_MAX = 24;
const PY = /^python[0-9.]*$/;

/** The legacy release door verbs refused (select a release and re-render hub units). */
const DOOR_VERBS: readonly string[] = ["deploy", "hotfix", "promote", "rollback"];
/** Paths every directory holds to count as a legacy tree (current checkouts and releases hold neither). */
const TREE_MARKERS: readonly string[] = ["scripts/deploy.py", "fabd/releasefollow.py"];
/** The retired follower's systemd user units refused to start, restart or enable by hand. */
const UNITS: readonly string[] = ["fab-release-follow.service", "fab-release-follow.timer"];
/** Fleet release path named in place of the retired legacy door. */
const INSTEAD = "`fab release door deploy|hotfix|promote|rollback <sha>` from the fleet fab on PATH (`fab release door status` reads it), or leave it to the release follower's timer (`fleetd tick release follow run --channel current --timer`)";

type Hit = { readonly spelled: string; readonly root: string; readonly what: string };
type Unsettled = { readonly spelled: string; readonly why: string };

/** A path made absolute and lexically normal (no `.`, `..` or doubled slash), or null when it cannot be. */
function absolute(word: string, cwd: string | null, home: string | null): string | null {
  let p = word;
  if (p === "~" || p.startsWith("~/")) {
    if (home === null || !home.startsWith("/")) return null;
    p = home + p.slice(1);
  } else if (!p.startsWith("/")) {
    if (cwd === null || !cwd.startsWith("/")) return null;
    p = cwd + "/" + p;
  }
  const out: string[] = [];
  for (const part of p.split("/")) {
    if (part === "" || part === ".") continue;
    if (part === "..") out.pop();
    else out.push(part);
  }
  return "/" + out.join("/");
}

function dirname(p: string): string {
  const cut = p.lastIndexOf("/");
  return cut <= 0 ? "/" : p.slice(0, cut);
}

/** The legacy tree a path stands in as `rel` (by its spelling or its real path), or null. */
function legacyRoot(host: Host, abs: string, rel: string, markers: readonly string[]): string | null {
  if (markers.length === 0) return null;
  const seen: string[] = [];
  const real = host.fact("path.realpath", abs);
  for (const p of [abs, real]) {
    const roots: string[] = [];
    if (p.endsWith("/" + rel)) roots.push(p.slice(0, p.length - rel.length - 1));
    // entry-points/fab is a link to the release's bin/fleetc: its real path names the tree as bin/fleetc.
    if (rel === ENTRY_FAB) roots.push(dirname(dirname(p)));
    for (const root of roots) {
      if (root === "" || seen.includes(root)) continue;
      seen.push(root);
      if (markers.every((m) => host.fact("path.stat", { path: root + "/" + m, follow: true }).exists)) return root;
    }
  }
  return null;
}

function hasAny(rest: readonly string[], list: readonly string[]): boolean {
  return rest.some((w) => list.includes(w));
}

/** A `fab release follow` tail that writes: one of the follow verbs (`--break-glass=SHA` too), and no help. */
function followWrites(rest: readonly string[], follow: readonly string[]): boolean {
  if (hasAny(rest, ["-h", "--help"])) return false;
  return rest.some((w) => follow.some((v) => w === v || (v.startsWith("--") && w.startsWith(v + "="))));
}

/** Whether the words after a legacy script are a write of that script. */
function scriptWrites(rel: string, rest: readonly string[], door: readonly string[], follow: readonly string[]): string | null {
  if (rel === DEPLOY) {
    if (rest.length === 0 || !door.includes(rest[0]) || hasAny(rest, READ_ONLY)) return null;
    return "the retired release door `" + rest[0] + "`";
  }
  if (rel === RELEASEVERB) return rest[0] === "follow" && followWrites(rest.slice(1), follow) ? "the retired `fab release follow`" : null;
  if (rel === RELEASEFOLLOW) return followWrites(rest, follow) ? "the retired `fab release follow`" : null;
  if (rel === BREAKGLASS) return hasAny(rest, ["-h", "--help"]) ? null : "the retired break-glass deploy";
  return null;
}

/** The first file on PATH named `name`, as `shutil.which` finds it (absolute PATH entries only), or null. */
function onPath(host: Host, name: string): string | null {
  const raw = host.fact("env", "PATH");
  if (typeof raw !== "string") return null;
  const dirs = raw.split(":").filter((d) => d.startsWith("/")).slice(0, PATH_DIRS_MAX);
  for (const dir of dirs) {
    const p = dir.replace(/\/+$/, "") + "/" + name;
    const st = host.fact("path.stat", { path: p, follow: true });
    if (st.exists && st.kind === "file") return p;
  }
  return null;
}

function unitName(word: string): string {
  return word.includes(".") ? word : word + ".service";
}

/** `systemctl` starting or enabling a fenced unit: the unit, or null. Another host's or machine's manager is not this one. */
function unitHit(c: ShellCommand, units: readonly string[]): string | null {
  if (units.length === 0) return null;
  const args = c.args.map((w) => w.text);
  if (args.some((a) => a === "-H" || a === "-M" || a.startsWith("--host") || a.startsWith("--machine"))) return null;
  const verbAt = args.findIndex((a) => !a.startsWith("-"));
  if (verbAt < 0 || !UNIT_STARTS.includes(args[verbAt])) return null;
  const fenced = units.map(unitName);
  for (const a of args.slice(verbAt + 1)) if (!a.startsWith("-") && fenced.includes(unitName(a))) return a;
  return null;
}

/** Where python's `-m` stands among its own options (the words after the interpreter), or -1: python stops reading
 *  options at its script, `-c` or `-`, and `-W`/`-X` take a value. */
function moduleFlagAt(rest: readonly string[]): number {
  for (let i = 0; i < rest.length; i++) {
    const a = rest[i];
    if (a === "-m") return i + 1 < rest.length ? i : -1;
    if (a === "-W" || a === "-X") { i++; continue; }
    if (!a.startsWith("-") || a === "-" || a === "-c" || a === "--") return -1;
  }
  return -1;
}

/** Every folder a command may run in. Where `cwds` cannot name them (a cd to an expansion, in a loop, in a function):
 *  the last cd spelled, the caller's own, and null for the rest, which leaves a relative script unsettled. */
function foldersOf(c: ShellCommand, callCwd: string | null): readonly (string | null)[] {
  return c.cwds && c.cwds.length > 0 ? c.cwds : Array.from(new Set([c.cwd, callCwd, null]));
}

/** One command's reach into the legacy door when it runs in `cwd`. */
function judgeCommand(
  host: Host, c: ShellCommand, cwd: string | null, home: string | null, cfg: {
    door: readonly string[]; follow: readonly string[]; markers: readonly string[]; units: readonly string[];
  }, bound: { readonly [name: string]: string }, hits: Hit[], unsettled: Unsettled[],
): void {
  if (c.origin === "remote") return;
  if (c.program === "systemctl") {
    const unit = unitHit(c, cfg.units);
    if (unit !== null) hits.push({ spelled: "systemctl " + c.args.map((w) => w.text).join(" "), root: unit, what: "the retired follower's unit" });
    return;
  }
  const ws: readonly ShellReadWord[] = c.words;
  const spelled = ws.map((w) => w.text).join(" ");
  for (let i = 0; i < ws.length; i++) {
    const w = ws[i];
    const rest = ws.slice(i + 1).map((x) => x.text);
    // python [flags] -m scripts.deploy / fabd.releaseverb ...: the module from python's search path, the directory it
    // runs in and then each PYTHONPATH entry (the command's own assignment, else a name the text bound to a literal).
    const mAt = PY.test(w.text.slice(w.text.lastIndexOf("/") + 1)) ? moduleFlagAt(rest) : -1;
    if (mAt >= 0) {
      const mod = rest[mAt + 1];
      const rel = mod.replace(/\./g, "/") + ".py";
      if (!SCRIPTS.includes(rel)) continue;
      const what = scriptWrites(rel, rest.slice(mAt + 2), cfg.door, cfg.follow);
      if (what === null) continue;
      const dirs: string[] = [];
      if (cwd !== null) dirs.push(cwd);
      else unsettled.push({ spelled, why: "python -m " + mod + " from a directory the shell cannot say" });
      const pp: ShellReadWord | undefined = c.assigns["PYTHONPATH"];
      if (pp !== undefined && pp.dynamic) unsettled.push({ spelled, why: "a PYTHONPATH the shell has yet to expand" });
      const ppText = pp !== undefined ? (pp.dynamic ? null : pp.text) : (typeof bound["PYTHONPATH"] === "string" ? bound["PYTHONPATH"] : null);
      for (const entry of ppText === null ? [] : ppText.split(":")) {
        const abs = absolute(entry === "" ? "." : entry, cwd, home);
        if (abs !== null) dirs.push(abs);
        else unsettled.push({ spelled, why: "a PYTHONPATH entry (" + entry + ") from a directory the shell cannot say" });
      }
      for (const dir of dirs) {
        const root = legacyRoot(host, dir + "/" + rel, rel, cfg.markers);
        if (root !== null) { hits.push({ spelled, root, what }); break; }
      }
      continue;
    }
    const rel = SCRIPTS.find((s) => w.text === s.slice(s.indexOf("/") + 1) || w.text.endsWith("/" + s.slice(s.indexOf("/") + 1)));
    const isFab = i === 0 && (w.text === "fab" || w.text.endsWith("/" + ENTRY_FAB) || w.text.endsWith("/fab"));
    if (rel === undefined && !isFab) continue;
    if (rel !== undefined) {
      const what = scriptWrites(rel, rest, cfg.door, cfg.follow);
      if (what === null) continue;
      if (w.dynamic) { unsettled.push({ spelled, why: "a legacy " + rel + " the shell has yet to expand" }); continue; }
      const abs = absolute(w.text, cwd, home);
      if (abs === null) { unsettled.push({ spelled, why: rel + " from a directory the shell cannot say" }); continue; }
      const root = legacyRoot(host, abs, rel, cfg.markers);
      if (root !== null) hits.push({ spelled, root, what });
      continue;
    }
    // legacy fab client: `fab release follow <write>`.
    if (rest[0] !== "release" || rest[1] !== "follow" || !followWrites(rest.slice(2), cfg.follow)) continue;
    if (w.dynamic) { unsettled.push({ spelled, why: "a fab the shell has yet to expand" }); continue; }
    const abs = w.text.includes("/") ? absolute(w.text, cwd, home) : onPath(host, w.text);
    if (abs === null) {
      if (w.text.includes("/")) unsettled.push({ spelled, why: "a fab path from a directory the shell cannot say" });
      continue;
    }
    const root = legacyRoot(host, abs, ENTRY_FAB, cfg.markers);
    if (root !== null) hits.push({ spelled, root, what: "the retired `fab release follow`" });
  }
}

const FLEET_PROGRAMS: readonly string[] = ["fleet", "fab", "arc", "helm"];

/** A helper's call that writes its seat's measured bests or settled list. */
function helperWritesSeatList(host: Host, command: string): "best" | "settled" | null {
  if (!command.includes("best") && !command.includes("settled")) return null;
  const agent = host.fact("payload", "agent_id");
  if (typeof agent !== "string" || agent.trim() === "") return null;
  for (const c of host.fact("shell.parse").commands) {
    const w = c.args.map((a) => a.text);
    if (c.origin === "remote" || !FLEET_PROGRAMS.includes(c.program) || w[0] !== "seat" || hasAny(w, ["-h", "--help"])) continue;
    if (w[1] === "best" && (w[2] === "add" || w[2] === "drop")) return "best";
    if (w[1] === "settled" && (w[2] === "add" || w[2] === "set" || w[2] === "drop")) return "settled";
  }
  return null;
}

function refuse(reason: string): Verdict {
  return { kind: "refuse", reason, name: descriptor.id };
}

/** The paths a call may read by, absolute: the file tool's own, or the shell's folder and each word that looks like one. */
function readPaths(facts: Facts, host: Host, home: string | null): readonly string[] {
  const raw: string[] = [];
  if (facts.command !== null) {
    raw.push(".");
    const ws = facts.command.slice(0, COPY_TEXT_MAX).split(/[\s'"=;|&()<>`]+/);
    ws.forEach((w, i) => {
      if ((w.includes("/") || w === ".." || ws[i - 1] === "cd") && !w.includes("$") && !w.includes("://")) raw.push(w);
    });
  } else {
    const input = host.fact("payload", "tool_input");
    if (input === null || typeof input !== "object" || Array.isArray(input)) return [];
    const row = input as { readonly [key: string]: Json };
    const named = PATH_KEYS.map((k) => row[k]).find((v) => typeof v === "string" && v !== "");
    raw.push(typeof named === "string" ? named : ".");
  }
  const out: string[] = [];
  for (const w of raw) {
    const abs = absolute(w, facts.cwd, home);
    if (abs !== null && !out.includes(abs)) out.push(abs);
    if (out.length >= COPY_PATHS_MAX) break;
  }
  return out;
}

/** Whether a command runs in `root` or takes a path in it as a word (or an option's value). */
function shellReads(host: Host, facts: Facts, home: string | null, root: string): boolean {
  const inside = (word: string, cwd: string | null): boolean => {
    const abs = absolute(word, cwd, home);
    if (abs === null) return false;
    const real = host.fact("path.realpath", abs);
    return real === root || real.startsWith(root + "/");
  };
  return host.fact("shell.parse").commands.some((c) => {
    if (c.origin === "remote") return false;
    return foldersOf(c, facts.cwd).some((cwd) => (cwd !== null && inside(".", cwd)) ||
      c.args.some((a) => !a.dynamic && (a.text.includes("/") || c.program === "cd") && inside(a.text.slice(a.text.startsWith("-") ? a.text.indexOf("=") + 1 : 0), cwd)));
  });
}

/** The one line about an old copy this call reads, or abstain: never a refusal. */
function oldCopyNote(facts: Facts, host: Host): Verdict {
  const homeRaw = host.fact("env", "HOME");
  const home = typeof homeRaw === "string" && homeRaw !== "" ? homeRaw : null;
  const paths = readPaths(facts, host, home);
  if (paths.length === 0) return ABSTAIN;
  // Unread, or answered without a list: no copy is known, and a note never throws.
  const found = host.fact("copy.old", { paths });
  for (const copy of found?.copies ?? []) {
    const steer = descriptor.id + ".old-copy:" + copy.root;
    if (host.fact("door.said", { steer })) continue;
    if (facts.command !== null && !shellReads(host, facts, home, copy.root)) continue;
    const session = host.fact("payload", "session_id"), agent = host.fact("payload", "agent_id");
    return {
      kind: "note",
      text: TAG + " NOTE: " + copy.root + " is an old copy of fleet" + (copy.date !== null ? " of " + copy.date : "") +
        (copy.legacy ? ", in Python" : "") + "; nobody runs it. Today's code: " +
        (found?.today ?? "the folder `fleet projects` names") + ". (Said once per session and folder; nothing is refused.)",
      effects: typeof session === "string" && session.trim() !== ""
        ? [{ op: "mark_scope_note", args: { session: session.trim(), agent: typeof agent === "string" && agent.trim() !== "" ? agent.trim() : null, steer } }]
        : [],
    };
  }
  return ABSTAIN;
}

function unsettledNote(host: Host, unsettled: readonly Unsettled[]): Verdict {
  const reason = String(host.fact("friction.bypass_prefix")) + "guard-unsettled." + descriptor.id;
  const session = host.fact("payload", "session_id");
  const effect: Effect = {
    op: "friction_record",
    args: { guard: "argv-guard", reason, session: typeof session === "string" ? session : null, facts: { shape: unsettled[0].why } },
  };
  return {
    kind: "note",
    text: "[fleet argv-guard] NOTE: " + descriptor.id + " could not settle this call (" + Array.from(new Set(unsettled.map((u) => u.why))).join("; ") +
      "); call allowed, an unsettled guard never refuses. If it runs the retired release door, stop: that release tree takes no more deploys. Counted as " +
      reason + ".",
    effects: [effect],
  };
}

export function judge(facts: Facts, host: Host): Verdict {
  const fence = judgeDoor(facts, host);
  if (fence.kind !== "abstain" || facts.tool === null || !(READ_TOOLS.includes(facts.tool) || SHELL_TOOLS.includes(facts.tool))) return fence;
  if (host.fact("setting", "legacy_fence.enabled") === false) return ABSTAIN;
  return oldCopyNote(facts, host);
}

function judgeDoor(facts: Facts, host: Host): Verdict {
  if (facts.tool === null || !SHELL_TOOLS.includes(facts.tool)) return ABSTAIN;
  const command = facts.command;
  if (command === null) return ABSTAIN;
  const seatList = helperWritesSeatList(host, command);
  if (seatList === "best") {
    return refuse(
      TAG + " REFUSED before exec: you are a helper, and `fleet seat best` add and drop write your parent's own measured " +
        "bests. Report the value, date, source, how it was reached and what killed it to your parent; reading the list is open.",
    );
  }
  if (seatList === "settled") {
    return refuse(
      TAG + " REFUSED before exec: you are a helper, and `fleet seat settled` add, set and drop write your parent's own settled " +
        "list. Report the settled line to your parent; reading the list is open.",
    );
  }
  if (!TRIGGERS.some((t) => command.includes(t)) && !UNITS.some((u) => command.includes(u))) return ABSTAIN;
  if (host.fact("setting", "legacy_fence.enabled") === false) return ABSTAIN;
  const cfg = {
    door: DOOR_VERBS,
    follow: ["run", "--break-glass"],
    markers: TREE_MARKERS,
    units: UNITS,
  };
  const homeRaw = host.fact("env", "HOME");
  const home = typeof homeRaw === "string" && homeRaw !== "" ? homeRaw : null;
  const hits: Hit[] = [], unsettled: Unsettled[] = [];
  const parsed = host.fact("shell.parse");
  for (const c of parsed.commands) {
    for (const cwd of foldersOf(c, facts.cwd)) judgeCommand(host, c, cwd, home, cfg, parsed.bound, hits, unsettled);
  }
  if (hits.length > 0) {
    const hit = hits[0];
    return refuse(
      TAG + " REFUSED before exec: `" + hit.spelled + "` runs " + hit.what + " (" + hit.root + "). That release tree takes no more " +
        "deploys: its door re-renders every hub timer unit onto a retired release and turns fab-release-follow and fab-ci-trunk " +
        "back on. Use fleet's release path instead: " + INSTEAD + ". Reading the retired tree (git log, cat, " +
        "--help, --dry-run) is not refused. Off switch: legacy_fence.enabled false.",
    );
  }
  if (unsettled.length > 0) return unsettledNote(host, unsettled);
  return ABSTAIN;
}
