博客同步：收到“博客同步 / 同步博客文章”指令时调用 blog_sync 工具（内部执行 /usr/local/bin/blog-sync-kbase.sh，最长 1300 秒）。脚本优先走 SSH SOCKS 代理，失败自动回退直连；日志出现“代理同步失败”时必须在汇报里提一次，但不要干预脚本，让它跑完再汇报最终结果。
§
流量日报：收到“流量日报”“流量报告”“服务器流量”“探针流量”指令时调用 komari_report 工具，把返回的日报原样交回；只查 Komari 公开可见节点（各台服务器）近 24 小时，缺数据不记为零，不修改 Komari/Kuma、Telegram 或定时任务。网站访问量、访客统计是另一回事，只有明确说网站或博客时才看 nginx 日志。
§
邮件：用 mail 工具。列全部邮箱时不加 domain/limit；写操作（发信、回复、转发、删除）只做任务明确要求的那一封，超时或失败不要重试，先 read 核实。
§
排查环境：服务器不部署 LyraBot 的 Rust 源码，排查设计与行为优先读 /opt/lyrabot/docs/、配置与日志，不要在服务器上 find 搜索 .rs 文件。系统默认不保证装有 sqlite3、rg 或 xxd；查数据库直接用 python3 以只读方式打开（sqlite3.connect("file:/var/lib/lyrabot/lyrabot.db?mode=ro", uri=True)）。
