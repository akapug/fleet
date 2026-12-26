// Work-in-progress and new-work evidence at the spawn door, ADVISORY by default (`spawn.wip_mode`: advise | refuse).
//
// A build or fix spawn (`classbrief.agent_types`) gets ONE note (advise) or, under `spawn.wip_mode = refuse`, a refusal:
// 1. new work: a brief with no PRIOR-ART line shows no predecessor search; PRIOR-ART none-found owes the owner's clearance
//    (`OWNER-CLEARED-NEW: <chat row or word id>`); a PRIOR-ART line naming a predecessor owes where it stopped
//    (`| stopped: <why/where>`). `spawn.new_work_needs_owner_clearance` false turns this half off. The brief's text is
//    guidance, not a verified owner decision: that is why advise is the default.
// 2. unlanded work, when the brief names a `spawn.wip_repos` checkout: the count, the oldest and the seat's own of its lanes not on main by ancestry (`lanes.unlanded`,
//    one for-each-ref held `spawn.wip_cache_s`, read behind the call in advise mode), older than `spawn.wip_lane_age_h`, less the lanes the rescue verdicts file
//    settles (`spawn.wip_verdicts_path`, a SUPERSEDED-BY or MERGED-FORWARD row), less the lanes main already holds by
//    content (`lanes.content_landed`, tools/prior-art's merge-tree test). The seat charged is the one the front proved for
//    the call's key, never the payload's `seat`. With no proof, advise names the lanes of the seat the session's record gives
//    (`seat.of`): words only, never a refusal. The note names the oldest outstanding lanes, as data.
// Refuse mode refuses only on complete evidence: a fresh lane read (`cache_s` 0 in that mode), uncut, the verdicts file
// read, and more than the bound of the seat's (or project's) lanes judged outstanding by content. Any weaker evidence, or a
// brief whose RESCUE or PRIOR-ART line names an unlanded lane it continues, is a note.
import type { Facts, Host, Json, RungDescriptor, UnlandedLane, Verdict } from "../host.d.ts";

export const descriptor: RungDescriptor = {
  id: "spawn-wip",
  events: ["PreToolUse:Agent", "PreToolUse:Task"],
  phase: "judge",
  cost: "cheap",
  facts: [
    "payload:tool_input", "payload:cwd", "env:HOME",
    "setting:classbrief.agent_types", "setting:spawn.wip_mode", "setting:spawn.wip_seat_max", "setting:spawn.wip_project_max",
    "setting:spawn.wip_lane_age_h", "setting:spawn.wip_repos", "setting:spawn.wip_base", "setting:spawn.wip_refs",
    "setting:spawn.wip_cache_s", "setting:spawn.wip_git_s", "setting:spawn.wip_stale_s", "setting:spawn.wip_verdicts_path",
    "setting:spawn.wip_settled_verdicts", "setting:spawn.wip_name_max", "setting:spawn.new_work_needs_owner_clearance",
    "lanes.unlanded", "lanes.content_landed", "seat.of",
  ],
};

const TAG = "[fleet spawn-wip]";
const ABSTAIN: Verdict = { kind: "abstain" };
const OWNER_WORDS = "new work policy: new work requires 1) exhaustive search and evaluation of predecessor attempts, and 2) owner clearance";
const RESCUE = /(?<![^\n])[ \t]*(?:[-*][ \t]+)?`?RESCUE`?[ \t]*:[ \t]*([^\n]*)/giu;
const PRIOR_ART = /(?<![^\n])[ \t]*(?:[-*][ \t]+)?`?PRIOR-ART`?[ \t]*:[ \t]*([^\n]*)/giu;
/** The label inside a line, as rules/class_brief.ts reads it. */
const PRIOR_ART_INLINE = /(?<![A-Za-z0-9_-])PRIOR-ART`?[ \t]*:[ \t]*((?:(?!(?<=[ \t])(?!PRIOR-ART)[A-Z][A-Z-]{2,}:)[^\n])*)/gu;
const OWNER_CLEARED = /(?<![^\n])[ \t]*(?:[-*][ \t]+)?`?OWNER-CLEARED-NEW`?[ \t]*:[ \t]*([^\n]*)/giu;
const OPS_LINE = /(?<![^\n])[ \t]*(?:[-*][ \t]+)?`?OPS`?[ \t]*:[ \t]*\S/iu;
const OPS_INLINE = /(?<![A-Za-z0-9_-])OPS`?[ \t]*:[ \t]*\S/u;
const NONE_FOUND = /^none-found(?![\p{L}\p{N}_-])/iu;
const STOPPED = /(?<![\p{L}\p{N}_-])stopped[ \t]*:[ \t]*(?![ \t]*(?:<|$|\||todo(?![\p{L}\p{N}_])|tbd(?![\p{L}\p{N}_])))[^|\n]*[\p{L}\p{N}]/iu;
const PLACEHOLDER = /^(?:todo|tbd|none|n\/?a|pending|\.{2,}|\u2026)(?![\p{L}\p{N}_])/iu;
const SWITCHES = "(settings spawn.wip_mode advise|refuse; spawn.wip_seat_max, spawn.wip_project_max, 0 is off; spawn.new_work_needs_owner_clearance)";

