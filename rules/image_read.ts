import type { Facts, Host, Json, PathStat, RungDescriptor, Verdict } from "../host.d.ts";

export const descriptor: RungDescriptor = {
  id: "image-read",
  events: [
    "PreToolUse:Read",
    "PreToolUse:read_file",
    "PreToolUse:view_file",
  ],
  phase: "judge",
  cost: "cheap",
  facts: [
    "setting:judge.no_image_seats",
    "payload:tool_input",
    "env:HOME",
    "seat.of",
    "seat.chat_name",
    "seat.record",
    "path.stat",
  ],
};

const ABSTAIN: Verdict = { kind: "abstain" };
const FILE_TOOLS: readonly string[] = ["Read", "read_file", "view_file"];
const PATH_KEYS: readonly string[] = ["file_path", "Path", "AbsolutePath", "path"];
const IMAGE_EXTS: readonly string[] = [".png", ".jpg", ".jpeg", ".gif", ".webp"];

function isObject(value: Json | undefined): value is { readonly [key: string]: Json } {
  return value !== null && value !== undefined && typeof value === "object" && !Array.isArray(value);
}

function settingWords(host: Host, key: string): readonly string[] {
  const value = host.fact("setting", key);
  if (typeof value === "string") {
    const trimmed = value.trim().toLowerCase();
    return trimmed ? [trimmed] : [];
  }
  if (!Array.isArray(value)) return [];
  const out: string[] = [];
  for (let i = 0; i < value.length; i++) {
    const item = value[i];
    const s = (typeof item === "string" ? item : String(item)).trim().toLowerCase();
    if (s) out.push(s);
  }
  return out;
}

function isImagePath(path: string): boolean {
  const low = path.toLowerCase();
  for (let i = 0; i < IMAGE_EXTS.length; i++) {
    if (low.endsWith(IMAGE_EXTS[i])) return true;
  }
  return false;
}

function extractPath(host: Host): string | null {
  const inputs = host.fact("payload", "tool_input");
  if (!isObject(inputs)) return null;
  for (let i = 0; i < PATH_KEYS.length; i++) {
    const val = inputs[PATH_KEYS[i]];
    if (typeof val === "string") {
      const trimmed = val.trim();
      if (trimmed !== "") return trimmed;
    }
  }
  return null;
}

function joinPath(a: string, b: string): string {
  if (b.startsWith("/") || a === "") return b;
  return a.endsWith("/") ? a + b : a + "/" + b;
}

function normpath(path: string): string {
  if (path === "") return ".";
  let initialSlashes = path.startsWith("/") ? 1 : 0;
  if (initialSlashes && path.startsWith("//") && !path.startsWith("///")) initialSlashes = 2;
  const kept: string[] = [];
  for (const comp of path.split("/")) {
    if (comp === "" || comp === ".") continue;
    if (comp !== ".." || (!initialSlashes && kept.length === 0) || (kept.length > 0 && kept[kept.length - 1] === "..")) {
      kept.push(comp);
    } else if (kept.length > 0) {
      kept.pop();
    }
  }
  const out = kept.join("/");
  return initialSlashes ? "/".repeat(initialSlashes) + out : (out === "" ? "." : out);
}

function resolveSeat(facts: Facts, host: Host): string | null {
  if (typeof facts.seat === "string" && facts.seat.trim() !== "") {
    return facts.seat.trim();
  }
  const of = host.fact("seat.of");
  if (isObject(of) && !("not_moved" in of) && typeof of.seat === "string" && of.seat.trim() !== "") {
    return of.seat.trim();
  }
  const cn = host.fact("seat.chat_name");
  if (typeof cn === "string" && cn.trim() !== "") {
    return cn.trim();
  }
  return null;
}

function seatHasNoImages(facts: Facts, host: Host, listed: readonly string[]): boolean {
  if (listed.includes("*")) return true;
  const seat = resolveSeat(facts, host);
  if (seat === null) return false;
  if (listed.includes(seat.toLowerCase())) return true;
  const rec = host.fact("seat.record", seat);
  if (!isObject(rec) || "not_moved" in rec) return false;
  for (const field of ["family_word", "family", "seat"]) {
    const val = rec[field];
    if (typeof val === "string" && listed.includes(val.trim().toLowerCase())) {
      return true;
    }
  }
  return false;
}

function statTarget(raw: string, cwd: string | null, host: Host): PathStat | null {
  let target = raw;
  if (target === "~" || target.startsWith("~/")) {
    const home = host.fact("env", "HOME");
    if (typeof home === "string" && home !== "") {
      target = home + target.slice(1);
    }
  }
  if (!target.startsWith("/")) {
    if (!cwd || !cwd.startsWith("/")) return null;
    target = joinPath(cwd, target);
  }
  return host.fact("path.stat", { path: normpath(target), follow: true });
}

export function judge(facts: Facts, host: Host): Verdict {
  if (facts.event !== "PreToolUse" || facts.tool === null || !FILE_TOOLS.includes(facts.tool)) {
    return ABSTAIN;
  }
  const listed = settingWords(host, "judge.no_image_seats");
  if (listed.length === 0) return ABSTAIN;
  const raw = extractPath(host);
  if (raw === null || !isImagePath(raw)) return ABSTAIN;
  if (!seatHasNoImages(facts, host, listed)) return ABSTAIN;

  const st = statTarget(raw, facts.cwd, host);
  const sizeNote = st !== null && st.exists && typeof st.size === "number"
    ? `${st.size} bytes`
    : st !== null && st.error
      ? `size unavailable (${st.error})`
      : "size unavailable";
  const reason = `refused image read of ${raw} (${sizeNote}): this seat's model takes no images; ask a seat that sees pictures.`;
  return { kind: "refuse", reason, name: descriptor.id };
}
