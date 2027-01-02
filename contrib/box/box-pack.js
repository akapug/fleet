#!/usr/bin/env node
// Packs a Fleet and opens the pack: in a box (this folder), and on a computer where Fleet is installed. contrib/box/pack calls it.
//   box-pack save   writes a pack of the running Fleet to standard output
//   box-pack mark NAME   the pack that was just saved arrived whole under this name
//   box-pack open   reads a pack from standard input: into an empty /state, or into an installed Fleet nobody has worked in yet
//   box-pack resume NAME  (fleet-box, after an open) starts the agent in its old session
//   box-pack restore   (fleet-box, once, after an open) the old public keys are put back, open tasks filed again
//   box-pack wake   (a computer, after an open, once Fleet runs) its projects and agents, each in its old session; again for those that waited
//   box-pack free   (a computer) says why no pack can be opened here, or nothing
//   box-pack take_back FILE   (fleet-box, at a start) takes the box's own word on who may ask its agents out of a settings file
//   box-pack status   one line: when the last good pack was made
// A pack is one line "FLEET-PACK 1 <sha256> <bytes>" and then a tar.zst. Only what is named here goes in.
// PACK_HERE=1 says that this is a computer: the home is a person's own, and nothing in it that is not named here is read or changed.
import { spawn, spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import * as fs from "node:fs";
import { tmpdir } from "node:os";
import { basename, dirname, join, relative } from "node:path";
import { DatabaseSync } from "node:sqlite";

const here = process.env.PACK_HERE === "1";
const home = process.env.HOME;
const G = join(home, ".fleet/_global");
const F = join(G, "fleetd-front");
const note = G + "/box-pack.json", pending = G + "/box-restore.json", stash = G + "/box-restore";

// Never in a pack: every sign-in, key and token of Fleet, of Fab and of the agent programs. Their secret values are
// also looked for in everything that does go in, and blanked.
const LEFT_OUT = [
  ["Fleet: the server's, the agents' and the units' keys",
    [G + "/keys", G + "/unit-keys", F + "/admin-key.json", F + "/agreement-key", F + "/state.sqlite3"]],
  ["Fleet: web page sessions, page tokens and the phone push key", [F + "/run"]],
  ["Fleet: the secrets store (fleet secrets) and service tokens", [G + "/tool-secrets", G + "/secrets", G + "/state/credentials", G + "/mgmt.token"]],
  ["Fab: its tokens", [home + "/.local/share/fabd/credentials", process.env.FABD_TOKEN_FILE]],
  ["Agent programs: OpenCode sign-ins (files, and the account, credential and env_secret tables)",
    [home + "/.local/share/opencode/auth.json", home + "/.local/share/opencode/mcp-auth.json"]],
  ["Agent programs: Claude, Codex, Gemini, Antigravity, Devin and Grok sign-ins",
    [home + "/.gemini/oauth_creds.json", home + "/.local/share/devin/credentials.toml", home + "/.grok/auth.json"]],
  ["Git, GitHub, ssh, network and phone sign-ins, and keys of a model proxy",
    [home + "/.netrc", home + "/.git-credentials", home + "/.config/gh", home + "/.npmrc", home + "/.aws", home + "/.android/adbkey", home + "/.cli-proxy-api"]],
];
// Folders that hold much beside their sign-ins: there a file counts by its name, or as a private key. In a box they are small, and every file counts.
const MIXED = [home + "/.fab", home + "/.ssh", home + "/.config/devin", home + "/.config/orca", home + "/.local/share/tailscale"];
// In the folder an agent program calls its home, files where a key may stand among settings: its value is taken by the name it has.
const HOME_FILES = [".credentials.json", "auth.json", ".claude.json", ".claude.json.backup", "settings.json", "settings.local.json", "config.toml", ".env"];
const SECRET_TABLES = ["account", "account_state", "control_account", "credential", "env_secret", "machine"];
const STORE_DIRS = ["priors", "premises", "heuristics", "lexicon", "references", "constraints", "adopted", "culture/store"];
// Of a project's commits, those its remote does not have.
const OWN = ["--not", "--remotes=origin"];
const TRUNK = /^fab\.trunk(Ref|Remote)$/;   // the only settings of a project's git that a pack may bring
const BRIEFS = ".fab/_global/dispatch-briefs";
const SIGN_IN_FILES = /^(auth\.json|mcp-auth\.json|\.credentials\.json|oauth_creds\.json|agent-mcp-key|.*\.(token|key|pem|p8))$/;

const KEY_NAME = /token|secret|passw|private|seed|api_?key|^key$|refresh|^access|credential|cookie|bearer|authorization|^value$|sk_hex/i;

const die = (m) => { console.error("box-pack: " + m); process.exit(1); };
const run = (cmd, opt = {}) => spawnSync(cmd[0], cmd.slice(1), { encoding: "utf8", stdio: ["ignore", "pipe", "pipe"], maxBuffer: 1 << 29, ...opt });
const sleep = (ms) => Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, ms);
const sh = (cmd, opt = {}) => {
  const r = run(cmd, opt);
  if (r.status !== 0 && !opt.may) throw new Error(cmd.slice(0, 4).join(" ") + ": " + (r.stderr || r.stdout || r.error?.message || "").trim().slice(-900));
  return r.status === 0 ? r.stdout : null;
};
const exists = (p) => !!p && fs.existsSync(p);
const files = (p) => !exists(p) ? [] : fs.lstatSync(p).isDirectory() ? fs.readdirSync(p).flatMap((n) => files(join(p, n))) : fs.lstatSync(p).isFile() ? [p] : [];
const under = (d) => !exists(d) ? [] : fs.readdirSync(d).map((n) => join(d, n));
const read = (f) => JSON.parse(fs.readFileSync(f, "utf8"));
async function shaFile(file) {
  const h = createHash("sha256");
  for await (const chunk of fs.createReadStream(file)) h.update(chunk);
  return h.digest("hex");
}
const put = (to, data) => { fs.mkdirSync(dirname(to), { recursive: true }); fs.writeFileSync(to, data, { mode: 0o600 }); };
const copy = (from, to) => { fs.mkdirSync(dirname(to), { recursive: true }); fs.copyFileSync(from, to); };

// Files a server is writing: copy them all, and again if any of them moved meanwhile. A line still being written is cut.
function still(pairs, lines) {
  const stamp = () => pairs.map(([f]) => { try { const s = fs.statSync(f); return s.size + ":" + s.mtimeMs; } catch { return "-"; } }).join();
  for (let i = 0; i < 40; i++) {
    const before = stamp();
    const read = pairs.flatMap(([f, to]) => exists(f) ? [[to, fs.readFileSync(f)]] : []);
    if (stamp() === before) return read.forEach(([to, b]) => put(to, lines && /\.(jsonl|log)$/.test(to) ? b.subarray(0, b.lastIndexOf(10) + 1) : b));
    sleep(250);
  }
  throw new Error("Fleet kept writing for 10 s; try again in a minute");
}
const tree = (from, to, keep = () => true) => files(from).filter((f) => keep(relative(from, f))).map((f) => [f, join(to, relative(from, f))]);

