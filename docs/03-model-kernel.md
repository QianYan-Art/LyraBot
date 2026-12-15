# 模型层与内核

记录日期：2026-11-07（2026-11-09 自 `01-architecture.md` 拆出整理，2026-11-10 命名统一为 LyraBot）
范围：`lyrabot-llm`（模型调用）与 `lyrabot-agent`（pi 式内核）。

## 1. 模型层（lyrabot-llm）

### 1.1 抽象

`ChatRequest` 只含规范化字段（system 段、messages、tools、model、effort、max_tokens、cache_key），由传输实现负责编码/解码；当前只有 OpenAI Chat Completions 传输。新增官方接口 = 新增一个传输实现，不动内核。流式事件为文本增量、思考增量、工具调用增量、用量与结束原因。

### 1.2 kimi-code 适配要点（2026-11-07 实测，11-08 复核模态）

- 端点：`https://api.kimi.com/coding/v1`，Chat Completions 传输；不带特殊 User-Agent 也返回 200，UA 仍可在配置中覆盖。
- 当前 key 可用模型（`/models`，2026-12-09 复核）：`kimi-for-coding`（显示名 K2.8 Preview，1M）、`kimi-for-coding-highspeed`（256K）、`k3.1-pro`（1M）、`k3.1-pro-highspeed`（1M，2 倍用量），另有 `k3`（1M）与 `k3-256k`（256K）标注 2026-12-18 下架。全部 `supports_thinking_type=only`（思考恒开），`reasoning_effort` 均为 low/high/max。
- 模型选择与套餐（2026-12-09）：当前最低档 Kimi Code 套餐实测只有 `kimi-for-coding` 可用，`k3.1-pro`、`k3.1-pro-highspeed`、`kimi-for-coding-highspeed` 都返回 403“当前订阅无权使用”。因此在升级套餐之前，主对话为 `kimi-for-coding`、思考 high，后台执行者与专员为 `kimi-for-coding`、思考 low，学习为 `kimi-for-coding`、思考 low。k3、k3-256k 于 2026-12-18 下架，已从配置的模型目录删除；目录中仍保留 `k3.1-pro` 与 `kimi-for-coding-highspeed`，以便升级后只改 `persona.model` 一行。会话记着已删除的模型时，续用、切换会话与每轮请求都会自动改用 `persona.model` 并写回会话（`Runtime::session_model`）。所有模型都是 1M 或 256K 窗口，主对话由 `persona.context_window`（默认 262144，即 256K）限住，见第 2.3 节。
- 思考等级：参数名 `reasoning_effort`，只接受 `low/high/max`。配置 `effort_map`：low→low、medium→high、high→high、xhigh→max、max→max。不存在"关闭思考"。
- 思考回放：带工具调用的 assistant 消息回放时携带模型返回的真实 `reasoning_content`；缺失时补单个空格，不伪造内容。
- 缓存与连接复用：命中数在 `usage.prompt_tokens_details.cached_tokens`。`lyrabot_llm::build` 按 `ProviderConfig` 缓存复用 `Provider` 实例及其底层 HTTP/TLS 连接池（`/reload` 配置变更后自动重建）；内核按会话携带稳定的 `prompt_cache_key`（`lyrabot-s-<session>`），每次模型请求完成时记录 `prompt_tokens`、`cached_tokens`、命中率、`completion_tokens`、`reasoning_tokens`、归一化后的 `finish_reason`（有工具调用归 `tool_calls`，无结束原因仅 `[DONE]` 归 `stop`）与距该会话上次请求的间隔 `idle_s`。不把五小时额度窗口当缓存时间。
- 自检：`lyrabot --check` 核对配置里的模型 ID 是否出现在 `/models` 列表中，并对实际要用的模型（主对话、学习、看视频、后台默认与专员指定的模型）各发一次 `max_tokens = 1` 的请求：被拒时自检失败并列出模型，额度用尽只提示无法验证（2026-12-09 起；列表里有不等于当前套餐有权使用）；`/models` 返回的 `context_length`、模态与 effort 可选值是人工核对后写进配置的，自检不逐项比对。
- 模态：目录中现有模型（`kimi-for-coding`、`kimi-for-coding-highspeed`、`k3.1-pro` 系列）都支持文字、图片与视频输入；已下架的 `k3-256k` 曾只有文字与图片。视频以 `{"type":"video_url","video_url":{"url":"data:video/mp4;base64,…"}}` 发送，服务器实测通过（2 秒测试视频 566 输入 token）。
- 媒体编码按目标模型在模型目录中的 `vision` / `video` 能力处理：本地 `file://` 图片（≤10 MB）与视频（≤20 MB）在请求时才转为 data URI；模型不支持视频、视频超限、或请求设了 `strip_video` 时不发画面，改为一句提示“需要了解内容时用 watch_video 查看 <路径>”（见 `06-tools-plugins.md` 第 2 节；非本地来源如远程地址、data URI 代看工具读不了，只提示无法查看，不把原文写进提示）。流式响应中途的 `error` 事件同样按正文识别额度用尽（`QuotaExhausted`）。主对话角色在 watch_video 已注册且当前配置的 `video_model` 可用时固定 `strip_video = true`，主模型换成支持视频的模型也不会直接收视频；后台执行者按模型能力处理。

