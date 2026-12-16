// fleetd/hooks/rungs/plan_pace.py as a hosted rule: a new builder held while its family is at its computed lane ceiling
// or its 429s coincide with token-limit pressure, and a paced seat's shell call run `sleep N` first.
//
// Ported by hand, line for line: the rung's branches (`plan_pace`, `_shell`, `_spawn`), its texts and its formatting,
// with Python's `%.Nf` (round half to even on the double's exact value, where `toFixed` rounds half up), `%d` and `%s`.
// `planpace._number` is a setting read through `settings.or_default` and `float()`, ported here. Every other helper is a
// fact: the seat (`seat.of`), the pace (`planpace.pace`), the S5 bound
// (`proxy.qualified_width_bound`), the seat's qualification (`subagent_cap.qualification`), the reading and the planpace
// texts over it (`planpace.reading`, `planpace.line`, `planpace.summary`, `planpace.tokens`, `planpace.error_pressure`).
// `planpace.pace_line` is the rule's own text, not a fact: `delay_s` depends on the call's input (the timeout clamp),
// so the hosted rule computes it and picks the delay prefix itself (fleet-front-expert's ruling, chat 120fbbfa).
import type { Facts, Host, Json, RungDescriptor, Verdict } from "../host.d.ts";

export const descriptor: RungDescriptor = {
  id: "plan-pace",
  events: ["PreToolUse:Agent", "PreToolUse:Task", "PreToolUse:Bash", "PreToolUse:Monitor"],
  phase: "judge",
  cost: "cheap",
  facts: [
    "seat.of", "planpace.pace", "payload:tool_input", "proxy.qualified_width_bound",
    "subagent_cap.qualification", "planpace.reading", "planpace.line", "planpace.summary", "planpace.tokens",
    "planpace.error_pressure", "setting:planpace.error_min_calls", "setting:planpace.error_share_hold",
  ],
};

const ABSTAIN: Verdict = { kind: "abstain" };
type Map = { readonly [key: string]: Json };
const PY_BLANK = "[\\t-\\r\\x1c-\\x20\\x85\\xa0\\u1680\\u2000-\\u200a\\u2028\\u2029\\u202f\\u205f\\u3000]";
const PY_STRIP = new RegExp("^" + PY_BLANK + "+|" + PY_BLANK + "+$", "g");
const PY_FLOAT = /^[+-]?(?:(?:[0-9](?:_?[0-9])*)?\.?[0-9](?:_?[0-9])*(?:[eE][+-]?[0-9](?:_?[0-9])*)?|[0-9](?:_?[0-9])*\.(?:[eE][+-]?[0-9](?:_?[0-9])*)?|inf|infinity|nan)$/i;

function dict(value: Json | undefined): Map | null {
  return value !== null && value !== undefined && typeof value === "object" && !Array.isArray(value) ? (value as Map) : null;
}

/** Python's truth of a JSON value. */
function truthy(value: Json | undefined): boolean {
  if (value === null || value === undefined) return false;
  if (Array.isArray(value)) return value.length > 0;
  if (typeof value === "object") return Object.keys(value).length > 0;
  return value !== false && value !== 0 && value !== "";
}

/** A number as Python reads one: an int or a float (a bool is an int). */
function num(value: Json | undefined, what: string): number {
  if (typeof value === "number") return value;
  if (typeof value === "boolean") return value ? 1 : 0;
  throw new TypeError(what + " is not a number: " + JSON.stringify(value ?? null));
}

/** Python's float() of a setting value, as planpace._number reads it: unreadable is `fallback`. */
function pyFloat(value: Json, fallback: number): number {
  if (typeof value === "number") return value;
  if (typeof value === "boolean") return value ? 1 : 0;
  if (typeof value === "string") {
    const text = value.replace(PY_STRIP, "");
    if (PY_FLOAT.test(text)) {
      const low = text.toLowerCase().replace(/_/g, "");
      if (low.endsWith("nan")) return NaN;
      if (low.endsWith("inf") || low.endsWith("infinity")) return low.startsWith("-") ? -Infinity : Infinity;
      return Number(low);
    }
  }
  return fallback;
}

/** planpace._number: `float(settings.or_default(key, default))`, the default where that raises. */
function number(host: Host, key: string, fallback: number): number {
  const value = host.fact("setting", key);
  return value === null ? fallback : pyFloat(value, fallback);
}

