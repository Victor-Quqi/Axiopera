# 开发

## 代码入口

| 文件 | 职责 |
|---|---|
| `src/main.rs`、`src/guide.md` | CLI 参数、agent 使用说明 |
| `src/client.rs`、`src/ipc.rs` | 客户端和 IPC 报文 |
| `src/daemon/mod.rs`、`task.rs` | 请求处理、任务调度、轮次驱动和宿主收件回执 |
| `src/daemon/push.rs`、`delivery.rs`、`render.rs` | Codex 推送、收件内容和输出格式 |
| `src/agent/` | 原生 CLI 协议适配 |
| `src/mcp.rs`、`src/mcp/search.rs` | 子 agent 通信、read 档工作区列表与搜索、Codex 插件 hook |
| `src/plugin.rs` | Codex 插件卸载后的清理 |
| `src/skill.rs`、`src/skill-history.txt` | 内置 Skill 的安装、更新和旧版识别 |
| `src/update.rs` | 从 Release 或本地文件替换可执行文件，调用新版本同步 Skill |
| `scripts/release.py` | 准备发版、校验标签和打包可执行文件 |
| `plugins/axiopera/`、`.agents/plugins/` | skill、Codex 插件和 marketplace |
| `plugins/pi/`、`plugins/dsh/`、`package.json` | Pi TUI 通知扩展、DSH bundle 与 Pi 包入口 |
| `src/platform/` | 进程树、IPC 和 sandbox 检测 |
| `src/store.rs` | 任务存储 |
| `src/diagnostics.rs` | 诊断日志轮转与流式裁剪 |
| `src/top.rs` | 供人查看的 `top` 界面 |
| `src/config.rs`、`paths.rs`、`identity.rs` | 配置、路径和调用方身份 |

## 构建与检查

在仓库根目录运行：

```sh
cargo fmt --check
cargo test --locked
cargo build --release --locked
cargo package --locked --target-dir target/package-verify
python scripts/test_release.py
```

打包校验使用单独的 target 目录。在默认目录中，它与 dev 构建共用 fingerprint，之后的 `cargo build` 只检查解包出的副本，修改源码也不会重新编译。

普通测试使用本地临时数据，不调用模型。当前测试覆盖消息解析、消费确认、任务状态、结果游标、配置、`top` 画面和平台辅助函数。CI 在 Windows、Linux 和 macOS 上运行上述检查，并按 `Cargo.toml` 的 `rust-version` 检查最低 Rust 版本。

修改 `top` 后，在真实终端中运行 `python scripts/top_demo.py` 查看画面。脚本在临时数据目录写入各种状态的任务，在当前终端运行 `target/debug` 下的 `top`，并像 daemon 一样持续写入，不启动 daemon，也不调用 agent。`top` 退出后删除数据，`--keep` 保留，`--all` 和 `--` 之后的参数传给 `top`，例如 `-- trun` 只看一个任务。

从源码安装使用 `cargo install --path . --locked`。

## 准备发版

用 Python 3.11 或更高版本，在带完整历史和发布标签的仓库运行 `python scripts/release.py prepare 0.6.0`，将示例版本换成目标版本。浅克隆先运行 `git fetch --unshallow --tags`。脚本同步 `Cargo.toml`、`Cargo.lock`、`package.json`、DSH 插件包版本和 Codex 插件清单，生成 `src/skill-history.txt`。省略版本号时沿用 `Cargo.toml` 的版本。

脚本按版本号从高到低读取当前提交历史中的正式发布标签，统一 LF 换行，跳过当前 Skill 和重复内容，保留此前五种内容的 SHA-256。将生成的变更与版本号一起提交。用 `python scripts/release.py check-tag v0.6.0` 校验，发布二进制和 crate 的工作流都会执行这项检查。普通构建直接读取已提交的指纹文件。

## 修改约定

各文档按用途维护，同一事实只在一处陈述，其他位置链接过去：

- `README.md` 与 `README.zh-CN.md`：用户介绍、安装和快速上手，两种语言同步维护。
- `src/guide.md`：`axiopera guide` 的输出，面向主 agent，只保留完成协作所需的操作说明。以宿主名开头的行（如 `@grok `）只属于该宿主，以 `@user` 开头的行只在调用方被识别为 `user` 时输出。修改命令时同步。
- `docs/usage.md`：用户配置、任务操作和维护。
- `docs/backends.md`：权限映射和协议差异。修改适配器前先查，修改后端行为时同步。
- `docs/upstream-issues.md`：按宿主记录升级时要复测的上游问题，以及通过后可以撤除的限制或兼容代码。
- `docs/verification.md`：已测版本、后端结论的依据和探针用法。新增或修改后端结论时在此登记依据，正文不标注来源。
- `docs/design.md`：内部状态、持久化和并发机制。修改状态或交付逻辑时同步。
- `plugins/axiopera/`：Skill 只让 agent 去读 `axiopera guide --host`，说明写在 guide 里。插件改动可能让用户重新信任 hook，条件见[使用文档](usage.md#skill-与-codex-插件)；插件在 Codex 中留下的内容有变化时，同步 `src/plugin.rs` 和使用文档。

增删命令或选项前，参考数据目录中 `daemon/requests.jsonl` 记录的实际用法，字段见[存储](design.md#存储)。

文档只写事实、适用条件和依据。验证范围用平台、版本或提交号标识；省去日历日期、执行经过和中间判断。调研底稿保留来源链接。

代码注释用英文，解释代码本身看不出的原因。优先修复可确认的缺陷。提交使用 Conventional Commits，探针改动使用 `test(spikes)`。