### 1.3 可靠性

- 重试：仅对连接错误、429、5xx 做指数退避（尊重 `Retry-After`，单次等待不超过 30 s）；流已开始输出后不重试，交给上层决定。
- 超时：连接超时可配；错误正文读取有期限并响应取消；SSE 未换行残余上限 8 MB，工具调用索引上限 128。
- 错误分类：`RateLimited / QuotaExhausted / PlanDenied / Auth / BadRequest / ContextOverflow / Transient / Cancelled / Unknown`（流式响应中途的 `error` 事件按正文识别额度用尽，其余记为 `Unknown`），上层据此决定压缩或报告。`PlanDenied`（2026-12-09）：403 且正文说明订阅不含该模型（kimi 返回 `permission_denied_error`，“Your current subscription does not have access to …”）时归为套餐无权使用，主对话提示“现在的套餐用不了这个模型，发 /model 换回能用的模型，或者升级套餐后再找我”，不再说成 key 认证失败；其余 401/403 仍为 `Auth`。额度用尽时主对话角色如实说明，缓存保活结束本轮，后台学习暂停 30 分钟。当前订阅为最低档，额度用尽属预期情况：主对话、保活、学习与会话压缩遇到时一律记 INFO 日志（消息含“额度用尽”），不算告警，周报单独统计（`08-storage-operations.md` 第 5 节）。

## 2. 内核（lyrabot-agent，pi 式）

### 2.1 循环

```
run_turn(session, input):
  loop:
    req = context.build(session)        # 系统段 + 会话树当前分支 + 动态尾注入
    stream provider → 发 AgentEvent（TextDelta/ToolStart/ToolEnd/...）
    if 无工具调用: break
    并发执行工具（按 Tool::concurrency 声明：只读并行，写串行）
    push tool results
    检查 steering 队列：有插话则注入后继续
  检查 follow-up 队列：有排队消息则开始下一轮
```

- 两个队列（与 pi 语义一致）：`steer`（工具执行间隙插入，立即影响当前轮）与 `follow_up`（当前轮结束后再处理）。
- 取消：每轮一个子 `CancellationToken`；`/stop` 或打断触发取消，给工具 2 秒自行收尾，未完成的工具结果写为已取消，保持消息结构合法。
- 输入延迟落库：本轮输入及轮中到达的插话/追问，只在模型给出回应时与回应一起写入会话树；若在此之前被取消（包括压缩被打断），原样经 `TurnOutcome::unconsumed` 交回。主对话角色据此把被打断的输入排回缓冲最前面与新消息合并（`/stop` 则丢弃）；执行者直接落库以保留任务记录。出错时输入照常落库，`TurnOutcome.inputs_saved` 标明输入是否已落库。
- 工具循环防护：同一批调用签名连续重复即停止；单轮工具调用预算（配置 `agent.max_tool_calls`）在执行前检查，超出的调用补“未执行”结果并报告。
- 工具观测日志：每次工具调用结束时，失败记 `WARN`（含工具名、耗时 ms 与单行脱敏截断的错误摘要），成功但耗时 ≥30 秒记 `INFO`。
- 空回复防护：模型返回既无正文也无工具调用的结果（如思考陷入复读后直接结束）时，不将空助手消息（含废思考）落库污染历史，记 `WARN`（`模型返回空回复`，含 `finish_reason`、`reasoning_chars`、`reasoning_tokens`）；按当前输入批次判断——若本批次尚无任何可交付内容（非空正文、媒体或表情包），内核自动重试一次（收到有效回复或工具调用后复位重试状态），连续为空则保留用户输入并以 `StopReason::Error` 收尾。主对话运行时在出错且输入已落库确认时，仍会随错误提示投递已确认后台汇报的附件（无通道时落发件箱持久化）；对全空的 `StopReason::Done` 另设兜底告警与提示，避免消息无声消失。
- 错误：模型错误以 `StopReason::Error` 连同错误交回（输入已落库）；只有存储等内部错误以 `Err` 返回。

