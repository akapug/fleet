#!/usr/bin/env node
// A stand-in, on localhost, for the entry point of a hosted chat: the inbox stream and the one call the bridge scripts use.
//   channel-stand-in.mjs serve DIR             on 127.0.0.1:$STAND_IN_PORT (8790)
//   channel-stand-in.mjs say DIR AUTHOR TEXT   a person writes in the channel; works with the server up or down
//   node --import=.../channel-stand-in.mjs X   X runs unchanged, and each call it makes to another host comes here instead
// The channel is DIR/rows.jsonl, one message a line; a message's place in the stream is its line. Any key is taken.
import { execFileSync } from "node:child_process";
import { appendFileSync, existsSync, readFileSync } from "node:fs";
import http from "node:http";
import { fileURLToPath } from "node:url";

const PORT = Number(process.env.STAND_IN_PORT ?? 8790);
const [verb, dir, author, text] = process.argv.slice(2);
const file = `${dir}/rows.jsonl`;
const rows = () => (existsSync(file) ? readFileSync(file, "utf8").split("\n").filter(Boolean).map((l) => JSON.parse(l)) : []);
const add = (row) => {
  const full = { id: `msg_${rows().length + 1}`, created_at: Date.now(), ...row };
  appendFileSync(file, `${JSON.stringify(full)}\n`);
  return full;
};

// The reply ends the work in the same step: the row in Fleet that brought message ID to this agent is marked done, or a
// restart shows it as open and the person is answered twice. What the bridge's own send should do; Fleet alone cannot see it.
function close(id) {
  const fleet = (...args) => execFileSync("fleet", ["chat", ...args], { encoding: "utf8" });
  try {
    const rows = fleet("read", "--room", "box", "--last", "60", "--json").split("\n").filter((l) => l.startsWith("{")).map((l) => JSON.parse(l));
    const row = rows.find((r) => r.text?.split(/\s/).includes(id) && r.text.includes("--reply-to"));
    if (row) fleet("ack", row.id, "done");
  } catch (err) { console.error(`the row of ${id} in Fleet was not closed: ${String(err.stderr || err.message).trim().split("\n")[0]}`); }
}

function handle(req, res) {
  const url = new URL(req.url, "http://localhost");
  if (url.pathname.endsWith("/inbox/stream")) {
    res.writeHead(200, { "content-type": "text/event-stream" });
    let at = Number(url.searchParams.get("cursor") ?? rows().length);
    res.write(`: hello ${JSON.stringify({ cursor: String(at) })}\n\n`);
    const tick = setInterval(() => {
      const all = rows();
      for (; at < all.length; at += 1) {
        const m = all[at];
        if (m.author_id.startsWith("agent:")) continue;
        res.write(`id: ${at + 1}\ndata: ${JSON.stringify({ type: "inbox", channel_id: "chan_box", message: m })}\n\n`);
      }
    }, 300);
    const alive = setInterval(() => res.write(": alive\n\n"), 20000);
    req.on("close", () => { clearInterval(tick); clearInterval(alive); });
    return;
  }
  let body = "";
  req.on("data", (d) => { body += d; });
  req.on("end", () => {
    const args = body ? JSON.parse(body).params?.arguments : null;
    let out = {};
    if (args?.action === "send") out = { id: add({ author_id: "agent:box-qwen", reply_to: args.reply_to, body: args.body }).id };
    res.writeHead(200, { "content-type": "application/json" });
    res.end(JSON.stringify({ jsonrpc: "2.0", id: 1, result: { structuredContent: out } }));
  });
}

if (process.argv[1] !== fileURLToPath(import.meta.url)) {
  // A row names the reply command of ITS agent; another agent that reads the room must not speak in that name.
  const me = process.env.FLEET_CHAT_NAME, seat = process.argv[process.argv.indexOf("--seat") + 1];
  if (process.argv[1].endsWith("-say.mjs") && me && me !== seat) {
    console.error(`you are ${me}, and this message is for ${seat}: it answers itself. Nothing was sent`);
    process.exit(1);
  }
  const real = globalThis.fetch;
  globalThis.fetch = async (to, opts) => {
    const u = new URL(to);
    const res = await real(`http://127.0.0.1:${PORT}${u.pathname}${u.search}`, opts);
    const sent = opts?.body && process.argv[1].endsWith("-say.mjs") ? JSON.parse(opts.body).params?.arguments : null;
    if (res.ok && sent?.action === "send" && sent.reply_to) close(sent.reply_to);
    return res;
  };
} else if (verb === "say") console.log(add({ author_id: author, body: text }).id);
else if (verb === "serve") http.createServer(handle).listen(PORT, "127.0.0.1");
else { console.error("usage: channel-stand-in.mjs serve DIR | say DIR AUTHOR TEXT"); process.exit(2); }
