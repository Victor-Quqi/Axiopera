//! Codex over `codex app-server` (JSON-RPC), one process per task.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use serde_json::{Map, Value, json};
use tokio::sync::{mpsc, oneshot};

use super::rpc::{Incoming, Rpc};
use super::{AgentEvent, Decision, Events, Proc, StartSpec, Steer, clip, protocol_text};
use crate::ipc::Tier;
use crate::{identity, paths};

#[derive(Default)]
struct State {
    root_thread: Option<String>,
    read_state: Value,
    turn: Option<String>,
    /// Turns already completed, so a late `turn/start` reply cannot resurrect one.
    done: HashSet<String>,
    last_message: String,
    usage: Option<Value>,
    inputs: super::Inputs,
    recorded: Vec<u64>,
    /// Pending file edits share a connection, but item IDs belong to their thread.
    patches: HashMap<(String, String), Value>,
    /// The auto_review reviewer could not review; said once.
    review_failed: bool,
    /// The thread's model. A reroute moves only the turn it happens in.
    model: Option<String>,
    /// Forwarded requests still awaiting a decision, by JSON-RPC ID, to withdraw once Codex
    /// stops waiting.
    asked: HashMap<String, oneshot::Sender<()>>,
}

pub struct Codex {
    pub proc: Proc,
    rpc: Rpc,
    thread: String,
    effort: Option<String>,
    state: Arc<Mutex<State>>,
}

impl Codex {
    pub async fn start(spec: &StartSpec, exe: &Path, events: Events) -> Result<Codex> {
        let (proc, stdout) = Proc::spawn(exe, &["app-server".into()], spec)?;
        let (rpc, incoming) = Rpc::start(stdout, proc.stdin.clone());
        let state = Arc::new(Mutex::new(State {
            root_thread: spec.resume.clone(),
            ..State::default()
        }));
        tokio::spawn(pump(incoming, rpc.clone(), state.clone(), events.clone()));

        rpc.call(
            "initialize",
            json!({
                "clientInfo": {"name": "axiopera", "version": env!("CARGO_PKG_VERSION")},
                "capabilities": {"experimentalApi": true},
            }),
        )
        .await?;
        rpc.notify("initialized", json!({})).await?;

        let (sandbox, approval) = match spec.tier {
            Tier::Read => ("read-only", "never"),
            Tier::Work => ("workspace-write", "on-request"),
            // on-request rather than never: never turns Codex's own dangerous-command checks into
            // silent failures; on-request turns them into approval requests.
            Tier::Full => ("danger-full-access", "on-request"),
        };
        let mut params = json!({
            "cwd": spec.cwd,
            "sandbox": sandbox,
            "approvalPolicy": approval,
            "developerInstructions": protocol_text(spec),
        });
        // Explicit every time: a reviewer set in the user's config would otherwise carry over.
        let reviewer = if spec.tier == Tier::Work {
            "auto_review"
        } else {
            "user"
        };
        params["approvalsReviewer"] = json!(reviewer);
        if let Some(m) = &spec.model {
            params["model"] = json!(m);
        }
        let mut config = Map::new();
        if spec.tier == Tier::Full {
            // on-request brings back per-tool MCP approval; full keeps MCP calls unprompted.
            for name in mcp_servers(&rpc, &spec.cwd).await {
                config.insert(
                    format!("mcp_servers.{name}.default_tools_approval_mode"),
                    json!("approve"),
                );
            }
        }
        config.insert("mcp_servers.axiopera".into(), axiopera_mcp(spec)?);
        params["config"] = Value::Object(config);
        let reply = match &spec.resume {
            Some(id) => {
                params["threadId"] = json!(id);
                rpc.call("thread/resume", params).await?
            }
            None => rpc.call("thread/start", params).await?,
        };
        let thread = reply["thread"]["id"]
            .as_str()
            .filter(|id| !id.is_empty())
            .context("Codex did not return a thread ID")?
            .to_string();
        state.lock().unwrap().root_thread = Some(thread.clone());
        let file = reply["thread"]["path"].as_str().map(PathBuf::from);
        let _ = events.send(AgentEvent::Session {
            id: thread.clone(),
            file,
        });
        // Every turn/start passes the requested effort, which overrides the thread's. Without
        // either, Codex applies the model's default from its catalog.
        let model = reply["model"].as_str();
        let effort = match spec.effort.as_deref().or(reply["reasoningEffort"].as_str()) {
            Some(effort) => Some(effort.to_owned()),
            None => match model {
                Some(model) => catalog_effort(&rpc, model).await,
                None => None,
            },
        };
        super::report_settings(&events, model, effort.as_deref());
        state.lock().unwrap().model = model.map(str::to_owned);
        if let Some(notice) = sandbox_notice(spec.tier, &reply) {
            let _ = events.send(AgentEvent::Notice(notice));
        }
        Ok(Codex {
            proc,
            rpc,
            thread,
            effort: spec.effort.clone(),
            state,
        })
    }

