"""Exercise release preparation against a local Git history without network access."""

import hashlib
import json
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import tomllib
import unittest


class ReleaseTest(unittest.TestCase):
    def test_prepare_and_check(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            source = Path(__file__).resolve().parent.parent
            for name in ("scripts/release.py", "Cargo.toml", "Cargo.lock", "package.json",
                         "plugins/axiopera/.codex-plugin/plugin.json", "plugins/dsh/package.json"):
                path = root / name
                path.parent.mkdir(parents=True, exist_ok=True)
                shutil.copyfile(source / name, path)
            (root / "src").mkdir()

            def git(*args):
                subprocess.run(["git", "-c", "user.name=Test", "-c", "user.email=test@example.invalid",
                                "-c", "commit.gpgSign=false", "-c", "tag.gpgSign=false", "-c", "core.autocrlf=false",
                                "-c", "core.hooksPath=no-hooks", *args], cwd=root, check=True, capture_output=True)

            def run(*args, fail=False):
                result = subprocess.run([sys.executable, "scripts/release.py", *args], cwd=root, capture_output=True)
                self.assertEqual(result.returncode != 0, fail, result.stderr)
                return result

            git("init")
            skills = root / "plugins/axiopera/skills"
            old = skills / "axiopera/SKILL.md"
            old.parent.mkdir(parents=True)
            history = root / "src/skill-history.txt"
            for i, content in enumerate([b"a", b"b", b"c", b"d", b"e", b"f", b"f\r", b"g"]):
                old.write_bytes(content + b"\n")
                git("add", "plugins")
                git("commit", "-m", f"Skill {i}")
                git("tag", f"v0.1.{i}")
                if i == 1:
                    original = (root / "Cargo.toml").read_bytes()
                    self.assertIn(b"history", run("prepare", "0.2.0", fail=True).stderr)
                    self.assertEqual((root / "Cargo.toml").read_bytes(), original)
                    self.assertFalse(history.exists())

            current = skills / "renamed/SKILL.md"
            old.parent.rename(current.parent)
            self.assertIn(b"version", run("prepare", "0.2.0-rc.1", fail=True).stderr)
            run("prepare", "0.2.0")
            lock = tomllib.loads((root / "Cargo.lock").read_text(encoding="utf-8"))
            self.assertEqual([p["version"] for p in lock["package"] if p["name"] == "axiopera"], ["0.2.0"])
            for path in (root / "package.json", root / "plugins/axiopera/.codex-plugin/plugin.json",
                         root / "plugins/dsh/package.json"):
                self.assertEqual(json.loads(path.read_text(encoding="utf-8"))["version"], "0.2.0")
            expected = [hashlib.sha256(c.encode() + b"\n").hexdigest() for c in "fedcb"]
            self.assertEqual(history.read_text().splitlines(), expected)
            self.assertFalse(run("prepare", "v0.2.0").stdout)
            run("check-tag", "v0.2.0")

            current.write_bytes(b"new\n")
            self.assertIn(b"skill-history.txt", run("check-tag", "v0.2.0", fail=True).stderr)
            self.assertEqual(history.read_text().splitlines(), expected)
            run("prepare")
            self.assertEqual(history.read_text().splitlines(), [hashlib.sha256(b"g\n").hexdigest(), *expected[:4]])
            git("add", ".")
            git("commit", "-m", "Rename skill")
            git("tag", "v0.2.0")
            run("check-tag", "v0.2.0")
            current.write_bytes(b"next\n")
            run("prepare", "0.2.1")
            self.assertEqual(history.read_text().splitlines()[0], hashlib.sha256(b"new\n").hexdigest())
            package = root / "package.json"
            package.write_text('{\n  "version": "0.1.0"\n}\n', encoding="utf-8")
            self.assertIn(b"package.json", run("check-tag", "v0.2.1", fail=True).stderr)


if __name__ == "__main__":
    unittest.main()