/** Python's `"%.{digits}f" % x`: the double's exact value rounded half to even. */
function fixed(x: number, digits: number): string {
  if (Number.isNaN(x)) return "nan";
  if (!Number.isFinite(x)) return x > 0 ? "inf" : "-inf";
  const exact = Math.abs(x).toFixed(100);
  const point = exact.indexOf(".");
  const kept = exact.slice(0, point + 1 + digits);
  const rest = exact.slice(point + 1 + digits);
  let out = Math.abs(x).toFixed(digits);
  if (/^50*$/.test(rest)) {
    const last = Number(kept.replace(".", "").slice(-1));
    out = last % 2 === 0 ? kept : Math.abs(x).toFixed(digits);
    if (out.endsWith(".")) out = out.slice(0, -1);
  }
  const negative = x < 0 || Object.is(x, -0);
  return (negative ? "-" : "") + out;
}

/** Python's `"%d" % x`. */
function d(value: Json | undefined, what: string): string {
  return String(Math.trunc(num(value, what)));
}

function pyFloatText(n: number): string {
  if (Number.isNaN(n)) return "nan";
  if (!Number.isFinite(n)) return n > 0 ? "inf" : "-inf";
  const [mantissa, exp] = n.toExponential().split("e");
  const e = Number(exp);
  const digits = mantissa.replace("-", "").replace(".", "");
  const sign = n < 0 ? "-" : "";
  if (e < -4 || e >= 16) {
    const body = digits.length > 1 ? digits[0] + "." + digits.slice(1) : digits;
    return sign + body + "e" + (e < 0 ? "-" : "+") + String(Math.abs(e)).padStart(2, "0");
  }
  if (e < 0) return sign + "0." + "0".repeat(-e - 1) + digits;
  const whole = digits.length > e + 1 ? digits.slice(0, e + 1) + "." + digits.slice(e + 1) : digits + "0".repeat(e + 1 - digits.length) + ".0";
  return sign + whole;
}

/** Python's `"%s" % x` of a scalar (a container is not said by this rung). */
function s(value: Json | undefined): string {
  if (value === undefined || value === null) return "None";
  if (value === true) return "True";
  if (value === false) return "False";
  if (typeof value === "number") return Number.isSafeInteger(value) ? String(value) : pyFloatText(value);
  if (typeof value === "string") return value;
  return JSON.stringify(value);
}

/** `map[key]`, which raises KeyError where the key is absent. */
function need(map: Map, key: string): Json {
  if (!Object.prototype.hasOwnProperty.call(map, key)) throw new Error("no key " + key);
  return map[key];
}

function isInt(value: Json | undefined): boolean {
  return typeof value === "boolean" || (typeof value === "number" && Number.isInteger(value));
}

/** `planpace.pace_line(entry, delay_s)`: the one line a paced seat reads beside its call, formatted here because
 * `delay_s` is the call's own (the shell path's timeout clamp). Byte for byte Python's: `"paced %.1fs"` while
 * `delay_s > 0`, else `"over its fair share"`. */
function paceLine(entry: Map, delay: number): string {
  const lead = delay > 0 ? "paced " + fixed(delay, 1) + "s" : "over its fair share";
  const minutes = num(need(entry, "minutes"), "minutes");
  return "[fleet plan-pace] " + lead + ": this seat drew " +
    fixed(num(need(entry, "rate"), "rate") / 1e6, 1) + "M tokens/min of the shared " + s(need(entry, "key")) +
    " key's " + fixed(num(need(entry, "key_rate"), "key_rate") / 1e6, 1) + "M/min (limit " +
    fixed(num(need(entry, "limit"), "limit") / 1e6, 1) + "M, cached input included) over its last " +
    d(need(entry, "minutes"), "minutes") + " whole minute" + (minutes === 1 ? "" : "s") + ", over its fair share " +
    fixed(num(need(entry, "share"), "share") / 1e6, 1) + "M among " + d(need(entry, "demanding"), "demanding") +
    " seats with demand; a seat under its share is never delayed (planpace.fair_delay_max_s).";
}

function shell(facts: Facts, host: Host, paced: Map): Verdict {
  const input = dict(host.fact("payload", "tool_input")) ?? {};
  let delay = num(paced["delay_s"], "delay_s");
  const timeout = input["timeout"];
  if (typeof timeout === "number" && timeout > 0) delay = Math.min(delay, timeout / 4000.0);
  if (truthy(input["run_in_background"]) || delay < 0.1 || !facts.command) {
    return { kind: "note", text: paceLine(paced, 0) };
  }
  return {
    kind: "rewrite",
    prefix: "sleep " + fixed(delay, 1) + "; ",
    note: paceLine(paced, delay),
  };
}