    pub async fn turn(&mut self, text: &str) -> Result<()> {
        let mut params =
            json!({"threadId": self.thread, "input": [{"type": "text", "text": text}]});
        if let Some(e) = &self.effort {
            params["effort"] = json!(e);
        }
        let reply = self.rpc.call("turn/start", params).await?;
        if let Some(id) = reply["turn"]["id"].as_str() {
            let mut s = self.state.lock().unwrap();
            if !s.done.contains(id) {
                s.turn = Some(id.to_string());
            }
        }
        Ok(())
    }

    pub async fn steer(&mut self, text: &str, id: Option<u64>) -> Result<Steer> {
        let Some(turn) = self.state.lock().unwrap().turn.clone() else {
            return Ok(Steer::NoActiveTurn);
        };
        let params = json!({"threadId": self.thread, "expectedTurnId": turn, "input": [{"type": "text", "text": text}]});
        self.state.lock().unwrap().inputs.push(id, text);
        let rx = self.rpc.request("turn/steer", params).await?;
        match rx.await {
            Ok(Ok(_)) => Ok(Steer::Accepted),
            // The turn ended between our check and the steer.
            Ok(Err(e)) if e.code == -32600 => {
                self.state
                    .lock()
                    .unwrap()
                    .inputs
                    .0
                    .retain(|(sent_id, sent)| *sent_id != id || sent != text);
                Ok(Steer::NoActiveTurn)
            }
            Ok(Err(e)) => Err(e.into()),
            Err(_) => anyhow::bail!("codex exited"),
        }
    }

    pub async fn interrupt(&mut self) -> Result<()> {
        let turn = self.state.lock().unwrap().turn.clone();
        if let Some(turn) = turn {
            self.rpc
                .call(
                    "turn/interrupt",
                    json!({"threadId": self.thread, "turnId": turn}),
                )
                .await?;
        }
        Ok(())
    }

    pub fn busy(&self) -> bool {
        self.state.lock().unwrap().turn.is_some()
    }
}

/// Without its Windows sandbox, Codex runs workspace-write as read-only and asks about every
/// command, without saying so.
fn sandbox_notice(tier: Tier, reply: &Value) -> Option<String> {
    let downgraded = tier == Tier::Work && reply["sandbox"]["type"] == "readOnly";
    (cfg!(windows) && downgraded).then(|| {
        "Codex runs read-only because its Windows sandbox is not set up, so every command \
         needs its automatic review"
            .to_string()
    })
}

/// ask, tell and answers as MCP tools. Codex starts MCP servers outside its sandbox, so they reach
/// the daemon where its sandboxed shell cannot (Linux, the elevated Windows sandbox). It passes
/// MCP servers only a few environment variables; ours get the two they need.
fn axiopera_mcp(spec: &StartSpec) -> Result<Value> {
    let var = |name: &str| {
        spec.env
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.clone())
    };
    Ok(json!({
        "command": std::env::current_exe()?,
        "args": ["mcp"],
        "env": {
            identity::TASK_VAR: spec.task_id,
            paths::HOME_VAR: var(paths::HOME_VAR),
        },
        "default_tools_approval_mode": "approve",
    }))
}

/// Names of the configured MCP servers. Only the keys are read; values may hold secrets.
async fn mcp_servers(rpc: &Rpc, cwd: &Path) -> Vec<String> {
    match rpc.call("config/read", json!({"cwd": cwd})).await {
        Ok(v) => v["config"]["mcp_servers"]
            .as_object()
            .map(|m| m.keys().cloned().collect())
            .unwrap_or_default(),
        Err(_) => Vec::new(),
    }
}

