//! A per-task DSH Web profile overlay. Only the injected plugin speaks RPC to us.
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio::time::timeout;

use super::models::Catalog;
use super::rpc::{Incoming, Rpc};
use super::{AgentEvent, Events, Proc, SessionTakenOver, StartSpec, Steer, TempFile};
use crate::{identity, ipc::Tier, paths};

fn preset(tier: Tier) -> Result<&'static str> {
    match tier {
        Tier::Read => Ok("read-only"),
        Tier::Full => Ok("danger-full-access"),
        Tier::Work => anyhow::bail!("DSH supports --tier read and --tier full"),
    }
}

fn home(spec: &StartSpec) -> Result<&Path> {
    spec.env
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(paths::HOME_VAR))
        .map(|(_, v)| Path::new(v))
        .context("missing Axiopera home")
}

fn overlay(plugin: &str, task: Option<&StartSpec>) -> Result<Value> {
    let mut insert = Vec::new();
    if let Some(spec) = task {
        let mut args = vec![
            "--caller".into(),
            format!("task:{}", spec.task_id),
            "mcp".into(),
        ];
        if spec.tier == Tier::Read {
            args.extend([
                "--list-root".into(),
                spec.cwd.display().to_string(),
                "--search-workspace".into(),
            ]);
        }
        insert.push(json!({
            "id":"axiopera-channel", "name":"@deepseek-ai/dsh-mcp-client",
            "config":{
                "serverName":"axiopera", "transport":"stdio",
                "command":std::env::current_exe()?, "args":args,
                "env":{(paths::HOME_VAR): home(spec)?, (identity::TASK_VAR): spec.task_id},
                "failOnStartupError":true, "startupTimeoutMs":10000,
            }
        }));
    }
    insert.push(json!({"id":"axiopera-managed", "name":plugin}));
    // Omit the browser launcher and both consumers of its webApp service.
    // DSH can otherwise open a browser even with --no-open and printUrl=false.
    Ok(json!([
        {"id":"config-editor","disabled":true},
        {"id":"settings","disabled":true},
        {"id":"session-title-llm","disabled":true},
        {"id":"schedule","disabled":true},
        {"id":"mcp-manager","disabled":true},
        {"id":"mcp-account","disabled":true},
        {"id":"axiopera-host","disabled":true},
        {"id":"ui-cua","config":{"enabled":false}},
        {"id":"web-runtime","disabled":true,"config":{"openBrowser":false,"printUrl":false}},
        {"id":"harness-dev-context","disabled":true},
        {"id":"remote-connection","disabled":true},
        {"id":"webserver","config":{"host":"127.0.0.1","port":0}},
        {"insert":insert}
    ]))
}

struct Connection {
    proc: Proc,
    rpc: Rpc,
    incoming: mpsc::UnboundedReceiver<Incoming>,
    files: [TempFile; 2],
}

fn connect(
    exe: &Path,
    cwd: &Path,
    env: &[(String, String)],
    task: Option<&StartSpec>,
) -> Result<Connection> {
    let plugin = TempFile::create("dsh", "mjs", include_bytes!("dsh.mjs"))?;
    let url = reqwest::Url::from_file_path(&plugin.0)
        .map_err(|_| anyhow::anyhow!("invalid DSH plugin path"))?;
    let patch = TempFile::create(
        "dsh",
        "yml",
        &serde_json::to_vec(&overlay(url.as_str(), task)?)?,
    )?;
    let args = [
        "--profile".into(),
        "web".into(),
        "--patch".into(),
        patch.0.display().to_string(),
        "--host".into(),
        "127.0.0.1".into(),
        "--port".into(),
        "0".into(),
        "--no-open".into(),
    ];
    let mut env = env.to_vec();
    env.retain(|(key, _)| !key.eq_ignore_ascii_case("DSH_PERMISSION_MODE"));
    if let Some(spec) = task {
        env.push(("DSH_PERMISSION_MODE".into(), preset(spec.tier)?.into()));
    }
    let trace = task.and_then(|spec| spec.trace.as_deref());
    let (proc, stdout) = if exe.extension().is_some_and(|ext| ext == "js") {
        super::spawn_node(exe, &args, cwd, &env, trace)?
    } else {
        Proc::spawn_with(exe, &args, cwd, &env, trace)?
    };
    let (rpc, incoming) = Rpc::start_prefixed(stdout, proc.stdin.clone(), "axiopera:");
    Ok(Connection {
        proc,
        rpc,
        incoming,
        files: [patch, plugin],
    })
}