function spawn(host: Host, seat: string): Verdict {
  if (host.fact("proxy.qualified_width_bound")) {
    const got = host.fact("subagent_cap.qualification", seat);
    let sample: Map = {};
    if ("raised" in got) {
      const caught = ["OSError", "ValueError", "TypeError", "KeyError", "AttributeError", "FamilyUnknown"]; // recorded-literal: plan_pace.py's `except` tuple, and FamilyUnknown (a ValueError)
      if (!caught.includes(got.raised)) {
        throw new Error(got.raised + ": " + got.text);
      }
    } else {
      const evidence = dict(got.evidence);
      if (evidence === null) throw new TypeError("the qualification's evidence is not a dict");
      sample = dict(evidence["width_evidence"]) ?? {};
    }
    const calls = sample["calls"];
    if (sample["state"] === "measured" && typeof calls === "number" && Number.isInteger(calls) && calls > 0) {
      return {
        kind: "note",
        text: "[fleet plan-pace] qualified short-window admission: " + s(sample["errors"]) + " reached-seat 429s / " +
          s(calls) + " requests; old family target is diagnostic, not a second ceiling",
      };
    }
  }
  const reading = dict(host.fact("planpace.reading", seat));
  if (reading === null) throw new TypeError("the reading is not a dict");
  if (!truthy(need(reading, "covered"))) return ABSTAIN;
  const held = host.fact("planpace.line", reading);
  if (held) return { kind: "refuse", reason: held, name: "plan-pace" };
  if (truthy(need(reading, "why"))) {
    return {
      kind: "note",
      text: "[fleet plan-pace] UNKNOWN: " + s(reading["why"]) + "; spawn allowed. Last " +
        fixed(num(need(reading, "window_s"), "window_s"), 0) + "s: " + host.fact("planpace.summary", reading) + ".",
    };
  }
  const families = dict(need(reading, "families"));
  if (families === null) throw new TypeError("reading families is not a dict");
  const family = need(reading, "family");
  const found = typeof family === "string" && Object.prototype.hasOwnProperty.call(families, family) ? families[family] : null;
  if (truthy(found) && dict(found) === null) throw new TypeError("a family's entry is not a dict");
  const own = truthy(found) ? (found as Map) : {};
  if (truthy(own["errors"]) || truthy(own["deaths"])) {
    const share = truthy(own["calls"]) ? num(need(own, "errors"), "errors") / num(own["calls"], "calls") : 0.0;
    const significant = num(own["calls"] ?? 0, "calls") >= number(host, "planpace.error_min_calls", 50) &&
      (share > number(host, "planpace.error_share_hold", 0.03) || truthy(own["deaths"]));
    if (significant && !host.fact("planpace.error_pressure", { own, tokens: need(reading, "tokens") })) {
      return {
        kind: "note",
        text: "[fleet plan-pace] burst below token pressure line, no pressure cut/refusal: " +
          host.fact("planpace.summary", reading) + host.fact("planpace.tokens", reading) + ".",
      };
    }
    return {
      kind: "note",
      text: "[fleet plan-pace] last " + fixed(num(need(reading, "window_s"), "window_s"), 0) + "s, under the hold: " +
        host.fact("planpace.summary", reading) + ".",
    };
  }
  const builders = own["builders"];
  const target = own["target"];
  if (builders !== undefined && builders !== null && isInt(target)) {
    const census = own["census_missing"];
    const missing = truthy(census) ? (Array.isArray(census) ? census.length : typeof census === "string" ? Array.from(census).length
      : Object.keys(census as Map).length) : 0;
    if (missing) {
      return {
        kind: "note",
        text: "[fleet plan-pace] " + d(builders, "builders") + " known running, target " + d(target, "target") +
          "; room UNKNOWN (" + missing + " peer " + (missing !== 1 ? "censuses" : "census") + " UNKNOWN).",
      };
    }
    const room = Math.max(0, num(target, "target") - num(builders, "builders"));
    return {
      kind: "note",
      text: "[fleet plan-pace] " + d(builders, "builders") + " running, target " + d(target, "target") + "; " +
        d(room, "room") + " more may start.",
    };
  }
  return ABSTAIN;
}

export function judge(facts: Facts, host: Host): Verdict {
  const of = host.fact("seat.of");
  if ("not_moved" in of) return { kind: "cannot_decide", why: "not_moved:" + of.not_moved };
  if (!of.seat) return ABSTAIN;
  const paced = dict(host.fact("planpace.pace", of.seat));
  if (facts.tool === "Bash" || facts.tool === "Monitor") return paced ? shell(facts, host, paced) : ABSTAIN;
  const said = spawn(host, of.seat);
  if (!paced || said.kind === "refuse") return said;
  const line = paceLine(paced, 0);
  return { kind: "note", text: line + (said.kind === "note" ? "\n" + said.text : "") };
}
