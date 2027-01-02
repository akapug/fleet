// A MUTATING rung: `judge.py` treats its raise AND its own cannot_decide as a refusal, so a fact that cannot answer
// refuses the call rather than allowing a tree write into a shared checkout. Every reader behind these facts is real (a
// stub would refuse every `add`/`commit`/tree write in an opted-in repo live).
//
// Python's `re` and a JS RegExp disagree where a guard is probed, so the one pattern here is written as Python means it:
//   _clean's `-[A-Za-z]*n[A-Za-z]*` fullmatch: `[A-Za-z]` is ASCII on both sides, and the fullmatch is anchored at both
//   ends (`^(?:...)$(?![\s\S])`), which is what `re.fullmatch` means. Named `_CLEAN_DRY_RUN` so
//   tests.parity.regex_parity can hold it.
import type { Facts, Host, Json, RungDescriptor, ShellCommand, ShellReadWord, Verdict } from "../host.d.ts";

export const descriptor: RungDescriptor = {
  id: "shared-checkout",
  events: ["PreToolUse:Bash", "PreToolUse:Monitor"],
  phase: "judge",
  cost: "cheap",
  facts: [
    "setting:work.shared_checkout_projects",
    "setting:judge.rail_profile",
    "setting:shared_checkout.refuse_shallow",
    "setting:shared_checkout.clean_ff",
    "git.calls",
    "git.head",
    "git.common_dir",
    "git.checked_out_ref",
    "git.clean_ff",
    "git.remotes",
    "shared.top",
    "shared.followed",
    "shared.opted_in",
    "seat.home",
    "claims.state",
    "seat.of",
    "seat.chat_name",
    "env",
    "path.realpath",
    "path.stat",
    "shell.parse",
    "setting:chat.join_temporary_roots",
  ],
};

/** Default branch admitted by `shared_checkout.clean_ff` when the clone recorded no `<remote>/HEAD`. */
const DEFAULT_CLEAN_FF_BRANCH = "main";
/** Git verbs that write tracked files, the index or HEAD, refused in the checkout `fleet shared-ff` moves. */
const WRITE_VERBS: readonly string[] = [
  "stash", "checkout", "restore", "switch", "reset", "merge", "pull", "rebase",
  "cherry-pick", "revert", "am", "clean", "apply", "rm", "mv", "commit",
];
/** `shared_checkout._CLEAN_DRY_RUN`: `-[A-Za-z]*n[A-Za-z]*`, anchored at both ends. */
const _CLEAN_DRY_RUN = /^-[A-Za-z]*n[A-Za-z]*$(?![\s\S])/;
/** `shared_checkout._CONFIG_READS`: `git config` flags that only read. */
const CONFIG_READS: readonly string[] = [
  "--get", "--get-all", "--get-regexp", "--get-urlmatch", "--get-color", "--get-colorbool", "-l", "--list",
];
/** `shared_checkout._CONFIG_VALUED`: options whose value is the next word. */
const CONFIG_VALUED: readonly string[] = [
  "--type", "-t", "--file", "-f", "--blob", "--default", "--comment", "--value",
];
/** `shared_checkout._CONFIG_SUBCOMMANDS`: Git 2.46's subcommand spellings. */
const CONFIG_SUBCOMMANDS: readonly string[] = [
  "get", "list", "set", "unset", "edit", "remove-section", "rename-section",
];
/** `shared_checkout._ADD_VALUED_LONG`. */
const ADD_VALUED_LONG: readonly string[] = ["--chmod", "--pathspec-from-file"];
/** `shared_checkout._COMMIT_VALUED_LONG`. */
const COMMIT_VALUED_LONG: readonly string[] = [
  "--message", "--file", "--reuse-message", "--reedit-message", "--fixup", "--squash",
  "--author", "--date", "--template", "--cleanup", "--pathspec-from-file", "--trailer",
];
/** `shared_checkout._RESTORE_HINT`. */
const RESTORE_HINT = (top: string): string =>
  " To put an out-of-sync shared checkout back, the seat the timed setting shared_checkout.restore_seat names runs " +
  "`fleet shared-ff --apply --restore --repo " + top + "`.";
/** `shared_checkout._DISCARDS`. */
const DISCARDS: readonly string[] = ["reset", "checkout", "restore"];
/** `shared_checkout._FF_QUIET`. */
const FF_QUIET: readonly string[] = ["-q", "--quiet"];
/** `shared_checkout._FF_HINT`. */
const FF_HINT = (top: string): string =>
  " A clean fast-forward of the default branch goes through: `git merge --ff-only <remote>/<default>` or " +
  "`git pull --ff-only`, on the default branch with `git status --porcelain` empty " +
  "(shared_checkout.clean_ff); `fleet shared-ff --apply --repo " + top + "` does the same.";
/** `shared_checkout._RESTORE_DOORS`: the operations this guard stops on and no hand command in the shared checkout
 * ends — a rebase run and a stash. (`git merge`, `cherry-pick`, `revert` and `am` end by their own `--quit`, which
 * [`QUITS`] admits; `shared_checkout._EXIT_HINT` says that beside it.) */
const RESTORE_DOORS: readonly string[] = ["rebase", "stash"];
/** `shared_checkout._door_hint`: the state `fleetd-front`'s `sharedff.rs` `IN_FLIGHT` stops on — a rebase folder or a
 * stash — and the one door out of it. No git command inside the shared checkout ends these: `git rebase --quit` leaves
 * HEAD detached, and `--abort` can move the branch. So the door is `shared-ff --restore`, whose step for a left-over
 * MERGE_HEAD, CHERRY_PICK_HEAD or REVERT_HEAD drops only those markers, records what it dropped in
 * `<top>/.git/fleet-shared-ff.RESTORE.json` while they go, takes that record away once the restore ends well, and
 * stops on whatever is not clean (a rebase folder, BISECT_LOG, index.lock, a tracked change) saying what it is. */
const DOOR_HINT = (top: string): string =>
  " What this leaves standing is not ended by any command here: `git rebase --quit` leaves HEAD detached and `--abort` " +
  "can move the branch. The door out is `fleet shared-ff --apply --restore --repo " + top + "`, which only the seat the " +
  "timed setting shared_checkout.restore_seat names may run while its --until stands: it preserves the tracked changes, " +
  "resets the tracked tree to HEAD, and drops a left-over MERGE_HEAD, CHERRY_PICK_HEAD or REVERT_HEAD when the index " +
  "and every tracked file are HEAD's and no git is at work there, recording what it dropped in " +
  "<top>/.git/fleet-shared-ff.RESTORE.json. That record is taken away once the restore ends " +
  "well. Whatever is not clean stays and says what it is; no untracked file moves.";

/** The verbs whose lone `--quit` drops only git's marker files: HEAD, the index and every tracked file stay as they are.
 * `rebase --quit` is not one of them: it leaves HEAD detached. */
const QUITS: readonly string[] = ["merge", "cherry-pick", "revert", "am"];
/** The way out of an operation left open in the shared checkout. `--abort` is none even over a clean tree: it can move the
 * branch back past commits already picked, or write an autostash into the files. */
const EXIT_HINT = (verb: string): string => {
  const open = verb === "pull" ? "merge" : verb;
  return !QUITS.includes(open) ? "" :
    " If a `git " + open + "` was left open there, `git " + open + " --quit` alone goes through and ends it: it drops only git's " +
    "marker files. `--abort` stays refused, because it can move the branch and write files; with a clean index use `--quit`.";
};

const ABSTAIN: Verdict = { kind: "abstain" };

/** A word, with Python's `w.dynamic or w.glob` read as one predicate. */
interface Word {
  readonly text: string;
  readonly dynamic: boolean;
  readonly glob: boolean;
}

function object(value: Json, why: string): { readonly [key: string]: Json } {
  if (typeof value !== "object" || value === null || Array.isArray(value)) throw new TypeError(why);
  return value as { readonly [key: string]: Json };
}

function word(value: Json, where: string): Word {
  const row = object(value, where + " is not a shell word");
  if (typeof row.text !== "string" || typeof row.dynamic !== "boolean") throw new TypeError(where + " is not a shell word");
  return { text: row.text, dynamic: row.dynamic, glob: row.glob === true };
}

function gitCall(value: Json): {
  at: string | null; places: readonly (string | null)[]; start: string | null; verb: string; rest: readonly Word[]; help: boolean;
} {
  const row = object(value, "git.calls holds a command that is not one git command");
  if (typeof row.verb !== "string" || typeof row.help !== "boolean" || (row.at !== null && typeof row.at !== "string") ||
      !Array.isArray(row.rest)) {
    throw new TypeError("git.calls holds a command that is not one git command");
  }
  return {
    at: row.at as string | null,
    places: Array.isArray(row.places) ? row.places.map((p) => (typeof p === "string" ? p : null)) : [],
    start: typeof row.start === "string" ? row.start : null,
    verb: row.verb,
    rest: row.rest.map((w) => word(w, "git.calls rest")),
    help: row.help,
  };
}

