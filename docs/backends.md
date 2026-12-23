# 后端协议与权限

本文记录 Axiopera 依赖的后端行为，参数映射以 `src/agent/` 的实现为准。已测版本见[验证与依据](verification.md)，升级时需重新判断的限制见[上游问题与复测](upstream-issues.md)。

## 权限

`read/work/full` 使用各后端的原生权限模式和工具开关。Axiopera 转发原生审批，批准或拒绝只对该请求生效。

| 后端 | read | work | full |
|---|---|---|---|
| CodeBuddy CLI | `default`，开放查询工具与 Bash、PowerShell 并放行 `axiopera` 命令，用户已有规则仍生效；关闭 MCP，其余需审批请求全部拒绝 | `auto`，分类器拒绝或失败时直接拒绝，用户禁用分类器时回落到 `default` | `bypassPermissions`，显式 `permissions.deny` 仍生效 |
| Claude Code | `default`，移除 Edit、Write、NotebookEdit、Agent，通过 stdio 接审批 | `auto` | `bypassPermissions` |
| Codex | `read-only`，`never`，reviewer 为 `user` | `workspace-write`，`on-request`，reviewer 为 `auto_review` | `danger-full-access`，`on-request`，reviewer 为 `user` |
| Grok Build | ask 模式，移除写入、子 agent、工作流、定时任务、媒体生成和 MCP 入口 | `autoMode:true`、`yoloMode:false` | `yoloMode:true` |
| Antigravity CLI | 任务专用只读 agent，仅声明 `read_file`、`search_web` 并关闭个人 MCP 继承，搭配 Axiopera 工作区列目录、搜索与任务通信 MCP；0.5.4 创建的默认 agent 只读任务续接时沿用其 `PreToolUse` hook | 原生 `--sandbox` 和 `auto` 模式 | 原生 `--dangerously-skip-permissions` |
| Pi | `read`、`grep`、`find`、`ls` 和 Axiopera 通信工具 | 不支持 | Pi RPC，沿用本机工具和扩展 |
| DSH | `read-only`，只开放读取、搜索和 Axiopera MCP 工具 | 不支持 | `danger-full-access`，审批策略为 `never` |
| OpenCode v2 | 原生 read、glob、grep 和 Axiopera MCP 通信、目录工具 | 不支持 | 原生主 agent，使用其权限和项目规则，单次审批转给调用方 |

Pi read 禁用用户扩展和 MCP，只加载 Axiopera 的 RPC 扩展，提供 `ask`、`tell`、`answers`。扩展注册的模型仅在 full 可用。读取范围取决于进程的文件权限，`find` 依赖 `fd`。

DSH 使用 `standard` preset。read 保留 `read`、`read_image`、`glob`、`grep`，另有 Axiopera 的工作区查询和通信工具。full 允许文件编辑、原生 shell、后台作业、Skill、待办和网页读取。托管任务关闭原生子代理、定时任务、插件管理和额外 MCP。切换档位时先恢复会话，再按新档位设置权限和工具范围。

OpenCode 从 full 降为 read 前须等原生后台任务结束。适配器给已有原生子会话关闭工具权限，并对主会话应用 read 规则。

