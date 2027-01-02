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
import type { Facts, GitCall, Host, Json, OutwardRuling, PublicKnown, RungDescriptor, ShellCommand, ShellRead, ShellReadWord, ShellWord, Verdict } from "../host.d.ts";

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
    "setting:judge.attribution_marks",
    "setting:judge.attribution_models",
    "clock.time",
    "shell.parse",
    "git.calls",
    "git.remote_slugs",
    "git.push_to",
    "git.main_kept",
    "git.rev_parse",
    "path.realpath",
    "path.read",
    "path.sha256",
    "public.known",
  ],
};

/** `public_push._SLUG`, as Python means it: `\w` is `[\p{L}\p{N}_]`, host ASCII case-folded, owner greedy, repo lazy. */
const _SLUG = /[gG][iI][tT][hH][uU][bB]\.[cC][oO][mM][:/]+([\p{L}\p{N}_.-]+)\/([\p{L}\p{N}_.-]+?)(?:\.git)?\/*$/u;
const SLUG_EXACT = /^([\p{L}\p{N}_.-]+)\/([\p{L}\p{N}_.-]+)$/u;
const HEX40 = /^[0-9a-f]{40}$/;
const HEX64 = /^[0-9a-f]{64}$/;
const SHA40_MAIN = /^([0-9a-f]{40}):refs\/heads\/main$/;
const RFC3339_OFFSET = /^(\d{4})-(\d{2})-(\d{2})[Tt](\d{2}):(\d{2}):(\d{2})(?:\.(\d{1,9}))?([Zz]|[+-]\d{2}:\d{2})$/;
/** `public_push`'s release publish verbs (`delete` and `delete-asset` stay refused separately). */
const RELEASE_VERBS: readonly string[] = ["create", "new", "upload", "edit"];
const RELEASE_DESTRUCTIVE_VERBS: readonly string[] = ["delete", "delete-asset"];
/** The flags of those verbs in gh 2.46. Any other, two short ones in one word (`-dRowner/repo`) among them, is refused as unread. */
const RELEASE_SWITCHES: readonly string[] = [
  "-d", "--draft", "-p", "--prerelease", "--latest", "--generate-notes", "--notes-from-tag", "--verify-tag", "--clobber",
];
const RELEASE_VALUED: readonly string[] = [
  "--repo", "--title", "--notes", "--notes-file", "--notes-start-tag", "--target", "--discussion-category", "--tag",
];
const RELEASE_SHORT: { readonly [letter: string]: string } = { R: "--repo", t: "--title", n: "--notes", F: "--notes-file" };
const TWO_COMMANDS = "sums and tags are read before a command runs, so make the files or the tag in one command and publish them in the next";
const ATOMIC_SAFE_FLAGS: readonly string[] = [
  "--atomic", "-n", "--dry-run", "-q", "--quiet", "-v", "--verbose", "--progress", "--no-progress", "--porcelain",
];
const ABSTAIN: Verdict = { kind: "abstain" };

type OutwardAct = "push" | "release" | "public";

interface OutwardEntry {
  readonly kind: "legacy" | "act" | "invalid";
  readonly raw: string;
  readonly slugLow: string | null;
  readonly act: OutwardAct | null;
  readonly tag: string | null;
  readonly commit: string | null;
  readonly sums: string | null;
  readonly untilRaw: string | null;
  readonly untilEpoch: number | null;
  readonly error: string | null;
}

function isLeapYear(y: number): boolean {
  return (y % 4 === 0 && y % 100 !== 0) || y % 400 === 0;
}

function daysInMonth(y: number, mo: number): number {
  if (mo === 2) return isLeapYear(y) ? 29 : 28;
  if (mo === 4 || mo === 6 || mo === 9 || mo === 11) return 30;
  return 31;
}

/** Days since 1970-01-01 (Howard Hinnant civil-to-days; pure integer math because QuickJS removes `Date`). */
function daysFromCivil(y: number, mo: number, d: number): number {
  const yr = mo <= 2 ? y - 1 : y;
  const era = Math.floor(yr / 400);
  const yoe = yr - era * 400;
  const doy = Math.floor((153 * (mo + (mo > 2 ? -3 : 9)) + 2) / 5) + d - 1;
  const doe = yoe * 365 + Math.floor(yoe / 4) - Math.floor(yoe / 100) + doy;
  return era * 146097 + doe - 719468;
}

function parseRfc3339WithOffset(raw: string): number | null {
  const m = RFC3339_OFFSET.exec(raw);
  if (m === null) return null;
  const y = Number(m[1]);
  const mo = Number(m[2]);
  const d = Number(m[3]);
  const h = Number(m[4]);
  const mi = Number(m[5]);
  const s = Number(m[6]);
  if (mo < 1 || mo > 12 || d < 1 || d > daysInMonth(y, mo) || h > 23 || mi > 59 || s > 59) return null;
  let offsetSecs = 0;
  if (m[8] !== "Z" && m[8] !== "z") {
    const sign = m[8][0] === "+" ? 1 : -1;
    const oh = Number(m[8].slice(1, 3));
    const om = Number(m[8].slice(4, 6));
    if (oh > 23 || om > 59) return null;
    offsetSecs = sign * (oh * 3600 + om * 60);
  }
  const frac = m[7] !== undefined ? Number("0." + m[7]) : 0;
  return daysFromCivil(y, mo, d) * 86400 + h * 3600 + mi * 60 + s + frac - offsetSecs;
}

