# 验证与依据

[后端行为](backends.md)的验证范围、依据与探针用法。

## 已测版本

| 平台 | 已验证范围 | CLI 版本 |
|---|---|---|
| Windows 11 | 跨宿主派发、消息、续接与取消 | Claude Code 2.1.296、Codex 0.162.1、Grok 1.0.52 |
| Windows 11 | read 档 MCP、Codex elevated sandbox、消费确认、宿主通知和插件 | Claude Code 2.1.302 至 2.1.312、VS Code 扩展 2.1.301；Codex 0.163.0、0.164.0，共享 daemon 0.160.0，桌面端内置 0.162.0-alpha.17.2、0.163.0-alpha.10.2；Grok 1.0.62、1.0.67 |
| Windows 11 | [个人命令禁令、AGY 派发与宿主收件](#antigravity-cli-1511) | Antigravity CLI 1.5.7、1.5.11 |
| Windows 11 | [原生 ACP 等待后台任务、转发子任务审批的版本分界](#agy-新版-acp-的最低版本) | Antigravity CLI 1.5.14、1.5.15、1.5.16 |
| Windows 11 | [AGY 后台任务、并发审批、文件访问、只读工具与模型续接](#antigravity-cli-1517) | Antigravity CLI 1.5.17 |
| Windows 11 | [默认 agent 的只读权限、工作区和网页搜索、冷续接](#antigravity-cli-1520) | Antigravity CLI 1.5.20 |
| Windows 11 | [自定义 agent 配额对照、1.5.26 即时 MCP 加载、只读新建与 0.5.4 续接](#antigravity-cli-1526) | Antigravity CLI 1.5.26 |
| Windows 11 | 任务派发、Pi read/full、原会话冷续接、宿主 TUI 收件、原生子任务、[模型默认值与 `top` 实际画面](#pi-与-opencode-的模型和任务显示) | Pi 1.6.0、OpenCode 2.3.2、2.4.5 |
| Windows 11 | [DSH 任务、后台作业和宿主收件](#deepseek-harness) | DeepSeek Harness 0.3.0-rc.4 |
| Windows 11 | [Pi 自定义配置目录的原生接管、模型配置诊断及社区插件后台子任务](#pi) | Pi 1.7.0、1.11.0 |
| Linux，WSL2 Ubuntu 24.04 | 三家原生 Linux CLI 的端到端流程、sandbox 回连、进程组取消和 Codex 宿主推送 | Claude Code 2.1.296、Codex 0.162.1、Grok 1.0.52 |
| Linux，WSL2 Ubuntu 24.04.4 | Pi full、OpenCode read/full 的工具、轮中追加与续接，两个原生 TUI 的忙闲收件，模型默认值与实际请求 | Pi 1.6.0、OpenCode 2.3.2 |
| macOS | 有平台实现，真实 agent、sandbox 检测及回连尚未实测 | 未验证 |

最低支持版本尚未确定。

## 依据

Windows 上，Pi 1.6.0 自带 subagent 示例、`pi-subagents` 0.89.2 和 `@tintinweb/pi-subagents` 0.26.2 的子进程各有自己的 Pi 会话 ID。Pi 1.7.0 搭配两个社区插件的 0.90.0、0.26.3 版也通过了同一探针。两个插件在父轮结束后继续处理后台子任务，Axiopera 保留进程，记录插件唤醒的后续轮次。`pi-subagents` 的 delegate 按回执在前台等待并取回自己派发的结果。父 TUI 随后派发任务，扩展仍会提醒，父 TUI 只取回自己的结果。Linux 上的 Pi 官方 subagent 示例也验证了子会话的前台等待回执。社区插件探针为 `python spikes/pi_extensions.py <pi> subagents`。

`python spikes/pi_extensions.py <pi> host` 在 Windows 和 Linux 的真实 Pi TUI 中覆盖安装、更新、卸载、冷启动首次派发、`send` 和 `reply` 回执、忙闲收件、重载去重，以及卸载后前台等待并取回结果。Windows 上，扩展在线时模型从提醒中读到收件命令。卸载并重载后，模型从前台 `wait` 的输出读到该命令，再单独调用 `inbox`。无关对话没有收到收件指令，也没有启动 daemon。

Windows 上，Pi 1.6.0 和 1.11.0 的 read/full 使用本地模型夹具验证了 read 的读取、搜索、Axiopera 问答工具、写入和 shell 拒绝，以及 read/full 换档和冷续接。Pi full 和 OpenCode read/full 使用 `gpt-6.1-terra` 验证文件读取、full 写入、同会话恢复随机文件内容，以及输出原生接管命令。OpenCode 两档均验证了 Axiopera daemon 重启后的续接。另已实测 OpenCode 的取消、原生子任务唤醒和接管。

`python spikes/pi_rpc.py <pi>` 验证模型目录、权限档位、文件写入、轮中追加、取消和原会话续接。`python spikes/opencode_managed.py <opencode>` 验证 read 的七个工具、full 的单次审批与拒绝、轮中追加、续接和取消，以及轮末的已查看标记。

`python spikes/opencode_host.py <opencode>` 在真实 TUI 中验证后台 `wait` 唤醒空闲宿主、忙时当前前台命令继续执行，以及随后 `inbox` 取回结果。Windows 上，OpenCode 2.3.2 和 2.4.3 的 `spawn`、`send`、`reply` 回执说明何时等待，模型随后从 shell 完成通知中读到收件命令。`node spikes/pi_watch.mjs` 验证 Pi 监听重连、重放去重、宿主强退回收、daemon 空闲退出后重新发现，以及同一 Pi 会话切换 Axiopera 数据目录后收到首条提醒。

下表脚本名均指 `spikes/` 下的探针。

| 结论 | 依据 |
|---|---|
| [会话与消息](backends.md#会话与消息)：Codex 根线程的已读标记 | Windows，Codex 0.175.0，隔离目录和本地模拟模型端点。派发和续接均在 `turn/completed` 前收到未读通知，更新后 `firstUnread` 为 null，宿主可收取结果。单独重放旧版本号返回 `-32600`。子线程、手动未读、较早的未读结果和缺少通知由 `only_the_successful_root_turn_can_acknowledge_its_own_unread_result` 覆盖。[协议](https://github.com/openai/codex/blob/rust-v0.175.0/codex-rs/app-server/README.md#thread-read-state-experimental) |
| [会话与消息](backends.md#会话与消息)：OpenCode 主会话的已查看标记 | Windows，OpenCode 2.5.1，`opencode_managed.py`。read 任务的首轮、续接后的第二轮和被取消的一轮结束后，原生会话的 `time.viewed` 均等于 `time.idle`。Axiopera 0.5.5 发布版跑同一探针，首轮结束后只有 `time.idle`。接口忽略晚于记录值的空闲时间，对已查看的空闲不再产生事件；TUI 只在会话标签页上显示未读。[session.ts](https://github.com/anomalyco/opencode/blob/v2.5.1/packages/core/src/session/session.ts#L70-L79)、[协议](https://github.com/anomalyco/opencode/blob/v2.5.1/packages/protocol/src/groups/session.ts#L949-L961)、[session-tabs.tsx](https://github.com/anomalyco/opencode/blob/v2.5.1/packages/tui/src/context/session-tabs.tsx#L123-L126) |
| [会话与消息](backends.md#会话与消息)：其他后端的会话未读状态 | 未实测，依据文档、源码和安装包内容。Claude 文档 [sessions](https://code.claude.com/docs/en/sessions#where-the-session-picker-looks)、[agent-view](https://code.claude.com/docs/en/agent-view#monitor-sessions-with-agent-view)。Grok 1.0.106 内置的 Dashboard 文档和源码 [workspace_sync.rs](https://github.com/xai-org/grok-build/blob/75810042ca2762aa0b0fa17864f3f68823ccbea5/crates/codegen/xai-grok-pager/src/app/workspace_sync.rs#L152-L177)。CodeBuddy 2.191.0 和 Pi 1.10.0 的 npm 包代码。AGY 1.5.29 二进制中的注解字段、ACP 处理函数名和 `agy --help`；ACP 任务对话在桌面端和 Remote Control 中是否显示未读尚未确认。 |
| [AGY 中途消息](backends.md#会话与消息) | Windows、AGY 1.5.2，接受追加消息时旧 prompt 提前返回 `end_turn`，等待审批时新 prompt 返回 `-32603`。本地协议测试覆盖两种应答、拒收后的持久化和下一轮交付。 |
| [模型查询](backends.md#模型查询)：三家原生目录查询及推理强度字段；Codex 无效强度错误附模型列表；不带 `--model` 的任务按派发默认值运行，带 `--model`、`--effort` 的任务按请求运行，`status` 和每轮结果首行显示实际模型 | Windows，`models.py` 验证原生目录；`models.py codex --errors` 验证非法强度错误；`models.py --tasks` 验证派发默认值及显式覆盖。目录覆盖 Claude 2.1.309、Codex 0.164.0、Grok 1.0.67，派发覆盖 Claude 2.1.316、Codex 0.166.0、Grok 1.0.67。Claude 2.1.312 的 JSON 目录含 `resolvedModel`。Grok 的会话默认模型受服务端 campaign 影响。[campaigns.rs](https://github.com/xai-org/grok-build/blob/2bdd1d6a6369de0e8c68132ea4539e9abd9e14a8/crates/codegen/xai-grok-shell/src/util/config/campaigns.rs#L14-L56)、[session_setup.rs](https://github.com/xai-org/grok-build/blob/2bdd1d6a6369de0e8c68132ea4539e9abd9e14a8/crates/codegen/xai-grok-shell/src/agent/mvp_agent/session_setup.rs#L516-L535)、[resolution.rs](https://github.com/xai-org/grok-build/blob/2bdd1d6a6369de0e8c68132ea4539e9abd9e14a8/crates/codegen/xai-grok-shell/src/agent/remote_config/resolution.rs#L135-L232)、[manager/mod.rs](https://github.com/xai-org/grok-build/blob/2bdd1d6a6369de0e8c68132ea4539e9abd9e14a8/crates/codegen/xai-grok-shell/src/agent/remote_config/manager/mod.rs#L1225-L1375) |
| [会话与消息](backends.md#会话与消息)：实际模型与推理强度的来源 | Windows。Claude 2.1.316 的 `get_settings.applied` 随显式模型、强度变化，可在首轮前读取；`model_fallback` 字段依据二进制。Codex 0.166.0 的 `thread/start` 与 `config/read` 一致，`model/rerouted` 的作用域和强度回退依据 schema 与源码。Grok 1.0.67 用 `model_changed` 报告配置变化，`session/prompt` 的 `_meta.modelId` 与会话文件一致。[session/mod.rs](https://github.com/openai/codex/blob/rust-v0.166.0/codex-rs/core/src/session/mod.rs#L4348-L4375)、[step_settings.rs](https://github.com/openai/codex/blob/rust-v0.166.0/codex-rs/core/src/session/step_settings.rs#L76-L87) |
| [会话与消息](backends.md#会话与消息)：Grok ACP 会话忽略 `-m`、`--reasoning-effort`，`session/set_config_option` 生效，无效值返回 `-32602` | Windows、Grok 1.0.67 的 prompt 回复、`model_changed` 和会话文件。环境变量 `GROK_DEFAULT_MODEL` 也不覆盖新会话模型。该版本原生目录只有 `grok-build-plan`，跨 harness 重建 agent 的行为依据源码，read 档拒绝路径由单元测试覆盖。[model_switch.rs](https://github.com/xai-org/grok-build/blob/2bdd1d6a6369de0e8c68132ea4539e9abd9e14a8/crates/codegen/xai-grok-shell/src/agent/handlers/model_switch.rs#L60-L175)、[mvp_agent/mod.rs](https://github.com/xai-org/grok-build/blob/2bdd1d6a6369de0e8c68132ea4539e9abd9e14a8/crates/codegen/xai-grok-shell/src/agent/mvp_agent/mod.rs#L935-L948) |
| Claude Code、Codex 和 Grok 宿主从 `guide --host` 开始完成派发、收结果、追问和取消 | `host_e2e.py` |
| [宿主通知](backends.md#宿主通知)：`grok -p` 等 persistent monitor 结束才退出，`--no-wait-for-background` 让它在本轮结束时退出 | `host_e2e.py grok` |
| [权限](backends.md#权限)：Claude read 档按注解过滤 MCP 工具，Grok ACP 提供的工具信息和禁用粒度 | `read_mcp.py` |
| [权限](backends.md#权限)：Grok 权限模式和工具裁剪 | `grok_perms.py`、`grok_profile.py` |
| [权限](backends.md#权限)：回连差异表中 Codex Windows 两行 | `ipc_sandbox.py`，elevated 加 `-c windows.sandbox="elevated"`；手动实验：在 elevated sandbox 中运行 `axiopera daemon status` |
| [权限](backends.md#权限)：回连差异表中 Linux 三行 | 手动实验：在三家原生 Linux sandbox 内调用 `axiopera` |
| [权限](backends.md#权限)：Codex work 档添加 ACE；MCP 服务器设为 `approve` 后免审批 | 手动实验 |
| [权限](backends.md#权限)：Codex auto_review 的审查模型，审查失败即拒绝；未配置 Windows sandbox 时 `workspace-write` 降为 `read-only` | 源码 [provider.rs](https://github.com/openai/codex/blob/83086188ae0614bd882818ff1aa23f3194962012/codex-rs/model-provider/src/provider.rs#L91-L93)、[model.rs](https://github.com/openai/codex/blob/83086188ae0614bd882818ff1aa23f3194962012/codex-rs/ext/guardian-reviewer/src/model.rs#L18-L76)、[completion.rs](https://github.com/openai/codex/blob/83086188ae0614bd882818ff1aa23f3194962012/codex-rs/ext/guardian-reviewer/src/completion.rs#L127-L159)、[config_toml.rs](https://github.com/openai/codex/blob/83086188ae0614bd882818ff1aa23f3194962012/codex-rs/config/src/config_toml.rs#L821-L839)；`auto_review_model_override` 的绕法和 `review_model` 无效见 [openai/codex#47916](https://github.com/openai/codex/issues/47916) |
| [权限](backends.md#权限)：Claude auto 分类器的模型选择和失败处理 | 文档 [permission-modes](https://code.claude.com/docs/en/permission-modes#default-classifier-model)、[errors](https://code.claude.com/docs/en/errors#auto-mode-cannot-determine-the-safety-of-an-action)；Claude Code 2.1.302 二进制中的日志字符串 |
| [权限](backends.md#权限)：Grok auto 分类器使用会话模型，失败或超时转为审批，无法解析时拒绝 | 源码 [sampler_turn.rs](https://github.com/xai-org/grok-build/blob/2bdd1d6a6369de0e8c68132ea4539e9abd9e14a8/crates/codegen/xai-grok-shell/src/session/acp_session_impl/sampler_turn.rs#L830-L873)、[manager/mod.rs](https://github.com/xai-org/grok-build/blob/2bdd1d6a6369de0e8c68132ea4539e9abd9e14a8/crates/codegen/xai-grok-workspace/src/permission/manager/mod.rs#L1063-L1078)、[auto_mode/mod.rs](https://github.com/xai-org/grok-build/blob/2bdd1d6a6369de0e8c68132ea4539e9abd9e14a8/crates/codegen/xai-grok-workspace/src/permission/auto_mode/mod.rs#L1480-L1499) |
| [审批](backends.md#审批)：不使用持久化批准选项 | `codex_escalate.py`：Codex 的 amendment 会写入用户规则，`acceptForSession` 只缓存完全相同的命令 |
| [审批](backends.md#审批)：Claude、Codex 和 Grok 自行拒绝时的返回形式 | `native_block.py` |
| [审批](backends.md#审批)：Codex 撤回请求 | Windows、Codex 0.167.0。命令审批收到 `decline` 后，`serverRequest/resolved.requestId` 与原 JSON-RPC 请求 ID 一致。网络请求在裁决前结束时的撤回行为依据上游源码。[bespoke_event_handling.rs](https://github.com/openai/codex/blob/rust-v0.167.0/codex-rs/app-server/src/bespoke_event_handling.rs#L836-L846)、[outgoing_message.rs](https://github.com/openai/codex/blob/rust-v0.167.0/codex-rs/app-server/src/outgoing_message.rs#L232-L241) |
| [会话与消息](backends.md#会话与消息)：Claude read 档需另加 `--permission-prompt-tool stdio` | `read_mcp.py` |
| [会话与消息](backends.md#会话与消息)：中途消息和消费确认 | `steer.py`、`message_receipts.py`；源码 [Codex tasks/mod.rs](https://github.com/openai/codex/blob/ce0323f2f2d3b25e82806cd555237da3db4e1897/codex-rs/core/src/tasks/mod.rs)、[Grok interjection.rs](https://github.com/xai-org/grok-build/blob/2bdd1d6a6369de0e8c68132ea4539e9abd9e14a8/crates/codegen/xai-grok-shell/src/session/acp_session_impl/interjection.rs) |
| [任务与工作目录](usage.md#任务与工作目录)：`send --tier` 保留会话并切换权限 | `tier_resume.py`，Windows、Claude Code 2.1.312、Codex 0.165.0、Grok 1.0.67。从 read 切至 full 再切回 read，会话 ID 一致，只有 full 档能写文件。档位持久化、父子档位约束和运行中切档由单元测试覆盖 |
| [会话与消息](backends.md#会话与消息)：Grok 空闲时的消息，以及一次 prompt 内的多段答复 | `grok_idle_interject.py`、`grok_response_boundary.py` |
| [会话与消息](backends.md#会话与消息)：Grok 工具名、参数摘要及后续更新 | 上游工具事件与 MCP 输入结构。适配器、daemon 和 `top` 单元测试覆盖参数提取、MCP 展开、更新去重和调用计数。[tool_calls.rs](https://github.com/xai-org/grok-build/blob/2bdd1d6a6369de0e8c68132ea4539e9abd9e14a8/crates/codegen/xai-grok-shell/src/session/acp_session_impl/tool_calls.rs)、[use_tool/input.rs](https://github.com/xai-org/grok-build/blob/2bdd1d6a6369de0e8c68132ea4539e9abd9e14a8/crates/codegen/xai-grok-tools/src/implementations/use_tool/input.rs) |
| [会话与消息](backends.md#会话与消息)：Claude 和 Grok 在后台命令结束后自行开启一轮 | `background.py` |
| [结果与接管](usage.md#结果与接管)：审批请求先于更早的结果交出，交出前不能批准；过长的提问和留言只给首尾，全文写入文件；agent 自行开启的一轮从开始就计入进度 | `delivery.py` |
| [会话与消息](backends.md#会话与消息)：Claude、Codex 和 Grok 的并发续接 | `resume.py` |
| [会话与消息](backends.md#会话与消息)：Grok 原生子 agent 在直接及 Axiopera 混合嵌套中的收件隔离 | `grok_native_identity.py`，Windows、Grok 1.0.67。原生 auto 宿主和 Axiopera work 宿主下，主会话均无法取走子会话的结果 |
| [会话与消息](backends.md#会话与消息)：Codex 原生子 agent 在直接及 Axiopera 混合嵌套中的收件隔离 | `codex_native_identity.py`，Windows、Codex 0.164.0。原生 full 权限宿主（`danger-full-access`）和 Axiopera work 宿主下，主会话均无法取走子线程的结果 |
| [会话与消息](backends.md#会话与消息)：Codex 内置子线程先结束时的结果和中途消息 | Windows、Codex 0.171.0，read 档实测。主线程用 `wait_agent` 等待子线程。子线程答完时任务仍在运行，收件箱无结果；此时 `send` 通过 `turn/steer` 进入原轮。该轮只交付一次，答复和用量均来自主线程。单元测试另覆盖子线程输入回显及跨线程同条目 ID 的文件审批。 |
| [宿主通知](backends.md#宿主通知)：Claude 和 Grok 在本轮进行中能否收到后台命令的完成通知 | `background.py busy` |
| [宿主通知](backends.md#宿主通知)：Codex 后台状态显示 | `status_watch_*` 测试覆盖后台状态与调用方隔离。Codex CLI 0.166.0 的 `thread/backgroundTerminals/list` 可列出 `/ps` 遗漏的任务；后台终端结束不会唤醒宿主。[启动事件去重](https://github.com/openai/codex/blob/rust-v0.166.0/codex-rs/app-server/src/bespoke_event_handling.rs#L1075)、[界面登记](https://github.com/openai/codex/blob/rust-v0.166.0/codex-rs/tui/src/chatwidget/command_lifecycle.rs#L35)、[async_watcher.rs](https://github.com/openai/codex/blob/83086188ae0614bd882818ff1aa23f3194962012/codex-rs/core/src/unified_exec/async_watcher.rs#L155-L243) |
| [宿主通知](backends.md#宿主通知)：Claude 内置子 agent 和 agent team teammate 空闲时能否被唤醒 | Windows、Claude Code 2.1.312。后台 `wait` 完成可唤醒内置子 agent；in-process teammate 需要前台 `wait`，空闲时 Monitor 也无法唤醒它。[claude-code#91503](https://github.com/anthropics/claude-code/issues/91503) |
| [宿主通知](backends.md#宿主通知)：Codex 推送通道，以及 TUI 退出后会话的卸载时间 | `codex_host_push.py`；TUI 退出后的 `thread/loaded/list`，覆盖共享 daemon 0.160.0 和 `--remote` 连接的 app-server 0.164.0。[config_toml.rs](https://github.com/openai/codex/blob/c1382380de69521303b416720a52f42d51af6248/codex-rs/config/src/config_toml.rs#L346-L348)、[config_toml.rs](https://github.com/openai/codex/blob/6aaac694803004a63c6f393d153c96d22521a6b9/codex-rs/config/src/config_toml.rs#L349-L352) |
| [宿主通知](backends.md#宿主通知)的 Codex 直推版本下限 | Windows，隔离目录和本地模拟模型。0.150.0 可接受空输入却忽略 `toolOutput`。用 0.150.0 和 0.151.0 的代理分别连接 0.150.0 共享 daemon，空闲、忙时均提示 `wait` 和 `inbox`，宿主没有收到新消息，结果各领取一次。0.151.0 共享 daemon 空闲时开启新轮，忙时送入原轮，模型均收到 `function_call_output`，`inbox` 无重复结果。[0.151.0 的转发逻辑](https://github.com/openai/codex/blob/rust-v0.151.0/codex-rs/app-server/src/request_processors/turn_processor.rs#L536-L593) |
| [Codex 推送与门铃](design.md#codex-推送与门铃)的升级处理 | Windows，隔离目录和本地模拟模型。重建旧版 Axiopera 的待确认批次后重启，Codex 0.150.0 和 0.151.0 均按 `clientId` 确认送达，未重复投递。0.150.0 已保存的直推目标在复查后移除，未推送的结果仍可用 `inbox` 领取。 |
| [Codex 推送与门铃](design.md#codex-推送与门铃)的接收与去重 | Windows，Codex 0.179.0 共享 daemon 和真实模型。单条长结果截短至 11,999 字节后，模型读到末尾随机码。四条事件分三批直推，分别为 12,000、11,999 和 802 字节，模型读到全部四个随机码，每条只交付一次。空闲时开启新轮，忙时送入原轮，两次均无新增用户消息。重建已发送、未确认的批次并重启 Axiopera 后，游标前移，宿主历史中只出现一次该批次。[轮次处理](https://github.com/openai/codex/blob/rust-v0.179.0/codex-rs/app-server/src/request_processors/turn_processor.rs#L712-L788)、[默认保留策略](https://github.com/openai/codex/blob/rust-v0.179.0/codex-rs/app-server-protocol/src/protocol/v2/turn.rs#L155-L162)、[TUI 回放](https://github.com/openai/codex/blob/rust-v0.179.0/codex-rs/tui/src/chatwidget/replay.rs#L924-L942) |
| [工具输出长度](design.md#codex-推送与门铃) | Windows，Codex 0.179.0，本地模型端点检查实际输入。模型目录未收录的模型完整收到 12,000 字节，12,001 字节时中间被截掉。自定义更低的工具输出上限仍可触发截断。Rust 测试 `tool_output_*` 覆盖分批、标签转义、多字节文本和全文路径。[默认预算](https://github.com/openai/codex/blob/rust-v0.179.0/codex-rs/models-manager/src/model_info.rs#L122)、[工具输出余量](https://github.com/openai/codex/blob/rust-v0.179.0/codex-rs/utils/output-truncation/src/lib.rs#L43-L47)、[历史截断](https://github.com/openai/codex/blob/rust-v0.179.0/codex-rs/core/src/context_manager/history.rs#L869-L879) |
| [宿主通知](backends.md#宿主通知)：Codex 用户消息的 `clientUserMessageId` 按 `clientId` 读回 | `codex_client_message_id.py`，Windows、Codex 0.167.0。start、steer 和 queue 消息在轮末可按 `clientId` 逐字读回，跨进程及 resume 后仍有效。steer 刚被接受时可能尚未入列表。字段自 0.136.0 源码起存在。[turn_processor.rs](https://github.com/openai/codex/blob/a956835d020762cb2b570053af06f643a11c0ecc/codex-rs/app-server/src/request_processors/turn_processor.rs#L618)、[thread_history.rs](https://github.com/openai/codex/blob/a956835d020762cb2b570053af06f643a11c0ecc/codex-rs/app-server-protocol/src/protocol/thread_history.rs#L517) |
| [宿主通知](backends.md#宿主通知)：只开关 feature 的 `-c` 不让 TUI 离开共享 daemon | 源码 Codex 0.164.0 [daemon_startup.rs](https://github.com/openai/codex/blob/6aaac694803004a63c6f393d153c96d22521a6b9/codex-rs/tui/src/daemon_startup.rs#L90-L126) |
| [宿主通知](backends.md#宿主通知)：Codex 门铃，包括宿主自行 `inbox` 后撤回提醒；app-server 客户端会话的来源为 `vscode` | `codex_doorbell.py`；Windows、Codex 0.169.0 实测：宿主收件后队列提醒被撤回。撤回失败时 ledger 保留队列 ID，daemon 重启后重试；原生队列已无该项时清理本地 ID |
| [宿主通知](backends.md#宿主通知)：Codex 插件 hook 在工具调用之后提醒，隐藏的工具仍可由 hook 调用；不调工具时由本轮之后的门铃提醒 | `codex_hooks.py` 验证 hook 与 MCP 的线程配置；桌面端实测覆盖已安装、已信任插件。自主收件的模型实测使用了服从调用间指令的提示 |
| [宿主通知](backends.md#宿主通知)：Grok monitor 在工具调用之后和空闲时送达 `watch` 的输出，以及它的速率和行长限制；monitor 启动的命令没有 `GROK_SESSION_ID` | `grok_monitor.py`。会话变量依据 monitor 与终端子进程的环境差异；送达实测使用了服从调用间指令的提示；字节数与速率上限依据源码。[Grok monitor rate_limiter.rs](https://github.com/xai-org/grok-build/blob/2bdd1d6a6369de0e8c68132ea4539e9abd9e14a8/crates/codegen/xai-grok-tools/src/implementations/grok_build/monitor/rate_limiter.rs)、[event.rs](https://github.com/xai-org/grok-build/blob/2bdd1d6a6369de0e8c68132ea4539e9abd9e14a8/crates/codegen/xai-grok-tools/src/implementations/grok_build/monitor/event.rs) |
| [Skill 与 Codex 插件](usage.md#skill-与-codex-插件)的读取位置 | Windows 11 上用 Grok 1.0.112 的 `grok inspect --json` 和 OpenCode 2.6.6 发给本机模型的请求，验证两者都会读取 [Claude 目录](https://code.claude.com/docs/en/skills)和共享目录。[OpenCode 发现规则](https://opencode.ai/docs/skills/) |
| [Codex 独立 Skill](usage.md#skill-与-codex-插件)的兼容目录 | 在隔离主目录将旧文件迁到 `~/.codex/skills/`，设置 `CODEX_HOME` 指向该主目录下的 `.codex`。Windows 11 的 Codex CLI 0.179.0 和 WSL2 的 0.162.1 执行 `debug prompt-input` 均列出新名称，文件路径只出现一次。两处同时放同名副本时，WSL2 上会列出两项。[发现源码](https://github.com/openai/codex/blob/rust-v0.179.0/codex-rs/ext/skills/src/host_roots.rs#L140-L166) |
| [Skill 与 Codex 插件](usage.md#skill-与-codex-插件)的显式调用 | Windows 11 上用 Codex CLI 0.179.0 的 `codex exec` 向本机模型发送两次独立请求。迁移后两次请求都列出新名称。普通请求中 Skill 正文出现 0 次，显式调用 `$axiopera-multi-harness-delegation` 时出现 1 次。[Codex Skill 文档](https://developers.openai.com/codex/skills/) |
| [Skill 与 Codex 插件](usage.md#skill-与-codex-插件)：Codex 插件的安装、卸载和卸载后的残留，包括 hook 的信任记录和内容基线 | 手动实验：在临时 `CODEX_HOME` 中和桌面端分别安装、信任和卸载，再运行 `axiopera plugin cleanup`；源码 Codex 0.164.0 [plugin_trust.rs](https://github.com/openai/codex/blob/6aaac694803004a63c6f393d153c96d22521a6b9/codex-rs/hooks/src/engine/plugin_trust.rs#L51-L117) |
| [Skill 与 Codex 插件](usage.md#skill-与-codex-插件)：Codex 插件的更新 | 手动实验：Codex CLI 0.177.3，临时 `CODEX_HOME` 中 marketplace 所跟的分支从 v0.5.5 移到 v0.5.6 后运行 `codex plugin marketplace upgrade axiopera`，marketplace 快照和已安装插件的缓存都变为 0.5.6 |
| [Skill 与 Codex 插件](usage.md#skill-与-codex-插件)：插件内 Skill 改名 | Codex CLI 0.179.0 在临时 `CODEX_HOME` 中通过 Git marketplace 将 v0.5.6 插件升级到改名测试版，初始列表只保留新插件入口。独立安装的旧版仍会单独列出。 |
| [Skill 与 Codex 插件](usage.md#skill-与-codex-插件)：卸载不结束已打开会话中的 hook 进程 | 手动实验：桌面端 |
| [宿主通知](backends.md#宿主通知)：VS Code 的 hook 支持与插件加载 | 维护者确认 [openai/codex#17930](https://github.com/openai/codex/issues/17930)；Codex 0.164.0 [插件加载](https://github.com/openai/codex/blob/6aaac694803004a63c6f393d153c96d22521a6b9/codex-rs/core-plugins/src/manager.rs#L698-L702)、[hook 加载](https://github.com/openai/codex/blob/6aaac694803004a63c6f393d153c96d22521a6b9/codex-rs/core-plugins/src/manager.rs#L1004-L1023) |
| [Skill 与 Codex 插件](usage.md#skill-与-codex-插件)：TUI 启动时的 hook 确认，以及需要重新信任的条件 | 源码 Codex 0.163.0 [startup_hooks_review.rs](https://github.com/openai/codex/blob/83086188ae0614bd882818ff1aa23f3194962012/codex-rs/tui/src/startup_hooks_review.rs)、[discovery.rs](https://github.com/openai/codex/blob/83086188ae0614bd882818ff1aa23f3194962012/codex-rs/hooks/src/engine/discovery.rs#L666)；0.164.0 [plugin_trust.rs](https://github.com/openai/codex/blob/6aaac694803004a63c6f393d153c96d22521a6b9/codex-rs/hooks/src/engine/plugin_trust.rs)、[plugin_fingerprint.rs](https://github.com/openai/codex/blob/6aaac694803004a63c6f393d153c96d22521a6b9/codex-rs/hooks/src/engine/plugin_fingerprint.rs) |
| [Skill 与 Codex 插件](usage.md#skill-与-codex-插件)：hook 的开销 | 手动实验：直接调用 debug 构建的 `axiopera mcp --codex-hooks`，daemon 未运行和运行时各 20 次 |
| [宿主通知](backends.md#宿主通知)：队列的检查间隔和分发规则 | 源码 [Codex queue service.rs](https://github.com/openai/codex/blob/83086188ae0614bd882818ff1aa23f3194962012/codex-rs/ext/queue/src/service.rs#L89-L245) |
| [宿主通知](backends.md#宿主通知)：Claude Code VS Code 扩展的后台 `wait` 唤醒；Codex 桌面端和 VS Code 扩展的私有 app-server；桌面端处理外部排入的队列消息 | 手动实验 |
| [宿主通知](backends.md#宿主通知)：不向 Claude inbox socket 推送 | 手动实验；文档 [Claude 跨会话消息](https://code.claude.com/docs/en/cross-session-messaging) |
| [宿主通知](backends.md#宿主通知)：Windows 上 Codex 的退出码 | 手动实验；源码 [Codex shell.rs](https://github.com/openai/codex/blob/ce0323f2f2d3b25e82806cd555237da3db4e1897/codex-rs/core/src/shell.rs#L34-L40) |
| [daemon 生命周期](design.md#daemon-生命周期)：Windows 进程存活、Job 取消和命名管道权限 | `daemon_job.py`、`ipc_sandbox.py`、`winproc/` |
| [daemon 生命周期](design.md#daemon-生命周期)：daemon 不占用启动它的目录，子进程在 `daemon/` 下运行 | 手动实验，临时 `AXIOPERA_HOME`。Windows：调用方不在 Job 中、在允许 breakaway 的 Job 中、在禁止 breakaway 的 Job 中，daemon 运行期间都能删除启动目录。WSL2 Ubuntu：daemon 的 `/proc/<pid>/cwd` 为 `daemon/`，数据目录为相对路径时仍是启动目录。`codex_doorbell.py`、`codex_host_push.py`，Windows、Codex 0.177.3 |
| [身份与 IPC](design.md#身份与-ipc)：Codex Windows sandbox 中的进程不能为 daemon 的管道另建实例，抢先创建的管道被客户端拒绝；sandbox 中的新旧客户端仍能连接 | `pipe_squat.py`，Windows、Codex 0.166.0；覆盖服务端进程身份与管道实例权限 |
| [身份与 IPC](design.md#身份与-ipc)：Linux 客户端在 sandbox 中启动 daemon 的条件 | WSL2。Grok 1.0.52 允许工作区内的 daemon 启动并在宿主退出后继续运行。Codex 0.162.1 的 read-only、workspace 模式均阻止 socket 连接。Claude 2.1.296 默认阻止连接；允许 Unix socket 且数据目录在工作区内时，daemon 跟随 PID 命名空间退出。macOS 的 Claude sandbox 启动行为依据用户反馈 |
| [指定调用方](usage.md#指定调用方)、跨机器的[宿主通知](backends.md#宿主通知)：会话变量传不过边界时用 `--caller` 分开收件，Claude 的后台 `wait` 和 Grok monitor 照常送达；子 agent 的 `--caller` 离不开所在任务 | Ubuntu 24.04、Axiopera 0.3.2 的 SSH 用户反馈；Windows Claude 2.1.322 和 Grok 1.0.67 经 WSL2 的实测。显式调用方隔离收件，Claude 后台 wait 可唤醒，Grok monitor 在工具调用之间送达；子任务仍受原任务的身份和档位限制 |

问题回执和回答队列由 `question_receipts_match_the_task_answer_route` 覆盖；Grok 宿主及子任务的收件指引由 `grok_spawn_receipts_use_the_callers_monitor` 覆盖。

## CodeBuddy CLI 2.190.0

依据为 `@tencent-ai/codebuddy-code@2.190.0` 源码及隔离临时目录中的 Windows 11 与 WSL2 Ubuntu 实测探针（使用本地 mock HTTP 端点，测试后全部清理），关键协议分支由 Rust 单元测试覆盖。

| 范围 | 依据与结果 |
|---|---|
| stream-json 与会话 | 验证 `-p --input-format stream-json --output-format stream-json --verbose --replay-user-messages`、`--session-id` / `--resume` 跨进程续接切档、`system/init` 携带 `session_id` 与 `model`、会话路径 `<config>/projects/<slug>/<id>.jsonl` 的路径规范化与超长 djb2 base36 哈希；回归测试见 `src/agent/codebuddy.rs` 的 `tier_session_and_model_arguments`、`native_session_slugs_preserve_unicode_and_hash_long_names`。 |
| 审批、撤回与文件记录 | 验证 `can_use_tool` 自动下发、单次应答格式 `allowed` / `updatedInput` / `reason`、`control_cancel_request` 撤回待决审批、`tool_result` 的 `is_error` 标记及未批准 `.mcp.json` 在 headless 中不自动启动；回归测试见 `src/agent/codebuddy.rs` 的 `protocol_routes_approvals_and_accepts_steer_while_waiting`、`edit_tools_record_file_changed_only_after_successful_tool_result`。 |
| 中途消息与后台任务 | 验证运行中及等待 `can_use_tool` 审批期间 `steer` 生效、空闲返回 `steered:false` + `reason:"idle"`、`isReplay:true` 按 `uuid` 回显、后台任务 `task_started` / `task_updated` / `task_notification` 及 `drainWait` 自动开续轮；回归测试见 `src/agent/codebuddy.rs` 的 `replay_prefers_uuid_and_background_notifications_wake_once`、`steer_status_and_one_shot_permissions`。 |
| 模型目录与脱敏 | 验证 `initialize` 返回 `currentModelId`、`models` 及需省略的 `account.token`，`get_available_models` 返回 `rawModels`（含 `aliases`、`disabled`、`reasoning.supportedEfforts`）；回归测试见 `src/agent/models.rs` 的 `codebuddy_queries_current_model_aliases_and_reasoning`、`codebuddy_native_effort_only_reports_efforts_supported_by_current_model`。 |
| 宿主身份与唤醒 | 验证原生 `Agent` 子任务 shell 持有独立 `CODEBUDDY_SESSION_ID`，TUI 空闲与忙碌状态下后台 shell `axiopera wait` 均能唤醒宿主；回归测试见 `src/identity.rs`、`src/daemon/tests.rs`。 |
| 沙箱与 IPC | Windows 实测 `@tencent-ai/sandbox-cli-win32-x64`（`tsbx.dll`）：默认未启用，启用时命名管道可达且 `IsTokenRestricted` 为 false、非 AppContainer；WSL2 Ubuntu 实测 `@tencent-ai/sandbox-cli-linux-x64`：设置 `NoNewPrivs=1`、`Seccomp=2`，Unix socket 可达。 |

## Antigravity CLI 1.5.11

Windows 11 上的原生 CLI 与 Axiopera 任务验证结果如下。

| 范围 | 结果 |
|---|---|
| 个人命令禁令 | 对同一条按名称禁止的命令，`agy -p` 报告命中 `permissions.deny`。`agy acp --process-per-session` 在默认权限模式下，无论有无该规则都发出 `session/request_permission`。探针在两种条件下均回复拒绝；1.5.7 实测命令和文件操作经批准后执行。 |
| 任务权限与续接 | read 可用 `list_directory` 查找未知文件、用 `read_file` 读取，并通过会话 MCP 调用 `answers`。目录工具拒绝指向工作区外的 Windows 目录联接。已有只读会话续接后也能使用目录工具。full 可写文件，可在原会话切至 work；切入 read 需要新任务。运行中的任务可取消。 |
| 中途消息与宿主收件 | work 子任务可在本轮采纳 `send`，轮末未读数为零。宿主的后台 `wait` 可唤醒空闲会话；工作中的宿主可在相邻工具调用间用 `inbox` 取结果。Windows auto 沙箱中的 `wait` 和 `inbox` 需要获准在沙箱外运行。 |
| 原生子会话 | work 父任务能在首轮结束后交付子任务结果。审批包含子会话 ID 和完整命令；双子会话的批准、拒绝和取消各自独立。模拟 ACP 覆盖并发创建部分失败、创建回复与子会话记录乱序、父会话答复先于子会话记录可读时的唤醒。 |
| 模型与强度 | 同一目录下，原生终端使用 Hydrogen / High，原生 ACP 新会话使用 Argon / Medium。Axiopera 的查询及新任务继承可用的终端偏好；显式指定的模型和强度生效。跨进程续接保留任务原值。模拟 ACP 覆盖终端偏好被拒时的启动和目录回退。 |
| 模型目录 | 文本和 JSON 均按模型列出强度。实测目录中，Argon、Flash、Opus、Sonnet 有 low、medium、high，Hydrogen 另有 xhigh，Orchestrator、GPT-OSS 无独立强度菜单。逐模型查询保留派发默认值。 |

## AGY 新版 ACP 的最低版本

Axiopera 0.6.0 要求 AGY **1.5.16** 或更高版本。Windows 11 上用官方 x64 发行包、独立用户目录和本地 Gemini 模型夹具复测。1.5.15 的模型查询和三档派发均提示升级。1.5.16 和 1.6.3 都通过以下检查。

- 模型查询成功。托管 full 任务在后台命令结束前保持运行。轮中发送一条消息，记录一次 `input_read`。脚本放行后 `wait` 返回，首轮结果同时包含消息和脚本输出。
- 原生 ACP 的 `default` 模式下，两个子任务的审批同时到达父会话，`toolCallId` 含不同的子会话 ID。一批批准一个、拒绝另一个，只有获准的脚本写入文件。另一批直接取消，两个脚本均未写入。
- 该夹具下原生 ACP 未提供 `auto`。Axiopera 0.5.6 和 0.6.0 的 `work` 均在设置模式时收到 `-32602`。托管 `work` 的实测见下方历史对照。

早期版本对照如下。

| AGY | 普通后台命令 | 两个原生子任务并发审批 |
|---|---|---|
| 1.5.14 | 脚本在工作区等待放行。父会话先返回 `end_turn`，放行后脚本才写出随机值。 | — |
| 1.5.15 | 同一用例中，放行后脚本写出随机值，父轮带回该值才返回。 | 仅连接父会话时，`default` 和严格审批的 `auto` 都在两个子任务发起命令后等了 76 秒，未收到审批，两份标记均未写入。对照组在 `auto` 下分别 `session/load` 两个子会话，收到两个请求，只有获准的脚本写入标记。 |
| 1.5.16 | 原生 ACP 等到脚本写入才返回。通过 Axiopera 派发的 work 任务也在写入后才结束等待，结果含同一随机值，状态为 idle。 | 仅连接父会话。`default` 和严格审批的 `auto` 均验证了一项批准、一项拒绝，`auto` 另测了取消。每组两个审批同时待决，`toolCallId` 的 UUID 前缀与实际发起命令的子会话一一对应。拒绝一项后，另一项延时 12 秒写入标记，父轮等到写入后才返回。 |

上游分别在 [1.5.15](https://github.com/google-antigravity/antigravity-cli/releases/tag/1.5.15) 和 [1.5.16](https://github.com/google-antigravity/antigravity-cli/releases/tag/1.5.16) 的发行说明中记录了后台轮次和子任务审批的变更。

此前通过 Axiopera 派发两个同轮请求审批的子任务，AGY 1.5.16 和 1.5.17 均只连接父会话，审批标注的子会话 ID 与实际发起命令的记录一致。拒绝一个、批准另一个后，只有获准的脚本在延时 14 秒后写入标记。`wait` 在写入后返回，取走轮末结果后再次 `wait` 返回空闲退出码 4。

## Antigravity CLI 1.5.17

Windows 11，使用临时 AGY 用户目录、工作区和 Axiopera daemon。

| 范围 | 实测结果 |
|---|---|
| 后台任务与中途消息 | work 任务用原生 `run_command` 在后台启动脚本。脚本延时 14 秒后写入并输出随机值，`axiopera wait` 在写入后返回。另在脚本运行期间发送带独立随机值的 `send`，同一轮的结果包含两个值，记录有 `input_read`，任务进入 idle。 |
| 原生子任务审批 | 仅连接父 ACP 会话，同时派两个子任务。`default` 和启用严格审批的 `auto` 均把请求发到父 `sessionId`，`toolCallId` 中冒号前的 UUID 分别与实际发起操作的子会话一致。批准一个、拒绝或取消另一个请求，只有获准的脚本写入标记。 |
| 托管子任务收尾与取消 | Axiopera 0.5.3 发版构建在两次派发中均遇到被拒子会话停在 `GENERIC/ERROR`，父轮已交付，任务仍为 running。改用父 ACP 会话后，相同用例在一轮内进入 idle。另在两个请求均待审批时取消任务，两个审批随即失效，两份脚本均未启动。 |
| work 文件访问 | 原生 `--sandbox` 加 `auto` 时，`read_file` 读出同级临时 Git 仓库文件的随机值，`edit_file` 替换原行，全程没有审批请求。 |
| read 工具 | 自定义 agent 新建会话首轮未调用客户端 MCP 的 `answers`。对同一会话执行 `session/resume` 后，调用返回随机回执。声明原生 `list_dir`、`find_by_name` 后，仍未找到随机嵌套文件。托管 read 首轮实际调用 `answers`、`list_directory` 和 `read_file`，返回文件中的随机值。 |
| 模型与冷续接 | 终端分别选中 Hydrogen / Low、Carbon / High 时，同目录新建的原生 ACP 会话均选中 Neon / High。显式选中上述组合或 Orchestrator (Carbon) 并完成一轮后，跨进程原生续接均回到 Neon / High。托管任务继承 Flash / Medium。停止 daemon 并把终端偏好改成 Carbon / High 后，原任务以同一会话 ID 和 Flash / Medium 恢复，凭对话历史返回上轮随机值。 |
| Orchestrator 角色 | 规划设为 Carbon / Low，执行设为 Hydrogen / Medium，同一文件任务在原生终端的会话记录中分别使用 `gemini-4-carbon-low` 和 `gemini-4-hydrogen-medium`。原生 ACP 和 Axiopera 均完成了文件操作，两者记录的模型名均为 `gemini-pro-orchestrator` 和 `gemini-flash-worker-agy`。这两个名称不足以核实服务端使用的角色模型和强度。 |

## Antigravity CLI 1.5.20

`python spikes/agy_read.py <agy-1.5.20> --legacy-agy <agy-1.5.17>` 验证 read 新建、冷续接、自定义模型报错和版本切换。旧版任务在新版中续接后保留原会话和专用 agent。新版默认 agent 创建的 read 任务在旧版上续接时会提示升级。

Windows 上，新建 read 任务和停止 daemon 后的原会话续接都能读文件、按文件名和正文找到嵌套文件、列目录、取回回答。原生 `search_web` 把查询送到带 Google Search 的模型请求，本机模拟服务返回的来源和摘要均交给主模型。写文件、shell、原生子任务和第三方 MCP 工具的调用均被任务 hook 拒绝。

同一目录和不同目录的两项独立任务并发运行、再同时冷续接，共五组、二十轮。每项任务都从自己的目录读回预设文件名，收件和续接历史与自身匹配。后台任务等待、子任务并发审批一准一拒、取消均能完成收尾。原生会话压缩后追加一轮再用 `compact --undo` 恢复备份，会话 ID 相同，后续模型请求的历史少了追加的那轮。

## Antigravity CLI 1.5.26

Windows 11，在隔离工作区对原生 `agy acp` 实测默认 agent 与自定义只读 agent（`tools: [read_file]`、`inheritMcp: false`、`mainAgent: true`），统一选用 `gemini-4-neon-low`，排除其他并发请求并以 `agy usage --json` 稳定读数做四组交错对照（default-1、custom-1、default-2、custom-2）：

- 两组默认 agent 单轮输入约 12.7k tokens，单轮周配额消耗 `0.000320`–`0.000321`（约 `2.52e-5 / 1k tok`）；
- 两组自定义 agent 单轮输入约 5.5k tokens，单轮周配额消耗 `0.000141`（约 `2.55e-5 / 1k tok`），按输出权重折算后与默认 agent 为 `1.00×` 同费率，单轮总配额消耗约低 56%，确认此前 4× 额外扣费已撤回。

1.5.26 将 ACP 客户端 MCP 服务器默认改为经 `call_mcp_tool` 懒加载；在 `session/new` 与 `session/resume` 传入 `_meta.antigravity.eagerMcpServers: ["axiopera"]` 后，自定义 agent 首轮即可直接声明全部 Axiopera MCP 工具（无需额外 `session/resume`）。`python spikes/agy_read.py <agy-1.5.26>` 全部通过：新建只读任务和冷续接均能使用 `read_file`、原生 `search_web`（命中 Google Search 端点）与 5 个 Axiopera MCP 工具，同时模型声明中不含 `write_file`、`edit_file`、`run_command`、`invoke_subagent` 和个人 MCP 工具；0.5.4 遗留的 `agy-read-hook` 只读任务冷续接仍按 hook 放行只读调用并拒绝写入、shell、子任务与个人 MCP。

Windows 上同步以 `spikes/opencode_managed.py`、`spikes/opencode_models.py` 验证 OpenCode 2.4.5 全部通过；以隔离 `AXIOPERA_HOME` 验证 `axiopera models` 在 Claude Code 2.1.337、Grok 1.0.104、AGY 1.5.26 上正常返回目录。

## DeepSeek Harness

Windows 上用真实 DSH 和本地模型夹具运行 `python spikes/dsh_managed.py <dsh 的 lib/bin.js>`。省略 `--tier` 或指定 `work` 时，派发在创建任务前被拒绝。`send --tier work` 也会被拒绝，原任务的档位和输入队列保持不变。探针在独立的 Web profile 下验证模型目录、按任务选模、只读工具、问答、full 档写入和命令执行、轮中输入、后台作业唤醒、取消和冷续接。取消后延迟写入未发生，续接时未消费已撤销的消息。探针会拦截并报告浏览器启动尝试。`--effort high` 到达模型请求，无效档位在推理前被拒绝。另用第二个 DSH 进程持有或续写会话，Axiopera 均在派发新输入前识别接管。

在临时 Web profile 安装仓库的 DSH 插件后，由原生 PowerShell 派发 Pi read 任务。DSH 忙时在同一轮收到提醒，空闲时被唤醒，两种情况均由 `axiopera_inbox` 取回结果。Windows 默认沙箱下，派发命令使用单次提权。

## Pi 与 OpenCode 的模型和任务显示

模型探针在隔离的用户目录和项目中启动原生 TUI 和 Axiopera 任务，用本机 HTTP 服务记录模型 ID、推理强度，再与 `models`、`status`、`log` 和 `inbox` 对照。Pi 和 OpenCode 均需显式指定支持的权限档位。省略 `--tier` 和指定 `work` 的四次派发均在创建任务前返回错误。

### Pi

Windows 上，`pi_rpc.py` 对 Pi 1.7.0 和 1.11.0 均验证了自定义配置目录的冷续接与原生接管。停止 daemon 并清除调用方的 `PI_CODING_AGENT_DIR` 后，任务沿用原目录。随后显式切换到第二个目录并移除旧目录的模型配置，任务仍用同一会话 ID 完成一轮。在新 PowerShell 中执行 `detach` 给出的 `pi --agent-dir … --session …`，模型收到原对话历史。两个目录名均含空格、撇号及美元符号。[Pi 1.7.0 变更记录](https://github.com/earendil-works/pi/blob/v1.7.0/packages/coding-agent/CHANGELOG.md#170)

两版的 `pi_models.py` 用例均覆盖 `models.json` 语法错误和字段类型错误。查询返回错误类别，没有可用模型时，失败任务也显示该类别。另一个扩展注册可用模型时，查询列出该模型，实际派发完成并在日志中记录配置警告。

`python spikes/pi_models.py <pi>` 逐项对照 Pi 1.6.0 原生目录和强度菜单，覆盖普通、自定义和无推理模型。自定义模型的 `max` 档在请求中映射为 `maximum`；无推理模型只列 `off`，请求中省略推理参数。目录查询不发送推理请求。

默认模型为 `research`、全局强度为 `medium`，该模型单设 `high` 时，新 TUI 和无覆盖派发均使用 `research/high`。在已打开的 TUI 切到 `draft/low` 后，新任务仍用 `research/high`。只传 `--model fixture/draft` 或在 Axiopera 配置中指定该模型，实际请求使用 `draft/medium`。[Pi 新会话选择](https://github.com/earendil-works/pi/blob/faac585884ae2c013a6b1400f3e9e77f10b34bac/packages/coding-agent/src/core/sdk.ts#L219-L277)

Windows 和 WSL2 Ubuntu 上均用两个延迟发现模型的 provider 复测，Linux 覆盖官方二进制和 npm 安装。一个 provider 预置无推理能力的模型，另一个初始目录为空。刷新后两者都能列出 `discovered`，实际请求均使用 `discovered/medium`。修改全局偏好后，冷续接保留原会话的 `high`。一个 provider 离线时仍能列出其他可用模型。无凭据且没有可用模型时，`models pi` 只报告空目录。[Pi 原生后台刷新](https://github.com/earendil-works/pi/blob/faac585884ae2c013a6b1400f3e9e77f10b34bac/packages/coding-agent/src/main.ts#L1020-L1032)

### OpenCode

`python spikes/opencode_models.py <opencode>` 保存模型和 variant，再关闭并重开原生 TUI。OpenCode 2.3.2（Windows、WSL2 Ubuntu）和 2.4.3（Windows）均验证了以下四组。TUI、`models opencode` 的派发默认值和 read/full 的实际请求一致。表中省略 provider 名 `fixture/`。

| 项目和终端设置 | 模型 / 强度 |
|---|---|
| 项目指定 `alpha#high` | `alpha/high` |
| 同一项目，默认主 agent `focus` 指定 `beta#low` | `beta/low` |
| 同上，TUI 为 `beta` 保存 `high` | `beta/high` |
| 仅在 TUI 最近使用过 `gamma/high` | `gamma/high` |

模型 ID 与原生 `opencode models --standalone` 一致，每个模型的候选强度与服务目录一致。只覆盖模型、只覆盖强度、同时覆盖，以及通过 Axiopera 配置选择模型，均核对了实际请求。项目指定 `focus` 时，read 和 full 的原生会话记录均为 `focus`，请求中带有它的专属系统指令。2.3.2 的模型端点等待项目插件完成注册。Windows 上，2.4.3 的延迟插件激活期间，模型目录先返回空数组或内置模型。项目插件清单发布后，目录只列出夹具模型，显式派发使用指定模型和项目主 agent。项目没有可用模型时，查询返回空目录。[2.4.3 插件清单](https://github.com/anomalyco/opencode/blob/v2.4.3/packages/core/src/plugin.ts)、[2.3.2 模型端点](https://github.com/anomalyco/opencode/blob/c0ad18b402eb2827fc1ee71c171b1177b3fc02d1/packages/server/src/location.ts#L36-L50)、[TUI 模型与强度选择](https://github.com/anomalyco/opencode/blob/c0ad18b402eb2827fc1ee71c171b1177b3fc02d1/packages/tui/src/context/local.tsx#L173-L253)

Windows 上用 OpenCode 2.3.2、2.4.5 和 2.6.7 验证冷续接。将项目默认值从 `alpha/high` 改为 `beta/low`，重启 daemon 后用 Axiopera 0.6.0 开发版续接，原生会话 ID 均不变。

- 0.6.0 开发版创建的任务在三个版本上都保留 `alpha/high`，实际请求与 `status` 一致，见 `opencode_models.py` 的 `resume-project` 用例。另将插件加载延迟 1.8 秒，续接后请求中仍包含原主 agent `focus` 的专属指令。
- Axiopera 0.5.1 创建的任务在 OpenCode 2.3.2 上从 `alpha` 切到 `beta`，在 2.4.5 和 2.6.7 上仍用 `alpha`。三个版本的原生会话模型字段在续接前后均为空。

### top

Windows 终端实测覆盖 40、80 和 150 列。150 列显示完整模型和强度。40 列仍完整显示 `approval` 和返回键，长中文任务名也给状态留出空间。OpenCode 的读写行显示目标文件，shell 行显示实际命令。批准和拒绝写入两次实测中，审批前都能看见目标路径。[OpenCode 工具事件](https://github.com/anomalyco/opencode/blob/c0ad18b402eb2827fc1ee71c171b1177b3fc02d1/packages/schema/src/session-event.ts#L458-L496)

OpenCode 后台 shell 和 Pi 的 `@tintinweb/pi-subagents` 0.26.2 均在首轮结束后显示 `running` 和后台工作提示，子任务完成后进入第二轮，最终显示 `idle` 和两轮结果。

## update

`python spikes/update.py` 在临时目录中更新一份 Axiopera，隔离数据目录和用户主目录。探针检查另一个进程运行旧文件时的替换、运行中任务阻止替换、停止空闲 daemon 和新 daemon 启动后清理旧文件。Codex 独立版目标已有自定义内容时，两处文件都保留。移除冲突后重复更新，共享副本迁到 Codex 目录。`--axiopera` 传入版本号低于最新 Release 的构建时，再从 Release 更新。探针用 rustc 编译一个不应答的替身 agent。

Windows 11 上用 v0.2.2、v0.3.1、v0.4.0、v0.5.0、v0.5.6 的独立 Skill 验证五种历史内容。程序已是最新版时，`update --check` 保持文件不变，`update` 迁移旧名，再次执行保持修改时间不变。用两个内置 Skill 内容不同的构建运行 `update --from`，确认写入第二个构建的内容。Windows 目录联接和 WSL2 Ubuntu 符号链接指向的共享文件均保留。

Windows 11 和 WSL2 Ubuntu 24.04 上，版本号改为 0.5.4 的构建更新后与 Release 0.5.6 的可执行文件逐字节一致。Ubuntu 上经符号链接调用时，被替换的是链接指向的文件。macOS 未做端到端验证，替换与进程列举由单元测试 `a_running_executable_is_replaced` 覆盖，随 CI 在三个系统上运行。

| 结论 | 依据 |
|---|---|
| 运行中的可执行文件只能改名替换 | Windows 11 上覆盖和删除分别返回错误 32 和 5，改名成功，进程退出后旧文件可删。Ubuntu 24.04 上覆盖返回 `ETXTBSY`，改名覆盖后旧进程继续运行。 |
| 列举运行旧文件的进程 | Windows 11 上 `QueryFullProcessImageNameW` 对运行已改名文件的进程返回改名后的路径，ToolHelp 快照仍给出启动时的文件名。Ubuntu 24.04 上 `/proc/<pid>/exe` 对已被替换的文件带 ` (deleted)` 后缀。 |
| 使用 System32 的 `curl` 和 `tar` | Windows 11 自带 curl 8.21.0 和 bsdtar 3.8.9，在含中文和空格的路径下完成下载和 zip 解压。Git for Windows 的 GNU tar 报 zip 不是 tar 归档。 |
| 读取跳转而不调用 API | 未登录请求 GitHub API 的响应头为 `X-RateLimit-Limit: 60`。`releases/latest` 返回 302，`Location` 指向带 tag 的发布页。curl 带 `-L` 时 `redirect_url` 为空，`url_effective` 是该发布页。 |
| 用 `daemon/lock` 确认没有 daemon | Windows 11 上用反斜杠写法的数据目录启动 daemon，再用正斜杠写法运行 `update --from`：两种写法对应不同的管道名，命令连不上 daemon，5 秒后因取不到锁而拒绝，可执行文件未变。 |
| Windows 系统代理 | [curl 手册](https://curl.se/docs/manpage.html)只从 `--proxy`、环境变量和配置文件取代理。Windows 11 上开启系统代理且未设置代理环境变量时，curl 的详细输出显示查询 `releases/latest` 和下载压缩包都经系统设置中的代理服务器建立 CONNECT 隧道，版本号改为 0.5.4 的构建更新后与 Release 0.5.6 的可执行文件逐字节一致。 |
| 不内置 TLS | Windows x64 发布构建为 4.77 MB，reqwest 启用 `rustls-tls` 后为 6.02 MB，启用 `native-tls` 后为 4.88 MB。`native-tls` 在 Linux 上依赖 OpenSSL。 |

## 探针

`python spikes/daemon_restart.py` 连续五次在 `daemon stop` 返回后立即并发启动两个客户端，核对两者都连到同一个新进程。

Python 探针使用 Python 3.12 或更高版本。Pi、DSH 和 OpenCode 的 Python 探针以待测 CLI 路径为首个参数，在临时目录中使用本机模型服务，无需模型凭据。`pi_extensions.py` 的 `host` 模式使用 Git，`subagents` 模式会从 npm 下载两个固定版本的插件。`pi_watch.mjs` 只需 Node.js 24 或更高版本和编译好的 Axiopera。

Claude、Codex 和 Grok 探针默认查找本机 CLI，调用在线模型的用例需要已登录的 CLI 或有效模型凭据，并消耗对应额度。可用 `AXIOPERA_PROBE_CLAUDE`、`AXIOPERA_PROBE_CODEX`、`AXIOPERA_PROBE_GROK` 指定可执行文件路径。各脚本顶部列出参数。

调用 Axiopera 的探针使用 `target/debug/axiopera`，Windows 使用对应 `.exe`，先运行 `cargo build --locked`。交互终端探针在 Windows 上需要 `python -m pip install pywinpty`。`daemon_job.py`、`ipc_sandbox.py` 和 `pipe_squat.py` 仅用于 Windows，先构建辅助程序：

```sh
cargo build --release --locked --manifest-path spikes/winproc/Cargo.toml
```

例如：

```sh
python spikes/host_e2e.py claude
python spikes/message_receipts.py codex
python spikes/read_mcp.py grok
```

手动验证 daemon 时，用临时 `AXIOPERA_HOME` 隔离数据目录。测试结束后停止该 daemon，删除测试目录和测试创建的原生会话。`probe.forget_sessions` 清理指定测试工作目录下的 Claude、Grok 会话；Codex 会话需按探针取得的 thread ID 清理，`resume.py` 有 `thread/delete` 示例。

协议排查可在启动测试 daemon 前设置 `AXIOPERA_TRACE_PROTOCOL=1`。原始收发内容写入 `tasks/<id>/protocol.log`，可能包含任务内容和工具参数。测试结束后连同测试数据目录删除。
