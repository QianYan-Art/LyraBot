# 工具、提供方与外部服务

记录日期：2026-11-07（2026-11-09 自 `01-architecture.md` 拆出整理，2026-11-10 命名统一为 LyraBot）
范围：`lyrabot-tools`（内置工具）、`lyrabot-plugins`（可插拔提供方与 watch_video）、`lyrabot-douyin`（抖音外部服务）。

## 1. 内置工具（lyrabot-tools）

| 工具 | 要点 |
|---|---|
| `shell` | `<shell> -lc`；先经 RTK 改写；长输出落盘只给首尾；进程组清理；硬禁止 + 审计日志 |
| `fs_read / fs_write / fs_patch / fs_search` | patch 要求 old 唯一（或 replace_all）；搜索优先 ripgrep，服务器未装时退回 grep |
| `memory` | 编辑记忆文件（§ 分隔条目，每文件 2000 字），新会话生效 |
| `todo` | 会话内整表覆盖的步骤清单 |
| `cron` | 定时提醒与定时后台任务，北京时间，支持一次性 |
| `mail` | 邮件服务器操作（沿用已验证的 Python 脚本） |
| `komari_report` | Komari 公开 API 流量日报（与本程序的运行周报无关，见 `08-storage-operations.md` 第 5.3 节） |
| `blog_sync` | 执行服务器博客同步脚本 |
| `skill_view` | 按需读取 SKILL.md |
| `recall` | 检索主对话角色与用户的过往对话 |

- `shell`：执行前调用 `rtk rewrite <cmd>`（2 s 超时，退出码 0/3 且有输出才采用；RTK 1.2.0 起 1 为不改写、2 为拒绝）。输出超过 `output_limit`（默认 8000 字）时，完整内容存到 `<media_dir>/tool-output/`（随媒体清理回收），返回首 40% 尾 60% 与“共多少行、存在哪里、用 fs_search / fs_read 细看”的说明；stdout/stderr 与等待并发读取，每路最多保留 4 MB，超出时如实标注截断。Unix 下子进程自成进程组（`process_group(0)`，不经外部 `setsid` 程序包装，否则目标程序不存在时也会“启动成功”并以 127 退出，`fs_search` 等就无法退回备选程序），超时、取消或调用被丢弃时 `kill -KILL -<pgid>` 清理整个进程组。硬禁止：对 `/`、`/etc`、`/usr`、`/var/lib/lyrabot`、`/opt/lyrabot` 的递归删除，`mkfs`、`dd of=/dev/*`、关机重启；其余不审批（单用户设计）。每次调用（含被拒绝的）写入审计 JSONL `/var/log/lyrabot/audit.jsonl`（达到 5 MB 自动轮转为 `.1`，保留当前与 1 份历史共约 10 MB，由互斥锁保证并发安全）。Windows 开发机需把 shell 指向 Git Bash，否则会解析到 WSL 的 bash.exe。
- `memory`：按角色构造实例——主对话角色可写 `user`/`memory`，并与记忆整理共用写锁（见 `04-persona-memory.md` 第 3 节）；专员的实例只可写自己的记忆文件（经编排的 extras 钩子注入），使用独立的锁。
- `cron`：5 段表达式按北京时间（croner + jiff）；运行时每 30 s 检查到期任务，停机期间错过的只补一次；`remind` 以〔定时提醒〕消息交给主对话角色，`task` 派给指定执行者/专员并按 relay 交回；恢复暂停的任务以当前时间为基准，不补发。动作带 `once: true` 的一次性任务（“明天 9 点”“11 月 10 日”这类具体某天的事）触发前即删除，不会第二年再响（2026-11-09 验收时发现并修复）。没有单独的聊天命令。
- `skill_view`：扫描 `skills/*/SKILL.md` frontmatter，技能清单写在工具说明里；当前技能 grill-me、lyrabot-docs（定位本项目文档，同时列服务器路径与仓库路径，部署时文档同步到 `/opt/lyrabot/docs/`）。原 mail-vps-ops、grok-search、角色按需资料已分别由 mail 工具、grok 插件、persona_notes 取代。
- `mail`：保留已验证的 `mail_vps_fetch.py`（仅标准库，经受限 SSH key；位于 `assets/tools/`，Rust 工具调用时读取 `[tools.mail].config` 即服务器 `/etc/lyrabot/secrets/mail_vps.toml` 并经环境变量 `LYRABOT_MAIL_VPS_CONFIG` 传入，手动直接运行脚本时未设置该环境变量则回退读取 `~/.config/lyrabot/mail_vps.toml`），工具把结构化参数映射为命令行、做必填校验、解析 JSON，`media_tag/preferred_media_tag` 指向的附件与链接 txt 自动投递；全部邮箱列表不自动加 `--domain/--limit`；邮件服务器端的 API 会按 Postfix 别名表把别名地址解析到实际邮箱，列邮箱结果另带 `aliases`，工具说明提示别名可直接读信、作发件人；服务端另有独立防线：回复、转发、移入废纸篓、删除必须带 `message_ref`，`message_ref` 的文件名只能是单个目录项，不跟随符号链接，邮箱目录须解析在邮件根目录内，经 sudo 调用的写命令只允许读写账户；写操作失败提示“不要重试、先 read 核实”。Python 只在邮件操作时启动，不在热路径。
- `komari_report`：Python 版逐条移植为 Rust（同样的校验、错误码、口径：近 24 h UTC，缺失不记零），实测 13 台节点 12 台有效。“流量日报”“流量报告”“服务器流量”“探针流量”都指它；网站访问统计是另一回事（已在 ops 介绍、工具说明、ops 记忆与派活规则里写明）。
- `blog_sync`：调用 `/usr/local/bin/blog-sync-kbase.sh`（超时 1300 s），日志含“代理同步失败”时在汇报首行提示一次，不干预脚本。
- `recall`（2026-11-08）：检索主对话角色与用户之前的会话与压缩摘要，以及当前会话中已被压缩出上下文的原话（2026-11-13 起：以当前会话最近一次压缩的 `first_kept` 为界，界线之前的条目可检索，仍在上下文里的不重复返回）。查询时先把检查点之后的新条目增量写入 FTS5 trigram 索引（每次最多 20 批、每批 2000 条，每条只索引前 2000 字），再在 SQL 中按上述范围取最新 8 条，返回命中处前后约 60 字的片段（总计 ≤1500 字），注明日期与说话人（往年的记录带年份）。查询可写多个说法（空格、顿号分隔，最多 6 个），分别匹配后合并去重；3 字以下的词退回子串扫描。query 留空时返回之前最近的 12 条对话（按时间正序）——“上次说去哪儿玩了”这类问题字面关键词对不上原话，靠这一模式找到。不用就没有常驻开销。GC 删除主对话角色会话时（2026-12-07 起）先补齐它未入索引的条目，再把索引行改为归档（会话号取负，与之后复用同一编号的新会话区分），只删原始条目，因此 30 天前聊过的事仍能翻到；其他会话本就不入索引。删除后回调检查点，避免编号复用漏索引。
- 原设计中的 `send` 工具未实现：执行者产出的媒体随〔后台结果〕由主对话角色那一轮一起发出。
- 工具分配：主对话角色见 `04-persona-memory.md` 第 1 节；worker 与专员的工具清单见配置 `[orchestra]`。

