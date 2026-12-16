// OpenCode 2 loads every file in its config folder's plugin/ and lets a plugin hold a tool call before it runs. This one hands
// each call to fleet's hook line and refuses it when that does. It holds no rule and no list of tools: fleet has them.
import { spawn } from "node:child_process";

function ask(call) {
  return new Promise((done) => {
    const hook = spawn("/bin/sh", ["-c", LINE], { stdio: ["pipe", "pipe", "pipe"] });
    let out = "", err = "";
    const limit = setTimeout(() => hook.kill("SIGKILL"), LIMIT_S * 1000);
    const end = (code) => { clearTimeout(limit); done({ code, out, err }); };
    hook.stdout.setEncoding("utf8").on("data", (text) => { out += text; });
    hook.stderr.setEncoding("utf8").on("data", (text) => { err += text; });
    hook.on("close", end);
    hook.on("error", () => end(null));
    hook.stdin.on("error", () => {});
    hook.stdin.end(JSON.stringify(call));
  });
}

export default {
  id: "fleet",
  async setup(ctx) {
    await ctx.tool.hook("execute.before", async (call) => {
      const { code, out, err } = await ask({
        hook_event_name: "PreToolUse", session_id: call.sessionID, cwd: ctx.location.directory,
        tool_name: call.tool, tool_use_id: call.id, tool_input: call.input,
      });
      if (code === 2) throw new Error(err.trim() || "refused by a fleet hook");
      if (code !== 0) return; // No answer: the call runs, as it does under a Claude settings row.
      let said = {};
      try { said = JSON.parse(out).hookSpecificOutput ?? {}; } catch { return; }
      if (said.permissionDecision === "deny") throw new Error(said.permissionDecisionReason || "refused by a fleet hook");
      if (said.permissionDecision === "ask") {
        throw new Error("A fleet hook asks for the owner's approval, which this seat cannot give: " + (said.permissionDecisionReason ?? ""));
      }
      if (said.updatedInput) call.input = { ...call.input, ...said.updatedInput };
    });
  },
};