pub(super) async fn query(
    exe: &Path,
    cwd: &Path,
    env: &[(String, String)],
    limit: Duration,
) -> Result<Catalog> {
    let Connection {
        mut proc,
        rpc,
        files: _files,
        ..
    } = connect(exe, cwd, env, None)?;
    let data = timeout(limit, rpc.call("catalog", Value::Null))
        .await
        .context("DSH model discovery timed out")??;
    proc.stdin.close().await;
    let _ = timeout(Duration::from_secs(3), proc.child.wait()).await;
    Ok(serde_json::from_value(data)?)
}

pub struct Dsh {
    pub proc: Proc,
    rpc: Rpc,
    active: Arc<AtomicBool>,
    _files: [TempFile; 2],
}

impl Dsh {
    pub async fn start(spec: &StartSpec, exe: &Path, events: Events) -> Result<Self> {
        let Connection {
            proc,
            rpc,
            incoming,
            files,
        } = connect(exe, &spec.cwd, &spec.env, Some(spec))?;
        let checkpoint = home(spec)?
            .join("tasks")
            .join(&spec.task_id)
            .join("dsh-seq");
        let options = json!({
            "preset":preset(spec.tier)?, "instructions":super::protocol_text(spec),
            "model":spec.model, "effort":spec.effort, "resume":spec.resume,
            "checkpoint":checkpoint, "prefix":format!("axiopera:{}:",spec.task_id),
        });
        let data = timeout(Duration::from_secs(45), rpc.call("open", options))
            .await
            .context("DSH startup timed out. Check the Web profile and DSH version.")??;
        if data["takenOver"] == true {
            return Err(SessionTakenOver.into());
        }
        let id = data["session"]
            .as_str()
            .context("missing DSH session ID")?
            .to_owned();
        let _ = events.send(AgentEvent::Session { id, file: None });
        super::report_settings(&events, data["model"].as_str(), data["effort"].as_str());
        let active = Arc::new(AtomicBool::new(false));
        tokio::spawn(reader(incoming, events, active.clone()));
        Ok(Self {
            proc,
            rpc,
            active,
            _files: files,
        })
    }

    pub async fn turn(&mut self, text: &str) -> Result<()> {
        self.active.store(true, Ordering::Release);
        let accepted = self.rpc.call("prompt", json!({"text":text})).await?;
        ensure!(accepted == true, "DSH did not accept the task input");
        Ok(())
    }

    pub async fn steer(&mut self, text: &str, id: Option<u64>) -> Result<Steer> {
        if !self.busy() {
            return Ok(Steer::NoActiveTurn);
        }
        let accepted = self
            .rpc
            .call("prompt", json!({"text":text,"steer":true,"id":id}))
            .await?;
        Ok(if accepted == true {
            Steer::Accepted
        } else {
            Steer::NoActiveTurn
        })
    }

    pub async fn interrupt(&mut self) -> Result<()> {
        self.rpc.call("cancel", Value::Null).await?;
        Ok(())
    }

    pub fn busy(&self) -> bool {
        self.active.load(Ordering::Acquire)
    }
}

#[derive(Default)]
struct Output {
    text: String,
    usage: Option<Value>,
}

impl Output {
    fn event(&mut self, method: &str, params: &Value) -> Option<AgentEvent> {
        let field = |key: &str| params[key].as_str().unwrap_or("").to_string();
        match method {
            "input" => Some(AgentEvent::InputRead(params["id"].as_u64()?)),
            "message" => {
                if let Some(usage) = params["usage"].as_object() {
                    let total = self.usage.get_or_insert_with(|| json!({}));
                    for key in [
                        "inputTokens",
                        "outputTokens",
                        "totalTokens",
                        "cacheReadTokens",
                        "cacheWriteTokens",
                    ] {
                        if let Some(count) = usage.get(key).and_then(Value::as_u64) {
                            total[key] = json!(
                                total[key]
                                    .as_u64()
                                    .unwrap_or_default()
                                    .saturating_add(count)
                            );
                        }
                    }
                }
                let text = field("text");
                if text.is_empty() {
                    return None;
                }
                self.text.clone_from(&text);
                Some(AgentEvent::Said(text))
            }
            "tool" => Some(AgentEvent::Tool {
                id: super::nonempty(params["id"].as_str()),
                name: field("name"),
                detail: super::clip(&field("detail"), 300),
            }),
            "file" => Some(AgentEvent::FileChanged(field("path"))),
            "blocked" => Some(AgentEvent::Blocked(format!(
                "{}: {}",
                field("toolName"),
                super::REFUSED
            ))),
            "failed" => Some(AgentEvent::Exited(field("message"))),
            "end" => {
                let reason = field("reason");
                let ok = reason == "completed";
                let error = (!ok).then(|| {
                    let code = field("code");
                    format!(
                        "DSH turn ended: {reason}{}",
                        if code.is_empty() {
                            String::new()
                        } else {
                            format!(" ({code})")
                        }
                    )
                });
                Some(AgentEvent::TurnEnded {
                    ok,
                    result: std::mem::take(&mut self.text),
                    error,
                    usage: self.usage.take(),
                })
            }
            _ => None,
        }
    }
}

