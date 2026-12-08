"""“只发确认发布”的定位依据：`staged` 只列出仍在确认窗口内、编辑预览已就绪的计划。

运行：在 ops/douyin 目录下执行 `python -m unittest test_staged`。
"""

from __future__ import annotations

import asyncio
import tempfile
import time
import unittest
from pathlib import Path

from content import ContentManager, validate_request

TOKEN_A = "a" * 32
TOKEN_B = "b" * 32


def _manager(job_dir: Path) -> ContentManager:
    # 只测账本与暂存状态，不启动浏览器
    m = ContentManager.__new__(ContentManager)
    m.job_dir = job_dir
    m.jobs = {}
    m._staged = {}
    m._uploads = {}
    return m


def _stage(m: ContentManager, token: str, release: str, state: str = "editor_ready", seconds: float = 600) -> None:
    job_id = token[:1] * 32
    m.jobs[job_id] = {"job_id": job_id, "action": "stage", "token": token, "release_id": release, "state": state,
                      "phase": "完整物料待本人确认", "message": "", "updated_at": ""}
    m._staged[token] = {"deadline": time.monotonic() + seconds}


class StagedTest(unittest.TestCase):
    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory()
        self.m = _manager(Path(self._tmp.name))

    def tearDown(self) -> None:
        self._tmp.cleanup()

    def test_request_shape(self) -> None:
        self.assertEqual(validate_request({"action": "staged"})["action"], "staged")
        with self.assertRaises(ValueError):
            validate_request({"action": "staged", "token": TOKEN_A})

    def test_lists_only_ready_previews_in_window(self) -> None:
        self.assertEqual(self.m.staged_plans(), [])
        _stage(self.m, TOKEN_A, "ep07")
        self.assertEqual(self.m.staged_plans(), [{"plan_id": TOKEN_A, "release_id": "ep07"}])
        # 窗口已过的单个预览不算；对应任务失效，不再当成可发布
        _stage(self.m, TOKEN_B, "ep08", seconds=-1)
        self.assertEqual([p["plan_id"] for p in self.m.staged_plans()], [TOKEN_A])

    def test_expired_lease_invalidates_everything(self) -> None:
        _stage(self.m, TOKEN_A, "ep07", seconds=-1)
        self.assertEqual(self.m.staged_plans(), [])
        self.assertEqual(self.m._staged, {})
        self.assertEqual(next(iter(self.m.jobs.values()))["state"], "needs_attention")

    def test_staged_without_ready_job_is_skipped(self) -> None:
        _stage(self.m, TOKEN_A, "ep07", state="needs_attention")
        self.assertEqual(self.m.staged_plans(), [])

    def test_process_returns_staged_field(self) -> None:
        _stage(self.m, TOKEN_A, "ep07")
        out = asyncio.run(self.m.process({"action": "staged"}))
        self.assertTrue(out["ok"])
        self.assertEqual(out["staged"], [{"plan_id": TOKEN_A, "release_id": "ep07"}])


if __name__ == "__main__":
    unittest.main()
