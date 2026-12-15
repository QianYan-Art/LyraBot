# 存储、运行与部署

记录日期：2026-11-07（2026-11-09 自 `01-architecture.md` 拆出整理，2026-11-10 命名统一为 LyraBot）
范围：`lyrabot-store`、长期运行与稳定性、构建部署、调试协作约定、定期评估与周报。服务器上的具体操作步骤见 `deploy/README.md`。

## 1. 存储（lyrabot-store）

单个 SQLite 文件（服务器 `/var/lib/lyrabot/lyrabot.db`，WAL，`synchronous=NORMAL`）。读写都经同一个专用线程串行执行（单用户吞吐足够，且避免 `SQLITE_BUSY`）。迁移脚本内嵌，启动时按版本号顺序执行；当前 schema v5。

| 表 | 用途 |
|---|---|
| `sessions` | id、kind(persona/worker/specialist)、name、parent_session、fork_entry、leaf_id、model、effort、status、run_owner（执行者运行标记）、created/updated |
| `entries` | 会话树条目（见 `03-model-kernel.md` 第 2.3 节） |
| `mailbox` | 执行者 → 主对话角色的汇报信箱（未确认的汇报，确认后删除） |
| `run_queue` | 交给运行中执行者、尚未确定写进其会话的插话/追问（v3） |
| `outbox` | 平台发件箱（暂时没有投递通道的出站消息，v3） |
| `expressions` | 说法库 |
| `memory_candidates` | 学习器提取、等待整理的记忆候选（v4） |
| `memory_revisions` | 记忆整理的修订：整理前后全文与变更说明，保留最近 20 次（v4） |
| `recall_fts` | 过往对话检索的 FTS5 trigram 索引（v4）；会话号为负的行是已被 GC 删除的主对话角色会话的归档文本 |
| `cron_jobs` | 定时任务（动作 JSON，一次性任务带 `once`） |
| `quota` | QQ 主动消息月度额度计数（`qq_proactive:YYYY-MM`），发送前原子占用、失败归还（v5 起，旧版存在 kv 中，迁移时转入） |
| `kv` | 杂项状态（当前人格会话、记忆快照、学习进度、检索检查点、QQ 会话、上次清理时间等） |

- 清理：`/gc [天数]` 与每周一次的自动清理删除已结束且超过 N 天的会话及已归档的后台任务/专员任务会话（默认 30 天），连同其条目、信件、插话与 kv；主对话角色会话的聊天文本与摘要保留在检索索引里作为归档，供 `recall` 翻旧账（只有文字，每条至多 2000 字）；当前会话、排队或运行中的执行者/专员任务、被较新会话引用的历史与还有未确认汇报的会话保留（长期记忆文件独立存放于 `<memory_dir>`，不受会话 GC 影响）。删除较多时执行 `wal_checkpoint(TRUNCATE)` 与 `VACUUM`。
- 媒体：`<media_dir>` 每小时检查一次，删除 24 小时前的文件，跳过未确认汇报、发件箱与发送中引用的文件。
- 服务器文件布局：程序 `/opt/lyrabot/bin/lyrabot`（`lyrabot.prev` 为上一版）、资产与文档 `/opt/lyrabot/{persona,agents,skills,tools,docs}`、周报脚本 `/opt/lyrabot/report`、部署提交号 `/opt/lyrabot/VERSION`；配置 `/etc/lyrabot/lyrabot.toml`、凭据 `/etc/lyrabot/secrets/*`（属主 `lyrabot`，0600）；数据 `/var/lib/lyrabot/{lyrabot.db,memory,media,stickers,workspace,reports}`；日志进 journald，shell 审计在 `/var/log/lyrabot/audit.jsonl`（达到 5 MB 自动轮转为 `.1`）。

## 2. 长期运行与稳定性

- 资源：tokio `worker_threads=2` + mimalloc；常驻内存约 26–37 MB（Hermes 网关曾约 240 MB）。
- systemd：`Type=notify`、`WatchdogSec=60`、`Restart=always`（`RestartSec=5`）、`MemoryMax=400M`（仅作失控保护）。`apps/lyrabot/src/watchdog.rs` 直接写 `NOTIFY_SOCKET`（无依赖）：进入服务循环发 `READY=1`，退出前发 `STOPPING=1`；独立任务每 20 秒探活，QQ 接收循环 180 秒内有推进（心跳、收包、重连退避都算）且存储线程 5 秒内响应才发 `WATCHDOG=1`，否则停发，约 60 秒后由 systemd 杀掉重启。探活不看主处理循环（`/compact` 等命令会在其中正常等待模型数分钟）。本地 CLI 没有 `NOTIFY_SOCKET`，全部为空操作。
- 观测：`/status` 汇总版本、上下文、缓存命中、内存与运行时长；tracing 记录每轮用量、学习与清理结果；每周一生成只读周报（第 5 节）。
- 启动顺序：配置与迁移 → 恢复被中断的后台任务 → 补写中断的记忆整理 → 装载未确认汇报 → 接入平台与定时任务。

稳定性修复（2026-11-08，依据 codex 静态审阅逐条核实）：

