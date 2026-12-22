//! A host Codex session, reached through the user's shared Codex app-server daemon, which the
//! interactive Codex uses by default, or through a private app-server for sessions the daemon
//! does not have. `codex app-server proxy` relays bytes to the daemon's control socket, which
//! speaks JSON-RPC over WebSocket; a private `codex app-server` speaks it in lines on stdio.

use std::path::Path;
use std::process::Stdio;

use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

pub struct Remote {
    _child: Child,
    stdin: ChildStdin,
    stdout: ChildStdout,
    buf: Vec<u8>,
    /// Through the shared daemon rather than a private app-server.
    shared: bool,
    tool_output: bool,
    next: u64,
    /// A message went out and was not refused.
    sent: bool,
}

impl Remote {
    /// `codex_home` locates the daemon; `None` means Codex's default.
    pub async fn connect(exe: &Path, codex_home: Option<&Path>) -> Result<Remote> {
        let mut r = Remote::spawn(exe, codex_home, &["app-server", "proxy"], true)?;
        let key = base64(&uuid::Uuid::new_v4().into_bytes());
        r.stdin
            .write_all(
                format!(
                    "GET / HTTP/1.1\r\nHost: localhost\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
                     Sec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\r\n"
                )
                .as_bytes(),
            )
            .await?;
        let end = loop {
            if let Some(i) = r.buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break i + 4;
            }
            r.read_more().await?;
        };
        let head: Vec<u8> = r.buf.drain(..end).collect();
        if !head.starts_with(b"HTTP/1.1 101") {
            bail!("the Codex daemon refused the connection");
        }
        r.initialize().await?;
        Ok(r)
    }

    /// An app-server of its own on the Codex home's data, which reads any stored session and
    /// writes its queue, but runs none.
    pub async fn private(exe: &Path, codex_home: Option<&Path>) -> Result<Remote> {
        let mut r = Remote::spawn(exe, codex_home, &["app-server"], false)?;
        r.initialize().await?;
        Ok(r)
    }

    fn spawn(exe: &Path, codex_home: Option<&Path>, args: &[&str], shared: bool) -> Result<Remote> {
        let mut cmd = Command::new(exe);
        cmd.args(args);
        match codex_home {
            Some(home) => cmd.env("CODEX_HOME", home),
            None => cmd.env_remove("CODEX_HOME"),
        };
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        // The daemon has no console; without this Windows opens a window for the child.
        #[cfg(windows)]
        cmd.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
        let mut child = cmd
            .spawn()
            .with_context(|| format!("starting `codex {}`", args.join(" ")))?;
        Ok(Remote {
            stdin: child.stdin.take().unwrap(),
            stdout: child.stdout.take().unwrap(),
            _child: child,
            buf: Vec::new(),
            shared,
            tool_output: false,
            next: 0,
            sent: false,
        })
    }

    async fn initialize(&mut self) -> Result<()> {
        // The queue and, on Codex 0.150, thread/turns/list require the experimental API.
        let params = json!({
            "clientInfo": {"name": "axiopera", "version": env!("CARGO_PKG_VERSION")},
            "capabilities": {"experimentalApi": true},
        });
        let server = self.call("initialize", params).await?;
        self.tool_output = supports_tool_output(&server);
        self.send(json!({"method": "initialized", "params": {}}))
            .await
    }

    /// Whether the session is open in the daemon. A closed one must not be messaged: that
    /// would run a turn nobody watches.
    pub async fn is_open(&mut self, thread: &str) -> Result<bool> {
        let mut cursor = Value::Null;
        loop {
            let page = self
                .call("thread/loaded/list", json!({"cursor": cursor}))
                .await?;
            let ids = page["data"].as_array().into_iter().flatten();
            if ids.filter_map(Value::as_str).any(|id| id == thread) {
                return Ok(true);
            }
            cursor = page["nextCursor"].clone();
            if cursor.is_null() {
                return Ok(false);
            }
        }
    }

    pub fn uses_tool_output(&self) -> bool {
        self.tool_output
    }

    /// Codex routes tool output into the running turn or starts one atomically. The batch
    /// name survives a reload, so a lost acknowledgement can be checked without the body.
    pub async fn message(&mut self, thread: &str, text: &str, id: &str) -> Result<&'static str> {
        if self.tool_output {
            self.sent = true;
            self.call(
                "turn/start",
                json!({
                    "threadId": thread, "input": [],
                    "toolOutput": {"namespace": "axiopera", "name": batch_name(id), "output": text},
                }),
            )
            .await?;
            return Ok("sent tool output");
        }
        let input = json!([{"type": "text", "text": text}]);
        let mut last_err = None;
        // The session may start or end a turn between our look and our message.
        for _ in 0..3 {
            let turns = self
                .call(
                    "thread/turns/list",
                    json!({"threadId": thread, "limit": 1, "sortDirection": "desc", "itemsView": "notLoaded"}),
                )
                .await?;
            let last = &turns["data"][0];
            // Cleared again by a refusal.
            self.sent = true;
            let sent = if last["status"] == "inProgress" {
                self.call(
                    "turn/steer",
                    json!({
                        "threadId": thread, "expectedTurnId": last["id"], "input": input,
                        "clientUserMessageId": id,
                    }),
                )
                .await
                .map(|_| "steered into its running turn")
            } else {
                self.call(
                    "turn/start",
                    json!({"threadId": thread, "input": input, "clientUserMessageId": id}),
                )
                .await
                .map(|_| "started a turn")
            };
            match sent {
                Ok(how) => return Ok(how),
                Err(e) if self.sent => return Err(e),
                Err(e) => last_err = Some(e),
            }
        }
        Err(last_err.unwrap())
    }

    /// Whether `message` got its message out, even if it then failed waiting for the answer.
    pub fn sent(&self) -> bool {
        self.sent
    }

    /// Check either receipt format, even if the daemon changed versions since the push.
    /// Input to a running turn can take a while to appear in its items.
    pub async fn contains_message(&mut self, thread: &str, id: &str) -> Result<bool> {
        let mut cursor = Value::Null;
        loop {
            let page = self
                .call(
                    "thread/turns/list",
                    json!({
                        "threadId": thread, "limit": 20, "sortDirection": "desc",
                        "itemsView": "full", "cursor": cursor,
                    }),
                )
                .await?;
            let turns = page["data"]
                .as_array()
                .context("thread/turns/list omitted data")?;
            if turns.iter().any(|t| !t["items"].is_array()) {
                bail!("thread/turns/list omitted full items");
            }
            if turns.iter().any(|t| has_message(t, id)) {
                return Ok(true);
            }
            cursor = page["nextCursor"].clone();
            if cursor.is_null() {
                return Ok(false);
            }
        }
    }

    /// Whether a long-lived client serves the session's queue. Sessions of app-server clients,
    /// such as the Codex app and the IDE extension, report `vscode`. `codex exec` quits after
    /// its turn, so a message queued for it would fire whenever the session is next opened. The
    /// terminal Codex normally runs on the shared daemon and is not tried outside it.
    pub async fn serves_queue(&mut self, thread: &str) -> Result<bool> {
        let t = self
            .call("thread/read", json!({"threadId": thread}))
            .await?;
        let t = &t["thread"];
        if t["source"] != "vscode" || t["ephemeral"] == true {
            return Ok(false);
        }
        // Fails where this Codex has no queue.
        self.call("thread/queue/list", json!({"threadId": thread, "limit": 1}))
            .await?;
        Ok(true)
    }

    /// Queue a message for the session's next turn; returns the ID it has in the queue. `id` goes
    /// with it as its `clientUserMessageId`.
    pub async fn enqueue(&mut self, thread: &str, text: &str, id: &str) -> Result<String> {
        let added = self
            .call(
                "thread/queue/add",
                json!({
                    "threadId": thread,
                    "input": [{"type": "text", "text": text}],
                    "clientUserMessageId": id,
                }),
            )
            .await?;
        added["queuedSubmission"]["id"]
            .as_str()
            .map(str::to_string)
            .context("thread/queue/add omitted the ID")
    }

    /// Whether a queued message still waits to start a turn.
    pub async fn queued(&mut self, thread: &str, id: &str) -> Result<bool> {
        let mut cursor = Value::Null;
        loop {
            let page = self
                .call(
                    "thread/queue/list",
                    json!({"threadId": thread, "cursor": cursor}),
                )
                .await?;
            let items = page["data"].as_array().into_iter().flatten();
            if items.filter_map(|s| s["id"].as_str()).any(|s| s == id) {
                return Ok(true);
            }
            cursor = page["nextCursor"].clone();
            if cursor.is_null() {
                return Ok(false);
            }
        }
    }

    /// Returns whether it was still queued.
    pub async fn dequeue(&mut self, thread: &str, id: &str) -> Result<bool> {
        let r = self
            .call(
                "thread/queue/delete",
                json!({"threadId": thread, "queuedSubmissionId": id}),
            )
            .await?;
        r["deleted"]
            .as_bool()
            .context("thread/queue/delete omitted its deletion status")
    }

    /// Delete keys from the user's `config.toml`, editing it the way Codex itself does.
    pub async fn clear_config(&mut self, key_paths: &[String]) -> Result<()> {
        let edits: Vec<Value> = key_paths
            .iter()
            .map(|k| json!({"keyPath": k, "value": null, "mergeStrategy": "replace"}))
            .collect();
        self.call("config/batchWrite", json!({"edits": edits}))
            .await?;
        Ok(())
    }

    async fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        self.next += 1;
        let id = self.next;
        self.send(json!({"id": id, "method": method, "params": params}))
            .await?;
        loop {
            let m = self.recv().await?;
            // Notifications and the daemon's own requests carry a method; replies do not.
            if m["id"] != json!(id) || m.get("method").is_some() {
                continue;
            }
            if let Some(e) = m.get("error") {
                if matches!(method, "turn/steer" | "turn/start") {
                    self.sent = false;
                }
                bail!("{method}: {}", e["message"].as_str().unwrap_or("failed"));
            }
            return Ok(m["result"].clone());
        }
    }

    async fn send(&mut self, message: Value) -> Result<()> {
        let text = message.to_string();
        if self.shared {
            return self.send_frame(0x1, text.as_bytes()).await;
        }
        self.stdin.write_all(format!("{text}\n").as_bytes()).await?;
        self.stdin.flush().await?;
        Ok(())
    }

    async fn send_frame(&mut self, opcode: u8, data: &[u8]) -> Result<()> {
        let mut frame = vec![0x80 | opcode];
        match data.len() {
            n if n < 126 => frame.push(0x80 | n as u8),
            n if n <= u16::MAX as usize => {
                frame.push(0x80 | 126);
                frame.extend((n as u16).to_be_bytes());
            }
            n => {
                frame.push(0x80 | 127);
                frame.extend((n as u64).to_be_bytes());
            }
        }
        // Client frames must be masked.
        let mask = uuid::Uuid::new_v4().into_bytes();
        frame.extend(&mask[..4]);
        frame.extend(data.iter().enumerate().map(|(i, b)| b ^ mask[i % 4]));
        self.stdin.write_all(&frame).await?;
        self.stdin.flush().await?;
        Ok(())
    }

    async fn recv(&mut self) -> Result<Value> {
        if !self.shared {
            loop {
                if let Some(i) = self.buf.iter().position(|b| *b == b'\n') {
                    let line: Vec<u8> = self.buf.drain(..=i).collect();
                    return serde_json::from_slice(&line).map_err(|e| anyhow!(e));
                }
                self.read_more().await?;
            }
        }
        let mut message = Vec::new();
        loop {
            self.fill(2).await?;
            let fin = self.buf[0] & 0x80 != 0;
            let opcode = self.buf[0] & 0x0F;
            let (start, len) = match self.buf[1] & 0x7F {
                126 => {
                    self.fill(4).await?;
                    (4, u16::from_be_bytes([self.buf[2], self.buf[3]]) as usize)
                }
                127 => {
                    self.fill(10).await?;
                    (10, u64::from_be_bytes(self.buf[2..10].try_into()?) as usize)
                }
                n => (2, n as usize),
            };
            self.fill(start + len).await?;
            let payload: Vec<u8> = self.buf.drain(..start + len).skip(start).collect();
            match opcode {
                0x8 => bail!("the Codex daemon closed the connection"),
                0x9 => self.send_frame(0xA, &payload).await?,
                0xA => {}
                _ => {
                    message.extend(payload);
                    if fin {
                        return serde_json::from_slice(&message).map_err(|e| anyhow!(e));
                    }
                }
            }
        }
    }

    async fn fill(&mut self, n: usize) -> Result<()> {
        while self.buf.len() < n {
            self.read_more().await?;
        }
        Ok(())
    }

    async fn read_more(&mut self) -> Result<()> {
        let mut chunk = [0u8; 8192];
        let n = self.stdout.read(&mut chunk).await?;
        if n == 0 {
            if self.shared {
                bail!("the Codex daemon is not running");
            }
            bail!("the Codex app-server exited");
        }
        self.buf.extend_from_slice(&chunk[..n]);
        Ok(())
    }
}