/** Unambiguous git long-option prefix match (ignoring `=...` value). */
function longPrefix(flag: string, full: string, minLen: number): boolean {
  const eq = flag.indexOf("=");
  const name = eq < 0 ? flag : flag.slice(0, eq);
  return name.length >= minLen && name.length <= full.length && full.startsWith(name);
}

/** `shared_checkout._reset_moves_head`: a `git reset` naming a commit other than HEAD moves the branch and leaves the tree. */
function resetMovesHead(args: readonly string[]): boolean {
  for (const text of args) {
    if (text === "--") return false;
    if (!text.startsWith("-")) return text !== "HEAD";
  }
  return false;
}

/** `git reset` mode flags (`--hard`, `--merge`, `--keep`, `--soft` and unambiguous prefixes) before `--`. */
function resetHasModeFlag(args: readonly string[]): boolean {
  let i = 0;
  while (i < args.length) {
    const v = args[i];
    if (v === "--") return false;
    if (!v.includes("=") && (v === "-U" || longPrefix(v, "--unified", 3) ||
        longPrefix(v, "--inter-hunk-context", 4) || longPrefix(v, "--pathspec-from-file", 14))) {
      i += 2;
      continue;
    }
    if (longPrefix(v, "--hard", 4) || longPrefix(v, "--merge", 4) ||
        longPrefix(v, "--keep", 3) || longPrefix(v, "--soft", 3)) {
      return true;
    }
    i += 1;
  }
  return false;
}

/** `git clean` dry-run tracking left-to-right stopping at `--`, skipping `-e`/`--exclude`. */
function cleanIsDryRun(args: readonly string[]): boolean {
  let dryRun = false;
  let i = 0;
  while (i < args.length) {
    const v = args[i];
    if (v === "--") break;
    if (v === "-e" || (!v.includes("=") && longPrefix(v, "--exclude", 3))) {
      i += 2;
      continue;
    }
    if (longPrefix(v, "--dry-run", 3)) {
      dryRun = true;
    } else if (longPrefix(v, "--no-dry-run", 6)) {
      dryRun = false;
    } else if (v.startsWith("-") && !v.startsWith("--") && v.length > 1) {
      const cluster = v.slice(1);
      for (let idx = 0; idx < cluster.length; idx += 1) {
        const ch = cluster[idx];
        if (ch === "e") {
          if (idx === cluster.length - 1) i += 1;
          break;
        }
        if (ch === "n") dryRun = true;
      }
    }
    i += 1;
  }
  return dryRun;
}

/** The own options of a call, before `--`: `valued` names the long ones and `cluster` the short letters whose value is the
 * rest of the word or the next one, so a message that reads `--dry-run` is no option. */
function options(args: readonly string[], valued: readonly string[], cluster: string): { readonly long: readonly string[]; readonly short: string } {
  const long: string[] = [];
  let short = "";
  for (let i = 0; i < args.length; i += 1) {
    const v = args[i];
    if (v === "--") break;
    if (v.startsWith("--")) {
      long.push(v);
      if (valued.includes(v)) i += 1;
    } else if (v.startsWith("-")) {
      for (let idx = 1; idx < v.length; idx += 1) {
        short += v[idx];
        if (cluster.includes(v[idx])) {
          if (idx === v.length - 1) i += 1;
          break;
        }
      }
    }
  }
  return { long, short };
}

/** `git apply` options that only look at the patch; `--apply` beside one writes after all. */
const APPLY_READS: readonly string[] = ["--check", "--stat", "--numstat", "--summary"];
const APPLY_VALUED: readonly string[] = ["--exclude", "--include", "--directory", "--whitespace", "--build-fake-ancestor"];
/** `git commit` options that make it a dry run. */
const COMMIT_READS: readonly string[] = ["--dry-run", "--short", "--porcelain", "--long"];
const STASH_READS: readonly string[] = ["list", "show", "create"];

/** `shared_checkout._TREE_WRITES`: the verb's test over its words, or null when the verb writes no tree. */
function treeWrites(verb: string, args: readonly string[]): boolean | null {
  switch (verb) {
    case "stash":
      return args.length > 0 && ["pop", "apply", "drop", "branch"].includes(args[0]);
    case "checkout":
    case "restore":
      return args.length > 0;
    case "switch":
      return true;
    case "reset":
      return resetHasModeFlag(args) || resetMovesHead(args);
    case "merge":
    case "pull":
    case "rebase":
    case "cherry-pick":
    case "revert":
    case "am":
      return true;
    case "clean":
      return !cleanIsDryRun(args);
    default:
      return null;
  }
}

/** Whether a call of one of `WRITE_VERBS` writes tracked files, the index or HEAD: every form does but the
 * ones that only look, named here. */
function anyWrite(verb: string, args: readonly string[]): boolean {
  switch (verb) {
    case "stash":
      return !STASH_READS.includes(args[0] ?? "");
    case "rm":
    case "mv": {
      const said = options(args, ["--pathspec-from-file"], "");
      return !said.short.includes("n") && !said.long.some((w) => longPrefix(w, "--dry-run", 3));
    }
    case "apply": {
      const said = options(args, APPLY_VALUED, "pC").long;
      return said.includes("--apply") || !said.some((w) => APPLY_READS.includes(w));
    }
    case "commit":
      return !options(args, COMMIT_VALUED_LONG, "mFCct").long.some((w) => COMMIT_READS.includes(w));
    case "reset":
      return true;
    default:
      return treeWrites(verb, args) ?? true;
  }
}

function followedWrite(host: Host, call: ReturnType<typeof gitCall>, args: readonly string[],
                       sharedTop: (at: string) => string | null, verbs: readonly string[]): Verdict | null {
  if (!verbs.includes(call.verb) || call.places.length === 0 || !anyWrite(call.verb, args)) return null;
  const lost = call.places.includes(null);
  const found = [...call.places, lost ? call.start : null].filter((p): p is string => p !== null);
  const followed = host.fact("shared.followed");
  for (const place of found) {
    const top = sharedTop(place);
    if (top === null || top !== followed) continue;
    const fast = call.verb === "merge" || call.verb === "pull";
    if (fast && cleanFf(host, top, call.verb, call.rest)) continue;
    if (homeDoor(host, place, call.verb, call.rest)) continue;
    if (call.verb === "commit" && place === call.at && host.fact("shared.opted_in", { top, projects: settingWords(host) })) continue;
    const why = call.places.includes(place) ? (call.at === place ? "" : ", where a `cd` before it that names a folder not there leaves the shell")
      : ", as far as can be told: the folder it names cannot be read, and the call starts there";
    return {
      kind: "refuse",
      reason:
        "`git " + call.verb + "` would run in " + top + ", the shared checkout other seats read and land through" + why +
        ". Do it in your own clone or `fab work` lane: `fab work claim NAME`, then `git -C <the folder it prints> " + call.verb + " …`." +
        (DISCARDS.includes(call.verb) ? RESTORE_HINT(top) : fast ? FF_HINT(top)
          : RESTORE_DOORS.includes(call.verb) ? DOOR_HINT(top) : "") + EXIT_HINT(call.verb),
    };
  }
  return null;
}

/** This call is exactly `git <verb> --quit`, the way out of an open merge, pick, revert or patch run. */
function quitsOnly(verb: string, rest: readonly Word[]): boolean {
  return QUITS.includes(verb) && rest.length === 1 && rest[0].text === "--quit" && !rest[0].dynamic && !rest[0].glob;
}

/** `shared_checkout._ff_shape`: (remote, branch or null) when the call is exactly `git merge --ff-only <remote>/<branch>` or
 * `git pull --ff-only [<remote> [<branch>]]` (a bare pull names origin), with only `-q`/`--quiet` beside it; else null. */
function ffShape(verb: string, rest: readonly Word[]): { readonly remote: string; readonly branch: string | null } | null {
  if ((verb !== "merge" && verb !== "pull") || rest.some((w) => w.dynamic || w.glob)) return null;
  const words = rest.map((w) => w.text);
  if (!words.includes("--ff-only")) return null;
  const named = words.filter((w) => w !== "--ff-only" && !FF_QUIET.includes(w));
  if (named.some((w) => w.startsWith("-") || w === "")) return null;
  if (verb === "merge") {
    if (named.length !== 1) return null;
    const cut = named[0].indexOf("/");
    if (cut < 0) return null;
    const remote = named[0].slice(0, cut);
    const branch = named[0].slice(cut + 1);
    return remote !== "" && branch !== "" ? { remote, branch } : null;
  }
  if (named.length > 2) return null;
  return { remote: named.length > 0 ? named[0] : "origin", branch: named.length > 1 ? named[1] : null };
}

/** `shared_checkout._clean_ff`: this merge or pull is a fast-forward of the shared checkout's default branch, on that
 * branch, with `git status --porcelain` empty, from the remote the branch tracks (else origin). The default is the remote's
 * recorded HEAD, else `DEFAULT_CLEAN_FF_BRANCH`. */
