// Loaded only in the DSH Web process started for this task. Use its live services
// over stdio so the Web connection token and provider credentials stay in DSH.
import { createInterface } from "node:readline";
import { readFile, rename, writeFile } from "node:fs/promises";

export const inject = [
  "appReady", "appExit", "modelController", "sessionController", "agents", "sessions",
  "tools", "llm", "permissionPresets", "jobs", "systemPrompt",
];

const send = frame => process.stdout.write("axiopera:" + JSON.stringify({ jsonrpc: "2.0", ...frame }) + "\n");
const notify = (method, params = {}) => send({ method, params });
const communication = ["ask", "tell", "answers"].map(name => "mcp__axiopera__" + name);
const read = ["read", "read_image", "glob", "grep", ...communication,
  "mcp__axiopera__list_directory", "mcp__axiopera__search_workspace"];
const full = ["read", "read_image", "glob", "grep", ...communication, "write", "edit",
  "apply_patch", "pwsh", "bash", "job_list", "job_kill", "job_output", "todo_write", "web_fetch", "skill"];

class Failure extends Error {}

function catalog(data) {
  return {
    models: data.groups.flatMap(group => group.models.map(model => ({
      id: group.id + "/" + model.id, name: model.name, description: model.description,
      efforts: model.reasoning?.efforts.map(item => item.id),
    }))),
    native_model: data.default && data.default.provider + "/" + data.default.model,
    native_effort: data.default?.reasoningEffort,
    warning: data.failures.length ? "Some DSH providers could not list their models." : undefined,
  };
}

async function selectModel(ctx, agent, options) {
  let selected = agent.model.current();
  if (options.model || options.effort) {
    const data = await ctx.modelController.catalog();
    const models = data.groups.flatMap(group => group.models.map(model => ({
      ...model, provider: group.id,
    })));
    const requested = options.model ?? (selected && selected.provider + "/" + selected.model);
    const qualified = models.find(m => m.provider + "/" + m.id === requested);
    const matches = models.filter(m => m.id === requested);
    const model = qualified ?? (matches.length === 1 ? matches[0] : undefined);
    if (!model) throw new Failure("Unknown or ambiguous DSH model. Use a provider/model from axiopera models dsh.");
    const same = selected?.provider === model.provider && selected.model === model.id;
    const effort = options.effort ?? (same ? selected.reasoningEffort : model.reasoning?.defaultEffort);
    if (options.effort && !model.reasoning?.efforts.some(e => e.id === effort)) {
      throw new Failure("Unsupported DSH reasoning effort. Check axiopera models dsh.");
    }
    selected = { provider: model.provider, model: model.id, ...(effort && { reasoningEffort: effort }) };
  }
  if (!selected) throw new Failure("Select a model in DSH Web or pass --model provider/model.");
  try {
    await ctx.llm.resolveCallConfig(selected);
  } catch {
    throw new Failure("DSH could not resolve this model. Check the provider in DSH Web.");
  }
  // sessionController.selectModel would also replace the user's default.
  agent.model.select(selected);
  return { model: selected.provider + "/" + selected.model, effort: selected.reasoningEffort };
}

