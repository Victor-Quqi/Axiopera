# Axiopera

[简体中文](README.zh-CN.md)

**Lighter, more efficient, easier agent collaboration with minimal setup changes.**

Axiopera connects Claude Code, CodeBuddy CLI, Codex, Grok Build, Antigravity CLI, Pi, DeepSeek Harness (DSH), and OpenCode v2.

In Claude Code, ask:

> Have Codex and Grok review these changes, then fix the issues they find.

Advantages:

- One executable + one skill.
- Uses each CLI's existing authentication. When dispatching an AGY sub-task, use a Gemini API key or Google Cloud pay-as-you-go authentication. [Google's guidance for ACP clients](https://github.com/google-antigravity/antigravity-cli/issues/1493#issuecomment-6814901159)
- Leaves agent configuration unchanged by default.
- About one line for skill discovery; instructions load on demand.
- Add instructions while a sub-agent is working.
- [Receive sub-task messages](docs/backends.md#宿主通知) in your lead agent's session.
- Run `axiopera top` in another terminal to watch every sub-task live without affecting the lead agent.

## Install

Install and sign in to the agent CLIs you want to use.

**1. Install the executable**

Download and extract your platform's archive from [Releases](https://github.com/Victor-Quqi/Axiopera/releases). Put `axiopera` or `axiopera.exe` on your PATH.

You can also install it with `cargo install axiopera --locked`.

Run `axiopera update` to update the executable and any standalone skills you installed. If you’re upgrading from 0.5.x or earlier, install the new executable first, then run `axiopera update` once to migrate the skill. [Updating](docs/usage.md#更新)

**2. Install the skill (recommended)**

```sh
axiopera skill install all
```

Start a new session to use `axiopera-multi-harness-delegation`. To install for just one agent, replace `all` with `claude`, `codebuddy`, `codex`, `grok`, `agy` (Antigravity CLI), `pi`, or `opencode`. The standalone Codex skill goes in `~/.codex/skills/`. The Codex plugin already includes the same skill. [Install locations and migration](docs/usage.md#skill-与-codex-插件)

**These sub-task notifications require a plugin or extension**

<details>
<summary>Mid-turn updates in Codex desktop and VS Code</summary>

Both clients normally notify Codex after its turn ends. With the plugin, Codex can act on sub-task updates after its next tool call returns. The Codex terminal already receives mid-turn updates on a shared daemon running 0.151.0 or later.

**Installing the plugin’s bundled skill separately creates a duplicate.**

Run these commands, trust the plugin's hooks in Codex, then start a new session.

```sh
codex plugin marketplace add Victor-Quqi/Axiopera
codex plugin add axiopera@axiopera
```

[Managing and removing the plugin](docs/usage.md#skill-与-codex-插件)

</details>

<details>
<summary>Wake DSH Web when a task finishes</summary>

To receive task notifications in DSH Web, run this from the Axiopera repository root.

```sh
dsh plugin --profile web add ./plugins/dsh
```

Delegating to DSH with `--tier read` or `--tier full` works without this plugin.

</details>

<details>
<summary>Waking an idle Pi terminal</summary>

When a task you delegated finishes, an idle Pi normally waits for your next input. The extension lets results and questions wake Pi. If Pi is still working, the update arrives after a tool call returns.

```sh
pi install git:github.com/Victor-Quqi/Axiopera
```

Enter `/reload` in any open Pi session to activate the extension. [Updates and removal](docs/usage.md#pi-扩展)

</details>

## Documentation

[Usage and configuration](docs/usage.md) · [Permissions and messaging](docs/backends.md) · [Development](docs/development.md). Currently in Chinese.

## Friends

[linux.do](https://linux.do)

## License

[Apache-2.0](LICENSE).