- 内核：压缩被打断时与生成被打断同样经 `unconsumed` 交回输入，压缩自身失败只告警；工具调用预算在执行前检查；取消时给工具 2 秒自行收尾。
- 运行时：人格一轮放在独立任务里执行，panic 也会复位阶段；未注入的插话在被打断时并回缓冲，`/stop` 时一并丢弃；GC 保留排队或运行中的执行者，每周自动清理还要求没有后台任务。
- 子进程：stdout/stderr 与等待并发读取，避免大输出写满管道卡到超时；future 被丢弃时由守卫终止整个进程组。
- 模型：错误正文读取有期限并响应取消；SSE 残余与工具调用索引设上限。
- QQ：连接与 Hello 期限、心跳 ACK 看门狗、拒收事件清锚点、发件箱补发失败放回；`allowed_users` 必须恰好一个。
- 抖音：响应缺字段不再 panic；发码取消时复位收码状态。

记忆、检索与视频（2026-11-08，codex 两轮复核）修复了 UTF-8 切片、并发覆盖记忆、修订丢失、符号差异被去重、未知依据与操作、GC 后编号复用漏索引、当前会话挤掉历史命中、并发重复建索引、临时文件争用、静默截断等问题；修订先落库带来的中断窗口由启动补写覆盖。

## 3. 构建与部署

- 本地：cargo-zigbuild 交叉编译到 `x86_64-unknown-linux-gnu`（目标机 Debian 13 x86_64，命令见 `deploy/README.md`），只从干净且已推送的提交构建；二进制内嵌构建提交（有未提交改动时带 `-dirty`），`lyrabot --version`、`--check` 与 `/status` 首行显示。
- 部署：产物上传为 `/opt/lyrabot/bin/lyrabot.new`，保留 `lyrabot.prev` 后替换并 `systemctl restart lyrabot`；同一提交的 `persona/ agents/ tools/ skills/`、`ops/report/` 与 `docs/`（`docs/*.md`、`deploy/README.md` 改名 `deploy.md`、`config/lyrabot.example.toml`）一并同步，并写入 `/opt/lyrabot/VERSION`。只改人格资产或已有技能的正文时，同步对应目录后在 QQ 发 `/reload`；新增技能或改技能描述需重启。涉及数据库迁移的版本，停服前先在线备份数据库，稳定后删除备份。
- 运行用户 `lyrabot`（加入 `blogsync`、`lyrabot-douyin` 组）；邮件 SSH key 与 Komari 配置在 `/etc/lyrabot/secrets/`。首次安装用 `deploy/install.sh`，布局、RTK 升级、隔离测试与人工操作抖音浏览器等步骤见 `deploy/README.md`。
- 回滚：只用上一版二进制 `lyrabot.prev`；Hermes 已于 2026-11-08 完全移除，不再能回滚到 Hermes。
- 统一基线：本机 `git rev-parse --short=12 HEAD`、GitHub `main`、服务器 `/opt/lyrabot/VERSION` 与 `/status` 首行应一致。

## 4. 调试与协作约定

- 开发时的子代理模型与并行数按所用编码宿主的当前规则；并行时写入范围互不重叠。
- 代码疑难问题可在终端调用本机 `codex` CLI 做只读 debug 分析；结论需回到代码和测试中验证。
- 开发检查与 CI 一致：`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace`；抖音服务另在 `ops/douyin` 下跑 `python -m unittest test_staged test_retention`。覆盖率可选用 `cargo llvm-cov --workspace --summary-only` 查看（2026-12-08 为行覆盖约 80%，主程序运行时最低）。
- 运行时级测试共用 `apps/lyrabot/src/runtime/test_support.rs`：本地假模型服务（可回错误或一段流式正文）加指向它的最小运行时，记忆整理、启动补写、撤销与学习器都经它走真实数据库和记忆文件；新测试复用它，不要再复制一份配置。
- 抖音的 Unix socket 往返测试（`lyrabot-douyin` 的 `service_tests`：只发“确认发布”、短信验证、无效响应、专员工具的计划号映射与响应净化）只在 Linux 上编译。Windows 本机用 `cargo-zigbuild test --no-run -p lyrabot-douyin --target x86_64-unknown-linux-gnu.2.36` 交叉编译，再在 WSL 里运行输出的测试程序，不需要在 WSL 里装 Rust。
- 不提交、不推送，除非用户当次授权；secret 文件全部被 `.gitignore` 排除。

## 5. 定期评估与周报（2026-12-09）

### 5.1 周报的生成与内容