export function apply(ctx) {
  let agent, options, allowed, active, stopping;
  const changedPaths = new Map();
  const inputs = new Map();

  const jobs = () => ctx.jobs.list(agent.id).filter(job =>
    job.owner === agent.id && (job.status === "running" || job.status === "stopping"));

  async function checkpoint() {
    const seq = agent.session.seq;
    if (!await ctx.sessions.flush(agent.session)) throw new Failure("DSH failed to save the session.");
    const tmp = options.checkpoint + ".new";
    await writeFile(tmp, JSON.stringify({ session: agent.id, seq }), { mode: 0o600 });
    await rename(tmp, options.checkpoint);
  }

  function discardPending() {
    for (const message of [...agent.inbox.nextStep, ...agent.inbox.nextTurn]) {
      if (message.source?.rpcId?.startsWith(options.prefix)) agent.inbox.remove(message.id);
    }
  }

  async function open(params) {
    options = params;
    const preset = options.preset;
    if (preset !== "read-only" && preset !== "danger-full-access") throw new Failure("Unsupported DSH permission preset.");
    const policy = ctx.permissionPresets.resolve(preset);
    if (policy.sandbox !== preset || policy.approval !== (preset === "danger-full-access" ? "never" : "ask")) {
      throw new Failure("DSH permission preset does not match this tier.");
    }
    allowed = new Set(preset === "read-only" ? read : full);
    ctx.systemPrompt.section({ name: "axiopera", order: 1000, text: options.instructions, interpolate: false });
    ctx.on("agent/created", ({ agent }) => {
      // DSH rejects unknown names. The native shell and optional tools vary by platform.
      const names = agent.ctx.tools.getAll(agent).map(tool => tool.name);
      agent.ctx.tools.restrict({ allow: names.filter(name => allowed.has(name)) });
      agent.ctx.tools.guard(call => allowed.has(call.name) ? undefined : "Tool unavailable in this Axiopera task.");
    });
    const controller = ctx.sessionController;
    if (options.resume) {
      let saved;
      try {
        saved = JSON.parse(await readFile(options.checkpoint, "utf8"));
      } catch {
        throw new Failure("Missing or invalid DSH session checkpoint.");
      }
      const found = await controller.resolveAgent(options.resume);
      if (found.error) throw found.error;
      agent = found.agent;
      if (agent.id !== options.resume || saved.session !== agent.id || saved.seq !== agent.session.firstLiveSeq) {
        return { takenOver: true };
      }
      discardPending();
    } else {
      const created = await controller.create({ cwd: process.cwd(), agentPreset: "standard" });
      agent = ctx.agents.get(created.sessionId);
    }
    const tools = agent.ctx.tools.getAll(agent).map(tool => tool.name);
    if (tools.some(name => !allowed.has(name)) || communication.some(name => !tools.includes(name))) {
      throw new Failure("DSH could not apply the task tool restrictions or load the Axiopera MCP server.");
    }
    const model = await selectModel(ctx, agent, options);
    ctx.permissionPresets.set(agent.session, preset);
    if (ctx.permissionPresets.current(agent.session) !== preset) throw new Failure("DSH could not apply the requested permission preset.");
    await checkpoint();
    return { session: agent.id, ...model };
  }

  // An idle agent can still own background jobs. DSH delivers each completion
  // to its owner, sometimes as a new turn. Wait for that delivery before closing.
  let checkScheduled = false;
  let saving = Promise.resolve();
  function check() {
    if (!active || stopping || checkScheduled) return;
    checkScheduled = true;
    setImmediate(async () => {
      checkScheduled = false;
      if (!active || stopping || active.submitting || !active.end || agent.status !== "idle" || jobs().length) return;
      const turn = active;
      const end = turn.end;
      try {
        saving = saving.then(checkpoint);
        await saving;
      } catch {
        notify("failed", { message: "DSH failed to save the session checkpoint." });
        return;
      }
      if (stopping || turn !== active || turn.end !== end || turn.submitting || agent.status !== "idle" || jobs().length) return;
      active = undefined;
      inputs.clear();
      changedPaths.clear();
      notify("end", { reason: end.kind, code: end.error?.code });
    });
  }

  async function prompt(params) {
    // Sibling notes have no tracking ID and must never wake an idle owner.
    if (params.steer && (!active || (params.id == null && agent.status === "idle"))) return false;
    if (stopping) return false;
    const turn = active ??= {};
    turn.submitting = true;
    const requestId = options.prefix + crypto.randomUUID();
    if (params.id != null) inputs.set(requestId, params.id);
    try {
      const response = await ctx.sessionController.prompt({
        sessionId: agent.id, requestId, mode: params.steer ? "steer" : "queue",
        content: [{ type: "text", text: params.text }],
      }, new AbortController().signal);
      if (!response.accepted) throw new Failure("DSH rejected the task input.");
      return true;
    } finally {
      turn.submitting = false;
      check();
    }
  }

  async function stop() {
    const live = jobs();
    // A registered waiter consumes the completion, preventing a cancellation
    // from waking the session again with a job notice.
    const waits = live.map(job => ctx.jobs.wait(job.id, 1500, agent.id));
    agent.cancel({ kind: "user" }, { keepInbox: true });
    for (const job of live) if (job.status === "running") ctx.jobs.kill(job.id, agent.id, "task cancelled");
    await Promise.all(waits);
    await agent.whenIdle();
    discardPending();
    await saving;
    await checkpoint();
  }

  ctx.on("approval/request", (request, next) => {
    if (request.agent !== agent) return next();
    const { toolName, signal } = request;
    if (signal?.aborted || stopping) return "cancelled";
    if (!allowed.has(toolName)) return "rejected";
    if (toolName.startsWith("mcp__axiopera__") || options.preset === "danger-full-access") return "allowed-once";
    notify("blocked", { toolName });
    return "rejected";
  }, { prepend: true });

  ctx.on("fs/observed", (target, _change, call) => {
    if (agent && call?.agent === agent && ["write", "edit", "apply_patch"].includes(call.name)) {
      if (!changedPaths.has(call.callId)) changedPaths.set(call.callId, new Set());
      changedPaths.get(call.callId).add(target.displayPath);
    }
  });
  ctx.on("session/event", (session, event) => {
    if (session !== agent?.session || !active || stopping) return;
    const data = event.data;
    switch (event.type) {
      case "turn/start":
        active.end = undefined;
        break;
      case "user/message": {
        const id = data.source?.rpcId;
        if (inputs.has(id)) {
          notify("input", { id: inputs.get(id) });
          inputs.delete(id);
        }
        break;
      }
      case "assistant/message": {
        const text = data.message.content.filter(part => part.type === "text").map(part => part.text).join("\n");
        if (text || data.usage) notify("message", { text, usage: data.usage });
        break;
      }
      case "tool/call": {
        const { name, callId, arguments: raw } = data;
        let args;
        try { args = JSON.parse(raw); } catch { args = { raw }; }
        const detail = args?.command ?? args?.file_path ?? args?.pattern ?? args?.query ?? args?.question ?? "";
        notify("tool", { id: callId, name, detail: String(detail) });
        break;
      }
      case "tool/result": {
        const { toolCallId, isError } = data.message;
        if (!isError) {
          for (const path of changedPaths.get(toolCallId) ?? []) notify("file", { path });
        }
        changedPaths.delete(toolCallId);
        break;
      }
      case "turn/end":
        active.end = data.reason;
        check();
        break;
    }
  });
  let lastProgress = 0;
  ctx.on("agent/assistant-stream", event => {
    if (event.agent === agent && Date.now() - lastProgress > 1000) {
      lastProgress = Date.now();
      notify("progress");
    }
  });
  ctx.on("agent/status", event => {
    if (event.agent === agent && event.status === "idle") check();
  });
  ctx.jobs.events.subscribe({ owners: "all" }, event => {
    if (agent && event.job.owner === agent.id) check();
  });

  async function handle({ id, method, params }) {
    try {
      let value;
      switch (method) {
        case "catalog": value = catalog(await ctx.modelController.catalog()); break;
        case "open": value = await open(params); break;
        case "prompt": value = await prompt(params); break;
        case "cancel": await (stopping ??= stop()); value = true; break;
        default: throw new Failure("Unknown DSH bridge method.");
      }
      send({ id, result: value });
    } catch (error) {
      if (error?.code === "session/writer-held") return send({ id, result: { takenOver: true } });
      // Provider and startup diagnostics can contain sensitive configuration.
      const message = error instanceof Failure ? error.message : "DSH failed to " + method + " the session.";
      send({ id, error: { code: -32000, message } });
    }
  }

  ctx.appReady.onReady(() => {
    const input = createInterface({ input: process.stdin });
    input.on("line", line => {
      let frame;
      try { frame = JSON.parse(line); } catch { return; }
      void handle(frame);
    });
    input.on("close", async () => {
      if (active) await (stopping ??= stop()).catch(() => {});
      ctx.appExit(0);
    });
  });
}