async fn reader(
    mut incoming: mpsc::UnboundedReceiver<Incoming>,
    events: Events,
    active: Arc<AtomicBool>,
) {
    let mut output = Output::default();
    while let Some(frame) = incoming.recv().await {
        let Incoming::Notification { method, params } = frame else {
            continue;
        };
        if method == "progress" {
            events.progress();
        } else if let Some(event) = output.event(&method, &params) {
            if matches!(event, AgentEvent::TurnEnded { .. }) {
                active.store(false, Ordering::Release);
            }
            let _ = events.send(event);
        }
    }
    let _ = events.send(AgentEvent::Exited("DSH process closed".into()));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn web_overlay_never_starts_a_browser_or_a_host_watcher() {
        let patch = overlay("file:///bridge.mjs", None).unwrap();
        let rows = patch.as_array().unwrap();
        let row = |id: &str| rows.iter().find(|p| p["id"] == id).unwrap();
        for id in [
            "web-runtime",
            "remote-connection",
            "harness-dev-context",
            "axiopera-host",
            "schedule",
            "mcp-manager",
        ] {
            assert_eq!(row(id)["disabled"], true);
        }
        assert_eq!(row("web-runtime")["config"]["openBrowser"], false);
        assert_eq!(
            row("webserver")["config"],
            json!({"host":"127.0.0.1","port":0})
        );
        assert_eq!(rows.last().unwrap()["insert"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn only_explicit_read_and_full_have_dsh_presets() {
        assert_eq!(preset(Tier::Read).unwrap(), "read-only");
        assert_eq!(preset(Tier::Full).unwrap(), "danger-full-access");
        assert!(preset(Tier::Work).is_err());
    }

    #[test]
    fn only_read_tasks_get_workspace_mcp_queries() {
        let mut spec = StartSpec {
            task_id: "child".into(),
            agent: crate::ipc::Agent::Dsh,
            tier: Tier::Read,
            cwd: "a project".into(),
            model: None,
            effort: None,
            env: vec![(paths::HOME_VAR.into(), r"C:\test path".into())],
            resume: None,
            resume_file: None,
            trace: None,
        };
        for tier in [Tier::Read, Tier::Full] {
            spec.tier = tier;
            let patch = overlay("file:///bridge.mjs", Some(&spec)).unwrap();
            let mcp = &patch.as_array().unwrap().last().unwrap()["insert"][0]["config"];
            assert_eq!(mcp["env"][paths::HOME_VAR], r"C:\test path");
            assert_eq!(mcp["env"][identity::TASK_VAR], "child");
            let mut args = vec!["--caller", "task:child", "mcp"];
            if tier == Tier::Read {
                args.extend(["--list-root", "a project", "--search-workspace"]);
            }
            assert_eq!(mcp["args"], json!(args));
        }
    }

    #[test]
    fn background_wake_replaces_the_early_answer_and_preserves_usage() {
        let mut output = Output::default();
        assert!(matches!(
            output.event("input", &json!({"id":23})),
            Some(AgentEvent::InputRead(23))
        ));
        for text in ["early", "final"] {
            let msg = json!({"text":text, "usage":{"outputTokens": 5}});
            assert!(matches!(output.event("message",&msg),Some(AgentEvent::Said(s)) if s==text));
        }
        let event = output.event("end", &json!({"reason":"completed"}));
        assert!(
            matches!(event,Some(AgentEvent::TurnEnded {ok:true,result,usage:Some(usage),..}) if result=="final" && usage["outputTokens"]==10)
        );
        let failed = output.event("end", &json!({"reason":"error","code":"PROVIDER_ERROR"}));
        assert!(
            matches!(failed, Some(AgentEvent::TurnEnded {ok:false,result,error:Some(message),usage:None}) if result.is_empty() && message.contains("PROVIDER_ERROR"))
        );
    }
}
