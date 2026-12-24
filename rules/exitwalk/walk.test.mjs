// The exitwalk test: "one test walks every rule that refuses, takes the way out its text names and
// shows that this exact call passes the same rule; planted dead exit turns it red."
//
//   node --test rules/exitwalk/walk.test.mjs
//
// Two teeth, in order:
//  1. teeth: the walker walked over the planted dead-exit fixture MUST report it dead and the walk MUST go red.
//     Were the walker too weak to catch a lying exit, this test fails — the proof a planted dead exit turns it red.
//  2. walk: every rule of rules/files.txt that refuses, walked. Any EXIT-DEAD or EXIT-DEAD-SCHEMA among them fails
//     this test, and so does any UNCOVERED exit: a named way out nobody tried (EXIT-UNDECLARED), a declared
//     exit_tries row that matched no backtick token (the refusal text moved under it), or a try the fabricated
//     facts could not carry (EXIT-UNTESTED). UNTRIGGERABLE rows are listed in the report, never failed (this
//     slice's honest bound); OTHER-SURFACE, SOCIAL-EXIT, PROSE-EXIT and the quoted mentions are honest classes,
//     listed not failed.
// gate-suite: 120 ^rules/

import test from "node:test";
import assert from "node:assert/strict";
import { walk } from "./walk.mjs";
import { readFileSync } from "node:fs";

test("teeth: a planted dead exit turns the walker red", async () => {
  const { rows, dead, ok } = await walk({ includeFixture: true });
  const fixture = rows.find((r) => r.rule === "fixture_dead_exit");
  assert.ok(fixture, "the fixture is walked");
  assert.notEqual(fixture.verdict, "UNTRIGGERABLE", "the fixture trigger drives it to refusal: " + fixture.reason);
  assert.equal(fixture.verdict, "EXIT-DEAD", "the walker names the planted dead exit dead");
  assert.equal(ok, false, "the walk goes red while a dead exit is planted");
  assert.ok(dead.some((r) => r.rule === "fixture_dead_exit"), "the dead list names the fixture");
});

test("walk: every way out a refusal names is tried once and works", async () => {
  const { rows, dead, uncovered, ok } = await walk({ includeFixture: false });
  // Coverage first: an exit nobody tried, a stale declaration or an untestable try is the hole this walk exists to
  // close — named, never admitted.
  assert.equal(uncovered.length, 0, "uncovered exits:\n" + uncovered.join("\n"));
  assert.equal(ok, true, "the walk is red: " + dead.map((r) => r.rule).join(", "));
  const lines = dead.map((r) => {
    const exit = r.exits.find((e) => e.result === "EXIT-DEAD" || e.result === "EXIT-DEAD-SCHEMA");
    return r.rule + ": " + (exit ? exit.result + " " + (exit.detail ?? "") : r.verdict);
  });
  // Admissions (rules/exitwalk/admissions.json), enforced both directions after rules/landremedy/remedies.json: a dead
  // exit matching no admission fails the walk, and an admission matching no dead exit fails it too — the owning lane
  // landed, the row comes out.
  const admissions = JSON.parse(readFileSync(new URL("./admissions.json", import.meta.url), "utf8")).rows;
  const unexpected = lines.filter((l) => !admissions.some((a) => l.startsWith(a.rule + ": " + a.match) || l.startsWith(a.rule + ": EXIT") && l.includes(a.match)));
  const matched = admissions.filter((a) => lines.some((l) => l.startsWith(a.rule + ": ") && l.includes(a.match)));
  const stale = admissions.filter((a) => !matched.includes(a)).map((a) => a.rule + ": admission matches no dead exit — the owning lane landed or the exit moved; the row comes out of admissions.json (" + a.owner + ")");
  assert.equal(unexpected.length + stale.length, 0, "dead exits found:\n" + unexpected.join("\n") + (stale.length ? "\nstale admissions:\n" + stale.join("\n") : ""));
});
