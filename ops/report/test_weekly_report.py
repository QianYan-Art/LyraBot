"""周报脚本测试：在 ops/report 下运行 `python -m unittest test_weekly_report`。

journalctl 与 systemctl 是外部边界，用替身代替；数据库、记忆文件、报告目录都是真实的临时文件。
"""

import json
import sqlite3
import tempfile
import time
import unittest
from pathlib import Path
from unittest import mock

import weekly_report as wr

LOG = [
    "2026-12-08T01:00:00.000Z  INFO 模型请求完成 session=1 model=k3 prompt_tokens=1000 cached_tokens=900 hit_pct=90% completion_tokens=5",
    "2026-12-08T01:01:00.000Z  INFO 模型请求完成 session=2 model=kimi prompt_tokens=500 cached_tokens=0 hit_pct=0% completion_tokens=5",
    "2026-12-08T01:30:00.000Z  INFO 缓存保活完成 session=1 count=1 max=9 prompt_tokens=1000 cached_tokens=980 hit_pct=98% completion_tokens=1 idle_s=1500",
    # 旧版本以 WARN/ERROR 记录的额度用尽，与新版本的 INFO 记录一样只算记录
    '2026-12-08T19:57:22.891Z  WARN 学习失败 error=学习失败：QuotaExhausted（HTTP 429）：{"error":{}}',
    "2026-12-08T19:58:00.000Z ERROR 主对话本轮模型请求失败 error=Some(LlmError { kind: QuotaExhausted, status: Some(429) })",
    "2026-12-08T20:10:00.000Z  INFO 学习遇到额度用尽，暂停 30 分钟后再试 error=学习失败",
    "2026-12-08T20:11:00.000Z  INFO 缓存保活遇到额度用尽，停止本轮保活 session=1 count=1",
    "2026-12-05T01:00:39.160Z  WARN QQ 媒体发送失败 error=读取 /var/lib/x.jpg 失败 path=/var/lib/x.jpg",
    "2026-12-05T01:00:40.160Z  WARN QQ 媒体发送失败 error=读取 /var/lib/y.jpg 失败 path=/var/lib/y.jpg",
    "2026-12-06T01:00:00.000Z  INFO 后台任务结束 id=3 status=\"已完成\" secs=120",
    "2026-12-06T02:00:00.000Z  INFO 后台任务结束 id=4 status=\"失败\" secs=30",
    "2026-12-06T03:00:00.000Z  INFO 定时任务触发 id=1",
    "无法识别的行",
]

SCHEMA = """
CREATE TABLE outbox (id INTEGER PRIMARY KEY, channel TEXT, payload TEXT, created_at INTEGER);
CREATE TABLE quota (key TEXT PRIMARY KEY, used INTEGER, updated_at INTEGER);
CREATE TABLE cron_jobs (id INTEGER PRIMARY KEY, name TEXT, schedule TEXT, action TEXT, enabled INTEGER, last_run INTEGER, created_at INTEGER);
CREATE TABLE memory_candidates (id INTEGER PRIMARY KEY, target TEXT, text TEXT, basis TEXT, created_at INTEGER);
CREATE TABLE memory_revisions (id INTEGER PRIMARY KEY, summary TEXT, before TEXT, after TEXT, created_at INTEGER);
CREATE TABLE kv (key TEXT PRIMARY KEY, value TEXT);
"""


