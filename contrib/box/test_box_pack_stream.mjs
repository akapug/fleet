import test from "node:test";
import assert from "node:assert/strict";
import { spawn, spawnSync } from "node:child_process";
import * as fs from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const HERE = dirname(fileURLToPath(import.meta.url));
const BOX_PACK = resolve(HERE, "box-pack.js");
const PACK_SH = resolve(HERE, "pack");

function makeFakeBin(dir) {
  fs.mkdirSync(dir, { recursive: true });
  const fleet = join(dir, "fleet");
  fs.writeFileSync(
    fleet,
    `#!/bin/sh
case "$1 $2" in
  "chat log-flush") exit 0 ;;
  "task list") echo "[]" ;;
  "settings get") echo '{"value":[]}' ;;
  "team "*) echo '{"members":[]}' ;;
  "seat resume") echo "$@" >> "$HOME/fleet-resume.log"; exit 0 ;;
  "seat stop") exit 0 ;;
  *) exit 0 ;;
esac
`,
    { mode: 0o755 }
  );
  const fleetd = join(dir, "fleetd");
  fs.writeFileSync(fleetd, "#!/bin/sh\nexit 0\n", { mode: 0o755 });
  return dir;
}

function setupSourceHome(base, seats) {
  const home = join(base, "src-home");
  const g = join(home, ".fleet/_global");
  const f = join(g, "fleetd-front");
  fs.mkdirSync(join(f, "seats"), { recursive: true });
  fs.mkdirSync(join(f, "chat"), { recursive: true });
  fs.mkdirSync(join(g, "journal"), { recursive: true });
  fs.writeFileSync(join(g, "registry.json"), JSON.stringify({ projects: {} }));
  fs.writeFileSync(join(g, "settings.json"), JSON.stringify({}));
  for (const s of seats) {
    fs.writeFileSync(join(f, "seats", s.seat + ".json"), JSON.stringify(s));
  }
  return home;
}

function runPack(verb, { home, binDir, env = {}, args = [], inputChunks = null }) {
  return new Promise((resolvePromise, reject) => {
    const child = spawn(process.execPath, [BOX_PACK, verb, ...args], {
      env: {
        ...process.env,
        HOME: home,
        PATH: `${binDir}:${process.env.PATH}`,
        PACK_HERE: "0",
        ...env,
      },
      stdio: ["pipe", "pipe", "pipe"],
    });
    const out = [];
    const err = [];
    child.stdout.on("data", (d) => out.push(d));
    child.stderr.on("data", (d) => err.push(d));
    child.on("error", reject);
    child.on("close", (code) => {
      resolvePromise({
        code,
        stdout: Buffer.concat(out),
        stderr: Buffer.concat(err).toString("utf8"),
      });
    });
    if (inputChunks !== null) {
      (async () => {
        for (const chunk of inputChunks) {
          if (!child.stdin.write(chunk)) {
            await new Promise((r) => child.stdin.once("drain", r));
          }
          await new Promise((r) => setTimeout(r, 2));
        }
        child.stdin.end();
      })().catch(() => {});
    } else {
      child.stdin.end();
    }
  });
}

test("pack wake --here leaves an unplaced team pending until box-team succeeds", (t) => {
  const base = fs.mkdtempSync(join(tmpdir(), "pack-wake-"));
  t.after(() => fs.rmSync(base, { recursive: true, force: true }));
  const bin = makeFakeBin(join(base, "bin"));
  const agent = { seat: "demo-claude", project: "demo", family: "claude" };
  const home = setupSourceHome(base, [agent]);
  const g = join(home, ".fleet/_global"), pending = join(g, "box-restore.json");
  const team = join(g, "box-restore-more/demo.json"), helper = join(base, "box-team");
  fs.mkdirSync(dirname(team));
  fs.writeFileSync(team, JSON.stringify({ folder: "demo", members: [agent] }));
  fs.writeFileSync(pending, JSON.stringify({ agents: [agent], repos: [], keys: [], tasks: [] }));
  fs.copyFileSync(PACK_SH, join(base, "pack"));
  fs.copyFileSync(BOX_PACK, join(base, "box-pack.js"));
  const wake = () => spawnSync("sh", [join(base, "pack"), "wake", "--here"], {
    encoding: "utf8", env: { HOME: home, PATH: `${bin}:${process.env.PATH}` },
  });
  for (const state of ["missing", "failed"]) {
    if (state === "failed") fs.writeFileSync(helper, 'console.error("cannot place"); process.exit(2);');
    const result = wake();
    assert.equal(result.status, 1, result.stdout + result.stderr);
    assert.match(result.stderr, /box-team/);
    assert.match(result.stderr, /demo/);
    assert.ok(fs.existsSync(pending) && !fs.existsSync(pending + ".done") && fs.existsSync(team));
  }
  fs.writeFileSync(helper, 'if (process.argv[2] !== "place" || process.argv[4] !== "demo") process.exit(2);');
  const retry = wake();
  assert.equal(retry.status, 0, retry.stdout + retry.stderr);
  assert.ok(fs.existsSync(pending + ".done") && !fs.existsSync(team));
});

test("box-pack.js uses streaming I/O with no readFileSync(0) or payload Buffer.concat", () => {
  const src = fs.readFileSync(BOX_PACK, "utf8");
  assert.equal(src.includes("readFileSync(0)"), false, "open() must not call fs.readFileSync(0)");
  assert.equal(src.includes('readFileSync(tmp + "/payload")'), false, "save() must not read whole payload into memory");
  assert.equal(src.includes("Buffer.concat"), false, "save() must not Buffer.concat the payload");
  assert.equal(src.includes("FLEET_PACK_BYTES_MAX"), true, "onlyFiles() must support FLEET_PACK_BYTES_MAX");
});

