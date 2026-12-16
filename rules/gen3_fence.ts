// gen3-fence (gen5-only, rules/gen5-only.txt): gen3's release door is closed by hand from any seat.
//
// Class: a gen3 writer reachable by hand. gen3 (fleet-rebuild) takes no commits, so its door is fenced from gen5, never
// edited. A run of gen3's scripts/deploy.py deploy, hotfix, promote or rollback, or of the gen3 `fab release follow`
// writers (run, --break-glass) re-renders every hub timer unit onto a gen3 release with no ownership check (gen3
// a760f49072 scripts/deploy.py `_render_timer_units`, 8280-8299) and turns fab-release-follow and fab-ci-trunk back
// on. The door journal holds hand mints as late as 12-09 16:56Z. Cure decided by the lead seat (meld row 0c633c01),
// a step of what it calls the gen3 read-only archive plan.
//
// What it refuses, before exec, in a Bash or Monitor call:
//   - a gen3 tree's scripts/deploy.py whose verb is one of gen3_fence.door_verbs (as a program, as python's script, or
//     as `python -m scripts.deploy` from the tree or with the tree on the command's PYTHONPATH);
//   - gen3's `fab release follow` with a word of gen3_fence.follow_verbs: through a gen3 release's entry-points/fab (by
//     path, or a bare `fab` that PATH resolves into one), or as python's fabd/releaseverb.py / releasefollow.py;
//   - fabd/releasebreakglass.py of a gen3 tree, run at all (it is the break-glass deploy's entry);
//   - `systemctl start|restart|enable ...` of a unit gen3_fence.units names (the gen3 follower's own units).
// A gen3 tree is a directory holding every path gen3_fence.tree_markers names (gen5's releases hold neither). -h,
// --help and --dry-run read and write nothing, so they pass, as do reads of the files (git log, cat, rg).
// A script or program word the shell has yet to expand, or a relative one whose directory cannot be said, is
// unsettled: a note and a friction_record row, never a refusal (force_push.ts, owner 12-02).
import type { Effect, Facts, Host, Json, RungDescriptor, ShellCommand, ShellReadWord, Verdict } from "../host.d.ts";

export const descriptor: RungDescriptor = {
  id: "gen3-fence",
  events: ["PreToolUse:Bash", "PreToolUse:Monitor"],
  phase: "judge",
  cost: "cheap",
  facts: [
    "setting:gen3_fence.enabled",
    "setting:gen3_fence.door_verbs",
    "setting:gen3_fence.follow_verbs",
    "setting:gen3_fence.tree_markers",
    "setting:gen3_fence.units",
    "setting:gen3_fence.instead",
    "shell.parse",
    "path.realpath",
    "path.stat",
    "env:PATH",
    "env:HOME",
    "friction.bypass_prefix",
    "payload:session_id",
  ],
  effects: ["friction_record"],
};

const TAG = "[fleet gen3-fence]";
const ABSTAIN: Verdict = { kind: "abstain" };
const SHELL_TOOLS: readonly string[] = ["Bash", "Monitor"];
/** The words that read and write nothing in every gen3 door and follow verb (argparse's help, the door's dry run). */
const READ_ONLY: readonly string[] = ["-h", "--help", "--dry-run"];
/** The gen3 door's own scripts, by their path in a gen3 tree, and the module name python -m runs each as. */
const DEPLOY = "scripts/deploy.py";
const RELEASEVERB = "fabd/releaseverb.py";
const RELEASEFOLLOW = "fabd/releasefollow.py";
const BREAKGLASS = "fabd/releasebreakglass.py";
const SCRIPTS: readonly string[] = [DEPLOY, RELEASEVERB, RELEASEFOLLOW, BREAKGLASS];
/** gen3's fab client: a release's entry-points/fab, a link to its bin/fleetc. */
const ENTRY_FAB = "entry-points/fab";
/** systemctl verbs that start a unit's work now or at its next trigger. */
const UNIT_STARTS: readonly string[] = ["start", "restart", "try-restart", "reload-or-restart", "try-reload-or-restart", "enable", "reenable"];
/** Cheap words one of which a call that can reach the door must hold, so most calls never parse. */
const TRIGGERS: readonly string[] = ["deploy", "release"];
const PATH_DIRS_MAX = 64;
const PY = /^python[0-9.]*$/;