async fn pump(
    mut incoming: mpsc::UnboundedReceiver<Incoming>,
    rpc: Rpc,
    state: Arc<Mutex<State>>,
    events: Events,
) {
    while let Some(msg) = incoming.recv().await {
        match msg {
            Incoming::Notification { method, params } => {
                if method == "turn/completed" {
                    let update = state.lock().unwrap().read_receipt(&params);
                    if let Some(update) = update {
                        // TurnEnded can close stdin. Send first, without waiting or retrying conflicts.
                        let _ = rpc.request("thread/readState/update", update).await;
                    }
                }
                on_notification(&method, &params, &state, &events)
            }
            Incoming::Request { id, method, params } => {
                let (summary, detail) = {
                    let s = state.lock().unwrap();
                    let changes = s.file_changes(&params);
                    (
                        summary(&method, &params, changes),
                        request_detail(&method, &params, changes),
                    )
                };
                if !FORWARDED.contains(&method.as_str()) {
                    let _ = events.send(AgentEvent::Blocked(summary));
                    let _ = match refusal(&method) {
                        Some(r) => rpc.respond(id, r).await,
                        None => rpc.respond_error(id, "not supported by axiopera").await,
                    };
                    continue;
                }
                let key = id.to_string();
                let (gone_tx, gone) = oneshot::channel();
                state.lock().unwrap().asked.insert(key.clone(), gone_tx);
                let decision = super::ask_withdrawable_approval(&events, summary, detail, gone);
                let rpc = rpc.clone();
                let state = state.clone();
                tokio::spawn(async move {
                    let decision = decision.await;
                    state.lock().unwrap().asked.remove(&key);
                    // Withdrawn: Codex no longer reads an answer, and a refusal's reason
                    // would reach the turn as a stale message.
                    let Some(decision) = decision else { return };
                    match decision {
                        Decision::Approve => {
                            if let Some(r) = approval(&method, &params) {
                                let _ = rpc.respond(id, r).await;
                            }
                        }
                        Decision::Deny(reason) => {
                            if let Some(r) = refusal(&method) {
                                let _ = rpc.respond(id, r).await;
                            }
                            // Codex's refusals carry no message; tell the turn why.
                            let steer = json!({
                                "threadId": params["threadId"],
                                "expectedTurnId": params["turnId"],
                                "input": [{"type": "text", "text": reason}],
                            });
                            let _ = rpc.request("turn/steer", steer).await;
                        }
                    }
                });
            }
            Incoming::Reply { .. } => {}
        }
    }
    state.lock().unwrap().turn = None;
    let _ = events.send(AgentEvent::Exited("codex exited".into()));
}

/// The default effort of `model` in Codex's catalog.
async fn catalog_effort(rpc: &Rpc, model: &str) -> Option<String> {
    let mut cursor = Value::Null;
    let mut seen = HashSet::new();
    loop {
        let page = rpc
            .call("model/list", json!({"cursor": cursor}))
            .await
            .ok()?;
        let rows = page["data"].as_array()?;
        if let Some(row) = rows
            .iter()
            .find(|r| r["model"] == model || r["id"] == model)
        {
            return row["defaultReasoningEffort"].as_str().map(str::to_owned);
        }
        cursor = page["nextCursor"].clone();
        let next = cursor.as_str().filter(|c| !c.is_empty())?;
        if !seen.insert(next.to_owned()) {
            return None;
        }
    }
}

