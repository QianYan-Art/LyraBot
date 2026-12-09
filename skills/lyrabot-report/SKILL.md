---
name: lyrabot-report
description: 用户要看周报、最近运行情况、额度用了多少、有没有告警、记忆有没有被改动时读取：读服务器上每周自动生成的运行周报并转述。
---

# LyraBot 运行周报

每周一 09:00 由 `lyrabot-report.timer` 自动生成，由脚本统计，不经过模型，数字可以直接引用。

| 要看什么 | 路径 |
|---|---|
| 最新一期 | `/var/lib/lyrabot/reports/latest.md` |
| 历期（最近 26 期） | `/var/lib/lyrabot/reports/weekly/YYYY-MM-DD.md` |
| “整理以外”改动时存下的记忆快照（最近 20 份） | `/var/lib/lyrabot/reports/memory-snapshots/<时间>/` |

## 转述

1. 用 fs_read 读最新一期（问的是某一周，就读那一期），不要自己翻日志重新统计：周报按固定口径算好，重算既耗额度又容易对不上。
2. 先讲“需要留意”里的条目，再挑关键数字。关键数字包括：各模型请求数与缓存命中、额度用尽次数、告警数和新出现的类型、工具失败、记忆改动。几行就够，没问到的部分不展开。
3. 额度用尽是当前最低档套餐下的预期情况，只说次数和时段，不当成故障。
4. 报告里写了某项“读取失败”就如实转告，不要补猜。

## 重新生成与对照

- 用户要最新数据时：`sudo systemctl start lyrabot-report.service`，跑完再读 `latest.md`。同一天重跑会覆盖当天那份。
- 对照记忆快照：用 `diff` 比较快照和 `/var/lib/lyrabot/memory/` 下的现行文件，把差异讲给用户。用户明确要求时才恢复，恢复前先说清会覆盖哪些内容。
- 周报内容和评估节奏的说明见 `/opt/lyrabot/docs/08-storage-operations.md` 第 5 节。