## 2. 可插拔提供方（lyrabot-plugins）

- 配置结构：`[plugins.<类别>] active` + `providers.<名>`（原始 TOML 表，含 `kind`），类别为 image、tts、search、grok；字段示例见 `config/lyrabot.example.toml`。工具每次调用读取当前激活提供方，`/provider` 写回后立即生效。secret 只接受 `*_file`（取文件首行）；`/provider` 拒绝修改 `*_file` 与 `kind`，修改后若新配置校验失败自动恢复原文件。
- 元宝搜索（kind `tencent_wsa`，2026-11-07 实测）：`POST <url>`，`Authorization: Bearer <服务 API Key>`，请求体 `{"Query", "Cnt"(10/20，其他值报 illegal Cnt), "Site"?, "Mode"?}`；解析 JSON 前先校验 HTTP 状态码，非 2xx 直接报状态码与前 300 字响应体；返回 `Response.Pages` 为 JSON 字符串数组（title/url/site/date/passage/content/score/favicon/pics），错误在 `Response.Error`。`FromTime` 被拒绝；`Mode:1` 对普通查询可能返回空，默认 0。
- 生图（kind `openai_images`）：无输入图 JSON 调 `/images/generations`，有输入图 multipart 调 `/images/edits`（mask 需配合输入图）；`b64_json` 或 `url` 均支持；生成请求遇 HTTP 5xx/429 等 2 秒重试 1 次（4xx、超时与连接错误不重试）；HTTP 200 但正文含 `error` 判失败；响应体上限 32 MB，URL 结果图与参考图下载按块限流上限 20 MB 且校验 HTTP 状态码；本地参考图（`file://` 或本地路径）经真实路径校验，仅允许 media 目录、QQ 收件目录 `inbox_dir` 或 shell 工作目录 `workdir` 内的文件；解析 PNG/JPEG/WebP/GIF 头部校验图片格式并取实际尺寸（识别失败直接报错，不发出坏图），与请求比例偏差 >5% 时提示。
- 语音（kind `gptsovits_http`）：经服务器本机 19880（SSH 反向隧道到工作站）调用 GPT-SoVITS，遇 HTTP 5xx 或连接失败/中断等 3 秒重试 1 次（超时与 4xx 不重试）；校验 RIFF/WAVE 与 data 块长度（空/截断即失败）；连不上时明确提示“语音工作站离线或转发未建立”。
  - 语气由主对话角色从 `speak` 的固定 `scene` 选项中选（soft、lively、happy、exclaim、question、apology、intimate、romantic、morning、neutral、low_energy，不填为 soft），名字是工作站 bridge 的场景别名；不再传 profile/reference，也不交给工作站按关键词自动选择（那套规则面向游戏台词，日常文本常选成命令或严肃语气，听感尖锐）。
  - 不开放 narration：其参考音频在长文本上偶发拖长数秒，讲故事用 soft（2026-11-27 实测 soft 连续 4 次时长稳定）。
  - 发送前去掉表情与 Markdown 标记：表情曾让工作站合成直接失败，标记会被读成停顿；清理后为空则在本地拒绝。
  - 单次默认最多 600 字（提供方可配 `max_text_length`）：32 kHz WAV 约 64 KB/秒，实测约 5.45 字/秒、约 11.7 KB/字，600 字约 7.0 MB（仍在 QQ 9 MB 上传上限内，上限不宜超过约 700 字）；更长的文案由主对话角色按段落多次调用，每段一条语音。