- 脚本 `ops/report/weekly_report.py`，部署在 `/opt/lyrabot/report/`。由 `lyrabot-report.timer` 每周一 09:00 触发，停机错过时开机补跑。
- 统计近 7 天的数据，只读，不调用模型。数据来源包括 lyrabot 的日志、shell 审计日志、数据库（只读打开）、记忆文件和 `systemctl show`。
- 报告依次包括：需要留意的事项、服务运行与重启、各模型的请求数与缓存命中、保活情况、额度用尽记录、按类型统计的告警与错误、工具调用（审计日志中的调用与失败，以及内核日志中已执行工具的失败次数与 ≥30 秒成功慢调用）、QQ 主动消息月度用量、发件箱积压、定时任务、后台任务结束数，以及各记忆文件的字数、条数和本期改动。
- 额度用尽单独列为记录，不计入告警：最低档套餐下这是预期情况，以后升级套餐时只需看这项是否归零。
- 与上次运行相比新出现的告警类型会标为“新出现”。
- 记忆改动按来源分成两种：
  - 当前内容等于本期某次整理的结果，算“整理”；
  - 否则算“整理以外”，包括手动编辑、memory 工具和 `/learn forget`。这类改动会把当时的文件另存为快照，补上修订表不记录手动修改的缺口。修订表只覆盖 `user.md` 和 `memory.md`，专员的记忆文件总是算作“整理以外”。
- 某一项读取失败时，报告照常生成，失败原因写进报告和“需要留意”。

### 5.2 存放、权限与保留

| 路径 | 内容 | 保留 |
|---|---|---|
| `/var/lib/lyrabot/reports/latest.md` | 最新一期周报 | 每次覆盖 |
| `/var/lib/lyrabot/reports/weekly/YYYY-MM-DD.md` | 历期周报 | 最新 26 期（约半年） |
| `/var/lib/lyrabot/reports/memory-snapshots/<时间>/` | 首次运行的基线和“整理以外”改动的记忆文件 | 最新 20 份 |
| `/var/lib/lyrabot/reports/state.json` | 上次运行时间、记忆文件哈希和已见过的告警类型 | 每次覆盖 |

- 服务以 `lyrabot` 身份运行，单独附加 `systemd-journal` 组来读日志；lyrabot 主服务本身不加入这个组。`UMask=0027`，报告和快照只有 lyrabot 能读。
- 超出保留数量的旧报告和旧快照，由脚本在每次运行结束时删除，不需要另外清理。
- 快照内容和记忆文件一样敏感，不外传。

### 5.3 查看与转发

- 和流量日报分开：运行周报只讲本程序自身，不含网络流量；“流量日报”“流量报告”“服务器流量”“探针流量”走 `komari_report` 工具（各台服务器近 24 小时流量）。为免模型混淆，技能描述、`komari_report` 工具描述和运维专员描述都写明了这条界线，说法里有“流量”的都归流量日报，分不清时先问。
- **QQ 里看**：
  - 说“周报”“最近运行情况”，运维专员会按 `lyrabot-report` 技能读最新周报，先讲需要留意的事项，再挑重点概括。
  - 想每周自动收到，就让主对话角色用 cron 设一个每周一 09:10 的定时后台任务，内容是“读最新周报，把需要留意的事和关键数字转给我”。每周会用 1 条主动消息和一次很小的后台任务。
- **服务器上**：
  - 直接看：`cat /var/lib/lyrabot/reports/latest.md`。
  - 立刻重新生成：`systemctl start lyrabot-report.service`，同一天重跑会覆盖当天那份。
  - 只看不写：root 运行 `python3 -I /opt/lyrabot/report/weekly_report.py --dry-run`。这样不写报告、状态和快照，可加 `--days N` 改统计天数；`--out` 指定报告目录，默认 `/var/lib/lyrabot/reports`。
- 对照 `memory-snapshots` 找回某次手动修改前后的内容，用 `diff` 对比。需要恢复时，先停用学习（`/learn off`），恢复文件后再开启。

### 5.4 评估节奏

| 频率 | 看什么 | 依据 |
|---|---|---|
| 每周（5 分钟） | 额度用尽的次数和分布（主要看是否有后台大任务挤占主对话）、告警里的新类型、重启次数、工具失败率、发件箱积压 | 周报第 1–5 节 |
| 每两周 | 记忆质量：有没有过时条目（比如已办完的约定）、重复或矛盾的条目、接近 2000 字上限的文件、“整理以外”的改动是否符合预期 | 周报第 6 节 + `/learn` 总览 |
| 每月（人工） | 回答质量：抽 2–3 段聊天和 1–2 个后台任务汇报，看有没有先想清楚该用哪条记忆、后台结果转述准不准、语气对不对 | QQ 聊天记录 |
| 每月 | 工具与依赖：对照上游检查 RTK、frp、Rust 依赖（Playwright 要和系统 Chromium 一起升级）；代码健康：clippy、全量测试、覆盖率（`cargo llvm-cov`）和文档维护校验 | 第 4 节命令、`deploy/README.md` |

### 5.5 安装、更新与停用

- 安装与更新：`deploy/README.md` 的“运行周报”一节，`install.sh` 也会一并安装。脚本随部署同步，改了脚本的提交部署后，下次运行即生效。
- 测试：在 `ops/report` 下运行 `python -m unittest test_weekly_report`。
- 停用：`systemctl disable --now lyrabot-report.timer`。彻底移除时删除两个单元文件、`/opt/lyrabot/report` 和 `/var/lib/lyrabot/reports`，然后 `systemctl daemon-reload`。
- 出问题时：用 `systemctl status lyrabot-report.service` 和 `journalctl -u lyrabot-report` 排查。