// The program an agent runs, and the folder that program calls its home: its sign-in lies there beside its talk.
const program = (s) => s.cli ?? (/^claude/.test(s.harness ?? "") ? "claude" : s.family ?? "");
const programHome = (s) => s.config_home || (
  program(s) === "codex"
    ? s.agent_cmd?.match(/CODEX_HOME=["']?([^\s"']+)/)?.[1] ?? join(home, ".codex")
    : program(s) === "claude"
      ? s.agent_cmd?.match(/CLAUDE_CONFIG_DIR=["']?([^\s"']+)/)?.[1] ?? (process.env.CLAUDE_CONFIG_DIR || join(home, ".claude"))
      : null
);
const programHomes = () => [...new Set([...seats().map(programHome), home + "/.claude", process.env.CLAUDE_CONFIG_DIR, home + "/.codex", process.env.CODEX_HOME, home + "/.fleet/fleet-claude-home",
  ...[home + "/.fleet/homes", home + "/.claude-homes", home + "/.codex-homes"].flatMap(under), ...under(G + "/seats").map((d) => d + "/claude")])].filter(Boolean);

function mixed(dir, depth = 0) {
  if (!exists(dir) || depth > 5) return [];
  return fs.readdirSync(dir, { withFileTypes: true }).flatMap((e) => {
    const f = join(dir, e.name);
    if (e.isDirectory()) return /^(jobs|rooms|work|trees?|cas|blobs|dispatch-briefs|node_modules)$/.test(e.name) ? [] : mixed(f, depth + 1);
    if (!e.isFile() || fs.statSync(f).size > 1 << 20) return [];
    if (SIGN_IN_FILES.test(e.name) || /\/(credentials|fabd-client)\//.test(f) || /auth|token|credential|secret/i.test(e.name)) return [f];
    const head = Buffer.alloc(11), fd = fs.openSync(f, "r");
    try { fs.readSync(fd, head, 0, 11, 0); } finally { fs.closeSync(fd); }
    return head.toString() === "-----BEGIN " ? [f] : [];
  });
}

function secretValues() {
  const found = new Set();
  const take = (v) => { if (typeof v === "string") for (const one of [v.trim(), v.trim().replace(/^(bearer|basic|token)\s+/i, "")]) if (one.length >= 8) found.add(one); };
  const walk = (o, secret) => {
    if (typeof o === "string") return secret && take(o);
    if (o && typeof o === "object") for (const [k, v] of Object.entries(o)) if (!k.startsWith("cached")) walk(v, secret || KEY_NAME.test(k));
  };
  const named = (text) => { for (const [, name, v] of text.matchAll(/([\w.-]*(?:token|secret|passw|api_?key|credential|authorization)[\w.-]*)["']?\s*[=:]\s*["']?((?:bearer |basic )?[^\s"',}]{8,})/gi)) if (!/_(var|file|path|dir)$/i.test(name)) take(v); };
  const whole = LEFT_OUT.flatMap(([, ps]) => ps.flatMap(files)).concat(files(G + "/seats").concat(files(F)).filter((f) => SIGN_IN_FILES.test(basename(f))),
    MIXED.flatMap((d) => here || d.endsWith("/.fab") ? mixed(d) : files(d)));
  for (const f of whole) {
    if (fs.statSync(f).size > 1 << 20 || /sqlite|\.db|\.pub$|known_hosts/.test(f)) continue;
    const text = fs.readFileSync(f, "utf8");
    try { walk(JSON.parse(text), false); continue; } catch {}
    for (const line of text.split("\n")) {
      if (line.startsWith("-----") || line.startsWith("#")) continue;
      for (const word of line.split(/[\s=:@"']+/)) if (word.length >= 16 && /\d/.test(word) && /[A-Za-z]/.test(word)) take(word);
      if (!/\s/.test(line.trim())) take(line);
    }
  }
  for (const f of [home + "/.claude.json", ...programHomes().flatMap((d) => HOME_FILES.map((n) => join(d, n)))]) {
    if (!exists(f)) continue;
    const text = fs.readFileSync(f, "utf8");
    try { walk(JSON.parse(text), false); } catch { named(text); }
  }
  // What the shell that asks for the pack was given.
  for (const [k, v] of Object.entries(process.env)) if (/(_KEY|TOKEN|SECRET|PASSWORD)$/i.test(k) && !v.startsWith("/")) take(v);
  for (const p of projects()) take(sh(["git", "-C", p.path, "remote", "get-url", "origin"], { may: true })?.match(/^\w+:\/\/([^/@]+)@/)?.[1].split(":").pop());
  for (const f of files(G + "/seats").filter((f) => f.endsWith("/opencode.db"))) {
    const db = new DatabaseSync(f);
    for (const t of SECRET_TABLES) try {
      for (const row of rows(db, "select * from " + t)) for (const [k, v] of Object.entries(row)) if (/token|value|key|secret/i.test(k)) take(String(v ?? ""));
    } catch {}
    db.close();
  }
  return [...found];
}
// Whole numbers come as BigInt: one past 2^53 would stop the reader.
const rows = (db, sql) => { const q = db.prepare(sql); q.setReadBigInts(true); return q.all(); };

// A secret value also as base64 and hex, the forms a tool output tends to show it in, and as JSON writes it.
const forms = (v) => [v, JSON.stringify(v).slice(1, -1), Buffer.from(v).toString("base64").replace(/=+$/, ""), Buffer.from(v).toString("hex")];
// Fleet's own pattern ends with the first line of a private key; what is secret comes after it.
const PRIVATE_KEY = /-----BEGIN [A-Z ]*PRIVATE KEY-----(?:\s+[A-Za-z0-9+\/=]{16,})*(?:\s+[A-Za-z0-9+\/=]{1,15}(?=\s*-----END))?/g;
function blanker(values, patterns) {
  const words = values.flatMap(forms);
  return (text) => {
    for (const w of words) if (text.includes(w)) text = text.split(w).join("*".repeat(w.length));
    // A new line in JSON is written \n, and its n would hide the start of a key from the patterns: they look at the text with blanks there.
    const seen = text.replace(/\\+(?:[nrtbf]|u[0-9a-fA-F]{4})/g, (m) => " ".repeat(m.length));
    const found = (patterns.length ? [...patterns, PRIVATE_KEY] : []).flatMap((p) => [...seen.matchAll(p)].map((m) => [m.index, m.index + m[0].length]));
    let out = "", at = 0;
    for (const [from, to] of found.sort((a, b) => a[0] - b[0])) if (to > at) { out += text.slice(at, Math.max(at, from)) + "*".repeat(to - Math.max(at, from)); at = to; }
    return wrapped(out + text.slice(at), words);
  };
}

// A known value that was wrapped over lines: looked for once more with the line breaks taken out. Only its own
// characters are blanked; the breaks stay, and the text keeps its length.
const BREAK = /(?:\r|\n|\\+[rn])+[ \t]*/g;
function wrapped(text, words) {
  const pieces = []; // [where it starts in the joined text, where it starts in this one]
  let joined = "", at = 0;
  for (const m of text.matchAll(BREAK)) { pieces.push([joined.length, at]); joined += text.slice(at, m.index); at = m.index + m[0].length; }
  if (!pieces.length) return text;
  pieces.push([joined.length, at]);
  joined += text.slice(at);
  for (const w of words) for (let i = joined.indexOf(w); i >= 0; i = joined.indexOf(w, i + w.length))
    pieces.forEach(([j, t], k) => {
      const from = Math.max(i, j), to = Math.min(i + w.length, pieces[k + 1]?.[0] ?? joined.length);
      if (to > from) text = text.slice(0, t + from - j) + "*".repeat(to - from) + text.slice(t + to - j);
    });
  return text;
}

function blankDb(path, blank) {
  const db = new DatabaseSync(path);
  const tables = rows(db, "select name from sqlite_master where type='table' and name not like 'sqlite_%'").map((r) => r.name);
  let n = 0;
  for (const t of tables) {
    if (SECRET_TABLES.includes(t)) { db.exec(`delete from "${t}"`); continue; }
    for (const row of rows(db, `select rowid as r, * from "${t}"`)) for (const [col, v] of Object.entries(row)) {
      if (col === "r" || v === null || typeof v === "number" || typeof v === "bigint") continue;
      const was = typeof v === "string" ? v : Buffer.from(v).toString("latin1");
      const now = blank(was);
      if (now !== was) { db.prepare(`update "${t}" set "${col}" = ? where rowid = ?`).run(typeof v === "string" ? now : Buffer.from(now, "latin1"), row.r); n++; }
    }
  }
  db.exec("vacuum");
  db.exec("pragma journal_mode=delete");
  db.close();
  return n;
}

// The books that "fleetd moved-in" proves record by record (internal task 16997): byte for byte. Where a secret value stands in one, its records are
// blanked and Fleet's own code proves the copy and seals the blanked one anew; no record that was changed otherwise gets through.
function packBook(dir, blank) {
  const from = dirname(dir) + "/book", to = join(dir, "tasks/book");
  fs.rmSync(from, { recursive: true, force: true });
  still(["follow.jsonl", "follow.jsonl.chain", "follow.jsonl.custody.json", "follow.jsonl.volume", "owner-decisions.jsonl", "owner-decisions.jsonl.chain",
    "owner-asks.jsonl", "owner-asks.jsonl.chain"].map((n) => [join(G, n), join(from, n)]));
  // A file of a long task's old comments is named after its words: blanked, the book no longer proves it.
  for (const f of files(join(dir, "tasks/briefs"))) { const was = fs.readFileSync(f).toString("latin1"); if (blank(was) !== was) throw new Error("a secret value stands in the old comments of a very long task"); }
  let changed = false;
  for (const f of files(from)) {
    const was = fs.readFileSync(f).toString("latin1"), now = f.endsWith(".jsonl") ? blank(was) : was;
    changed ||= now !== was;
    put(join(to, relative(from, f)), Buffer.from(now, "latin1"));
  }
  let said = "";
  if (changed) {
    const r = run(["fleetd", "blanked-book", from, to]);
    if (r.status !== 0) throw new Error(r.stderr.trim().split("\n")[0].slice(0, 200));   // an older fleetd: unknown argument
    said = r.stdout.trim();
  }
  if (files(to).some((f) => { const was = fs.readFileSync(f).toString("latin1"); return blank(was) !== was; })) throw new Error("a secret value is left in it");
  return said && "a secret value stood in the task book and is written as ****: " + said.replace(/^fleetd blanked-book: /, "");
}

// Only NAME.json is an agent's record; what is kept beside it under other endings names the agent too.
const seats = () => files(F + "/seats").filter((f) => f.endsWith(".json")).map((f) => [basename(f, ".json"), read(f)]).filter(([name, s]) => s.seat === name).map(([, s]) => s);
// The marks of an agent that somebody stopped: they travel, or it would run again where the pack is opened.
const down = (s) => { const marks = ["stopped", "desired_down", "archived", "retired"].filter((k) => s[k]); return marks.length ? Object.fromEntries(marks.map((k) => [k, s[k]])) : undefined; };
const projects = () => exists(G + "/registry.json") ? Object.values(read(G + "/registry.json").projects ?? {}) : [];

// An agent's own talk with its program: the one conversation its record names, never the folder it lies in, which holds the
// sign-in and may hold a person's own conversations. OpenCode keeps all of an agent's in one file, copied where build says.
function packTalk(s, to) {
  const at = programHome(s), id = s.session, name = { claude: "Claude Code", codex: "Codex" }[program(s)];
  if (!id) return "";
  if (!name) return "agent " + s.seat + ": its conversation with " + (program(s) || "its program") + " stays behind, it begins a new one";
  if (!/^[\w-]{8,}$/.test(id) || !at) return "agent " + s.seat + ": its record names no conversation that can be looked up, it begins a new one";
  if (name === "Codex") {
    for (const sub of ["sessions", "archived_sessions"]) {
      const base = join(at, sub);
      const f = files(base).find((f) => f.endsWith(id + ".jsonl"));
      if (f) return still([[f, join(to, "talk", relative(base, f))]], true), "";
    }
  } else for (const d of under(at + "/projects")) if (exists(join(d, id + ".jsonl")))
    return still([[join(d, id + ".jsonl"), join(to, "talk", id + ".jsonl")], ...tree(join(d, id), join(to, "talk", id)), ...tree(d + "/memory", to + "/talk/memory")], true), "";
  return "agent " + s.seat + ": its conversation with " + name + " was not found, it begins a new one";
}

// Is one of these values in what this command prints? Read as it comes: a project's history can be larger than the memory.
async function printsOne(cmd, blank) {
  const p = spawn(cmd[0], cmd.slice(1), { stdio: ["ignore", "pipe", "ignore"] });
  const ended = new Promise((done) => p.on("close", done).on("error", done));
  let text = "";
  const found = () => blank(text) !== text;
  for await (const part of p.stdout) {
    text += part.toString("latin1");
    if (text.length < 1 << 22) continue;
    if (found()) { p.kill(); return true; }
    text = text.slice(-(1 << 14));
  }
  if (await ended) throw new Error(cmd.slice(0, 4).join(" ") + " did not end well");
  return found();
}

// Takes the word fleet-box wrote into seat.shared_families (it stands in box-shares) out of a settings file, also where a write
// with an end keeps it to come back; true when it was there. Where it is not, the owner took it out or wrote his own list.
function takeBack(file, own = G + "/box-shares") {
  if (!exists(own) || !exists(file)) return false;
  const key = "seat.shared_families", word = fs.readFileSync(own, "utf8").trim(), all = read(file), until = all._settings_until?.[key];
  let had = false;
  for (const [at, name] of [[all, key], [until, "prior"]]) {
    const mine = at?.[name];
    if (!mine?.add?.includes(word)) continue;
    had = true; mine.add = mine.add.filter((w) => w !== word);
    if (name === key && !mine.add.length && !mine.drop?.length) delete at[name];
  }
  if (had) { put(file + ".box", JSON.stringify(all, null, 2) + "\n"); fs.renameSync(file + ".box", file); }
  return had;
}

async function build(dir) {
  const say = [];
  sh(["fleet", "chat", "log-flush"]);
  still([...tree(G + "/journal", dir + "/talk/journal", (r) => !r.endsWith(".lock")),
    ...tree(F + "/chat", dir + "/talk/chat", (r) => /^([^/]+\.jsonl|dm\/.*|\.dm-redirect\..*|state\/(ack|lastread|seen)\/.*)$/.test(r))], true);
  const tasks = JSON.parse(sh(["fleet", "task", "list", "--json", "--comments", "--all-projects"]));
  put(dir + "/tasks/open.json", JSON.stringify(tasks, null, 1));
  // A very long task's oldest comments leave its line for files of their own (fleetd-tasks archive.rs).
  for (const [f, to] of tree(join(home, BRIEFS), dir + "/tasks/briefs")) {
    let kind = "";
    try { kind = JSON.parse(fs.readFileSync(f, "utf8")).kind; } catch {}
    if (String(kind).startsWith("task-comment")) copy(f, to);
  }
  for (const d of STORE_DIRS) for (const [f, to] of tree(join(G, d), join(dir, "store/_global", d))) copy(f, to);
  for (const p of projects()) for (const d of STORE_DIRS) for (const [f, to] of tree(join(home, ".fleet", p.name, d), join(dir, "store", p.name, d))) copy(f, to);
  still([[G + "/settings.json", dir + "/settings.json"]]);
  // The next box has a model server of its own, and earns its own word on who may ask its agents.
  // Where the owner took the word out, the mark goes along, and the next box leaves it out too.
  if (!takeBack(dir + "/settings.json") && exists(G + "/box-shares")) copy(G + "/box-shares", dir + "/box-shares");
  // A box: the names its models ever had, for an old session asks for its model by the name of that day. Never their server's address.
  const models = exists(G + "/box-model.json") && read(G + "/box-model.json").provider?.local?.models;
  if (models) put(dir + "/box-model.json", JSON.stringify({ provider: { local: { models: Object.fromEntries(Object.keys(models).map((n) => [n, {}])) } } }));

  // The public halves of the keys, so the old talk still reads as signed by who wrote it. The room line signs the site's
  // rows with the services' keys too (unit-keys/, fleet unit enrol), and there the holder is the name the estate's unit
  // map gives that very file (store.rs:1266); a unit-keys file the map does not name is nobody's, so it stays out.
  // A third element says a half is a service's: the restore puts it where the store reads service keys, and names it.
  const half = (f) => { try { const hex = JSON.parse(fs.readFileSync(f, "utf8")).public_key_hex; return /^[0-9a-f]{64}$/.test(hex) ? hex : null; } catch { return null; } };
  let units = {};
  try { units = read(G + "/unit-identities.json").units ?? {}; } catch { units = {}; }
  const pub = [["admin", F + "/admin-key.json"], ...files(G + "/keys").map((f) => [f.split("/").pop().replace(/\.json$/, ""), f])]
    .flatMap(([who, f]) => { const hex = half(f); return hex ? [[who.split("@")[0], hex]] : []; })
    .concat(files(G + "/unit-keys").map((f) => {
      const stem = f.split("/").pop().replace(/\.json$/, ""), hex = half(f);
      const named = units[stem];
      return hex && named?.key === f && named.name ? [[named.name, hex, stem]] : [];
    }).flat());
  put(dir + "/talk/public-keys.json", JSON.stringify(pub));

  const agents = seats();
  // The team as a file of box-team's, with the names, so that the new box sets up the same agents.
  const teams = {};
  const members = agents.map((s) => {
    teams[s.project] ??= JSON.parse((s.project && sh(["fleet", "team", s.project, "--json"], { may: true })) || "{}").members ?? [];
    const at = teams[s.project].find((m) => m.seat === s.seat);
    return Object.fromEntries(Object.entries({ seat: s.seat, role: s.role === "expert" ? "expert" : at?.role ?? s.role ?? "builder", program: program(s) || undefined, family: s.family,
      model: s.model, room: s.room === s.project ? undefined : s.room, stands_in: at?.stands_in }).filter(([, v]) => v));
  });
  // By name: "fleet seat add" takes PROJECT-FAMILY before PROJECT-FAMILY-2.
  members.sort((a, b) => a.seat.localeCompare(b.seat, "en", { numeric: true }));
  put(dir + "/team.json", JSON.stringify({ members }));
  // Who was told to rest or to stop stays so (fleet seat rest, fleet stop).
  still([...tree(G + "/.state/seat-rest", dir + "/rests/.state/seat-rest", (r) => r.endsWith(".json")), [G + "/fleet_drain/stop.json", dir + "/rests/fleet_drain/stop.json"]]);

  for (const s of agents) {
    const oc = join(G, "seats", s.seat, "opencode");
    const db = oc + "/data/opencode/opencode.db", to = join(dir, "agents", s.seat, "opencode.db");
    if (exists(db)) {
      fs.mkdirSync(dirname(to), { recursive: true });
      const src = new DatabaseSync(db); src.exec("pragma busy_timeout=20000"); src.prepare("vacuum into ?").run(to); src.close();
    } else { const why = packTalk(s, join(dir, "agents", s.seat)); if (why) say.push(why); }
    still([[oc + "/state/opencode/prompt-history.jsonl", join(dir, "agents", s.seat, "prompt-history.jsonl")]], true);
  }

  const repos = [];
  for (const p of projects()) {
    if (p.kind !== "git" || !sh(["git", "-C", p.path, "rev-list", "--all", "-n", "1"], { may: true })?.trim()) { say.push("project " + p.name + ": its folder is not packed (not a git folder with a commit)"); continue; }
    const origin = sh(["git", "-C", p.path, "remote", "get-url", "origin"], { may: true })?.trim();
    const local = origin?.startsWith("/") && exists(origin) ? origin : null;
    // One that lies outside the home gets a folder of its name in the home where the pack is opened.
    const place = (at, name) => at.startsWith(home + "/") ? relative(home, at) : name;
    const repo = { name: p.name, path: place(p.path, p.name), was: p.path, head: sh(["git", "-C", p.path, "branch", "--show-current"]).trim(),
      origin: local && place(local, p.name + ".git"), url: local ? undefined : origin?.replace(/^(\w+:\/\/)[^/@]+@(?=[^/]+)/, (all, at) => /^ssh/.test(at) ? all : at),
      user: ["name", "email"].map((k) => sh(["git", "-C", p.path, "config", "user." + k], { may: true })?.trim() ?? ""),
      trunk: ["fab.trunkRef", "fab.trunkRemote"].map((k) => [k, sh(["git", "-C", p.path, "config", "--local", k], { may: true })?.trim()]).filter(([, v]) => v) };
    fs.mkdirSync(dir + "/projects", { recursive: true });
    // Its code is on its remote: only what is nowhere but here goes in, beside the address.
    if (process.env.PACK_LEAN === "1" && repo.url && sh(["git", "-C", p.path, "rev-list", "--remotes=origin", "-n", "1"], { may: true })?.trim()) {
      repo.lean = true;
      const to = join(dir, "projects", p.name + ".own.bundle"), n = +sh(["git", "-C", p.path, "rev-list", "--count", "--all", ...OWN]);
      const only = !n ? [] : (sh(["git", "-C", p.path, "bundle", "create", "--quiet", to, "--all", ...OWN], { may: true }) === null ? [] : sh(["git", "bundle", "list-heads", to]).split("\n").map((l) => l.split(" refs/")[1]?.replace(/^heads\//, "")).filter(Boolean));
      say.push("project " + p.name + ": its code is on " + repo.url + " and not in here" + (!n ? "" : only.length ? "; what is only on this computer IS in here, " + n + " commit" + (n > 1 ? "s" : "") + ": " + only.slice(0, 8).join(", ") + (only.length > 8 ? " and " + (only.length - 8) + " more" : "")
        : "; " + n + " commit" + (n > 1 ? "s" : "") + " only on this computer, on no branch, NOT in here"));
    } else for (const [kind, from] of [["work", p.path], ["origin", local]]) if (from) sh(["git", "-C", from, "bundle", "create", "--quiet", join(dir, "projects", p.name + "." + kind + ".bundle"), "--all"]);
    const loose = sh(["git", "-C", p.path, "worktree", "list", "--porcelain"]).split("\n").filter((l) => l.startsWith("worktree "))
      .reduce((n, l) => n + (sh(["git", "-C", l.slice(9), "status", "--porcelain"], { may: true })?.split("\n").filter(Boolean).length ?? 0), 0);
    if (loose) say.push("project " + p.name + ": " + loose + " changed files are in no commit and are NOT in the pack");
    repos.push(repo);
  }

  const patterns = JSON.parse(sh(["fleet", "settings", "get", "judge.secret_value_patterns", "--json"])).value.map((p) => new RegExp(p, "g"));
  const values = secretValues(), blank = blanker(values, patterns);
  let blanked = 0;
  // Again where Fleet was writing a task at that moment.
  for (let i = 1; ; i++) try { const said = packBook(dir, blank); if (said) say.push(said); break; } catch (e) {
    fs.rmSync(dir + "/tasks/book", { recursive: true, force: true });
    if (i === 3) { say.push("the old task book holds a secret value and is left out (" + e.message + "): the open tasks are in the pack, blanked, the finished ones are NOT"); break; }
    sleep(1000);
  }
  for (const f of files(dir)) {
    const rel = relative(dir, f);
    if (f.endsWith(".db")) blanked += blankDb(f, blank);
    else if (rel.startsWith("projects/") || rel.startsWith("tasks/book/")) continue;
    else {
      const was = fs.readFileSync(f).toString("latin1");
      let now = blank(was);
      if (rel === "settings.json") now = now.replace(/([A-Z_]*(?:KEY|TOKEN|SECRET|PASSWORD)[A-Z_]*=)(?!\$)[^\s"'\\]+/g, "$1***");
      if (now !== was) { put(f, Buffer.from(now, "latin1")); blanked++; }
    }
  }
  // Committed files are packed by git, compressed: look through the history itself.
  for (const r of repos) {
    // Only the known sign-ins here: a test file of a project may well look like a key.
    if (await printsOne(["git", "-C", r.was, "log", "--all", ...(r.lean ? OWN : []), "-p", "--text", "--format=%B"], blanker(values, []))) {
      for (const k of ["work", "origin", "own"]) fs.rmSync(join(dir, "projects", r.name + "." + k + ".bundle"), { force: true });
      r.left = !r.lean; say.push("project " + r.name + ": a secret value is committed in it, so its commits " + (r.lean ? "that are only on this computer " : "") + "are NOT in the pack");
    }
  }
  const open = (Array.isArray(tasks) ? tasks : []).filter((t) => t.state !== "done" && !t.closed);
  const manifest = { made_at: new Date().toISOString(), from: here ? "computer" : "box", home, repos,
    agents: agents.map((s) => ({ seat: s.seat, session: s.session, family: s.family, program: program(s), project: s.project, harness: s.harness, model: s.model, provider: s.provider,
      role: s.role, room: s.room, cwd: s.worktree, down: down(s), home: s.config_home?.startsWith(home + "/") ? relative(home, s.config_home) : undefined,
      talk: ["talk", "opencode.db"].some((n) => exists(join(dir, "agents", s.seat, n))) })),
    open_tasks: open.length, left_out: [...LEFT_OUT.map(([what]) => what), ...(here ? ["The agents' own settings, skills and plugins, and every other file of this home"] : [])], blanked, notes: say, files: {} };
  for (const f of files(dir)) manifest.files[relative(dir, f)] = await shaFile(f);
  put(dir + "/manifest.json", JSON.stringify(manifest, null, 1));
  return manifest;
}

// Whoever made a pack may have put anything in it. So before anything of it is written, its list is read: plain files and folders inside its
// own folder, and so much of them. A link, a device, a pipe, a name that leads out, a file that would run as its owner: no pack of ours.
const [DEFAULT_BYTES_MAX, FILES_MAX, TAR_META_MAX] = [4 * 2 ** 30, 200000, 1 << 20];

function bytesMax() {
  const raw = process.env.FLEET_PACK_BYTES_MAX;
  if (raw === undefined || raw === "") return DEFAULT_BYTES_MAX;
  const n = Number(raw);
  if (!Number.isFinite(n) || n <= 0) throw new Error("invalid FLEET_PACK_BYTES_MAX: " + raw);
  return Math.floor(n);
}

function isZeroBlock(buf) {
  for (let i = 0; i < 512; i++) if (buf[i] !== 0) return false;
  return true;
}

function readTarStr(buf, start, len) {
  let end = start;
  const max = start + len;
  while (end < max && buf[end] !== 0) end++;
  return buf.subarray(start, end).toString("utf8");
}

function parseTarInt(buf, start, len, allowBase256 = false) {
  if (allowBase256 && (buf[start] & 0x80) !== 0) {
    if ((buf[start] & 0x40) !== 0) return null;
    let val = BigInt(buf[start] & 0x7f);
    for (let i = start + 1; i < start + len; i++) val = (val << 8n) | BigInt(buf[i]);
    if (val > BigInt(Number.MAX_SAFE_INTEGER)) return null;
    return Number(val);
  }
  const s = readTarStr(buf, start, len).trim();
  if (!/^[0-7]+$/.test(s)) return null;
  const n = parseInt(s, 8);
  return Number.isSafeInteger(n) && n >= 0 ? n : null;
}

function verifyTarChecksum(buf) {
  const stored = parseTarInt(buf, 148, 8, false);
  if (stored === null) return false;
  let unsignedSum = 0, signedSum = 0;
  for (let i = 0; i < 512; i++) {
    const b = i >= 148 && i < 156 ? 0x20 : buf[i];
    unsignedSum += b;
    signedSum += b >= 128 ? b - 256 : b;
  }
  return stored === unsignedSum || stored === signedSum;
}

function parsePaxRecords(buf, target, isGlobal) {
  let off = 0;
  while (off < buf.length) {
    const sp = buf.indexOf(0x20, off);
    if (sp <= off) throw new Error("malformed PAX header: missing record length");
    const lenStr = buf.subarray(off, sp).toString("ascii");
    if (!/^[1-9]\d*$/.test(lenStr)) throw new Error("malformed PAX header: invalid length");
    const recLen = Number(lenStr);
    const end = off + recLen;
    if (!Number.isSafeInteger(recLen) || end > buf.length || end <= sp + 2 || buf[end - 1] !== 0x0a) {
      throw new Error("malformed PAX header: truncated record");
    }
    const eq = buf.indexOf(0x3d, sp + 1);
    if (eq <= sp + 1 || eq >= end - 1) throw new Error("malformed PAX header: missing '='");
    const key = buf.subarray(sp + 1, eq).toString("utf8");
    const valBuf = buf.subarray(eq + 1, end - 1);
    if (key.startsWith("GNU.sparse.")) throw new Error("it holds what no pack holds: sparse PAX entry (" + key + ")");
    if (key === "path" || key === "linkpath" || key === "size") {
      if (valBuf.includes(0)) throw new Error("it holds what no pack holds: NUL byte in PAX " + key);
      const val = valBuf.toString("utf8");
      if (isGlobal && val === "") delete target[key];
      else target[key] = val;
    }
    off = end;
  }
}

function validateEntryName(name) {
  if (!name || name.startsWith("/") || name.split("/").includes("..") || /[\x00-\x1f\x7f]/.test(name)) {
    throw new Error("it holds what no pack holds: " + JSON.stringify(name).slice(0, 200));
  }
}

async function onlyFiles(file) {
  const maxBytes = bytesMax();
  const streamLimit = maxBytes + 2 ** 28;
  const zstd = spawn("zstd", ["-dcq", "--", file], { stdio: ["ignore", "pipe", "pipe"] });
  let zstdErr = "", abortErr = null;
  zstd.stderr.on("data", (d) => { if (zstdErr.length < 2048) zstdErr += d.toString("utf8"); });
  const abort = (err) => {
    if (!abortErr) {
      abortErr = err;
      zstd.kill("SIGKILL");
    }
  };
  const zstdDone = new Promise((resolve) => {
    zstd.on("error", (e) => { abort(e); resolve({ code: 1, signal: null }); });
    zstd.on("close", (code, signal) => resolve({ code, signal }));
  });

  // Streaming POSIX/USTAR/PAX/GNU-longname 512-byte tar header validator (O(1) memory).
  let state = 0; // 0 = header, 1 = extended header payload, 2 = skip data/padding
  const headerBuf = Buffer.alloc(512);
  let headerFill = 0;
  let metaType = "", metaBuf = null, metaFill = 0, metaPad = 0;
  let skipRem = 0;
  let zeroBlocks = 0;
  let rawBytes = 0, bytes = 0, count = 0, metaCount = 0;
  const paxGlobal = {};
  let paxNext = null, gnuLongName = null, gnuLongLink = null;

  const finishMeta = () => {
    if (metaType === "x") {
      paxNext ??= {};
      parsePaxRecords(metaBuf, paxNext, false);
    } else if (metaType === "g") {
      parsePaxRecords(metaBuf, paxGlobal, true);
    } else if (metaType === "L" || metaType === "K") {
      const slice = metaBuf.length > 0 && metaBuf[metaBuf.length - 1] === 0 ? metaBuf.subarray(0, metaBuf.length - 1) : metaBuf;
      if (slice.includes(0)) throw new Error("it holds what no pack holds: NUL byte in GNU long header");
      const val = slice.toString("utf8");
      if (metaType === "L") gnuLongName = val;
      else gnuLongLink = val;
    }
    metaBuf = null;
    metaType = "";
    metaFill = 0;
  };

  const processHeader = () => {
    if (isZeroBlock(headerBuf)) {
      if (paxNext || gnuLongName !== null || gnuLongLink !== null) {
        throw new Error("truncated tar stream: dangling extended header before EOF");
      }
      zeroBlocks++;
      return;
    }
    if (zeroBlocks > 0) throw new Error("it holds what no pack holds: trailing data after tar EOF");
    if (!verifyTarChecksum(headerBuf)) throw new Error("it holds what no pack holds: invalid tar header checksum");

    const typeflag = String.fromCharCode(headerBuf[156]);
    const headerSize = parseTarInt(headerBuf, 124, 12, true);
    if (headerSize === null) throw new Error("it holds what no pack holds: invalid tar entry size");

    if (typeflag === "x" || typeflag === "g" || typeflag === "L" || typeflag === "K") {
      metaCount++;
      if (metaCount > FILES_MAX * 4) throw new Error("it holds too much: too many tar extended headers");
      if (headerSize > TAR_META_MAX) throw new Error("it holds too much: oversized tar extended header");
      metaType = typeflag;
      metaBuf = Buffer.alloc(headerSize);
      metaFill = 0;
      metaPad = (512 - (headerSize % 512)) % 512;
      if (headerSize === 0) finishMeta();
      else state = 1;
      return;
    }

    const mode = parseTarInt(headerBuf, 100, 8, false);
    if (mode === null) throw new Error("it holds what no pack holds: invalid tar mode");

    const magic = headerBuf.subarray(257, 263).toString("binary");
    const rawName = readTarStr(headerBuf, 0, 100);
    const prefix = magic === "ustar\0" ? readTarStr(headerBuf, 345, 155) : "";
    const ustarName = prefix ? prefix + "/" + rawName : rawName;
    const headerLink = readTarStr(headerBuf, 157, 100);

    const paxPath = paxNext && Object.hasOwn(paxNext, "path") ? paxNext.path : Object.hasOwn(paxGlobal, "path") ? paxGlobal.path : undefined;
    const paxLink = paxNext && Object.hasOwn(paxNext, "linkpath") ? paxNext.linkpath : Object.hasOwn(paxGlobal, "linkpath") ? paxGlobal.linkpath : undefined;
    const paxSizeStr = paxNext && Object.hasOwn(paxNext, "size") ? paxNext.size : Object.hasOwn(paxGlobal, "size") ? paxGlobal.size : undefined;

    let size = headerSize;
    if (paxSizeStr !== undefined) {
      if (!/^\d+$/.test(paxSizeStr)) throw new Error("it holds what no pack holds: invalid PAX size");
      const parsed = Number(paxSizeStr);
      if (!Number.isSafeInteger(parsed) || parsed < 0) throw new Error("it holds what no pack holds: invalid PAX size");
      size = parsed;
    }

    if (paxPath !== undefined && gnuLongName !== null && paxPath !== gnuLongName) {
      throw new Error("it holds what no pack holds: conflicting PAX and GNU longname headers");
    }
    const name = paxPath !== undefined ? paxPath : gnuLongName !== null ? gnuLongName : ustarName;
    const link = paxLink !== undefined ? paxLink : gnuLongLink !== null ? gnuLongLink : headerLink;
    const hadLongLink = gnuLongLink !== null;

    paxNext = null;
    gnuLongName = null;
    gnuLongLink = null;

    if (typeflag !== "0" && typeflag !== "\0" && typeflag !== "5") {
      throw new Error("it holds what no pack holds: disallowed tar entry type " + JSON.stringify(typeflag) + " for " + JSON.stringify(name).slice(0, 120));
    }
    if (link || hadLongLink) {
      throw new Error("it holds what no pack holds: unexpected link target on " + JSON.stringify(name).slice(0, 120));
    }
    validateEntryName(name);

    const isDir = typeflag === "5" || (typeflag === "\0" && name.endsWith("/"));
    if (isDir && size !== 0) {
      throw new Error("it holds what no pack holds: directory with non-zero size " + JSON.stringify(name).slice(0, 120));
    }
    const fileTypeBits = mode & 0o170000;
    if ((mode & ~0o177777) !== 0 || (mode & 0o7000) !== 0) {
      throw new Error("it holds what no pack holds: unsafe mode 0" + mode.toString(8) + " on " + JSON.stringify(name).slice(0, 120));
    }
    if (fileTypeBits !== 0 && fileTypeBits !== (isDir ? 0o040000 : 0o100000)) {
      throw new Error("it holds what no pack holds: unexpected mode type 0" + mode.toString(8) + " on " + JSON.stringify(name).slice(0, 120));
    }

    count++;
    bytes += size;
    if (bytes > maxBytes || count > FILES_MAX) {
      throw new Error("it holds too much: " + count + " files, " + Math.round(bytes / 2 ** 20) + " MB");
    }

    const pad = (512 - (size % 512)) % 512;
    skipRem = size + pad;
    if (skipRem > 0) state = 2;
  };

  try {
    for await (const chunk of zstd.stdout) {
      if (abortErr) break;
      rawBytes += chunk.length;
      if (rawBytes > streamLimit) {
        abort(new Error("it holds too much: stream exceeded " + Math.round(maxBytes / 2 ** 20) + " MB"));
        break;
      }
      let pos = 0;
      while (pos < chunk.length && !abortErr) {
        if (state === 0) {
          const take = Math.min(512 - headerFill, chunk.length - pos);
          chunk.copy(headerBuf, headerFill, pos, pos + take);
          headerFill += take;
          pos += take;
          if (headerFill === 512) {
            headerFill = 0;
            processHeader();
          }
        } else if (state === 1) {
          const take = Math.min(metaBuf.length - metaFill, chunk.length - pos);
          chunk.copy(metaBuf, metaFill, pos, pos + take);
          metaFill += take;
          pos += take;
          if (metaFill === metaBuf.length) {
            finishMeta();
            if (metaPad > 0) {
              skipRem = metaPad;
              metaPad = 0;
              state = 2;
            } else {
              state = 0;
            }
          }
        } else {
          const take = Math.min(skipRem, chunk.length - pos);
          skipRem -= take;
          pos += take;
          if (skipRem === 0) state = 0;
        }
      }
    }
    if (!abortErr) {
      if (state !== 0 || headerFill !== 0 || paxNext || gnuLongName !== null || gnuLongLink !== null) {
        abort(new Error("truncated tar stream"));
      } else if (zeroBlocks < 2) {
        abort(new Error("truncated tar stream: missing EOF blocks"));
      }
    }
  } catch (e) {
    abort(e);
  }

  const zr = await zstdDone;
  if (abortErr) throw abortErr;
  if (zr.code !== 0 && zr.signal !== "SIGPIPE") throw new Error("zstd -dcq: " + (zstdErr || "exit " + zr.code).trim().slice(-900));
}

async function pipeSpawn(srcCmd, dstCmd, { srcEnv = {}, allowSrcSigpipe = false } = {}) {
  const src = spawn(srcCmd[0], srcCmd.slice(1), { stdio: ["ignore", "pipe", "pipe"], env: { ...process.env, ...srcEnv } });
  const dst = spawn(dstCmd[0], dstCmd.slice(1), { stdio: ["pipe", "ignore", "pipe"] });
  let srcErr = "", dstErr = "", spawnErr = null;
  src.stderr.on("data", (d) => { if (srcErr.length < 2048) srcErr += d.toString("utf8"); });
  dst.stderr.on("data", (d) => { if (dstErr.length < 2048) dstErr += d.toString("utf8"); });
  dst.stdin.on("error", () => {});
  const fail = (e) => {
    if (!spawnErr) {
      spawnErr = e;
      src.kill("SIGKILL");
      dst.kill("SIGKILL");
    }
  };
  const srcDone = new Promise((resolve) => {
    src.on("error", (e) => { fail(e); resolve({ code: 1, signal: null }); });
    src.on("close", (code, signal) => resolve({ code, signal }));
  });
  const dstDone = new Promise((resolve) => {
    dst.on("error", (e) => { fail(e); resolve({ code: 1, signal: null }); });
    dst.on("close", (code, signal) => {
      src.stdout.unpipe(dst.stdin);
      if (code !== 0) {
        src.stdout.destroy();
        src.kill("SIGKILL");
      } else {
        src.stdout.resume();
      }
      resolve({ code, signal });
    });
  });
  src.stdout.pipe(dst.stdin);
  const [sr, dr] = await Promise.all([srcDone, dstDone]);
  if (spawnErr) throw spawnErr;
  if (dr.code !== 0) throw new Error(dstCmd.slice(0, 4).join(" ") + ": " + (dstErr || srcErr || "exit " + dr.code).trim().slice(-900));
  if (sr.code !== 0 && !(allowSrcSigpipe && sr.signal === "SIGPIPE")) {
    throw new Error(srcCmd.slice(0, 4).join(" ") + ": " + (srcErr || "exit " + sr.code).trim().slice(-900));
  }
}

function normalizeModes(root) {
  const walk = (p) => {
    const st = fs.lstatSync(p);
    if (st.isDirectory()) {
      fs.chmodSync(p, 0o700);
      for (const n of fs.readdirSync(p)) walk(join(p, n));
    } else if (st.isFile()) {
      fs.chmodSync(p, (st.mode & 0o100) ? 0o700 : 0o600);
    } else {
      throw new Error("it holds what no pack holds: " + p);
    }
  };
  walk(root);
}

// Open a payload file into an empty folder and check every file of it.
async function unpack(payloadFile, dir) {
  fs.mkdirSync(dir, { mode: 0o700 });
  await onlyFiles(payloadFile);
  await pipeSpawn(["zstd", "-dcq", "--", payloadFile], ["tar", "-xof", "-", "-C", dir], { allowSrcSigpipe: true });
  normalizeModes(dir);
  const manifest = JSON.parse(fs.readFileSync(dir + "/manifest.json", "utf8"));
  const there = files(dir).map((f) => relative(dir, f)).filter((f) => f !== "manifest.json"), named = manifest.files;
  const odd = there.find((f) => !Object.hasOwn(named, f)) ?? Object.keys(named).find((f) => !exists(join(dir, f)));
  if (odd) throw new Error("its own list of files is not what is in it: " + odd);
  for (const rel of there) if (await shaFile(join(dir, rel)) !== named[rel]) throw new Error("a file in the pack is not what was packed: " + rel);
  for (const f of files(dir).filter((f) => f.endsWith(".db"))) {
    const db = new DatabaseSync(f);
    if (db.prepare("pragma integrity_check").get().integrity_check !== "ok") throw new Error("a talk file of an agent is broken: " + relative(dir, f));
    db.close();
  }
  return manifest;
}

async function writeStreamOut(header, filePath) {
  const out = process.stdout;
  const write = (chunk) => new Promise((resolve, reject) => {
    const onErr = (e) => { out.off("drain", onDrain); reject(e); };
    const onDrain = () => { out.off("error", onErr); resolve(); };
    out.once("error", onErr);
    if (out.write(chunk)) { out.off("error", onErr); resolve(); }
    else out.once("drain", onDrain);
  });
  await write(header);
  for await (const chunk of fs.createReadStream(filePath)) await write(chunk);
  await new Promise((resolve, reject) => out.write("", (e) => e ? reject(e) : resolve()));
}

async function readPackStdin(destPath) {
  const HEADER_MAX = 4096;
  let headText = "", expectedSha = null, expectedBytes = null;
  let ws = null, hash = null, written = 0;
  const writePart = async (part) => {
    if (!part.length) return;
    hash.update(part);
    written += part.length;
    if (!ws.write(part)) {
      await new Promise((resolve, reject) => {
        const onErr = (e) => { ws.off("drain", onDrain); reject(e); };
        const onDrain = () => { ws.off("error", onErr); resolve(); };
        ws.once("error", onErr);
        ws.once("drain", onDrain);
      });
    }
  };
  for await (const chunk of process.stdin) {
    if (!ws) {
      const nl = chunk.indexOf(10);
      if (nl < 0) {
        if (headText.length + chunk.length > HEADER_MAX) return false;
        headText += chunk.toString("latin1");
        continue;
      }
      if (headText.length + nl > HEADER_MAX) return false;
      headText += chunk.subarray(0, nl).toString("latin1");
      const head = headText.split(" ");
      headText = "";
      if (head.length !== 4 || head[0] !== "FLEET-PACK" || head[1] !== "1" || !/^[0-9a-f]{64}$/.test(head[2]) || !/^\d+$/.test(head[3])) return false;
      expectedSha = head[2];
      expectedBytes = Number(head[3]);
      ws = fs.createWriteStream(destPath, { mode: 0o600 });
      hash = createHash("sha256");
      await writePart(chunk.subarray(nl + 1));
    } else {
      await writePart(chunk);
    }
  }
  if (!ws) return false;
  await new Promise((resolve, reject) => {
    ws.once("error", reject);
    ws.once("finish", resolve);
    ws.end();
  });
  return written === expectedBytes && hash.digest("hex") === expectedSha;
}

async function save(tmp) {
  const dir = tmp + "/pack", payloadFile = tmp + "/payload";
  fs.mkdirSync(dir);
  const manifest = await build(dir);
  normalizeModes(dir);
  await pipeSpawn(["tar", "-cf", "-", "-C", dir, "."], ["zstd", "-q", "-o", payloadFile], { srcEnv: { COPYFILE_DISABLE: "1" } });
  await unpack(payloadFile, tmp + "/check");
  const size = fs.statSync(payloadFile).size, sum = await shaFile(payloadFile);
  await writeStreamOut("FLEET-PACK 1 " + sum + " " + size + "\n", payloadFile);
  console.error("In the pack: talk (rooms and direct messages), " + manifest.open_tasks + " open tasks, the store, settings, " +
    manifest.agents.length + " agents with their sessions (" + manifest.agents.map((a) => a.seat).join(", ") + "), " +
    manifest.repos.filter((r) => !r.left).length + " projects with every commit.");
  console.error("NOT in the pack, on purpose (sign in again where you need to):");
  for (const what of manifest.left_out) console.error("  - " + what);
  for (const n of manifest.notes) console.error("Note: " + n);
  if (manifest.blanked) console.error("Note: " + manifest.blanked + " places held a secret value and are blanked with ****.");
  if (here) console.error("Where you open it, the agents need: " + (signIns(manifest.agents, manifest.repos).join("; ") || "no sign-in") + ".\nThis Fleet runs on. Stop it before the opened one starts, or two agents of each name answer.");
}

async function open(tmp) {
  const payloadFile = tmp + "/payload.tar.zst";
  if (!await readPackStdin(payloadFile))
    die("this file is damaged or is not a Fleet pack; nothing was changed.");
  const g0 = home + "/.fleet/_global", dir = tmp + "/pack", next = home + "/.box-pack-new";
  // Not "empty": an image with tools puts settings of theirs into a new volume.
  const full = here ? inUse() : exists(home + "/.fleet") && "the box you are opening into is not empty";
  if (full) die(full + "; nothing was changed.");
  // Only one open at a time may fill a home: the second finds the folder made and leaves all as it is.
  try { fs.mkdirSync(next, { mode: 0o700 }); } catch { die(here ? next + " is there: another open runs, or one was cut off. Then delete it; what the cut-off one had moved away lies in ~/.fleet/before-pack-*. Nothing was changed." : "the box you are opening into is not empty; nothing was changed."); }
  const placed = [], aside = home + "/.fleet/before-pack-" + new Date().toISOString().replace(/\D/g, "").slice(0, 14), away = [];
  try {
    const m = await unpack(payloadFile, dir);
    const inside = (p) => !p.startsWith("/") && !p.split("/").includes("..");
    if (![...m.repos.flatMap((r) => [r.path, r.origin || "x"]), ...m.agents.map((a) => a.home ?? "x")].every(inside) || ![...m.repos.map((r) => r.name), ...m.agents.map((a) => a.seat)].every((n) => /^\w[\w.-]*$/.test(n)))
      throw new Error("a name in it leads out of the home");
    if (here && m.from !== "computer") throw new Error("it is the pack of a box; open it in a box: contrib/box/pack open FILE VOLUME");
    if (!here && m.repos.some((r) => r.lean)) throw new Error("it is a hub's daily copy, without the code that is on GitHub; open it on a computer: hub-backup open FILE");
    const taken = m.repos.filter((r) => !r.left && !r.lean).flatMap((r) => [r.path, r.origin]).filter((p) => p && exists(join(home, p)));
    if (taken.length) throw new Error(taken.map((p) => join(home, p)).join(", ") + " is there already");
    const g = next + "/.fleet/_global";
    fs.mkdirSync(g + "/fleetd-front", { recursive: true, mode: 0o700 });
    for (const [f, to] of [...tree(dir + "/talk/journal", g + "/journal"), ...tree(dir + "/talk/chat", g + "/fleetd-front/chat"),
      ...tree(dir + "/tasks/book", g), ...tree(dir + "/rests", g), ...tree(dir + "/store/_global", g),
      ...tree(dir + "/tasks/briefs", join(next, BRIEFS)), ...m.repos.flatMap((r) => tree(dir + "/store/" + r.name, next + "/.fleet/" + r.name))]) copy(f, to);
    if (m.agents.length) teams(m, read(dir + "/team.json").members, g);
    // A path of the old home, in a setting, leads to the same place in this one.
    for (const f of ["/box-model.json", "/box-shares"]) if (exists(dir + f)) copy(dir + f, g + f);
    if (exists(dir + "/settings.json")) put(g + "/settings.json", fs.readFileSync(dir + "/settings.json", "utf8").replaceAll((m.home ?? home) + "/", home + "/"));
    for (const a of m.agents) {
      const oc = join(g, "seats", a.seat, "opencode"), from = join(dir, "agents", a.seat);
      if (exists(from + "/opencode.db")) copy(from + "/opencode.db", oc + "/data/opencode/opencode.db");
      if (exists(from + "/prompt-history.jsonl")) copy(from + "/prompt-history.jsonl", oc + "/state/opencode/prompt-history.jsonl");
      // The others' lies under a name made of the project's folder, in a home their new record will name: resume puts it there.
      for (const [f, to] of tree(from + "/talk", join(g, "box-restore", a.seat))) copy(f, to);
    }
    process.umask(0o022);   // a project's files are its own again, not a key's
    for (const r of m.repos.filter((r) => r.lean)) if (exists(join(dir, "projects", r.name + ".own.bundle"))) copy(join(dir, "projects", r.name + ".own.bundle"), join(g, "box-restore", r.name + ".own.bundle"));
    for (const r of m.repos.filter((r) => !r.left && !r.lean)) {
      const work = join(next, r.path), bundle = (k) => join(dir, "projects", r.name + "." + k + ".bundle");
      if (r.origin) {
        sh(["git", "clone", "-q", "--mirror", bundle("origin"), join(next, r.origin)]);
        sh(["git", "-C", join(next, r.origin), "remote", "remove", "origin"]);
      }
      sh(["git", "init", "-q", "-b", r.head || "main", work]);
      sh(["git", "-C", work, "fetch", "-q", "--update-head-ok", bundle("work"), "+refs/*:refs/*"]);
      sh(["git", "-C", work, "reset", "-q", "--hard"]);
      for (const [k, v] of [["user.name", r.user[0]], ["user.email", r.user[1]], ...(r.trunk ?? []).filter(([k]) => TRUNK.test(k))]) if (v) sh(["git", "-C", work, "config", "--", k, v]);
      if (r.origin || r.url) {
        sh(["git", "-C", work, "remote", "add", "--", "origin", r.origin ? join(home, r.origin) : r.url]);
        sh(["git", "-C", work, "config", "branch." + (r.head || "main") + ".remote", "origin"]);
        sh(["git", "-C", work, "config", "branch." + (r.head || "main") + ".merge", "refs/heads/" + (r.head || "main")]);
      }
    }
    process.umask(0o077);
    put(g + "/box-restore.json", JSON.stringify({ agents: m.agents, repos: m.repos, keys: read(dir + "/talk/public-keys.json"), tasks: read(dir + "/tasks/open.json") }));
    // What a server that was started here made for itself, before anybody worked with it, is kept whole beside the new one.
    if (here) for (const n of fs.readdirSync(g0).filter((n) => n !== "artifacts")) { fs.mkdirSync(aside, { recursive: true, mode: 0o700 }); fs.renameSync(join(g0, n), join(aside, n)); away.push(n); }
    place(next, home, placed);
    fs.rmSync(next, { recursive: true });
    const moved = movedIn(dir + "/tasks/book", g0);
    if (moved.ok) fs.writeFileSync(pending, JSON.stringify({ ...read(pending), tasks: [] }));
    console.log("Opened the pack made " + m.made_at + "." + (here ? "" : " Start the box on this volume as always; its agents go on where they were."));
    console.log("Not in the pack, so sign in again where you need to: " + m.left_out.join("; ") + ".");
    console.log(moved.ok ? "Tasks and open questions are here with their old numbers." :
      "Open tasks are filed again with new numbers at the first start" + (moved.why ? "; " + moved.why : "") + ".");
    for (const n of m.notes) console.log("Note: " + n);
    if (here) console.log(["Now, in this order:", "  1. Stop the Fleet this pack was made of, if it still runs: else two agents of each name answer.",
      "  2. Start Fleet here: " + service("enable --now") + "fleetd in a terminal of its own.",
      ...signIns(m.agents, m.repos).map((w, i) => (i ? "     " : "  3. Sign in, for no sign-in travels: ") + w), "  4. contrib/box/pack wake --here   its projects and agents, each in its old conversation"].join("\n"));
  } catch (e) {
    // Only what this run put there, and what it moved away comes back.
    for (const p of [...placed, next]) fs.rmSync(p, { recursive: true, force: true });
    for (const n of away) { fs.rmSync(join(g0, n), { recursive: true, force: true }); fs.renameSync(join(aside, n), join(g0, n)); }
    if (away.length) fs.rmdirSync(aside);
    die("could not open the pack (" + e.message + "); " + (here ? "this computer" : "the box") + " is left as it was.");
  }
}

// A project whose code is on its remote: fetched from there, where its folder is not here already, and then what was only on the old
// computer. A branch of that name that is here stays as it is, and the old one stands beside it as backup/NAME.
function fetched(r) {
  const at = join(home, r.path), own = join(stash, r.name + ".own.bundle"), git = (...a) => sh(["git", "-C", at, ...a]);
  if (!exists(at)) sh(["git", "clone", "-q", "--", r.url, at], { env: { ...process.env, GIT_TERMINAL_PROMPT: "0" } });
  for (const [k, v] of [["user.name", r.user[0]], ["user.email", r.user[1]], ...(r.trunk ?? []).filter(([k]) => TRUNK.test(k))]) if (v && !sh(["git", "-C", at, "config", k], { may: true })) git("config", "--", k, v);
  if (!exists(own)) return;
  git("fetch", "-q", own, "+refs/*:refs/backup/*");
  for (const b of git("for-each-ref", "--format=%(refname:lstrip=3)", "refs/backup/heads").split("\n").filter(Boolean)) {
    const free = !sh(["git", "-C", at, "rev-parse", "-q", "--verify", "refs/heads/" + b], { may: true });
    git("branch", "-f", "--no-track", (free ? "" : "backup/") + b, "refs/backup/heads/" + b);
    git("update-ref", "-d", "refs/backup/heads/" + b);
  }
  fs.rmSync(own);
}

// The login service's own line, where the installer wrote one.
const service = (does) => {
  if (process.platform === "darwin") {
    const f = under(home + "/Library/LaunchAgents").map((p) => basename(p)).find((n) => /^fleet-fleetd.*\.plist$/.test(n));
    if (!f) return "";
    const label = f.replace(/\.plist$/, "");
    const cmd = does === "stop"
      ? "launchctl bootout gui/$(id -u)/" + label
      : "launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/" + f;
    return cmd + ", or ";
  }
  const f = under(home + "/.config/systemd/user").map((p) => basename(p)).find((n) => /^fleet-fleetd.*\.service$/.test(n));
  return f ? "systemctl --user " + does + " " + f + ", or " : "";
};

// Why this installed Fleet is no place to open a pack in: somebody has worked with it, or it runs. A server that only ran
// here, as the installer's own words have it started, is no work.
function inUse() {
  const had = [[seats().length, "agents"], [projects().length, "projects"], [files(G + "/keys").length, "keys of agents"], [exists(pending), "a pack that was opened"],
    [[G + "/follow.jsonl", G + "/owner-decisions.jsonl", ...files(F + "/chat").filter((f) => f.endsWith(".jsonl")), ...files(G + "/journal")].filter((f) => exists(f) && fs.statSync(f).size).length, "talk or tasks"]]
    .filter(([n]) => n).map(([, what]) => what);
  // A project somebody entered and nobody has worked on yet is no work: its row is kept aside like the rest.
  if (had.length && had.join() !== "projects") return "this Fleet has been worked with (" + had.join(", ") + "). A pack opens only in one that is newly installed";
  if (!exists(G + "/artifacts")) return "Fleet is not installed here (" + G + "/artifacts is missing)";
  const r = run(["fleetd", "moved-in"], { timeout: 60000 });   // with no book here it changes nothing, and it takes the server's lock
  const said = (r.stderr || r.error?.message || "").trim().split("\n")[0].slice(0, 300);
  if (/a Fleet runs in this folder/.test(said)) return "Fleet runs here. Stop it and open the pack again: " + service("stop") + "Ctrl-C in its terminal";
  return r.status === 0 || /already ran in this folder/.test(said) ? "" : "whether a Fleet runs here is not known (fleetd moved-in: " + said + "). It needs Fleet 0.1.12 or newer: fleet-upgrade";
}

// Move what stands in one folder into another; a file or link that is there already stops it, a folder is filled up.
function place(from, to, placed) {
  for (const e of fs.readdirSync(from, { withFileTypes: true })) {
    const a = join(from, e.name), b = join(to, e.name), there = fs.lstatSync(b, { throwIfNoEntry: false });
    if (there && !(there.isDirectory() && e.isDirectory())) throw new Error(b + " is there already");
    if (there) { place(a, b, placed); continue; }
    fs.renameSync(a, b);
    placed.push(b);
  }
}

// The agents by project, as files of box-team's. A box starts with one project, the first; fleet-box adds the others.
function teams(m, members, g) {
  const by = {};
  for (const one of members) (by[m.agents.find((a) => a.seat === one.seat)?.project ?? m.repos[0]?.name ?? "box"] ??= []).push(one);
  Object.entries(by).forEach(([name, list], i) => {
    const folder = m.repos.find((r) => r.name === name)?.path ?? name;
    if (!i && !here) put(g + "/box-project", name + " " + folder + "\n");
    put(g + (i || here ? "/box-restore-more/" + name : "/box-restore-team") + ".json", JSON.stringify({ folder, members: list }));
  });
}

// How a person signs in, once for each home the agents' programs keep a sign-in in, and in the agent's own folder: Claude Code
// asks there whether it may work in it, and Fleet starts no agent before a person has said so.
function signIns(agents, repos) {
  const by = new Map();
  for (const a of agents.filter((a) => a.session && !a.down)) {
    const r = repos.find((r) => r.name === a.project && !r.left), at = a.home && "~/" + a.home;
    const words = a.program === "claude" ? (r ? "cd ~/" + r.path + " && " : "") + (at ? "CLAUDE_CONFIG_DIR=" + at + " " : "") + "claude, answer what it asks, and /login" :
      a.program === "codex" ? (at ? "CODEX_HOME=" + at + " " : "") + "codex login" : a.program === "opencode" ? "opencode, where its model asks for a sign-in" : (a.program || "its program") + ", its own sign-in";
    by.set(words, [...by.get(words) ?? [], a.seat]);
  }
  return [...by].map(([words, who]) => words + "   (" + who.join(", ") + ")");
}
// Before fleetd ever starts here: it opens a moved task book, or refuses and writes nothing (internal task 16997). A fleetd
// without the verb refuses the word the same way. A book it did not take is put aside, so that the new one can be begun.
function movedIn(packed, g) {
  const names = files(packed).map((f) => relative(packed, f));
  if (!names.length) return { ok: false, why: "" };
  const r = run(["fleetd", "moved-in"], { timeout: 600000 });
  if (r.status === 0) return { ok: true };
  for (const n of names) if (exists(join(g, n))) { fs.mkdirSync(dirname(join(g, "restored-task-book", n)), { recursive: true }); fs.renameSync(join(g, n), join(g, "restored-task-book", n)); }
  return { ok: false, why: "the old task book was not taken (" + (r.stderr || r.error?.message || "").trim().split("\n")[0].slice(0, 200) + ") and is kept in " + g + "/restored-task-book" };
}

// Told to rest, and neither brought back nor run out: the record of an ended rest stays on the disk. One that does not
// read holds.
function atRest(name) {
  const at = G + "/.state/seat-rest/" + name + ".json";
  if (!exists(at)) return false;
  try { const r = JSON.parse(fs.readFileSync(at, "utf8")); return !r.ended && !(r.until && r.until * 1000 <= Date.now()); } catch { return true; }
}

// One agent, in place of its first start: its old session goes into its new record, and Fleet resumes it.
// (Fleet 0.1.11 refuses "seat relaunch --session" for OpenCode's ids.) False when the pack holds no conversation the
// program it has here can go on with.
function resume(name) {
  const old = exists(pending) && read(pending).agents.find((a) => a.seat === name);
  if (!old) return false;
  // One that somebody has started meanwhile, without its old conversation, is set down first.
  if (here) sh(["fleet", "seat", "stop", name, "--reason", "its old conversation comes back"], { may: true });
  const at = F + "/seats/" + name + ".json", rec = read(at);
  const on = old.session && old.talk !== false && (!old.program || program(rec) === old.program) && layTalk(rec, join(stash, name), old.session, old.cwd);
  if (!on && !old.down) return false;
  fs.writeFileSync(at, JSON.stringify({ ...rec, ...(on ? { session: old.session } : {}), ...old.down }) + "\n");
  // One that rests or was stopped keeps its old session for the day it is woken.
  if (old.down || atRest(name)) return true;
  // Its own first turn: what was asked meanwhile is answered before the work it was packed in, which may take long.
  sh(["fleet", "seat", "resume", name, "--first-turn", "Back from a pack: this Fleet was packed and opened again" + (here ? " on another computer: your project is in " + rec.worktree : "") + ". " +
    (program(rec) === "opencode" ? "Fleet wakes you through your pane, so arm no inbox beacon. " : "") +
    "Your FIRST command: fleet chat read" + (rec.room ? " --room " + rec.room : "") + ". Your SECOND: answer there, with fleet chat post, each question to you that takes a line, before you run or look at anything else. " +
    "THEN run `fleet seat boot-brief --rearm`, and if you were in the middle of something, finish it."]);
  return true;
}

// Rewrite a Claude Code session JSONL's top-level `cwd` field when moved to a new worktree path.
function rewriteClaudeCwd(text, sourceCwd, destCwd) {
  const src = sourceCwd.replace(/\/+$/, ""), dst = destCwd.replace(/\/+$/, "");
  if (!src || !dst || src === dst) return text;
  const prefix = src + "/";
  let changed = false;
  const lines = text.split("\n").map((line) => {
    if (!line || !line.includes('"cwd"')) return line;
    let obj;
    try { obj = JSON.parse(line); } catch { return line; }
    if (!obj || typeof obj !== "object" || Array.isArray(obj) || typeof obj.cwd !== "string") return line;
    if (obj.cwd === src) { obj.cwd = dst; changed = true; return JSON.stringify(obj); }
    if (obj.cwd.startsWith(prefix)) { obj.cwd = dst + obj.cwd.slice(src.length); changed = true; return JSON.stringify(obj); }
    return line;
  });
  return changed ? lines.join("\n") : text;
}

// The conversation of a Claude Code or Codex agent goes where its program looks for it here. What is there already stays.
function layTalk(rec, from, session, sourceCwd) {
  if (!["claude", "codex"].includes(program(rec))) return true;
  const root = programHome(rec), claude = program(rec) === "claude";
  if (!root || !exists(from)) return false;
  let destCwd = null;
  if (claude) {
    if (!rec.worktree) return false;
    fs.mkdirSync(rec.worktree, { recursive: true });
    destCwd = fs.realpathSync(rec.worktree);
  }
  const to = claude ? join(root, "projects", destCwd.replace(/[^A-Za-z0-9]/g, "-")) : join(root, "sessions");
  const rewrite = claude && sourceCwd && destCwd && sourceCwd.replace(/\/+$/, "") !== destCwd.replace(/\/+$/, "");
  for (const [f, at] of tree(from, to)) if (!exists(at)) {
    fs.mkdirSync(dirname(at), { recursive: true, mode: 0o700 });
    if (rewrite && at.endsWith(".jsonl")) fs.writeFileSync(at, rewriteClaudeCwd(fs.readFileSync(f, "utf8"), sourceCwd, destCwd), { mode: 0o600, flag: "wx" });
    else fs.copyFileSync(f, at, fs.constants.COPYFILE_EXCL);
  }
  return !claude || exists(join(to, session + ".jsonl"));
}

// On a computer, once its Fleet runs: the projects, the agents, their teams, and each agent in its old conversation. One that
// cannot start yet, mostly for want of a sign-in, waits for the next call.
function wake() {
  if (!exists(pending)) die("no opened pack waits here.");
  sh(["fleet", "settings", "get", "seats.pane_host"]);   // the server answers, or its own words say why not
  const { agents: all, repos } = read(pending), known = new Set(projects().map((p) => p.name)), waits = [];
  const step = (what, does) => { try { does(); return true; } catch (e) { console.log(what + ": " + e.message); return false; } };
  const lacks = new Set(repos.filter((r) => r.lean && !step("project " + r.name + " (is GitHub signed in? gh auth login)", () => fetched(r))).map((r) => r.name));
  for (const r of repos.filter((r) => !r.left && !known.has(r.name) && !lacks.has(r.name))) step("project " + r.name, () => sh(["fleet", "projects", "add", join(home, r.path), "--name", r.name, "--apply"], { cwd: join(home, r.path) }));
  // By name: Fleet takes PROJECT-claude only before PROJECT-builder-claude.
  const agents = all.sort((a, b) => (b.seat === b.project + "-" + b.family) - (a.seat === a.project + "-" + a.family) || a.seat.localeCompare(b.seat, "en", { numeric: true }));
  for (const a of agents) {
    if (lacks.has(a.project)) { waits.push(a); continue; }
    if (seats().some((s) => s.seat === a.seat)) continue;
    const r = repos.find((r) => r.name === a.project && !r.left), at = r && a.cwd?.startsWith(r.was + "/") ? join(home, r.path, relative(r.was, a.cwd)) : null;
    const words = { harness: a.harness, cli: a.harness === "vendor-cli" ? a.program : null, family: a.family, project: a.project, model: a.model, provider: a.provider, role: a.role, room: a.room,
      cwd: at && exists(at) ? at : r ? join(home, r.path) : home, "config-home": a.home && join(home, a.home) };
    if (a.home) fs.mkdirSync(join(home, a.home), { recursive: true, mode: 0o700 });
    if (!step("agent " + a.seat, () => sh(["fleet", "seat", "add", a.seat, ...Object.entries(words).filter(([, v]) => v).flatMap(([k, v]) => ["--" + k, v])]))) waits.push(a);
  }
  for (const f of files(G + "/box-restore-more")) {
    const name = basename(f, ".json"), all = read(f).members, there = all.filter((m) => seats().some((s) => s.seat === m.seat));
    // This step belongs to the team, not to an agent in waits. On failure keep
    // both records for another wake, before restoring tasks or starting agents.
    if (there.length) {
      const helper = join(import.meta.dirname, "box-team");
      if (!exists(helper)) throw new Error(`the team of ${name} needs box-team beside box-pack.js; restore it and run pack wake --here again`);
      put(tmp + "/team.json", JSON.stringify({ members: there }));
      try {
        sh([process.execPath, helper, "place", tmp + "/team.json", name, join(home, read(f).folder)]);
      } catch (e) {
        throw new Error(`box-team could not place the team of ${name}; run pack wake --here again after fixing this: ${e.message}`);
      }
      if (there.length === all.length) fs.rmSync(f);
    }
  }
  restore();
  for (const a of agents) {
    if (waits.includes(a)) continue;
    if (!a.session && !a.down) { console.log(a.seat + ": is here; it had no conversation, so it is not started"); continue; }
    let on = true;
    if (step(a.seat + " waits", () => { on = resume(a.seat); if (!on) sh(["fleet", "seat", "start", a.seat]); })) console.log(a.seat + ": " + (a.down || atRest(a.seat) ? "stays stopped, as before the pack" : on ? "goes on in its old conversation" : "begins a new conversation"));
    else waits.push(a);
  }
  if (!waits.length) { fs.renameSync(pending, pending + ".done"); return fs.rmSync(stash, { recursive: true, force: true }); }
  put(pending, JSON.stringify({ agents: waits, repos, keys: [], tasks: [] }));
  console.log("Still to come: " + waits.map((a) => a.seat).join(", ") + ". Sign in if you have not, then run this again:\n  " + signIns(waits, repos).join("\n  "));
  process.exitCode = 1;
}

// The old public halves of the keys and the open tasks, once.
function restore() {
  if (!exists(pending)) return;
  const { agents, keys = [], tasks } = JSON.parse(fs.readFileSync(pending, "utf8"));
  // Only now that the agents have keys of their own: a half under a seat's name alone reads to Fleet as "its key is on
  // another computer", none is made, and the agent speaks as "admin". A second half of one name takes the name@key form.
  const named = new Set();
  for (const [who, hex] of keys.filter(([, , stem]) => !stem)) {
    const owed = agents.some((a) => a.seat === who) && !exists(G + "/keys/" + who + ".json");
    put(G + "/keys/public/" + who + (owed || named.has(who) ? "@" + hex.slice(0, 12) : "") + ".json", JSON.stringify({ public_key_hex: hex }));
    named.add(who);
  }
  // A service's half (the room line signs the site's rows with them): the store reads it at unit-keys/<stem>.json, and
  // names its holder only through the estate's unit map, whose "key" must be that very file's path (store.rs:1266). A
  // stem the box has already enrolled keeps its own key: the box signs with it, and its half is not this one's to set.
  const mapFile = G + "/unit-identities.json";
  let map = {};
  try { map = read(mapFile); } catch { map = {}; }
  map.units ??= {};
  let units = 0;
  for (const [who, hex, stem] of keys.filter(([, , stem]) => stem)) {
    const at = G + "/unit-keys/" + stem + ".json";
    if (exists(at) || map.units[stem]) continue;
    put(at, JSON.stringify({ public_key_hex: hex }));
    map.units[stem] = { name: who, key: at };
    units++;
  }
  if (units) put(mapFile, JSON.stringify(map));
  let filed = 0;
  const open = (Array.isArray(tasks) ? tasks : []).filter((t) => t.state !== "done" && !t.closed).sort((a, b) => a.created - b.created);
  for (const t of open) {
    const soon = Date.now() / 1000 + 3600, due = new Date(Math.max(t.due ?? soon, soon) * 1000).toISOString().replace(/\.\d+Z/, "Z");
    const out = sh(["fleet", "task", "add", t.title, "--act", t.next || t.title, "--due", due, "--waits-for", "as it was before the pack",
      ...(t.project ? ["--project", t.project] : []), ...(t.owner ? ["--owner", t.owner] : []), ...(t.priority ? ["--priority", t.priority] : []),
      ...(t.criteria ?? []).flatMap((c) => ["--criterion", c])], { may: true });
    const id = out?.match(/filed: (task\/\d+)/)?.[1];
    if (!id) { console.log("could NOT file again: " + t.id + " " + t.title); continue; }
    filed++;
    sh(["fleet", "task", "comment", id, "Before the pack this was " + t.id + "."], { may: true });
    for (const c of t.comments ?? []) sh(["fleet", "task", "comment", id, (c.by ?? c.author ?? "?") + " wrote before the pack: " + (c.text ?? c.body ?? c.note ?? "")], { may: true });
  }
  if (open.length) console.log(filed + " of " + open.length + " open tasks filed again");
  if (!here) return fs.renameSync(pending, pending + ".done");
  put(pending, JSON.stringify({ ...read(pending), keys: [], tasks: [] }));
}

function status() {
  if (!exists(note)) return console.log("last good pack: none yet");
  const { at, name } = JSON.parse(fs.readFileSync(note, "utf8"));
  const min = Math.round((Date.now() - Date.parse(at)) / 60000);
  console.log("last good pack: " + at.slice(0, 16).replace("T", " ") + " UTC, " + (min < 120 ? min + " min" : Math.round(min / 60) + " h") + " ago, " + name);
}

process.umask(0o077);
const verb = process.argv[2];
const tmp = fs.mkdtempSync(join(tmpdir(), "box-pack."));
process.on("exit", () => fs.rmSync(tmp, { recursive: true, force: true }));
try {
  if (verb === "save") await save(tmp);
  else if (verb === "open") await open(tmp);
  else if (verb === "resume") process.exitCode = resume(process.argv[3]) ? 0 : 1;
  else if (verb === "restore") restore();
  else if (verb === "wake" && here) wake();
  else if (verb === "free" && here) { const why = inUse(); if (why && !why.startsWith("Fleet runs here")) { console.error(why); process.exitCode = 1; } }
  else if (verb === "mark") put(note, JSON.stringify({ at: new Date().toISOString(), name: process.argv[3] ?? "" }));
  else if (verb === "take_back") { if (takeBack(process.argv[3])) fs.rmSync(G + "/box-shares"); }
  else if (verb === "status") status();
  else die("usage: box-pack save | mark NAME | open | resume AGENT | restore | wake | status");
} catch (e) { die((verb === "save" ? "no pack: " : verb + " did not work: ") + e.message); }