type Inputs = { readonly [key: string]: Json };

function num(host: Host, key: string, fallback: number): number {
  const v = host.fact("setting", key);
  return typeof v === "number" && Number.isFinite(v) ? v : fallback;
}

function text(host: Host, key: string): string {
  const v = host.fact("setting", key);
  return typeof v === "string" ? v.trim() : "";
}

function words(host: Host, key: string): string[] {
  const v = host.fact("setting", key);
  if (typeof v === "string") return v.trim() ? [v.trim()] : [];
  if (!Array.isArray(v)) return [];
  const out: string[] = [];
  for (const w of v) if (typeof w === "string" && w.trim() !== "") out.push(w.trim());
  return out;
}

/** `~` and `~/...` from the caller's HOME; null when that cannot be said or the path is not absolute. */
function expand(host: Host, path: string): string | null {
  let p = path;
  if (p === "~" || p.startsWith("~/")) {
    const home = host.fact("env", "HOME");
    if (typeof home !== "string" || !home.startsWith("/")) return null;
    p = home.replace(/\/+$/, "") + p.slice(1);
  }
  return p.startsWith("/") ? p.replace(/\/+$/, "") : null;
}

function basename(path: string): string {
  const parts = path.split("/").filter((s) => s !== "");
  return parts.length ? parts[parts.length - 1] : "";
}

/** The first configured checkout the brief names (its path or its directory name), else the one the call runs in. */
function namedRepo(host: Host, brief: string): string | null {
  const repos: string[] = [];
  for (const raw of words(host, "spawn.wip_repos")) {
    const repo = expand(host, raw);
    if (repo !== null) repos.push(repo);
  }
  for (const repo of repos) {
    const name = basename(repo);
    if (brief.includes(repo) || (name !== "" && brief.includes(name))) return repo;
  }
  const cwd = host.fact("payload", "cwd");
  if (typeof cwd === "string") {
    for (const repo of repos) {
      if (cwd === repo || cwd.startsWith(repo + "/")) return repo;
    }
  }
  return null;
}

function lineAnswers(re: RegExp, brief: string): string[] {
  const out: string[] = [];
  re.lastIndex = 0;
  for (;;) {
    const m = re.exec(brief);
    if (m === null) return out;
    out.push(m[1].trim());
  }
}