fn on_notification(method: &str, p: &Value, state: &Mutex<State>, events: &Events) {
    let item = &p["item"];
    let mut s = state.lock().unwrap();
    let root = s.root_thread.is_some() && p["threadId"].as_str() == s.root_thread.as_deref();
    // Finishing a turn can persist pending input without another model request. Only a
    // subsequent model response shows that the recorded input reached this turn's model.
    if root
        && method == "item/started"
        && matches!(item["type"].as_str(), Some("agentMessage" | "reasoning"))
    {
        for id in s.recorded.drain(..) {
            let _ = events.send(AgentEvent::InputRead(id));
        }
    }
    match method {
        "thread/readState/changed" if root => s.read_state = p["readState"].clone(),
        "turn/started" if root => {
            super::report_model(events, s.model.as_deref());
            if let Some(id) = p["turn"]["id"].as_str() {
                if !s.done.contains(id) {
                    s.turn = Some(id.to_string());
                }
            }
        }
        "item/agentMessage/delta"
        | "item/commandExecution/outputDelta"
        | "item/fileChange/outputDelta"
            if p["delta"].as_str().is_some_and(|s| !s.is_empty()) =>
        {
            events.progress()
        }
        "item/started" => match item["type"].as_str() {
            Some("commandExecution") => {
                let detail = clip(item["command"].as_str().unwrap_or(""), 400);
                let _ = events.send(AgentEvent::Tool {
                    id: None,
                    name: "shell".into(),
                    detail,
                });
            }
            Some("fileChange") => {
                events.progress();
                if let Some(key) = patch_key(p, &item["id"]) {
                    s.patches.insert(key, item["changes"].clone());
                }
            }
            Some("mcpToolCall") => {
                let name = format!(
                    "{}.{}",
                    item["server"].as_str().unwrap_or("?"),
                    item["tool"].as_str().unwrap_or("?")
                );
                let _ = events.send(AgentEvent::Tool {
                    id: None,
                    name,
                    detail: String::new(),
                });
            }
            Some(
                "webSearch"
                | "dynamicToolCall"
                | "collabAgentToolCall"
                | "imageGeneration"
                | "imageView",
            ) => events.progress(),
            _ => {}
        },
        "item/completed" => match item["type"].as_str() {
            Some("userMessage") if root => {
                let text = super::content_text(&item["content"]);
                if let Some(i) = s.inputs.0.iter().position(|(_, sent)| *sent == text)
                    && let Some((Some(id), _)) = s.inputs.0.remove(i)
                {
                    s.recorded.push(id);
                }
            }
            Some("agentMessage") if root => {
                let text = item["text"].as_str().unwrap_or("").to_string();
                if !text.trim().is_empty() {
                    let _ = events.send(AgentEvent::Said(text.clone()));
                }
                s.last_message = text;
            }
            Some("agentMessage") => events.progress(),
            Some("fileChange") => {
                events.progress();
                if let Some(key) = patch_key(p, &item["id"]) {
                    s.patches.remove(&key);
                }
                for c in item["changes"].as_array().into_iter().flatten() {
                    if let Some(path) = c["path"].as_str() {
                        let _ = events.send(AgentEvent::FileChanged(path.to_string()));
                    }
                }
            }
            _ => {}
        },
        // Codex no longer waits for the answer: it came, or, from 0.167, a network approval's
        // request ended before anyone decided.
        "serverRequest/resolved" => {
            let key = p["requestId"].to_string();
            if let Some(gone) = s.asked.remove(&key) {
                let _ = gone.send(());
            }
        }
        "thread/tokenUsage/updated" if root => s.usage = p.get("tokenUsage").cloned(),
        "model/rerouted" if root => super::report_model(events, p["toModel"].as_str()),
        // The auto_review reviewer turned an escalation down; the agent only sees a failure.
        // The payload is marked unstable, so only the plain fields are read.
        "item/autoApprovalReview/completed" => {
            let review = &p["review"];
            let status = review["status"].as_str().unwrap_or("");
            if matches!(status, "denied" | "timedOut") {
                let rationale = review["rationale"].as_str().unwrap_or("");
                let _ = events.send(AgentEvent::Blocked(format!(
                    "auto review {status}: {}",
                    clip(rationale, 300)
                )));
                // Reported as denied, but the reviewer never judged the action.
                if let Some(error) = rationale.strip_prefix("Automatic approval review failed: ")
                    && !std::mem::replace(&mut s.review_failed, true)
                {
                    let _ = events.send(AgentEvent::Notice(format!(
                        "Codex's automatic review fails, so it refuses whatever needs approval: {}",
                        clip(error, 1_000)
                    )));
                }
            }
        }
        "turn/completed" if root => {
            let turn = &p["turn"];
            let ok = turn["status"] == "completed";
            if let Some(id) = turn["id"].as_str() {
                s.done.insert(id.to_string());
            }
            s.turn = None;
            s.inputs.0.clear();
            s.recorded.clear();
            let result = std::mem::take(&mut s.last_message);
            let usage = s.usage.clone();
            let error = (!ok).then(|| {
                turn["error"]["message"]
                    .as_str()
                    .map(str::to_string)
                    .unwrap_or_else(|| turn["status"].to_string())
            });
            let _ = events.send(AgentEvent::TurnEnded {
                ok,
                result,
                error,
                usage,
            });
        }
        _ => {}
    }
}