OpenCode read 和 full 均在项目插件就绪后选取默认主 agent，保留其专属提示词。read 的工具限制应用到选中的 agent。[原生会话与模型请求对照](verification.md#opencode)

AGY 1.5.11 的 ACP 默认权限模式会为用户在 `permissions.deny` 中明确禁止的命令请求审批。Axiopera 转发这类请求时，应选择拒绝。AGY 续接时保留建会话时的工具列表，进出 read 档都要新建任务。

read 档允许 Claude 和 Codex 使用标注 `readOnlyHint:true` 且没有 `destructiveHint:true` 的 MCP 工具。Claude 适配器在每次调用时查询 `mcp_status`，按完整工具名检查注解；查询失败或 10 秒未返回就拒绝。Codex 使用原生注解判断。Grok 隐藏 `search_tool`、`use_tool`，因为 `agentProfile.disallowedTools` 无法逐个禁用 MCP 工具，ACP 状态也不提供注解。

Grok 的 work 档不限制内置文件工具写入项目外。Windows 上 Claude、Grok 和默认配置下的 CodeBuddy 没有生效的 OS sandbox；CodeBuddy 可选的 `tsbx.dll` 沙箱使用不受限令牌，Windows daemon 不会把其中的请求识别为受限客户端；Codex 的限制取决于自身 sandbox 模式。命令规则、MCP 注解和 backend 的自动审查各自决定其负责的调用。

回连 daemon 的差异如下。受限客户端能连接时，仍受[IPC 操作限制](design.md#身份与-ipc)约束。

| 后端环境 | 回连方式 |
|---|---|
| Codex Windows unelevated | 命名管道 DACL 允许受限令牌中的登录会话 SID，shell 可以连接 |
| Codex Windows elevated | shell 以单独账户运行，找不到按当前用户命名的管道 |
| Codex Linux 受限网络 | `connect()` 被拦截，shell 无法连接 Unix socket |
| CodeBuddy Windows | 默认无 OS sandbox；启用可选 `tsbx.dll` 沙箱时命名管道可达且 `IsTokenRestricted` 为 false，daemon 按普通客户端处理 |
| CodeBuddy Linux | `sandbox-cli` 设置 `NoNewPrivs=1`、`Seccomp=2`，Unix socket 可达 |
| Claude Linux 启用 sandbox | socket 连接被拦截 |
| Grok Linux 启用 sandbox | 可以连接，派发请求被 daemon 拒绝 |

Codex 子 agent 始终通过 Axiopera 注入的 MCP server 调用 `ask`、`tell`、`answers`，其进程在 Codex sandbox 外。MCP 配置显式携带任务 ID 和数据目录。其他 shell 调用需要依宿主提示提权重跑。

Codex work 档会为工作目录添加文件系统 ACE，这是原生 Windows sandbox 的行为。`full` 使用 `on-request`，使原生危险操作判断可以发出审批。线程配置将已配置 MCP 服务器的 `default_tools_approval_mode` 设为 `approve`，单个工具显式设置的 prompt 仍生效。

work 档需要判定的操作交给各后端自己的自动判定，判定请求经会话所用的 API 发出。以下表现来自源码、文档和二进制字符串，未用第三方 API 实测：

- Codex 的 auto_review 使用固定的审查模型：以 API key 登录时为 `gpt-5.6-luna`，否则为 `codex-auto-review`。会话模型的目录条目设置了 `auto_review_model_override` 时用它；provider 的模型目录中没有首选模型时才改用会话模型。自定义 provider 未配置模型目录时使用 Codex 内置目录，其中包含这两个模型。接口不提供审查模型时审查失败，操作被拒，不转为审批。可以让中转映射该模型名，或在 `model_catalog_json` 中为会话模型设置指向自身的 `auto_review_model_override`；顶层 `review_model` 不影响审查。
- Windows 上未配置 Codex 的 Windows sandbox 时，Codex 把 `workspace-write` 降为 `read-only` 且不报错，没有命中规则的命令都要经过审查。
- CodeBuddy 的 auto 分类器支持内置模型和自定义或外部模型回退。
- Claude 的分类器默认使用 Sonnet 5，首次请求失败后改用会话模型；失败为 HTTP 401 时不改用，需要审查的操作全部被拒，不转为询问。会话模型不支持 auto 时，会话以 `default` 启动，非只读操作都经 `can_use_tool` 转来审批。
- Grok 的分类器使用会话模型和端点。请求失败或超时时转为审批；返回内容无法解析时拒绝。

Codex 的审查失败和 sandbox 降级由适配器识别，在下一条轮末结果上提示主 agent，每个进程各提示一次。

## 审批

read 档按上述只读规则裁决，其他需要批准的请求直接拒绝。Grok ask 模式下所有 shell 命令都会请求审批，仅纯 `axiopera` 命令由适配器放行，因此 read 档不能运行其他 shell 命令。work 和 full 档转发以下请求，路由和超时见[内部设计](design.md#审批路由)。

| 后端 | 转发的请求 | 单次应答 |
|---|---|---|
| CodeBuddy | `can_use_tool` | 单次批准返回 `allowed:true` 与 `updatedInput`，拒绝返回 `allowed:false` 与 `reason` |
| Claude | `can_use_tool` | allow 或 deny，不写 `updatedPermissions` |
| Codex | `item/commandExecution/requestApproval`、`item/fileChange/requestApproval`、`item/permissions/requestApproval` | accept、decline 或仅本轮的 permissions |
| Grok | `session/request_permission` | allow-once 或 reject-once |
| AGY | `session/request_permission`，按会话和工具调用区分 | allow-once 或 reject-once，原生子 agent 的审批注明子会话 ID |
| OpenCode v2 | 当前会话及后台原生子任务中等待裁决的 permission 请求 | full 转发一次性批准或拒绝，read 中需要审批的调用直接拒绝 |

CodeBuddy 和 Claude 的其他 control request 返回 unsupported。Codex 的 MCP elicitation 返回 decline，`requestUserInput` 返回空 answers。Grok 其他请求直接拒绝。上述情况均记为 `blocked`，由轮末汇总。

托管 Pi 扩展的选择、确认、输入和编辑对话框，以及 OpenCode 的交互表单，均由适配器取消并记为 `blocked`。向父会话提问时，Pi full 运行 `axiopera ask`，Pi read 调用 `ask` 工具，DSH 和 OpenCode 调用 MCP 的 `ask` 工具。

Codex decline 不能带拒绝理由，适配器另用 steer 送入理由。Grok 通过 `_meta.followup_message` 传理由。各家要求持久化规则的批准选项均不使用。

Codex 不再等待某个请求的应答时发出 `serverRequest/resolved`，应答之后也会发出；0.167 起，网络审批对应的请求在裁决前结束时同样发出。CodeBuddy 撤回待决的 `can_use_tool` 时发出 `control_cancel_request`。转发的请求尚无裁决时，适配器撤回它：不应答，也不送入拒绝理由。

后端自己拒绝且没有请求批准的操作，按原生错误返回给子 agent。适配器通过 Claude 的 `permission_denials`、Codex 的 auto-review 结果、Grok 工具错误中的 `Auto mode blocked this action` 识别并记录。

派发任务和查询模型均要求 AGY 1.5.16 或更高版本。AGY 在任务进程内创建或恢复 ACP 会话，注册任务专用 stdio MCP，并通过 `_meta.antigravity.eagerMcpServers` 将 `axiopera` 声明为即时加载（AGY 1.5.26 起 ACP 客户端 MCP 默认改为懒加载）。新建 read 任务使用任务专用只读 agent（`tools: [read_file, search_web]`、`inheritMcp: false`），写文件、shell、原生子任务和第三方 MCP 工具不会暴露给模型；由 Axiopera 0.5.4 创建、带有 `agy-read-hook` 的只读会话在冷续接时沿用原 `PreToolUse` hook 策略（需 AGY 1.5.20+）。父会话转发原生子 agent 的审批，`toolCallId` 的前缀标明子会话。父轮等子任务和普通后台命令结束后返回。`work` 需要 AGY 开放 `auto` 模式。

## 可执行文件与配置继承

显式 `agents.<name>.path` 优先。Grok 其次查找 `GROK_HOME/bin`，省略 home 时使用 `~/.grok/bin`；其他情况查调用方 PATH。Windows 在 PATH 下寻找 `.exe`，遇到 Claude、Codex 和 OpenCode 的 npm `.cmd` 入口时，按包布局定位原生 `.exe`。CodeBuddy 在 Windows 上通过调用方 PATH 中的 Node（>=18.20.8）启动 npm 包的 `bin/codebuddy`。PATH 查找失败后，Windows 查 `%LOCALAPPDATA%\CodeBuddy\bin\codebuddy.exe`，Unix 查 `~/.local/bin/codebuddy`。Pi 和 DSH 的 npm 入口使用调用方 PATH 中的 Node 运行包内脚本。Unix 使用 PATH 中的命令。

子 agent 使用原生 CLI 的登录、模型、MCP 和规则配置。Axiopera 不写入用户的 agent 配置，只通过单次参数及线程配置覆盖需要的选项：

- CodeBuddy 每档附加 `--allowedTools "Bash(axiopera *)" "PowerShell(axiopera *)"`，headless 仅启动已批准的项目 `.mcp.json` 服务器。read 档另用 `--strict-mcp-config` 和空服务器列表隔离全部 MCP 配置。
- Claude 每档附加 `--allowedTools "Bash(axiopera *)"`，不清空 setting sources。未在原生客户端批准的项目 `.mcp.json` 服务器，通过单次 `disabledMcpjsonServers` 关闭。
- Grok 设置 `GROK_CLAUDE_{MCPS,HOOKS,SKILLS,RULES,AGENTS}_ENABLED=0`，关闭这些 Claude 配置导入。Grok 自身权限配置仍生效。
- Codex 在线程中设置 reviewer、sandbox 和 MCP；读取配置时只取所需的 MCP 服务器名。

## 模型查询

CodeBuddy 通过 `initialize` 取 `currentModelId` 与模型列表，再通过 `get_available_models` 取原生 ID、别名、禁用状态和推理档位。查询进程关闭持久化、MCP 和 hook。配置强度取 CodeBuddy 配置目录中 `settings.json` 的 `reasoningEffort`，仅在当前模型声明支持该档位时记为 `native_effort`。

Pi 和 OpenCode 的模型 ID 都使用 `provider/model`。Pi 从 RPC 读取模型和思考档位，在托管进程中等待支持动态发现的 provider 刷新目录，最终选择取自 `get_state`。`models.json` 读取失败、JSON 语法有误或字段不符合 schema 时，模型查询和任务日志显示错误类别，其他可用模型仍可派发。RPC 启动失败时，错误会从标准错误中提取可识别的模型选择诊断。OpenCode 拒绝已禁用的模型时会给出完整 ID。

DSH 读取 Web profile 的模型目录。显式指定模型时使用 `provider/model`，无歧义时也接受短 ID。推理档位取自该模型的 `reasoning.efforts`。选择只作用于任务会话。

OpenCode 2.4 系列冷启动时可能先列出内置模型，Axiopera 等待项目插件清单发布，再选取主 agent 和模型。显式模型暂缺时会限时复查。新会话依次考虑主 agent 指定的模型、项目模型、TUI 最近使用的模型和目录中的可用模型。所选模型的 variant 优先取 TUI 为它保存的值，再取主 agent 或项目为该模型指定的值。显式 `--effort` 优先，`--effort default` 可清除本次派发的 variant。新建会话时保存模型与 variant，续接时沿用。旧会话未保存模型时，由 OpenCode 选择，可能随项目默认值变化。[默认值的实测对照](verification.md#pi-与-opencode-的模型和任务显示)

AGY 1.5.11 的 `agy acp` 新会话和交互终端可能使用不同的默认模型与强度。新任务只取终端设置 `~/.gemini/antigravity-cli/settings.json` 的 `model` 字段，在当前 ACP 返回的 `availableModels` 中匹配标签或 ID，通过 `session/set_model` 选中包含强度的组合。终端偏好缺失、匹配不到唯一选项或被 ACP 拒绝时，派发和查询均沿用 ACP 默认值，显式指定的模型和强度仍按请求设置。`axiopera models agy` 先记录默认值，再在同一个临时会话中逐个选择模型，读取各自的 `thought_level` 菜单。查询结束后关闭会话，全程不发送提示词。AGY 跨进程续接时可能恢复成 ACP 的默认值，适配器会重新应用任务记录中上次实际使用的模型和强度。

模型列表通过原生进程查询，保留可直接选用的 ID，包括别名和第三方模型。Claude 取 stream-json `initialize` 响应的 `models`；Codex 取 app-server `model/list` 并遍历分页；Grok 取 ACP 扩展 `_x.ai/models/list`。旧版缺少接口时返回错误。

Claude 的 `resolvedModel` 保留为 `resolved_model`，缺失时只显示原 ID。Claude 的 `default` 入口和 Codex 的 `isDefault` 记录为 `default_model`，即目录自身的默认值。

不带模型和推理强度时原生 CLI 实际采用的值记录为 `native_model`、`native_effort`，包括用户自己的设置：Claude 在目录之后发 `get_settings`，取 `applied` 的模型和强度，2 秒内没有回复则省略；Codex 取 `config/read`（带工作目录，含项目层）的 `model` 和 `model_reasoning_effort`，缺失时取目录默认模型及其 `defaultReasoningEffort`；Grok 取 `currentModelId` 及该行 `_meta.reasoningEffort`。两份设置的回复都含全部配置，只读取这两项。Grok 服务端下发的 campaign 在运行时覆盖配置中的默认模型，配置文件不变，用户在 Grok 中选择模型后解除；新会话按建立时已取得的 campaign 决定是否套用，进程取得模型目录后也会重新选择默认模型，因此同一配置下前后两次启动可能不同。

Claude 查询使用 `--no-session-persistence`，通过单次参数关闭 hook 和 MCP 启动。Codex、Grok 查询不创建线程或会话。进程退出、查询结束或超时后回收进程树。目录来源和账号调用权限由各后端管理，Axiopera 不额外推断。

## 会话与消息

CodeBuddy 用 stream-json 的 `user` 开轮，收到 `system/init` 后登记会话 ID 与文件位置（相对 `CODEBUDDY_CONFIG_DIR` 按任务目录解析），运行中以 `steer` 追加消息，等待工具审批时也能接收。`steered:false` 且原因为 `idle` 时转为开新轮。`isReplay:true` 回显优先按消息 UUID 确认消费，缺少匹配时按文本块匹配。写文件工具只在收到非错误的 `tool_result` 后记入改动文件。`interrupt` 指明会话 ID。后台任务按 `task_id` 跟踪，`task_updated` 同时检查 `status` 与 `patch.status` 的终态（含 `stopped`），后台唤醒的 `system/init` 或 `task_notification` 开启后续轮次。

Pi 用 RPC 的 `prompt` 开轮，运行中追加消息用 `streamingBehavior:"steer"`。取消时清空待投队列并中断执行。原生会话 ID 和 JSONL 路径取自 `get_state`。托管 Pi 根据两款[已验证的 subagent 插件](verification.md#依据)返回的任务 ID 和完成消息跟踪后台工作，保留进程并记录插件唤醒后的下一轮。

Pi 任务冷续接时沿用上次的自定义配置目录，调用方可显式指定新目录。`detach` 通过实际会话文件接管，Pi 1.7 起使用 `--agent-dir` 指向当前配置目录，更早版本使用 `PI_CODING_AGENT_DIR`。

DSH 每次执行启动独立的 Web 进程。临时 `--patch` 关闭浏览器启动模块，服务只监听回环地址的随机端口。Axiopera 通过标准输入输出与进程内插件通信。轮中输入用 `steer`，收到对应 `user/message` 才确认已读。最后一个后台作业结束并完成自动唤醒后，Axiopera 才交付最终结果。取消时同时中断模型、停止所属作业、移除本任务尚未消费的原生输入。

OpenCode v2 每项任务使用带随机密码的本机私有服务。首次提示前订阅 `/api/event`，随后按会话 ID 处理事件。轮中消息以独立 ID 入队，后端将其投递并开启模型步骤时确认已读。原生 shell 的 `OPENCODE_SESSION_ID` 和 MCP 调用的 `ai.opencode/sessionID` 用于区分主会话与原生子会话。后台子任务或 shell 仍在运行时保留服务。

| 接口 | Claude | Codex | Grok | AGY |
|---|---|---|---| --- |
| 进程协议 | `-p`，stream-json 输入输出，启用 verbose、replay-user-messages 和 permission-prompts host | `app-server` JSON-RPC | `agent --no-leader stdio` ACP | `agy acp` |
| 新建 / 续接 | `--session-id` / `--resume` | `thread/start` / `thread/resume` | `session/new` / `session/load` | `session/new` 后接 `session/resume` / `session/resume` |
| 注入任务协议 | `--append-system-prompt` | `developerInstructions` | `_meta.rules` | `_meta.antigravity.systemPrompt.append` |
| 模型 / 推理强度 | `--model` / `--effort` | `thread/start` 的 `model` / 每轮 `turn/start` 的 `effort` | `session/set_config_option` 的 `model` / `reasoning_effort` | 见[模型查询](#模型查询) |
| 实际模型 / 推理强度 | 启动后 `get_settings` 的 `applied`，每轮 `system/init` 的 `model`，`model_fallback` 的 `fallbackModel` | `thread/start`、`thread/resume` 回复的 `model`、`reasoningEffort`，`model/rerouted` 的 `toModel` | `model_changed` 更新的 `model_id`、`reasoning_effort`，`session/prompt` 回复的 `_meta.modelId` | 会话回复及 `config_option_update` 的 `model`、`thought_level` |
| 开始一轮 | stdin user 消息 | `turn/start` | `session/prompt` | `session/prompt` |
| 中途消息 | stdin user 消息 | `turn/steer` | `_x.ai/interject` | 同一会话追加 `session/prompt` |
| 中断 | interrupt control request | `turn/interrupt` | `session/cancel` | `session/cancel` |
| agent 说的话 | assistant 消息的 text block | 完成的 `agentMessage` | `agent_message_chunk` 累积到下一次工具调用、`response_completed` 或轮末 | `agent_message_chunk` 累积至工具调用或轮末 |
| 最终结果 | `result.result` | 最后一条 `agentMessage` | 最后一段答复中，最后一次工具调用之后的文字 | 父会话最后一次工具调用之后的文字；旧版后台唤醒的答复取自父会话记录 |

AGY 在审批期间拒收中途消息时，父级输入排入下一轮，兄弟留言随下一轮输入交付。

Claude read 档另加 `--permission-prompt-tool stdio`，只加 `host` 时收不到该档位的审批请求。

Claude 的 user 回显可能合并多条消息，需要按 text block 匹配。轮末仍有未回显输入时继续持有进程。后台命令结束也可能让模型自行开启下一轮，通过 `background_tasks_changed` 和 `task_notification` 跟踪。

Codex 的 `userMessage` 可能在轮末落盘，后续模型响应才构成输入被消费的证据。daemon 将未确认输入带入下一轮。`turn/steer` 返回无活跃轮次时，先处理旧轮末事件再开启新轮。

Codex 与内置子 agent 共用一条 app-server 连接。Axiopera 按新建或续接时取得的线程 ID 确认任务的发言、模型、用量、输入消费和轮次结束。子线程的工作计入进度，工具和改动文件仍记在任务下。文件审批按线程 ID 和条目 ID 查找改动，审批的答复和撤回按连接上的请求 ID 匹配。

Codex 任务的根线程成功完成一轮时，若首条未读正是本轮结果，Axiopera 随即尝试标为已读。宿主仍按原流程收取结果。适配器启用 `experimentalApi`，用 `thread/readState/changed` 通知中的版本号调用 `thread/readState/update`。未收到通知时跳过，版本冲突时不重试。

OpenCode 会话有 `time.idle`，而 `time.viewed` 缺失或更早时，客户端把它显示为未读。两个时间存在服务端，对所有客户端生效。任务的主会话每次转为空闲，无论本轮成功、失败还是被中断，适配器都在交出轮末结果前读取 `time.idle`，用它调用 `POST /api/session/{id}/view`。请求失败或 5 秒内未完成时不再等待。由此产生的 `session.viewed` 事件不算外部续写。

Claude、Grok、CodeBuddy 和 Pi 的任务会话不产生未读标记：Claude 的 `-p` 会话不进入会话选择器和 agent view，Grok Dashboard 只给 TUI 进程内加载过的会话记未读，CodeBuddy 的未读计数属于 Agent Home 的分身和频道，Pi 没有会话已读状态。AGY 的对话注解含 `last_user_view_time` 和 `marked_as_unread`，ACP 和 CLI 子命令都不提供写入它们的入口，适配器不处理。

`get_settings` 是 Claude 未写入文档的控制请求，回复含全部生效设置，适配器只取模型和推理强度，协议跟踪中略去这条回复；不支持时只靠 `system/init` 得到模型。`model_fallback` 只从二进制中确认，尚未实测触发。`get_settings` 和 Grok 的 `model_changed` 给出完整设置，其中没有推理强度表示该模型不使用强度，记录随之清空。

Codex 请求了强度时，每轮 `turn/start` 都带上它，记录取请求值；否则取线程回复的值，回复为空时 Codex 采用目录中该模型的 `defaultReasoningEffort`，适配器从 `model/list` 取同一个值。`model/rerouted` 只说明当轮被改用的模型，后续请求仍用线程模型，因此每轮 `turn/started` 时恢复记录。

Grok 的 ACP 会话不采用 `-m` 和 `--reasoning-effort`，它们只改变 `_x.ai/models/list` 报告的当前模型，有 campaign 时新会话也直接采用 campaign 的模型，因此在建立或载入会话后设置配置项。无效值只返回 `-32602 Invalid params`，适配器把它表述为模型或推理强度无效，以便附上模型列表。尚无轮次的会话切换到另一 harness 的模型（如 `codex`）时，Grok 按该 harness 重建 agent，客户端提供的 agent profile 随之丢失；read 档的工具限制来自这个 profile，因此 read 档按会话回复中各模型的 `agentType` 比较，拒绝与当前模型 harness 不同的模型；`models grok` 不区分 harness，因此错误中列出可保留 read 档的模型，或提示该模型改用 work、full 档。

Grok 的 `_x.ai/session/interjection` 只确认入队。轮末输出注明消费确认缺口，Grok 把晚到消息排入后续 prompt。一次 prompt 内可以出现多段答复，`response_completed` 分隔答复；下一段实际输出文字后才替换已有结果。适配器在轮末保留 1 秒等待，并跟踪后台任务和 `runningPromptId`。`session/load` 的历史回放全部忽略。

Grok 工具开始事件提供工具名和原始参数，后续更新可补齐规范化参数。适配器从中提取命令、搜索词、URL 或文件路径；`use_tool` 展开实际 MCP 工具名及其参数摘要。更新按调用 ID 合并到 `top` 的原记录，输出和状态更新不覆盖参数摘要。

并发续接同一会话时，Claude 和 Grok 可以出现各自写入、互相看不到新轮次的情况，Codex 则拒绝第二个 writer。Axiopera 在空闲时释放进程，续接前检查[原生会话是否已被接管](design.md#进程与任务)。

CodeBuddy、Codex、Grok、AGY 和 OpenCode 的原生子会话，以及 Pi 自带 subagent 示例和两款已验证社区插件的子进程，都有独立会话 ID。Axiopera 按会话隔离收件箱。由托管任务派生的原生子会话仍受外层任务的权限和深度限制。Claude 主 agent 与内置子 agent 共享原生会话身份，所有参与者都应使用带任务 ID 的 `wait`、`inbox`，避免取走彼此的消息。

## 宿主通知

| 宿主 | 本轮结束后 | 本轮进行中 | 方式 |
|---|---|---|---|
| CodeBuddy TUI | 自动开启一轮 | 后台 shell 完成通知送达 | 后台运行 `wait`，退出后运行 `inbox` |
| Claude Code，含 VS Code 扩展 | 自动开启一轮 | 下一次工具调用前送达 | 后台运行 `wait`，退出后 `inbox` |
| AGY | 后台 `wait` 完成后自动开新一轮 | 可在当前命令结束后、下一项工作开始前调用 `inbox` | 后台运行 `axiopera wait`，收到完成消息后运行 `axiopera inbox` |
| Grok | 自动开启一轮 | 用 monitor 时下一次工具调用后送达；后台命令等本轮结束 | 用 monitor 运行 `watch`，再 `inbox` |
| Codex TUI，共享 daemon 0.151.0 及以上 | 自动开启一轮 | 送入当前轮 | 工具输出直推 |
| Codex 桌面端、VS Code 扩展 | 约 10 秒内开启一轮 | 默认等本轮结束；启用[插件](usage.md#skill-与-codex-插件) hook 后，下一次工具调用后提醒 | 门铃，插件 hook |
| 其他 Codex 会话 | 不唤醒 | 不送达 | 轮询 `wait`，再 `inbox` |
| DSH Web，已装[宿主插件](usage.md#dsh-web) | 自动开启一轮 | 送入当前轮 | `axiopera_inbox` 收件 |
| DSH Web，未装插件 | 后台 `wait` 完成后唤醒 | 后台作业通知 | shell 需要能连接 daemon |
| Pi TUI，扩展已连上当前 daemon | 自动开启一轮 | 下一次工具返回后送达 | [Pi 扩展](usage.md#pi-扩展)提醒后运行 `inbox` |
| Pi TUI，未连接通知扩展 | 等下一次输入 | 前台 `wait` 可等到更新 | 需要子任务消息才能继续时运行 `wait`，有消息时按输出提示运行 `inbox` |
| OpenCode v2 TUI，shell 支持 `background: true` | 后台 `wait` 完成时自动开启一轮 | shell 完成消息进入会话 | 多项任务共用一条后台 `axiopera wait`，完成通知内会提示 `inbox` |
| OpenCode v2 TUI，仅有前台 shell | 等下一次输入 | 前台 `wait` 可等到更新 | 需要子任务消息才能继续时运行 `wait`，有消息时按输出提示运行 `inbox` |

Windows 上 AGY 的命令沙箱会阻止 `wait` 和 `inbox` 连接本机 daemon。若命令提示需要提升权限，应通过 AGY 的单次审批在沙箱外运行该命令。宿主取子任务结果依赖正在等待的 `wait`；父级用 `axiopera send` 给托管 AGY 任务追加要求则直接走 ACP。

Codex 的 guide 另要求派发或续接后在后台终端运行 [`watch --status`](usage.md#结果与接管)，用于显示任务进展。后台终端结束不会自动唤醒主 agent，结果交付仍按上表进行。CLI 可用 `/ps` 查看已登记的后台终端及最近输出；0.166.0 的 `/ps` 可能漏列已登记的后台终端。桌面端和 VS Code 扩展的显示效果尚未实测。

Claude 和 Grok 由宿主进程在后台命令退出时唤醒，与界面无关。Claude 的内置子 agent 同样会被唤醒；agent team 的 teammate 空闲时不会被后台命令或 Monitor 唤醒，完成通知要等消息让它开启下一轮、再调用一次工具后才送达，因此 teammate 在前台运行 `wait`。子 agent 都会收到同会话可寻址 agent 的名单，普通子 agent 会因此自认 teammate；只有 teammate 收到的消息标明来自 `team-lead`，guide 用它区分两者。分屏模式的 teammate 未验证。Grok 的 monitor 把命令的每行输出作为一个事件：宿主忙时在当前这次工具调用之后送入本轮，空闲时开启一轮。monitor 每行保留 500 字节，最多连发 10 个事件，之后每 2 秒补 1 个，超出的丢弃；命令自行退出时，最后几行可能丢失。monitor 启动的命令没有 `GROK_SESSION_ID`，因此 `watch` 用 `--caller grok:<会话>` 指明调用方；`guide` 直接给出填好调用方的命令：Grok 会话填会话 ID，Grok 子 agent 填任务 ID。无人值守的 `grok -p` 默认等所有后台任务结束才退出，而 persistent monitor 不会自行结束，因此这样运行 Grok 时加 `--no-wait-for-background`，该选项不在 `--help` 中列出。Axiopera 不向 Claude inbox socket 推送，因为 Linux 上脱离宿主进程树的 daemon 会触发入站批准，而且该接口没有送达回执。

经 ssh 等调用另一台机器上的 Axiopera 时（见[指定调用方](usage.md#指定调用方)），Claude 的后台 `wait` 和 Grok monitor 中的 `watch` 仍由本机宿主运行，送达方式与本机相同。Codex 的推送、门铃和插件 hook 都要求 daemon 与 Codex 会话在同一台机器上，跨机器时只能轮询 `wait` 和 `inbox`。远端 daemon 收到 `codex:` 调用方的 `spawn` 时仍在远端查找该会话：远端没有 Codex 时回执称找不到 Codex，有 Codex 时先后查询共享 daemon 和私有 app-server，各最多等 5 秒，再回落到轮询。

Codex 终端直推要求共享 app-server daemon 0.151.0 或更高版本。Axiopera 经 `codex app-server proxy` 连接共享 daemon，用 `thread/loaded/list` 确认会话已加载，版本取自 `initialize` 返回的 `userAgent`。版本过低或无法识别时，派发回执提示用 `wait` 和 `inbox` 收件。

直推以空 `input` 和 `toolOutput` 调用 `turn/start`，正文直接送入当前轮，空闲时开启一轮，无需插件或另调 `inbox`。压缩时按普通工具输出处理。TUI 可能不显示正文。

`codex exec`、`--no-daemon`、带 `-c` 配置覆盖（Codex 0.164 起只开关 feature 的除外，未实测）、Windows 管理员终端中的会话不在该 daemon 上。桌面端和 VS Code 扩展的会话也不在，它们各自以 stdio 启动私有 app-server。

不在共享 daemon 上的会话，由 Axiopera 另起的私有 `codex app-server` 用 `thread/read` 读取来源。来源为 `vscode` 表示 app-server 客户端的会话，桌面端和 VS Code 扩展都属于此类，Axiopera 对其使用门铃：

- 用持久化队列的 `thread/queue/add` 排入一条提醒，让宿主运行 `inbox`。队列属于实验性 API，需在 `initialize` 中声明 `experimentalApi`。提醒所带的 `clientUserMessageId` 成为它开启的那一轮里用户消息的 `clientId`。
- 加载了该会话的 app-server 约每 10 秒检查一次队列。会话空闲时用提醒开启一轮，运行中则等本轮结束。用户中断上一轮后，要等下一轮开始才继续处理。会话未打开时提醒一直保留。
- 提醒在界面上显示为一条用户消息。
- 宿主运行 `inbox` 后，Axiopera 用 `thread/queue/delete` 撤回尚未处理的提醒。

`codex exec` 跑完一轮就退出，排入的提醒要到下次打开该会话时才触发，因此不用门铃。

Codex 插件的 hook 用 `mcp_tool` 处理器调用插件自带的 MCP 服务器，hook 的调用不受工具审批影响。PostToolUse 返回的 `additionalContext` 在这次工具调用之后作为 developer 消息写入当前轮。命令运行超过 shell 工具的单次等待、转入后台时，要等之后某次轮询看到它退出才触发 PostToolUse。只跑长命令或长时间不调工具时，提醒由本轮结束后的门铃送达。工具的 `_meta.ui.visibility` 不含 `model` 时，模型看不到该工具，hook 仍可调用。

Windows 上 Codex 经 PowerShell `-Command` 执行命令，外部程序的非零退出码一律报告为 1。

TUI 退出后，会话无人订阅且无活动满 `thread_unload_delay_secs` 才被 daemon 卸载，默认值在 daemon 0.162 及以前为 60 秒，0.163 起为 30 分钟。这段时间到达的事件仍会开启一轮，协议也不提供会话是否还有订阅者。推送去重、门铃和重试见[内部设计](design.md#codex-推送与门铃)。