// Older daemons can ignore toolOutput while accepting an empty turn. Check the server's
// version before sending, since the proxy executable may already have been upgraded.
fn supports_tool_output(server: &Value) -> bool {
    server["userAgent"]
        .as_str()
        .and_then(|ua| ua.split_ascii_whitespace().next())
        .and_then(|product| product.rsplit_once('/'))
        .is_some_and(|(_, version)| super::at_least(version, (0, 151, 0)))
}

fn batch_name(id: &str) -> String {
    format!("batch_{}", id.strip_prefix("axiopera:").unwrap_or(id))
}

fn has_message(turn: &Value, id: &str) -> bool {
    turn["items"].as_array().into_iter().flatten().any(|item| {
        (item["type"] == "functionCallOutput"
            && item["namespace"] == "axiopera"
            && item["name"] == batch_name(id))
            || (item["type"] == "userMessage" && item["clientId"] == id)
    })
}

fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = (b[0] as u32) << 16 | (b[1] as u32) << 8 | b[2] as u32;
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(ALPHABET[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    #[test]
    fn tool_output_requires_a_known_capable_daemon() {
        use serde_json::json;
        for (agent, expected) in [
            ("codex-tui/0.150.0 (Windows 10.0.0) axiopera/0.179.0", false),
            ("codex-tui/0.151.0 (Windows 10.0.0)", true),
            ("axiopera/0.179.0", true),
            ("codex/1.0.0", true),
            ("codex/unknown", false),
            ("", false),
        ] {
            assert_eq!(
                super::supports_tool_output(&json!({"userAgent": agent})),
                expected,
                "{agent}"
            );
        }
        assert!(!super::supports_tool_output(&json!({})));
    }

    #[test]
    fn receipt_matches_only_our_tool_output_or_the_legacy_message_id() {
        use serde_json::json;
        let id = "axiopera:123abc456def";
        let turn = json!({"items": [
            {"type": "agentMessage", "id": id, "text": id},
            {"type": "functionCall", "namespace": "axiopera", "name": "batch_123abc456def"},
            {"type": "functionCallOutput", "namespace": "other", "name": "batch_123abc456def"},
            {"type": "functionCallOutput", "namespace": "axiopera", "name": "batch_other", "output": id},
            {"type": "userMessage", "clientId": null, "content": [{"text": id}]},
            {"type": "userMessage", "clientId": "axiopera:other", "content": [{"text": "result"}]}
        ]});
        assert!(!super::has_message(&turn, id));
        let turn = json!({"items": [
            {"type": "functionCallOutput", "namespace": "axiopera", "name": "batch_123abc456def"}
        ]});
        assert!(super::has_message(&turn, id));
        let turn = json!({"items": [
            {"type": "userMessage", "clientId": id, "content": [{"text": "result"}]}
        ]});
        assert!(super::has_message(&turn, id));
    }

    #[test]
    fn base64_matches_rfc4648() {
        assert_eq!(super::base64(b"f"), "Zg==");
        assert_eq!(super::base64(b"fo"), "Zm8=");
        assert_eq!(super::base64(b"foo"), "Zm9v");
        assert_eq!(super::base64(b"foobar"), "Zm9vYmFy");
    }
}