class ParseTests(unittest.TestCase):
    def test_quota_is_a_record_not_a_warning(self):
        p = wr.parse_log(LOG)
        self.assertEqual([src for _, src in p["quota"]], ["学习与整理", "主对话", "学习与整理", "缓存保活"])
        self.assertEqual(dict(p["warns"]), {"QQ 媒体发送失败": 2})
        self.assertEqual(dict(p["errors"]), {})

    def test_model_requests_and_cache_hits(self):
        p = wr.parse_log(LOG)
        self.assertEqual(p["models"], {"k3": [1, 1000, 900], "kimi": [1, 500, 0]})
        self.assertEqual(p["keepalive"], [1, 1000, 980])
        self.assertEqual(dict(p["tasks"]), {"已完成": 1, "失败": 1})
        self.assertEqual(p["events"]["定时任务触发"], 1)

    def test_audit_counts_failures_inside_window(self):
        recs = [
            {"tool": "shell", "ts": 10, "exit": 0},
            {"tool": "shell", "ts": 11, "exit": 2},
            {"tool": "shell", "ts": 12, "exit": 0, "timed_out": True},
            {"tool": "mail", "ts": 13, "ok": False},
            {"tool": "mail", "ts": 14, "ok": True},
            {"tool": "shell", "ts": 99, "exit": 1},  # 窗口外
        ]
        lines = [json.dumps(r) for r in recs] + ["{坏行"]
        self.assertEqual(wr.parse_audit(lines, 10, 50), {"shell": [3, 2], "mail": [2, 1]})

    def test_kernel_tool_failures_slow_calls_and_empty_reply_are_tracked(self):
        extra = [
            '2026-12-15T05:18:34.843Z  INFO 工具调用较慢 tool="blog_sync" ms=392286',
            '2026-12-15T06:00:00.000Z  INFO 工具调用较慢 tool="blog_sync" ms=45000',
            '2026-12-15T09:55:05.684Z  WARN 工具调用失败 tool="web_search" ms=120 error=HTTP 502',
            '2026-12-15T09:56:00.000Z  WARN 工具调用失败 tool="web_search" ms=150 error=HTTP 502',
            '2026-12-15T09:57:00.000Z  WARN 工具调用失败 tool="web_search" ms=140 error=HTTP 502',
            '2026-12-15T09:05:40.590Z  WARN 模型返回空回复 session=96 model=kimi-for-coding finish_reason=stop reasoning_chars=5682 retrying=true',
        ]
        p = wr.parse_log(extra)
        self.assertEqual(dict(p["tool_failures"]), {"web_search": 3})
        self.assertEqual(p["tool_slow"], {"blog_sync": [2, 392286]})
        self.assertEqual(p["warns"]["模型返回空回复"], 1)
        self.assertEqual(p["warns"]["工具调用失败"], 3)

    def test_error_digest_and_malformed_numbers_do_not_corrupt_report(self):
        tricky = [
            # error= 后的自由文本包含伪造的 tool= 和 QuotaExhausted，不能覆盖真实 tool 或误算额度用尽
            '2026-12-15T10:00:00.000Z  WARN 工具调用失败 tool="shell" ms=20 error=grep 命中 tool=mail QuotaExhausted',
            # 异常耗时（非数字、Unicode 上标数字、超长整数、低于阈值）均不得崩溃或误计慢调用
            '2026-12-15T10:01:00.000Z  INFO 工具调用较慢 tool="blog_sync" ms=unknown',
            '2026-12-15T10:01:10.000Z  INFO 工具调用较慢 tool="blog_sync" ms=²',
            f'2026-12-15T10:01:20.000Z  INFO 工具调用较慢 tool="blog_sync" ms={"9" * 350}',
            f'2026-12-15T10:01:30.000Z  INFO 工具调用较慢 tool="blog_sync" ms={"9" * 5000}',
            '2026-12-15T10:02:00.000Z  INFO 工具调用较慢 tool="blog_sync" ms=5000',
            '2026-12-15T10:03:00.000Z  INFO 模型请求完成 session=1 model=kimi prompt_tokens=bad cached_tokens=10',
        ]
        p = wr.parse_log(tricky)
        self.assertEqual(dict(p["tool_failures"]), {"shell": 1})
        self.assertEqual(p["quota"], [])
        self.assertEqual(p["tool_slow"], {})
        self.assertEqual(p["models"], {"kimi": [1, 0, 10]})

    def test_memory_change_source(self):
        prev = {"user.md": wr.sha("甲"), "memory.md": wr.sha("乙"), "ops.md": wr.sha("丙")}
        files = {"user.md": "甲二", "memory.md": "乙二\n", "ops.md": "丙", "creator.md": "丁"}
        afters = [{"user": "其他", "memory": "乙二"}]
        self.assertEqual(
            wr.classify_memory_changes(prev, files, afters),
            {"user.md": "整理以外", "memory.md": "整理", "creator.md": "新文件"},
        )
        self.assertEqual(wr.classify_memory_changes(None, files, afters), {}, "首次运行只记基线")
        self.assertEqual(wr.memory_entries("甲\n§\n乙\r\n§\r\n\n§\n丙"), 3)


class EndToEndTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        root = Path(self.tmp.name)
        self.data, self.out = root / "data", root / "reports"
        (self.data / "memory").mkdir(parents=True)
        self.mem = self.data / "memory"
        (self.mem / "user.md").write_text("喜欢猫\n§\n住在杭州\n", encoding="utf-8")
        (self.mem / "memory.md").write_text("约好周日复盘\n", encoding="utf-8")
        audit = root / "audit.jsonl"
        now = int(time.time() * 1000)
        audit.write_text(json.dumps({"tool": "shell", "ts": now - 1000, "exit": 1}) + "\n", encoding="utf-8")
        self.cfg = root / "lyrabot.toml"
        self.cfg.write_text(
            f"[paths]\ndata_dir = '{self.data.as_posix()}'\n[tools]\naudit_log = '{audit.as_posix()}'\n"
            "[platforms.qq]\nproactive_monthly_quota = 300\n",
            encoding="utf-8",
        )
        con = sqlite3.connect(self.data / "lyrabot.db")
        con.executescript(SCHEMA)
        con.execute("INSERT INTO outbox (channel, payload, created_at) VALUES ('qq', '{}', ?)", (now,))
        con.execute("INSERT INTO kv VALUES ('learn_last', ?)", (json.dumps({"at": now, "text": "学习了 3 条新消息"}),))
        con.commit()
        con.close()
        self.patches = [
            mock.patch.object(wr, "read_journal", return_value=LOG),
            mock.patch.object(wr, "unit_status", return_value={"ActiveState": "active", "NRestarts": "0", "MemoryCurrent": "52428800"}),
        ]
        for p in self.patches:
            p.start()

    def tearDown(self):
        for p in self.patches:
            p.stop()
        self.tmp.cleanup()

    def run_report(self, *extra):
        with mock.patch("sys.stdout"):
            self.assertEqual(wr.main(["--config", str(self.cfg), "--out", str(self.out), *extra]), 0)
        return (self.out / "latest.md").read_text(encoding="utf-8") if (self.out / "latest.md").exists() else None

    def test_dry_run_writes_nothing(self):
        self.run_report("--dry-run")
        self.assertFalse(self.out.exists())

    def test_baseline_then_manual_change_is_reported_and_snapshotted(self):
        first = self.run_report()
        self.assertIn("首次运行", first)
        self.assertIn("额度用尽（套餐档位所致，只作记录）：4 次", first)
        self.assertIn("发件箱还有 1 条未送达", first)
        self.assertIn("| shell | 1 | 1 |", first)
        self.assertIn("后台任务结束 2 个", first)
        self.assertEqual(len(list((self.out / "memory-snapshots").iterdir())), 1, "首次运行存基线快照")

        # 手动改 user.md，同时有一次整理把 memory.md 改成了现在的内容
        (self.mem / "user.md").write_text("喜欢猫\n", encoding="utf-8")
        (self.mem / "memory.md").write_text("约好周日复盘\n§\n第七期已发布\n", encoding="utf-8")
        con = sqlite3.connect(self.data / "lyrabot.db")
        after = json.dumps({"memory": "约好周日复盘\n§\n第七期已发布", "user": "喜欢猫\n§\n住在杭州"})
        con.execute("INSERT INTO memory_revisions (summary, before, after, created_at) VALUES ('新增（约定）：第七期已发布', '{}', ?, ?)", (after, int(time.time() * 1000)))
        con.commit()
        con.close()
        state = json.loads((self.out / "state.json").read_text(encoding="utf-8"))
        state["last_run_ms"] -= 60_000  # 让这次整理落在“上次运行之后”
        (self.out / "state.json").write_text(json.dumps(state), encoding="utf-8")

        second = self.run_report()
        self.assertIn("| user.md | 3 / 2000 | 1 | 整理以外 |", second)
        self.assertIn("| memory.md | 15 / 2000 | 2 | 整理 |", second)
        self.assertIn("记忆有整理以外的改动：user.md", second)
        self.assertIn("本期记忆整理 1 次（新增 1）", second)
        snaps = sorted((self.out / "memory-snapshots").iterdir())
        self.assertEqual([p.name for p in snaps[-1].iterdir()], ["user.md"], "只为整理以外的改动存快照")
        self.assertEqual((snaps[-1] / "user.md").read_text(encoding="utf-8"), "喜欢猫\n")

    def test_retention_keeps_newest(self):
        d = self.out / "weekly"
        d.mkdir(parents=True)
        for i in range(wr.KEEP_REPORTS + 3):
            (d / f"2020-01-{i + 1:02d}.md").write_text("x", encoding="utf-8")
        self.run_report()
        names = sorted(p.name for p in d.iterdir())
        self.assertEqual(len(names), wr.KEEP_REPORTS)
        self.assertNotIn("2020-01-01.md", names)

    def test_report_renders_tool_failures_slow_calls_and_hints(self):
        logs = LOG + [
            '2026-12-15T05:18:34.843Z  INFO 工具调用较慢 tool="blog_sync" ms=392286',
            f'2026-12-15T05:19:00.000Z  INFO 工具调用较慢 tool="blog_sync" ms={"9" * 350}',
            '2026-12-15T05:19:10.000Z  INFO 工具调用较慢 tool="blog_sync" ms=²',
            '2026-12-15T09:55:05.684Z  WARN 工具调用失败 tool="grok_search" ms=120 error=timeout',
            '2026-12-15T09:56:05.684Z  WARN 工具调用失败 tool="grok_search" ms=130 error=timeout',
            '2026-12-15T09:57:05.684Z  WARN 工具调用失败 tool="grok_search" ms=140 error=timeout',
        ]
        with mock.patch.object(wr, "read_journal", return_value=logs):
            report = self.run_report()
        self.assertIn("已执行工具失败（内核日志）：grok_search 3 次", report)
        self.assertIn("成功慢调用（≥30s）：blog_sync 1 次（最长 392s）", report)
        self.assertIn("工具失败偏多：grok_search 3 次", report)


if __name__ == "__main__":
    unittest.main()