function cleanFf(host: Host, top: string, verb: string, rest: readonly Word[]): boolean {
  const shape = ffShape(verb, rest);
  if (shape === null || !host.fact("setting", "shared_checkout.clean_ff")) return false;
  const ref = host.fact("git.checked_out_ref", top);
  if (ref === null || ref === "" || !ref.startsWith("refs/heads/")) return false;
  const state = host.fact("git.clean_ff", { top, remote: shape.remote, branch: ref.slice("refs/heads/".length) });
  if (!state.remote || shape.remote !== (state.tracks !== null && state.tracks !== "" ? state.tracks : "origin")) return false;
  const def = state.head !== null && state.head !== "" ? state.head : DEFAULT_CLEAN_FF_BRANCH;
  return def !== "" && ref === "refs/heads/" + def && (shape.branch === null || shape.branch === def) &&
    state.clean === true;
}

/** `shared_checkout._moves_checked_out_ref(top, args)`: a `git update-ref` would move HEAD or the checked-out branch, the
 * ref `<top>/.git/HEAD` spells as `ref: <ref>` (null on a detached HEAD). */
function movesCheckedOutRef(checkedOut: string | null, args: readonly string[]): boolean {
  if (args.includes("--stdin")) return true;
  const named: string[] = [];
  let skip = false;
  for (const text of args) {
    if (skip) skip = false;
    else if (text === "-m") skip = true;
    else if (!text.startsWith("-")) named.push(text);
  }
  const first = named.length > 0 ? named[0] : null;
  return first !== null && (first === "HEAD" || (checkedOut !== null && first === checkedOut));
}

/** `shared_checkout._hooks_key`. */
function hooksKey(name: string): boolean {
  return name === "core.hookspath" || name === "include.path" || (name.startsWith("includeif.") && name.endsWith(".path"));
}

/** `shared_checkout._hooks_section`. */
function hooksSection(name: string): boolean {
  return name === "core" || name === "include" || name.startsWith("includeif.");
}

/** `shared_checkout._config_moves_hooks`: a `git config` would write `core.hooksPath`, edit the whole config, or remove or
 * rename the core section. `dynamic` is any word the shell may expand (a dynamic word or a glob). */
function configMovesHooks(args: readonly Word[], dynamic: boolean): boolean {
  const { edits, reads, section, writes, words } = configRead(args);
  const named = words.map((w) => w.text.toLowerCase());
  if (edits) return true;
  if (section && named.slice(0, 2).some((name) => hooksSection(name))) return true;
  if (reads) return false;
  if (dynamic) return true;
  return named.length > 0 && hooksKey(named[0]) && writes;
}

/** The shared checkout whose one config a settled `git config` in a linked work folder of it would give other hooks, or null:
 * another file, another git directory and a folder this command makes first are not it. */
function hooksFromLane(host: Host, call: ReturnType<typeof gitCall>, sharedTop: (at: string) => string | null): string | null {
  const { elsewhere, file } = configRead(call.rest);
  if (call.at === null || !call.places.includes(call.at) || elsewhere || file !== null || !configMovesHooks(call.rest, false)) return null;
  const common = commonTop(host, call.at);
  const top = common === null ? null : sharedTop(common);
  return top !== null && host.fact("path.stat", { path: call.at, follow: true }).exists ? top : null;
}

/** The words of one `git config`, in its old and its new spelling: what kind of call it is, its flags lowercased, the file it
 * names, `elsewhere` when it writes no repository's shared one, and its other words (key and value, or section names). */
function configRead(args: readonly Word[]): {
  readonly edits: boolean; readonly reads: boolean; readonly section: boolean; readonly writes: boolean;
  readonly elsewhere: boolean; readonly file: Word | null; readonly words: readonly Word[];
} {
  const flags: string[] = [];
  const positional: Word[] = [];
  let file: Word | null = null;
  for (let i = 0; i < args.length; i += 1) {
    const w = args[i];
    const lowered = w.text.toLowerCase();
    if (CONFIG_VALUED.includes(lowered)) {
      i += 1;
      if ((lowered === "-f" || lowered === "--file") && i < args.length) file = args[i];
    } else if (lowered.startsWith("-")) {
      flags.push(lowered);
      const attached = /^(?:--file=|-f)(.+)$/s.exec(w.text);
      if (attached !== null) file = { ...w, text: attached[1] };
    } else {
      positional.push(w);
    }
  }
  const first = positional.length > 0 ? positional[0].text.toLowerCase() : "";
  const sub = CONFIG_SUBCOMMANDS.includes(first) ? first : null;
  const words = sub !== null ? positional.slice(1) : positional;
  return {
    edits: sub === "edit" || flags.some((f) => f === "--edit" || f === "-e"),
    reads: sub === "get" || sub === "list" || flags.some((f) => CONFIG_READS.includes(f)),
    section: sub === "remove-section" || sub === "rename-section" ||
      flags.some((f) => f === "--remove-section" || f === "--rename-section"),
    writes: sub === "set" || sub === "unset" || words.length > 1 ||
      flags.some((f) => f.startsWith("--unset") || f.startsWith("--replace-all") || f.startsWith("--add")),
    elsewhere: flags.some((f) => f === "--global" || f === "--system" || f === "--worktree"),
    file,
    words,
  };
}

/** `shared_checkout._config_misordered`: a `git config` whose key comes before a dash word, so git stops reading
 * options at the key and takes the dash word as the value. A dash word BEFORE the key is an option (fine); a dash
 * word AFTER the key is the misordered form that writes a line into the shared `.git/config`. Git 2.46's subcommand
 * (`git config get --all KEY`) stands before its options and is no key. */
function configMisordered(args: readonly Word[]): boolean {
  let seenKey = false;
  let i = args.length > 0 && CONFIG_SUBCOMMANDS.includes(args[0].text) ? 1 : 0;
  while (i < args.length) {
    const w = args[i];
    if (w.dynamic || w.glob) return false; // can't tell, don't refuse
    const lowered = w.text.toLowerCase();
    if (CONFIG_VALUED.includes(lowered) && !seenKey) {
      i += 2; // skip the option and its value (only before the key)
      continue;
    }
    if (lowered.startsWith("-")) {
      if (seenKey) return true; // flag after key = misordered
    } else {
      if (!seenKey) {
        seenKey = true; // this is the key
      }
    }
    i += 1;
  }
  return false;
}

/** `shared_checkout._pathspec_target`: (anchor, path) for a pathspec this check can judge, path null when the spec is
 * broad, empty, or magic this check will not guess. */
function pathspecTarget(text: string): { readonly anchor: "top" | "cwd"; readonly path: string | null } {
  if (text === "" || text === "." || text === "./" || text === ":/" || text === ":(top)") return { anchor: "cwd", path: null };
  if (text.startsWith(":(top)")) {
    // `rest = text[len(":(top)"):].lstrip("/")`: EVERY leading slash goes, not just one (a `:(top)//src/a.py` is
    // `src/a.py`, as Python reads it).
    const rest = text.slice(":(top)".length).replace(/^\/+/, "");
    // Python builds `rest or None`: an EMPTY string is None, and any other string (even a lone `/`) is kept.
    return { anchor: "top", path: rest === "" ? null : rest };
  }
  if (text.startsWith(":/")) {
    const rest = text.slice(2).replace(/^\/+/, "");
    return { anchor: "top", path: rest === "" ? null : rest };
  }
  if (text.startsWith(":")) return { anchor: "cwd", path: null };
  return { anchor: "cwd", path: text };
}

/** `workclaims.normalize_relpath`: strip `./` and trailing `/`, refuse an absolute path or `..`; null where Python raises. */
function normalizeRelpath(relpath: string): string | null {
  if (relpath === "" || relpath.includes("\u0000") || relpath.startsWith("/")) return null;
  const parts: string[] = [];
  for (const part of relpath.replace(/\\/g, "/").split("/")) {
    if (part === "" || part === ".") continue;
    if (part === "..") return null;
    parts.push(part);
  }
  return parts.length === 0 ? null : parts.join("/");
}

/** `workclaims.parse_path_resource` -> (repo token, relpath) or (null, null). Python splits on the FIRST two colons
 * (`resource.split(":", 2)`), so a relpath that itself holds a colon keeps it; splitting on every colon and requiring
 * exactly three parts would drop such a lease, and a dropped foreign lease is a write into another seat's work. */
function parsePathResource(resource: string): { readonly token: string; readonly path: string } | null {
  if (!resource.startsWith("path:")) return null;
  const at = resource.indexOf(":", "path:".length);
  if (at < 0) return null;
  const token = resource.slice("path:".length, at);
  const relpath = resource.slice(at + 1);
  if (token === "" || relpath === "") return null;
  const path = normalizeRelpath(relpath);
  return path === null ? null : { token, path };
}

/** `workclaims.paths_overlap`: equal, or one an ancestor of the other (not a bare prefix). */
function pathsOverlap(a: string, b: string): boolean {
  return a === b || a.startsWith(b + "/") || b.startsWith(a + "/");
}

