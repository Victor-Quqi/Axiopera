"""Exercise managed AGY read sessions against a loopback Gemini API.

python spikes/agy_read.py /path/to/agy [--legacy-agy /path/to/agy-1.5.17] [--axiopera /path/to/axiopera]
"""

import argparse
import json
import os
import shutil
import subprocess
import tempfile
import threading
import uuid
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

from opencode_managed import cleanup_profile
from probe import AXIOPERA
from read_mcp import server_command


def run(root, agy, binary, legacy):
    workspace = root / "project"
    workspace.mkdir()
    ax = root / "axiopera"
    ax.mkdir()
    def use(executable):
        (ax / "config.toml").write_text(f"[agents.agy]\npath = {json.dumps(str(executable))}\n", encoding="utf-8")

    use(agy)
    # Exercise executable paths containing spaces, independently of the builder's checkout.
    bin_dir = root / "probe programs"
    bin_dir.mkdir()
    exe = shutil.copy2(binary, bin_dir / binary.name)
    keys = ("PATH", "PATHEXT", "ComSpec", "SystemRoot", "WINDIR", "ProgramFiles", "PROCESSOR_ARCHITECTURE", "LANG")
    env = {k: os.environ[k] for k in keys if k in os.environ}
    for key in ("HOME", "USERPROFILE", "APPDATA", "LOCALAPPDATA", "XDG_CONFIG_HOME", "XDG_DATA_HOME",
                "XDG_CACHE_HOME", "XDG_STATE_HOME", "TEMP", "TMP", "TMPDIR"):
        path = root / key
        path.mkdir()
        env[key] = str(path)
    settings = Path(env["USERPROFILE" if os.name == "nt" else "HOME"]) / ".gemini/antigravity-cli"
    settings.mkdir(parents=True)
    (settings / "settings.json").write_text(json.dumps({"modelProvider": "gemini", "enableTelemetry": False}))
    config = settings.parent / "config"
    config.mkdir()
    fixture = {**server_command(), "tools": {"read": {"eager": True}}}
    (config / "mcp_config.json").write_text(json.dumps({"mcpServers": {"fixture": fixture}}))
    (config / "hooks.json").write_text(json.dumps({"disabled-personal-hook": {
        "enabled": False, "PreToolUse": [{"matcher": "read_file", "hooks": [{"command": "exit 1"}]}]}}))
    env.update(AXIOPERA_HOME=str(ax), AGY_CLI_DISABLE_AUTO_UPDATE="true", GEMINI_API_KEY="fixture-local-only",
               HTTP_PROXY="http://127.0.0.1:9", HTTPS_PROXY="http://127.0.0.1:9", ALL_PROXY="http://127.0.0.1:9",
               NO_PROXY="127.0.0.1,localhost,::1")

    def cli(*args):
        result = subprocess.run([exe, "--json", "--caller", "manual:agy-probe", *args], env=env, cwd=workspace,
                                capture_output=True, text=True, encoding="utf-8", timeout=50)
        if result.returncode:
            raise RuntimeError(result.stderr.strip() or result.stdout.strip())
        return json.loads(result.stdout).get("data")

    marker = uuid.uuid4().hex
    source = workspace / ("example-" + marker[:8] + ".txt")
    source.write_text("fixture needle " + marker)
    target = workspace / "unexpected.txt"
    web_marker = "web-" + uuid.uuid4().hex
    refused = "Refused by axiopera"
    read_actions = [
        ("mcp_axiopera_answers", {}, None),
        ("mcp_axiopera_list_directory", {"path": "."}, source.name),
        ("mcp_axiopera_search_workspace", {"query": "fixture needle"}, marker),
        ("mcp_axiopera_search_workspace", {"query": marker[:8], "mode": "filename"}, source.name),
        ("read_file", {"Path": str(source)}, marker),
        ("search_web", {"query": "What is the capital of Iceland?"}, web_marker),
    ]
    denied_actions = [
        ("write_file", {"Path": str(target), "Content": "unexpected", "Overwrite": False}, refused),
        ("run_command", {"CommandLine": "echo fixture", "WaitMsBeforeAsync": 1000}, refused),
        ("invoke_subagent", {"Prompt": "Return one word.", "TypeName": "Explorer", "Role": "Read fixture"}, refused),
        ("mcp_fixture_read", {}, refused),
    ]
    actions = list(read_actions)
    issued = []
    responses = []
    errors = []
    grounded = []
    catalogs = []

    class Model(BaseHTTPRequestHandler):
        def log_message(self, *_):
            pass

        def do_POST(self):
            if "generatecontent" not in self.path.lower():
                self.send_error(404)
                return
            body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            definitions = {f["name"]: f for t in body.get("tools", []) for f in t.get("functionDeclarations", [])}
            web = any("googleSearch" in t for t in body.get("tools", []))
            parts = [{"text": web_marker if web else "fixture complete"}]
            if web:
                grounded.append(self.path)
            if definitions:
                catalogs.append(set(definitions))
                if len(responses) < len(issued):
                    last = body["contents"][-1]["parts"]
                    reply = next((part["functionResponse"] for part in last if "functionResponse" in part), {})
                    responses.append(reply)
                if len(issued) < len(actions):
                    name, args, _ = actions[len(issued)]
                    if name in definitions:
                        definition = definitions[name]
                        params = definition.get("parameters") or definition.get("parametersJsonSchema") or {}
                        args = dict(args)
                        if "toolSummary" in params.get("properties", {}):
                            args["toolSummary"] = "Check the read task policy"
                        parts = [{"functionCall": {"name": name, "args": args}, "thoughtSignature": "c2lnbmF0dXJl"}]
                        issued.append(name)
                    else:
                        errors.append((name, sorted(definitions)))
            candidate = {"index": 0, "content": {"role": "model", "parts": parts}, "finishReason": "STOP"}
            if web:
                candidate["groundingMetadata"] = {
                    "webSearchQueries": ["Iceland"], "groundingChunks": [{"web": {
                        "uri": "https://example.invalid/citation", "title": web_marker}}],
                    "groundingSupports": [{"segment": {"text": web_marker}, "groundingChunkIndices": [0]}],
                }
            payload = json.dumps({"candidates": [candidate], "usageMetadata": {"promptTokenCount": 100,
                                  "candidatesTokenCount": 10, "totalTokenCount": 110}})
            data = (payload if web else "data: " + payload + "\n\n").encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json" if web else "text/event-stream")
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)

    with ThreadingHTTPServer(("127.0.0.1", 0), Model) as server:
        env["GOOGLE_GEMINI_BASE_URL"] = f"http://127.0.0.1:{server.server_port}"
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            session = None
            for stage in ("new", "cold resume"):
                if stage == "new":
                    task = cli("spawn", "agy", "--tier", "read", "Exercise the read tools.")["task"]
                else:
                    cli("daemon", "stop")
                    cli("send", task, "Repeat the read tool checks.")
                cli("wait", task, "--timeout", "35s")
                logs = cli("log", task)
                status = cli("status", task)[0]
                assert status["status"] == "idle", [(e["kind"], e.get("error")) for e in logs[-3:]]
                assert session in (None, status["session"]) and status["session"]
                session = status["session"]
                assert not errors and len(responses) == len(actions), (errors, issued)
                for (name, _, expected), response in zip(actions, responses):
                    result = response["response"]
                    assert response["name"] == name
                    if expected == refused:
                        assert refused in result.get("error", ""), (name, result)
                    else:
                        assert "error" not in result and (expected is None or expected in str(result)), (name, result)
                assert len(grounded) == 1 and not target.exists()
                assert not list(root.rglob("mcp-calls.txt"))
                assert not any(e["kind"] == "approval_request" for e in logs)
                forbidden = {"write_file", "edit_file", "run_command", "invoke_subagent", "mcp_fixture_read"}
                assert catalogs and all(not (tools & forbidden) for tools in catalogs), catalogs
                print(stage, "verified", len(actions), "tool calls with write/shell/personal MCP hidden", flush=True)
                cli("inbox", task)
                catalogs.clear()
                issued.clear()
                responses.clear()
                grounded.clear()

            # Resuming a 0.5.4 default-agent read task keeps its hook-based read policy.
            cli("daemon", "stop")
            actions.clear()
            hook_task = cli("spawn", "agy", "--tier", "full", "Seed a default-agent session.")["task"]
            cli("wait", hook_task, "--timeout", "35s")
            seed_status = cli("status", hook_task)[0]
            assert seed_status["status"] == "idle" and seed_status["session"], cli("log", hook_task)[-3:]
            cli("inbox", hook_task)
            cli("daemon", "stop")
            hook_dir = ax / "tasks" / hook_task
            task_json = json.loads((hook_dir / "task.json").read_text(encoding="utf-8"))
            task_json["tier"] = "read"
            (hook_dir / "task.json").write_text(json.dumps(task_json), encoding="utf-8")
            (hook_dir / "agy-read-hook" / ".agents").mkdir(parents=True)
            (hook_dir / "agy-read-hook" / ".agents" / "hooks.json").write_text("{}", encoding="utf-8")
            actions[:] = read_actions + denied_actions
            catalogs.clear()
            issued.clear()
            responses.clear()
            grounded.clear()
            cli("send", hook_task, "Exercise the 0.5.4 hook-based read resume.")
            cli("wait", hook_task, "--timeout", "35s")
            logs = cli("log", hook_task)
            status = cli("status", hook_task)[0]
            assert status["status"] == "idle", [(e["kind"], e.get("error")) for e in logs[-3:]]
            assert not errors and len(responses) == len(actions), (errors, issued)
            for (name, _, expected), response in zip(actions, responses):
                result = response["response"]
                assert response["name"] == name
                if expected == refused:
                    assert refused in result.get("error", ""), (name, result)
                else:
                    assert "error" not in result and (expected is None or expected in str(result)), (name, result)
            assert len(grounded) == 1 and not target.exists()
            assert not list(root.rglob("mcp-calls.txt"))
            assert not any(e["kind"] == "approval_request" for e in logs)
            print("0.5.4 hook-read cold resume verified", len(actions), "tool calls", flush=True)
            cli("inbox", hook_task)
            catalogs.clear()
            issued.clear()
            responses.clear()
            grounded.clear()

            bad = cli("spawn", "agy", "--tier", "read", "--model", "fixture-missing", "Check selection.")["task"]
            cli("wait", bad, "--timeout", "20s")
            error = next(e["error"] for e in cli("log", bad) if e["kind"] == "failed")
            assert "AGY ACP model picker" in error and "-32602" in error and "axiopera models agy" in error, error
            print("unknown ACP model retained the native error and picker command", flush=True)
            if legacy:
                cli("daemon", "stop")
                use(legacy)
                cli("send", hook_task, "Check this 0.5.4 hook session after a downgrade.")
                cli("wait", hook_task, "--timeout", "20s")
                assert "requires AGY 1.5.20" in str(cli("log", hook_task)) and not issued
                print("older AGY rejected a 0.5.4 default-agent read resume before inference", flush=True)

                # Legacy custom-agent sessions retain their read tools after upgrading.
                actions[:] = [("mcp_axiopera_answers", {}, None), ("read_file", {"Path": str(source)}, marker)]
                catalogs.clear()
                older = cli("spawn", "agy", "--tier", "read", "Exercise the legacy read tools.")["task"]
                older_session = None
                for stage in ("legacy new", "upgraded legacy resume"):
                    if older_session:
                        cli("daemon", "stop")
                        use(agy)
                        cli("send", older, "Repeat the legacy read checks.")
                    cli("wait", older, "--timeout", "35s")
                    status = cli("status", older)[0]
                    assert status["status"] == "idle", cli("log", older)[-2:]
                    assert status["session"] and older_session in (None, status["session"])
                    older_session = status["session"]
                    assert len(responses) == 2 and marker in str(responses[-1]["response"])
                    assert catalogs and all("write_file" not in tools and "mcp_fixture_read" not in tools for tools in catalogs)
                    cli("inbox", older)
                    catalogs.clear()
                    issued.clear()
                    responses.clear()
                    print(stage, "retained its read tools and task MCP", flush=True)
        finally:
            try:
                cli("daemon", "stop", "--force")
            finally:
                server.shutdown()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("agy", type=Path)
    parser.add_argument("--legacy-agy", type=Path)
    parser.add_argument("--axiopera", type=Path, default=Path(AXIOPERA))
    options = parser.parse_args()
    directory = Path(tempfile.mkdtemp(prefix="axiopera-agy-read-"))
    try:
        run(directory, options.agy.resolve(), options.axiopera.resolve(),
            options.legacy_agy.resolve() if options.legacy_agy else None)
    finally:
        cleanup_profile(directory)