/// Requests passed on for someone's decision; the rest are refused on the spot.
const FORWARDED: [&str; 3] = [
    "item/commandExecution/requestApproval",
    "item/fileChange/requestApproval",
    "item/permissions/requestApproval",
];

fn patch_key(p: &Value, item_id: &Value) -> Option<(String, String)> {
    Some((
        p["threadId"].as_str()?.to_owned(),
        item_id.as_str()?.to_owned(),
    ))
}

impl State {
    fn read_receipt(&mut self, completed: &Value) -> Option<Value> {
        let thread = self.root_thread.as_deref()?;
        if completed["threadId"] != thread {
            return None;
        }
        // Marking the thread read would also clear older results or a manual unread mark.
        let state = self.read_state.take();
        let unread = &state["firstUnread"];
        let turn = &completed["turn"];
        if turn["status"] != "completed"
            || unread["type"] != "turn"
            || unread["turnId"] != turn["id"].as_str()?
        {
            return None;
        }
        Some(json!({
            "threadId": thread,
            "expectedRevision": state["revision"].as_str()?,
            "operation": {"type": "read"},
        }))
    }

    fn file_changes(&self, request: &Value) -> &[Value] {
        patch_key(request, &request["itemId"])
            .and_then(|key| self.patches.get(&key))
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or_default()
    }
}

fn summary(method: &str, p: &Value, changes: &[Value]) -> String {
    let text = |k: &str| p[k].as_str().map(str::to_string);
    let (kind, what) = match method {
        "item/commandExecution/requestApproval" => ("shell", text("command").or(text("reason"))),
        "item/fileChange/requestApproval" => {
            let paths: Vec<&str> = changes.iter().filter_map(|c| c["path"].as_str()).collect();
            let paths = (!paths.is_empty()).then(|| paths.join(", "));
            ("edit", paths.or(text("reason")))
        }
        "item/permissions/requestApproval" => ("permissions", text("reason")),
        _ => (method, text("message").or(text("reason"))),
    };
    let what = what.unwrap_or_else(|| p["permissions"].to_string());
    format!("{kind}: {}", clip(&what, 200))
}

/// The whole request: a command with its directory and reason, or a file edit's diffs.
fn request_detail(method: &str, p: &Value, changes: &[Value]) -> String {
    let mut lines = Vec::new();
    let field = |k: &str| p[k].as_str().filter(|v| !v.is_empty());
    if let Some(command) = field("command") {
        lines.push(format!("command:\n{command}"));
    }
    for (k, label) in [
        ("cwd", "cwd"),
        ("reason", "reason"),
        ("grantRoot", "grant root"),
    ] {
        if let Some(v) = field(k) {
            lines.push(format!("{label}: {v}"));
        }
    }
    if method == "item/permissions/requestApproval" {
        lines.push(format!("permissions: {}", p["permissions"]));
    }
    for change in changes {
        let path = change["path"].as_str().unwrap_or("?");
        let diff = change["diff"].as_str().unwrap_or("");
        let count = |sign: char, header: &str| {
            diff.lines()
                .filter(|l| l.starts_with(sign) && !l.starts_with(header))
                .count()
        };
        let kind = match change["kind"]["type"].as_str() {
            Some("update") => match change["kind"]["move_path"].as_str() {
                Some(to) => format!("update and move to {to}"),
                None => "update".to_string(),
            },
            Some(other) => other.to_string(),
            None => "change".to_string(),
        };
        lines.push(format!(
            "{kind} {path} (+{} -{}):\n{diff}",
            count('+', "+++"),
            count('-', "---")
        ));
    }
    if lines.is_empty() {
        return format!("{method}\n{}", super::arguments(p));
    }
    lines.join("\n")
}

/// Approval without anything that persists (no acceptForSession, no execpolicy amendment).
fn approval(method: &str, p: &Value) -> Option<Value> {
    match method {
        "item/commandExecution/requestApproval" | "item/fileChange/requestApproval" => {
            Some(json!({"decision": "accept"}))
        }
        "item/permissions/requestApproval" => {
            Some(json!({"permissions": p["permissions"], "scope": "turn"}))
        }
        _ => None,
    }
}

