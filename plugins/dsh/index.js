import { execFile, spawn } from "node:child_process";
import { readFileSync, unwatchFile, watchFile } from "node:fs";
import { homedir } from "node:os";
import { join, resolve } from "node:path";
import { createInterface } from "node:readline";
import { promisify } from "node:util";
import { createUserMessage } from "@deepseek-ai/dsh-llm";
import { defineTool } from "@deepseek-ai/dsh-tools";

const run = promisify(execFile);
const caller = agent => "dsh:" + agent.id;
const cwd = agent => agent.session.header.cwd ?? process.cwd();

export const name = "axiopera-host";
export const inject = ["agents", "tools"];

function watch(agent) {
  const home = resolve(cwd(agent), process.env.AXIOPERA_HOME || join(homedir(), ".axiopera"));
  const info = join(home, "daemon", "info.json");
  let closed = false, lastSeq = 0, delay = 200, timer, child;
  function retry() {
    if (closed || timer) return;
    timer = setTimeout(() => { timer = undefined; connect(); }, delay);
    timer.unref();
    delay = Math.min(delay * 2, 30_000);
  }
  function connect() {
    if (closed || child) return;
    // A daemon leaves info.json behind when it stops.
    try {
      const { pid } = JSON.parse(readFileSync(info, "utf8"));
      if (!Number.isSafeInteger(pid) || pid <= 0) return retry();
      process.kill(pid, 0);
    } catch (error) {
      if (error.code === "ENOENT" || error.code === "ESRCH") return;
      if (error.code !== "EPERM") return retry();
    }
    child = spawn("axiopera", [
      "--json", "--caller", caller(agent), "watch", "--if-running", "--until-stdin-closes",
    ], { cwd: cwd(agent), stdio: ["pipe", "pipe", "ignore"], windowsHide: true });
    const lines = createInterface({ input: child.stdout });
    lines.on("line", line => {
      if (closed) return;
      let events;
      try { events = JSON.parse(line).data; } catch { return; }
      if (!Array.isArray(events)) return;
      delay = 200;
      let seq = lastSeq;
      for (const event of events) {
        if (Number.isSafeInteger(event?.seq)) seq = Math.max(seq, event.seq);
      }
      if (seq === lastSeq) return;
      // A wakeable steer also reaches an owner whose previous turn just finished.
      agent.steer(createUserMessage({
        content: [{ type: "text", text: "Call axiopera_inbox to collect your task updates." }],
        source: { kind: "axiopera", form: "notice", summary: "Axiopera task update" },
      }));
      lastSeq = seq;
    });
    child.on("error", () => {});
    child.once("close", () => {
      lines.close();
      child = undefined;
      retry();
    });
  }
  const changed = () => {
    clearTimeout(timer);
    timer = undefined;
    delay = 200;
    connect();
  };
  watchFile(info, { persistent: false, interval: 250 }, changed);
  connect();
  return () => {
    closed = true;
    clearTimeout(timer);
    unwatchFile(info, changed);
    child?.kill();
  };
}

export function apply(ctx) {
  if (process.env.AXIOPERA_TASK_ID) return;
  const watchers = new Map();
  ctx.on("agent/created", ({ agent }) => {
    if (!watchers.has(agent)) watchers.set(agent, watch(agent));
  });
  ctx.on("agent/disposed", ({ agent }) => {
    watchers.get(agent)?.();
    watchers.delete(agent);
  });
  ctx.on("dispose", () => {
    for (const stop of watchers.values()) stop();
    watchers.clear();
  });

  ctx.tools.register(defineTool({
    name: "axiopera_inbox",
    host: "independent",
    description: "Collect new Axiopera task results, questions and approvals for this DSH session.",
    parameters: {},
    isConcurrencySafe: () => false,
    output: {
      schema: { type: "string" },
      render: (_args, result) => [{ type: "text", text: result }],
    },
    async execute(_args, { agent }) {
      if (!agent) throw new Error("axiopera_inbox requires an active DSH session");
      try {
        const { stdout } = await run("axiopera", ["--caller", caller(agent), "inbox"], {
          cwd: cwd(agent), windowsHide: true, timeout: 30_000, maxBuffer: Infinity,
        });
        return stdout.trim() || "No new Axiopera messages.";
      } catch (error) {
        if (error.code === 3 || error.code === 4) return "No new Axiopera messages.";
        throw error;
      }
    },
  }));
}