test("streaming save() -> multi-chunk open() round-trip, SHA mismatch rejection, and FLEET_PACK_BYTES_MAX", async () => {
  const tmp = fs.mkdtempSync(join(tmpdir(), "box-pack-stream-test-"));
  try {
    const binDir = makeFakeBin(join(tmp, "bin"));
    const srcHome = setupSourceHome(tmp, []);
    // Add a ~200 KB file in journal so payload spans multiple chunks
    fs.writeFileSync(join(srcHome, ".fleet/_global/journal/big.jsonl"), '{"msg":"' + "a".repeat(200000) + '"}\n');

    const saved = await runPack("save", { home: srcHome, binDir });
    assert.equal(saved.code, 0, `save failed: ${saved.stderr}`);
    const nl = saved.stdout.indexOf(10);
    assert.ok(nl > 0, "pack header must end with newline");
    const header = saved.stdout.subarray(0, nl).toString("utf8");
    assert.match(header, /^FLEET-PACK 1 [0-9a-f]{64} \d+$/);

    // 1. Multi-chunk streaming open() — deliberately split header across chunks AND payload into small chunks
    const chunks = [
      saved.stdout.subarray(0, 7),
      saved.stdout.subarray(7, nl - 3),
      saved.stdout.subarray(nl - 3, nl + 5),
    ];
    for (let i = nl + 5; i < saved.stdout.length; i += 4096) {
      chunks.push(saved.stdout.subarray(i, i + 4096));
    }
    const dstHome = join(tmp, "dst-ok");
    fs.mkdirSync(dstHome, { recursive: true });
    const opened = await runPack("open", { home: dstHome, binDir, inputChunks: chunks });
    assert.equal(opened.code, 0, `multi-chunk open failed: ${opened.stderr}`);
    assert.ok(fs.existsSync(join(dstHome, ".fleet/_global/journal/big.jsonl")));

    // 2. SHA mismatch rejection
    const corrupted = Buffer.from(saved.stdout);
    corrupted[corrupted.length - 1] ^= 0xff;
    const dstBad = join(tmp, "dst-bad-sha");
    fs.mkdirSync(dstBad, { recursive: true });
    const badSha = await runPack("open", { home: dstBad, binDir, inputChunks: [corrupted] });
    assert.notEqual(badSha.code, 0, "corrupted payload must be rejected");
    assert.match(badSha.stderr, /damaged or is not a Fleet pack/);

    // 3. Configurable FLEET_PACK_BYTES_MAX enforcement
    const dstSmallLimit = join(tmp, "dst-small-limit");
    fs.mkdirSync(dstSmallLimit, { recursive: true });
    const tooBig = await runPack("open", {
      home: dstSmallLimit,
      binDir,
      env: { FLEET_PACK_BYTES_MAX: "1024" },
      inputChunks: [saved.stdout],
    });
    assert.notEqual(tooBig.code, 0, "open must reject archive exceeding FLEET_PACK_BYTES_MAX");
    assert.match(tooBig.stderr, /holds too much/);

    const dstRaisedLimit = join(tmp, "dst-raised-limit");
    fs.mkdirSync(dstRaisedLimit, { recursive: true });
    const fitsLimit = await runPack("open", {
      home: dstRaisedLimit,
      binDir,
      env: { FLEET_PACK_BYTES_MAX: String(10 * 1024 * 1024) },
      inputChunks: [saved.stdout],
    });
    assert.equal(fitsLimit.code, 0, `open with sufficient FLEET_PACK_BYTES_MAX failed: ${fitsLimit.stderr}`);
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});

// task/28460 D: the room line signs the site's rows with the SERVICES' keys (unit-keys/, `fleet unit enrol`), and the
// ring names their holder only through the estate's unit map (store.rs:1266). The pack carried the admin's and the
// agents' public halves only, so an opened box read `[BAD-SIG: key ... is no local profile's]` (6-pack.log:55).
test("a box pack carries a service's public half and the name its unit map gives it", async () => {
  const tmp = fs.mkdtempSync(join(tmpdir(), "box-pack-unit-keys-"));
  try {
    const binDir = makeFakeBin(join(tmp, "bin"));
    const srcHome = setupSourceHome(tmp, []);
    const g = join(srcHome, ".fleet/_global");
    const stem = "room-relay.service";
    const at = join(g, "unit-keys", stem + ".json");
    const hex = "4".repeat(64);
    fs.mkdirSync(dirname(at), { recursive: true });
    // A service key file: its public half and its private seed. The pack must take the public half alone.
    fs.writeFileSync(at, JSON.stringify({ public_key_hex: hex, seed_hex: "b".repeat(128) }), { mode: 0o600 });
    fs.writeFileSync(join(g, "unit-identities.json"), JSON.stringify({ v: 1, units: { [stem]: { name: "room-relay", key: at } } }));
    // A key file the map does not name is nobody's, and stays out of the pack.
    const stray = join(g, "unit-keys", "stray.service.json");
    fs.writeFileSync(stray, JSON.stringify({ public_key_hex: "5".repeat(64) }), { mode: 0o600 });

    const saved = await runPack("save", { home: srcHome, binDir });
    assert.equal(saved.code, 0, `save failed: ${saved.stderr}`);
    const nl = saved.stdout.indexOf(10);
    assert.ok(nl > 0, "pack header must end with newline");
    const dstHome = join(tmp, "dst");
    fs.mkdirSync(dstHome, { recursive: true });
    const opened = await runPack("open", { home: dstHome, binDir, inputChunks: [saved.stdout] });
    assert.equal(opened.code, 0, `open failed: ${opened.stderr}`);

    // open() leaves the old keys in box-restore.json; the restore verb puts them where the store reads them.
    const rest = await runPack("restore", { home: dstHome, binDir });
    assert.equal(rest.code, 0, `restore failed: ${rest.stderr}`);

    const dg = join(dstHome, ".fleet/_global");
    // The service's half comes back where the store reads service keys, and the map names it by that very path.
    const back = join(dg, "unit-keys", stem + ".json");
    assert.equal(fs.existsSync(back), true, `the service's key did not come back at ${back}`);
    const got = JSON.parse(fs.readFileSync(back, "utf8"));
    assert.equal(got.public_key_hex, hex, "the row reads another key than the one that signed it");
    assert.equal(got.seed_hex, undefined, "a private half must never come back");
    const map = JSON.parse(fs.readFileSync(join(dg, "unit-identities.json"), "utf8"));
    assert.equal(map.units?.[stem]?.name, "room-relay", "the map does not name the service, so its holder is nobody");
    assert.equal(map.units[stem].key, back, "the map must name that very file, else the store holds no name for it");
    // Keep: a key nobody named before the pack stays out, and a service's half never lands under a seat's name.
    assert.equal(fs.existsSync(join(dg, "unit-keys", "stray.service.json")), false, "a stray service key came back");
    assert.equal(fs.existsSync(join(dg, "keys", "public", "room-relay.json")), false, "a service's half went under a seat's name");
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});

test("Claude Code round-trip with unset config_home (default ~/.claude and CLAUDE_CONFIG_DIR) and missing dest worktree + companion dirs", async () => {
  for (const mode of ["default", "env"]) {
    const tmp = fs.mkdtempSync(join(tmpdir(), `box-pack-claude-${mode}-`));
    try {
      const binDir = makeFakeBin(join(tmp, "bin"));
      const sid = "11112222-3333-4444-5555-666677778888";
      const srcWorktree = join(tmp, "src-work");
      fs.mkdirSync(srcWorktree, { recursive: true });

      const srcHome = setupSourceHome(tmp, [
        {
          seat: "demo-claude",
          cli: "claude",
          family: "claude",
          harness: "claude-native",
          project: "demo",
          room: "demo",
          session: sid,
          worktree: srcWorktree,
          // config_home intentionally unset!
        },
      ]);

      const claudeDir = mode === "env" ? join(tmp, "custom-claude-src") : join(srcHome, ".claude");
      const srcProjDir = join(claudeDir, "projects", "-fake-src-proj");
      fs.mkdirSync(join(srcProjDir, sid), { recursive: true });
      fs.mkdirSync(join(srcProjDir, "memory"), { recursive: true });
      fs.writeFileSync(join(srcProjDir, sid + ".jsonl"), '{"type":"user","msg":"hello claude"}\n');
      fs.writeFileSync(join(srcProjDir, sid, "subagent.jsonl"), '{"sub":true}\n');
      fs.writeFileSync(join(srcProjDir, "memory", "MEMORY.md"), "# remembered\n");

      const saveEnv = mode === "env" ? { CLAUDE_CONFIG_DIR: claudeDir } : {};
      const saved = await runPack("save", { home: srcHome, binDir, env: saveEnv });
      assert.equal(saved.code, 0, `save (${mode}) failed: ${saved.stderr}`);
      assert.equal(saved.stderr.includes("names no conversation"), false, `packTalk skipped claude (${mode}): ${saved.stderr}`);
      assert.equal(saved.stderr.includes("was not found"), false, `packTalk missed claude (${mode}): ${saved.stderr}`);

      const dstHome = join(tmp, "dst-home");
      fs.mkdirSync(dstHome, { recursive: true });
      const opened = await runPack("open", { home: dstHome, binDir, inputChunks: [saved.stdout] });
      assert.equal(opened.code, 0, `open (${mode}) failed: ${opened.stderr}`);

      // Destination worktree does NOT exist yet!
      const dstWorktree = join(tmp, "fresh-machine-worktree", "nested", "repo");
      assert.equal(fs.existsSync(dstWorktree), false);

      const dstSeatsDir = join(dstHome, ".fleet/_global/fleetd-front/seats");
      fs.mkdirSync(dstSeatsDir, { recursive: true });
      fs.writeFileSync(
        join(dstSeatsDir, "demo-claude.json"),
        JSON.stringify({
          seat: "demo-claude",
          cli: "claude",
          family: "claude",
          harness: "claude-native",
          project: "demo",
          room: "demo",
          worktree: dstWorktree,
        })
      );

      const dstClaudeDir = mode === "env" ? join(tmp, "custom-claude-dst") : join(dstHome, ".claude");
      const resumeEnv = mode === "env" ? { CLAUDE_CONFIG_DIR: dstClaudeDir } : {};
      const resumed = await runPack("resume", { home: dstHome, binDir, env: resumeEnv, args: ["demo-claude"] });
      assert.equal(resumed.code, 0, `resume (${mode}) failed: ${resumed.stderr}`);

      // Worktree was created, and session + companion id/ + memory/ were restored
      assert.equal(fs.existsSync(dstWorktree), true, "layTalk must create missing rec.worktree");
      const encoded = fs.realpathSync(dstWorktree).replace(/[^A-Za-z0-9]/g, "-");
      const dstProjDir = join(dstClaudeDir, "projects", encoded);
      assert.match(fs.readFileSync(join(dstProjDir, sid + ".jsonl"), "utf8"), /hello claude/);
      assert.match(fs.readFileSync(join(dstProjDir, sid, "subagent.jsonl"), "utf8"), /"sub":true/);
      assert.match(fs.readFileSync(join(dstProjDir, "memory", "MEMORY.md"), "utf8"), /remembered/);
    } finally {
      fs.rmSync(tmp, { recursive: true, force: true });
    }
  }
});

test("Codex archived_sessions/ fallback round-trip", async () => {
  const tmp = fs.mkdtempSync(join(tmpdir(), "box-pack-codex-archived-"));
  try {
    const binDir = makeFakeBin(join(tmp, "bin"));
    const cid = "0199a213-81a0-7800-8aa1-bbab2a035a53";
    const srcHome = setupSourceHome(tmp, [
      {
        seat: "barn-codex",
        cli: "codex",
        family: "codex",
        project: "barn",
        room: "barn",
        session: cid,
        worktree: tmp,
      },
    ]);

    // Put the session ONLY in archived_sessions/ (not sessions/)
    const archivedDir = join(srcHome, ".codex/archived_sessions/2026/12/30");
    fs.mkdirSync(archivedDir, { recursive: true });
    const fileName = `rollout-2026-12-30T08-00-00-${cid}.jsonl`;
    fs.writeFileSync(join(archivedDir, fileName), `{"type":"session_meta","payload":{"id":"${cid}"}}\n{"msg":"from archive"}\n`);

    const saved = await runPack("save", { home: srcHome, binDir });
    assert.equal(saved.code, 0, `save failed: ${saved.stderr}`);
    assert.equal(saved.stderr.includes("was not found"), false, `packTalk missed archived codex session: ${saved.stderr}`);

    const dstHome = join(tmp, "dst-home");
    fs.mkdirSync(dstHome, { recursive: true });
    const opened = await runPack("open", { home: dstHome, binDir, inputChunks: [saved.stdout] });
    assert.equal(opened.code, 0, `open failed: ${opened.stderr}`);

    const dstSeatsDir = join(dstHome, ".fleet/_global/fleetd-front/seats");
    fs.mkdirSync(dstSeatsDir, { recursive: true });
    fs.writeFileSync(
      join(dstSeatsDir, "barn-codex.json"),
      JSON.stringify({
        seat: "barn-codex",
        cli: "codex",
        family: "codex",
        project: "barn",
        room: "barn",
        worktree: dstHome,
      })
    );

    const resumed = await runPack("resume", { home: dstHome, binDir, args: ["barn-codex"] });
    assert.equal(resumed.code, 0, `resume failed: ${resumed.stderr}`);

    const restoredPath = join(dstHome, ".codex/sessions/2026/12/30", fileName);
    assert.equal(fs.existsSync(restoredPath), true, `expected restored archived session at ${restoredPath}`);
    assert.match(fs.readFileSync(restoredPath, "utf8"), /from archive/);
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});

test("Claude Code moved-home restore rewrites cwd in session JSONL while leaving unrelated text, non-JSON lines, and same-path restores untouched", async () => {
  const tmp = fs.mkdtempSync(join(tmpdir(), "box-pack-claude-cwd-"));
  try {
    const binDir = makeFakeBin(join(tmp, "bin"));
    const sid = "22223333-4444-5555-6666-777788889999";
    const srcWorktreeRaw = join(tmp, "src-home", "proj");
    fs.mkdirSync(srcWorktreeRaw, { recursive: true });
    const srcWorktree = fs.realpathSync(srcWorktreeRaw);

    const srcHome = setupSourceHome(tmp, [
      {
        seat: "moved-claude",
        cli: "claude",
        family: "claude",
        harness: "claude-native",
        project: "proj",
        room: "proj",
        session: sid,
        worktree: srcWorktree,
      },
    ]);

    const srcProjDir = join(srcHome, ".claude", "projects", srcWorktree.replace(/[^A-Za-z0-9]/g, "-"));
    fs.mkdirSync(join(srcProjDir, sid), { recursive: true });
    const rawJsonl = [
      JSON.stringify({ type: "user", cwd: srcWorktree, msg: `keep text ${srcWorktree}/README.md` }),
      JSON.stringify({ type: "assistant", cwd: `${srcWorktree}/sub/nested`, msg: "subpath" }),
      JSON.stringify({ type: "user", cwd: `${srcWorktree}-sibling`, msg: "sibling prefix" }),
      JSON.stringify({ type: "user", cwd: "/opt/unrelated", msg: `ref ${srcWorktree}` }),
      `not-json-line cwd=${srcWorktree}`,
      `{"type": "user",  "cwd": ${JSON.stringify(srcWorktree)},  "keep_spacing": true}`,
    ].join("\n") + "\n";
    fs.writeFileSync(join(srcProjDir, sid + ".jsonl"), rawJsonl);
    fs.writeFileSync(join(srcProjDir, sid, "subagent.jsonl"), JSON.stringify({ type: "user", cwd: `${srcWorktree}/pkg` }) + "\n");

    const saved = await runPack("save", { home: srcHome, binDir });
    assert.equal(saved.code, 0, `save failed: ${saved.stderr}`);

    // 1. Moved-home restore: dstWorktree differs from srcWorktree
    const dstHome = join(tmp, "dst-home");
    fs.mkdirSync(dstHome, { recursive: true });
    const opened = await runPack("open", { home: dstHome, binDir, inputChunks: [saved.stdout] });
    assert.equal(opened.code, 0, `open failed: ${opened.stderr}`);

    const dstWorktree = join(dstHome, "proj");
    const dstSeatsDir = join(dstHome, ".fleet/_global/fleetd-front/seats");
    fs.mkdirSync(dstSeatsDir, { recursive: true });
    fs.writeFileSync(
      join(dstSeatsDir, "moved-claude.json"),
      JSON.stringify({
        seat: "moved-claude",
        cli: "claude",
        family: "claude",
        harness: "claude-native",
        project: "proj",
        room: "proj",
        worktree: dstWorktree,
      })
    );

    const resumed = await runPack("resume", { home: dstHome, binDir, args: ["moved-claude"] });
    assert.equal(resumed.code, 0, `resume failed: ${resumed.stderr}`);

    const dstReal = fs.realpathSync(dstWorktree);
    const dstProjDir = join(dstHome, ".claude", "projects", dstReal.replace(/[^A-Za-z0-9]/g, "-"));
    const restoredLines = fs.readFileSync(join(dstProjDir, sid + ".jsonl"), "utf8").trimEnd().split("\n");
    assert.equal(restoredLines.length, 6);

    const r0 = JSON.parse(restoredLines[0]);
    assert.equal(r0.cwd, dstReal, "exact cwd match must be rewritten to dest realpath");
    assert.equal(r0.msg, `keep text ${srcWorktree}/README.md`, "unrelated string containing source path must stay untouched");

    const r1 = JSON.parse(restoredLines[1]);
    assert.equal(r1.cwd, `${dstReal}/sub/nested`, "subpath cwd must be rewritten under dest realpath");

    const r2 = JSON.parse(restoredLines[2]);
    assert.equal(r2.cwd, `${srcWorktree}-sibling`, "sibling path sharing string prefix must stay untouched");

    const r3 = JSON.parse(restoredLines[3]);
    assert.equal(r3.cwd, "/opt/unrelated");
    assert.equal(r3.msg, `ref ${srcWorktree}`, "unrelated record mentioning source path must stay untouched");

    assert.equal(restoredLines[4], `not-json-line cwd=${srcWorktree}`, "non-JSON line must stay untouched");

    const r5 = JSON.parse(restoredLines[5]);
    assert.equal(r5.cwd, dstReal);

    const sub = JSON.parse(fs.readFileSync(join(dstProjDir, sid, "subagent.jsonl"), "utf8").trim());
    assert.equal(sub.cwd, `${dstReal}/pkg`, "subagent JSONL cwd must also be rewritten");

    // 2. Same-path restore: dstWorktree === srcWorktree leaves JSONL byte-for-byte untouched
    const sameHome = join(tmp, "same-home");
    fs.mkdirSync(sameHome, { recursive: true });
    const openedSame = await runPack("open", { home: sameHome, binDir, inputChunks: [saved.stdout] });
    assert.equal(openedSame.code, 0, `open (same-path) failed: ${openedSame.stderr}`);

    const sameSeatsDir = join(sameHome, ".fleet/_global/fleetd-front/seats");
    fs.mkdirSync(sameSeatsDir, { recursive: true });
    fs.writeFileSync(
      join(sameSeatsDir, "moved-claude.json"),
      JSON.stringify({
        seat: "moved-claude",
        cli: "claude",
        family: "claude",
        harness: "claude-native",
        project: "proj",
        room: "proj",
        worktree: srcWorktree,
      })
    );

    const resumedSame = await runPack("resume", { home: sameHome, binDir, args: ["moved-claude"] });
    assert.equal(resumedSame.code, 0, `resume (same-path) failed: ${resumedSame.stderr}`);

    const sameProjDir = join(sameHome, ".claude", "projects", srcWorktree.replace(/[^A-Za-z0-9]/g, "-"));
    assert.equal(
      fs.readFileSync(join(sameProjDir, sid + ".jsonl"), "utf8"),
      rawJsonl,
      "same-path restore must leave session JSONL byte-for-byte untouched"
    );
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});

// --- Tar builder helpers for synthetic security & portability tests ---

function findRealBin(name) {
  const r = spawnSync("sh", ["-c", `command -v ${name}`], { encoding: "utf8" });
  if (r.status !== 0) return null;
  return r.stdout.trim();
}

function makeBsdTarShim(dir) {
  const realTar = findRealBin("tar");
  assert.ok(realTar, "real tar must exist on PATH");
  const shim = join(dir, "tar");
  fs.writeFileSync(
    shim,
    `#!/bin/sh
for arg in "$@"; do
  case "$arg" in
    --quoting-style*|--zstd|--mode*|--no-same-owner|--no-same-permissions)
      echo "tar: BSD tar does not support GNU flag: $arg" >&2
      exit 1
      ;;
  esac
done
exec "${realTar}" "$@"
`,
    { mode: 0o755 }
  );
  return shim;
}

function makeBsdSyncShim(dir) {
  const shim = join(dir, "sync");
  fs.writeFileSync(
    shim,
    `#!/bin/sh
if [ "$#" -gt 0 ]; then
  echo "sync: BSD sync takes no file operands" >&2
  exit 1
fi
exit 0
`,
    { mode: 0o755 }
  );
  return shim;
}

function makeShasumShim(dir) {
  const shim = join(dir, "shasum");
  fs.writeFileSync(
    shim,
    `#!/bin/sh
if [ "$1" = "-a" ] && [ "$2" = "256" ]; then
  exec "${process.execPath}" -e 'const c=require("crypto").createHash("sha256");process.stdin.on("data",d=>c.update(d));process.stdin.on("end",()=>console.log(c.digest("hex")+"  -"));'
fi
echo "shasum: unsupported args: $*" >&2
exit 2
`,
    { mode: 0o755 }
  );
  return shim;
}

function writeTarHeader({
  name = "",
  mode = 0o600,
  uid = 0,
  gid = 0,
  size = 0,
  mtime = 0,
  typeflag = "0",
  linkname = "",
  magic = "ustar\0",
  version = "00",
  prefix = "",
  corruptChecksum = false,
}) {
  const buf = Buffer.alloc(512, 0);
  buf.write(name, 0, Math.min(Buffer.byteLength(name), 100), "utf8");
  buf.write(mode.toString(8).padStart(7, "0") + "\0", 100, 8, "ascii");
  buf.write(uid.toString(8).padStart(7, "0") + "\0", 108, 8, "ascii");
  buf.write(gid.toString(8).padStart(7, "0") + "\0", 116, 8, "ascii");
  buf.write(size.toString(8).padStart(11, "0") + "\0", 124, 12, "ascii");
  buf.write(mtime.toString(8).padStart(11, "0") + "\0", 136, 12, "ascii");
  buf.fill(0x20, 148, 156);
  buf.write(typeflag, 156, 1, "binary");
  buf.write(linkname, 157, Math.min(Buffer.byteLength(linkname), 100), "utf8");
  buf.write(magic, 257, 6, "binary");
  buf.write(version, 263, 2, "binary");
  if (prefix) buf.write(prefix, 345, Math.min(Buffer.byteLength(prefix), 155), "utf8");
  let sum = 0;
  for (let i = 0; i < 512; i++) sum += buf[i];
  if (corruptChecksum) sum += 1;
  buf.write(sum.toString(8).padStart(6, "0") + "\0 ", 148, 8, "ascii");
  return buf;
}

function padTarData(data) {
  const buf = Buffer.isBuffer(data) ? data : Buffer.from(data, "utf8");
  const rem = buf.length % 512;
  if (rem === 0) return buf;
  return Buffer.concat([buf, Buffer.alloc(512 - rem, 0)]);
}

function paxRecord(key, val) {
  const tail = ` ${key}=${val}\n`;
  let len = Buffer.byteLength(tail) + 1;
  while (String(len).length + Buffer.byteLength(tail) !== len) {
    len = String(len).length + Buffer.byteLength(tail);
  }
  return Buffer.from(String(len) + tail, "utf8");
}

function tarEntry(opts, data = Buffer.alloc(0)) {
  const body = Buffer.isBuffer(data) ? data : Buffer.from(data, "utf8");
  const hdr = writeTarHeader({ ...opts, size: opts.size ?? body.length });
  return Buffer.concat([hdr, padTarData(body)]);
}

function makePackFromTar(tarBuf) {
  const z = spawnSync("zstd", ["-q", "-c"], { input: tarBuf });
  assert.equal(z.status, 0, `zstd failed: ${z.stderr?.toString()}`);
  const payload = z.stdout;
  const sha = spawnSync(
    process.execPath,
    ["-e", 'const c=require("crypto").createHash("sha256");process.stdin.on("data",d=>c.update(d));process.stdin.on("end",()=>process.stdout.write(c.digest("hex")));'],
    { input: payload, encoding: "utf8" }
  ).stdout;
  const header = Buffer.from(`FLEET-PACK 1 ${sha} ${payload.length}\n`, "utf8");
  return Buffer.concat([header, payload]);
}

function validManifestTarBlocks(extraFiles = []) {
  const manifest = {
    made_at: "2026-12-31T00:00:00.000Z",
    from: "box",
    home: "/tmp/old",
    repos: [],
    agents: [],
    open_tasks: 0,
    left_out: [],
    blanked: 0,
    notes: [],
    files: {},
  };
  const blocks = [tarEntry({ name: "./", mode: 0o700, typeflag: "5" })];
  for (const f of extraFiles) {
    const data = Buffer.from(f.content ?? "", "utf8");
    const sha = spawnSync(
      process.execPath,
      ["-e", 'const c=require("crypto").createHash("sha256");process.stdin.on("data",d=>c.update(d));process.stdin.on("end",()=>process.stdout.write(c.digest("hex")));'],
      { input: data, encoding: "utf8" }
    ).stdout;
    manifest.files[f.rel] = sha;
    if (f.pax) {
      const paxBuf = Buffer.concat(Object.entries(f.pax).map(([k, v]) => paxRecord(k, v)));
      blocks.push(tarEntry({ name: "PaxHeader", mode: 0o600, typeflag: "x" }, paxBuf));
    }
    if (f.gnuLongName) {
      blocks.push(tarEntry({ name: "././@LongLink", mode: 0o600, typeflag: "L" }, Buffer.from(f.gnuLongName + "\0", "utf8")));
    }
    blocks.push(tarEntry({ name: f.tarName ?? f.rel, mode: f.mode ?? 0o600, typeflag: f.typeflag ?? "0" }, data));
  }
  const mBuf = Buffer.from(JSON.stringify(manifest), "utf8");
  blocks.push(tarEntry({ name: "manifest.json", mode: 0o600, typeflag: "0" }, mBuf));
  const openTasks = Buffer.from("[]", "utf8");
  const pubKeys = Buffer.from("[]", "utf8");
  // Add manifest entries for talk/public-keys.json and tasks/open.json required by open()
  for (const [rel, buf] of [["talk/public-keys.json", pubKeys], ["tasks/open.json", openTasks]]) {
    const sha = spawnSync(
      process.execPath,
      ["-e", 'const c=require("crypto").createHash("sha256");process.stdin.on("data",d=>c.update(d));process.stdin.on("end",()=>process.stdout.write(c.digest("hex")));'],
      { input: buf, encoding: "utf8" }
    ).stdout;
    manifest.files[rel] = sha;
    blocks.push(tarEntry({ name: rel, mode: 0o600, typeflag: "0" }, buf));
  }
  // Replace manifest.json block with updated manifest
  blocks[blocks.length - 3] = tarEntry({ name: "manifest.json", mode: 0o600, typeflag: "0" }, Buffer.from(JSON.stringify(manifest), "utf8"));
  return blocks;
}

test("BSD tar portability: save() + onlyFiles() + unpack() succeed without GNU tar flags and normalize permissions", async () => {
  const tmp = fs.mkdtempSync(join(tmpdir(), "box-pack-bsd-tar-"));
  try {
    const binDir = makeFakeBin(join(tmp, "bin"));
    makeBsdTarShim(binDir);
    const srcHome = setupSourceHome(tmp, []);
    // Put a world-readable file and an executable file in journal/store to check permission normalization
    const jFile = join(srcHome, ".fleet/_global/journal/note.jsonl");
    fs.writeFileSync(jFile, '{"ok":true}\n', { mode: 0o644 });
    const sDir = join(srcHome, ".fleet/_global/priors");
    fs.mkdirSync(sDir, { recursive: true, mode: 0o755 });
    const execFile = join(sDir, "run.sh");
    fs.writeFileSync(execFile, "#!/bin/sh\n", { mode: 0o755 });

    const saved = await runPack("save", { home: srcHome, binDir });
    assert.equal(saved.code, 0, `save under BSD tar failed: ${saved.stderr}`);

    const dstHome = join(tmp, "dst-home");
    fs.mkdirSync(dstHome, { recursive: true });
    const opened = await runPack("open", { home: dstHome, binDir, inputChunks: [saved.stdout] });
    assert.equal(opened.code, 0, `open under BSD tar failed: ${opened.stderr}`);

    const restoredNote = join(dstHome, ".fleet/_global/journal/note.jsonl");
    assert.equal(fs.readFileSync(restoredNote, "utf8"), '{"ok":true}\n');
    assert.equal(fs.statSync(restoredNote).mode & 0o777, 0o600, "unpacked regular file must be 0600");
    assert.equal(fs.statSync(join(dstHome, ".fleet/_global/priors")).mode & 0o777, 0o700, "unpacked dir must be 0700");
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});

test("onlyFiles() pure-Node tar validator enforces all security invariants and accepts valid PAX/GNU-longname archives", async () => {
  const tmp = fs.mkdtempSync(join(tmpdir(), "box-pack-tar-sec-"));
  try {
    const binDir = makeFakeBin(join(tmp, "bin"));
    makeBsdTarShim(binDir);
    const eof = Buffer.alloc(1024, 0);

    // 1. Valid PAX extended header (>100 char path + benign macOS xattr/mtime keys) succeeds under BSD tar
    const longPaxRel = "store/_global/priors/" + "a".repeat(60) + "/" + "b".repeat(60) + ".txt";
    const validPaxTar = Buffer.concat([
      ...validManifestTarBlocks([
        {
          rel: longPaxRel,
          tarName: "PaxTruncated",
          content: "hello-pax\n",
          pax: {
            path: longPaxRel,
            "LIBARCHIVE.xattr.com.apple.quarantine": "0081;test",
            mtime: "1700000000.123",
          },
        },
      ]),
      eof,
    ]);
    const dstPax = join(tmp, "dst-pax");
    fs.mkdirSync(dstPax, { recursive: true });
    const resPax = await runPack("open", { home: dstPax, binDir, inputChunks: [makePackFromTar(validPaxTar)] });
    assert.equal(resPax.code, 0, `valid PAX archive must succeed: ${resPax.stderr}`);
    assert.equal(fs.readFileSync(join(dstPax, ".fleet/_global/priors/" + "a".repeat(60) + "/" + "b".repeat(60) + ".txt"), "utf8"), "hello-pax\n");

    // 2. Valid GNU longname ('L') (>100 char path) succeeds under BSD tar
    const longGnuRel = "store/_global/priors/" + "c".repeat(60) + "/" + "d".repeat(60) + ".txt";
    const validGnuTar = Buffer.concat([
      ...validManifestTarBlocks([
        {
          rel: longGnuRel,
          tarName: longGnuRel.slice(0, 90),
          content: "hello-gnu\n",
          gnuLongName: longGnuRel,
        },
      ]),
      eof,
    ]);
    const dstGnu = join(tmp, "dst-gnu");
    fs.mkdirSync(dstGnu, { recursive: true });
    const resGnu = await runPack("open", { home: dstGnu, binDir, inputChunks: [makePackFromTar(validGnuTar)] });
    assert.equal(resGnu.code, 0, `valid GNU longname archive must succeed: ${resGnu.stderr}`);
    assert.equal(fs.readFileSync(join(dstGnu, ".fleet/_global/priors/" + "c".repeat(60) + "/" + "d".repeat(60) + ".txt"), "utf8"), "hello-gnu\n");

    // 3. Rejection cases
    const badCases = [
      ["symlink", Buffer.concat([tarEntry({ name: "link", typeflag: "2", linkname: "/etc/passwd" }), eof])],
      ["hardlink", Buffer.concat([tarEntry({ name: "hard", typeflag: "1", linkname: "manifest.json" }), eof])],
      ["fifo", Buffer.concat([tarEntry({ name: "pipe", typeflag: "6" }), eof])],
      ["char-device", Buffer.concat([tarEntry({ name: "devc", typeflag: "3" }), eof])],
      ["traversal", Buffer.concat([tarEntry({ name: "a/../../escape", typeflag: "0" }, "x"), eof])],
      ["absolute-path", Buffer.concat([tarEntry({ name: "/etc/evil", typeflag: "0" }, "x"), eof])],
      ["setuid-mode", Buffer.concat([tarEntry({ name: "suid", mode: 0o4755, typeflag: "0" }, "x"), eof])],
      ["setgid-mode", Buffer.concat([tarEntry({ name: "sgid", mode: 0o2755, typeflag: "0" }, "x"), eof])],
      ["sticky-mode", Buffer.concat([tarEntry({ name: "sticky", mode: 0o1755, typeflag: "0" }, "x"), eof])],
      ["bad-checksum", Buffer.concat([writeTarHeader({ name: "bad", mode: 0o600, typeflag: "0", corruptChecksum: true }), eof])],
      [
        "pax-traversal",
        Buffer.concat([
          tarEntry({ name: "PaxHeader", typeflag: "x" }, paxRecord("path", "../escape")),
          tarEntry({ name: "safe.txt", typeflag: "0" }, "x"),
          eof,
        ]),
      ],
      [
        "pax-control-char",
        Buffer.concat([
          tarEntry({ name: "PaxHeader", typeflag: "x" }, paxRecord("path", "bad\nname.txt")),
          tarEntry({ name: "safe.txt", typeflag: "0" }, "x"),
          eof,
        ]),
      ],
      [
        "pax-global-traversal",
        Buffer.concat([
          tarEntry({ name: "GlobalPax", typeflag: "g" }, paxRecord("path", "/etc/evil")),
          tarEntry({ name: "safe.txt", typeflag: "0" }, "x"),
          eof,
        ]),
      ],
      [
        "gnu-longname-traversal",
        Buffer.concat([
          tarEntry({ name: "././@LongLink", typeflag: "L" }, Buffer.from("sub/../../evil\0", "utf8")),
          tarEntry({ name: "safe.txt", typeflag: "0" }, "x"),
          eof,
        ]),
      ],
      [
        "gnu-longname-nul",
        Buffer.concat([
          tarEntry({ name: "././@LongLink", typeflag: "L" }, Buffer.from("safe\0evil\0", "utf8")),
          tarEntry({ name: "safe.txt", typeflag: "0" }, "x"),
          eof,
        ]),
      ],
      [
        "gnu-longlink",
        Buffer.concat([
          tarEntry({ name: "././@LongLink", typeflag: "K" }, Buffer.from("/etc/passwd\0", "utf8")),
          tarEntry({ name: "safe.txt", typeflag: "0" }, "x"),
          eof,
        ]),
      ],
      [
        "conflicting-pax-and-gnu-longname",
        Buffer.concat([
          tarEntry({ name: "././@LongLink", typeflag: "L" }, Buffer.from("../evil\0", "utf8")),
          tarEntry({ name: "PaxHeader", typeflag: "x" }, paxRecord("path", "safe.txt")),
          tarEntry({ name: "safe.txt", typeflag: "0" }, "x"),
          eof,
        ]),
      ],
      ["truncated-no-eof", tarEntry({ name: "manifest.json", typeflag: "0" }, "{}")],
      ["trailing-garbage", Buffer.concat([tarEntry({ name: "manifest.json", typeflag: "0" }, "{}"), eof, Buffer.from("GARBAGE")])],
    ];

    for (const [label, tarBuf] of badCases) {
      const dst = join(tmp, "dst-bad-" + label);
      fs.mkdirSync(dst, { recursive: true });
      const res = await runPack("open", { home: dst, binDir, inputChunks: [makePackFromTar(tarBuf)] });
      assert.notEqual(res.code, 0, `expected onlyFiles() to reject ${label}, but open succeeded`);
    }
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});

test("contrib/box/pack save --here works without sha256sum (shasum -a 256 fallback) and with BSD sync + BSD tar", async () => {
  const tmp = fs.mkdtempSync(join(tmpdir(), "box-pack-sh-portability-"));
  try {
    const binDir = makeFakeBin(join(tmp, "bin"));
    makeBsdTarShim(binDir);
    makeBsdSyncShim(binDir);
    makeShasumShim(binDir);

    // Populate restricted PATH with required tools, deliberately omitting sha256sum
    for (const tool of ["sh", "sed", "uname", "date", "rm", "head", "tail", "wc", "cut", "mv", "dirname", "git", "zstd", "mkdir", "cat", "tr", "awk"]) {
      const real = findRealBin(tool);
      if (real && !fs.existsSync(join(binDir, tool))) {
        fs.symlinkSync(real, join(binDir, tool));
      }
    }
    fs.symlinkSync(process.execPath, join(binDir, "node"));
    assert.equal(fs.existsSync(join(binDir, "sha256sum")), false, "sha256sum must be absent from restricted PATH");

    const srcHome = setupSourceHome(tmp, []);
    const outDir = join(tmp, "packs");
    fs.mkdirSync(outDir, { recursive: true });

    const r = spawnSync("sh", [PACK_SH, "save", "--here", outDir], {
      env: {
        HOME: srcHome,
        PATH: binDir,
      },
      encoding: "utf8",
    });
    assert.equal(r.status, 0, `pack save --here failed without sha256sum / with BSD sync: stdout=${r.stdout} stderr=${r.stderr}`);
    const outPath = r.stdout.trim();
    assert.ok(outPath.endsWith(".fleetpack") && fs.existsSync(outPath), `expected .fleetpack output, got: ${outPath}`);
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});

test("box-pack.js service() emits launchctl instructions on darwin when LaunchAgents plist exists", async () => {
  const tmp = fs.mkdtempSync(join(tmpdir(), "box-pack-darwin-service-"));
  try {
    const binDir = makeFakeBin(join(tmp, "bin"));
    makeBsdTarShim(binDir);
    // Make fake fleetd report "a Fleet runs in this folder" on moved-in when FLEETD_RUNNING=1
    fs.writeFileSync(
      join(binDir, "fleetd"),
      `#!/bin/sh
if [ "$1" = "moved-in" ] && [ "\${FLEETD_RUNNING:-0}" = "1" ]; then
  echo "a Fleet runs in this folder" >&2
  exit 1
fi
exit 0
`,
      { mode: 0o755 }
    );

    const preload = join(tmp, "darwin-preload.mjs");
    fs.writeFileSync(preload, 'Object.defineProperty(process, "platform", { value: "darwin" });\n');

    const srcHome = setupSourceHome(tmp, []);
    const saved = await runPack("save", { home: srcHome, binDir, env: { PACK_HERE: "1" } });
    assert.equal(saved.code, 0, `save --here failed: ${saved.stderr}`);

    // Prepare fresh target home with LaunchAgent plist and artifacts marker
    const dstHome = join(tmp, "dst-darwin");
    fs.mkdirSync(join(dstHome, ".fleet/_global/artifacts"), { recursive: true });
    fs.mkdirSync(join(dstHome, "Library/LaunchAgents"), { recursive: true });
    fs.writeFileSync(join(dstHome, "Library/LaunchAgents/fleet-fleetd-current.plist"), "<plist/>");

    // 1. When fleetd is running, open --here suggests launchctl bootout
    const runningRes = await new Promise((resolvePromise, reject) => {
      const child = spawn(process.execPath, ["--import", preload, BOX_PACK, "open"], {
        env: { ...process.env, HOME: dstHome, PATH: `${binDir}:${process.env.PATH}`, PACK_HERE: "1", FLEETD_RUNNING: "1" },
        stdio: ["pipe", "pipe", "pipe"],
      });
      const err = [];
      child.stderr.on("data", (d) => err.push(d));
      child.on("error", reject);
      child.on("close", (code) => resolvePromise({ code, stderr: Buffer.concat(err).toString("utf8") }));
      child.stdin.end(saved.stdout);
    });
    assert.notEqual(runningRes.code, 0);
    assert.match(runningRes.stderr, /launchctl bootout gui\/\$\(id -u\)\/fleet-fleetd-current/);
    assert.equal(runningRes.stderr.includes("systemctl"), false);

    // 2. When fleetd is stopped, open --here succeeds and suggests launchctl bootstrap
    const openRes = await new Promise((resolvePromise, reject) => {
      const child = spawn(process.execPath, ["--import", preload, BOX_PACK, "open"], {
        env: { ...process.env, HOME: dstHome, PATH: `${binDir}:${process.env.PATH}`, PACK_HERE: "1", FLEETD_RUNNING: "0" },
        stdio: ["pipe", "pipe", "pipe"],
      });
      const out = [], err = [];
      child.stdout.on("data", (d) => out.push(d));
      child.stderr.on("data", (d) => err.push(d));
      child.on("error", reject);
      child.on("close", (code) => resolvePromise({ code, stdout: Buffer.concat(out).toString("utf8"), stderr: Buffer.concat(err).toString("utf8") }));
      child.stdin.end(saved.stdout);
    });
    assert.equal(openRes.code, 0, `darwin open failed: ${openRes.stderr}`);
    assert.match(openRes.stdout, /launchctl bootstrap gui\/\$\(id -u\) ~\/Library\/LaunchAgents\/fleet-fleetd-current\.plist/);
    assert.equal(openRes.stdout.includes("systemctl"), false);
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});
