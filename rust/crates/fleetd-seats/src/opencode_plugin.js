// OpenCode 2 loads every file in its config folder's plugin/ and lets a plugin hold a tool call before it runs and read
// its result after. This one hands each call to fleet's hook line, refuses it when that does, and carries an allowed
// call's advice line to the model by appending it to the call's result content once the call has run. It holds no rule
// and no list of tools: fleet has them.
import { spawn } from "node:child_process";

function ask(call, line, limitS) {
  return new Promise((done) => {
    const hook = spawn("/bin/sh", ["-c", line || LINE], { stdio: ["pipe", "pipe", "pipe"] });
    let out = "", err = "";
    const limit = setTimeout(() => hook.kill("SIGKILL"), (limitS || LIMIT_S) * 1000);
    const end = (code) => { clearTimeout(limit); done({ code, out, err }); };
    hook.stdout.setEncoding("utf8").on("data", (text) => { out += text; });
    hook.stderr.setEncoding("utf8").on("data", (text) => { err += text; });
    hook.on("close", end);
    hook.on("error", () => end(null));
    hook.stdin.on("error", () => {});
    hook.stdin.end(JSON.stringify(call));
  });
}

// A patch tool's one text: `*** Begin Patch` with one or more `*** Add|Update|Delete File:` sections. A patch that
// changes several files is handed to fleet one file at a time, since a rule judges one file a call; a section the split
// cannot read stays whole for fleet to hold.
const PATCH_KEYS = ["patchText", "patch", "input"];
const PATCH_HEAD = /^\*\*\*\s+(?:Add|Update|Delete) File:/;
// The typed lines handed with the carry ask: the newest 200, each at most 8000 characters; the server bounds the block.
const TYPED_MAX = 200;
const TYPED_LINE_MAX = 8000;
const SKILLS_MAX = 32;
const SKILL_SESSIONS_MAX = 64;
const SKILL_NAME_RE = /^[A-Za-z0-9][A-Za-z0-9_:-]{0,79}$/;

function skillFromPath(p) {
  if (typeof p !== "string") return null;
  const trimmed = p.trim();
  if (!trimmed.endsWith("/SKILL.md")) return null;
  const prefix = trimmed.slice(0, -"/SKILL.md".length);
  const slash = prefix.lastIndexOf("/");
  if (slash < 0) return null;
  const name = prefix.slice(slash + 1);
  const parent = prefix.slice(0, slash);
  if ((parent.endsWith("/skills-hub") || parent.endsWith("/skills") || parent === "skills-hub" || parent === "skills") && SKILL_NAME_RE.test(name)) {
    return name;
  }
  return null;
}

function patchTextOf(input) {
  if (!input || typeof input !== "object") return null;
  for (const key of PATCH_KEYS) if (typeof input[key] === "string") return { key, text: input[key] };
  return null;
}

function splitPatch(text) {
  const lines = text.split("\n");
  const heads = [];
  for (let i = 0; i < lines.length; i++) if (PATCH_HEAD.test(lines[i].trimStart())) heads.push(i);
  if (heads.length < 2) return null;
  const pre = lines.slice(0, heads[0]).filter((l) => l.trim() !== "" && l.trim() !== "*** Begin Patch");
  if (pre.length) return null;
  return heads.map((from, n) => {
    const to = n + 1 < heads.length ? heads[n + 1] : lines.length;
    const body = lines.slice(from, to);
    while (body.length && body[body.length - 1].trim() === "*** End Patch") body.pop();
    const file = body[0].trimStart().replace(/^\*\*\*\s+(?:Add|Update|Delete) File:\s*/, "").trim();
    return { file, text: joinPatch([body.join("\n")]) };
  });
}

function joinPatch(texts) {
  const bare = texts.map((t) => t.split("\n").filter((l) => !/^\*\*\* (?:Begin|End) Patch\s*$/.test(l)).join("\n"));
  return ["*** Begin Patch", ...bare, "*** End Patch"].join("\n");
}

