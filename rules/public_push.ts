// fleetd/hooks/rungs/public_push.py as a hosted rule: a push, a release or a repository made public, which only the
// owner clears.
//
// Ported by hand, line for line, then past it: where a push goes is git's answer, and a target nobody here can name is
// refused. The rung reads these of the world, each asked as a fact:
//   `shell.parse`     the call's programs, for the forge CLIs (`judge.forge_clis`) a person could publish through;
//   `git.calls`       the call's `git push` commands, as `_git.git(call, "push")` finds them, and the push in a `git subtree
//                     push` (gen5-only);
//   `git.remote_slugs` and `public.known`  what `_git.remote_slugs(at)` and `public_push._public_known(environ)` answer;
//   `git.push_to`     where a push goes that the slugs alone do not tell: no remote named, a name they do not hold, or a
//                     config or an environment the same command sets first (gen5-only).
// The rule never runs git and never reads a file. NOT EXPRESSED: nothing; the rung's answer is a Refuse or nothing, with no
// `caller.after`, no write and no consumed read.
//
// A MUTATING rung: `judge.py` treats its raise AND its own cannot_decide as a refusal, so a fact that cannot answer
// refuses the call rather than allowing a public push. That is why every reader behind these facts is real (a stub would
// refuse every `git push` live).
//
// Python's `re` and a JS RegExp disagree where a guard is probed, so the one pattern here is written as Python means it:
//   _SLUG = github\.com[:/]+([\w.-]+)/([\w.-]+?)(?:\.git)?/*$
//     \w  -> [\p{L}\p{N}_] under /u (Python's Unicode word class; JS's \w is ASCII-only, even under /u)
//     $   -> $(?![\s\S]) would refuse the final-\n case Python's `$` allows; the youth of this pattern is that its input
//           is one remote name the shell settled, so a final newline cannot reach it. The pattern is kept anchored the way
//           Python's is and named `_SLUG`, so tests.parity.regex_parity holds it on the inputs where the two disagree.
import type { Facts, GitCall, Host, Json, RungDescriptor, ShellRead, ShellWord, Verdict } from "../host.d.ts";

export const descriptor: RungDescriptor = {
  id: "public-push",
  events: ["PreToolUse:Bash", "PreToolUse:Monitor"],
  phase: "judge",
  cost: "cheap",
  facts: [
    "setting:judge.forge_clis",
    "setting:judge.public_repos",
    "setting:judge.visibility_cache",
    "setting:judge.outward_allowed",
    "shell.parse",
    "git.calls",
    "git.remote_slugs",
    "git.push_to",
    "public.known",
  ],
};

/** `public_push._SLUG`, as Python means it: `\w` is `[\p{L}\p{N}_]`, host ASCII case-folded, owner greedy, repo lazy. */
const _SLUG = /[gG][iI][tT][hH][uU][bB]\.[cC][oO][mM][:/]+([\p{L}\p{N}_.-]+)\/([\p{L}\p{N}_.-]+?)(?:\.git)?\/*$/u;
/** `public_push`'s release verbs. */
const RELEASE_VERBS: readonly string[] = ["create", "upload", "edit"];
const ABSTAIN: Verdict = { kind: "abstain" };

function object(value: unknown, why: string): { readonly [key: string]: Json } {
  if (typeof value !== "object" || value === null || Array.isArray(value)) throw new TypeError(why);
  return value as { readonly [key: string]: Json };
}

function words(value: Json, key: string): readonly string[] {
  if (!Array.isArray(value) || !value.every((item) => typeof item === "string")) {
    throw new TypeError(key + " is not a list of words");
  }
  return value as readonly string[];
}

function word(value: Json, where: string): ShellWord {
  const row = object(value, where + " is not a shell word");
  if (typeof row.text !== "string" || typeof row.dynamic !== "boolean") throw new TypeError(where + " is not a shell word");
  return { text: row.text, dynamic: row.dynamic };
}

