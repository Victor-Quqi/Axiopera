"""Exercise a real DSH Web profile against a loopback model. Pass the path to dsh or its bin.js."""

import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

from probe import AXIOPERA


def exercise(root, dsh):
    cwd, data, home = (root / name for name in ("work", "axiopera", "dsh"))
    profile = home / "profiles/web"
    for directory in (cwd, data, profile):
        directory.mkdir(parents=True)
    env = {k: os.environ[k] for k in ("PATH", "SYSTEMROOT", "WINDIR", "COMSPEC", "PATHEXT", "PROGRAMFILES",
                                      "SYSTEMDRIVE", "PROCESSOR_ARCHITECTURE", "PSModulePath", "OS") if k in os.environ}
    env.update({k: str(root) for k in ("HOME", "USERPROFILE", "APPDATA", "LOCALAPPDATA", "XDG_CONFIG_HOME", "TMP", "TEMP")})
    env.update(AXIOPERA_HOME=str(data), DSH_HOME=str(home), DSH_TELEMETRY_DISABLED="1",
               NO_PROXY="localhost,127.0.0.1", AXP_FIXTURE_KEY="fixture")
    # Intercept the Web runtime's URL handoff before it reaches the desktop.
    guard = root / "guard.cjs"
    guard.write_text("""
const child = require("node:child_process");
const spawn = child.spawn;
child.spawn = function(file, args, ...rest) {
  if (Array.isArray(args) && args.includes("--eval") && args.some(x => /^https?:/.test(x))) {
    require("node:fs").writeFileSync(require("node:path").join(__dirname, "handoff"), "blocked");
    throw Error("DSH tried to open the browser");
  }
  return spawn.call(this, file, args, ...rest);
};
require("node:module").syncBuiltinESMExports();
""", encoding="utf-8")
    env["NODE_OPTIONS"] = f'--require="{guard.as_posix()}"'
    (data / "config.toml").write_text(f"[agents.dsh]\npath = {json.dumps(str(dsh))}\n", encoding="utf-8")
    (cwd / "probe.txt").write_text("READ-MARKER\n", encoding="utf-8")
    shell = "pwsh" if os.name == "nt" else "bash"
    pause = "Start-Sleep -Seconds" if os.name == "nt" else "sleep"
    echo = "Write-Output" if os.name == "nt" else "echo"
    write = ("write", {"file_path": "write.txt", "content": "WRITE-MARKER"})

    def command(text, **extra):
        return shell, {"command": text, "description": "local fixture", **extra}

    denied = command("echo unsafe > unexpected.txt")
    script = {
        "READ": [("read", {"file_path": "probe.txt"}), write, denied, ("mcp__axiopera__ask", {"question": "Probe question?"}), "ASKED"],
        "REPLY": [("mcp__axiopera__answers", {}), "ACK"],
        "FULL": [write, command(f"{echo} SHELL-MARKER"), "FULL-DONE"],
        "STEER": [("read", {"file_path": "probe.txt"}), "UNEXPECTED"],
        "DURING": ["STEER-DONE"],
        "BG": [command(f"{pause} 3; {echo} JOB-MARKER", run_in_background=True), "EARLY", "BG-DONE"],
        "STOP": [command(f"{pause} 7; echo late > late.txt", run_in_background=True), "STOPPED"],
        "COLD": [("read", {"file_path": "write.txt"}), denied, "COLD-DONE"],
    }
    requests = {stage: [] for stage in script}
    held = {stage: (threading.Event(), threading.Event()) for stage in ("STEER", "STOP")}

    class Model(BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass

        def do_POST(self):
            req = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            user = [m["content"] for m in req["messages"] if m["role"] == "user"]
            stage = re.findall(r"DSH-PROBE-([A-Z]+)", str(user))[-1]
            n = len(requests[stage])
            requests[stage].append(req)
            if (stage, n) in (("STEER", 0), ("STOP", 1)):
                held[stage][0].set()
                held[stage][1].wait(60)
            response = script[stage][n] if n < len(script[stage]) else "UNEXPECTED"
            delta = {"role": "assistant"}
            reason = "stop"
            if isinstance(response, tuple):
                tool, args = response
                reason = "tool_calls"
                delta["tool_calls"] = [{"index": 0, "id": f"call_{stage}_{n}", "type": "function",
                                        "function": {"name": tool, "arguments": json.dumps(args)}}]
            else:
                delta["content"] = response
            try:
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream")
                self.end_headers()
                for part, end in ((delta, None), ({}, reason)):
                    chunk = {"id": "fixture", "object": "chat.completion.chunk", "created": 1, "model": req["model"],
                             "choices": [{"index": 0, "delta": part, "finish_reason": end}]}
                    self.wfile.write(("data: " + json.dumps(chunk) + "\n\n").encode())
                self.wfile.write(b"data: [DONE]\n\n")
            except OSError:
                pass

    server = ThreadingHTTPServer(("127.0.0.1", 0), Model)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    patch = profile / "cordis.patch.yml"
    fixture = f"""- id: llm-pi-ai
  config:
    providers:
      fixture:
        api: openai-completions
        baseURL: http://127.0.0.1:{server.server_port}/v1
        apiKeyEnv: AXP_FIXTURE_KEY
        models:
          - id: first
          - id: second
            reasoningEfforts:
              high: high
              low: low
- id: agent-default-model
  config:
    provider: fixture
    model: first
"""
    patch.write_text(fixture, encoding="utf-8")

    def cli(*args, check=True):
        p = subprocess.run([AXIOPERA, "--json", "--caller", "manual:dsh-probe", *args], cwd=cwd, env=env,
                           capture_output=True, text=True, encoding="utf-8", timeout=65)
        if check and p.returncode:
            raise RuntimeError(f"{args[0]} failed with exit {p.returncode}")
        return p

    def status():
        return json.loads(cli("status", "probe").stdout)["data"][0]

    def expect(state, turns=0):
        deadline = time.monotonic() + 65
        while time.monotonic() < deadline:
            row = status()
            if row["status"] == state and row["turns"] >= turns:
                return row
            assert row["status"] not in ("failed", "interrupted"), row["status"]
            time.sleep(.2)
        raise TimeoutError(f"expected {state} after {turns} turns")

    def send(stage, tier=None):
        # The result can arrive before the prior process finishes releasing its session.
        for _ in range(40):
            p = cli("send", "probe", *(["--tier", tier] if tier else []), "DSH-PROBE-" + stage, check=False)
            if not p.returncode:
                return
            assert "before changing --tier" in p.stdout + p.stderr, stage
            time.sleep(.2)
        raise TimeoutError("DSH session still releasing")

    def last(stage, index):
        return str(requests[stage][index]["messages"][-1]["content"])

    try:
        for flags in ([], ["--tier", "work"]):
            rejected = cli("spawn", "dsh", *flags, "--name", "probe", "DSH-PROBE-READ", check=False)
            assert rejected.returncode != 0 and "--tier read and --tier full" in rejected.stdout + rejected.stderr
        assert not list((data / "tasks").glob("*/task.json"))
        models = cli("models", "dsh").stdout
        assert "fixture/first" in models and "fixture/second" in models and not any(requests.values())
        cli("spawn", "dsh", "--tier", "read", "--name", "probe", "--model", "fixture/second", "--effort", "high", "DSH-PROBE-READ")
        info = expect("waiting", 1)
        session = info["session"]
        assert info["actual_model"] == "fixture/second" and info["actual_effort"] == "high"
        assert requests["READ"][0]["reasoning_effort"] == "high"
        allowed = {"read", "read_image", "glob", "grep"}
        allowed.update("mcp__axiopera__" + n for n in ("ask", "tell", "answers", "list_directory", "search_workspace"))
        assert {t["function"]["name"] for t in requests["READ"][0]["tools"]} == allowed
        assert "READ-MARKER" in last("READ", 1)
        assert not (cwd / "write.txt").exists() and not (cwd / "unexpected.txt").exists()
        assert "Probe question?" in cli("inbox").stdout
        cli("reply", info["questions"][0]["id"], "DSH-PROBE-REPLY received")
        assert expect("idle", 2)["session"] == session and "received" in last("REPLY", 1)
        print("DSH models, read tools, write/shell refusal and parent Q&A passed")

        rejected = cli("send", "probe", "--tier", "work", "REJECTED-INPUT", check=False)
        assert rejected.returncode != 0 and "--tier read and --tier full" in rejected.stdout + rejected.stderr
        assert status()["tier"] == "read"
        send("FULL", "full")
        info = expect("idle", 3)
        assert (cwd / "write.txt").read_text() == "WRITE-MARKER"
        assert any(Path(f).name == "write.txt" for f in info["changed_files"])
        assert info["session"] == session and info["tier"] == "full"
        assert "SHELL-MARKER" in last("FULL", 2) and "REJECTED-INPUT" not in str(requests["FULL"])
        send("STEER")
        assert held["STEER"][0].wait(45)
        send("DURING")
        held["STEER"][1].set()
        assert expect("idle", 4)["turns"] == 4
        assert len(requests["DURING"]) == 1 and "READ-MARKER" in str(requests["DURING"][0]["messages"])
        events = (data / "tasks" / info["id"] / "events.jsonl").read_text(encoding="utf-8").splitlines()
        assert sum(json.loads(line)["kind"] == "input_read" for line in events) == 1
        assert not any(json.loads(line)["kind"] == "approval_request" for line in events)
        print("DSH work rejection, full edits, shell and steer passed")

        send("BG")
        expect("idle", 5)
        assert "JOB-MARKER" in last("BG", 2)
        assert "BG-DONE" in cli("result", "probe", "--force").stdout
        send("STOP")
        assert held["STOP"][0].wait(45)
        cli("send", "probe", "REVOKED-MARKER")
        cli("cancel", "probe")
        expect("cancelled")
        held["STOP"][1].set()
        cli("daemon", "stop", "--force")
        send("COLD", "read")
        info = expect("idle", 6)
        assert info["session"] == session and info["tier"] == "read"
        assert "WRITE-MARKER" in last("COLD", 1) and "REVOKED-MARKER" not in str(requests["COLD"])
        assert "BG-DONE" in str(requests["COLD"]) and not (cwd / "late.txt").exists()
        assert not (cwd / "unexpected.txt").exists()
        assert patch.read_text(encoding="utf-8") == fixture
        assert not (root / "handoff").exists()
        cli("daemon", "stop", "--force")
        handoff = json.loads(cli("detach", "probe").stdout)["data"]
        assert handoff["session"] == session and handoff["command"] == "dsh --profile web"
        print("DSH background wake, cancellation, cold resume, tier downgrade and detach passed")
    finally:
        for _, release in held.values():
            release.set()
        cli("daemon", "stop", "--force", check=False)
        server.shutdown()
        server.server_close()
        assert not (root / "handoff").exists(), "DSH attempted to open a browser"


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="axiopera-dsh-test-") as directory:
        exercise(Path(directory), Path(sys.argv[1]).resolve(strict=True))
