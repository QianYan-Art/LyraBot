# 部署与更新（Debian 13 x86_64）

## 布局

| 路径 | 内容 | 属主 |
|---|---|---|
| `/opt/lyrabot/bin/lyrabot`（`lyrabot.prev` 为上一版） | 程序 | root |
| `/opt/lyrabot/{persona,agents,skills,tools,docs,report}` | 人格资产、执行者提示、技能、邮件 helper、项目文档（供 lyrabot-docs 技能读取）、运行周报脚本与单元 | root（只读） |
| `/var/lib/lyrabot/reports` | 运行周报、状态与记忆快照（`docs/08-storage-operations.md` 第 5 节） | lyrabot（0750） |
| `/etc/lyrabot/lyrabot.toml` | 配置（`/provider` 会写回，故目录属运行用户） | lyrabot 640 |
| `/etc/lyrabot/secrets/` | kimi、元宝、生图、grok、QQ、Komari、邮件 SSH key 与配置 | lyrabot 600 |
| `/var/lib/lyrabot/` | 运行用户家目录；数据库（`lyrabot.db`）、记忆、表情包、媒体、工作目录、制作目录 `workspace/starlibrary_covers` | lyrabot |
| `/etc/systemd/system/lyrabot.service` | `lyrabot --qq`，User=lyrabot，`Type=notify` + `WatchdogSec=60`，Restart=always，日志进 journald | root |
| `/etc/sudoers.d/lyrabot` | `lyrabot ALL=(ALL) NOPASSWD: ALL` | root 440 |
| `/usr/local/bin/rtk` | RTK 1.3.0（官方 x86_64 musl 包；升级方法见下文“升级 RTK”，升级时临时保留的 `rtk.prev` 验证后可删） | root |
| `/opt/lyrabot-douyin`、`/var/lib/lyrabot-douyin`、`/run/lyrabot-douyin/login.sock` | 抖音服务（`lyrabot-douyin.service`，运行用户 douyin-runner，源码同步在本仓库 `ops/douyin/`） | douyin-runner |
| `/etc/lyrabot-douyin.env` | `DOUYIN_ALLOWED_UID`（运行用户 lyrabot 的实际 UID，现网为 997）、`DOUYIN_GATEWAY_UNIT=lyrabot.service`、`DOUYIN_EXPECTED_ACCOUNT` | root 600 |
| `/etc/systemd/system/egress-shaping.service` | 整机公网出口整形（本仓库 `deploy/egress-shaping.service`）：eth0 根 qdisc 为 CAKE 2.7 Mbit，开机自启 | root |

运行用户 `lyrabot`（uid 997）附加组：`blogsync`（博客同步脚本、`/etc/blog-sync/proxy.key` 与博客站点目录共用的组）、`lyrabot-douyin`（抖音 socket）。

服务器上已不存在 Hermes：hermes 用户与家目录、`hermes-gateway` 及其清理定时器、`hermes-*` 脚本与 sudo 规则已于 2026-11-08 删除；原 `99-hermes-key-only.conf`（禁用 SSH 密码登录）与 `90-hermes-limits.conf`（journald 100 MB / 7 天）内容保留，更名为 `99-key-only.conf`、`90-journal-limits.conf`。**不再能回滚到 Hermes。**

## 首次安装

本机：`cargo zigbuild --release --target x86_64-unknown-linux-gnu.2.36 -p lyrabot`，把二进制、`assets/{persona,agents,tools,memory_seed}`、`skills/`、`docs/`（组装方式见下文“统一基线”）、`deploy/{lyrabot.service,lyrabot.server.toml,install.sh}` 与 `secrets/`（文件名对应 `lyrabot.server.toml` 中的 `*_file`，如 `kimi.key`、`yuanbao.key`、`qq.secret`）放进暂存目录上传，root 执行 `LYRABOT_QQ_APP_ID=<AppID> LYRABOT_QQ_OWNER=<user_openid> install.sh <暂存目录>` 后删除暂存目录。需先部署抖音服务（提供 `lyrabot-douyin` 组）并存在 `blogsync` 组。脚本可重复执行：程序与资产每次覆盖，暂存目录里给出的凭据同名覆盖，配置与记忆只在不存在时生成。邮件 helper 的配置格式见 `assets/tools/mail_vps.example.toml`，SSH 主机指纹放 `/var/lib/lyrabot/.ssh/known_hosts`。

