"""Prepare releases, check tags and package native binaries. Requires Python 3.11+."""

import argparse
import hashlib
import json
from pathlib import Path
import re
import subprocess
import tarfile
import tomllib
import zipfile


ROOT = Path(__file__).resolve().parent.parent
CODEX_PLUGIN = ROOT / "plugins" / "axiopera" / ".codex-plugin" / "plugin.json"
DSH_PLUGIN = ROOT / "plugins" / "dsh" / "package.json"
SKILLS = "plugins/axiopera/skills"
HISTORY = ROOT / "src" / "skill-history.txt"


def version():
    with (ROOT / "Cargo.toml").open("rb") as manifest:
        return tomllib.load(manifest)["package"]["version"]


def git(*args):
    return subprocess.check_output(["git", *args], cwd=ROOT)


def fingerprint(data):
    return hashlib.sha256(data.replace(b"\r\n", b"\n")).hexdigest()


def skill_history(release):
    """Collect distinct older contents, including skills released under earlier names."""
    if git("rev-parse", "--is-shallow-repository").strip() == b"true":
        raise SystemExit("Fetch the full Git history and release tags before preparing a release.")
    current, = (ROOT / SKILLS).glob("*/SKILL.md")
    seen = {fingerprint(current.read_bytes())}
    previous = []
    tags = git("tag", "--merged", "HEAD", "--sort=-version:refname", "--list", "v*")
    limit = tuple(map(int, release.split(".")))
    for tag in tags.decode().splitlines():
        if not re.fullmatch(r"v\d+\.\d+\.\d+", tag) or tuple(map(int, tag[1:].split("."))) > limit:
            continue
        files = git("ls-tree", "-r", "--name-only", tag, "--", SKILLS).decode().splitlines()
        skills = [path for path in files if path.endswith("/SKILL.md")]
        if not skills:
            continue
        path, = skills
        digest = fingerprint(git("show", f"{tag}:{path}"))
        if digest not in seen:
            previous.append(digest)
            seen.add(digest)
            if len(previous) == 5:
                return "\n".join(previous) + "\n"
    raise SystemExit("Need five distinct earlier skills. Fetch the full Git history and release tags.")


def release_files(release):
    if not re.fullmatch(r"\d+\.\d+\.\d+", release):
        raise SystemExit("Expected a release version such as 0.6.0")
    files = {}
    for path in (ROOT / "Cargo.toml", ROOT / "Cargo.lock"):
        text, count = re.subn(r'(?m)^name = "axiopera"\nversion = "[^"]+"$',
                              f'name = "axiopera"\nversion = "{release}"', path.read_text(encoding="utf-8"))
        if count != 1:
            raise SystemExit(f"Could not identify a single axiopera version in {path.name}")
        files[path] = text
    for path in (CODEX_PLUGIN, DSH_PLUGIN, ROOT / "package.json"):
        text, count = re.subn(r'(?m)^  "version": "[^"]+"', f'  "version": "{release}"',
                              path.read_text(encoding="utf-8"))
        if count != 1 or json.loads(text).get("version") != release:
            raise SystemExit(f"Could not identify a single version in {path.name}")
        files[path] = text
    files[HISTORY] = skill_history(release)
    return files


def prepare(release, *, check=False):
    files = release_files(release)
    changed = [path for path, text in files.items() if not path.exists() or path.read_text(encoding="utf-8") != text]
    if check and changed:
        stale = ", ".join(str(p.relative_to(ROOT)) for p in changed)
        raise SystemExit(f"Out of date: {stale}. Run python scripts/release.py prepare {release}")
    for path in changed:
        path.write_text(files[path], encoding="utf-8", newline="\n")
        print(path.relative_to(ROOT))


def check_tag(tag):
    expected = f"v{version()}"
    if tag != expected:
        raise SystemExit(f"Tag {tag!r} does not match Cargo.toml version {expected!r}")
    prepare(version(), check=True)


def package(target, binary, output):
    name = "axiopera.exe" if "windows" in target else "axiopera"
    binary = (binary or ROOT / "target" / target / "release" / name).resolve()
    actual = subprocess.check_output([str(binary), "--version"], text=True).strip()
    expected = f"axiopera {version()}"
    if actual != expected:
        raise SystemExit(f"Binary reports {actual!r}; expected {expected!r}")

    # `axiopera update` downloads by these names; keep src/update.rs in step.
    stem = f"axiopera-v{version()}-{target}"
    members = [(binary, name), (ROOT / "LICENSE", "LICENSE")]
    output.mkdir(parents=True, exist_ok=True)
    if "windows" in target:
        archive = output / f"{stem}.zip"
        with zipfile.ZipFile(archive, "w", compression=zipfile.ZIP_DEFLATED) as packed:
            for path, relative in members:
                packed.write(path, relative)
    else:
        archive = output / f"{stem}.tar.gz"
        with tarfile.open(archive, "w:gz") as packed:
            for path, relative in members:
                info = packed.gettarinfo(str(path), arcname=relative)
                info.mode = 0o755 if relative == name else 0o644
                info.uid = info.gid = 0
                info.uname = info.gname = ""
                with path.open("rb") as content:
                    packed.addfile(info, content)
    print(archive)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    prep = commands.add_parser("prepare", help="Set release versions and refresh the five previous skill fingerprints")
    prep.add_argument("version", nargs="?", help="Release version, defaults to Cargo.toml")
    tag = commands.add_parser("check-tag")
    tag.add_argument("tag")
    archive = commands.add_parser("package")
    archive.add_argument("target")
    archive.add_argument("--binary", type=Path)
    archive.add_argument("--output", type=Path, default=ROOT / "target" / "release-assets")
    args = parser.parse_args()
    if args.command == "prepare":
        prepare((args.version or version()).removeprefix("v"))
    elif args.command == "check-tag":
        check_tag(args.tag)
    else:
        package(args.target, args.binary, args.output)


if __name__ == "__main__":
    main()
