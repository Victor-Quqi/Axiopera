//! CodeBuddy headless stream-json transport.
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use tokio::process::ChildStdout;
use tokio::sync::oneshot;

use super::{AgentEvent, Decision, Events, Proc, StartSpec, Steer, Writer};
use crate::ipc::Tier;

#[derive(Default)]
struct State {
    active: bool,
    session: String,
    session_dir: PathBuf,
    session_reported: bool,
    background: HashSet<String>,
    asked: HashSet<String>,
    writes: HashMap<String, Vec<String>>,
    approvals: HashMap<String, oneshot::Sender<()>>,
    inputs: VecDeque<Input>,
    requests: HashMap<String, oneshot::Sender<Value>>,
}
struct Input {
    uuid: Option<String>,
    receipt: Option<u64>,
    text: String,
}
pub struct Codebuddy {
    pub proc: Proc,
    state: Arc<Mutex<State>>,
}

fn arguments(spec: &StartSpec, session: &str) -> Vec<String> {
    let mode = match spec.tier {
        Tier::Read => "default",
        Tier::Work => "auto",
        Tier::Full => "bypassPermissions",
    };
    let mut args = vec![
        "-p",
        "--input-format",
        "stream-json",
        "--output-format",
        "stream-json",
        "--verbose",
        "--replay-user-messages",
        "--permission-mode",
        mode,
    ];
    if spec.tier == Tier::Read {
        args.extend([
            "--tools",
            "Read,Glob,Grep,LS,NotebookRead,WebFetch,WebSearch,LSP,Bash,PowerShell",
            "--strict-mcp-config",
            "--mcp-config",
            r#"{"mcpServers":{}}"#,
        ]);
    }
    // The sub-agent must always be able to talk back through axiopera across tiers.
    args.extend([
        "--allowedTools",
        "Bash(axiopera *)",
        "PowerShell(axiopera *)",
    ]);
    let prompt = super::protocol_text(spec);
    args.extend(["--append-system-prompt", &prompt]);
    if let Some(m) = spec.model.as_deref() {
        args.extend(["--model", m]);
    }
    if let Some(e) = spec.effort.as_deref() {
        args.extend(["--effort", e]);
    }
    args.extend([
        if spec.resume.is_some() {
            "--resume"
        } else {
            "--session-id"
        },
        session,
    ]);
    args.into_iter().map(str::to_owned).collect()
}

pub(super) fn spawn(
    exe: &Path,
    args: &[String],
    cwd: &Path,
    env: &[(String, String)],
    trace: Option<&Path>,
) -> Result<(Proc, ChildStdout)> {
    let node_script = exe.extension().is_some_and(|ext| {
        ext.eq_ignore_ascii_case("js")
            || ext.eq_ignore_ascii_case("mjs")
            || ext.eq_ignore_ascii_case("cjs")
    }) || (cfg!(windows)
        && exe
            .file_name()
            .is_some_and(|n| n.eq_ignore_ascii_case("codebuddy")));
    if node_script {
        super::spawn_node(exe, args, cwd, env, trace)
    } else {
        Proc::spawn_with(exe, args, cwd, env, trace)
    }
}