## 统一基线（本地 = GitHub = 服务器）

- 只从**干净且已推送**的提交构建：`git status` 为空、`git push` 完成后再 `cargo zigbuild`。二进制内嵌构建提交（有未提交改动时带 `-dirty`）。
- 部署时把同一提交的 `persona/ agents/ tools/ skills/`、`ops/report/`（到 `/opt/lyrabot/report`）与 `docs/`（`docs/*.md`、`deploy/README.md` 改名 `deploy.md`、`config/lyrabot.example.toml`）一并同步，并写入 `/opt/lyrabot/VERSION`。
- 核对：本地 `git rev-parse --short=12 HEAD`、GitHub `main`、服务器 `cat /opt/lyrabot/VERSION` 与 `lyrabot --version`（QQ 里 `/status` 首行）应为同一哈希。
- 服务器专属的值（凭据、QQ 账号、提供方地址、抖音账号）只存在于 `/etc/lyrabot` 与 `/etc/lyrabot-douyin.env`，不进仓库。

## 更新程序

```bash
scp target/x86_64-unknown-linux-gnu/release/lyrabot root@<server>:/opt/lyrabot/bin/lyrabot.new
ssh root@<server> 'chmod 755 /opt/lyrabot/bin/lyrabot.new && cp -a /opt/lyrabot/bin/lyrabot /opt/lyrabot/bin/lyrabot.prev && mv -f /opt/lyrabot/bin/lyrabot.new /opt/lyrabot/bin/lyrabot && systemctl restart lyrabot'
```

替换前先自检新程序：`/opt/lyrabot/bin/lyrabot.new --config /etc/lyrabot/lyrabot.toml --check`。它会对主对话、学习、看视频、后台与专员要用的模型各发一次 1 token 请求，有模型被拒（如当前套餐无权使用）时以非零退出并列出模型，此时不要替换；改了 `persona.model` 等模型配置后同样先跑一次。自检会打开现用数据库，可能把会话记着的已下架模型改为默认模型。

回退到上一版程序：`mv /opt/lyrabot/bin/lyrabot.prev /opt/lyrabot/bin/lyrabot && systemctl restart lyrabot`。

只改人格资产或已有技能的正文时重新上传对应目录，然后在 QQ 发 `/reload`（S2 记忆快照在新会话或压缩后生效）；新增技能或改技能描述需重启。

## 运行周报

只读汇总脚本，每周一 09:00 生成，内容与管理方案见 `docs/08-storage-operations.md` 第 5 节。`install.sh` 会一并安装；已有服务器单独安装或更新时：

```bash
scp ops/report/{weekly_report.py,lyrabot-report.service,lyrabot-report.timer} root@<server>:/opt/lyrabot/report/   # 目录不存在时先 install -d -m 755 /opt/lyrabot/report
ssh root@<server> 'chown -R root:root /opt/lyrabot/report && chmod 644 /opt/lyrabot/report/* \
  && install -d -o lyrabot -g lyrabot -m 750 /var/lib/lyrabot/reports \
  && install -m 644 /opt/lyrabot/report/lyrabot-report.{service,timer} /etc/systemd/system/ \
  && systemctl daemon-reload && systemctl enable --now lyrabot-report.timer && systemctl start lyrabot-report.service'
```

只改了 `weekly_report.py` 时只需替换脚本，下次运行生效；改了单元文件要重新 `install` 并 `daemon-reload`。

## 升级 RTK

服务器直连 GitHub 很慢，在本机下载 `rtk-x86_64-unknown-linux-musl.tar.gz` 与 `checksums.txt`，核对 SHA256 后上传，服务器上再核对一次；解压后以 `lyrabot` 身份在 `/var/lib/lyrabot`（服务工作目录）下测试 `rtk rewrite "git status"` 返回 3 并输出 `rtk git status`、`rtk rewrite "echo hi"` 返回 1，再保留 `rtk.prev` 原子替换。注意：在 `lyrabot` 无权访问的目录（如 `/root`）下测试，1.x 会对所有命令返回 1。

## 抖音成片入库（本机）

