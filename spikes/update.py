"""Update an isolated copy of axiopera: from a file while another process runs it, around the
daemon, and from the latest release.

python spikes/update.py [--axiopera /path/to/axiopera]

The release update only runs for a build older than the latest release, such as one built from
a copy of the tree with a lower `version` in Cargo.toml. Needs rustc for a stand-in agent.
"""

import argparse
import json
import os
import shutil
import subprocess
import tempfile
import time
from pathlib import Path

from probe import AXIOPERA, clean_env, remove_tree

SUFFIX = ".exe" if os.name == "nt" else ""


def run(root, source):
    exe = root / "bin" / f"axiopera{SUFFIX}"
    exe.parent.mkdir()
    shutil.copy2(source, exe)
    home = root / "home"
    home.mkdir()
    # A stand-in agent that never answers keeps its task running.
    agent = root / f"agent{SUFFIX}"
    (root / "agent.rs").write_text("fn main() { std::thread::sleep(std::time::Duration::from_secs(600)); }\n")
    subprocess.run(["rustc", "-O", str(root / "agent.rs"), "-o", str(agent)], check=True, cwd=root)
    (home / "config.toml").write_text(f"[agents.claude]\npath = {json.dumps(str(agent))}\n", encoding="utf-8")
    # Standalone skills live under the user profile, outside AXIOPERA_HOME.
    profile = root / "profile"
    skill = Path("skills/axiopera-multi-harness-delegation/SKILL.md")
    private = profile / ".codex" / skill
    shared = profile / ".agents" / skill
    profile.mkdir()
    env = clean_env(AXIOPERA_HOME=str(home), USERPROFILE=str(profile), HOME=str(profile),
                    CODEX_HOME=str(profile / ".codex"))

    def cli(*args, fails=False):
        result = subprocess.run([str(exe), "--json", "--caller", "manual:update-probe", *args], env=env, cwd=root,
                                capture_output=True, text=True, encoding="utf-8", timeout=120)
        if fails:
            assert result.returncode == 1, result.stdout
            return result.stderr
        assert result.returncode == 0, result.stderr
        return json.loads(result.stdout).get("data")

    def version():
        return subprocess.check_output([str(exe), "--version"], text=True).split()[1]

    def set_aside():
        return sorted(p.name for p in exe.parent.iterdir() if p.name != exe.name)

    try:
        cli("skill", "install", "codex")
        bundled = private.read_bytes()
        shared.parent.mkdir(parents=True)
        shared.write_bytes(bundled)
        private.write_bytes(b"local instructions")
        check = cli("update", "--check")
        assert check["installed"] == version() and not check["updated"], check

        # Like a Codex plugin hook, this process outlives the update on the old file.
        hook = subprocess.Popen([str(exe), "mcp"], stdin=subprocess.PIPE, stdout=subprocess.DEVNULL,
                                stderr=subprocess.DEVNULL, env=env, cwd=root)
        try:
            done = cli("update", "--from", str(source))
            assert done["updated"] and done["still_running"] == 1 and Path(done["path"]) == exe, done
            assert done["skills"]["updated"] == [] and len(done["skills"]["warnings"]) == 1, done
            assert private.read_bytes() == b"local instructions"
            assert shared.read_bytes() == bundled
            assert hook.poll() is None
            assert bool(set_aside()) == (os.name == "nt"), set_aside()
        finally:
            hook.stdin.close()
            hook.wait(10)
        # A starting daemon removes what updates set aside.
        first = cli("daemon", "status")["pid"]
        assert set_aside() == [], set_aside()

        task = cli("spawn", "claude", "--tier", "read", "hold")["task"]
        refusal = cli("update", "--from", str(source), fails=True)
        assert "1 task is running" in refusal and set_aside() == [], refusal
        assert cli("daemon", "status")["pid"] == first
        cli("cancel", task)

        private.unlink()
        done = cli("update", "--from", str(source))
        assert done["updated"] and done["still_running"] == 0, done
        assert done["skills"] == {"updated": [str(private)], "warnings": []}, done
        assert private.read_bytes() == bundled
        assert list(profile.rglob("SKILL.md")) == [private]
        assert cli("daemon", "status")["pid"] != first
        assert set_aside() == [], set_aside()

        number = lambda v: tuple(map(int, v.split(".")))
        if number(check["installed"]) < number(check["latest"]):
            done = cli("update")
            assert done["updated"] and done["installed"] == check["latest"] == version(), done
            print(f"File updates and the release update to {check['latest']} passed.")
        else:
            print(f"File updates passed. The release update needs a build older than {check['latest']}.")
    finally:
        # Prints nothing when no daemon runs.
        subprocess.run([str(exe), "daemon", "stop", "--force"], env=env, cwd=root, capture_output=True, timeout=120)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--axiopera", type=Path, default=AXIOPERA)
    args = parser.parse_args()
    tmp = Path(tempfile.mkdtemp(prefix="axiopera-update-probe-")).resolve()
    try:
        run(tmp, args.axiopera.resolve(strict=True))
    finally:
        # Windows can still be unloading the stopped daemon's executable.
        for attempt in range(40):
            try:
                remove_tree(tmp)
                break
            except OSError:
                if attempt == 39:
                    raise
                time.sleep(.25)