fn refusal(method: &str) -> Option<Value> {
    match method {
        "item/commandExecution/requestApproval" | "item/fileChange/requestApproval" => {
            Some(json!({"decision": "decline"}))
        }
        "item/permissions/requestApproval" => Some(json!({"permissions": {}})),
        "mcpServer/elicitation/request" => Some(json!({"action": "decline"})),
        "item/tool/requestUserInput" => Some(json!({"answers": {}})),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn root_state() -> Mutex<State> {
        Mutex::new(State {
            root_thread: Some("root".into()),
            ..State::default()
        })
    }

    #[test]
    fn only_the_successful_root_turn_can_acknowledge_its_own_unread_result() {
        let state = root_state();
        let (events, _rx) = Events::channel();
        let changed = |thread, unread: Value| {
            on_notification(
                "thread/readState/changed",
                &json!({"threadId": thread, "readState": {"revision": "r1", "firstUnread": unread}}),
                &state,
                &events,
            );
        };
        let receipt = |thread, status| {
            state
                .lock()
                .unwrap()
                .read_receipt(&json!({"threadId": thread, "turn": {"id": "t1", "status": status}}))
        };
        let current = json!({"type": "turn", "turnId": "t1"});
        // Older servers send no read-state notifications.
        assert_eq!(receipt("root", "completed"), None);
        changed("child", current.clone());
        assert_eq!(receipt("root", "completed"), None);
        for status in ["failed", "interrupted"] {
            changed("root", current.clone());
            assert_eq!(receipt("root", status), None);
        }
        for unread in [
            Value::Null,
            json!({"type": "threadStart"}),
            json!({"type": "turn", "turnId": "earlier"}),
        ] {
            changed("root", current.clone());
            changed("root", unread);
            assert_eq!(receipt("root", "completed"), None);
        }
        changed("root", current);
        changed("child", Value::Null);
        assert_eq!(receipt("child", "completed"), None);
        assert_eq!(
            receipt("root", "completed"),
            Some(
                json!({"threadId": "root", "expectedRevision": "r1", "operation": {"type": "read"}})
            )
        );
        assert_eq!(receipt("root", "completed"), None);
    }

    fn recorded(state: &Mutex<State>, events: &Events, text: &str) {
        on_notification(
            "item/completed",
            &json!({"threadId": "root", "item": {
                "type": "userMessage", "content": [{"type": "text", "text": text}]
            }}),
            state,
            events,
        );
    }

    #[test]
    fn a_failed_review_is_told_once_apart_from_refusals() {
        let state = Mutex::new(State::default());
        let (events, mut rx) = Events::channel();
        let review = |rationale: &str| {
            on_notification(
                "item/autoApprovalReview/completed",
                &json!({"review": {"status": "denied", "rationale": rationale}}),
                &state,
                &events,
            );
        };
        review("Network access to an unknown host is risky.");
        assert!(matches!(rx.try_recv(), Ok(AgentEvent::Blocked(_))));
        assert!(rx.try_recv().is_err());
        for _ in 0..2 {
            review("Automatic approval review failed: model gpt-5.6-luna does not exist");
        }
        assert!(matches!(rx.try_recv(), Ok(AgentEvent::Blocked(_))));
        assert!(matches!(
            rx.try_recv(),
            Ok(AgentEvent::Notice(n)) if n.ends_with("needs approval: model gpt-5.6-luna does not exist")
        ));
        assert!(matches!(rx.try_recv(), Ok(AgentEvent::Blocked(_))));
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn a_request_codex_resolves_is_withdrawn_unanswered() {
        let state = root_state();
        let (events, mut rx) = Events::channel();
        let (gone_tx, gone) = oneshot::channel();
        state
            .lock()
            .unwrap()
            .asked
            .insert(json!(7).to_string(), gone_tx);
        let decision = tokio::spawn(super::super::ask_withdrawable_approval(
            &events,
            "shell: curl example.com".into(),
            String::new(),
            gone,
        ));
        let Ok(AgentEvent::Approval(approval)) = rx.try_recv() else {
            panic!("no approval request");
        };
        let resolved = |id: Value| {
            on_notification(
                "serverRequest/resolved",
                &json!({"threadId": "t", "requestId": id}),
                &state,
                &events,
            );
        };
        resolved(json!("7"));
        assert_eq!(state.lock().unwrap().asked.len(), 1);
        resolved(json!(7));
        assert!(state.lock().unwrap().asked.is_empty());
        assert!(decision.await.unwrap().is_none());
        assert!(approval.withdrawn.await.is_ok());
    }

    #[tokio::test]
    async fn a_decided_request_is_not_withdrawn() {
        let (events, mut rx) = Events::channel();
        let (_gone_tx, gone) = oneshot::channel();
        let decision = tokio::spawn(super::super::ask_withdrawable_approval(
            &events,
            "shell: ls".into(),
            String::new(),
            gone,
        ));
        let Ok(AgentEvent::Approval(approval)) = rx.try_recv() else {
            panic!("no approval request");
        };
        approval.reply.send(Decision::Approve).unwrap();
        assert!(matches!(decision.await.unwrap(), Some(Decision::Approve)));
        assert!(approval.withdrawn.await.is_err());
    }

    #[test]
    fn a_work_thread_without_the_windows_sandbox_is_told() {
        let reply = |sandbox: &str| json!({"sandbox": {"type": sandbox}});
        assert_eq!(
            sandbox_notice(Tier::Work, &reply("readOnly")).is_some(),
            cfg!(windows)
        );
        assert!(sandbox_notice(Tier::Work, &reply("workspaceWrite")).is_none());
        assert!(sandbox_notice(Tier::Read, &reply("readOnly")).is_none());
    }

    #[test]
    fn a_rerouted_turn_reports_the_model_it_moved_to() {
        let state = root_state();
        let (events, mut rx) = Events::channel();
        let rerouted =
            json!({"threadId": "root", "fromModel": "gpt-a", "toModel": "gpt-b", "reason": "x"});
        state.lock().unwrap().model = Some("gpt-a".into());
        on_notification("model/rerouted", &rerouted, &state, &events);
        assert!(matches!(rx.try_recv(),
            Ok(AgentEvent::Model { model: Some(m), effort: None }) if m == "gpt-b"));
        // The next turn runs on the thread's model again.
        on_notification(
            "turn/started",
            &json!({"threadId": "root", "turn": {"id": "t2"}}),
            &state,
            &events,
        );
        assert!(matches!(rx.try_recv(),
            Ok(AgentEvent::Model { model: Some(m), effort: None }) if m == "gpt-a"));
    }

    #[test]
    fn user_item_needs_a_following_model_response() {
        let state = root_state();
        let (events, mut rx) = Events::channel();
        state.lock().unwrap().inputs.push(Some(1), "first");
        state.lock().unwrap().inputs.push(Some(2), "second");
        recorded(&state, &events, "first");
        recorded(&state, &events, "second");
        assert!(rx.try_recv().is_err());
        on_notification(
            "item/started",
            &json!({"threadId": "root", "item": {"type": "agentMessage"}}),
            &state,
            &events,
        );
        assert!(matches!(rx.try_recv(), Ok(AgentEvent::InputRead(1))));
        assert!(matches!(rx.try_recv(), Ok(AgentEvent::InputRead(2))));
    }

    #[test]
    fn each_agent_message_is_said_and_the_last_is_the_result() {
        let state = root_state();
        let (events, mut rx) = Events::channel();
        for text in ["Looking at the tests.", "  ", "All pass."] {
            on_notification(
                "item/completed",
                &json!({"threadId": "root", "item": {"type": "agentMessage", "text": text}}),
                &state,
                &events,
            );
        }
        on_notification(
            "turn/completed",
            &json!({"threadId": "root", "turn": {"id": "one", "status": "completed"}}),
            &state,
            &events,
        );
        assert!(matches!(rx.try_recv(), Ok(AgentEvent::Said(t)) if t == "Looking at the tests."));
        assert!(matches!(rx.try_recv(), Ok(AgentEvent::Said(t)) if t == "All pass."));
        assert!(
            matches!(rx.try_recv(), Ok(AgentEvent::TurnEnded { result, .. }) if result == "All pass.")
        );
    }

    #[test]
    fn recorded_at_turn_end_is_not_confirmed_by_the_next_turn() {
        let state = root_state();
        let (events, mut rx) = Events::channel();
        state.lock().unwrap().inputs.push(Some(1), "late");
        recorded(&state, &events, "late");
        on_notification(
            "turn/completed",
            &json!({"threadId": "root", "turn": {"id": "one", "status": "completed"}}),
            &state,
            &events,
        );
        assert!(matches!(rx.try_recv(), Ok(AgentEvent::TurnEnded { .. })));
        on_notification(
            "item/started",
            &json!({"threadId": "root", "item": {"type": "agentMessage"}}),
            &state,
            &events,
        );
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn a_native_child_can_finish_while_the_root_turn_is_still_active() {
        let state = root_state();
        let (events, mut rx) = Events::channel();
        let activity = events.activity();
        let notify = |thread: &str, method, mut params: Value| {
            params["threadId"] = json!(thread);
            on_notification(method, &params, &state, &events);
        };
        let finished = |id| json!({"turn": {"id": id, "status": "completed"}});
        let message = |text| json!({"item": {"type": "agentMessage", "text": text}});
        notify("root", "turn/started", json!({"turn": {"id": "r1"}}));
        notify(
            "root",
            "thread/tokenUsage/updated",
            json!({"tokenUsage": {"total": 30}}),
        );
        state.lock().unwrap().inputs.push(Some(1), "first");
        state.lock().unwrap().inputs.push(Some(2), "second");
        recorded(&state, &events, "first");

        notify("child", "turn/started", json!({"turn": {"id": "c1"}}));
        assert_eq!(state.lock().unwrap().turn.as_deref(), Some("r1"));
        notify("child", "model/rerouted", json!({"toModel": "child-model"}));
        notify(
            "child",
            "item/completed",
            json!({"item": {"type": "userMessage", "content": [{"type": "text", "text": "second"}]}}),
        );
        notify(
            "child",
            "item/started",
            json!({"item": {"type": "reasoning"}}),
        );
        notify("child", "item/completed", message("child result"));
        assert!(activity.borrow().is_some());
        notify(
            "child",
            "thread/tokenUsage/updated",
            json!({"tokenUsage": {"total": 9}}),
        );
        notify("child", "turn/completed", finished("c1"));
        assert!(rx.try_recv().is_err());
        {
            let s = state.lock().unwrap();
            assert_eq!(s.turn.as_deref(), Some("r1"));
            assert!(s.last_message.is_empty());
            assert_eq!(s.recorded, [1]);
            assert_eq!(s.inputs.0.len(), 1);
        }

        recorded(&state, &events, "second");
        notify(
            "root",
            "item/started",
            json!({"item": {"type": "reasoning"}}),
        );
        notify("root", "item/completed", message("root result"));
        notify("root", "turn/completed", finished("r1"));
        assert!(matches!(rx.try_recv(), Ok(AgentEvent::InputRead(1))));
        assert!(matches!(rx.try_recv(), Ok(AgentEvent::InputRead(2))));
        assert!(matches!(rx.try_recv(), Ok(AgentEvent::Said(t)) if t == "root result"));
        assert!(matches!(rx.try_recv(),
            Ok(AgentEvent::TurnEnded { ok: true, result, usage: Some(u), .. })
                if result == "root result" && u["total"] == 30));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn concurrent_file_approvals_keep_each_threads_diff() {
        let state = root_state();
        let (events, _rx) = Events::channel();
        let edit = |thread, path| {
            json!({"threadId": thread, "item": {"type": "fileChange", "id": "same",
            "changes": [{"kind": {"type": "add"}, "path": path, "diff": format!("+{path}")}]}})
        };
        let parent = edit("root", "a.rs");
        let child = edit("child", "b.rs");
        for item in [&parent, &child] {
            on_notification("item/started", item, &state, &events);
        }
        let check = |thread, path| {
            let s = state.lock().unwrap();
            let request = json!({"threadId": thread, "itemId": "same"});
            let changes = s.file_changes(&request);
            let method = "item/fileChange/requestApproval";
            assert_eq!(summary(method, &request, changes), format!("edit: {path}"));
            assert!(request_detail(method, &request, changes).ends_with(&format!("+{path}")));
        };
        check("child", "b.rs");
        check("root", "a.rs");
        on_notification("item/completed", &child, &state, &events);
        check("root", "a.rs");
        on_notification("item/completed", &parent, &state, &events);
        assert!(state.lock().unwrap().patches.is_empty());
    }
}
