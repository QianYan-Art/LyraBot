"""发布后保留策略的回归测试：归档清单、删除原片与该期封面，跨期引用时保留。

运行：在 ops/douyin 目录下执行 `python -m unittest test_retention`（需要 Pillow）。
"""

from __future__ import annotations

import hashlib
import json
import os
import shutil
import tempfile
import unittest
from pathlib import Path

from covers import CoverStore
from releases import ReleaseError, ReleaseStore


VIDEO = b"fake-mp4-bytes"
SHA = hashlib.sha256(VIDEO).hexdigest()


def _release(data: Path, release_id: str) -> None:
    package = data / "releases" / release_id
    package.mkdir(parents=True, mode=0o700)
    (package / "video.mp4").write_bytes(VIDEO)
    manifest = {
        "schema_version": 1, "release_id": release_id, "title": "测试", "description": "", "ai_generated": True,
        "video_sha256": SHA, "video_bytes": len(VIDEO), "duration": 1.0, "width": 1920, "height": 1080,
        "fps": 30.0, "created_at": "2026-12-01T00:00:00Z",
    }
    (package / "manifest.json").write_text(json.dumps(manifest), encoding="utf-8")


def _cover(data: Path, release_id: str, kind: str, cover_id: str, references: dict | None = None) -> None:
    directory = data / "covers" / release_id / kind / cover_id
    for path in (directory.parent.parent, directory.parent, directory):
        path.mkdir(mode=0o700, exist_ok=True)
    body = {"release_id": release_id}
    if references is not None:
        body["references"] = references
    (directory / "cover.json").write_text(json.dumps(body), encoding="utf-8")


class RetentionTest(unittest.TestCase):
    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory()
        self.data = Path(self._tmp.name)
        self.store = ReleaseStore(self.data)
        self.covers = CoverStore(self.data, self.store)
        (self.data / "covers").mkdir(mode=0o700)

    def tearDown(self) -> None:
        self._tmp.cleanup()

    def test_archive_moves_manifest_and_deletes_video(self) -> None:
        _release(self.data, "ep09")
        self.store.archive_published("ep09", SHA)
        self.assertFalse((self.data / "releases" / "ep09").exists())
        record = self.data / "published-records" / "ep09"
        self.assertEqual({p.name for p in record.iterdir()}, {"manifest.json"})
        # 归档后仍能作为发布清单读出，封面图库依赖它
        self.assertEqual(self.store.load_metadata("ep09")["release_id"], "ep09")

    def test_archive_refuses_mismatched_hash_or_existing_record(self) -> None:
        _release(self.data, "ep09")
        with self.assertRaises(ReleaseError):
            self.store.archive_published("ep09", "0" * 64)
        self.assertTrue((self.data / "releases" / "ep09" / "video.mp4").exists(), "哈希不一致时不能删原片")
        (self.data / "published-records" / "ep09").mkdir(parents=True)
        with self.assertRaises(ReleaseError):
            self.store.archive_published("ep09", SHA)
        self.assertTrue((self.data / "releases" / "ep09" / "video.mp4").exists(), "已有清单时不覆盖也不删原片")

    def test_covers_kept_while_another_release_pairs_them(self) -> None:
        _cover(self.data, "ep09", "saved", "a")
        _cover(self.data, "ep10", "pairs", "p", {"release_id": "ep09", "landscape_cover_id": "a", "portrait_cover_id": "a"})
        self.assertEqual(self.covers.remove_release("ep09"), ["ep10"])
        self.assertTrue((self.data / "covers" / "ep09").exists(), "被跨期配对引用时整期保留")
        shutil.rmtree(self.data / "covers" / "ep10")
        self.assertEqual(self.covers.remove_release("ep09"), [])
        self.assertFalse((self.data / "covers" / "ep09").exists())
        self.assertEqual(self.covers.remove_release("ep09"), [], "已删除时重复调用不报错")

    def test_unreadable_pair_manifest_counts_as_reference(self) -> None:
        _cover(self.data, "ep09", "saved", "a")
        broken = self.data / "covers" / "ep10" / "pairs" / "p"
        for path in (broken.parent.parent, broken.parent, broken):
            path.mkdir(mode=0o700)
        (broken / "cover.json").write_text("{", encoding="utf-8")
        self.assertEqual(self.covers.remove_release("ep09"), ["ep10"])


if __name__ == "__main__":
    unittest.main()