/** `workclaims.repo_token(repo)`: `os.path.basename(os.path.realpath(repo))` for a path with a separator, else the name
 * itself. The realpath is the `path.realpath` fact; a token Python would refuse (empty, a colon, a NUL) is null here. */
function repoToken(repo: string, host: Host): string | null {
  if (repo === "" || repo.includes("\u0000")) return null;
  const cleaned = repo.replace(/\/+$/, "");
  let token: string;
  if (cleaned.includes("/")) {
    // `os.path.realpath("")` is the current directory in Python; the caller's cwd is `facts.cwd`, which the rule cannot
    // read here, so an empty `cleaned` uses "/" as `_shared_top`'s resolved top always starts with a separator.
    const real = host.fact("path.realpath", cleaned === "" ? "/" : cleaned) ?? cleaned;
    const trimmed = real.replace(/\/+$/, "");
    const at = trimmed.lastIndexOf("/");
    token = trimmed.slice(at + 1);
  } else {
    token = cleaned;
  }
  if (token === "" || token.includes(":") || token.includes("\u0000")) return null;
  return token;
}

/** One live claims row, as `_live_state` keeps it: `exp_mono` past `now` (`_sweep` drops the others). */
interface LiveRow {
  readonly resource: string;
  readonly path: string;
  readonly holder: Json;
  readonly row: { readonly [key: string]: Json };
}

/** `workclaims._live_state(state, now)`: the rows whose `exp_mono` is past `now`, `_fence` and non-objects dropped. */
function liveState(state: { readonly [resource: string]: Json }, now: number): LiveRow[] {
  const out: LiveRow[] = [];
  for (const resource of Object.keys(state).sort()) {
    if (resource === "_fence") continue;
    const row = state[resource];
    if (typeof row !== "object" || row === null || Array.isArray(row)) continue;
    const exp = (row as { readonly [key: string]: Json }).exp_mono;
    const value = typeof exp === "number" ? exp : exp === undefined ? 0 : Number(exp);
    if (!(value > now)) continue;
    const parsed = parsePathResource(resource);
    if (parsed === null) continue;
    out.push({ resource, path: parsed.path, holder: (row as { readonly [key: string]: Json }).holder ?? null, row: row as { readonly [key: string]: Json } });
  }
  return out;
}

/** `workclaims.format_lease_holder`'s format text, spelled exactly as Python spells it (`"%s (session %s, expires in
 * %ds)"`): the refusal a seat reads is the same sentence whichever engine built it. */
const LEASE_HOLDER = "%s (session %s, expires in %ds)"; // recorded-literal: workclaims.format_lease_holder's own

/** Python's `round(x)` with no `ndigits` on a float: the nearest integer, a tie to EVEN (`Math.round` sends a tie up,
 * so a ledger row expiring in exactly half a second would print a different number under the two engines). */
function pyRound(x: number): number {
  const floor = Math.floor(x);
  const diff = x - floor;
  if (diff > 0.5) return floor + 1;
  if (diff < 0.5) return floor;
  return floor % 2 === 0 ? floor : floor + 1;
}

/** `workclaims.format_lease_holder`: holder, session and remaining TTL, through Python's own format string. */
function formatLeaseHolder(row: { readonly [key: string]: Json }, now: number): string {
  const holder = typeof row.holder === "string" && row.holder !== "" ? row.holder : "unknown";
  const session = typeof row.session === "string" && row.session !== "" ? row.session : "unknown";
  const exp = typeof row.exp_mono === "number" ? row.exp_mono : now;
  const rem = Math.max(0, pyRound(exp - now));
  const parts = [holder, session, String(rem)];
  let at = 0;
  return LEASE_HOLDER.replace(/%d|%s/g, () => parts[at++] ?? "");
}

export function judge(facts: Facts, host: Host): Verdict {
  // `_shared_top` reads `judge.rail_profile` on every call, and `opted_in` reads `work.shared_checkout_projects` every
  // call; both are asked at the same places here, so a call that reaches neither read leaves neither in the fact log.
  const sharedTop = (at: string): string | null => {
    const rail = String(host.fact("setting", "judge.rail_profile") ?? "");
    return host.fact("shared.top", { path: at, rail_profile: rail });
  };
  const room = handRoom(facts, host, sharedTop);
  if (room !== null && room.kind === "refuse") return room;
  const rooms = roomsTaken(facts, host);
  if (rooms !== null) return rooms;
  const address = remoteAddress(facts, host, sharedTop);
  if (address !== null && address.kind === "refuse") return address;
  let unsure = address !== null;
  const verbs = WRITE_VERBS;
  const judged = ["stash", "checkout", "restore", "switch", "reset", "merge", "pull", "rebase", "cherry-pick", "revert", "am", "clean", "config", "update-ref", "add", "commit", "fetch"];
  const calls = host.fact("git.calls", { verbs: [...judged, ...verbs.filter((v) => !judged.includes(v))] });
  if (!Array.isArray(calls)) throw new TypeError("git.calls is not a list of git commands");
  for (const entry of calls) {
    const call = gitCall(entry);
    const args = call.rest.map((w) => w.text);
    if (args.includes("-h") || args.includes("--help")) continue;
    if ((call.verb === "fetch" || call.verb === "pull") && shallows(args)
        && Boolean(host.fact("setting", "shared_checkout.refuse_shallow"))) {
      if (call.at === null) {
        unsure = true;
        continue;
      }
      const common = commonTop(host, call.at);
      const top = common ? sharedTop(common) : null;
      if (top !== null) {
        return {
          kind: "refuse",
          reason:
            "`git " + call.verb + "` with a shallow cut would run in a worktree of " + top + ", the shared checkout: the cut " +
            "lands in its common git directory, so every lane's compose and merge would read a parentless main (12-03: " +
            "unrelated histories, a keeper PAYLOAD_CONFLICT, a 437 CPU-s merge walk). Fetch shallow into a scratch clone " +
            "instead: `git clone --depth 1 <url> <scratch dir>`, or `git init <scratch dir> && git -C <scratch dir> fetch " +
            "--depth 1 <url> <ref>` (shared_checkout.refuse_shallow).",
        };
      }
    }
    if (quitsOnly(call.verb, call.rest)) continue;
    const stop = followedWrite(host, call, args, sharedTop, verbs);
    if (stop !== null) return stop;
    const writes = treeWrites(call.verb, args);
    if (writes === true) {
      if (call.at === null) {
        unsure = true;
        continue;
      }
      const top = sharedTop(call.at);
      if (top !== null) {
        const fast = call.verb === "merge" || call.verb === "pull";
        if (fast && cleanFf(host, top, call.verb, call.rest)) continue;
        if (homeDoor(host, call.at, call.verb, call.rest)) continue;
        return {
          kind: "refuse",
          reason:
            "`git " + call.verb + "` would run in " + top + ", the shared checkout other seats read and land through. Do " +
            "it in your own clone or `fab work` lane." +
            (DISCARDS.includes(call.verb) ? RESTORE_HINT(top) : fast ? FF_HINT(top)
              : RESTORE_DOORS.includes(call.verb) ? DOOR_HINT(top) : "") + EXIT_HINT(call.verb),
        };
      }
      const homeWhy = laneIntoHome(host, call.at, call.verb, call.rest);
      if (homeWhy !== null) return { kind: "refuse", reason: homeWhy };
      continue;
    }
    if (call.verb === "config" && configMisordered(call.rest)) {
      if (call.at === null) {
        unsure = true;
        continue;
      }
      const common = commonTop(host, call.at);
      const top = common ? sharedTop(common) : null;
      if (top !== null) {
        return {
          kind: "refuse",
          reason:
            "`git config` has its key before its option, so git stops reading options at the key and reads the option " +
            "as the value, writing a line into " + top + ", the shared checkout every land pushes through (12-25: a " +
            "misordered `git config` wrote `sparseCheckout = -f` and every git command in every lane died with it). " +
            "The right order is `git config -f FILE KEY [VALUE]`.",
        };
      }
      continue;
    }
    if (call.verb === "config" && configMovesHooks(call.rest, call.rest.some((w) => w.dynamic || w.glob))) {
      if (call.at === null) {
        unsure = true;
        continue;
      }
      const top = sharedTop(call.at) ?? hooksFromLane(host, call, sharedTop);
      if (top !== null) {
        return {
          kind: "refuse",
          reason:
            "`git config` would change which hooks Git runs in " + top + ", the shared checkout every land pushes " +
            "through (11-25: a flipped core.hooksPath stopped every land). Its hooks are the guard install's: " +
            "`fab work install-guard --apply --repo " + top + "`.",
        };
      }
      continue;
    }
    if (call.verb === "update-ref") {
      if (call.at === null) {
        unsure = true;
        continue;
      }
      const top = sharedTop(call.at);
      if (top !== null) {
        const checkedOut = host.fact("git.checked_out_ref", top);
        if (movesCheckedOutRef(checkedOut, args)) {
          return {
            kind: "refuse",
            reason:
              "`git update-ref` would move the branch " + top + " has checked out and leave its tree behind (11-24: a " +
              "20 h stale, dirty shared checkout). The trunk moves it by fast-forward only: `fleet shared-ff --apply`.",
          };
        }
      }
      continue;
    }
    if (call.verb === "add" || call.verb === "commit") {
      if (call.at === null) {
        unsure = true;
        continue;
      }
      const top = sharedTop(call.at);
      if (top === null) continue;
      if (!host.fact("shared.opted_in", { top, projects: settingWords(host) })) continue;
      const claims = host.fact("claims.state");
      if (claims.state === null) {
        unsure = true;
        continue;
      }
      const seat = callerSeat(host);
      const live = liveState(claims.state, claims.now_mono);
      const refused = call.verb === "add"
        ? gitAddCheck(call.at, top, call.rest, live, seat, claims.now_mono, host)
        : gitCommitCheck(call.at, top, call.rest, live, seat, claims.now_mono, host);
      if (refused !== null) return refused;
    }
  }
  return unsure ? { kind: "cannot_decide", why: "shared_checkout: a git command the shell has yet to settle" } : room ?? ABSTAIN;
}