function validTag(tag: string): boolean {
  return tag.length > 0 && tag.length <= 128 && !tag.startsWith("-") && !tag.includes("..") && !/[\s#@:\\\x00-\x1f\x7f]/.test(tag);
}

function parseOutwardWord(raw: string): OutwardEntry {
  const colon = raw.indexOf(":");
  if (colon < 0) {
    if (raw.includes("#") || raw.includes("@") || !SLUG_EXACT.test(raw)) {
      return { kind: "invalid", raw, slugLow: null, act: null, tag: null, commit: null, sums: null, untilRaw: null, untilEpoch: null, error: "not a bare owner/repo slug" };
    }
    return { kind: "legacy", raw, slugLow: raw.toLowerCase(), act: "push", tag: null, commit: null, sums: null, untilRaw: null, untilEpoch: null, error: null };
  }
  const actStr = raw.slice(0, colon);
  const rest = raw.slice(colon + 1);
  if (actStr !== "push" && actStr !== "release" && actStr !== "public") {
    return { kind: "invalid", raw, slugLow: null, act: null, tag: null, commit: null, sums: null, untilRaw: null, untilEpoch: null, error: "unknown outward act " + actStr };
  }
  const act: OutwardAct = actStr;
  const at = rest.indexOf("@");
  const headTag = at < 0 ? rest : rest.slice(0, at);
  const untilRaw = at < 0 ? null : rest.slice(at + 1);
  const hash = headTag.indexOf("#");
  const slugPart = hash < 0 ? headTag : headTag.slice(0, hash);
  const afterHash = hash < 0 ? null : headTag.slice(hash + 1);
  const slugLow = SLUG_EXACT.test(slugPart) ? slugPart.toLowerCase() : null;
  if (slugLow === null) {
    return { kind: "act", raw, slugLow: null, act, tag: afterHash, commit: null, sums: null, untilRaw, untilEpoch: null, error: "repository is not owner/repo" };
  }
  if (act === "push") {
    if (afterHash !== null) {
      return { kind: "act", raw, slugLow, act, tag: afterHash, commit: null, sums: null, untilRaw, untilEpoch: null, error: "push entry takes no #tag" };
    }
    if (untilRaw === null) {
      return { kind: "act", raw, slugLow, act, tag: null, commit: null, sums: null, untilRaw: null, untilEpoch: null, error: null };
    }
    const untilEpoch = parseRfc3339WithOffset(untilRaw);
    if (untilEpoch === null) {
      return { kind: "act", raw, slugLow, act, tag: null, commit: null, sums: null, untilRaw, untilEpoch: null, error: "unreadable or offsetless RFC3339 end " + untilRaw };
    }
    return { kind: "act", raw, slugLow, act, tag: null, commit: null, sums: null, untilRaw, untilEpoch, error: null };
  }
  if (act === "public") {
    if (afterHash !== null) {
      return { kind: "act", raw, slugLow, act, tag: afterHash, commit: null, sums: null, untilRaw, untilEpoch: null, error: "public entry takes no #tag" };
    }
    if (untilRaw === null) {
      return { kind: "act", raw, slugLow, act, tag: null, commit: null, sums: null, untilRaw: null, untilEpoch: null, error: "missing mandatory @RFC3339 end with offset" };
    }
    const untilEpoch = parseRfc3339WithOffset(untilRaw);
    if (untilEpoch === null) {
      return { kind: "act", raw, slugLow, act, tag: null, commit: null, sums: null, untilRaw, untilEpoch: null, error: "unreadable or offsetless RFC3339 end " + untilRaw };
    }
    return { kind: "act", raw, slugLow, act, tag: null, commit: null, sums: null, untilRaw, untilEpoch, error: null };
  }
  // release:owner/repo#TAG:commit=<40-hex>:sums=<64-hex>@<RFC3339>
  if (afterHash === null) {
    return { kind: "act", raw, slugLow, act, tag: null, commit: null, sums: null, untilRaw, untilEpoch: null, error: "missing mandatory #TAG:commit=<40-hex>:sums=<64-hex>" };
  }
  const parts = afterHash.split(":");
  const tagPart = parts[0] ?? "";
  if (parts.length !== 3) {
    return { kind: "act", raw, slugLow, act, tag: tagPart || null, commit: null, sums: null, untilRaw, untilEpoch: null, error: "must carry #TAG:commit=<40-hex>:sums=<64-hex>@<RFC3339>" };
  }
  if (!validTag(tagPart)) {
    return { kind: "act", raw, slugLow, act, tag: tagPart || null, commit: null, sums: null, untilRaw, untilEpoch: null, error: "invalid release #TAG" };
  }
  if (!parts[1].startsWith("commit=")) {
    return { kind: "act", raw, slugLow, act, tag: tagPart, commit: null, sums: null, untilRaw, untilEpoch: null, error: "missing mandatory :commit=<40-hex>" };
  }
  const commit = parts[1].slice("commit=".length);
  if (!HEX40.test(commit)) {
    return { kind: "act", raw, slugLow, act, tag: tagPart, commit: null, sums: null, untilRaw, untilEpoch: null, error: "commit must be 40 lowercase hex chars" };
  }
  if (!parts[2].startsWith("sums=")) {
    return { kind: "act", raw, slugLow, act, tag: tagPart, commit, sums: null, untilRaw, untilEpoch: null, error: "missing mandatory :sums=<64-hex>" };
  }
  const sums = parts[2].slice("sums=".length);
  if (!HEX64.test(sums)) {
    return { kind: "act", raw, slugLow, act, tag: tagPart, commit, sums: null, untilRaw, untilEpoch: null, error: "sums must be 64 lowercase hex chars" };
  }
  if (untilRaw === null) {
    return { kind: "act", raw, slugLow, act, tag: tagPart, commit, sums, untilRaw: null, untilEpoch: null, error: "missing mandatory @RFC3339 end with offset" };
  }
  const untilEpoch = parseRfc3339WithOffset(untilRaw);
  if (untilEpoch === null) {
    return { kind: "act", raw, slugLow, act, tag: tagPart, commit, sums, untilRaw, untilEpoch: null, error: "unreadable or offsetless RFC3339 end " + untilRaw };
  }
  return { kind: "act", raw, slugLow, act, tag: tagPart, commit, sums, untilRaw, untilEpoch, error: null };
}

function parseRepoLiteral(raw: string): string | null {
  const fromUrl = _SLUG.exec(raw);
  if (fromUrl !== null) return fromUrl[1] + "/" + fromUrl[2];
  const stripped = raw.replace(/^github\.com\//i, "");
  const m = SLUG_EXACT.exec(stripped);
  if (m !== null) return m[1] + "/" + m[2];
  return null;
}

function hasLongHelp(args: readonly ShellWord[]): boolean {
  for (const w of args) {
    if (!w.dynamic && w.text === "--") break;
    if (!w.dynamic && w.text === "--help") return true;
  }
  return false;
}

function hasReleaseHelp(args: readonly ShellWord[]): boolean {
  for (const w of args) {
    if (!w.dynamic && w.text === "--") break;
    if (!w.dynamic && (w.text === "--help" || w.text === "-h")) return true;
  }
  return false;
}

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
function publicSays(what: string, detail?: string | null, ownerLine?: string): Verdict {
  const mid = detail ? " " + detail + "." : "";
  if (ownerLine !== undefined) {
    return {
      kind: "refuse",
      reason: "this command " + what + "." + mid +
        " A public push, release or visibility change needs an owner ruling on judge.outward_allowed, or ask the owner to run: " + ownerLine,
    };
  }
  return {
    kind: "refuse",
    reason: "this command " + what + "." + mid +
      " A public push, release or repository needs the owner's go; if he gave it, name that " +
      "in the row and add the repository to the setting judge.outward_allowed.",
  };
}

/* * What is read before the owner is asked for a repository that the world may read. The form was run: a name added in
 * one commit and taken out in the next ends it in 1, and a host without its list of names ends it in 2. */
const WHOLE_HISTORY = " Before you ask, read the whole history as the world will, once for each branch and tag: " +
  "`checks --pushed --root CHECKOUT --settings CHECKS_SETTINGS_JSON --tip FULL_SHA` (the running release's bin/checks and " +
  "checks/settings.json; no --remote, --url or --old). It is clean when it exits 0 AND no line says UNKNOWN. It reads " +
  "files, commit and tag messages, and the names and addresses of who made each; not the names of branches: read those yourself.";

const PUSH_CARD_ADVICE = " On a publish card for judge.outward_allowed, offer the standing form (OWNER/REPO, so later updates go out by themselves) as the first choice and the dated form (push:OWNER/REPO@<RFC3339>) second.";

/** The grant that clears making a repository public: a push grant does not (checkOutwardGrant), so a card with that alone asks the owner twice. */
const PUBLIC_CARD_ADVICE = " On his card this act needs public:OWNER/REPO@<RFC3339>; OWNER/REPO does not clear it, it clears the pushes after it: ask for both at once, and later updates go out by themselves.";

/** [`publicSays`] of a command that would let the world read a repository. */
function visibilitySays(what: string, detail: string | null | undefined, ownerLine: string): Verdict {
  return adding(publicSays(what, detail, ownerLine), PUBLIC_CARD_ADVICE + WHOLE_HISTORY);
}

/** A refusal with `more` said after it. */
function adding(said: Verdict, more: string): Verdict {
  return said.kind === "refuse" ? { ...said, reason: said.reason + more } : said;
}

/** The refusal of a push whose target cannot be told: its reason says what is unknown and names the next step. */
function untold(reason: string): Verdict {
  return { kind: "refuse", reason };
}

function unknownRemote(name: string): Verdict {
  return {
    kind: "refuse",
    name: "no-such-remote",
    reason: "no such remote: this repository has no remote named `" + name + "`, so there is nowhere to push and git would fail. " +
      "This is not about a public push. If `git remote` prints nothing, the repository is local only: a commit on the branch is " +
      "already where every worktree of it reads, so skip the push. Else push to a remote it lists. " +
      "Add the remote in its own command first, then push: the push is judged by the address the remote has then.",
  };
}

/** The one narrow plain git shape that passes when a repository has no remote at all (`git add && git commit -m ... && git push ...`). */
const PLAIN_REMOTELESS_VERBS: ReadonlySet<string> = new Set(["add", "commit", "status", "push"]);

/** The `git push` options that take no word after them and name no program: past any other, the reader may take an option's
 *  value for the remote, and the address behind it goes unseen. */
const PLAIN_PUSH_OPTION = /^(?:--|-[ufqvnd46]+|--(?:set-upstream|force|force-with-lease(?:=.*)?|force-if-includes|quiet|verbose|dry-run|tags|follow-tags|all|branches|delete|prune|atomic|porcelain|progress|no-progress|verify|no-verify|thin|no-thin))$/;

/** Whether `git commit`'s own flags carry a literal `-m`/`--message` and never launch an editor or interactive prompt. */
function plainCommitArgs(args: readonly ShellReadWord[]): boolean {
  let hasMessage = false;
  for (let i = 0; i < args.length; i += 1) {
    const t = args[i].text;
    if (t === "--") break;
    if (t === "-m" || t === "--message") {
      if (i + 1 >= args.length) return false;
      hasMessage = true;
      i += 1;
      continue;
    }
    if (t.startsWith("--message=")) {
      hasMessage = true;
      continue;
    }
    if (t.startsWith("--")) {
      const name = t.split("=")[0];
      if (["--edit", "--reedit-message", "--interactive", "--patch", "--reuse-message", "--file", "--template"].includes(name)) return false;
      continue;
    }
    if (t.startsWith("-") && t.length > 1) {
      const body = t.slice(1);
      for (let k = 0; k < body.length; k += 1) {
        const ch = body[k];
        if (ch === "m") {
          hasMessage = true;
          if (k + 1 === body.length) {
            if (i + 1 >= args.length) return false;
            i += 1;
          }
          break;
        }
        if ("ecpiCFt".includes(ch)) return false;
      }
    }
  }
  return hasMessage;
}

/** Whether the whole command is only plain `git add`/`commit -m`/`status`/`push` with no wrappers, env assigns,
 *  redirects, pre-verb flags, scripts, loops, or dynamic words: nothing in it can move cwd, add a remote, or run
 *  another program. */
function addsNoRemote(shell: ShellRead, again: boolean): boolean {
  if (shell.unread !== null || shell.cwd_unsettled || shell.moved_unseen === true || again ||
      shell.scripts.length > 0 || shell.loops > 0 || shell.loop_bodies.length > 0 ||
      shell.assigned.length > 0 || Object.keys(shell.bound).length > 0 || shell.commands.length === 0) {
    return false;
  }
  let hasPush = false;
  for (const c of shell.commands) {
    if (c.origin !== "top" || c.cwd_unsettled || c.wrapped.length > 0 ||
        Object.keys(c.assigns).length > 0 || c.redirects.length > 0 ||
        c.stdin_body !== null || c.piped_from !== null) {
      return false;
    }
    if (c.program !== "git" || c.words.length < 2 || c.words[0].text !== "git") return false;
    if (c.words.some((w: ShellReadWord) => w.dynamic)) return false;
    const verb = c.args[0].text;
    if (!PLAIN_REMOTELESS_VERBS.has(verb)) return false;
    if (verb === "commit" && !plainCommitArgs(c.args.slice(1))) return false;
    if (verb === "add" && c.args.slice(1).some((w: ShellReadWord) => /^-[A-Za-z]*[ipe]|^--(interactive|patch|edit)(=|$)/.test(w.text))) return false;
    if (verb === "push") {
      if (c.args.slice(1).some((w: ShellReadWord) => w.text.startsWith("-") && !PLAIN_PUSH_OPTION.test(w.text))) return false;
      hasPush = true;
    }
  }
  return hasPush;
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
  isPushAllowed: (slugLow: string) => boolean,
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
        if (isPushAllowed(slugLow)) {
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

function escapeRegExp(s: string): string {
  return s.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
}

/** Raw-text check used only when `shell.parse().unread !== null` (same pattern as `force_push.ts`). */
function couldBePushOrForge(command: string | null, forge: readonly string[]): boolean {
  if (command === null) return false;
  if (/\bpush\b/i.test(command)) return true;
  for (const cli of forge) {
    if (cli !== "" && new RegExp("(?<![\\w-])" + escapeRegExp(cli) + "(?![\\w-])", "u").test(command)) return true;
  }
  return false;
}

function isTextOnlySink(c: ShellCommand): boolean {
  if (c.args.length === 0 || c.args[0].dynamic) return false;
  if (c.program === "fab") return c.args[0].text === "task";
  if (c.program === "fleet") return c.args[0].text === "chat" || c.args[0].text === "dm";
  return false;
}

/** True when `shell.unread === "heredoc"` came solely from an unclosed here-document fed into a known non-pushing text
 *  command (`fab task`, `fleet chat`, `fleet dm`) with no other non-benign commands and no command substitution inside
 *  an unquoted heredoc body: that body is text, not a command. */
function isNonPushingHeredocText(shell: ShellRead): boolean {
  if (shell.unread !== "heredoc" || shell.scripts.length > 0 || shell.commands.length === 0) return false;
  let hasSink = false;
  let hasBody = false;
  const isCatToSink = (c: ShellCommand, idx: number): boolean =>
    c.program === "cat" &&
    c.redirects.every(([op, to]: readonly [string, ShellReadWord]) => op === "<" || (!to.dynamic && to.text === "/dev/null")) &&
    shell.commands.some((dst: ShellCommand) => dst.piped_from === idx && isTextOnlySink(dst));
  for (let i = 0; i < shell.commands.length; i += 1) {
    const c = shell.commands[i];
    if (c.origin !== "top" || c.program === "" || c.words.length === 0 || c.words[0].dynamic) return false;
    const sink = isTextOnlySink(c);
    const catToSink = !sink && isCatToSink(c, i);
    const benignPipe = c.stdin_body === null && (c.program === "cd" || c.program === "head" || c.program === "tail");
    if (!sink && !catToSink && !benignPipe) return false;
    if (sink) hasSink = true;
    if (c.stdin_body !== null) {
      if (!sink && !catToSink) return false;
      const [body, literal] = c.stdin_body;
      if (!literal && (body.includes("$(") || body.includes("`"))) return false;
      hasBody = true;
    }
  }
  return hasSink && hasBody;
}

function unreadDetail(shell: ShellRead): string {
  const why = shell.unread ?? "";
  const line = typeof shell.unread_line === "number" ? ", line " + shell.unread_line : "";
  const col = (why === "quote" || why === "backtick") && typeof shell.unread_col === "number" ? ", column " + shell.unread_col : "";
  return why + line + col;
}

/** A forge CLI's args with its verb and subverb first: `gh -R owner/repo release create` is `gh release create -R owner/repo` to gh. */
function verbFirst(args: readonly ShellReadWord[]): readonly ShellReadWord[] {
  const verbs: ShellReadWord[] = [];
  const lead: ShellReadWord[] = [];
  let i = 0;
  while (i < args.length && verbs.length < 2 && verbs[0]?.text !== "api") {
    const w = args[i];
    i += 1;
    if (!w.text.startsWith("-")) verbs.push(w);
    else {
      lead.push(w);
      if ((w.text === "-R" || w.text === "--repo") && i < args.length) {
        lead.push(args[i]);
        i += 1;
      }
    }
  }
  return [...verbs, ...lead, ...args.slice(i)];
}

/** Git's verb, past its own options (synced with `facts/git.rs` `find_git_verb`; dynamic pre-verb words fail closed). */
function gitVerb(args: readonly ShellWord[]): string | null {
  for (let i = 0; i < args.length; i += 1) {
    const w = args[i];
    if (w.dynamic) return null;
    const t = w.text;
    if (["-C", "-c", "--git-dir", "--work-tree", "--namespace", "--super-prefix", "--config-env", "--attr-source"].includes(t)) {
      if (i + 1 >= args.length) return null;
      i += 1;
    } else if (!t.startsWith("-")) return t;
  }
  return null;
}

/** Whether nothing else in this command can write a file or move a tag. The rule reads sums and tags before the command
 * runs, so after `cp`, a build or `git tag` in the same text it would have read what was there before. */
function nothingElseWrites(shell: ShellRead): boolean {
  return shell.unread === null && shell.scripts.length === 0 && shell.commands.every((c) => {
    const [verb, sub] = verbFirst(c.args);
    const own = (c.program === "gh" && verb?.text === "release" && ["create", "new", "upload", "edit", "view"].includes(sub?.text ?? "")) ||
      (c.program === "git" && gitVerb(c.args) === "push");
    return (own || ["cd", "echo", "printf", "true", ":"].includes(c.program)) &&
      c.redirects.every(([op, to]) => op === "<" || (!to.dynamic && to.text === "/dev/null"));
  });
}

/** GraphQL mutations allowed through raw `gh api graphql` (matching the REST allowlist: comments, reactions, labels, issues, open-a-PR). */
const GRAPHQL_ALLOWED_MUTATIONS: ReadonlySet<string> = new Set([
  "addComment",
  "updateIssueComment",
  "deleteIssueComment",
  "addPullRequestReviewComment",
  "updatePullRequestReviewComment",
  "deletePullRequestReviewComment",
  "addPullRequestReviewThread",
  "addPullRequestReviewThreadReply",
  "addPullRequestReview",
  "updatePullRequestReview",
  "submitPullRequestReview",
  "addReaction",
  "removeReaction",
  "addLabelsToLabelable",
  "removeLabelsFromLabelable",
  "clearLabelsFromLabelable",
  "createLabel",
  "updateLabel",
  "deleteLabel",
  "createIssue",
  "updateIssue",
  "closeIssue",
  "reopenIssue",
  "createPullRequest",
]);

type GqlTokenKind = "name" | "string" | "number" | "punct";

interface GqlToken {
  readonly kind: GqlTokenKind;
  readonly text: string;
}

type GqlSelection =
  | { readonly kind: "field"; readonly name: string }
  | { readonly kind: "inline"; readonly selections: readonly GqlSelection[] }
  | { readonly kind: "spread"; readonly name: string };

type GqlVal = { readonly kind: "enum"; readonly text: string } | { readonly kind: "other" };

interface GqlInspectResult {
  readonly ok: boolean;
  readonly unsafeVisibility: boolean;
  readonly disallowedMutation: string | null;
  readonly error: string | null;
}

/** Lex a GraphQL executable document into tokens, or null on syntax error / unterminated literal. */
function tokenizeGraphql(src: string): readonly GqlToken[] | null {
  const tokens: GqlToken[] = [];
  const len = src.length;
  let i = 0;
  while (i < len) {
    const ch = src[i];
    if (ch === " " || ch === "\t" || ch === "\r" || ch === "\n" || ch === "," || ch === "\ufeff") {
      i += 1;
      continue;
    }
    if (ch === "#") {
      while (i < len && src[i] !== "\n" && src[i] !== "\r") i += 1;
      continue;
    }
    if (ch === "." && src.slice(i, i + 3) === "...") {
      tokens.push({ kind: "punct", text: "..." });
      i += 3;
      continue;
    }
    if ("{}()[]:=@$!".includes(ch)) {
      tokens.push({ kind: "punct", text: ch });
      i += 1;
      continue;
    }
    if (ch === '"') {
      if (src.slice(i, i + 3) === '"""') {
        i += 3;
        let closed = false;
        while (i < len) {
          if (src[i] === "\\" && src.slice(i + 1, i + 4) === '"""') {
            i += 4;
            continue;
          }
          if (src.slice(i, i + 3) === '"""') {
            i += 3;
            closed = true;
            break;
          }
          i += 1;
        }
        if (!closed) return null;
        tokens.push({ kind: "string", text: "" });
        continue;
      }
      i += 1;
      let closed = false;
      while (i < len) {
        const c = src[i];
        if (c === "\n" || c === "\r") return null;
        if (c === "\\") {
          if (i + 1 >= len) return null;
          i += 2;
          continue;
        }
        if (c === '"') {
          i += 1;
          closed = true;
          break;
        }
        i += 1;
      }
      if (!closed) return null;
      tokens.push({ kind: "string", text: "" });
      continue;
    }
    if (/[A-Za-z_]/.test(ch)) {
      const start = i;
      i += 1;
      while (i < len && /[A-Za-z0-9_]/.test(src[i])) i += 1;
      tokens.push({ kind: "name", text: src.slice(start, i) });
      continue;
    }
    if (ch === "-" || /[0-9]/.test(ch)) {
      const numMatch = /^-?(?:0|[1-9][0-9]*)(?:\.[0-9]+)?(?:[eE][+-]?[0-9]+)?/.exec(src.slice(i));
      if (numMatch === null) return null;
      tokens.push({ kind: "number", text: numMatch[0] });
      i += numMatch[0].length;
      continue;
    }
    return null;
  }
  return tokens;
}

/** Parse a GraphQL executable document to check visibility arguments and enforce the mutation allowlist. */
function inspectGraphqlDocument(src: string): GqlInspectResult {
  const tokens = tokenizeGraphql(src);
  if (tokens === null || tokens.length === 0) {
    return { ok: false, unsafeVisibility: false, disallowedMutation: null, error: "GraphQL query could not be tokenized" };
  }
  let pos = 0;
  let unsafeVisibility = false;
  let sawSubscription = false;
  const fragments: { [name: string]: readonly GqlSelection[] } = {};
  const mutationRoots: (readonly GqlSelection[])[] = [];

  const peek = (): GqlToken | undefined => tokens[pos];
  const isPunct = (p: string): boolean => {
    const t = tokens[pos];
    return t !== undefined && t.kind === "punct" && t.text === p;
  };
  const eatPunct = (p: string): boolean => {
    if (!isPunct(p)) return false;
    pos += 1;
    return true;
  };
  const eatName = (): string | null => {
    const t = tokens[pos];
    if (t === undefined || t.kind !== "name") return null;
    pos += 1;
    return t.text;
  };

  const isSafeVis = (v: GqlVal): boolean => v.kind === "enum" && (v.text === "PRIVATE" || v.text === "INTERNAL");

  const parseValue = (depth: number): GqlVal | null => {
    if (depth > 64) return null;
    if (eatPunct("$")) {
      return eatName() === null ? null : { kind: "other" };
    }
    const t = peek();
    if (t === undefined) return null;
    if (t.kind === "number" || t.kind === "string") {
      pos += 1;
      return { kind: "other" };
    }
    if (t.kind === "name") {
      pos += 1;
      if (t.text === "true" || t.text === "false" || t.text === "null") return { kind: "other" };
      return { kind: "enum", text: t.text };
    }
    if (eatPunct("[")) {
      while (!isPunct("]")) {
        if (parseValue(depth + 1) === null) return null;
      }
      return eatPunct("]") ? { kind: "other" } : null;
    }
    if (eatPunct("{")) {
      while (!isPunct("}")) {
        const key = eatName();
        if (key === null || !eatPunct(":")) return null;
        const val = parseValue(depth + 1);
        if (val === null) return null;
        if (key.toLowerCase() === "visibility" && !isSafeVis(val)) unsafeVisibility = true;
      }
      return eatPunct("}") ? { kind: "other" } : null;
    }
    return null;
  };

  const parseArguments = (depth: number): boolean => {
    if (!eatPunct("(")) return false;
    if (isPunct(")")) return false;
    while (!isPunct(")")) {
      const argName = eatName();
      if (argName === null || !eatPunct(":")) return false;
      const val = parseValue(depth + 1);
      if (val === null) return false;
      if (argName.toLowerCase() === "visibility" && !isSafeVis(val)) unsafeVisibility = true;
    }
    return eatPunct(")");
  };

  const parseDirectives = (depth: number): boolean => {
    while (eatPunct("@")) {
      if (eatName() === null) return false;
      if (isPunct("(") && !parseArguments(depth + 1)) return false;
    }
    return true;
  };

  const parseType = (depth: number): boolean => {
    if (depth > 64) return false;
    if (eatPunct("[")) {
      if (!parseType(depth + 1) || !eatPunct("]")) return false;
    } else if (eatName() === null) {
      return false;
    }
    eatPunct("!");
    return true;
  };

  const parseVariableDefinitions = (depth: number): boolean => {
    if (!eatPunct("(")) return false;
    if (isPunct(")")) return false;
    while (!isPunct(")")) {
      if (!eatPunct("$") || eatName() === null || !eatPunct(":") || !parseType(depth + 1)) return false;
      if (eatPunct("=") && parseValue(depth + 1) === null) return false;
      if (!parseDirectives(depth + 1)) return false;
    }
    return eatPunct(")");
  };

  const parseSelectionSet = (collect: boolean, depth: number): readonly GqlSelection[] | null => {
    if (depth > 64 || !eatPunct("{") || isPunct("}")) return null;
    const sels: GqlSelection[] = [];
    while (!isPunct("}")) {
      if (eatPunct("...")) {
        const next = peek();
        if (next !== undefined && next.kind === "name" && next.text !== "on") {
          const fragName = eatName();
          if (fragName === null || !parseDirectives(depth + 1)) return null;
          if (collect) sels.push({ kind: "spread", name: fragName });
          continue;
        }
        if (next !== undefined && next.kind === "name" && next.text === "on") {
          pos += 1;
          if (eatName() === null) return null;
        }
        if (!parseDirectives(depth + 1)) return null;
        const sub = parseSelectionSet(collect, depth + 1);
        if (sub === null) return null;
        if (collect) sels.push({ kind: "inline", selections: sub });
        continue;
      }
      const first = eatName();
      if (first === null) return null;
      let fieldName = first;
      if (eatPunct(":")) {
        const actual = eatName();
        if (actual === null) return null;
        fieldName = actual;
      }
      if (isPunct("(") && !parseArguments(depth + 1)) return null;
      if (!parseDirectives(depth + 1)) return null;
      if (isPunct("{") && parseSelectionSet(false, depth + 1) === null) return null;
      if (collect) sels.push({ kind: "field", name: fieldName });
    }
    return eatPunct("}") ? sels : null;
  };

  let parseOk = true;
  while (pos < tokens.length) {
    if (isPunct("{")) {
      if (parseSelectionSet(false, 0) === null) {
        parseOk = false;
        break;
      }
      continue;
    }
    const kw = eatName();
    if (kw === "query" || kw === "mutation" || kw === "subscription") {
      if (peek()?.kind === "name") pos += 1;
      if (isPunct("(") && !parseVariableDefinitions(0)) {
        parseOk = false;
        break;
      }
      if (!parseDirectives(0)) {
        parseOk = false;
        break;
      }
      const sels = parseSelectionSet(kw === "mutation", 0);
      if (sels === null) {
        parseOk = false;
        break;
      }
      if (kw === "mutation") mutationRoots.push(sels);
      if (kw === "subscription") sawSubscription = true;
      continue;
    }
    if (kw === "fragment") {
      const fragName = eatName();
      const onKw = eatName();
      const typeName = eatName();
      if (fragName === null || fragName === "on" || onKw !== "on" || typeName === null || fragName in fragments) {
        parseOk = false;
        break;
      }
      if (!parseDirectives(0)) {
        parseOk = false;
        break;
      }
      const sels = parseSelectionSet(true, 0);
      if (sels === null) {
        parseOk = false;
        break;
      }
      fragments[fragName] = sels;
      continue;
    }
    parseOk = false;
    break;
  }

  if (unsafeVisibility) {
    return { ok: false, unsafeVisibility: true, disallowedMutation: null, error: null };
  }
  if (!parseOk) {
    return { ok: false, unsafeVisibility: false, disallowedMutation: null, error: "GraphQL query could not be parsed" };
  }
  if (sawSubscription) {
    return { ok: false, unsafeVisibility: false, disallowedMutation: "subscription", error: null };
  }

  const checkMutationSelections = (sels: readonly GqlSelection[], visiting: Set<string>, depth: number): GqlInspectResult | null => {
    if (depth > 64) {
      return { ok: false, unsafeVisibility: false, disallowedMutation: null, error: "GraphQL mutation fragment nesting exceeded limit" };
    }
    for (const sel of sels) {
      if (sel.kind === "field") {
        if (!GRAPHQL_ALLOWED_MUTATIONS.has(sel.name)) {
          return { ok: false, unsafeVisibility: false, disallowedMutation: sel.name, error: null };
        }
      } else if (sel.kind === "inline") {
        const sub = checkMutationSelections(sel.selections, visiting, depth + 1);
        if (sub !== null) return sub;
      } else {
        const frag = fragments[sel.name];
        if (frag === undefined || visiting.has(sel.name)) {
          return { ok: false, unsafeVisibility: false, disallowedMutation: null, error: "GraphQL mutation references an unknown or cyclic fragment (" + sel.name + ")" };
        }
        visiting.add(sel.name);
        const sub = checkMutationSelections(frag, visiting, depth + 1);
        visiting.delete(sel.name);
        if (sub !== null) return sub;
      }
    }
    return null;
  };

  for (const root of mutationRoots) {
    const visiting: Set<string> = new Set();
    const bad = checkMutationSelections(root, visiting, 0);
    if (bad !== null) return bad;
  }
  return { ok: true, unsafeVisibility: false, disallowedMutation: null, error: null };
}


/** The flags whose value gh sends as the post's text, and the short flags of the same (`-b`/`-F` body, `-f`/`-F`/`-a` api field, `-t` title). */
const GH_BODY_FLAGS: ReadonlySet<string> = new Set(["--body", "--body-file", "--notes", "--notes-file", "--title", "--input", "--field", "--raw-field", "--finalize"]);
const GH_BODY_SHORT: { readonly [letter: string]: boolean } = { b: true, F: true, n: true, f: true, a: true, t: true };
/** Python's `str.splitlines()` boundaries, as seat_attribution.ts holds them. */
const PY_LINES = /\r\n|[\n\r\x0b\x0c\x1c\x1d\x1e\x85\u2028\u2029]/;
const PY_SPACE = /[\t-\r\x1c-\x1f \x85\xa0]|[\u2000-\u3000]/u;
/** A credit trailer key and a body footer that says the same without one (attribution.rs `CREDIT_KEYS`, `FOOTER_VERBS`). */
const CREDIT_KEYS: ReadonlySet<string> = new Set(["co-authored-by", "assisted-by", "generated-by", "generated-with", "written-by", "authored-by", "reviewed-by", "signed-off-by", "helped-by", "acked-by", "tested-by"]);
const FOOTER_VERBS: readonly string[] = ["generated with", "generated by", "generated-with", "generated-by", "written by", "co-authored with", "co-authored by", "co-authored-with", "co-authored-by", "coauthored with", "coauthored by", "coauthored-with", "coauthored-by", "authored with", "authored by", "authored-with", "authored-by"];
/** The attribution keys that are an AI disclosure whatever their value (attribution.rs `ATTRIBUTION_KEYS`). */
const ATTRIBUTION_KEYS: ReadonlySet<string> = new Set(["claude-session", "x-generated-by", "ai-generated-by"]);
const FLEET_TRAILER = /^[ \t]*fleet-[a-z][a-z-]*[ \t]*:/i;

function pyCasefold(text: string): string {
  return text.toLowerCase();
}

/** attribution.rs `names_a_model`: the owner's mark anywhere, a model word standing alone, or one joined to a version. */
function namesAModel(text: string, marks: readonly string[], models: readonly string[]): boolean {
  const low = pyCasefold(text);
  for (const mark of marks) if (mark !== "" && low.includes(mark)) return true;
  for (const word of models) {
    if (word === "") return true;
    let from = 0;
    for (;;) {
      const at = low.indexOf(word, from);
      if (at < 0) break;
      const left = at === 0 ? undefined : low[at - 1];
      const right = at + word.length >= low.length ? undefined : low[at + word.length];
      const leftOk = left === undefined || PY_SPACE.test(left) || "<([".includes(left);
      const rightOk = right === undefined || PY_SPACE.test(right) || ">)][(:,.-".includes(right) || (right >= "0" && right <= "9");
      if (leftOk && rightOk) return true;
      from = at + 1;
    }
  }
  return false;
}

/** attribution.rs `authoring_lines`: the first line that credits a model, or null. */
function authoringLine(text: string, marks: readonly string[], models: readonly string[]): string | null {
  for (const raw of text.split(PY_LINES)) {
    const first = raw.charAt(0);
    if (first !== "" && PY_SPACE.test(first)) continue;
    const line = raw.trim();
    for (const verb of FOOTER_VERBS) {
      if (line.slice(0, verb.length).toLowerCase() === verb && namesAModel(line.slice(verb.length), marks, models)) return line;
    }
    const at = line.indexOf(":");
    if (at < 0) continue;
    const key = line.slice(0, at).trim().toLowerCase().replace(/\s+/g, " ");
    if (ATTRIBUTION_KEYS.has(key)) return line;
    if (CREDIT_KEYS.has(key) && namesAModel(line.slice(at + 1), marks, models)) return line;
  }
  return null;
}

/** The text a forge command sends to GitHub: the value of a body flag, a file it names, or the JSON it posts. */
function ghOutText(args: readonly ShellReadWord[], isApi: boolean, cwd: string | null, cwdUnsettled: boolean, host: Host): string | null {
  let text: string | null = null;
  const take = (more: string): void => { text = text === null ? more : text + "\n" + more; };
  const takeJsonStrings = (node: unknown): void => {
    if (typeof node === "string") take(node);
    else if (Array.isArray(node)) { for (const item of node) takeJsonStrings(item); }
    else if (node !== null && typeof node === "object") {
      for (const val of Object.values(node as Record<string, unknown>)) takeJsonStrings(val);
    }
  };
  const file = (word: ShellReadWord, parseJson: boolean): void => {
    if (word.dynamic) return;
    const raw = word.text.startsWith("@") ? word.text.slice(1) : word.text;
    if (raw === "" || raw === "-") return;
    const abs = raw.startsWith("/") ? raw : cwd === null || cwdUnsettled ? null : cwd.replace(/\/+$/, "") + "/" + raw;
    if (abs === null) return;
    const read = host.fact("path.read", abs);
    if ("error" in read) return;
    take(read.text);
    if (parseJson) {
      try { takeJsonStrings(JSON.parse(read.text)); } catch { /* not JSON: raw text already taken */ }
    }
  };
  for (let i = 0; i < args.length; i += 1) {
    const w = args[i];
    const t = w.text;
    if (!w.dynamic && t === "--") break;
    let flag: string | null = null;
    let inline: string | null = null;
    if (t.startsWith("--")) {
      const eq = t.indexOf("=");
      if (w.dynamic && eq < 0) continue;
      flag = eq < 0 ? t : t.slice(0, eq);
      inline = eq < 0 ? null : t.slice(eq + 1);
      if (!GH_BODY_FLAGS.has(flag)) continue;
    } else if (t.length >= 2 && t[0] === "-" && t[1] !== "-" && GH_BODY_SHORT[t[1]]) {
      if (t[1] === "f" && !isApi) continue;
      if (w.dynamic && t.length === 2) continue;
      flag = t.slice(0, 2);
      inline = t.length === 2 ? null : (t[2] === "=" ? t.slice(3) : t.slice(2));
    } else continue;
    let value: ShellReadWord | null = null;
    if (inline !== null) value = { ...w, text: inline };
    else if (i + 1 < args.length) { i += 1; value = args[i]; }
    if (value === null) continue;
    const isField = flag === "--field" || flag === "--raw-field" || flag === "-f" || (isApi && flag === "-F");
    if (isField) {
      const eq = value.text.indexOf("=");
      const val = eq < 0 ? value.text : value.text.slice(eq + 1);
      if ((flag === "-F" || flag === "--field") && val.startsWith("@")) file({ ...value, text: val.slice(1) }, false);
      else take(val);
    } else if (flag === "--body-file" || flag === "--notes-file" || flag === "--input" || (flag === "-F" && !value.text.startsWith("-"))) {
      file(value, flag === "--input");
    } else {
      take(value.text);
    }
  }
  return text;
}

function signedPostSays(what: string, line: string): Verdict {
  return {
    kind: "refuse",
    reason: "this command " + what + " carries `" + line.slice(0, 120) + "`, and nothing is signed on GitHub: no model " +
      "credit, no AI disclosure and no Fleet-* trailer goes out on a post, PR, issue or comment. Take that line out and " +
      "leave no model footer in its place.",
  };
}

/** The repository whose request a forge command merges, "" for the one of its folder. Null: it merges none, or that cannot be
 * read. `named` is a GH_REPO before the command. */
function mergesIn(args: readonly ShellReadWord[], named: ShellWord | undefined): string | null {
  if (hasReleaseHelp(args)) return null;
  const texts = args.map((w) => w.text);
  const literal = (slug: string): string | null => SLUG_EXACT.test(slug) ? slug : null;
  if (texts[0] === "api") {
    const puts = texts.some((t, i) => /^(?:-i*X=?|--method=)PUT$/i.test(t) || (/^PUT$/i.test(t) && /^(?:-i*X|--method)$/.test(texts[i - 1] ?? "")));
    const path = texts.slice(1).map(normalizeApiPath).find((p) => /^repos\/[^/]+\/[^/]+\/pulls\/[^/]+\/merge$/i.test(p));
    if (!puts || path === undefined) return null;
    const slug = path.split("/").slice(1, 3).join("/");
    return slug === "{owner}/{repo}" || slug === ":owner/:repo" ? "" : literal(slug);
  }
  if (texts[0] !== "pr" || texts[1] !== "merge" || texts.includes("--disable-auto")) return null;
  let repo = named?.text ?? "";
  texts.forEach((t, i) => {
    if (t === "-R" || t === "--repo") repo = texts[i + 1] ?? "";
    else if (t.startsWith("--repo=")) repo = t.slice(7);
    else if (/^-R./.test(t)) repo = t.slice(2).replace(/^=/, "");
  });
  for (const t of texts) {
    const url = /^https?:\/\/[^/]+\/([^/]+\/[^/]+)\/pull\/\d+(?:[/?#]|$)/i.exec(t);
    if (url !== null) return literal(url[1]);
  }
  return repo === "" ? "" : literal(repo.replace(/\.git$/, "").split(/[/:]/).slice(-2).join("/"));
}

/** The refusal of a merge where people keep main. */
function keptMain(slug: string, ownerLine: string): Verdict {
  return {
    kind: "refuse",
    name: "kept-main",
    reason: "people keep main of " + (slug === "" ? "this repository" : slug) + " (its setting land.main is `keep`): a person merges there, and no agent. " +
      "Next: `fleet land enter` in the lane's folder hands the change over as a branch with a request; give the person its address. " +
      "A person who wants it merged now runs: " + ownerLine + ". Or their own message to you lifts this for that turn, once " +
      "`landing` stands in the setting hooks.owner_turn_pass_kinds, which only they set.",
  };
}

/** Normalize a raw `gh api` endpoint URL or path (strip host, `/api/v3/`, query/fragment, and `.`/`..` segments). */
function normalizeApiPath(raw: string): string {
  const stripped = raw.replace(/^https?:\/\/[^/]+\/(?:api\/v3\/)?/i, "").split(/[?#]/)[0];
  const segs: string[] = [];
  for (const rawSeg of stripped.split("/")) {
    const seg = rawSeg.replace(/%([0-9a-fA-F]{2})/g, (m: string, hex: string) => {
      const code = parseInt(hex, 16);
      const isSafeAscii = (code >= 0x30 && code <= 0x39) || (code >= 0x41 && code <= 0x5a) ||
        (code >= 0x61 && code <= 0x7a) || code === 0x2d || code === 0x2e || code === 0x5f;
      return isSafeAscii ? String.fromCharCode(code) : m;
    });
    if (seg === "" || seg === ".") continue;
    if (seg === "..") {
      if (segs.length > 0) segs.pop();
    } else {
      segs.push(seg);
    }
  }
  return segs.join("/");
}

/** The only raw `gh api` write subpaths under `repos/<owner>/<repo>/` allowed on public or unknown repositories. */
function isPublicGhApiWriteAllowed(subpath: string, effMethod: string, methodDynamic: boolean): boolean {
  if (/^issues(?:\/|$)/i.test(subpath)) return true;
  if (/^comments(?:\/|$)/i.test(subpath)) return true;
  if (/^commits\/[^/]+\/comments$/i.test(subpath)) return true;
  if (/^pulls\/comments(?:\/|$)/i.test(subpath)) return true;
  if (/^pulls\/\d+\/comments(?:\/|$)/i.test(subpath)) return true;
  if (/^reactions(?:\/|$)/i.test(subpath)) return true;
  if (/^labels(?:\/|$)/i.test(subpath)) return true;
  if (/^pulls$/i.test(subpath) && !methodDynamic && effMethod === "POST") return true;
  return false;
}

/** Whether a dynamic `-f`/`-F` field could supply or alter the GraphQL `query` text. */
function isDynamicGraphqlQuery(prefix: string | null, split: boolean): boolean {
  if (split || prefix === null) return true;
  const eq = prefix.indexOf("=");
  if (eq < 0) return true;
  return prefix.slice(0, eq).toLowerCase() === "query";
}

/** Whether a dynamic `-f`/`-F` field could set or alter repository `private` or `visibility`. */
function isDynamicVisibilityField(prefix: string | null, split: boolean): boolean {
  if (split || prefix === null) return true;
  const eq = prefix.indexOf("=");
  if (eq < 0) return true;
  const key = prefix.slice(0, eq).toLowerCase();
  return key === "visibility" || key === "private" || key.startsWith("visibility[") || key.startsWith("private[");
}

/** Check raw `gh api` writes against the REST/GraphQL allowlists, default-public repo create, visibility variables, and dynamic targets. */
function judgeForgeApi(
  command: ShellCommand,
  ownerLine: string,
  publicKnown: () => PublicKnown,
  remoteSlugs: (at: string) => { readonly [remote: string]: string } | null,
): Verdict | null {
  const args = command.args.slice(1);
  if (hasLongHelp(args)) return null;
  const longValued = ["--method", "--raw-field", "--field", "--header", "--hostname", "--input", "--jq", "--template", "--cache", "--preview", "--repo"];
  let method: string | null = null;
  let methodDynamic = false;
  let hasField = false;
  let hasInput = false;
  let explicitTypedPrivate = false;
  let explicitOrgVisibility = false;
  let setsPublic = false;
  let visibilityFieldDynamic = false;
  let unknownDynamicArg = false;
  const graphqlQueries: string[] = [];
  let graphqlBodyUnread = false;
  let endpoint: ShellReadWord | null = null;
  let afterEnd = false;
  for (let i = 0; i < args.length; i += 1) {
    const w = args[i];
    const t = w.text;
    if (!afterEnd && !w.dynamic && t === "--") {
      afterEnd = true;
      continue;
    }
    if (!afterEnd && !w.dynamic && t.startsWith("-")) {
      let normFlag = t;
      let val: ShellReadWord | null = null;
      if (t.startsWith("--")) {
        const eq = t.indexOf("=");
        normFlag = eq < 0 ? t : t.slice(0, eq);
        if (eq >= 0) {
          val = { ...w, text: t.slice(eq + 1), literal_prefix: null };
        } else if (longValued.includes(normFlag)) {
          val = i + 1 < args.length ? args[i += 1] : { text: "", dynamic: true, glob: false, literal_prefix: null, split: false };
        }
      } else {
        const short = /^-i*([XfFHqtpR])(?:=([\s\S]*)|([\s\S]+))?$/.exec(t);
        if (short !== null) {
          normFlag = "-" + short[1];
          const inline = short[2] ?? short[3];
          if (inline !== undefined) {
            val = { ...w, text: inline, literal_prefix: null };
          } else {
            val = i + 1 < args.length ? args[i += 1] : { text: "", dynamic: true, glob: false, literal_prefix: null, split: false };
          }
        }
      }
      if (normFlag === "-X" || normFlag === "--method") {
        if (val === null || val.dynamic) methodDynamic = true;
        else method = val.text.toUpperCase();
      } else if (normFlag === "--input") {
        hasInput = true;
      } else if (normFlag === "-f" || normFlag === "--raw-field" || normFlag === "-F" || normFlag === "--field") {
        hasField = true;
        const isTyped = normFlag === "-F" || normFlag === "--field";
        if (val === null || val.dynamic) {
          if (val === null || isDynamicGraphqlQuery(val.literal_prefix, val.split)) graphqlBodyUnread = true;
          if (val === null || isDynamicVisibilityField(val.literal_prefix, val.split)) visibilityFieldDynamic = true;
        } else {
          const eq = val.text.indexOf("=");
          const fKey = eq < 0 ? "" : val.text.slice(0, eq).toLowerCase();
          const fVal = eq < 0 ? "" : val.text.slice(eq + 1);
          if (fKey === "private") {
            if (isTyped && val.text === "private=true") explicitTypedPrivate = true;
            else setsPublic = true;
          } else if (fKey === "visibility") {
            if (val.text === "visibility=private" || val.text === "visibility=internal") explicitOrgVisibility = true;
            else setsPublic = true;
          } else if (fKey.startsWith("private[") || fKey.startsWith("visibility[")) {
            setsPublic = true;
          }
          if (fKey === "query") {
            if (isTyped && fVal.startsWith("@")) graphqlBodyUnread = true;
            else graphqlQueries.push(fVal);
          }
        }
      }
      continue;
    }
    if (!afterEnd && w.dynamic) {
      if (/^(--method|-i*[XfF]|--field|--raw-field|--input)/.test(t)) {
        if (t.startsWith("--method") || /^-i*X/.test(t)) methodDynamic = true;
        else if (t.startsWith("--input")) hasInput = true;
        else {
          hasField = true;
          const strippedPrefix = w.literal_prefix === null ? null : w.literal_prefix.replace(/^(?:--(?:raw-)?field=?|-i*[fF]=?)/, "");
          if (isDynamicGraphqlQuery(strippedPrefix, w.split)) graphqlBodyUnread = true;
          if (isDynamicVisibilityField(strippedPrefix, w.split)) visibilityFieldDynamic = true;
        }
        continue;
      }
      if (endpoint !== null) {
        unknownDynamicArg = true;
        continue;
      }
    }
    if (endpoint === null) endpoint = w;
  }
  if (endpoint === null) return null;
  const effMethod = method ?? ((hasField || hasInput) ? "POST" : "GET");
  const isWrite = methodDynamic || (effMethod !== "GET" && effMethod !== "HEAD");
  if (!isWrite) return null;
  if (endpoint.dynamic) {
    return {
      kind: "cannot_decide",
      why: "public_push: gh api write target the shell has yet to settle (" + endpoint.text + "); pass a literal endpoint path",
    };
  }
  const cleanPath = normalizeApiPath(endpoint.text);
  if (/^(?:api\/)?graphql$/i.test(cleanPath)) {
    if (hasInput || graphqlBodyUnread || unknownDynamicArg || graphqlQueries.length === 0) {
      return publicSays(
        "sends an unreadable body to raw gh api graphql",
        "the GraphQL query body comes from a file, stdin, or shell expansion and cannot be inspected; write the query inline with `-f query='...'`",
        ownerLine,
      );
    }
    for (const q of graphqlQueries) {
      const inspected = inspectGraphqlDocument(q);
      if (inspected.unsafeVisibility) {
        return visibilitySays(
          "sets or queries repository visibility through raw gh api graphql without literal PRIVATE or INTERNAL",
          "GraphQL visibility arguments must be literal PRIVATE or INTERNAL (variables like $v and PUBLIC stay refused); use the typed gh repo edit/create command with an owner ruling",
          ownerLine,
        );
      }
      if (inspected.disallowedMutation !== null) {
        return publicSays(
          "runs non-allowlisted mutation `" + inspected.disallowedMutation + "` through raw gh api graphql",
          "raw gh api graphql mutations pass only for comments, reactions, labels, issues, and opening a pull request; use git push or a typed gh command with an owner ruling",
          ownerLine,
        );
      }
      if (!inspected.ok) {
        return publicSays(
          "sends an unreadable GraphQL query to raw gh api graphql",
          (inspected.error ?? "the GraphQL query could not be parsed") + "; write a valid inline query with `-f query='...'`",
          ownerLine,
        );
      }
    }
    return null;
  }
  if (/^gists(?:\/|$)/i.test(cleanPath)) {
    return publicSays(
      "writes to gists through raw gh api (" + cleanPath + ")",
      "raw gh api gist writes can publish private content publicly and stay refused; ask the owner or use a typed command with an owner ruling",
      ownerLine,
    );
  }
  if (/^repos\/[^/]+\/[^/]+\/pages(?:\/|$)/i.test(cleanPath) && (methodDynamic || effMethod === "POST" || effMethod === "PUT" || effMethod === "PATCH")) {
    return publicSays(
      "publishes or updates GitHub Pages through raw gh api (" + cleanPath + ")",
      "GitHub Pages can expose private repository content publicly and stays refused; ask the owner to configure Pages directly",
      ownerLine,
    );
  }
  if (/^repos\/[^/]+\/[^/]+\/releases(?:\/|$)/i.test(cleanPath)) {
    return publicSays("writes to releases through raw gh api (" + cleanPath + ")", "raw gh api release writes stay refused; use the typed gh release command with an owner ruling", ownerLine);
  }
  if (/^(?:user\/repos|repos\/[^/]+\/[^/]+\/generate)$/i.test(cleanPath)) {
    if (!explicitTypedPrivate || setsPublic || hasInput || visibilityFieldDynamic || unknownDynamicArg) {
      return visibilitySays(
        "creates a repository through raw gh api (" + cleanPath + ") without explicit typed `-F private=true`",
        "GitHub defaults new repositories to public and this endpoint only honors boolean `private`; pass literal `-F private=true` (not `-f private=true` or `visibility=private`), or use `gh repo create` with an owner ruling",
        ownerLine,
      );
    }
    return null;
  }
  if (/^orgs\/[^/]+\/repos$/i.test(cleanPath)) {
    if ((!explicitTypedPrivate && !explicitOrgVisibility) || setsPublic || hasInput || visibilityFieldDynamic || unknownDynamicArg) {
      return visibilitySays(
        "creates an organization repository through raw gh api (" + cleanPath + ") without explicit private/internal visibility",
        "GitHub defaults new repositories to public; pass literal `-F private=true` (not `-f private=true`) or exact `-f visibility=private|internal`, or use `gh repo create` with an owner ruling",
        ownerLine,
      );
    }
    return null;
  }
  if (/^repos\/[^/]+\/[^/]+$/i.test(cleanPath) && (setsPublic || hasInput || visibilityFieldDynamic || unknownDynamicArg)) {
    return visibilitySays("changes repository visibility through raw gh api (" + cleanPath + ")", "raw gh api visibility writes stay refused; use the typed gh repo edit/create command with an owner ruling", ownerLine);
  }
  if (/^repositories(?:\/|$)/i.test(cleanPath)) {
    return publicSays(
      "writes to a repository by numeric ID through raw gh api (" + cleanPath + ")",
      "numeric `repositories/<id>/...` writes hide which repository is targeted and stay refused; use `repos/OWNER/REPO/...` for allowed issue, comment, reaction, label, or PR-open writes",
      ownerLine,
    );
  }
  const repoTarget = /^repos\/([^/]+)\/([^/]+)(?:\/(.*))?$/i.exec(cleanPath);
  if (repoTarget !== null) {
    const subpath = repoTarget[3] ?? "";
    if (isPublicGhApiWriteAllowed(subpath, effMethod, methodDynamic)) return null;
    const slug = repoTarget[1] + "/" + repoTarget[2];
    if (!SLUG_EXACT.test(slug)) {
      return publicSays("writes to a repository through raw gh api (" + cleanPath + ") without a literal OWNER/REPO target", "pass a literal OWNER/REPO for a private repository, or use git push with an owner ruling", ownerLine);
    }
    const slugLow = slug.toLowerCase();
    const list = publicKnown();
    const known = new Set(list.known.map((s: string) => s.toLowerCase()));
    const hidden = new Set((list.private ?? []).map((s: string) => s.toLowerCase()));
    const unknown = new Set((list.unknown ?? []).map((s: string) => s.toLowerCase()));
    if (known.has(slugLow)) {
      return publicSays("writes to public repository " + slug + " through raw gh api (" + cleanPath + ")", "on public repositories, raw gh api writes pass only for issues, comments, reactions, labels, and opening a pull request (`POST .../pulls`)", ownerLine);
    }
    if (typeof list.unread === "string") return unreadList(slug, list.unread);
    if (unknown.has(slugLow)) {
      return untold("this command writes to " + slug + " through raw gh api (" + cleanPath + "), and whether " + slug +
        " is public cannot be told: the visibility cache has no current private check for it. Wait for the registry refresh or report it to your lead.");
    }
    if (hidden.has(slugLow)) return null;
    const slugs = !command.cwd_unsettled && command.cwd !== null ? remoteSlugs(command.cwd) : null;
    const origin = slugs?.["origin"];
    if (origin !== undefined) {
      if (origin.toLowerCase().split("/")[0] === slugLow.split("/")[0]) return null;
      return publicSays("writes to " + slug + " through raw gh api (" + cleanPath + "), a repository your origin's owner doesn't own", "raw gh api writes outside issues, comments, reactions, labels, and opening a pull request stay refused outside your origin's owner", ownerLine);
    }
    return unlisted(slug, null);
  }
  return null;
}

function releaseAtomicPushTarget(call: GitCall, hasConfigEdits: boolean, hasEnv: boolean): { readonly slug: string; readonly slugLow: string; readonly commit: string; readonly tag: string } | null {
  if (hasConfigEdits || hasEnv) return null;
  let sawAtomic = false;
  let afterEnd = false;
  for (const w of call.rest) {
    if (w.dynamic) return null;
    if (!afterEnd && w.text === "--") {
      afterEnd = true;
      continue;
    }
    if (!afterEnd && w.text.startsWith("-")) {
      if (w.text === "--atomic") {
        sawAtomic = true;
        continue;
      }
      if (!ATOMIC_SAFE_FLAGS.includes(w.text)) return null;
    }
  }
  if (!sawAtomic) return null;
  const pos = call.push?.positional ?? [];
  if (pos.length !== 3 || pos.some((w) => w.dynamic)) return null;
  const found = _SLUG.exec(pos[0].text);
  if (found === null) return null;
  const slug = found[1] + "/" + found[2];
  const r1 = pos[1].text;
  const r2 = pos[2].text;
  let commitMatch: RegExpExecArray | null = null;
  let tagSpec: string | null = null;
  const m1 = SHA40_MAIN.exec(r1);
  if (m1 !== null) {
    commitMatch = m1;
    tagSpec = r2;
  } else {
    const m2 = SHA40_MAIN.exec(r2);
    if (m2 === null) return null;
    commitMatch = m2;
    tagSpec = r1;
  }
  const tm = /^refs\/tags\/([^:\s#@]+):refs\/tags\/([^:\s#@]+)$/.exec(tagSpec);
  if (tm === null || tm[1] !== tm[2] || !validTag(tm[1])) return null;
  return { slug, slugLow: slug.toLowerCase(), commit: commitMatch[1], tag: tm[1] };
}

function verifyReleaseUploadFiles(
  files: readonly ShellWord[],
  cwd: string | null,
  cwdUnsettled: boolean,
  grantSums: string,
  host: Host,
): string | null {
  const verifiedSumsCache: { [sumsPath: string]: { readonly [name: string]: string } } = {};
  for (const w of files) {
    if (w.dynamic || w.glob === true) {
      return "release upload file cannot be a shell expansion or glob (" + w.text + ")";
    }
    const hashIdx = w.text.indexOf("#");
    const rawPath = hashIdx < 0 ? w.text : w.text.slice(0, hashIdx);
    if (rawPath === "") return "release upload file path is empty (" + w.text + ")";
    let absPath: string;
    if (rawPath.startsWith("/")) {
      absPath = rawPath;
    } else {
      if (cwd === null || cwdUnsettled) {
        return "cannot resolve relative release upload path " + rawPath + " (cwd is unknown or unsettled)";
      }
      absPath = cwd.replace(/\/+$/, "") + "/" + rawPath;
    }
    const realPath = host.fact("path.realpath", absPath);
    const slash = realPath.lastIndexOf("/");
    if (slash < 0 || slash + 1 >= realPath.length) {
      return "invalid release upload file path " + rawPath;
    }
    const dir = slash === 0 ? "/" : realPath.slice(0, slash);
    // gh uploads under the name it was given, so a link is looked up by its own name, not by the file's behind it.
    const base = absPath.slice(absPath.lastIndexOf("/") + 1);
    const fileHash = host.fact("path.sha256", realPath);
    if ("error" in fileHash) {
      return "cannot hash release upload file " + rawPath + " (" + fileHash.error + ")";
    }
    if (base === "SHA256SUMS") {
      if (fileHash.sha256 !== grantSums) {
        return "SHA256SUMS digest " + fileHash.sha256 + " does not match granted sums=" + grantSums;
      }
      continue;
    }
    const sumsPath = (dir === "/" ? "" : dir) + "/SHA256SUMS";
    let table = verifiedSumsCache[sumsPath];
    if (table === undefined) {
      const sumsHash = host.fact("path.sha256", sumsPath);
      if ("error" in sumsHash) {
        return "cannot verify sibling SHA256SUMS next to " + rawPath + " (" + sumsHash.error + ")";
      }
      if (sumsHash.sha256 !== grantSums) {
        return "sibling SHA256SUMS digest " + sumsHash.sha256 + " does not match granted sums=" + grantSums;
      }
      const sumsRead = host.fact("path.read", sumsPath);
      if ("error" in sumsRead) {
        return "cannot read sibling SHA256SUMS (" + sumsRead.error + ")";
      }
      const parsed: { [name: string]: string } = {};
      for (const rawLine of sumsRead.text.split(/\r?\n/)) {
        const line = rawLine.trimEnd();
        if (line === "") continue;
        const m = /^([0-9a-f]{64}) [ *](.+)$/.exec(line);
        if (m === null) {
          return "sibling SHA256SUMS contains a malformed line";
        }
        const entryName = m[2].startsWith("./") ? m[2].slice(2) : m[2];
        if (entryName === "" || entryName.includes("/")) {
          return "sibling SHA256SUMS entry " + m[2] + " must be a plain filename";
        }
        if (entryName in parsed && parsed[entryName] !== m[1]) {
          return "sibling SHA256SUMS lists conflicting digests for " + entryName;
        }
        parsed[entryName] = m[1];
      }
      verifiedSumsCache[sumsPath] = parsed;
      table = parsed;
    }
    const expected = table[base];
    if (expected === undefined) {
      return "upload file " + base + " is not listed in sibling SHA256SUMS";
    }
    if (expected !== fileHash.sha256) {
      return "upload file " + base + " sha256 " + fileHash.sha256 + " does not match SHA256SUMS (" + expected + ")";
    }
  }
  return null;
}

interface GrantCheck {
  readonly ok: boolean;
  readonly detail: string | null;
  readonly entry: OutwardEntry | null;
}

function checkOutwardGrant(
  entries: readonly OutwardEntry[],
  ruling: OutwardRuling,
  outwardUntil: string | null,
  outwardExpired: { readonly until: string; readonly words: readonly string[] } | null,
  req: { readonly slug: string; readonly slugLow: string; readonly act: OutwardAct; readonly tag: string | null },
  nowFn: () => number,
): GrantCheck {
  if (req.act === "push") {
    for (const e of entries) {
      if (e.kind === "legacy" && e.error === null && e.slugLow === req.slugLow) {
        return { ok: true, detail: null, entry: e };
      }
    }
  }
  const matchingAct = entries.filter((e) => e.kind === "act" && e.slugLow === req.slugLow && e.act === req.act);
  if (ruling.status === "unread" && (matchingAct.length > 0 || req.act !== "push")) {
    return { ok: false, detail: "the owner decision ledger could not be read (" + ruling.why + ")", entry: null };
  }
  let expiredEnd: string | null = null;
  let unruledWord: string | null = null;
  let revertedCard: string | null = null;
  let malformedWhy: string | null = null;
  let otherTag: string | null = null;
  const ruledWords = ruling.status === "set" ? new Set(ruling.words) : null;
  for (const e of matchingAct) {
    if (e.error !== null) {
      if (malformedWhy === null) malformedWhy = e.raw + " (" + e.error + ")";
      continue;
    }
    if (req.act === "release" && e.tag !== req.tag) {
      if (e.untilEpoch !== null && nowFn() < e.untilEpoch && ruledWords !== null && ruledWords.has(e.raw) && otherTag === null) {
        otherTag = e.tag;
      }
      continue;
    }
    if (e.untilEpoch !== null && nowFn() >= e.untilEpoch) {
      expiredEnd = e.untilRaw;
      continue;
    }
    if (ruledWords !== null && ruledWords.has(e.raw)) {
      return { ok: true, detail: null, entry: e };
    }
    if (ruling.status === "reverted") {
      revertedCard = ruling.card;
    } else {
      unruledWord = e.raw;
    }
  }
  if (ruling.status === "unread") {
    return { ok: false, detail: "the owner decision ledger could not be read (" + ruling.why + ")", entry: null };
  }
  if (revertedCard !== null) {
    return { ok: false, detail: "the newest owner ruling on judge.outward_allowed reverted it (card " + revertedCard + ")", entry: null };
  }
  if (unruledWord !== null) {
    return { ok: false, detail: "judge.outward_allowed lists " + unruledWord + " with no matching newest owner ruling in owner-decisions.jsonl", entry: null };
  }
  if (expiredEnd !== null) {
    const label = req.act + (req.tag !== null ? " #" + req.tag : "");
    return { ok: false, detail: "the judge.outward_allowed entry for " + req.slug + " (" + label + ") ended at " + expiredEnd, entry: null };
  }
  if (malformedWhy !== null) {
    return { ok: false, detail: "the judge.outward_allowed entry " + malformedWhy + " is invalid", entry: null };
  }
  if (otherTag !== null && req.tag !== null) {
    return { ok: false, detail: "judge.outward_allowed clears " + req.slug + " for release #" + otherTag + ", not #" + req.tag, entry: null };
  }
  if (req.act === "push" && outwardExpired !== null) {
    const expWords = outwardExpired.words.map((w) => parseOutwardWord(w));
    if (expWords.some((e) => e.slugLow === req.slugLow && e.act === "push")) {
      return { ok: false, detail: "the judge.outward_allowed override for " + req.slug + " ended at " + outwardExpired.until, entry: null };
    }
  }
  const otherActs = entries.filter((e) => e.slugLow === req.slugLow && e.error === null && e.act !== null && e.act !== req.act);
  if (otherActs.length > 0) {
    const summary = otherActs.map((e) => {
      const tag = e.tag !== null ? "#" + e.tag : "";
      const end = e.untilRaw !== null ? " (ends " + e.untilRaw + ")"
        : outwardUntil !== null ? " (ends " + outwardUntil + ")"
        : " (standing)";
      return e.act + tag + end;
    }).join(", ");
    return { ok: false, detail: "judge.outward_allowed only clears " + req.slug + " for " + summary + ", not " + req.act, entry: null };
  }
  if (req.act !== "push") {
    const wanted = req.act === "release"
      ? "release:" + req.slug + "#" + (req.tag ?? "<TAG>") + ":commit=<40-hex>:sums=<64-hex>@<RFC3339>"
      : "public:" + req.slug + "@<RFC3339>";
    return { ok: false, detail: "judge.outward_allowed has no ruled " + wanted + " grant", entry: null };
  }
  return { ok: false, detail: null, entry: null };
}

export function judge(facts: Facts, host: Host): Verdict {
  // The owner turned a refusal of this name down: what stands behind it is still judged.
  const passed = (id: string): boolean => facts.passed_over !== undefined && facts.passed_over.includes(id);
  const goesOut = passed(descriptor.id);
  const forge = words(host.fact("setting", "judge.forge_clis"), "judge.forge_clis");
  const rawAllowed = words(host.fact("setting", "judge.outward_allowed"), "judge.outward_allowed");
  const entries = rawAllowed.map(parseOutwardWord);
  const legacyAllowed = new Set(entries.filter((e) => e.kind === "legacy" && e.error === null && e.slugLow !== null).map((e) => e.slugLow as string));
  let cachedNow: number | null = null;
  const now = (): number => {
    if (cachedNow === null) cachedNow = host.fact("clock.time");
    return cachedNow;
  };
  let cachedList: PublicKnown | null = null;
  const publicKnown = (): PublicKnown => {
    if (cachedList === null) {
      cachedList = host.fact("public.known", {
        public_repos: words(host.fact("setting", "judge.public_repos"), "judge.public_repos"),
        visibility_cache: String(host.fact("setting", "judge.visibility_cache")),
      });
    }
    return cachedList;
  };
  const rulingOf = (list: PublicKnown): OutwardRuling => list.outward_ruling ?? { status: "none" };
  const isPushAllowed = (slug: string, list: PublicKnown): GrantCheck => {
    const slugLow = slug.toLowerCase();
    if (legacyAllowed.has(slugLow)) return { ok: true, detail: null, entry: null };
    return checkOutwardGrant(entries, rulingOf(list), list.outward_until ?? null, list.outward_expired ?? null, { slug, slugLow, act: "push", tag: null }, now);
  };

  const slugCache: { [at: string]: { readonly [remote: string]: string } | null } = {};
  const remoteSlugs = (at: string): { readonly [remote: string]: string } | null => {
    if (!(at in slugCache)) slugCache[at] = host.fact("git.remote_slugs", at);
    return slugCache[at];
  };

  // The forge CLIs a person could publish through. `call.programs` reads LOCAL commands only: a remote shell's text is
  // read for secrets, not judged here.
  const shell = host.fact("shell.parse");
  for (const command of passed(descriptor.id + "/kept-main") ? [] : shell.commands) {
    if (command.origin === "remote" || !forge.includes(command.program)) continue;
    const slug = mergesIn(verbFirst(command.args), command.assigns["GH_REPO"]);
    const dir = command.cwd_unsettled ? null : command.cwd;
    if (slug === null || (slug === "" && dir === null)) continue;
    const kept = host.fact("git.main_kept", slug === "" ? { dir, slug: null } : { dir: null, slug });
    if (kept) return keptMain(slug, ownerCommand(command.program, command.args));
  }
  for (const command of goesOut ? [] : shell.commands) {
    if (command.origin === "remote" || !forge.includes(command.program)) continue;
    const args = verbFirst(command.args);
    const texts = args.map((w) => w.text);
    const ownerLine = ownerCommand(command.program, command.args);

    // 0. What this command sends to GitHub as text signs nothing: no model credit, no AI disclosure, no Fleet-* trailer.
    const sent = ghOutText(command.args, texts[0] === "api", command.cwd, command.cwd_unsettled, host);
    if (sent !== null) {
      const marks = words(host.fact("setting", "judge.attribution_marks"), "judge.attribution_marks");
      const models = words(host.fact("setting", "judge.attribution_models"), "judge.attribution_models");
      const line = authoringLine(sent, marks, models);
      if (line !== null) return signedPostSays("sends this to GitHub", line);
      for (const raw of sent.split(PY_LINES)) {
        if (FLEET_TRAILER.test(raw)) return signedPostSays("sends this to GitHub with a private trailer", raw.trim());
      }
    }

    // 1. Raw `gh api` writes to releases, repository visibility, or git/contents/merge push doors stay refused.
    if (texts[0] === "api") {
      const apiRefuse = judgeForgeApi({ ...command, args }, ownerLine, publicKnown, remoteSlugs);
      if (apiRefuse !== null) return apiRefuse;
      continue;
    }

    // 2. `gh repo create|new ... --public`
    if (texts[0] === "repo" && (texts[1] === "create" || texts[1] === "new") && !hasLongHelp(args)) {
      const createValued = ["-d", "--description", "-g", "--gitignore", "-h", "--homepage", "-l", "--license", "-r", "--remote", "-s", "--source", "-t", "--team", "-p", "--template"];
      let makesPublic = false;
      let dynamicVis = false;
      let targetWord: ShellWord | null = null;
      let extraTarget = false;
      let afterEnd = false;
      for (let i = 2; i < args.length; i += 1) {
        const w = args[i];
        const t = w.text;
        if (!afterEnd && !w.dynamic && t === "--") { afterEnd = true; continue; }
        if (!afterEnd && t.startsWith("-")) {
          if (w.dynamic) {
            if (t.startsWith("--public")) dynamicVis = true;
            continue;
          }
          const eq = t.indexOf("=");
          const flag = eq < 0 ? t : t.slice(0, eq);
          if (flag === "--public") {
            const v = eq < 0 ? "true" : t.slice(eq + 1).toLowerCase();
            if (v === "true" || v === "") makesPublic = true;
            continue;
          }
          if (eq < 0 && createValued.includes(flag)) i += 1;
          continue;
        }
        if (targetWord !== null) extraTarget = true;
        else targetWord = w;
      }
      if (dynamicVis) {
        return visibilitySays("sets repository visibility from a dynamic argument", "dynamic visibility cannot be verified", ownerLine);
      }
      if (makesPublic) {
        if (targetWord === null || targetWord.dynamic || extraTarget) {
          return visibilitySays("makes a repository public without a literal OWNER/REPO target", "pass an explicit literal OWNER/REPO (e.g. `gh repo create OWNER/REPO --public`)", ownerLine);
        }
        const slug = parseRepoLiteral(targetWord.text);
        if (slug === null) {
          return visibilitySays("makes a repository public without an OWNER/REPO target (" + targetWord.text + ")", "pass an explicit literal OWNER/REPO (e.g. `gh repo create OWNER/REPO --public`)", ownerLine);
        }
        const list = publicKnown();
        const check = checkOutwardGrant(entries, rulingOf(list), list.outward_until ?? null, list.outward_expired ?? null, { slug, slugLow: slug.toLowerCase(), act: "public", tag: null }, now);
        if (!check.ok) return visibilitySays("makes " + slug + " public", check.detail, ownerLine);
      }
      continue;
    }

    // 3. `gh repo edit [<repository>] --visibility ...`
    if (texts[0] === "repo" && texts[1] === "edit" && !hasLongHelp(args)) {
      const editValued = ["--add-topic", "--default-branch", "-d", "--description", "-h", "--homepage", "--remove-topic"];
      let makesPublic = false;
      let dynamicVis = false;
      let targetWord: ShellWord | null = null;
      let extraTarget = false;
      let afterEnd = false;
      for (let i = 2; i < args.length; i += 1) {
        const w = args[i];
        const t = w.text;
        if (!afterEnd && !w.dynamic && t === "--") { afterEnd = true; continue; }
        if (!afterEnd && t.startsWith("-")) {
          if (w.dynamic) {
            if (t.startsWith("--visibility")) dynamicVis = true;
            continue;
          }
          const eq = t.indexOf("=");
          const flag = eq < 0 ? t : t.slice(0, eq);
          if (flag === "--visibility") {
            if (eq >= 0) {
              if (t.slice(eq + 1).toLowerCase() === "public") makesPublic = true;
            } else if (i + 1 < args.length) {
              const next = args[i += 1];
              if (next.dynamic) dynamicVis = true;
              else if (next.text.toLowerCase() === "public") makesPublic = true;
            } else {
              dynamicVis = true;
            }
            continue;
          }
          if (eq < 0 && editValued.includes(flag)) i += 1;
          continue;
        }
        if (targetWord !== null) extraTarget = true;
        else targetWord = w;
      }
      if (dynamicVis) {
        return visibilitySays("sets repository visibility from a dynamic argument", "dynamic --visibility value cannot be verified; pass a literal visibility", ownerLine);
      }
      if (makesPublic) {
        if (targetWord === null || targetWord.dynamic || extraTarget) {
          return visibilitySays("makes a repository public without a literal OWNER/REPO target", "implicit folder origin or dynamic target is refused; type `gh repo edit OWNER/REPO --visibility public`", ownerLine);
        }
        const slug = parseRepoLiteral(targetWord.text);
        if (slug === null) {
          return visibilitySays("makes a repository public with an unrecognized target (" + targetWord.text + ")", "pass a literal OWNER/REPO (e.g. `gh repo edit OWNER/REPO --visibility public`)", ownerLine);
        }
        const list = publicKnown();
        const check = checkOutwardGrant(entries, rulingOf(list), list.outward_until ?? null, list.outward_expired ?? null, { slug, slugLow: slug.toLowerCase(), act: "public", tag: null }, now);
        if (!check.ok) return visibilitySays("makes " + slug + " public", check.detail, ownerLine);
      }
      continue;
    }

    // 4. `gh release delete|delete-asset` (always refused) and `gh release create|new|upload|edit` (per-tag, commit & SHA256SUMS bound)
    if (texts[0] === "release" && texts[1] !== undefined && !hasReleaseHelp(args)) {
      if (args[1].dynamic) {
        return publicSays("runs `gh release` with a verb the shell fills in", "write the verb out", ownerLine);
      }
      if (RELEASE_DESTRUCTIVE_VERBS.includes(texts[1])) {
        return publicSays("runs destructive `gh release " + texts[1] + "`", "destructive release operations (delete, delete-asset) never inherit a publish grant", ownerLine);
      }
      if (RELEASE_VERBS.includes(texts[1])) {
        const subverb = texts[1];
        let repoWord: ShellWord | null = null;
        let repoDynamic = false;
        let targetWord: ShellWord | null = null;
        let targetDynamic = false;
        let newTag: ShellWord | null = null;
        let unread: string | null = null;
        const posWords: ShellWord[] = [];
        let afterEnd = false;
        for (let i = 2; i < args.length; i += 1) {
          const w = args[i];
          const t = w.text;
          if (!afterEnd && !w.dynamic && t === "--") { afterEnd = true; continue; }
          // An unquoted expansion can become more words, another -R among them.
          if (w.dynamic && w.split) unread = t;
          if (!afterEnd && t.startsWith("-")) {
            if (!w.dynamic && RELEASE_SWITCHES.includes(t.split("=")[0])) continue;
            const long = /^(--[a-z-]+)(?:=([\s\S]*))?$/.exec(t);
            const short = /^-([RtnF])=?([\s\S]*)$/.exec(t);
            const flag = long !== null ? long[1] : short !== null ? RELEASE_SHORT[short[1]] : null;
            if (flag === null || flag === undefined || !RELEASE_VALUED.includes(flag)) {
              unread = t;
              continue;
            }
            const inline = long !== null ? long[2] : short?.[2] || undefined;
            let value: ShellReadWord | null = null;
            if (inline !== undefined) value = { ...w, text: inline };
            else if (i + 1 < args.length) value = args[i += 1];
            if (value?.dynamic && value.split) unread = value.text;
            if (flag === "--repo") {
              repoWord = value;
              repoDynamic = value === null || value.dynamic;
            } else if (flag === "--target") {
              targetWord = value;
              targetDynamic = value === null || value.dynamic;
            } else if (flag === "--tag") {
              newTag = value ?? w;
            }
            continue;
          }
          posWords.push(w);
        }
        const tagWord = posWords.length > 0 ? posWords[0] : null;
        const fileWords = posWords.slice(1);
        if (unread !== null) {
          return publicSays("publishes a release with an argument this rule can't read (" + unread + ")", "write each flag by itself and quote each expansion", ownerLine);
        }
        if (repoDynamic || repoWord === null || repoWord.dynamic) {
          return publicSays("publishes a release without a literal -R OWNER/REPO target", "implicit folder origin, GH_REPO, or dynamic -R is refused; pass literal `-R OWNER/REPO`", ownerLine);
        }
        const slug = parseRepoLiteral(repoWord.text);
        if (slug === null) {
          return publicSays("publishes a release with an unrecognized -R target (" + repoWord.text + ")", "pass literal `-R OWNER/REPO`", ownerLine);
        }
        if (tagWord === null || tagWord.dynamic || !validTag(tagWord.text)) {
          return publicSays("publishes a release for " + slug + " without a literal tag", "pass the exact literal release tag matching release:" + slug + "#<TAG>:commit=<40-hex>:sums=<64-hex>@<RFC3339>", ownerLine);
        }
        const list = publicKnown();
        const check = checkOutwardGrant(entries, rulingOf(list), list.outward_until ?? null, list.outward_expired ?? null, { slug, slugLow: slug.toLowerCase(), act: "release", tag: tagWord.text }, now);
        if (!check.ok || check.entry === null || check.entry.commit === null || check.entry.sums === null) {
          return publicSays("publishes a release (" + tagWord.text + ") for " + slug, check.detail, ownerLine);
        }
        const grantCommit = check.entry.commit;
        const grantSums = check.entry.sums;
        if (subverb === "create" || subverb === "new") {
          if (targetDynamic || targetWord === null || targetWord.dynamic) {
            return publicSays("creates a release (" + tagWord.text + ") for " + slug + " without literal --target " + grantCommit, "pass literal `--target " + grantCommit + "` matching the granted commit", ownerLine);
          }
          if (targetWord.text !== grantCommit) {
            return publicSays("creates a release (" + tagWord.text + ") for " + slug + " at --target " + targetWord.text + ", not granted commit " + grantCommit, "the release grant binds commit=" + grantCommit, ownerLine);
          }
          if (fileWords.length > 0) {
            if (!nothingElseWrites(shell)) return publicSays("uploads release files in a command that does other work too", TWO_COMMANDS, ownerLine);
            const fileErr = verifyReleaseUploadFiles(fileWords, command.cwd, command.cwd_unsettled, grantSums, host);
            if (fileErr !== null) return publicSays("uploads unverified release bytes for " + slug + " (" + tagWord.text + ")", fileErr, ownerLine);
          }
        } else if (subverb === "upload") {
          if (fileWords.length === 0) {
            return publicSays("uploads to release " + tagWord.text + " for " + slug + " with no file arguments", "name literal file paths verified against SHA256SUMS", ownerLine);
          }
          if (!nothingElseWrites(shell)) return publicSays("uploads release files in a command that does other work too", TWO_COMMANDS, ownerLine);
          const fileErr = verifyReleaseUploadFiles(fileWords, command.cwd, command.cwd_unsettled, grantSums, host);
          if (fileErr !== null) return publicSays("uploads unverified release bytes for " + slug + " (" + tagWord.text + ")", fileErr, ownerLine);
        } else if (subverb === "edit") {
          if (newTag !== null && (newTag.dynamic || newTag.text !== tagWord.text)) {
            return publicSays("moves release " + tagWord.text + " for " + slug + " to the tag " + newTag.text, "the release grant binds the tag " + tagWord.text, ownerLine);
          }
          if (fileWords.length > 0) {
            return publicSays("edits a release for " + slug + " with more than one tag", "name the one granted tag", ownerLine);
          }
          if (targetDynamic || (targetWord !== null && (targetWord.dynamic || targetWord.text !== grantCommit))) {
            return publicSays("edits release " + tagWord.text + " for " + slug + " with a non-granted --target", "the release grant binds commit=" + grantCommit, ownerLine);
          }
        }
      }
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
  const unreadPush = shell.unread !== null && !isNonPushingHeredocText(shell) && couldBePushOrForge(facts.command, forge);
  if (pushless && !hasDynamicPush) {
    return unreadPush ? { kind: "cannot_decide", why: "public_push: shell unread (" + unreadDetail(shell) + ")" } : ABSTAIN;
  }
  // `_public_known(call.environ)`: the setting's slugs plus the fab keeper's cache, asked with the two settings read here
  // and the caller's cwd, which is where a relative fab home resolves.
  const list = publicKnown();
  const known = new Set(list.known.map((s) => s.toLowerCase()));
  const hidden = new Set(list.private ?? []);
  const unknown = new Set(list.unknown ?? []);
  const visibilityRefusal = (slug: string, detail?: string | null): Verdict | null => {
    const key = slug.toLowerCase();
    if (known.has(key)) return adding(publicSays("pushes to " + slug + ", which is public", detail), PUSH_CARD_ADVICE);
    if (typeof list.unread === "string") return unreadList(slug, list.unread);
    if (unknown.has(key)) return untold("whether " + slug + " is public cannot be told: the visibility cache has no " +
      "current private check for it. Wait for the registry refresh or report it to your lead.");
    return null;
  };
  let unsure = false;
  const dark: Verdict[] = [];
  const preCfg = preVerbConfigCheck(shell.commands, (slug) => visibilityRefusal(slug, isPushAllowed(slug, list).detail), (slugLow) => isPushAllowed(slugLow, list).ok);
  if (preCfg.refuse !== null && !goesOut) return preCfg.refuse;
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
    const slugs = at !== null ? remoteSlugs(at) : null;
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
      if (said.unknown.length > 0 && held) {
        // From a repository that has no remote at all, nothing can leave the machine: git says so itself, and what stands
        // before the push in the same line (`git add && git commit && git push origin lane`) is kept.
        if (said.remoteless === true && set.length + edits.renamed.length === 0 && addsNoRemote(shell, again())) return null;
        if (!passed(descriptor.id + "/no-such-remote")) return unknownRemote(said.unknown[0]);
      }
      if (said.unsettled) unsure = true;
      if (said.untold !== null && held) dark.push(untold("this command pushes where nobody can tell: " + said.untold + "."));
      for (const slug of said.slugs) goes.add(slug);
    }
    const atomicRelease = releaseAtomicPushTarget(call, edited || preCfg.unsure, moved);
    for (const slug of goesOut ? [] : goes) {
      const slugLow = slug.toLowerCase();
      const pushGrant = isPushAllowed(slug, list);
      if (pushGrant.ok) continue;
      let detail = pushGrant.detail;
      if (atomicRelease !== null && atomicRelease.slugLow === slugLow) {
        const relGrant = checkOutwardGrant(entries, rulingOf(list), list.outward_until ?? null, list.outward_expired ?? null, { slug, slugLow, act: "release", tag: atomicRelease.tag }, now);
        if (relGrant.ok && relGrant.entry !== null && relGrant.entry.commit !== null) {
          if (atomicRelease.commit !== relGrant.entry.commit) {
            detail = "atomic release push targets commit " + atomicRelease.commit + ", not granted commit=" + relGrant.entry.commit;
          } else if (!nothingElseWrites(shell)) {
            detail = TWO_COMMANDS;
          } else if (at === null) {
            detail = "cannot verify local tag refs/tags/" + atomicRelease.tag + " peels to granted commit=" + relGrant.entry.commit + " (cwd unknown)";
          } else {
            const rp = host.fact("git.rev_parse", { at, rev: "refs/tags/" + atomicRelease.tag, seconds: 5 });
            if (rp === null || rp.rc !== 0) {
              detail = "local tag refs/tags/" + atomicRelease.tag + " could not be resolved to granted commit=" + relGrant.entry.commit;
            } else {
              const peeled = rp.out.trim().toLowerCase();
              if (peeled !== relGrant.entry.commit) {
                detail = "local tag refs/tags/" + atomicRelease.tag + " points to commit " + peeled + ", not granted commit=" + relGrant.entry.commit;
              } else {
                continue;
              }
            }
          }
        } else {
          detail = relGrant.detail ?? detail;
        }
      }
      const refuse = visibilityRefusal(slug, detail);
      if (refuse !== null) return refuse;
      const origin = here["origin"];
      const from = origin === undefined && at !== null && (slugs !== null || edited) ? ask(at, ["origin"]) : null;
      const own = origin !== undefined ? [origin] : from?.slugs ?? [];
      const owner = slugLow.split("/")[0];
      if (own.length > 0 && !own.some((s) => s.toLowerCase().split("/")[0] === owner)) {
        return publicSays("pushes to " + slug + ", a repository your origin's owner doesn't own", detail);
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
  if (dark.length > 0 && !goesOut) return dark[0];
  if (unsure) return { kind: "cannot_decide", why: "public_push: a remote the shell has yet to settle" };
  if (unreadPush) return { kind: "cannot_decide", why: "public_push: shell unread (" + unreadDetail(shell) + ")" };
  return ABSTAIN;
}
