# 上游问题与复测

升级宿主 CLI 时，先在隔离会话中核对对应条目。兼容限制解除时，同步更新[后端文档](backends.md)和[验证依据](verification.md)。

## Codex

Codex 将 `$CODEX_HOME/skills` 标为兼容目录。[上游变更](https://github.com/openai/codex/pull/10437)保留了该目录的读取能力。Axiopera 将独立 Skill 安装到默认的 `~/.codex/skills`，避免其他宿主从共享目录发现它。升级 Codex 时，在隔离的主目录运行 `axiopera skill install codex`，用 `codex debug prompt-input` 确认新名称和文件路径仍然可见。若上游移除该路径，需重新评估独立安装和迁移范围。[验证依据](verification.md#依据)

## Pi 和 OpenCode v2

Pi 或社区 subagent 插件升级后，用 [Pi 探针](../spikes/pi_extensions.py)的 `subagents` 模式核对后台任务 ID、完成通知和父进程的释放时机。父轮 `agent_settled` 后子任务可能仍在运行，完成通知开启的下一轮应计入同一任务。`host` 模式核对通知扩展在空闲和忙碌时的投递，以及卸载后的前台等待。

OpenCode 2.3 的模型端点会等待项目插件加载，2.4 起需检查插件清单。Axiopera 0.7.0 起要求 OpenCode 2.4 或更高版本，移除旧版加载分支。用[模型探针](../spikes/opencode_models.py)复测项目插件延迟加载和冷续接。

OpenCode 2.3.2 的私有 `serve --stdio` 返回会话日志序号时，默认可能没有历史事件正文。升级时核对实时订阅握手、断流后的处理，以及同会话和其他会话分别被外部续写时的接管判断。

OpenCode 原生后台 shell 的完成通知携带命令输出。[宿主探针](../spikes/opencode_host.py)检查模型能否从通知读到 `wait` 给出的 `inbox` 命令，并取回结果。若新版本仅通知完成状态，需同步调整派发和续接回执。

## Antigravity CLI

以下行为在 Windows 11、AGY 1.5.11 上核对。

| 上游行为 | 新版本的通过条件 | 通过后处理 |
|---|---|---|
| 新建 ACP 会话可能忽略交互终端保存的模型和强度。 | 直接启动 AGY 与原生 ACP，在同一目录、同一终端偏好下新建会话，两者都选中相同模型及强度；更换偏好后再测一次。另在新进程中续接旧会话，核对其保留此前实际使用的模型和强度。 | 去掉[适配器](../src/agent/agy.rs)和[模型查询](../src/agent/models.rs)中对终端偏好的匹配与应用，保留显式覆盖。跨进程续接也通过后，可移除续接时重设模型和强度的逻辑。 |
| ACP 会为个人禁令明确禁止的命令请求审批。上游 [#798](https://github.com/google-antigravity/antigravity-cli/issues/798) 跟踪相关的路径规则与优先级问题。 | 同一条命令禁令在 `agy -p` 和 ACP 的适用权限档位都直接拒绝操作。 | 更新[权限说明](backends.md#权限)和发版提醒。 |
| 自定义 agent 的新会话首轮缺少客户端提供的 MCP 工具。[上游 #1603](https://github.com/google-antigravity/antigravity-cli/issues/1603) | 使用专用 read agent 新建会话，首轮能直接调用 Axiopera 的 `answers`。 | AGY 1.5.26 已通过（搭配 `eagerMcpServers` 直接在 `session/new` 暴露任务 MCP）；Axiopera 0.7.0 起要求 AGY 1.5.26 或更高版本，移除新建只读会话后补调 `session/resume` 的分支。 |
| 截至 1.5.28，默认 agent 缺少原生文件名和正文搜索工具；自定义 agent 的 `tools` 加入 `list_dir`、`find_by_name` 或 `grep_search` 后，模型声明中也不出现这些工具。 | 在关闭 shell 和 Axiopera 工作区工具的只读任务中，按文件名及正文分别找出未知的嵌套文件。 | 通过后改用原生工具。 |
| 续接会话沿用创建时的工具列表。上游是否支持更换列表待确认。 | 同一会话 read → work 后能写文件，work → read 后只有只读和任务通信工具；两次切换都保留原会话历史。 | 解除 [`send --tier` 的限制](../src/daemon/mod.rs)，更新 guide 和权限说明。 |
| 1.5.15 仍需单独载入子会话才能收到审批。自 1.5.16 起，父会话收到的 `toolCallId` 带有发起操作的子会话 ID。[版本对照](verification.md#agy-新版-acp-的最低版本) | 同时派两个子任务，批准延时命令，拒绝另一个。核对审批归属、文件写入和 `wait` 的结束时间。 | [适配器](../src/agent/agy.rs) 在 1.5.16 起使用父会话审批和原生轮末。Axiopera 0.6.0 起移除旧版专用的子会话发现、载入和收尾逻辑。 |

## Grok Build

Grok 1.0.67 的源码显示，切换到使用另一 harness 的模型时会重建 agent 并丢失工具配置。该版本的实测模型目录只有一种 harness，Axiopera 的 read 档限制由单元测试覆盖。[验证依据](verification.md#依据)

新版本提供跨 harness 的模型组合后，在尚未开始首轮的 read 会话中切换模型，核对原先隐藏的写入工具和 MCP 入口仍然隐藏。通过后可移除[按模型 harness 拒绝切换](../src/agent/grok.rs)的判断，并更新 read 档的模型选择说明。