### 2.2 工具接口

```rust
#[async_trait]
pub trait Tool: Send + Sync {
    fn spec(&self) -> &ToolSpec;               // name、description、JSON schema
    fn concurrency(&self) -> Concurrency { Concurrency::Exclusive }
    async fn call(&self, ctx: ToolCtx, args: serde_json::Value) -> ToolOutput;
}
```

`ToolOutput` 带内容、是否出错与媒体引用：媒体走投递通道，不靠在文本里写标签。工具集按会话角色装配，工具按名字排序输出，schema 字节稳定。

### 2.3 会话树与压缩

- 会话以条目树存储（SQLite `entries`：`id, session_id, parent_id, kind, payload, tokens, created_at`），会话记录当前叶子 `leaf_id`。分叉 = 新会话指向父会话某条目，零拷贝。
- 压缩策略按会话给出（`TurnSpec.compaction`，2026-11-13）：触发比例、保留尾部、压缩风格与时间标注。主对话角色用 `[agent] compaction_ratio / compaction_keep_tokens`（默认 90%、20k）与聊天风格，窗口取模型窗口与 `persona.context_window`（默认 256K）的较小者，因此用 1M 的模型（如 kimi-for-coding）时仍在约 236K 处压缩，`/status` 显示的分母也是这个生效窗口；后台执行者与专员用 `[orchestra]` 同名项（未配置时沿用 `[agent]`）与任务风格，窗口上限为 `orchestra.context_window`（默认 128K）。`/compact` 立即执行。token 本地按字符近似估算，口径为历史消息加固定前缀（系统段与工具定义），`/status` 与 `/compact` 共用；同一轮内的后续请求再用上一次服务端 usage 校准。
- 先折叠（2026-11-08，借鉴 Sodium 记忆系统）：切分点之前的工具结果在上下文中替换为一行占位（追加一条 `fold` 条目，原文不动）；折叠后低于窗口 60% 就到此为止，不调用模型。
- 再摘要：仍不够时做“枚举式”摘要，输出 `{summary, capsule}`。聊天风格先清点对方说过的事实与近况、约定与提醒、称呼与偏好、纠正过的地方与未转述的后台结果，保留具体日期，胶囊只在有进行中的事时写；任务风格清点精确路径、命令、报错原文、编号、要求与决定，并在胶囊中列出已执行的外部操作（`side_effects`，续接时避免重复）。记录稿中图片、视频写成 `[图片]`、`[视频：路径]` 占位；聊天风格给用户消息标注落库时间（按人设时区），工具结果截得更短。胶囊含目标、要求与约束、已确认决定、已执行的外部操作、验证状态、下一步，由 `render_compaction` 按固定标签确定性渲染（每项 ≤8 条、每条 ≤150 字、胶囊 ≤1200 字），写入 `compaction` 条目；构建上下文时通过 `Store::context_branch` 从叶子回溯到最近的 compaction 条目的 `first_kept` 锚点即停，避免长寿命会话每次都读取并反序列化早已被压缩覆盖的远古条目。不是 JSON 时当作纯文本摘要；JSON 残缺时只取出其中能解析的 `summary` 字段，取不到才按无摘要处理，不把残骸写进摘要。
- 结果分四种（`CompactOutcome`）：已摘要、仅折叠、无可压缩内容（切分点前只剩上次的摘要，或全部内容都在保留尾部内）、摘要为空；`/compact` 分别给出说明。自动压缩只有生成了摘要才刷新主对话角色的记忆快照（`Compacted { summarized: true }`）；手动 `/compact` 不论结果都刷新当前会话的记忆快照（记忆工具与 `/learn forget` 提示的“新会话或 /compact 后生效”依赖这一点）。
- 自动压缩没压成（无可压缩内容或摘要为空）时进入退避：上下文增长到当时的 1.1 倍之前不再自动尝试，避免每轮白调一次模型；压成后解除。压缩请求本身失败只告警，不终止本轮。任务风格的会话在请求前统一检查最终上下文：仍超出窗口（压不下来、处于退避期或保留尾部本身就超窗）时以 `ContextOverflow` 结束本轮并保存输入，不带着超长上下文去请求；压缩期间被取消时照常经 `unconsumed` 交回输入。折叠收益只统计已落库的工具结果，请求时补的占位不计入。
- 工具调用配对兜底：构建上下文时为没有对应结果的工具调用补一条占位结果（`UNANSWERED_CALL`，只影响请求，不改记录）。这种历史只会在工具执行期间进程退出（部署重启、看门狗、崩溃）时产生，不补会让之后每次请求都因协议不合法报错。