type Hit = { readonly spelled: string; readonly root: string; readonly what: string };
type Unsettled = { readonly spelled: string; readonly why: string };

function words(host: Host, key: string): readonly string[] {
  const value: Json = host.fact("setting", key);
  if (!Array.isArray(value)) return [];
  const out: string[] = [];
  for (const item of value) if (typeof item === "string" && item.trim() !== "") out.push(item.trim());
  return out;
}

function text(host: Host, key: string): string {
  const value: Json = host.fact("setting", key);
  return typeof value === "string" ? value.trim() : "";
}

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

/** The gen3 tree a path stands in as `rel` (by its spelling or its real path), or null. */
function gen3Root(host: Host, abs: string, rel: string, markers: readonly string[]): string | null {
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

/** Whether the words after a gen3 script are a write of that script. */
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

/** One command's reach into gen3's door. */
function judgeCommand(
  host: Host, c: ShellCommand, home: string | null, cfg: {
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
  const cwd = c.cwd;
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
        const root = gen3Root(host, dir + "/" + rel, rel, cfg.markers);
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
      const root = gen3Root(host, abs, rel, cfg.markers);
      if (root !== null) hits.push({ spelled, root, what });
      continue;
    }
    // gen3's fab client: `fab release follow <write>`.
    if (rest[0] !== "release" || rest[1] !== "follow" || !followWrites(rest.slice(2), cfg.follow)) continue;
    if (w.dynamic) { unsettled.push({ spelled, why: "a fab the shell has yet to expand" }); continue; }
    const abs = w.text.includes("/") ? absolute(w.text, cwd, home) : onPath(host, w.text);
    if (abs === null) {
      if (w.text.includes("/")) unsettled.push({ spelled, why: "a fab path from a directory the shell cannot say" });
      continue;
    }
    const root = gen3Root(host, abs, ENTRY_FAB, cfg.markers);
    if (root !== null) hits.push({ spelled, root, what: "the retired `fab release follow`" });
  }
}

function refuse(reason: string): Verdict {
  return { kind: "refuse", reason, name: descriptor.id };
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
    text: "[fleet argv-guard] NOTE: " + descriptor.id + " could not settle this call (" + unsettled.map((u) => u.why).join("; ") +
      "); call allowed, an unsettled guard never refuses. If it runs the retired release door, stop: that release tree takes no more deploys. Counted as " +
      reason + ".",
    effects: [effect],
  };
}

export function judge(facts: Facts, host: Host): Verdict {
  if (facts.tool === null || !SHELL_TOOLS.includes(facts.tool)) return ABSTAIN;
  const command = facts.command;
  if (command === null) return ABSTAIN;
  const units = words(host, "gen3_fence.units");
  if (!TRIGGERS.some((t) => command.includes(t)) && !units.some((u) => command.includes(u))) return ABSTAIN;
  if (host.fact("setting", "gen3_fence.enabled") === false) return ABSTAIN;
  const cfg = {
    door: words(host, "gen3_fence.door_verbs"),
    follow: words(host, "gen3_fence.follow_verbs"),
    markers: words(host, "gen3_fence.tree_markers"),
    units,
  };
  const homeRaw = host.fact("env", "HOME");
  const home = typeof homeRaw === "string" && homeRaw !== "" ? homeRaw : null;
  const hits: Hit[] = [], unsettled: Unsettled[] = [];
  const parsed = host.fact("shell.parse");
  for (const c of parsed.commands) judgeCommand(host, c, home, cfg, parsed.bound, hits, unsettled);
  if (hits.length > 0) {
    const hit = hits[0];
    const instead = text(host, "gen3_fence.instead");
    return refuse(
      TAG + " REFUSED before exec: `" + hit.spelled + "` runs " + hit.what + " (" + hit.root + "). That release tree takes no more " +
        "deploys: its door re-renders every hub timer unit onto a retired release and turns fab-release-follow and fab-ci-trunk " +
        "back on. Use fleet's release path instead" + (instead !== "" ? ": " + instead : "") + ". Reading the retired tree (git log, cat, " +
        "--help, --dry-run) is not refused. Off switch: gen3_fence.enabled false.",
    );
  }
  if (unsettled.length > 0) return unsettledNote(host, unsettled);
  return ABSTAIN;
}