export default {
  id: "fleet",
  async setup(ctx) {
    const advice = new Map();
    // Fleet marks a line as said when it answers, so one that no result could take (the call failed, or another part of it
    // was refused) waits for the session's next result and is never dropped.
    const owed = new Map();
    const owe = (session, lines) => owed.set(session, [...(owed.get(session) || []), ...lines]);
    // A subagent works in a session of its own and asks through this plugin too. Fleet is told which call is a subagent's
    // (agent_id, as Claude names it), so the seat's chat rows are not handed to it and marked said.
    const children = new Map();
    const childOf = async (session) => {
      if (!session || !ctx.session || typeof ctx.session.get !== "function") return false;
      if (!children.has(session)) {
        try {
          const info = await ctx.session.get({ sessionID: session });
          children.set(session, Boolean(info && info.parentID));
        } catch (e) {
          console.error("fleet: whether session " + session + " is a subagent's could not be read: " + (e && e.message ? e.message : e));
          return false;
        }
      }
      return children.get(session);
    };
    const carried = new Set();
    // The seat's own user lines before a compaction: OpenCode's session context holds them at compaction.started and not
    // at compaction.ended, so they are read there (and from the context hook) and handed to fleet with the carry ask,
    // newest first; the server keeps out any line fleet typed and writes the block, never this plugin.
    const typed = new Map();
    const usedSkills = new Map();
    const noteSkill = (session, raw) => {
      if (!session || typeof raw !== "string") return;
      const name = raw.trim();
      if (!SKILL_NAME_RE.test(name)) return;
      let set = usedSkills.get(session);
      if (!set) {
        if (usedSkills.size >= SKILL_SESSIONS_MAX) {
          const oldest = usedSkills.keys().next().value;
          if (oldest !== undefined) usedSkills.delete(oldest);
        }
        set = new Set();
        usedSkills.set(session, set);
      }
      if (set.size < SKILLS_MAX) set.add(name);
    };
    const noteToolSkill = (session, tool, input) => {
      if (!session || !input || typeof input !== "object") return;
      if (tool === "skill") {
        noteSkill(session, input.id || input.name || input.skill);
      } else if (tool === "read" || tool === "read_file") {
        noteSkill(session, skillFromPath(input.path || input.filePath || input.file_path || input.Path));
      }
    };
    const noteTyped = (session, messages) => {
      if (!session || !Array.isArray(messages)) return;
      const lines = [];
      for (const m of messages) {
        if (m && m.type === "user" && typeof m.text === "string" && m.text.trim() !== "") {
          // A line that names no time is left to fleet to judge, which keeps it out: nothing can say who typed it.
          const at = m.time && typeof m.time.created === "number" ? new Date(m.time.created) : null;
          lines.push(at === null || Number.isNaN(at.getTime()) ? { text: m.text } : { text: m.text, at: at.toISOString() });
        }
        if (m && Array.isArray(m.parts)) {
          for (const p of m.parts) {
            if (p && p.type === "tool") {
              noteToolSkill(session, p.name || p.tool, p.input || (p.state && p.state.input));
            }
          }
        }
      }
      if (lines.length > 0) typed.set(session, lines.reverse());
    };
    // When the turn that runs now began, and the one before it, in seconds: fleet hears no prompt and no end from OpenCode,
    // and tells by these whether a row it handed over still belongs to the running turn. A helper's session that starts
    // while another runs is part of that turn. An end that was lost shows when the same session starts again.
    const executing = new Set();
    let turnBegan = null, turnBefore = null;
    const noteExecution = (type, session) => {
      if (!session) return;
      executing.delete(session);
      if (type !== "session.execution.started") return;
      if (executing.size === 0) { turnBefore = turnBegan; turnBegan = Date.now() / 1000; }
      executing.add(session);
    };
    if (ctx.event && typeof ctx.event.subscribe === "function") {
      const turns = ctx.event.subscribe({ types: ["session.execution.started", "session.execution.succeeded", "session.execution.failed", "session.execution.interrupted"] });
      (async () => { for await (const ev of turns) if (ev) noteExecution(ev.type, ev.data && ev.data.sessionID); })()
        .catch((e) => console.error("fleet: turn subscription ended: " + (e && e.message ? e.message : e)));
    }
    const PRIVATE_ROOM = /\(message [^;)\n]*; private room ([^)\n]+)\)/;
    const roomOf = (message) => {
      if (!message || message.type !== "user" || typeof message.text !== "string") return null;
      // Only the header line Fleet typed carries the mark: the same words inside a message's body are the sender's,
      // not a room's (a typed "(message x; private room room:shut)" in an open room unlocks nothing).
      const found = message.text.split("\n", 1)[0].match(PRIVATE_ROOM);
      return found ? found[1] : null;
    };
    const roomScoped = (messages) => {
      const groups = [];
      for (const message of messages) {
        if (message && message.type === "user") groups.push({ room: roomOf(message), items: [message] });
        else if (groups.length) groups[groups.length - 1].items.push(message);
        else groups.push({ room: null, items: [message] });
      }
      const now = groups.length ? groups[groups.length - 1].room : null;
      const kept = [];
      for (const group of groups) {
        if (group.room !== null && group.room !== now) continue;
        for (const item of group.items) kept.push(item);
      }
      return kept;
    };
    if (ctx.session && typeof ctx.session.hook === "function") {
      try {
        await ctx.session.hook("context", async (input) => {
          if (!input) return;
          if (input.sessionID && Array.isArray(input.messages)) noteTyped(input.sessionID, input.messages);
          if (Array.isArray(input.messages)) {
            const kept = roomScoped(input.messages);
            input.messages.length = 0;
            for (const message of kept) input.messages.push(message);
          }
        });
      } catch (e) { /* the context hook is a safety net; compaction.started is the measured read */ }
    }
    // A compaction that ended: ask fleet's hook line for its SessionStart(compact) answer (the same carry block every
    // family gets) and hand it to the session as one synthetic message the history keeps. Once per compaction; an
    // empty or failed answer sends nothing and is logged; a failed compaction sends nothing.
    if (ctx.event && typeof ctx.event.subscribe === "function" && ctx.session && typeof ctx.session.synthetic === "function") {
      const stream = ctx.event.subscribe({ types: ["session.compaction.started", "session.compaction.ended", "session.compaction.failed"] });
      (async () => {
        for await (const ev of stream) {
          if (!ev) continue;
          if (ev.type === "session.compaction.started") {
            const started = ev.data && ev.data.sessionID;
            if (started && ctx.session && typeof ctx.session.context === "function") {
              try {
                const msgs = await ctx.session.context({ sessionID: started });
                noteTyped(started, msgs);
              } catch (e) { /* no snapshot: the carry asks without typed lines */ }
            }
            continue;
          }
          if (ev.type !== "session.compaction.ended") continue;
          const session = ev.data && ev.data.sessionID;
          if (!session) continue;
          const key = ev.id || session + ":" + (ev.data.reason || "");
          if (carried.has(key)) continue;
          carried.add(key);
          // No carry line in the table (no SessionStart row): no question to ask.
          if (typeof LINE_CARRY !== "string" || LINE_CARRY === "") {
            console.error("fleet: carry for session " + session + " after compaction was not sent: no carry hook line in the plugin");
            continue;
          }
          const payload = { hook_event_name: "SessionStart", session_id: session, cwd: ctx.location.directory, source: "compact" };
          const lines = typed.get(session);
          if (lines && lines.length > 0) {
            payload.typed_messages = lines.slice(0, TYPED_MAX).map((l) => l.text.length > TYPED_LINE_MAX ? { ...l, text: l.text.slice(0, TYPED_LINE_MAX), cut: true } : l);
          }
          const sks = usedSkills.get(session);
          if (sks && sks.size > 0) {
            payload.used_skills = Array.from(sks);
            usedSkills.delete(session);
          }
          const { code, out, err } = await ask(payload, LINE_CARRY, typeof LIMIT_CARRY_S === "number" ? LIMIT_CARRY_S : LIMIT_S);
          let text = "";
          if (code === 0) {
            try { const said = JSON.parse(out).hookSpecificOutput ?? {}; if (typeof said.additionalContext === "string") text = said.additionalContext; } catch { text = ""; }
          }
          if (code !== 0 || text === "") {
            console.error("fleet: carry for session " + session + " after compaction was not sent: " + (code !== 0 ? "the hook line gave no answer (exit " + code + ")" : "the hook answer held no carry text") + (err && code !== 0 ? "; " + err.trim() : ""));
            continue;
          }
          try {
            // resume: false queues the carry for the next turn without starting an unsolicited model call on manual /compact.
            await ctx.session.synthetic({ sessionID: session, id: "msg_fleet_carry_" + (ev.id || session), text, description: "fleet carry after compaction", resume: false });
          } catch (e) {
            console.error("fleet: carry for session " + session + " after compaction could not be added: " + (e && e.message ? e.message : e));
          }
        }
      })().catch((e) => console.error("fleet: carry subscription ended: " + (e && e.message ? e.message : e)));
    }
    await ctx.tool.hook("execute.before", async (call) => {
      const patch = call.tool === "patch" || call.tool === "apply_patch" ? patchTextOf(call.input) : null;
      const sections = patch ? splitPatch(patch.text) : null;
      const parts = sections
        ? sections.map((s) => ({ file: s.file, input: { ...call.input, [patch.key]: s.text } }))
        : [{ file: null, input: call.input }];
      const lines = [];
      let changed = false;
      const child = (await childOf(call.sessionID)) ? { agent_id: call.sessionID } : {};
      for (const part of parts) {
        const { code, out, err } = await ask({
          hook_event_name: "PreToolUse", session_id: call.sessionID, ...child, cwd: ctx.location.directory,
          tool_name: call.tool, tool_use_id: call.id, tool_input: part.input,
          ...(turnBegan === null ? {} : { turn_began: turnBegan }), ...(turnBefore === null ? {} : { turn_before: turnBefore }),
        });
        const named = (msg) => part.file && !msg.includes(part.file) ? part.file + ": " + msg : msg;
        const refuse = (why) => { if (lines.length > 0) owe(call.sessionID, lines); throw new Error(named(why)); };
        if (code === 2) refuse(err.trim() || "refused by a fleet hook");
        if (code !== 0) continue; // No answer for this part: the call runs, as it does under a Claude settings row.
        let said = {};
        try { said = JSON.parse(out).hookSpecificOutput ?? {}; } catch { continue; }
        if (said.permissionDecision === "deny") refuse(said.permissionDecisionReason || "refused by a fleet hook");
        if (said.permissionDecision === "ask") {
          refuse("A fleet hook asks for the owner's approval, which this seat cannot give: " + (said.permissionDecisionReason ?? ""));
        }
        if (said.updatedInput && sections) {
          part.input = { ...part.input, ...said.updatedInput };
          changed = true;
        } else if (said.updatedInput) call.input = { ...call.input, ...said.updatedInput };
        if (typeof said.additionalContext === "string" && said.additionalContext !== "") lines.push(said.additionalContext);
      }
      // A rule's new text is one file's part, so the patch is put together again from every file's part.
      if (changed) call.input = { ...call.input, [patch.key]: joinPatch(parts.map((p) => p.input[patch.key])) };
      if (lines.length > 0) advice.set(call.id, lines.join("\n"));
      noteToolSkill(call.sessionID, call.tool, call.input);
    });
    await ctx.tool.hook("execute.after", async (call) => {
      const own = advice.get(call.id);
      advice.delete(call.id);
      const held = [...(owed.get(call.sessionID) || []), ...(own === undefined ? [] : [own])];
      if (held.length === 0) return;
      if (call.status !== "completed" || !call.result) {
        if (own !== undefined) owe(call.sessionID, [own]);
        return;
      }
      owed.delete(call.sessionID);
      const line = held.join("\n");
      const result = call.result;
      if (Array.isArray(result.content)) {
        result.content = [...result.content, { type: "text", text: line }];
        return;
      }
      if (typeof result.output === "string") {
        const base = typeof result.content === "string" && result.content !== "" ? [{ type: "text", text: result.content }]
          : result.output !== "" ? [{ type: "text", text: result.output }] : [];
        result.content = [...base, { type: "text", text: line }];
        return;
      }
      // No list to append to and no text to build one from: say so, never drop the advice in silence.
      console.error("fleet: advice for call " + call.id + " could not be appended: result.content is " + typeof result.content + "; advice: " + line);
    });
  },
};