/** `shared_checkout._SHALLOW_OPTS`: the fetch/pull options that cut history. */
const SHALLOW_OPTS: readonly string[] = ["--depth", "--shallow-since", "--shallow-exclude"];

/** `_shallows(args)`: a fetch or pull's own options (before `--`) ask for a shallow cut. */
function shallows(args: readonly string[]): boolean {
  for (const word of args) {
    if (word === "--") return false;
    const eq = word.indexOf("=");
    if (SHALLOW_OPTS.includes(eq < 0 ? word : word.slice(0, eq))) return true;
  }
  return false;
}

/** `_common_top(at)`: `_git.head`'s gitdir, then `_git.common_dir`; the checkout whose `.git` that is, else null. */
function commonTop(host: Host, at: string): string | null {
  const gitdir = host.fact("git.head", at).gitdir;
  if (gitdir === null) return null;
  const common = host.fact("git.common_dir", gitdir);
  const cut = common.lastIndexOf("/");
  if (common.slice(cut + 1) !== ".git") return null;
  return cut <= 0 ? "/" : common.slice(0, cut);
}

/** `settings.get("work.shared_checkout_projects")` as `opted_in` reads it: `_stubbed`/the setting is words. Python's
 * `opted_in` catches `KeyError`/`TypeError` and answers `False`; an unknown key is a host error here (the host refuses
 * it), and a value that is not a list is Python's `TypeError` arm — no words. */
function settingWords(host: Host): readonly string[] {
  const raw = host.fact("setting", "work.shared_checkout_projects");
  if (!Array.isArray(raw)) return [];
  return raw.filter((item): item is string => typeof item === "string").map((item) => item.trim()).filter((item) => item !== "");
}

/** `workclaims.foreign_path_leases` and `active_foreign_path_leases`: the live `path:<token>:*` rows overlapping a target
 * (or any, when `target` is null) held by a seat other than the caller's. */
function foreignLeases(live: readonly LiveRow[], token: string, target: string | null, seat: string | null): LiveRow[] {
  const out: LiveRow[] = [];
  for (const row of live) {
    if (rowTokenOf(row) !== token) continue;
    if (seat !== null && row.holder === seat) continue;
    if (target !== null && !pathsOverlap(row.path, target)) continue;
    out.push(row);
  }
  return out;
}

/** The repo token a live row belongs to: `parse_path_resource` keeps it in the resource, `path:<token>:<relpath>`, and
 * the relpath may hold its own colons (`split(":", 2)`), so the token runs from after `path:` to the NEXT colon. */
function rowTokenOf(row: LiveRow): string {
  if (!row.resource.startsWith("path:")) return "";
  const at = row.resource.indexOf(":", "path:".length);
  return at < 0 ? "" : row.resource.slice("path:".length, at);
}

/** `shared_checkout.caller_seat(call)`: `_seat.of(payload)`'s seat, else the launch's `FLEET_CHAT_NAME`/`MELD_CHAT_NAME`
 * when it is a seat name (`home._SEAT_NAME_RE`), recut to its keeper. `seat.of` and `seat.chat_name` answer both halves. */
function callerSeat(host: Host): string | null {
  const found = host.fact("seat.of");
  if ("seat" in found && typeof found.seat === "string" && found.seat !== "") return found.seat;
  // `environ.get("FLEET_CHAT_NAME") or environ.get("MELD_CHAT_NAME")`: Python reads FLEET_CHAT_NAME, and reads
  // MELD_CHAT_NAME ONLY when the first is empty; the first truthy value wins even when it is not a seat name. Read in
  // that same order, so the fact log is the rung's own read (the fixture compares the log, not just the answer), and a
  // non-seat FLEET_CHAT_NAME is no seat rather than falling through to MELD_CHAT_NAME -- a claimed seat's own rows are
  // skipped, so a wrong seat there is a fail-open on another seat's lease.
  let raw = host.fact("env", "FLEET_CHAT_NAME");
  if (typeof raw !== "string" || raw === "") raw = host.fact("env", "MELD_CHAT_NAME");
  if (typeof raw === "string" && /^[A-Za-z0-9._-]+$/.test(raw)) {
    // `home.keeper_or(raw, session)` recuts to `<seat>.keeper` for the keeper session; that recut needs the state root
    // a rule may not read, so the seat name is asked as the fact that already performs it (`seat.chat_name`), which
    // reads the SAME environment variable and applies the SAME recut.
    const named = host.fact("seat.chat_name");
    return typeof named === "string" && named !== "" ? named : raw;
  }
  return null;
}

/** `_check_pathspecs`: the first foreign lease a pathspec overlaps. `at`, `top`, `live`, `seat`, `now` and `host` are the
 * call's; `verb` names the refusal. */
function checkPathspecs(
  verb: string,
  at: string,
  top: string,
  specs: readonly Word[],
  live: readonly LiveRow[],
  seat: string | null,
  now: number,
  host: Host,
): Verdict | null {
  const token = repoToken(top, host);
  if (token === null) return null;
  const foreignAll = foreignLeases(live, token, null, seat);
  for (const item of specs) {
    const target = pathspecTarget(item.text);
    if (item.dynamic || item.glob || target.path === null) {
      if (foreignAll.length > 0) {
        return {
          kind: "refuse",
          reason:
            "`git " + verb + "` broad/unresolved pathspec '" + item.text + "' in shared checkout " + top + " is refused " +
            "while another seat holds a path lease (" + foreignAll[0].path + " held by " +
            formatLeaseHolder(foreignAll[0].row, now) + ").",
        };
      }
      continue;
    }
    const root = target.anchor === "top" ? top : at;
    const joined = target.path.startsWith("/") ? target.path : root + "/" + target.path;
    const resolved = host.fact("path.realpath", joined) ?? joined;
    if (resolved === top || !resolved.startsWith(top + "/")) {
      if (foreignAll.length > 0) {
        return {
          kind: "refuse",
          reason:
            "`git " + verb + "` covering checkout root in shared checkout " + top + " is refused while another seat holds " +
            "a path lease (" + foreignAll[0].path + " held by " + formatLeaseHolder(foreignAll[0].row, now) + ").",
        };
      }
      continue;
    }
    const rel = relpath(resolved, top);
    if (rel === null) continue;
    const foreign = foreignLeases(live, token, rel, seat);
    if (foreign.length > 0) {
      return {
        kind: "refuse",
        reason:
          "`git " + verb + "` targeting " + item.text + " in shared checkout " + top + " overlaps path lease " +
          foreign[0].path + " held by " + formatLeaseHolder(foreign[0].row, now) + ".",
      };
    }
  }
  return null;
}

/** `os.path.relpath(resolved, top)` for two absolute normalized paths; null where it cannot be said (Python would raise). */
function relpath(path: string, base: string): string | null {
  const split = (value: string) => value.split("/").filter((part) => part !== "");
  const a = split(path);
  const b = split(base);
  let i = 0;
  while (i < a.length && i < b.length && a[i] === b[i]) i += 1;
  const parts: string[] = [];
  for (let j = i; j < b.length; j += 1) parts.push("..");
  for (let j = i; j < a.length; j += 1) parts.push(a[j]);
  return parts.length === 0 ? "." : parts.join("/");
}

