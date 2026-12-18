// exitwalk test fixture, NOT a rule: files.txt never lists it. It is a .js so the rules/*.ts inventory scan does not count it. Its refusal names `--neverreal` as the way out,
// and nothing in its input ever passes — a planted dead exit. The walker's teeth test (walk.test.mjs) walks it and
// asserts the walker reports it EXIT-DEAD; a walker too weak to catch it turns that test red.

export const descriptor = {
  id: "fixture-dead-exit",
  events: ["PreToolUse:Bash"],
  phase: "judge",
  cost: "cheap",
  facts: [],
};

export function judge() {
  return {
    kind: "refuse",
    reason: "this command is refused no matter what it carries. Pass `--neverreal` to proceed anyway.",
  };
}