function gitCall(value: unknown): GitCall {
  const row = object(value, "git.calls holds a push that is not one git command");
  if (typeof row.verb !== "string" || typeof row.help !== "boolean" || (row.at !== null && typeof row.at !== "string") ||
      !Array.isArray(row.rest) || (row.push === null && row.verb === "push")) {
    throw new TypeError("git.calls holds a push that is not one git command");
  }
  const push = row.push === null ? null : object(row.push, "git.calls holds a push without its push words");
  if (push !== null && (!Array.isArray(push.flags) || !Array.isArray(push.positional))) {
    throw new TypeError("git.calls holds a push without its push words");
  }
  return {
    at: row.at as string | null,
    verb: row.verb,
    rest: row.rest.map((w) => word(w, "git.calls rest")),
    help: row.help,
    push: push === null ? null : {
      flags: words(push.flags, "git.calls push flags"),
      positional: (push.positional as readonly Json[]).map((w) => word(w, "git.calls push positional")),
    },
    env: row.env as GitCall["env"],
  };
}

/** `public_push._public_says`: the one refusal text, with the act that earned it. */
function publicSays(what: string, ownerLine?: string): Verdict {
  return {
    kind: "refuse",
    reason: ownerLine !== undefined
      ? "this command " + what + ". Only the owner can do this — judge.outward_allowed does not allow it for agents. Ask the owner to run: " + ownerLine
      : "this command " + what + ". A public push, release or repository needs the owner's go; if he gave it, name that " +
        "in the row and add the repository to the setting judge.outward_allowed.",
  };
}

/** The refusal of a push whose target cannot be told: its reason says what is unknown and names the next step. */
function untold(reason: string): Verdict {
  return { kind: "refuse", reason };
}

/** A push to a name that is no address, no path and no remote this config holds. */
function unknownRemote(name: string): Verdict {
  return untold("this command pushes to `" + name + "`, and no remote of that name is known here, so nobody can tell where " +
    "the push goes. Add the remote in its own command first, then push: the push is judged by the address the remote has then.");
}

/** A push that needs the list of public repositories while that list is there and does not read. The push to the
 * repository's own origin waits too: that origin may be a public repository of ours, and only the list says so. */
function unreadList(slug: string, why: string): Verdict {
  return untold("this command pushes to " + slug + ", and whether " + slug + " is public cannot be told: the list of public " +
    "repositories does not read (" + why + "). Mend that file and the push can go: restore its last good copy, or write " +
    '{"version": 1, "repos": {"OWNER/REPO": {"visibility": "private", "checked_at": SECONDS}}} with a row for each ' +
    "repository, public ones first, as `gh repo view OWNER/REPO --json visibility` answers for it, and SECONDS what " +
    "`date +%s` prints now.");
}

/** A push to a repository the list does not name, from where no origin on GitHub says whose it is. */
function unlisted(slug: string, why: string | null): Verdict {
  return untold("this command pushes to " + slug + ", and whether " + slug + " is public cannot be told: the list of " +
    "repositories does not name it, and " + (why === null
    ? "no origin on GitHub says whose it is. Give the repository its own origin in its own command (git remote add origin URL), or get " +
      slug + " a row in the list, then push."
    : "the origin does not say whose it is: " + why + "."));
}