/** `_git_add_check`: a broad stage, or a pathspec overlapping a foreign lease. */
function gitAddCheck(
  at: string,
  top: string,
  rest: readonly Word[],
  live: readonly LiveRow[],
  seat: string | null,
  now: number,
  host: Host,
): Verdict | null {
  let broad = false;
  let updateFlag = false;
  const specs: Word[] = [];
  let afterSep = false;
  let i = 0;
  while (i < rest.length) {
    const item = rest[i];
    const text = item.text;
    if (afterSep) {
      specs.push(item);
      i += 1;
      continue;
    }
    if (text === "--") {
      afterSep = true;
      i += 1;
      continue;
    }
    if (text === "-A" || longPrefix(text, "--all", 4) || longPrefix(text, "--no-ignore-removal", 12)) {
      broad = true;
    } else if (text === "-u" || longPrefix(text, "--update", 3)) {
      updateFlag = true;
    } else if (text.startsWith("--")) {
      const eq = text.indexOf("=");
      const name = eq < 0 ? text : text.slice(0, eq);
      if (ADD_VALUED_LONG.includes(name) && eq < 0) i += 1;
    } else if (text.startsWith("-") && text.length > 1) {
      if (text.slice(1).includes("A")) broad = true;
      if (text.slice(1).includes("u")) updateFlag = true;
    } else {
      specs.push(item);
    }
    i += 1;
  }
  if (updateFlag && specs.length === 0) broad = true;
  const token = repoToken(top, host);
  const foreignAll = token === null ? [] : foreignLeases(live, token, null, seat);
  if (broad) {
    if (foreignAll.length > 0) {
      return {
        kind: "refuse",
        reason:
          "`git add` broad staging in shared checkout " + top + " is refused while another seat holds a path lease (" +
          foreignAll[0].path + " held by " + formatLeaseHolder(foreignAll[0].row, now) + "). Stage only your own leased paths.",
      };
    }
    return null;
  }
  return checkPathspecs("add", at, top, specs, live, seat, now, host);
}

/** `_git_commit_check`: a broad commit, or a pathspec overlapping a foreign lease. */
function gitCommitCheck(
  at: string,
  top: string,
  rest: readonly Word[],
  live: readonly LiveRow[],
  seat: string | null,
  now: number,
  host: Host,
): Verdict | null {
  let broad = false;
  const specs: Word[] = [];
  let afterSep = false;
  let i = 0;
  while (i < rest.length) {
    const item = rest[i];
    const text = item.text;
    if (afterSep) {
      specs.push(item);
      i += 1;
      continue;
    }
    if (text === "--") {
      afterSep = true;
      i += 1;
      continue;
    }
    if (text === "--all") {
      broad = true;
    } else if (text.startsWith("--")) {
      const eq = text.indexOf("=");
      const name = eq < 0 ? text : text.slice(0, eq);
      if (COMMIT_VALUED_LONG.includes(name) && eq < 0) i += 1;
    } else if (text.startsWith("-") && text.length > 1) {
      const cluster = text.slice(1);
      for (let idx = 0; idx < cluster.length; idx += 1) {
        const ch = cluster[idx];
        if (ch === "a") broad = true;
        if ("mFCct".includes(ch)) {
          if (idx === cluster.length - 1) i += 1;
          break;
        }
      }
    } else {
      specs.push(item);
    }
    i += 1;
  }
  const token = repoToken(top, host);
  const foreignAll = token === null ? [] : foreignLeases(live, token, null, seat);
  if (broad || specs.length === 0) {
    if (foreignAll.length > 0) {
      const how = broad ? "-a/--all" : "with no pathspec";
      return {
        kind: "refuse",
        reason:
          "`git commit " + how + "` in shared checkout " + top + " is refused while another seat holds a path lease (" +
          foreignAll[0].path + " held by " + formatLeaseHolder(foreignAll[0].row, now) + "). Commit only your own paths.",
      };
    }
    return null;
  }
  return checkPathspecs("commit", at, top, specs, live, seat, now, host);
}

/** A call that could be `git worktree add`: the words `worktree` then `add` in its text. Read before any fact, so a call
 * without them asks nothing new (the recorded parity fact logs this rule replays stay the logs it reads). */
const WORKTREE_ADD = /\bworktree\b[\s\S]*\badd\b/;
/** What `git worktree add [<options>] <path> [<commit-ish>]` asks: its `<path>` word, and whether it forces (`-B` moves a
 * branch that exists and drops what only it held; `-f` takes a branch or room another worktree holds). Null when the call
 * is no add or names no path. */
function worktreeAdd(rest: readonly Word[]): { readonly path: Word; readonly forces: boolean } | null {
  if (rest.length === 0 || rest[0].text !== "add") return null;
  let path: Word | null = null;
  let forces = false;
  for (let i = 1; i < rest.length; i += 1) {
    const w = rest[i];
    if (w.text === "--") {
      if (path === null && i + 1 < rest.length) path = rest[i + 1];
      break;
    }
    if (w.dynamic || w.glob || !w.text.startsWith("-") || w.text === "-") {
      if (path === null) path = w;
      continue;
    }
    if (w.text.startsWith("--")) {
      if (longPrefix(w.text, "--force", 3)) forces = true;
      if (!w.text.includes("=") && longPrefix(w.text, "--reason", 5)) i += 1;
    } else {
      const cluster = w.text.slice(1);
      for (let idx = 0; idx < cluster.length; idx += 1) {
        const ch = cluster[idx];
        if (ch === "f") {
          forces = true;
        } else if (ch === "B") {
          forces = true;
          if (idx === cluster.length - 1) i += 1;
          break;
        } else if (ch === "b") {
          if (idx === cluster.length - 1) i += 1;
          break;
        }
      }
    }
  }
  return path === null ? null : { path, forces };
}

/** `path` made absolute against `at` and cut to its segments, `.` and `..` read as the kernel reads them lexically. */
function segments(path: string, at: string): string[] {
  const out: string[] = [];
  for (const part of (path.startsWith("/") ? path : at + "/" + path).split("/")) {
    if (part === "" || part === ".") continue;
    if (part === "..") out.pop();
    else out.push(part);
  }
  return out;
}

/** One glob segment as a whole-segment RegExp: `*` any run within the segment, `?` one character, the rest literal. */
function segmentGlob(glob: string): RegExp {
  let src = "";
  for (const ch of glob) {
    src += ch === "*" ? "[^/]*" : ch === "?" ? "[^/]" : ch.replace(/[\\^$.|+()[\]{}]/g, "\\$&");
  }
  return new RegExp("^" + src + "$");
}

/** The room directory `path` falls inside under one of `globs`, or null. A glob is matched against consecutive segments
 * anywhere in the path (`*-wt/*`: a segment ending `-wt` and one below it); a leading `/` anchors it at the root. */
function roomOf(path: readonly string[], globs: readonly string[]): string | null {
  for (const glob of globs) {
    const pattern = glob.split("/").filter((p) => p !== "").map(segmentGlob);
    if (pattern.length === 0 || pattern.length > path.length) continue;
    const last = glob.startsWith("/") ? 0 : path.length - pattern.length;
    for (let start = 0; start <= last; start += 1) {
      if (pattern.every((re, k) => re.test(path[start + k]))) return "/" + path.slice(0, start + 1).join("/");
    }
  }
  return null;
}

const WT_ROOM_GLOBS: readonly string[] = ["*-wt/*"];

function handRoom(facts: Facts, host: Host, sharedTop: (at: string) => string | null): Verdict | null {
  if (facts.command === null || !WORKTREE_ADD.test(facts.command)) return null;
  const calls = host.fact("git.calls", { verbs: ["worktree"] });
  if (!Array.isArray(calls)) throw new TypeError("git.calls is not a list of git commands");
  let note: Verdict | null = null;
  for (const entry of calls) {
    const call = gitCall(entry);
    if (call.help) continue;
    const add = worktreeAdd(call.rest);
    if (add === null) continue;
    const claim = "`fab work claim <lane>` makes a room that is held for you.";
    if (add.forces) {
      const common = call.at === null ? null : commonTop(host, call.at);
      if (call.at !== null && (common === null || sharedTop(common) === null)) continue;
      const where = add.path.dynamic || add.path.glob ? "" : " into " + add.path.text;
      return {
        kind: "refuse",
        name: "forced-room",
        reason: "`git worktree add` with -f or -B" + where + " can take or move a branch another room holds, and drop its " +
          "commits. Add it without the force, under a branch name of its own; " + claim,
      };
    }
    const path = add.path;
    if (path.dynamic || path.glob || (call.at === null && !path.text.startsWith("/"))) continue;
    const room = roomOf(segments(path.text, call.at ?? "/"), WT_ROOM_GLOBS);
    if (room === null) continue;
    if (note === null) {
      note = { kind: "note", text: "The room " + path.text + " has no claim, so `fab work gc` may take it once it is clean, pushed and idle. " + claim };
    }
  }
  return note;
}