- grok（kind `openai_chat`）：`grok_search`（JSON 结果数组）与 `grok_fetch`（网页转 Markdown）。请求复用内核的流式 Chat Completions 客户端（连接池、SSE 解析、可重试错误退避重试、工具取消即中止），总时长受提供方 `timeout_s`（默认 120 秒）约束，分段超时为首字节 15 秒、流空闲 45 秒（均不超过 `timeout_s`），使卡住的连接能在总预算内触发 3 次重试，超时后取消读流任务、不留连接；模型输出达到长度上限（`finish_reason = length`）时在结果末尾注明“可能不完整”。用流式是因为 grok 联网检索常需十几秒到一分多钟，中转前置 CDN 若按默认 15 秒等待响应头，非流式请求会被截断成 524；流式的响应头立即返回，不依赖 CDN 的超时配置。`grok_fetch` 可带 `focus`，只提取相关段落（≤3000 字）；不带 `focus` 时提示尽量控制在约 12000 字以内，代码侧同样按 12000 字截断。
- 搜索结果整形（`shape.rs`）：元宝与 grok 搜索统一为“标题（来源 · 日期）/ 链接 / 摘要”的紧凑列表（grok 结果没有来源与日期，这两项留空）；按链接（协议、`www.`、主机名大小写、末尾斜杠、锚点不计，路径与参数区分大小写）与标题去重；元宝按 `score` 排序、摘要缺失时用正文开头；摘要在句子边界截到 200 字。grok 搜索解析失败时截取原文前 4000 字。
- `watch_video`（2026-11-08）：用 `[tools] video_model`（默认 `kimi-for-coding`，须在主对话角色提供方的模型目录中且支持视频，否则不注册）代看视频并回答问题（主对话角色一律经它看视频，主模型换成支持视频的模型、甚至与 `video_model` 相同也不直接收视频），主对话角色再用自己的口吻回复。只允许读取媒体目录或 QQ 收件目录（`platforms.qq.inbox_dir`，可独立配置）内的普通文件；超过 20 MB、时长超过 10 分钟或读不出时长（每次先用 ffprobe 读时长，与文件大小无关）先用 ffmpeg 压到 480p、每秒 2 帧、去掉音轨（独立临时文件、原子改名发布，结果缓存在 `<media_dir>/video-cache/`，缓存名含源路径哈希、大小与纳秒精度的修改时间，同名或被替换的视频不会命中旧缓存，所有失败出口清理临时文件，180 s 超时）；超过 10 分钟只看前 10 分钟并在结果开头注明，读不出时长时也如实说明；压缩后仍超 20 MB 则看不了。

## 3. 抖音外部服务（lyrabot-douyin）