pub(super) fn config_dir(cwd: &Path, env: &[(String, String)]) -> PathBuf {
    let var = |key: &str| {
        env.iter()
            .find(|(k, v)| {
                (k == key || cfg!(windows) && k.eq_ignore_ascii_case(key)) && !v.is_empty()
            })
            .map(|(_, v)| PathBuf::from(v))
    };
    if let Some(dir) = var("CODEBUDDY_CONFIG_DIR") {
        // CodeBuddy resolves a relative config dir against the task cwd, not the daemon cwd.
        return if dir.is_absolute() {
            dir
        } else {
            cwd.join(dir)
        };
    }
    var(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .unwrap_or_else(super::home_dir)
        .join(".codebuddy")
}

fn slug(cwd: &str) -> String {
    let cwd = cwd
        .strip_prefix(r"\\?\UNC\")
        .or_else(|| cwd.strip_prefix(r"\\?\"))
        .unwrap_or(cwd);
    let mut normalized = String::new();
    for (i, c) in cwd.char_indices() {
        if matches!(c, '/' | '\\' | ':' | '-') {
            if !normalized.is_empty() && !normalized.ends_with('-') {
                normalized.push('-');
            }
        } else if i == 0 && c.is_ascii_alphabetic() && cwd.as_bytes().get(1) == Some(&b':') {
            normalized.push(c.to_ascii_lowercase());
        } else {
            normalized.push(c);
        }
    }
    if normalized.ends_with('-') {
        normalized.pop();
    }
    if normalized.len() > 255 {
        let mut hash = normalized
            .bytes()
            .fold(5381u32, |h, b| h.wrapping_mul(33) ^ u32::from(b));
        let mut suffix = Vec::new();
        loop {
            suffix.push(char::from_digit(hash % 36, 36).unwrap());
            hash /= 36;
            if hash == 0 {
                break;
            }
        }
        let mut end = 180;
        while !normalized.is_char_boundary(end) {
            end -= 1;
        }
        normalized.truncate(end);
        normalized.push('-');
        normalized.extend(suffix.into_iter().rev());
    }
    normalized
}

fn request_key(id: &Value) -> String {
    id.as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| id.to_string())
}

impl Codebuddy {
    pub async fn start(spec: &StartSpec, exe: &Path, events: Events) -> Result<Self> {
        let session = spec
            .resume
            .clone()
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        let (proc, stdout) = spawn(
            exe,
            &arguments(spec, &session),
            &spec.cwd,
            &spec.env,
            spec.trace.as_deref(),
        )?;
        let cwd = spec.cwd.canonicalize().unwrap_or_else(|_| spec.cwd.clone());
        let session_dir = config_dir(&spec.cwd, &spec.env)
            .join("projects")
            .join(slug(&cwd.to_string_lossy()));
        let state = Arc::new(Mutex::new(State {
            session,
            session_dir,
            ..State::default()
        }));
        tokio::spawn(pump(
            stdout,
            proc.stdin.clone(),
            state.clone(),
            events,
            spec.tier,
        ));
        Ok(Self { proc, state })
    }

    pub async fn turn(&mut self, text: &str) -> Result<()> {
        {
            let mut s = self.state.lock().unwrap();
            s.active = true;
            s.inputs.push_back(Input {
                uuid: None,
                receipt: None,
                text: text.into(),
            });
        }
        self.proc.stdin.send(&json!({"type":"user","message":{"role":"user","content":[{"type":"text","text":text}]}})).await?;
        Ok(())
    }

    pub async fn steer(&mut self, text: &str, id: Option<u64>) -> Result<Steer> {
        // CodeBuddy returns idle for steer between turns even while background tasks run.
        if !self.in_turn() {
            return Ok(Steer::NoActiveTurn);
        }
        let uuid = uuid::Uuid::new_v4().to_string();
        let (tx, rx) = oneshot::channel();
        let session = {
            let mut s = self.state.lock().unwrap();
            s.inputs.push_back(Input {
                uuid: Some(uuid.clone()),
                receipt: id,
                text: text.into(),
            });
            s.requests.insert(uuid.clone(), tx);
            s.session.clone()
        };
        let request = json!({
            "subtype": "steer",
            "session_id": session,
            "content_blocks": [{"type": "text", "text": text}],
            "client_user_message_id": uuid,
        });
        let result = async {
            self.proc
                .stdin
                .send(&json!({"type":"control_request","request_id":uuid,"request":request}))
                .await?;
            let response = tokio::time::timeout(Duration::from_secs(30), rx)
                .await
                .context("CodeBuddy steer timed out")?
                .context("CodeBuddy exited during steer")?;
            steer_result(&response)
        }
        .await;
        let mut s = self.state.lock().unwrap();
        s.requests.remove(&uuid);
        if !matches!(result, Ok(Steer::Accepted)) {
            s.inputs.retain(|i| i.uuid.as_ref() != Some(&uuid));
        }
        result
    }

    pub async fn interrupt(&mut self) -> Result<()> {
        let session = self.state.lock().unwrap().session.clone();
        self.proc
            .stdin
            .send(&json!({
                "type": "control_request",
                "request_id": uuid::Uuid::new_v4().to_string(),
                "request": {"subtype": "interrupt", "session_id": session},
            }))
            .await?;
        Ok(())
    }

    pub fn busy(&self) -> bool {
        let s = self.state.lock().unwrap();
        s.active || !s.background.is_empty()
    }

    pub fn in_turn(&self) -> bool {
        self.state.lock().unwrap().active
    }

    pub fn has_background(&self) -> bool {
        !self.state.lock().unwrap().background.is_empty()
    }
}

fn steer_result(response: &Value) -> Result<Steer> {
    let r = &response["response"];
    if response["subtype"] == "success" {
        if r["steered"] == true {
            return Ok(Steer::Accepted);
        }
        if r["steered"] == false && r["reason"] == "idle" {
            return Ok(Steer::NoActiveTurn);
        }
    }
    bail!("CodeBuddy rejected steer")
}

impl State {
    fn consume(&mut self, index: usize, events: &Events) {
        if let Some(id) = self.inputs.remove(index).and_then(|i| i.receipt) {
            let _ = events.send(AgentEvent::InputRead(id));
        }
    }

    fn on_assistant(&mut self, content: &Value, events: &Events) {
        for block in content.as_array().into_iter().flatten() {
            if block["type"] == "text" {
                let text = block["text"].as_str().unwrap_or("");
                if !text.trim().is_empty() {
                    let _ = events.send(AgentEvent::Said(text.to_string()));
                }
                continue;
            }
            if block["type"] != "tool_use" {
                continue;
            }
            let name = block["name"].as_str().unwrap_or("?").to_string();
            let input = &block["input"];
            let detail = super::claude::tool_detail(input);
            if super::claude::EDIT_TOOLS.contains(&name.as_str())
                && let Some(id) = block["id"].as_str()
            {
                let paths: Vec<String> = ["file_path", "notebook_path"]
                    .into_iter()
                    .filter_map(|k| input[k].as_str().map(str::to_owned))
                    .collect();
                if !paths.is_empty() {
                    self.writes.insert(id.to_owned(), paths);
                }
            }
            let _ = events.send(AgentEvent::Tool {
                id: None,
                name,
                detail,
            });
        }
    }

    fn on_tool_results(&mut self, content: &Value, events: &Events) {
        for block in content.as_array().into_iter().flatten() {
            if block["type"] != "tool_result" {
                continue;
            }
            if let Some(id) = block["tool_use_id"].as_str()
                && let Some(paths) = self.writes.remove(id)
                && block["is_error"] != true
            {
                for path in paths {
                    let _ = events.send(AgentEvent::FileChanged(path));
                }
            }
        }
    }

    fn replay(&mut self, m: &Value, events: &Events) {
        if let Some(uuid) = m["uuid"].as_str()
            && let Some(i) = self
                .inputs
                .iter()
                .position(|i| i.uuid.as_deref() == Some(uuid))
        {
            self.consume(i, events);
            return;
        }
        let content = &m["message"]["content"];
        let blocks = content
            .as_array()
            .into_iter()
            .flatten()
            .filter(|b| b["type"] == "text")
            .filter_map(|b| b["text"].as_str());
        for text in content.as_str().into_iter().chain(blocks) {
            if let Some(i) = self
                .inputs
                .iter()
                .position(|i| i.text.trim_end() == text.trim_end())
            {
                self.consume(i, events);
            }
        }
    }

    fn system(&mut self, m: &Value, events: &Events) {
        let task = m["task_id"].as_str();
        match m["subtype"].as_str() {
            Some("init") => {
                // Announce the session only after CodeBuddy initializes it so a startup
                // failure does not leave an unresumable session ID behind.
                if !self.session_reported {
                    let id = super::nonempty(m["session_id"].as_str())
                        .unwrap_or_else(|| self.session.clone());
                    let file = (!self.session_dir.as_os_str().is_empty())
                        .then(|| self.session_dir.join(format!("{id}.jsonl")));
                    self.session = id.clone();
                    self.session_reported = true;
                    let _ = events.send(AgentEvent::Session { id, file });
                }
                super::report_model(events, m["model"].as_str());
                // Background follow-up turns emit init before task_updated/task_notification.
                if !self.active {
                    self.active = true;
                    let _ = events.send(AgentEvent::TurnStarted);
                }
            }
            Some("task_started") => {
                if let Some(id) = task {
                    self.background.insert(id.into());
                }
            }
            Some("task_updated")
                if matches!(
                    m["status"]
                        .as_str()
                        .or_else(|| m["patch"]["status"].as_str()),
                    Some("completed" | "failed" | "killed" | "cancelled" | "stopped")
                ) =>
            {
                if let Some(id) = task {
                    self.background.remove(id);
                }
            }
            Some("task_notification") => {
                if let Some(id) = task {
                    self.background.remove(id);
                }
                if !self.active {
                    self.active = true;
                    let _ = events.send(AgentEvent::TurnStarted);
                }
            }
            _ => {}
        }
    }
}

fn decision_payload(decision: Decision, input: Value) -> Value {
    match decision {
        Decision::Approve => json!({"allowed":true,"updatedInput":input}),
        Decision::Deny(reason) => json!({"allowed":false,"reason":reason}),
    }
}

async fn pump(
    stdout: ChildStdout,
    stdin: Writer,
    state: Arc<Mutex<State>>,
    events: Events,
    tier: Tier,
) {
    let mut lines = super::lines(stdout);
    while let Ok(Some(line)) = lines.next_line().await {
        let Ok(m) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        // An initialize response contains the account access token.
        if m["type"] != "control_response" {
            stdin.trace.line("recv", &line);
        }
        match m["type"].as_str() {
            Some("control_response") => {
                let r = &m["response"];
                if let Some(id) = r["request_id"].as_str()
                    && let Some(tx) = state.lock().unwrap().requests.remove(id)
                {
                    let _ = tx.send(r.clone());
                }
            }
            Some("control_cancel_request") => {
                let key = request_key(&m["request_id"]);
                if let Some(tx) = state.lock().unwrap().approvals.remove(&key) {
                    let _ = tx.send(());
                }
            }
            Some("control_request") => {
                let req = &m["request"];
                let id = m["request_id"].clone();
                if req["subtype"] != "can_use_tool" {
                    let subtype = req["subtype"].as_str().unwrap_or("unknown request");
                    let _ = events.send(AgentEvent::Blocked(format!(
                        "CodeBuddy {subtype}: not supported by axiopera"
                    )));
                    let response = json!({"subtype":"error","request_id":id,"error":"not supported by axiopera"});
                    let _ = stdin
                        .send(&json!({"type":"control_response","response":response}))
                        .await;
                    continue;
                }
                if let Some(id) = req["tool_use_id"].as_str() {
                    state.lock().unwrap().asked.insert(id.into());
                }
                let tool = req["tool_name"].as_str().unwrap_or("?");
                let input = req["input"].clone();
                let summary = format!("{tool}: {}", super::claude::tool_detail(&input));
                let writer = stdin.clone();
                if tier == Tier::Read {
                    let _ = events.send(AgentEvent::Blocked(format!(
                        "{summary}: {}",
                        super::REFUSED
                    )));
                    tokio::spawn(async move {
                        let response = json!({
                            "subtype": "success",
                            "request_id": id,
                            "response": decision_payload(Decision::Deny(super::REFUSED.into()), input),
                        });
                        let _ = writer
                            .send(&json!({"type":"control_response","response":response}))
                            .await;
                    });
                } else {
                    let key = request_key(&id);
                    let (gone_tx, gone) = oneshot::channel();
                    state.lock().unwrap().approvals.insert(key.clone(), gone_tx);
                    let approval = super::ask_withdrawable_approval(
                        &events,
                        summary,
                        format!("{tool}\n{}", super::arguments(&input)),
                        gone,
                    );
                    let state = state.clone();
                    tokio::spawn(async move {
                        let decision = approval.await;
                        state.lock().unwrap().approvals.remove(&key);
                        // Withdrawn by control_cancel_request: no longer waiting for a reply.
                        let Some(decision) = decision else { return };
                        let response = json!({
                            "subtype": "success",
                            "request_id": id,
                            "response": decision_payload(decision, input),
                        });
                        let _ = writer
                            .send(&json!({"type":"control_response","response":response}))
                            .await;
                    });
                }
            }
            Some("assistant") => state
                .lock()
                .unwrap()
                .on_assistant(&m["message"]["content"], &events),
            Some("result") => {
                let mut s = state.lock().unwrap();
                s.active = false;
                super::claude::on_result(&m, &s.asked, &events);
                s.asked.clear();
                s.writes.clear();
            }
            Some("user") if m["isReplay"] == true => state.lock().unwrap().replay(&m, &events),
            Some("user") => state
                .lock()
                .unwrap()
                .on_tool_results(&m["message"]["content"], &events),
            Some("system") => state.lock().unwrap().system(&m, &events),
            _ => {}
        }
    }
    {
        let mut s = state.lock().unwrap();
        s.active = false;
        s.background.clear();
        s.asked.clear();
        s.writes.clear();
        s.approvals.clear();
        s.requests.clear();
    }
    let _ = events.send(AgentEvent::Exited("codebuddy exited".into()));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ipc::Agent;

    struct Scratch(PathBuf);

    impl Scratch {
        fn new() -> Self {
            let path =
                std::env::temp_dir().join(format!("axiopera-codebuddy-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }
    }
    impl Drop for Scratch {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).unwrap();
        }
    }

    #[test]
    fn resolves_native_install_path_and_npm_entry() {
        let scratch = Scratch::new();
        let path = scratch.0.join("bin");
        std::fs::create_dir(&path).unwrap();
        let env = vec![
            ("PATH".into(), path.to_string_lossy().into_owned()),
            (
                if cfg!(windows) {
                    "LOCALAPPDATA"
                } else {
                    "HOME"
                }
                .into(),
                scratch.0.to_string_lossy().into_owned(),
            ),
        ];
        let installed = scratch.0.join(if cfg!(windows) {
            "CodeBuddy/bin/codebuddy.exe"
        } else {
            ".local/bin/codebuddy"
        });
        std::fs::create_dir_all(installed.parent().unwrap()).unwrap();
        std::fs::write(&installed, []).unwrap();
        let resolve = || super::super::resolve_exe(Agent::Codebuddy, None, &env).unwrap();
        assert_eq!(resolve(), installed);
        if cfg!(windows) {
            let npm = path.join("node_modules/@tencent-ai/codebuddy-code/bin/codebuddy");
            std::fs::create_dir_all(npm.parent().unwrap()).unwrap();
            std::fs::write(&npm, []).unwrap();
            std::fs::write(path.join("codebuddy.cmd"), []).unwrap();
            assert_eq!(resolve(), npm);
        }
        let native = path.join(if cfg!(windows) {
            "codebuddy.exe"
        } else {
            "codebuddy"
        });
        std::fs::write(&native, []).unwrap();
        assert_eq!(resolve(), native);
    }

    #[test]
    #[ignore = "subprocess fixture for CodeBuddy stream-json"]
    fn protocol_fixture() {
        use std::io::{BufRead, Write};
        let mut lines = std::io::stdin().lock().lines();
        let mut read = || serde_json::from_str::<Value>(&lines.next().unwrap().unwrap()).unwrap();
        let send = |m: Value| {
            println!("{m}");
            std::io::stdout().flush().unwrap();
        };
        let user = read();
        assert_eq!(
            user,
            json!({"type":"user","message":{"role":"user","content":[{"type":"text","text":"initial"}]}})
        );
        send(json!({"type":"system","subtype":"init","session_id":"session","model":"native"}));
        send(
            json!({"type":"control_response","response":{"request_id":"initialize","response":{"account":{"token":"fixture-token"}}}}),
        );
        send(json!({
            "type": "assistant",
            "message": {"content": [{"type": "tool_use", "id": "tool", "name": "Write", "input": {"file_path": "example"}}]}
        }));
        send(
            json!({"type":"control_request","request_id":"permission","request":{"subtype":"can_use_tool","tool_use_id":"tool","tool_name":"Write","input":{"file_path":"example"}}}),
        );
        let mut steered = false;
        loop {
            let msg = read();
            if msg["request"]["subtype"] == "steer" {
                let req = &msg["request"];
                assert_eq!(req["session_id"], "session");
                assert_eq!(req["content_blocks"][0]["text"], "follow");
                send(
                    json!({"type":"user","isReplay":true,"uuid":req["client_user_message_id"],"message":{"role":"user","content":req["content_blocks"]}}),
                );
                send(
                    json!({"type":"control_response","response":{"request_id":msg["request_id"],"subtype":"success","response":{"steered":true}}}),
                );
                steered = true;
                continue;
            }
            let r = &msg["response"];
            assert_eq!(r["request_id"], "permission");
            let expected = if steered {
                json!({"allowed":true,"updatedInput":{"file_path":"example"}})
            } else {
                json!({"allowed":false,"reason":super::super::REFUSED})
            };
            assert_eq!(r["response"], expected);
            break;
        }
        send(json!({
            "type": "user",
            "message": {"content": [{"type": "tool_result", "tool_use_id": "tool", "is_error": !steered}]}
        }));
        if steered {
            send(
                json!({"type":"control_request","request_id":"stale","request":{"subtype":"can_use_tool","tool_use_id":"tool-stale","tool_name":"Bash","input":{"command":"echo hi"}}}),
            );
            send(json!({"type":"control_cancel_request","request_id":"stale"}));
        }
        send(
            json!({"type":"control_request","request_id":"unknown","request":{"subtype":"other"}}),
        );
        let r = read();
        assert_eq!(r["response"]["request_id"], "unknown");
        assert_eq!(r["response"]["error"], "not supported by axiopera");
        send(
            json!({"type":"result","subtype":"success","result":"done","usage":{"input_tokens":1}}),
        );
        let interrupt = read();
        assert_eq!(interrupt["request"]["subtype"], "interrupt");
        assert_eq!(interrupt["request"]["session_id"], "session");
    }

    #[tokio::test]
    async fn protocol_routes_approvals_and_accepts_steer_while_waiting() {
        for tier in [Tier::Read, Tier::Work, Tier::Full] {
            let scratch = Scratch::new();
            let trace = scratch.0.join("protocol.log");
            let args = [
                "--ignored",
                "--exact",
                "agent::codebuddy::tests::protocol_fixture",
                "--nocapture",
            ]
            .map(str::to_owned);
            let env = std::env::vars().collect::<Vec<_>>();
            let (proc, stdout) = Proc::spawn_with(
                &std::env::current_exe().unwrap(),
                &args,
                &scratch.0,
                &env,
                Some(&trace),
            )
            .unwrap();
            let (events, mut rx) = Events::channel();
            let state = Arc::new(Mutex::new(State {
                session: "session".into(),
                session_dir: scratch.0.join("projects/demo"),
                ..State::default()
            }));
            let reader = tokio::spawn(pump(
                stdout,
                proc.stdin.clone(),
                state.clone(),
                events,
                tier,
            ));
            let mut backend = Codebuddy { proc, state };
            backend.turn("initial").await.unwrap();
            let mut session_announced = false;
            let mut approval = false;
            let mut withdrawn = false;
            let mut consumed = false;
            let mut file = false;
            let mut unsupported = false;
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    match rx.recv().await.unwrap() {
                        AgentEvent::Session { id, file: path } => {
                            assert_eq!(id, "session");
                            assert_eq!(
                                path.as_deref(),
                                Some(scratch.0.join("projects/demo/session.jsonl").as_path())
                            );
                            session_announced = true;
                        }
                        AgentEvent::Approval(a) => {
                            assert_ne!(tier, Tier::Read);
                            if !approval {
                                approval = true;
                                assert!(matches!(
                                    backend.steer("follow", Some(42)).await.unwrap(),
                                    Steer::Accepted
                                ));
                                a.reply.send(Decision::Approve).unwrap();
                            } else {
                                assert!(a.withdrawn.await.is_ok());
                                withdrawn = true;
                            }
                        }
                        AgentEvent::InputRead(42) => consumed = true,
                        AgentEvent::Blocked(message) if message.contains("not supported") => {
                            unsupported = true
                        }
                        AgentEvent::FileChanged(path) => {
                            assert_eq!(path, "example");
                            file = true;
                        }
                        AgentEvent::TurnEnded {
                            ok, result, usage, ..
                        } => {
                            assert!(ok);
                            assert_eq!(result, "done");
                            assert_eq!(usage.unwrap()["input_tokens"], 1);
                            break;
                        }
                        AgentEvent::Exited(_) => panic!("fixture exited before result"),
                        _ => {}
                    }
                }
            })
            .await
            .unwrap();
            assert!(session_announced);
            assert_eq!(approval, tier != Tier::Read);
            assert_eq!(withdrawn, approval);
            assert_eq!(consumed, approval);
            assert_eq!(file, tier != Tier::Read);
            assert!(unsupported);
            backend.interrupt().await.unwrap();
            assert!(backend.proc.child.wait().await.unwrap().success());
            reader.await.unwrap();
            let log = std::fs::read_to_string(trace).unwrap();
            assert!(!log.contains("fixture-token"));
            assert!(log.contains("can_use_tool"));
        }
    }

    #[test]
    fn tier_session_and_model_arguments() {
        let mut spec = StartSpec {
            task_id: "fixture".into(),
            agent: Agent::Codebuddy,
            tier: Tier::Read,
            cwd: ".".into(),
            model: Some("custom".into()),
            effort: Some("medium".into()),
            env: vec![],
            resume: None,
            resume_file: None,
            trace: None,
        };
        let read = arguments(&spec, "abc");
        for pair in [
            ["--permission-mode", "default"],
            ["--session-id", "abc"],
            ["--model", "custom"],
            ["--effort", "medium"],
            [
                "--tools",
                "Read,Glob,Grep,LS,NotebookRead,WebFetch,WebSearch,LSP,Bash,PowerShell",
            ],
            ["--allowedTools", "Bash(axiopera *)"],
            ["Bash(axiopera *)", "PowerShell(axiopera *)"],
            ["--mcp-config", r#"{"mcpServers":{}}"#],
        ] {
            assert!(read.windows(2).any(|w| w == pair));
        }
        spec.resume = Some("abc".into());
        for (tier, mode) in [(Tier::Work, "auto"), (Tier::Full, "bypassPermissions")] {
            spec.tier = tier;
            let args = arguments(&spec, "abc");
            assert!(args.windows(2).any(|w| w == ["--permission-mode", mode]));
            assert!(args.windows(2).any(|w| w == ["--resume", "abc"]));
            assert!(
                args.windows(2)
                    .any(|w| w == ["--allowedTools", "Bash(axiopera *)"])
            );
            assert!(
                args.windows(2)
                    .any(|w| w == ["Bash(axiopera *)", "PowerShell(axiopera *)"])
            );
            assert!(!args.iter().any(|a| a == "--tools"));
        }
    }

    #[test]
    fn native_session_slugs_preserve_unicode_and_hash_long_names() {
        assert_eq!(slug(r"\\?\C:\Users\my---project\"), "c-Users-my-project");
        assert_eq!(slug(r"\\?\UNC\server\share"), slug(r"\\server\share"));
        assert_eq!(slug("/tmp/a.b//我的项目/"), "tmp-a.b-我的项目");
        let exact = "a".repeat(255);
        assert_eq!(slug(&exact), exact);
        let long = format!("a{}", "界".repeat(90));
        assert_eq!(slug(&long), format!("a{}-lb4pdw", "界".repeat(59)));
        let cwd = if cfg!(windows) {
            PathBuf::from(r"C:\work\proj")
        } else {
            PathBuf::from("/work/proj")
        };
        assert_eq!(
            config_dir(&cwd, &[("CODEBUDDY_CONFIG_DIR".into(), "example".into())]),
            cwd.join("example")
        );
        let abs = cwd.join("abs-config");
        assert_eq!(
            config_dir(
                &cwd,
                &[(
                    "CODEBUDDY_CONFIG_DIR".into(),
                    abs.to_string_lossy().into_owned()
                )]
            ),
            abs
        );
    }

    #[test]
    fn replay_prefers_uuid_and_background_notifications_wake_once() {
        let (events, mut rx) = Events::channel();
        let mut s = State {
            session: "s1".into(),
            session_reported: true,
            ..State::default()
        };
        for id in [1, 2] {
            s.inputs.push_back(Input {
                uuid: Some(id.to_string()),
                receipt: Some(id),
                text: "same".into(),
            });
        }
        let mut replay = json!({"uuid":"2","message":{"content":[{"type":"text","text":"same"}]}});
        s.replay(&replay, &events);
        replay["uuid"] = Value::Null;
        s.replay(&replay, &events);
        assert!(matches!(rx.try_recv(), Ok(AgentEvent::InputRead(2))));
        assert!(matches!(rx.try_recv(), Ok(AgentEvent::InputRead(1))));
        for id in ["one", "two", "three", "one"] {
            s.system(&json!({"subtype":"task_started","task_id":id}), &events);
        }
        s.system(
            &json!({"subtype":"task_updated","task_id":"one","status":"failed"}),
            &events,
        );
        // Terminal status inside patch.status (including stopped) without task_notification.
        s.system(
            &json!({"subtype":"task_updated","task_id":"three","patch":{"status":"stopped"}}),
            &events,
        );
        assert_eq!(s.background.len(), 1);
        // Follow-up turn emits init -> task_updated(completed) -> task_notification; busy stays true.
        s.system(&json!({"subtype":"init","model":"native"}), &events);
        assert!(s.active);
        s.system(
            &json!({"subtype":"task_updated","task_id":"two","status":"completed"}),
            &events,
        );
        assert!(s.active && s.background.is_empty());
        for _ in 0..2 {
            s.system(
                &json!({"subtype":"task_notification","task_id":"two"}),
                &events,
            );
        }
        assert!(s.background.is_empty() && s.active);
        assert!(matches!(rx.try_recv(), Ok(AgentEvent::Model { .. })));
        assert!(matches!(rx.try_recv(), Ok(AgentEvent::TurnStarted)));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn edit_tools_record_file_changed_only_after_successful_tool_result() {
        let (events, mut rx) = Events::channel();
        let mut s = State::default();
        s.on_assistant(
            &json!([
                {"type":"tool_use","id":"w1","name":"Write","input":{"file_path":"denied.rs"}},
                {"type":"tool_use","id":"w2","name":"Edit","input":{"file_path":"ok.rs"}}
            ]),
            &events,
        );
        s.on_tool_results(
            &json!([
                {"type":"tool_result","tool_use_id":"w1","is_error":true},
                {"type":"tool_result","tool_use_id":"w2","is_error":false}
            ]),
            &events,
        );
        let mut changed = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            if let AgentEvent::FileChanged(p) = ev {
                changed.push(p);
            }
        }
        assert_eq!(changed, ["ok.rs"]);
    }

    #[test]
    fn steer_status_and_one_shot_permissions() {
        assert!(matches!(
            steer_result(
                &json!({"subtype":"success","response":{"steered":false,"reason":"idle"}})
            ),
            Ok(Steer::NoActiveTurn)
        ));
        assert!(matches!(
            steer_result(&json!({"subtype":"success","response":{"steered":true}})),
            Ok(Steer::Accepted)
        ));
        assert!(steer_result(&json!({"subtype":"error"})).is_err());
        let input = json!({"command":"example"});
        assert_eq!(
            decision_payload(Decision::Approve, input.clone()),
            json!({"allowed":true,"updatedInput":input})
        );
        assert_eq!(
            decision_payload(Decision::Deny("no".into()), input),
            json!({"allowed":false,"reason":"no"})
        );
    }
}