在本仓库根目录运行 `pwsh ops/douyin/lyrabot-upload.ps1`（兼容 PowerShell 5.1；默认读 `%USERPROFILE%\Videos\OpenFilm\Tools\lyrabot-publish.json`，字段见 `ops/douyin/lyrabot-publish.example.json`，`host` 填裸 IPv6 地址时脚本自动加方括号；视频须是 `projects_root` 内的普通 MP4；编号按目录名 `yu-epNN[-rN]` 优先、文件名其次推断，修订版建议显式传 `-ReleaseId`；以 root 登录服务器，调用本仓库 `ops/douyin/stage_release.py prepare` 与服务器 `/opt/lyrabot-douyin/stage_release.py install`，入库到 `/var/lib/lyrabot-douyin/releases/<release_id>/`）。

服务器出口只有 3 Mbps，抖音网页上传实际约 330 KB/s：563 MB 约 27 分钟，而上传最多等待 55 分钟（`content.py` 的 `UPLOAD_TIMEOUT`），所以成片宜控制在约 600 MB 以内（OpenFilm 导出选 H.264、画质「标准」或「高」）。修订原片时用新编号（如 `ep04-r2`）入库，同编号不同内容会被拒绝；封面绑定原视频，换了原片要为新编号重新导入并配对封面。

## 出口整形

套餐带宽 3 Mbps，超出部分会被云平台直接丢包；不整形时大文件上传把上行占满，TCP 重传率达 15–20%，抖音网页上传会中途报“上传失败”。`egress-shaping.service` 把 eth0 出口整形到 2.7 Mbit（CAKE，按连接公平分配，上传期间 SSH、QQ 网关、博客与 frps 仍可用，排队延迟约 1–3 ms），对整机所有服务生效。CAKE 统计里的 drops 是本机队列管理的主动丢包（BBR 不按丢包降速，会体现为 TCP 重传），不是线路丢包。

```bash
install -m 644 egress-shaping.service /etc/systemd/system/ && systemctl daemon-reload && systemctl enable --now egress-shaping
tc -s qdisc show dev eth0          # 应为 cake bandwidth 2700Kbit
systemctl disable --now egress-shaping   # 撤销，恢复内核默认 qdisc
```

改速率时改单元中的 `2700kbit`，再 `systemctl daemon-reload && systemctl restart egress-shaping`，并用 `tc -s qdisc show dev eth0` 核对；换套餐带宽时同步调整。

## 切换与清理记录

- 2026-11-08 01:36（北京时间）切换：抖音服务 gateway 单元名改为可配置、允许 UID 改为运行用户、博客代理 key 属主改为运行用户，停用 hermes-gateway 并启用新服务。
- 2026-11-08 08:58：抖音账号改过抖音号后，`DOUYIN_EXPECTED_ACCOUNT` 同步更新后状态为 logged_in。以后再改抖音号时同样要改 `/etc/lyrabot-douyin.env` 并重启 lyrabot-douyin。需要人工操作浏览器时：root 执行 `python3 /opt/lyrabot-douyin/manual_window.py open`（输出本次的临时 noVNC 密码，窗口最长 15 分钟），本机 `ssh -N -L 16085:127.0.0.1:6085 root@<server>` 后打开 `http://127.0.0.1:16085/vnc.html`；浏览器空闲 180 秒会关闭（黑屏），需持续发送 status 保活；用完执行 `manual_window.py close`。
- 2026-11-08：清理残留——删除服务器 `/tmp` 中 Hermes 时期的上传暂存、测试目录与 `/root` 下引用 hermes_cli 的检查脚本；博客目录中两个仍属原 hermes UID 的文件改为 `root:blogsync`（与其余文章一致）；博客同步脚本注释去掉 hermes。
- 2026-11-10：项目内部命名与部署路径全面统一为 `lyrabot`（消除旧代号 `qya` 与特定人设服务名 `tangyuge`）：二进制、crate 前缀、配置、数据库、环境变量、服务器目录（`/opt/lyrabot`、`/etc/lyrabot`、`/var/lib/lyrabot`、`/var/log/lyrabot`）、systemd 单元（`lyrabot.service`）、运行用户（`lyrabot`，UID 997 不变）及抖音外部服务（`lyrabot-douyin`）全部统一。
- 2026-11-16：第四期两次上传在中途被平台判失败（880 MB 原片，分别在约 30 分钟和 9 分钟时；降码率后的 563 MB 也在 6 分钟时失败），原因是上行超出 3 Mbps 后被硬性限速丢包。启用 `egress-shaping.service` 后 563 MB 一次传完并发布。