- 服务：`lyrabot-douyin`（目录 `/opt/lyrabot-douyin`、`/var/lib/lyrabot-douyin`，socket `/run/lyrabot-douyin/login.sock`，组 `lyrabot-douyin`），源码同步在 `ops/douyin/`。不走 MCP shim：服务按 `SO_PEERCRED` 的 **UID** 授权（`DOUYIN_ALLOWED_UID`，即运行用户 `lyrabot`），`publish`、`verification_request_sms`、`verification_submit` 还要求调用方 PID 等于 `systemctl show <单元> MainPID`，单元名读 `DOUYIN_GATEWAY_UNIT`（默认 `lyrabot.service`）。`lyrabot` 主进程直连 socket 即可满足。
- 协议：每次一个连接，一行 JSON 请求、一行 JSON 响应。登录 `{"action":"status"|"login","recover"?}`（响应 ≤3 MB，含 `qr_png_base64` 时落盘 PNG 作为媒体）；内容 `{"action":"content","request":{...}}`（两种图片导入请求 ≤12 MiB，其余请求 ≤4096 字节；响应 ≤1 MB）。只有 status/login、list、job 在连接错误时重试一次，写请求不重发；超时 50 s。工具为 `douyin_login / douyin_content / douyin_verification`，归创作专员。
- 校验与净化：参数白名单与格式（release_id、32 位 plan_id/job_id/image_id、64 位 cover_id、publish_at 必须带时区）；响应根字段、状态集合、恢复指引集合、分页范围，缺字段报错而不 panic；封面预览 JPEG 必须为 320×240 / 240×320、≤32 KB，落盘后作为媒体发给用户（`cover_import_saved` 导入的单图只校验不发送，配对后由 `cover_pair` 发出那两张双槽预览，一对封面只发 2 张）；递归拒绝含 cookie/base64/path 的键名，以及 cookie 赋值、file://、绝对路径、base64 原文。
- 封面制作目录（`[douyin] saved_covers_dir`，服务器 `/var/lib/lyrabot/workspace/starlibrary_covers`）：只读 `<release_id>/<release_id>_<9x16|16x9|4x3|3x4>.<png|jpg|jpeg|webp>`，拒绝符号链接与非普通文件，读取前后比对大小与修改时间，格式/比例/像素按文件头校验；image_id = sha256(release_id、文件名、内容哈希) 前 32 位，内容变化即失效。
- 发布（用户决定）：`publish` 不给模型。用户在 QQ 发送整条“确认发布”或“确认发布 <plan_id>”时，运行时在命令解析与模型之前拦截，立即回执，后台直接提交发布并跟进任务最多 3 分钟；需要短信验证时自动请求发码；结果以〔抖音发布：…〕消息交给主对话角色转述。只发“确认发布”时（2026-12-07 起），程序先向服务查询仍在 15 分钟确认窗口内的预览（内部动作 `staged`，不开放给模型）：恰好一个就按它提交；没有时直接回复“没有待发布的预览、没有提交”；有多个时不提交，回复每个作品对应的完整口令；服务查询失败同样不提交。
- 发布后自动收尾（2026-12-05）：服务把任务记为 `published` 后，按 `ops/douyin/DIRECTORY.md` 的保留策略自行归档清单、删除原片和该期封面库（跨期配对引用时整期保留），结果写在任务的 `retention` 字段。LyraBot 收到发布成功回执后，删除制作目录里该期的封面成品，并在〔抖音发布：…收尾：…〕中告诉主对话角色不要再让专员手动清理。预览小图仍交给 24 小时媒体清理，以免暂存待发的消息补发时找不到文件。
- 短信验证码：存在发布任务的收码绑定时拦截纯文本六位数字（收码未就绪或已过期也拦截并给固定回执）；固定回执直接发给用户，验证码只在提交请求里出现，不进入模型、日志、会话记录；结果另以〔抖音短信验证…〕告知主对话角色。发码请求被取消时守卫复位收码状态；发码结果非 ready 时报告失败。
- QQ 图片：入站图片的本地路径登记 30 分钟（最多 20 张），供 `cover_sources` / `cover_import` 使用。
- 上传耗时：服务器出口整形到 2.7 Mbit（`deploy/README.md`“出口整形”），网页上传约 330 KB/s，成片宜在约 600 MB 以内（上传最多等 55 分钟）。stage 期间任务一直停在“等待视频处理”属正常；预览就绪前用户发“确认发布”会被守卫以“须先stage并核对…”拒绝，不是故障，也不消耗计划。
- 人工操作抖音浏览器的步骤见 `deploy/README.md`。