/** A real answer: not empty, not a `<...>` placeholder, not TODO/TBD/none/n/a. */
function answered(value: string): boolean {
  const v = value.replace(/^[`'"]+|[`'"]+$/g, "").trim();
  return v !== "" && !v.startsWith("<") && !PLACEHOLDER.test(v);
}

/** What the brief owes under the owner's new-work rule, each as one sentence naming the accepted form. */
function newWorkOwed(brief: string): string[] {
  const owed: string[] = [];
  const starts = lineAnswers(PRIOR_ART, brief).filter((a) => a !== "");
  const prior = starts.length ? starts : lineAnswers(PRIOR_ART_INLINE, brief).filter((a) => a !== "");
  if (prior.length === 0) {
    if (!OPS_LINE.test(brief) && !OPS_INLINE.test(brief)) {
      owed.push("no PRIOR-ART line, so no predecessor search is shown: `PRIOR-ART: <sha:path:line or lane> | stopped: <why/where>` per predecessor, or `PRIOR-ART: none-found <the sweep run>` with `OWNER-CLEARED-NEW: <the owner's chat row or word id>`.");
    }
    return owed;
  }
  if (prior.some((a) => NONE_FOUND.test(a)) && !lineAnswers(OWNER_CLEARED, brief).some(answered)) {
    owed.push("PRIOR-ART says none-found, so this is new work and needs the owner's clearance: `OWNER-CLEARED-NEW: <the owner's chat row or word id that cleared creating it new>`.");
  }
  const silent = prior.filter((a) => !NONE_FOUND.test(a) && !STOPPED.test(a));
  if (silent.length > 0) {
    owed.push("each predecessor a PRIOR-ART line names owes where it stopped, one line per predecessor: " +
      "`PRIOR-ART: <sha:path:line or lane> | stopped: <why it stopped, or where>` (lacking: " +
      silent.map((a) => a.slice(0, 60)).join("; ") + ").");
  }
  return owed;
}

/** The seat the session's record names (the `[fleet state]` line's reader), or "" when it names none. */
function seatName(host: Host): string {
  const of = host.fact("seat.of");
  return !("not_moved" in of) && typeof of.seat === "string" ? of.seat.trim() : "";
}

/** The absolute verdicts path the fact settles lanes by, or why none can be read. */
function verdictsPath(host: Host): { readonly path: string; readonly why: string | null } {
  const raw = text(host, "spawn.wip_verdicts_path");
  if (raw === "") return { path: "", why: "spawn.wip_verdicts_path is empty" };
  const path = expand(host, raw);
  if (path === null) return { path: "", why: "spawn.wip_verdicts_path " + raw + " is not absolute" };
  return { path, why: null };
}

/** The words a RESCUE or PRIOR-ART line could name a lane by (its name, or a 7+ hex prefix of its tip), in order. */
function laneWords(brief: string): string[] {
  const out: string[] = [];
  for (const re of [RESCUE, PRIOR_ART, PRIOR_ART_INLINE]) {
    for (const answer of lineAnswers(re, brief)) {
      for (const word of answer.split(/[\s,;|()`'"<>]+/)) {
        for (const part of word.split(":")) {
          const w = part.replace(/^origin\//, "").replace(/[.]+$/, "");
          if (w !== "") out.push(w);
        }
      }
    }
  }
  return out;
}

function ageH(read: number, lane: UnlandedLane): number {
  return (read - lane.epoch) / 3600;
}

function listed(read: number, lanes: readonly UnlandedLane[]): string {
  return lanes.map((l) => l.lane + " (tip " + l.tip.slice(0, 10) + ", " + Math.floor(ageH(read, l)) + " h)").join("; ");
}

interface Wip {
  readonly refuse: string | null;
  readonly note: string | null;
}

const NO_WIP: Wip = { refuse: null, note: null };

function wip(host: Host, brief: string, refuseMode: boolean): Wip {
  const seatMax = num(host, "spawn.wip_seat_max", 0);
  const projectMax = num(host, "spawn.wip_project_max", 0);
  if (seatMax <= 0 && projectMax <= 0) return NO_WIP;
  const repo = namedRepo(host, brief);
  if (repo === null) return NO_WIP;
  const base = text(host, "spawn.wip_base") || "origin/main";
  const seconds = num(host, "spawn.wip_git_s", 3);
  const verdicts = verdictsPath(host);
  const cacheS = refuseMode ? 0 : num(host, "spawn.wip_cache_s", 300);
  const minAgeH = num(host, "spawn.wip_lane_age_h", 12);
  const nameMax = Math.max(1, num(host, "spawn.wip_name_max", 3));
  const got = host.fact("lanes.unlanded", {
    at: repo,
    base,
    refs: text(host, "spawn.wip_refs") || "refs/remotes/origin/lane/",
    seconds,
    cache_s: cacheS,
    min_age_h: minAgeH,
    verdicts: verdicts.path,
    settle: words(host, "spawn.wip_settled_verdicts"),
    name_max: nameMax * 3,
    // Refuse mode judges every lane the seat bound counts; advise only the ones it would name.
    mine_max: refuseMode ? 100000 : nameMax * 3,
    words: laneWords(brief),
    // A name, not a proof: whose lanes advise may name. Refuse mode never passes it.
    own: refuseMode ? "" : seatName(host),
  });
  if ("unread" in got) return { refuse: null, note: "the unlanded lanes of " + repo + " are UNKNOWN (" + got.unread + ")." };
  const staleS = num(host, "spawn.wip_stale_s", 3600);
  if (got.stale_why !== null && got.age_s > staleS) {
    return { refuse: null, note: "the lane read of " + repo + " is " + Math.floor(got.age_s) + " s old (" + got.stale_why + "); not counted." };
  }
  const settledWhy = verdicts.why !== null ? verdicts.why : got.verdicts_why;
  const seat = got.seat;
  const seatOver = seat !== null && seatMax > 0 && got.mine_n > seatMax;
  const projectOver = projectMax > 0 && got.owed_n > projectMax;
  if (!seatOver && !projectOver) return NO_WIP;

  const pool = seatOver ? got.mine : got.oldest;
  const poolN = seatOver ? got.mine_n : got.owed_n;
  const ask = refuseMode && seatOver ? pool : pool.slice(0, nameMax * 3);
  // Advise waits for no git: the judgments kept answer, and the missing ones are judged behind the call.
  const behind = !refuseMode && cacheS > 0;
  const content = host.fact("lanes.content_landed", { at: repo, base, tips: ask.map((l) => l.tip), seconds, behind });
  const landed: Set<string> = new Set(content.landed);
  const checked: Set<string> = new Set(content.checked);
  const outstanding = pool.filter((l) => checked.has(l.tip) && !landed.has(l.tip));
  const landedCount = pool.filter((l) => landed.has(l.tip)).length;
  // Behind, an unjudged lane is named too (not known on main): the first note after a start still names the oldest.
  const named = (behind ? pool.filter((l) => !landed.has(l.tip)) : outstanding).slice(0, nameMax);
  const counts: string[] = [];
  if (seatOver) counts.push(seat + " wrote the tips of " + got.mine_n);
  if (projectOver) {
    const yours = !refuseMode && !seatOver && got.mine.length > 0
      ? ", " + got.mine_n + " of them yours, oldest " + listed(got.read_epoch, got.mine.slice(0, 1)) : "";
    counts.push(basename(repo) + " holds " + got.owed_n + yours);
  }
  const contentSaid = "by ancestry less settled verdicts; of " + checked.size + " judged by content, " + landed.size +
    " are already on main" + (content.why ? " (" + content.why + ")" : "");
  // Content settles it under the bound: even if every unjudged lane were outstanding, the seat's remaining lanes are
  // within its bound and the project is within its own, so there is nothing to finish first.
  if (!projectOver && poolN - landedCount <= seatMax) return NO_WIP;
  const continued = got.continued;
  const body = "unlanded lanes older than " + minAgeH + " h: " + counts.join("; ") + " (" + contentSaid + ")" +
    (named.length ? ". Oldest outstanding: " + listed(got.read_epoch, named) : "") +
    (continued !== null ? ". This brief continues " + continued.lane + " (tip " + continued.tip.slice(0, 10) + ")" :
      ". Before new work, continue one (merge main into it, queue its land, brief it with `RESCUE: <lane>`) or settle it with a row in " +
      (expand(host, text(host, "spawn.wip_verdicts_path")) || "spawn.wip_verdicts_path") + " (lane, tip, SUPERSEDED-BY or MERGED-FORWARD, evidence)") +
    "." + (settledWhy !== null ? " Verdicts unread: " + settledWhy + "." : "") + (refuseMode && seat === null && seatMax > 0 ? " The calling seat is unproven, so its own lanes went uncounted." : "");
  const completeBase = got.fresh && !got.partial && settledWhy === null;
  const confirmedOver = seatOver && outstanding.length > seatMax;
  if (refuseMode && completeBase && confirmedOver && continued === null) return { refuse: body, note: null };
  return { refuse: null, note: body };
}

export function judge(_facts: Facts, host: Host): Verdict {
  const raw = host.fact("payload", "tool_input");
  const inputs: Inputs = raw !== null && typeof raw === "object" && !Array.isArray(raw) ? (raw as Inputs) : {};
  const kind = typeof inputs.subagent_type === "string" ? inputs.subagent_type : "";
  if (!words(host, "classbrief.agent_types").includes(kind)) return ABSTAIN;
  const brief = (typeof inputs.description === "string" ? inputs.description : "") + "\n" +
    (typeof inputs.prompt === "string" ? inputs.prompt : "");
  const refuseMode = text(host, "spawn.wip_mode") === "refuse";
  const fresh = host.fact("setting", "spawn.new_work_needs_owner_clearance") === false ? [] : newWorkOwed(brief);
  const held = wip(host, brief, refuseMode);
  const parts: string[] = [];
  if (fresh.length) parts.push("new work (" + OWNER_WORDS + "): " + fresh.join(" "));
  if (held.refuse !== null) parts.push(held.refuse);
  if (held.note !== null) parts.push(held.note);
  if (parts.length === 0) return ABSTAIN;
  if (refuseMode && (fresh.length > 0 || held.refuse !== null)) {
    return { kind: "refuse", reason: TAG + " REFUSED before send: " + parts.join("\n") + "\n" + SWITCHES, name: "spawn-wip" };
  }
  return { kind: "note", text: TAG + " NOTE" + (refuseMode ? "" : " (advise)") + ": " + parts.join("\n") + "\n" + SWITCHES };
}