/** Quote one argv word for shell display when handing a command to the owner. */
function shellQuote(w: string): string {
  if (/^[A-Za-z0-9_@%+=:,./-]+$/.test(w)) return w;
  return "'" + w.replace(/'/g, "'\\''") + "'";
}

/** Exact command line for the owner to run directly. */
function ownerCommand(program: string, args: readonly ShellWord[]): string {
  return [program, ...args.map((w) => w.text)].map(shellQuote).join(" ");
}

/** `_git.wants_help` over a forge command's args: a `-h` or `--help` among them means it prints usage and runs nothing. */
function wantsHelp(args: readonly ShellWord[]): boolean {
  return args.some((w) => w.text === "-h" || w.text === "--help");
}

/** Unambiguous git long-option prefix match (ignoring `=...` value). */
function longPrefix(word: string, full: string, minLen: number): boolean {
  const eq = word.indexOf("=");
  const name = eq < 0 ? word : word.slice(0, eq);
  return name.length >= minLen && name.length <= full.length && full.startsWith(name);
}

/** Extract `--repo=<url>` / `--repo <url>` (and unambiguous `--rep` prefix) before `--` on `git push`. */
function pushRepoOption(rest: readonly ShellWord[]): ShellWord | null {
  let repo: ShellWord | null = null;
  let i = 0;
  while (i < rest.length) {
    const w = rest[i];
    const t = w.text;
    if (!w.dynamic && t === "--") break;
    if (longPrefix(t, "--no-repo", 8)) {
      repo = w.dynamic ? { text: "", dynamic: true } : null;
      i += 1;
      continue;
    }
    if (longPrefix(t, "--repo", 5)) {
      const eq = t.indexOf("=");
      if (eq >= 0) {
        repo = { text: t.slice(eq + 1), dynamic: w.dynamic };
        i += 1;
      } else if (i + 1 < rest.length) {
        repo = w.dynamic ? { text: "", dynamic: true } : rest[i + 1];
        i += 2;
      } else {
        repo = { text: "", dynamic: true };
        i += 1;
      }
      continue;
    }
    if (w.dynamic) {
      i += 1;
      continue;
    }
    if (!t.includes("=") && (t === "-o" || longPrefix(t, "--push-option", 5) ||
        longPrefix(t, "--receive-pack", 6) || longPrefix(t, "--exec", 4))) {
      i += 2;
      continue;
    }
    i += 1;
  }
  return repo;
}

/** Whether a git config key can redirect push destination or include extra config. */
function pushRedirectConfigKey(keyLow: string): boolean {
  return keyLow.startsWith("remote.") ||
    keyLow.startsWith("url.") ||
    keyLow === "include.path" ||
    (keyLow.startsWith("includeif.") && keyLow.endsWith(".path")) ||
    (keyLow.startsWith("branch.") && (keyLow.endsWith(".pushremote") || keyLow.endsWith(".remote")));
}

/** Inspect pre-verb `-c` / `--config-env` overrides on local `git push` and `git subtree push` commands. */
function preVerbConfigCheck(
  commands: readonly {
    readonly origin: string;
    readonly program: string;
    readonly args: readonly ShellWord[];
  }[],
  visibilityRefusal: (slug: string) => Verdict | null,
  allowed: ReadonlySet<string>,
): { readonly refuse: Verdict | null; readonly unsure: boolean } {
  let unsure = false;
  for (const cmd of commands) {
    if (cmd.origin === "remote" || cmd.program !== "git") continue;
    const args = cmd.args;
    const overrides: { readonly word: ShellWord; readonly fromEnv: boolean }[] = [];
    let verbIdx = -1;
    let dynamicPreVerb = false;
    let i = 0;
    while (i < args.length) {
      const w = args[i];
      if (w.dynamic) {
        dynamicPreVerb = true;
        break;
      }
      const t = w.text;
      if (t === "-c" || t === "--config-env") {
        if (i + 1 < args.length) overrides.push({ word: args[i + 1], fromEnv: t === "--config-env" });
        else overrides.push({ word: { text: "", dynamic: true }, fromEnv: true });
        i += 2;
      } else if (t.startsWith("-c") && t.length > 2) {
        overrides.push({ word: { text: t.slice(2), dynamic: w.dynamic }, fromEnv: false });
        i += 1;
      } else if (t.startsWith("--config-env=")) {
        overrides.push({ word: { text: t.slice("--config-env=".length), dynamic: w.dynamic }, fromEnv: true });
        i += 1;
      } else if (t === "-C" || t === "--git-dir" || t === "--work-tree" || t === "--namespace" ||
          t === "--super-prefix" || t === "--attr-source") {
        i += 2;
      } else if (t.startsWith("-")) {
        i += 1;
      } else {
        verbIdx = i;
        break;
      }
    }
    if (dynamicPreVerb) {
      if (args.some((w) => !w.dynamic && w.text === "push") && !wantsHelp(args)) {
        unsure = true;
      }
      continue;
    }
    if (verbIdx < 0 || overrides.length === 0) continue;
    const rest = args.slice(verbIdx + 1);
    const pushes = args[verbIdx].text === "push" || (args[verbIdx].text === "subtree" && rest.some((w) => w.dynamic || w.text === "push"));
    if (!pushes || wantsHelp(rest)) continue;
    for (const ov of overrides) {
      if (ov.word.dynamic) {
        unsure = true;
        continue;
      }
      const eq = ov.word.text.indexOf("=");
      const rawKey = eq < 0 ? ov.word.text : ov.word.text.slice(0, eq);
      const val = eq < 0 ? "" : ov.word.text.slice(eq + 1);
      const keyLow = rawKey.toLowerCase();
      if (!pushRedirectConfigKey(keyLow)) continue;
      if (ov.fromEnv) {
        unsure = true;
        continue;
      }
      const candidates: string[] = [];
      if (val) candidates.push(val);
      if (keyLow.startsWith("url.")) {
        const lastDot = rawKey.lastIndexOf(".");
        if (lastDot > 4) candidates.push(rawKey.slice(4, lastDot));
      }
      let matchedAllowed = false;
      for (const cand of candidates) {
        const found = _SLUG.exec(cand);
        if (found === null) continue;
        const slug = found[1] + "/" + found[2];
        const slugLow = slug.toLowerCase();
        if (allowed.has(slugLow)) {
          matchedAllowed = true;
          continue;
        }
        const refuse = visibilityRefusal(slug);
        if (refuse !== null) return { refuse, unsure: false };
      }
      if (!matchedAllowed) unsure = true;
    }
  }
  return { refuse: null, unsure };
}

/** The environment that says where a push goes (git(1) and git-config(1), and ssh(1) by GIT_SSH_COMMAND). */
const PUSH_ENV = /^(GIT_DIR|GIT_COMMON_DIR|GIT_CONFIG_(GLOBAL|SYSTEM|NOSYSTEM|COUNT|PARAMETERS|KEY_\d+|VALUE_\d+)|GIT_SSH_COMMAND|HOME|XDG_CONFIG_HOME)$/;

type PushEnv = { [name: string]: string | null };

function pushEnv(from: { readonly [name: string]: string | null }): PushEnv {
  return Object.fromEntries(Object.entries(from).filter(([name]) => PUSH_ENV.test(name)));
}

/** What the command's other segments set for a push (`export X=...`, `X=...; export X`). `shell.parse` binds a literal and
 * drops the name of a value the shell has yet to settle, so that name is read from the text: a name set there that is bound
 * to nothing, or set more than once, has no value here. `again`: a later line may run first. */
function exported(text: string, shell: ShellRead, again: () => boolean): PushEnv {
  const set = pushEnv(shell.bound);
  // A quoted word is another command's text, unless it is an assignment itself or the text of a shell.
  const nested = shell.commands.some((c) => c.origin === "shell-c" || c.stdin_body !== null);
  const bare = nested ? text : text.replace(/'[^']*'|"(?:\\.|[^"\\])*"/gs, (q) => /^.\w+=/.test(q) ? q.slice(1, -1) : "''");
  const last = bare.includes("push") ? bare.lastIndexOf("push") : bare.length;
  const times: { [name: string]: number } = {};
  const early: Set<string> = new Set();
  for (const found of bare.matchAll(/(?<![\w$-])(\w+)=/g)) {
    const name = found[1];
    if (!PUSH_ENV.test(name)) continue;
    times[name] = (times[name] ?? 0) + 1;
    if (found.index < last || again()) early.add(name);
  }
  for (const [name, count] of Object.entries(times)) {
    const own = shell.commands.filter((c) => name in c.assigns).length;
    if (!early.has(name)) delete set[name];
    else if (count - own > 1 || (count > own && !(name in set))) set[name] = null;
  }
  return set;
}

/** The git verbs that change what a later push in the same command reads from the config. */
const CONFIG_VERBS: readonly string[] = ["remote", "config", "clone", "branch", "checkout", "switch"];

/** What a command writes before a push, in the words of `git.push_to`: config lines (a null value is one the shell has yet to
 * settle), renamed remotes, branches moved to, and what it clones: the folder's full path or last name, "" when unsaid. */
interface Edits {
  readonly set: (readonly [string, string | null])[];
  readonly renamed: (readonly [string, string])[];
  readonly moved: (readonly [string, boolean])[];
  readonly clones: { readonly folder: string; readonly remote: string; readonly url: string | null }[];
  /** A change that could reach any remote. */
  unsure: boolean;
}

/** A git command's options by name (a `valued` one takes the next word) and its other words. `--` is an option here too. */
function operands(rest: readonly ShellWord[], valued: readonly string[]): {
  readonly flags: { readonly [flag: string]: ShellWord };
  readonly words: readonly ShellWord[];
} {
  const flags: { [flag: string]: ShellWord } = {};
  const out: ShellWord[] = [];
  for (let i = 0; i < rest.length; i += 1) {
    const w = rest[i];
    if (w.dynamic || !w.text.startsWith("-") || "--" in flags) {
      out.push(w);
      continue;
    }
    const eq = w.text.indexOf("=");
    const name = eq < 0 ? w.text : w.text.slice(0, eq);
    if (eq >= 0) flags[name] = { text: w.text.slice(eq + 1), dynamic: false };
    else if (valued.includes(name) && i + 1 < rest.length) flags[name] = rest[i += 1];
    else flags[name] = { text: "", dynamic: false };
  }
  return { flags, words: out };
}

const value = (w: ShellWord | undefined): string | null => w === undefined || w.dynamic ? null : w.text;

/** `git remote add|set-url|rename|remove`. A removed remote needs no line: the push is judged by the address it has now. */
function editRemote(rest: readonly ShellWord[], to: Edits): void {
  const { flags, words: [verb, name, next] } = operands(rest, ["-t", "--track", "-m", "--master"]);
  if (verb === undefined || name === undefined) return;
  if (verb.dynamic) {
    to.unsure = true;
  } else if (verb.text === "add" && !name.dynamic) {
    to.set.push(["remote." + name.text + ".url", value(next)]);
  } else if (verb.text === "set-url") {
    if (name.dynamic) to.unsure = true;
    // What is left once an address is deleted is not read here.
    else to.set.push(["remote." + name.text + ("--push" in flags ? ".pushurl" : ".url"), "--delete" in flags ? null : value(next)]);
  } else if (verb.text === "rename" && next !== undefined && !next.dynamic) {
    if (name.dynamic) to.set.push(["remote." + next.text + ".url", null]);
    else to.renamed.push([name.text, next.text]);
  } else if (verb.text === "remove" || verb.text === "rm") {
    to.moved.push(["", true]);
  }
}

/** `git config` in its old and its new spelling, whichever file it writes. */
function editConfig(rest: readonly ShellWord[], to: Edits): void {
  const read = operands(rest, ["-f", "--file", "--blob", "--type", "--default", "--comment", "--value"]);
  const verb = value(read.words[0]) ?? "";
  const verbs = ["set", "unset", "remove-section", "rename-section"];
  if (["get", "list", "edit"].includes(verb) || Object.keys(read.flags).some((f) => /^(--get.*|--list|-l|--edit|-e)$/.test(f))) return;
  const [key, next] = verbs.includes(verb) ? read.words.slice(1) : read.words;
  const gone = /^(unset|remove-section|rename-section)$/.test(verb) ||
    Object.keys(read.flags).some((f) => /^--(unset(-all)?|remove-section|rename-section)$/.test(f));
  if (key === undefined || (next === undefined && !gone)) return;
  const low = key.text.toLowerCase();
  if (key.dynamic || low.startsWith("include") || (low.startsWith("url.") && (gone || next.dynamic))) {
    to.unsure = to.unsure || key.dynamic || pushRedirectConfigKey(low);
  } else if (!gone && /^(remote\..+\.(url|pushurl)|remote\.pushdefault|branch\..+\.(remote|pushremote)|url\..+\.(push)?insteadof)$/s.test(low)) {
    to.set.push([key.text, value(next)]);
  } else if (gone && /^remote\..+\.(url|pushurl)$/s.test(low)) {
    to.set.push([key.text, null]);
  } else if (gone && pushRedirectConfigKey(low)) {
    to.moved.push(["", true]);
  }
}

/** A clone's folder starts with one remote, and nothing else is known of it. */
function editClone(url: ShellWord | undefined, folder: ShellWord | undefined, remote: ShellWord | undefined, at: string | null, to: Edits): void {
  if (url === undefined) return;
  const named = folder?.text === "." ? at : value(folder ?? url);
  const path = (named ?? "").replace(/\/+$/, "");
  const last = folder !== undefined && path.startsWith("/") ? path : path.replace(/\.git$/, "").split(/[/:]/).pop() ?? "";
  to.clones.push({ folder: last === ".." ? "" : last, remote: (remote && value(remote)) ?? "origin", url: value(url) });
}

/** `git checkout|switch|branch`: the branch whose remote a push that names none then takes. */
function editBranch(call: GitCall, to: Edits): void {
  const made = ["-b", "-B", "-c", "-C", "--orphan", "--create", "--force-create"];
  const { flags, words: [start] } = operands(call.rest, call.verb === "branch" ? ["-u", "--set-upstream-to"] : made);
  if (call.verb === "branch") {
    if (["-u", "--set-upstream-to", "-t", "--track"].some((f) => f in flags)) to.moved.push(["", true]);
    return;
  }
  const name = made.map((f) => flags[f]).find((w) => w !== undefined);
  // A new branch takes a remote from its start point, which is one's only when it reads `<remote>/<branch>`.
  if (name !== undefined) to.moved.push([value(name) ?? "", name.dynamic || (start !== undefined && (start.dynamic || start.text.includes("/")))]);
  else if ((start !== undefined && !("--" in flags)) || "-" in flags) to.moved.push([value(start) ?? "", true]);
}

function edit(call: GitCall, to: Edits): void {
  if (call.help) return;
  if (call.verb === "remote") editRemote(call.rest, to);
  else if (call.verb === "config") editConfig(call.rest, to);
  else if (call.verb === "clone") {
    const { flags, words: [url, folder] } = operands(call.rest, ["-o", "--origin", "-b", "--branch", "-c", "--config", "-j", "--jobs",
      "-u", "--upload-pack", "--depth", "--filter", "--reference", "--reference-if-able", "--separate-git-dir", "--template",
      "--shallow-since", "--shallow-exclude", "--server-option", "--revision", "--bundle-uri", "--ref-format"]);
    editClone(url, folder, flags["-o"] ?? flags["--origin"], call.at, to);
  } else if (["branch", "checkout", "switch"].includes(call.verb)) editBranch(call, to);
}

/** Raw-text check used only when `shell.parse().unread !== null` (same pattern as `credential_read.ts:908`). */
function couldBePushOrForge(command: string | null, forge: readonly string[]): boolean {
  if (command === null) return false;
  if (/\bpush\b/i.test(command)) return true;
  for (const cli of forge) {
    if (cli !== "" && command.includes(cli)) return true;
  }
  return false;
}

export function judge(facts: Facts, host: Host): Verdict {
  const forge = words(host.fact("setting", "judge.forge_clis"), "judge.forge_clis");
  const allowed = new Set(words(host.fact("setting", "judge.outward_allowed"), "judge.outward_allowed").map((s) => s.toLowerCase()));
  // The forge CLIs a person could publish through. `call.programs` reads LOCAL commands only: a remote shell's text is
  // read for secrets, not judged here.
  const shell = host.fact("shell.parse");
  for (const command of shell.commands) {
    if (command.origin === "remote" || !forge.includes(command.program)) continue;
    const texts = command.args.map((w) => w.text);
    const makesPublic =
      (texts[0] === "repo" && texts[1] === "create" && texts.includes("--public")) ||
      (texts[0] === "repo" && texts[1] === "edit" && texts.some((w) => w === "--visibility=public")) ||
      (texts[0] === "repo" && texts[1] === "edit" && texts.includes("--visibility") &&
        texts[texts.indexOf("--visibility") + 1] === "public");
    if (makesPublic) return publicSays("makes a repository public", ownerCommand(command.program, command.args));
    if (texts[0] === "release" && texts[1] !== undefined && RELEASE_VERBS.includes(texts[1]) &&
        !wantsHelp(command.args)) {
      return publicSays("publishes a release", ownerCommand(command.program, command.args));
    }
  }
  const local = shell.commands.filter((c) => c.origin !== "remote");
  const named = (verbs: readonly string[]) => local.some((c) => c.program === "git" && c.args.some((w) => !w.dynamic && verbs.includes(w.text)));
  const pushes = named(["subtree"]) ? ["push", "subtree"] : ["push"];
  let calls = host.fact("git.calls", { verbs: pushes });
  if (!Array.isArray(calls)) throw new TypeError("git.calls is not a list of git commands");
  const pushless = calls.every((c) => c.push === null);
  const hasDynamicPush = pushless && shell.commands.some(
    (c) => c.origin !== "remote" && c.program === "git" && c.args.some((w) => w.dynamic) &&
      c.args.some((w) => !w.dynamic && w.text === "push") && !wantsHelp(c.args),
  );
  const unreadPush = shell.unread !== null && couldBePushOrForge(facts.command, forge);
  if (pushless && !hasDynamicPush) {
    return unreadPush ? { kind: "cannot_decide", why: "public_push: shell unread (" + shell.unread + ")" } : ABSTAIN;
  }
  // `_public_known(call.environ)`: the setting's slugs plus the fab keeper's cache, asked with the two settings read here
  // and the caller's cwd, which is where a relative fab home resolves.
  const list = host.fact("public.known", {
    public_repos: words(host.fact("setting", "judge.public_repos"), "judge.public_repos"),
    visibility_cache: String(host.fact("setting", "judge.visibility_cache")),
  });
  const known = new Set(list.known.map((s) => s.toLowerCase()));
  const hidden = new Set(list.private ?? []);
  const unknown = new Set(list.unknown ?? []);
  const visibilityRefusal = (slug: string): Verdict | null => {
    const key = slug.toLowerCase();
    if (known.has(key)) return publicSays("pushes to " + slug + ", which is public");
    if (typeof list.unread === "string") return unreadList(slug, list.unread);
    if (unknown.has(key)) return untold("whether " + slug + " is public cannot be told: the visibility cache has no " +
      "current private check for it. Wait for the registry refresh or report it to your lead.");
    return null;
  };
  let unsure = false;
  const dark: Verdict[] = [];
  const preCfg = preVerbConfigCheck(shell.commands, visibilityRefusal, allowed);
  if (preCfg.refuse !== null) return preCfg.refuse;
  if (preCfg.unsure) unsure = true;
  // What the same command writes before each push. Only a command that names such a verb is read for it.
  const edits: Edits = { set: [], renamed: [], moved: [], clones: [], unsure: false };
  // Round a loop, or in a function called further down, a later line runs before an earlier one.
  const again = () => shell.loop_bodies.length > 0 || /\(\s*\)\s*\{|\bfunction\s/.test(facts.command ?? "");
  if (named(CONFIG_VERBS)) {
    calls = host.fact("git.calls", { verbs: [...pushes, ...CONFIG_VERBS] });
    if (again()) for (const entry of calls) edit(gitCall(entry), edits);
  }
  const before = exported(facts.command ?? "", shell, again);
  for (const c of local.filter((c) => forge.includes(c.program))) {
    const { flags, words: [group, verb, url, folder] } = operands(c.args, ["-u", "--upstream-remote-name", "--remote-name", "--fork-name", "--org"]);
    const act = (group?.text ?? "") + " " + (verb?.text ?? "");
    if (act === "repo fork" && Object.keys(flags).some((f) => f === "--clone" || f.startsWith("--remote"))) edits.unsure = true;
    if (act === "pr checkout") edits.set.push(["remote.pushDefault", null]);
    if (act === "repo clone" && url !== undefined) {
      const address = url.text.includes(":") ? url.text : "https://github.com/" + url.text;
      editClone({ text: address, dynamic: url.dynamic || !url.text.includes("/") },
        folder ?? url, undefined, c.cwd, edits);
    }
  }
  // The Python rung calls `_git.remote_slugs(at)` once per push; `git.remote_slugs` is one fact read per argument, so
  // the rule asks it once per directory and keeps the answer (the shape is `RemoteSlugs | null` from host.d.ts).
  const slugCache: { [at: string]: { readonly [remote: string]: string } | null } = {};
  // Where one push goes with the environment `env` gives it: its refusal, or null with what stays open in `unsure` and
  // `dark`. `held`: the config of `env` is the push's own, so a name it does not hold is unknown.
  const judged = (call: GitCall, env: PushEnv, held: boolean): Verdict | null => {
    const positional = call.push?.positional ?? [];
    const remote = positional.length > 0 ? positional[0] : null;
    // Per git-push(1), `--repo=<repository>` is only the default repository when no `<repository>`
    // positional argument is given; when a positional destination is present, it wins.
    const dest = remote !== null ? remote : pushRepoOption(call.rest);
    if (dest !== null && dest.dynamic) {
      unsure = true;
      return null;
    }
    // A path (`.`, `../other.git`, `/x`) is a local one. `team/fork` may be a remote's name, so it is looked up.
    if (dest !== null && /^(\/|~|\.\.?(\/|$))/.test(dest.text)) return null;
    const at = call.at;
    let slugs: { readonly [remote: string]: string } | null = null;
    if (at !== null) {
      if (!(at in slugCache)) slugCache[at] = host.fact("git.remote_slugs", at);
      slugs = slugCache[at];
    }
    const set = [...edits.set];
    for (const clone of edits.clones) {
      // A clone needs an empty folder, so one whose folder the text does not say is not a repository that is here now.
      const inside = clone.folder === "" ? slugs === null : clone.folder.startsWith("/")
        ? (at + "/").startsWith(clone.folder + "/") : (at ?? "").split("/").includes(clone.folder);
      if (!inside) continue;
      set.push(["remote." + clone.remote + ".url", clone.url], ["remote.pushDefault", clone.remote]);
    }
    // The slugs are read with the caller's own environment, so a push with another asks for every address.
    const moved = Object.keys(env).length > 0;
    const edited = moved || set.length + edits.renamed.length + edits.moved.length > 0;
    const here = moved ? {} : slugs ?? {};
    const found = dest !== null ? _SLUG.exec(dest.text) : null;
    const goes: Set<string> = new Set();
    if (found !== null) goes.add(found[1] + "/" + found[2]);
    else if (at === null || edits.unsure || (slugs === null && !edited)) {
      unsure = unsure || held;
      return null;
    }
    const ask = (dir: string, to: readonly string[]) => host.fact("git.push_to", { dir, to, moved: edits.moved, set, ...(moved ? { env } : {}) });
    const mapped = dest !== null ? here[dest.text] : undefined;
    if (mapped !== undefined) goes.add(mapped);
    if (at !== null && (edited || goes.size === 0)) {
      const names = dest !== null ? [dest.text] : [];
      for (const [from, name] of [...edits.renamed].reverse()) if (names.includes(name)) names.push(from);
      const said = ask(at, names);
      if (said.unknown.length > 0 && held) return unknownRemote(said.unknown[0]);
      if (said.unsettled) unsure = true;
      if (said.untold !== null && held) dark.push(untold("this command pushes where nobody can tell: " + said.untold + "."));
      for (const slug of said.slugs) goes.add(slug);
    }
    for (const slug of goes) {
      const slugLow = slug.toLowerCase();
      if (allowed.has(slugLow)) continue;
      const refuse = visibilityRefusal(slug);
      if (refuse !== null) return refuse;
      const origin = here["origin"];
      const from = origin === undefined && at !== null && (slugs !== null || edited) ? ask(at, ["origin"]) : null;
      const own = origin !== undefined ? [origin] : from?.slugs ?? [];
      const owner = slugLow.split("/")[0];
      if (own.length > 0 && !own.some((s) => s.toLowerCase().split("/")[0] === owner)) {
        return publicSays("pushes to " + slug + ", a repository your origin's owner doesn't own");
      }
      if (own.length === 0 && !hidden.has(slugLow)) return unlisted(slug, from?.untold ?? null);
    }
    return null;
  };
  for (const entry of calls) {
    const call = gitCall(entry);
    if (call.push === null) {
      edit(call, edits);
      continue;
    }
    if (call.help) continue;
    // What another segment set may hold or not ("||" lets either be true), so the push is judged with it and without.
    const own = pushEnv(call.env ?? {});
    const exports = Object.keys(before).length > 0;
    const refused = (exports ? judged(call, { ...before, ...own }, true) : null) ?? judged(call, own, !exports);
    if (refused !== null) return refused;
  }
  if (dark.length > 0) return dark[0];
  if (unsure) return { kind: "cannot_decide", why: "public_push: a remote the shell has yet to settle" };
  if (unreadPush) return { kind: "cannot_decide", why: "public_push: shell unread (" + shell.unread + ")" };
  return ABSTAIN;
}