/** What a script calls to take a folder away or move it. Single files (`os.remove`, `unlink`) are left out: no folder goes by them. */
const SCRIPT_TAKES = /\b(?:rmtree|remove_tree|shutil\.move|os\.rename|os\.removedirs|renameSync|rm(?:dir)?Sync|rm_rf?)\s*[(,]|\.(?:rename|rm)\(|["']rm["']\s*,\s*["']-\w*[rR]/;
/** The same in a shell's words, and what hands words to a shell: both must stand in the script. */
const SCRIPT_SAYS = /\brm\s+-\w*[rR]|\bmv\s|-delete\b/;
const SCRIPT_RUNS = /\b(?:subprocess|popen|system|exec\w*|spawn\w*|qx|sh)\s*[.(`"'{]/;
const SCRIPT_RUNNERS = /^(?:python[\d.]*|node|bun|deno|perl|ruby)$/;
/** A call that could take rooms away, by its words alone: read before any fact, as `WORKTREE_ADD` is. */
const TAKES = new RegExp("\\brm\\b|\\bmv\\b|-delete\\b|" + SCRIPT_TAKES.source);
/** The end of a path that takes in more than one room of a `<repo>-wt` folder, in a script's text: the folder itself, its `seats` (the
 * homes of agents), a pattern over the rooms in either, or a room whose name the script puts in. */
const ROOMS_SAID = /-wt(?:(?:\/(?:seats\/?)?)?(?=["'`\s);|&]|$)|\/(?:seats\/)?(?:[^\s"'`\/;|&){]*[*?[][^\s"'`};|&)]*|\$?\{\w+\}(?=["'`])))/g;
/** The most characters of a path that are read before its `-wt`. */
const PATH_MOST = 512;
/** What prints the names of a folder's rooms for another command to take. */
const LISTERS: readonly string[] = ["ls", "find", "fd", "fdfind", "du", "echo", "printf", "stat", "readlink", "realpath", "basename", "tree"];

/** The rooms folder of which `said` takes in more than one room, or null: the folder itself, its `seats`, and with `open` a room whose
 * name matches that (a pattern, or a name the shell puts in). None: a path into one named room, a folder that is itself a work tree
 * (it holds a `.git`), one in a scratch folder, one whose beginning the shell has yet to settle. */
function manyRooms(host: Host, said: string, cwd: string | null, open: RegExp | null): string | null {
  const path = said.replace(/^(?:~|\$HOME|\$\{HOME\})(?=\/)/, () => String(host.fact("env", "HOME") ?? "/~"));
  if (/^[$`{]/.test(path) || (cwd === null && !path.startsWith("/"))) return null;
  const parts = segments(path, cwd ?? "/");
  const top = parts.findIndex((p) => p.endsWith("-wt"));
  if (top < 0) return null;
  const at = parts[top + 1] === "seats" ? top + 2 : top + 1;
  if (at < parts.length && !(open !== null && open.test(parts[at]))) return null;
  const folder = "/" + parts.slice(0, top + 1).join("/");
  const scratch = [host.fact("setting", "chat.join_temporary_roots"), host.fact("env", "TMPDIR"), host.fact("env", "CLAUDE_CODE_TMPDIR")].flat();
  if (scratch.some((s) => typeof s === "string" && /^\/[^/]/.test(s) && folder.startsWith(s.replace(/\/+$/, "") + "/"))) return null;
  return host.fact("path.stat", folder + "/.git").exists ? null : folder;
}
const PATTERN = /[*?[]/;
const PATTERN_OR_NAME = /[*?[$`{]/;

/** The first answer that is not null. */
function firstOf<T>(items: readonly T[], read: (item: T) => string | null): string | null {
  for (const item of items) {
    const found = read(item);
    if (found !== null) return found;
  }
  return null;
}

/** The words of `command` that it deletes with all they hold, or moves: `rm -r`, `mv` (not its goal), and where a `find` that deletes starts. */
function wordsTaken(command: ShellCommand): readonly ShellReadWord[] {
  const { program, args } = command;
  if (program === "find" || program === "fd" || program === "fdfind") {
    const does = args.map((w) => w.text);
    const runs = does.findIndex((t) => /^-(?:exec|execdir|ok|okdir|x|X)$|^--exec(?:-batch)?$/.test(t));
    if (!does.includes("-delete") && !(runs >= 0 && /\b(?:rm|mv)\b|rmtree/.test(does.slice(runs + 1).join(" ")))) return [];
    if (program !== "find") return args.slice(0, runs < 0 ? args.length : runs).filter((w) => !w.text.startsWith("-"));
    const from = args.findIndex((w) => !/^-(?:[HLP]|O\d*)$/.test(w.text));
    const to = args.findIndex((w, i) => i >= from && /^[-(!]/.test(w.text));
    const starts = args.slice(from, to < 0 ? args.length : to);
    return starts.length > 0 ? starts : [{ text: ".", dynamic: false, glob: false, literal_prefix: null, split: false }];
  }
  if (program !== "rm" && program !== "mv") return [];
  const named: ShellReadWord[] = [];
  let whole = program === "mv";
  let into = false;
  for (let i = 0; i < args.length; i += 1) {
    const text = args[i].text;
    if (text === "--") {
      named.push(...args.slice(i + 1));
      break;
    }
    if (args[i].dynamic || !text.startsWith("-") || text === "-") named.push(args[i]);
    else if (program === "rm") whole = whole || (text.startsWith("--") ? longPrefix(text, "--recursive", 5) : /[rR]/.test(text));
    else if (/^-[^-]*t$/.test(text) || text === "--target-directory") {
      into = true;
      i += 1;
    } else if (/^-[^-]*t.|^--target-directory=/.test(text)) into = true;
  }
  return !whole ? [] : program === "mv" && !into ? named.slice(0, -1) : named;
}

function roomsNamed(facts: Facts, host: Host): string | null {
  const said = facts.command;
  if (said === null || !TAKES.test(said) || !(/-wt(?![\w.-])/.test(said) || /-wt(?:\/seats)?\/?$/.test(facts.cwd ?? "") ||
      (said.includes("..") && /-wt\//.test(facts.cwd ?? "")))) return null;
  const read = host.fact("shell.parse");
  const { commands } = read;
  const inText = (text: string): string | null => firstOf([...text.matchAll(ROOMS_SAID)], (m) => {
    const before = /[^\s"'`=,()|;&]*$/.exec(text.slice(Math.max(0, m.index - PATH_MOST), m.index))?.[0] ?? "";
    return manyRooms(host, before + m[0], facts.cwd, PATTERN_OR_NAME);
  });
  const many = (w: ShellReadWord, c: ShellCommand, each = false): string | null =>
    firstOf(c.cwds?.length ? c.cwds : [c.cwd], (cwd) =>
      manyRooms(host, w.text, cwd, each ? PATTERN_OR_NAME : w.glob || w.literal_prefix !== null ? PATTERN : null)) ?? (w.dynamic ? inText(w.text) : null);
  const here: ShellReadWord = { text: ".", dynamic: false, glob: false, literal_prefix: null, split: false };
  // What a command prints, and what a variable was given, of a rooms folder's names.
  const printed = (): string | null => firstOf(commands.filter((c) => LISTERS.includes(c.program)), (c) => {
    const words = c.args.filter((w) => !w.text.startsWith("-"));
    return firstOf(words.length > 0 || c.program !== "ls" ? words : [here], (w) => many(w, c));
  });
  const kept = (): string | null => firstOf(read.assigned.filter((w) => /[`(*]/.test(w.text)), (w) => inText(w.text));
  const given = (w: ShellReadWord): string | null => (!w.dynamic ? null : /[`(]/.test(w.text) ? printed() : kept());
  for (const [k, c] of commands.entries()) {
    const taken = wordsTaken(c);
    const fed = c.wrapped.includes("xargs") && (c.program === "rm" || c.program === "mv");
    const loops = read.loop_bodies.filter((b) => b.first <= k && k < b.end);
    // A loop over names written out takes each room by its name; any other is given them.
    const open = fed || loops.some((b) => b.items === null || b.items.some((w) => w.dynamic || w.glob));
    const found = firstOf(taken, (w) => many(w, c, open) ?? (w.split ? given(w) : null)) ??
      (fed ? printed() ?? kept() : !taken.some((w) => w.dynamic || w.literal_prefix !== null) ? null
        : firstOf(loops, (b) => (b.items === null ? printed() ?? kept() : firstOf(b.items, (w) => many(w, commands[b.first]) ?? given(w)))));
    if (found !== null) return found;
  }
  // A script this call writes and then runs is read as one it runs.
  const written = commands.filter((c, k) => c.stdin_body !== null && c.redirects.some(([op, to]) => op.startsWith(">") &&
    commands.slice(k + 1).some((next) => SCRIPT_RUNNERS.test(next.program) && next.args.some((w) => w.text === to.text))));
  return firstOf([...read.scripts.map(([, text]) => text), ...written.map((c) => c.stdin_body?.[0] ?? "")], (text) =>
    SCRIPT_TAKES.test(text) || (SCRIPT_SAYS.test(text) && SCRIPT_RUNS.test(text)) ? inText(text) : null);
}

function roomsTaken(facts: Facts, host: Host): Verdict | null {
  const rooms = roomsNamed(facts, host);
  return rooms === null ? null : {
    kind: "refuse",
    name: "rooms",
    reason:
      "This would take away rooms in " + rooms + " that nobody has read: every work folder there may hold an agent's unsaved work, " +
      "and the homes of agents stand among them (12-30, 3:14 PM PT: a script took 1,117 folders and the rooms of 22 agents in 58 " +
      "seconds). For one room: `fab work release LANE`. For all that are finished: `fab work gc` lists them, `fab work gc --apply` " +
      "takes them. Both read a room before they take it. Inside one room, name it: `rm -rf " + rooms + "/LANE/target` goes through.",
  };
}

/** A call that could change a remote's address. Read before any fact, as `WORKTREE_ADD` is. */
const ADDRESS_WORDS = /\bremote\b|insteadof|\burl\./i;
const REMOTE_EDITS: readonly string[] = ["add", "set-url", "rename", "remove", "rm"];

/** What a call does to the addresses git pushes to: the remotes it changes by name, or `every` (an address rewrite reaches
 * them all); `open`: a word the shell has yet to settle says which. `file`: the one config it names for that. */
interface AddressEdit {
  readonly names: readonly string[];
  readonly every: boolean;
  readonly open: boolean;
  readonly file: Word | null;
}

/** `git remote add|set-url|rename|remove`; null for every form that moves no address. */
function remoteEdit(rest: readonly Word[]): AddressEdit | null {
  const words: Word[] = [];
  for (let i = 0; i < rest.length; i += 1) {
    const w = rest[i];
    if (w.dynamic || !w.text.startsWith("-")) words.push(w);
    else if (words[0]?.text === "add" && ["-t", "--track", "-m", "--master"].includes(w.text)) i += 1;
  }
  const [verb, name] = words;
  if (verb === undefined || name === undefined || !(verb.dynamic || REMOTE_EDITS.includes(verb.text))) return null;
  // git itself stops an `add` of a name that stands, so one the shell has yet to settle moves nothing.
  if (verb.text === "add" && name.dynamic) return null;
  const open = verb.dynamic || name.dynamic;
  return { names: open ? [] : [name.text], every: false, open, file: null };
}

/** `git config` on `remote.NAME.url|pushurl`, `url.*.insteadOf|pushInsteadOf` or a section that holds one; null for a read, any
 * other key, and a file that is no repository's shared one. */
function configEdit(rest: readonly Word[]): AddressEdit | null {
  const { edits, reads, section, writes, elsewhere, file, words } = configRead(rest);
  if (edits || reads || !(section || writes) || elsewhere) return null;
  const names: string[] = [];
  let every = false;
  let open = false;
  for (const w of section ? words.slice(0, 2) : words.slice(0, 1)) {
    const remote = (section ? /^remote\.(.+)$/is : /^remote\.(.+)\.(?:url|pushurl)$/is).exec(w.text);
    if ((section ? /^url\./i : /^url\..*\.(push)?insteadof$/is).test(w.text)) every = true;
    // An unsettled key is another's when its settled start says so (`branch.$b.remote`).
    else if (w.dynamic) open = open || /^(remote|url)\./i.test(w.text) || !/^[\w-]+\./.test(w.text);
    else if (remote !== null) names.push(remote[1]);
  }
  return names.length > 0 || every || open ? { names, every, open, file } : null;
}

function remoteAddress(facts: Facts, host: Host, sharedTop: (at: string) => string | null): Verdict | null {
  if (facts.command === null || !ADDRESS_WORDS.test(facts.command)) return null;
  const calls = host.fact("git.calls", { verbs: ["remote", "config"] });
  if (!Array.isArray(calls)) throw new TypeError("git.calls is not a list of git commands");
  let unsure = false;
  for (const entry of calls) {
    const call = gitCall(entry);
    const asked = call.help ? null : call.verb === "remote" ? remoteEdit(call.rest) : configEdit(call.rest);
    if (asked === null) continue;
    for (const place of call.places) {
      let at = place;
      if (asked.file !== null) {
        const own = asked.file.text.startsWith("/");
        at = asked.file.dynamic || asked.file.glob || (!own && place === null) ? null
          : host.fact("path.realpath", own ? asked.file.text : place + "/" + asked.file.text);
      }
      if (at === null) {
        unsure = true;
        continue;
      }
      const common = commonTop(host, at);
      const top = common !== null && (asked.file === null || at === common + "/.git/config") ? sharedTop(common) : null;
      if (top === null) continue;
      const held = asked.names.length > 0 ? host.fact("git.remotes", top) : [];
      // A folder that is not there is one this command makes first, or git stops: its parents do not say whose it is.
      const there = host.fact("path.stat", { path: at, follow: true }).exists;
      if (!there || !(asked.every || asked.names.some((name) => held?.includes(name)))) {
        unsure = unsure || !there || asked.open || held === null;
        continue;
      }
      const cdClause = call.places.length > 1 || place !== call.at
        ? " A `cd` before it that fails leaves you here: write `cd LANE && git status`, or `git -C <the folder it prints> status`."
        : "";
      return {
        kind: "refuse",
        name: "address",
        reason:
          "`git " + call.verb + "` would change a remote's address in " + top + "/.git/config, which every work folder of " + top +
          " shares: the next push from any of them would go there (12-30: for nine minutes fleet's origin was another " +
          "repository's address, one push away from private code in the wrong place). Work on another repository in ITS " +
          "checkout: `fab work claim LANE --repo /path/of/that/repository`. A turned address of THIS checkout is put back by " +
          "fleet-demokd-expert, not by any command: `fleet dm fleet-demokd-expert -- <what happened>`." + cdClause,
      };
    }
  }
  return unsure ? { kind: "cannot_decide", why: "shared_checkout: a remote's address in a place or under a name the shell has yet to settle" } : null;
}

/** `git checkout` and `git switch` options that name the branch they make, and the detaching ones. */
const MAKES: { readonly [verb: string]: readonly string[] } = {
  checkout: ["-b", "-B", "--orphan"],
  switch: ["-c", "-C", "--create", "--force-create", "--orphan"],
};
const DETACHES: readonly string[] = ["-d", "--detach"];
const QUIET: readonly string[] = ["-q", "--quiet"];

/** The trunk door of a home that is also the shared checkout: exactly `git switch|checkout --detach <trunk>`, no force.
 * Git keeps every changed file or stops, and the home leaves an old lane that the guard would otherwise hold it on. On its
 * trunk's own branch it stays there, where `fleet shared-ff` keeps it fresh. */
function homeDoor(host: Host, at: string, verb: string, rest: readonly Word[]): boolean {
  if ((verb !== "switch" && verb !== "checkout") || rest.some((w) => w.dynamic || w.glob)) return false;
  const words = rest.map((w) => w.text).filter((w) => !QUIET.includes(w));
  if (words.length !== 2 || !DETACHES.includes(words[0])) return false;
  return host.fact("seat.home", { path: at, act: "door", word: words[1], verb }) !== null;
}

/** What a checkout or switch would put here: the branch it makes or names, or null when it names none (a detach, a path
 * restore, a word the shell has yet to settle). */
function branchAsked(verb: string, rest: readonly Word[]): { readonly act: "attach" | "create"; readonly word: string } | null {
  const makes = MAKES[verb] ?? [];
  let track = false;
  const named: string[] = [];
  for (let i = 0; i < rest.length; i += 1) {
    const w = rest[i];
    if (w.dynamic || w.glob || DETACHES.includes(w.text)) return null;
    const eq = w.text.startsWith("--") ? w.text.indexOf("=") : -1;
    const flag = eq < 0 ? w.text : w.text.slice(0, eq);
    if (makes.includes(flag)) {
      const name = eq >= 0 ? w.text.slice(eq + 1) : i + 1 < rest.length && !rest[i + 1].dynamic ? rest[i + 1].text : "";
      return name === "" ? null : { act: "create", word: name };
    }
    if (w.text === "--") return null;
    if (flag === "-t" || flag === "--track") track = true;
    else if (w.text === "-" || !w.text.startsWith("-")) named.push(w.text);
  }
  if (named.length !== 1) return null;
  // `--track <remote>/<branch>` makes <branch>.
  return track ? { act: "create", word: named[0].slice(named[0].indexOf("/") + 1) } : { act: "attach", word: named[0] };
}

/** `shared_checkout.home_projects`: a lane put into a registered seat's home refuses, naming the command that makes the
 * lane its own room. With a lane in it the home never moves to fresh main, and what is read or built there is old code. */
function laneIntoHome(host: Host, at: string, verb: string, rest: readonly Word[]): string | null {
  if (verb !== "checkout" && verb !== "switch") return null;
  const asked = branchAsked(verb, rest);
  if (asked === null) return null;
  const found = host.fact("seat.home", { path: at, act: asked.act, word: asked.word, verb });
  if (found === null || found.lane === null) return null;
  const own = asked.act === "create" || found.lane.startsWith("lane/");
  const room = (found.lane.startsWith("lane/") ? found.lane.slice("lane/".length) : found.lane).replace(/[^A-Za-z0-9._-]+/g, "-").replace(/^[-.]+/, "").slice(0, 64);
  return "`git " + verb + "` would put the branch " + found.lane + " into " + found.home + ", " + found.seat + "'s home. A home is no " +
    "workplace: with a lane in it the home can never move to fresh main, and the next work there starts from old code. " +
    "Give it a room: `fab work claim " + room + "`, then " + (own ? "work" : "`git " + verb + "` it") + " in the folder it prints. " +
    "(`git switch --detach origin/main`, reads, fetches and commits of what is already here pass: shared_checkout.home_projects.)";
}
