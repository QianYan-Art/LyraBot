#!/usr/bin/env python3
"""LyraBot 运行周报：只读汇总近 N 天的运行、模型与额度、告警、工具调用、消息任务与记忆变化。

不调用模型、不写数据库与记忆；只写报告目录（周报、状态文件与记忆快照）。
管理方案（生成、存放、保留、查看、停用）见 docs/08-storage-operations.md 第 5 节。
用法：weekly_report.py [--config 配置] [--out 报告目录] [--days 天数] [--dry-run]
"""

from __future__ import annotations

import argparse
import collections
import datetime as dt
import hashlib
import json
import os
import re
import shutil
import sqlite3
import subprocess
import sys
import tomllib
from pathlib import Path

# 与 crates/lyrabot-core/src/memory_file.rs 的 MEMORY_FILE_LIMIT 一致
MEMORY_FILE_LIMIT = 2000
KEEP_REPORTS = 26  # 约半年
KEEP_SNAPSHOTS = 20
SLOW_TOOL_MS = 30_000
MAX_U64 = (1 << 64) - 1
UNITS = ("lyrabot", "lyrabot-douyin")

LINE_RE = re.compile(r"^(\S+)\s+(TRACE|DEBUG|INFO|WARN|ERROR)\s+(.*)$")
FIELD_RE = re.compile(r"(\w+)=(\S+)")
SEP_RE = re.compile(r"^[ \t]*§[ \t]*\r?$", re.M)


# ---------- 解析（纯函数，便于测试） ----------


def message_of(rest: str) -> str:
    """tracing 行的消息部分：字段（`key=value`）之前的文字。"""
    return re.split(r"\s+[a-z_]+=", rest, maxsplit=1)[0].strip()


def fixed_fields(rest: str) -> dict[str, str]:
    """提取固定结构化字段，截断 `error=` 后的自由文本并优先保留首个同名键，避免工具错误输出污染字段。"""
    head = re.split(r"\s+error=", rest, maxsplit=1)[0]
    fields: dict[str, str] = {}
    for k, v in FIELD_RE.findall(head):
        fields.setdefault(k, v.strip('"'))
    return fields


def safe_int(val: str | None) -> int | None:
    """只接受 ASCII 非负整数且不超过 u64 上限，避免 Unicode 数字或超长数字导致解析或渲染崩溃。"""
    if val is None or not val.isascii() or not val.isdigit() or len(val) > 20:
        return None
    n = int(val)
    return n if n <= MAX_U64 else None


def quota_source(msg: str) -> str:
    for key, name in (("主对话", "主对话"), ("保活", "缓存保活"), ("压缩", "会话压缩"), ("学习", "学习与整理"), ("整理", "学习与整理")):
        if key in msg:
            return name
    return "其他"


def parse_log(lines: list[str]) -> dict:
    """统计模型请求、保活、后台任务、定时触发、停机、额度用尽（只作记录）与告警/错误类型。

    额度用尽不论日志级别都单独计数、不算告警。后台任务的会话会被 GC 清掉，所以任务数以日志里的“后台任务结束”为准。
    """
    models: dict[str, list[int]] = collections.defaultdict(lambda: [0, 0, 0])
    keepalive = [0, 0, 0]
    quota: list[tuple[str, str]] = []
    warns: collections.Counter = collections.Counter()
    errors: collections.Counter = collections.Counter()
    tasks: collections.Counter = collections.Counter()
    events: collections.Counter = collections.Counter()
    tool_failures: collections.Counter = collections.Counter()
    tool_slow: dict[str, list[int]] = {}
    for line in lines:
        m = LINE_RE.match(line.strip())
        if not m:
            continue
        ts, level, rest = m.groups()
        msg = message_of(rest)
        fields = fixed_fields(rest)
        # 工具错误摘要可能原样引用日志里的 QuotaExhausted，不应误算为本轮模型额度用尽
        if msg != "工具调用失败" and ("QuotaExhausted" in rest or "额度用尽" in msg):
            quota.append((ts, quota_source(msg)))
            continue
        if msg == "后台任务结束":
            tasks[fields.get("status", "?")] += 1
        elif msg in ("定时任务触发", "收到停止信号，正在退出"):
            events[msg] += 1
        elif msg == "工具调用失败" and "tool" in fields:
            tool_failures[fields["tool"]] += 1
        elif msg == "工具调用较慢" and "tool" in fields:
            ms = safe_int(fields.get("ms"))
            if ms is not None and ms >= SLOW_TOOL_MS:
                row_s = tool_slow.setdefault(fields["tool"], [0, 0])
                row_s[0] += 1
                if ms > row_s[1]:
                    row_s[1] = ms
        if msg == "模型请求完成" and "model" in fields:
            row = models[fields["model"]]
        elif msg == "缓存保活完成":
            row = keepalive
        else:
            row = None
        if row is not None:
            row[0] += 1
            row[1] += safe_int(fields.get("prompt_tokens")) or 0
            row[2] += safe_int(fields.get("cached_tokens")) or 0
        if level == "WARN":
            warns[msg] += 1
        elif level == "ERROR":
            errors[msg] += 1
    return {
        "models": dict(models),
        "keepalive": keepalive,
        "quota": quota,
        "warns": warns,
        "errors": errors,
        "tasks": tasks,
        "events": events,
        "tool_failures": tool_failures,
        "tool_slow": tool_slow,
    }


def audit_failed(rec: dict) -> bool:
    return bool(rec.get("denied") or rec.get("timed_out") or rec.get("ok") is False or rec.get("exit") not in (0, None))


def parse_audit(lines: list[str], since_ms: int, until_ms: int) -> dict[str, list[int]]:
    """工具调用计数：{工具: [调用数, 失败数]}。失败指被拒、超时、`ok=false` 或非零退出码。"""
    out: dict[str, list[int]] = collections.defaultdict(lambda: [0, 0])
    for line in lines:
        try:
            rec = json.loads(line)
        except ValueError:
            continue
        ts = rec.get("ts")
        if not isinstance(ts, int) or not since_ms <= ts < until_ms:
            continue
        row = out[rec.get("tool", "?")]
        row[0] += 1
        row[1] += audit_failed(rec)
    return dict(out)


def memory_entries(text: str) -> int:
    return sum(1 for e in SEP_RE.split(text) if e.strip())


def sha(text: str) -> str:
    return hashlib.sha256(text.encode()).hexdigest()


def classify_memory_changes(prev: dict[str, str] | None, files: dict[str, str], revision_afters: list[dict]) -> dict[str, str]:
    """对比上次运行记下的哈希：{文件名: "整理" | "整理以外" | "新文件" | "已删除"}。

    某文件的当前内容等于本期某次记忆整理的结果时算“整理”，否则算“整理以外”（手动编辑、memory 工具或 /learn forget）。
    首次运行（prev 为 None）不报改动，只记基线。
    """
    if prev is None:
        return {}
    changes = {}
    for name, text in files.items():
        stem = name.removesuffix(".md")
        if name not in prev:
            changes[name] = "新文件"
        elif prev[name] != sha(text):
            by_learner = any(a.get(stem) is not None and a[stem].strip() == text.strip() for a in revision_afters)
            changes[name] = "整理" if by_learner else "整理以外"
    for name in prev.keys() - files.keys():
        changes[name] = "已删除"
    return changes


def pct(part: int, whole: int) -> str:
    return f"{part * 100 // whole}%" if whole else "—"


def local(ts: str) -> str:
    """tracing 的 UTC 时间戳转为本机时区的“月-日 时:分”。"""
    try:
        return dt.datetime.fromisoformat(ts.replace("Z", "+00:00")).astimezone().strftime("%m-%d %H:%M")
    except ValueError:
        return ts[:16]


# ---------- 读取（I/O） ----------


def load_config(path: Path) -> dict:
    raw = tomllib.loads(path.read_text(encoding="utf-8"))
    base = path.parent

    def resolve(p: str) -> Path:
        q = Path(p)
        return q if q.is_absolute() else base / q

    data_dir = resolve(raw.get("paths", {}).get("data_dir", "data"))
    persona = raw.get("persona", {})
    tools = raw.get("tools", {})
    audit = tools.get("audit_log") or tools.get("shell", {}).get("audit_log")
    qq = raw.get("platforms", {}).get("qq", {})
    return {
        "data_dir": data_dir,
        "memory_dir": resolve(persona["memory_dir"]) if persona.get("memory_dir") else data_dir / "memory",
        "audit_log": resolve(audit) if audit else None,
        "proactive_quota": qq.get("proactive_monthly_quota"),
    }


def read_journal(since: dt.datetime, until: dt.datetime) -> list[str]:
    out = subprocess.run(
        ["journalctl", "-u", "lyrabot", "-o", "cat", "--no-pager", "--since", f"@{int(since.timestamp())}", "--until", f"@{int(until.timestamp())}"],
        capture_output=True, text=True, timeout=120, check=True,
    )
    return out.stdout.splitlines()


def read_audit(path: Path) -> list[str]:
    lines: list[str] = []
    for p in (Path(f"{path}.1"), path):  # 轮转后的旧文件在前
        if p.exists():
            lines += p.read_text(encoding="utf-8", errors="replace").splitlines()
    return lines


def unit_status(unit: str) -> dict[str, str]:
    out = subprocess.run(
        ["systemctl", "show", unit, "-p", "ActiveState", "-p", "NRestarts", "-p", "ActiveEnterTimestamp", "-p", "MemoryCurrent"],
        capture_output=True, text=True, timeout=30, check=True,
    )
    return dict(line.split("=", 1) for line in out.stdout.splitlines() if "=" in line)


def read_db(db: Path, since_ms: int, rev_since_ms: int, now: dt.datetime) -> dict:
    con = sqlite3.connect(f"file:{db}?mode=ro", uri=True, timeout=10)
    try:
        q = lambda sql, *a: con.execute(sql, a).fetchall()  # noqa: E731
        revisions = q("SELECT id, summary, after, created_at FROM memory_revisions WHERE created_at >= ? ORDER BY id", rev_since_ms)
        last = q("SELECT value FROM kv WHERE key = 'learn_last'")
        return {
            "outbox": q("SELECT count(*) FROM outbox")[0][0],
            "proactive_used": (q("SELECT used FROM quota WHERE key = ?", f"qq_proactive:{now:%Y-%m}") or [(0,)])[0][0],
            "cron_enabled": q("SELECT count(*) FROM cron_jobs WHERE enabled")[0][0],
            "candidates": q("SELECT count(*) FROM memory_candidates")[0][0],
            "revisions": revisions,
            "learn_last": json.loads(last[0][0]) if last else None,
        }
    finally:
        con.close()


# ---------- 渲染 ----------


def render(r: dict) -> str:
    out = [f"# LyraBot 运行周报（{r['since']:%Y-%m-%d} 至 {r['until']:%Y-%m-%d}）", "", f"生成于 {r['until']:%Y-%m-%d %H:%M}，部署版本 `{r['version']}`。数字由脚本统计，不经模型。", ""]

    out += ["## 需要留意", ""]
    out += [f"- {h}" for h in r["hints"]] or ["- 无"]
    out.append("")

    out += ["## 1. 运行", ""]
    for unit, st in r["units"].items():
        if isinstance(st, str):
            out.append(f"- {unit}：读取失败（{st}）")
            continue
        mem = int(st.get("MemoryCurrent", "0")) // 2**20 if st.get("MemoryCurrent", "").isdigit() else None
        out.append(
            f"- {unit}：{st.get('ActiveState', '?')}，本次启动于 {st.get('ActiveEnterTimestamp', '?')}，"
            f"其间自动重启 {st.get('NRestarts', '?')} 次" + (f"，内存 {mem} MB" if mem is not None else "")
        )
    out.append("")

    log = r["log"]
    out += ["## 2. 模型与额度", ""]
    if isinstance(log, str):
        out += [f"日志读取失败：{log}", ""]
    else:
        out += ["| 模型 | 请求数 | 缓存命中 |", "|---|---|---|"]
        for model, (n, prompt, cached) in sorted(log["models"].items(), key=lambda kv: -kv[1][0]):
            out.append(f"| {model} | {n} | {pct(cached, prompt)} |")
        n, prompt, cached = log["keepalive"]
        out += ["", f"- 缓存保活：{n} 次，命中 {pct(cached, prompt)}"]
        quota = log["quota"]
        if quota:
            by = collections.Counter(src for _, src in quota)
            spread = "、".join(f"{k} {v}" for k, v in by.most_common())
            out.append(f"- 额度用尽（套餐档位所致，只作记录）：{len(quota)} 次（{spread}），{local(quota[0][0])} 至 {local(quota[-1][0])}")
        else:
            out.append("- 额度用尽：无")
    out.append("")

    out += ["## 3. 告警与错误（不含额度用尽）", ""]
    if not isinstance(log, str):
        total_w, total_e = sum(log["warns"].values()), sum(log["errors"].values())
        out.append(f"WARN {total_w} 条，ERROR {total_e} 条。")
        rows = [("ERROR", k, v) for k, v in log["errors"].most_common()] + [("WARN", k, v) for k, v in log["warns"].most_common()]
        if rows:
            out += ["", "| 级别 | 类型 | 次数 | 新出现 |", "|---|---|---|---|"]
            for level, k, v in rows[:12]:
                out.append(f"| {level} | {k[:60]} | {v} | {'是' if k in r['new_types'] else ''} |")
    out.append("")

    out += ["## 4. 工具调用", ""]
    audit = r["audit"]
    if isinstance(audit, str):
        out.append(audit)
    elif not audit:
        out.append("审计日志本期没有记录。")
    else:
        out += ["| 工具（审计日志） | 调用 | 失败 |", "|---|---|---|"]
        out += [f"| {t} | {n} | {f} |" for t, (n, f) in sorted(audit.items(), key=lambda kv: -kv[1][0])]
    if not isinstance(log, str):
        tf = log.get("tool_failures")
        ts = log.get("tool_slow")
        if tf or ts:
            out.append("")
        if tf:
            items = "、".join(f"{t} {n} 次" for t, n in tf.most_common())
            out.append(f"- 已执行工具失败（内核日志）：{items}")
        if ts:
            items = "、".join(f"{t} {n} 次（最长 {(ms + 500) // 1000}s）" for t, (n, ms) in sorted(ts.items(), key=lambda kv: (-kv[1][1], -kv[1][0])))
            out.append(f"- 成功慢调用（≥30s）：{items}")
    out.append("")

    db = r["db"]
    out += ["## 5. 消息与任务", ""]
    if isinstance(db, str):
        out.append(f"数据库读取失败：{db}")
    else:
        limit = r["proactive_quota"]
        out += [
            f"- QQ 主动消息本月已用 {db['proactive_used']}" + (f" / {limit}" if limit else ""),
            f"- 发件箱积压 {db['outbox']} 条，启用的定时任务 {db['cron_enabled']} 个",
        ]
    if not isinstance(log, str):
        tasks = "、".join(f"{k} {v}" for k, v in log["tasks"].most_common())
        out += [
            f"- 后台任务结束 {sum(log['tasks'].values())} 个" + (f"（{tasks}）" if tasks else ""),
            f"- 定时任务触发 {log['events']['定时任务触发']} 次；服务停止 {log['events']['收到停止信号，正在退出']} 次（含部署与手动重启）",
        ]
    out.append("")

    out += ["## 6. 记忆", ""]
    mem = r["memory"]
    if isinstance(mem, str):
        out.append(f"记忆文件读取失败：{mem}")
    else:
        out += ["| 文件 | 字数 / 上限 | 条数 | 本期改动 |", "|---|---|---|---|"]
        for name, text in sorted(mem.items()):
            out.append(f"| {name} | {len(text.strip())} / {MEMORY_FILE_LIMIT} | {memory_entries(text)} | {r['mem_changes'].get(name, '')} |")
        for name, kind in sorted(r["mem_changes"].items()):
            if kind == "已删除":
                out.append(f"| {name} | — | — | 已删除 |")
        if r["snapshot"]:
            out.append(f"\n整理以外的改动已存快照：`{r['snapshot']}`")
        if r["first_run"]:
            out.append("\n首次运行：" + ("试运行不记录基线。" if r["dry_run"] else "已记录记忆基线并存快照，下次起报告改动。"))
    if not isinstance(db, str):
        ops = collections.Counter()
        period = [rev for rev in db["revisions"] if rev[3] >= r["since_ms"]]
        for _, summary, _, _ in period:
            for line in (summary or "").splitlines():
                ops[line.strip()[:2]] += 1
        detail = "、".join(f"{k} {v}" for k, v in ops.items() if k in ("新增", "修改", "删除")) or "无改动"
        out.append(f"\n- 本期记忆整理 {len(period)} 次（{detail}），待整理候选 {db['candidates']} 条")
        if db["learn_last"]:
            at = dt.datetime.fromtimestamp(db["learn_last"]["at"] / 1000).strftime("%m-%d %H:%M")
            out.append(f"- 最近一次学习（{at}）：{db['learn_last']['text'].splitlines()[0][:80]}")
    out.append("")
    return "\n".join(out)


def hints(r: dict) -> list[str]:
    h = []
    for unit, st in r["units"].items():
        if isinstance(st, str) or st.get("ActiveState") != "active":
            h.append(f"{unit} 不在运行或状态读取失败")
        elif st.get("NRestarts", "0") not in ("0", ""):
            h.append(f"{unit} 本次启动后自动重启过 {st['NRestarts']} 次，查 journalctl 找原因")
    for name, label in (("log", "日志"), ("audit", "审计日志"), ("db", "数据库"), ("memory", "记忆文件")):
        if isinstance(r[name], str):
            h.append(f"{label}读取失败：{r[name]}")
    if r["new_types"]:
        h.append("新出现的告警/错误类型：" + "；".join(sorted(t[:40] for t in r["new_types"])))
    if not isinstance(r["log"], str) and r["log"]["errors"]:
        h.append(f"ERROR {sum(r['log']['errors'].values())} 条")
    if not isinstance(r["audit"], str):
        for tool, (n, f) in r["audit"].items():
            if n >= 5 and f * 5 > n:
                h.append(f"工具 {tool} 失败率偏高：{f}/{n}")
    if not isinstance(r["log"], str):
        frequent = [f"{t} {n} 次" for t, n in r["log"]["tool_failures"].most_common() if n >= 3]
        if frequent:
            h.append("工具失败偏多：" + "、".join(frequent))
    if not isinstance(r["db"], str) and r["db"]["outbox"]:
        h.append(f"发件箱还有 {r['db']['outbox']} 条未送达")
    if not isinstance(r["memory"], str):
        for name, text in r["memory"].items():
            if len(text.strip()) > MEMORY_FILE_LIMIT * 0.85:
                h.append(f"{name} 已用 {len(text.strip())}/{MEMORY_FILE_LIMIT} 字，接近上限，该整理了")
    others = [n for n, k in r["mem_changes"].items() if k == "整理以外"]
    if others:
        h.append(f"记忆有整理以外的改动：{'、'.join(sorted(others))}（快照已存，确认是本人或预期的写入）")
    return h


# ---------- 文件管理 ----------


def write_atomic(path: Path, text: str) -> None:
    tmp = path.with_name(path.name + ".tmp")
    tmp.write_text(text, encoding="utf-8")
    os.replace(tmp, path)


def prune(directory: Path, keep: int) -> None:
    """按名称（即日期）保留最新的 keep 项。"""
    if not directory.is_dir():
        return
    items = sorted(directory.iterdir(), key=lambda p: p.name)
    for p in items[:-keep] if keep else items:
        shutil.rmtree(p) if p.is_dir() else p.unlink()


def unique_dir(parent: Path, name: str) -> Path:
    """新建 parent/name；同名已存在（同一秒内重跑）时加序号，不与旧快照混在一起。"""
    parent.mkdir(parents=True, exist_ok=True)
    for i in range(1, 100):
        p = parent / (name if i == 1 else f"{name}-{i}")
        try:
            p.mkdir()
            return p
        except FileExistsError:
            continue
    raise FileExistsError(parent / name)


def capture(fn, *args):
    try:
        return fn(*args)
    except Exception as e:  # 单项读取失败写进报告，不影响其余部分
        return f"{type(e).__name__}: {e}"[:200]


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--config", type=Path, default=Path("/etc/lyrabot/lyrabot.toml"))
    ap.add_argument("--out", type=Path, default=Path("/var/lib/lyrabot/reports"))
    ap.add_argument("--days", type=int, default=7)
    ap.add_argument("--dry-run", action="store_true", help="只打印报告，不写报告、状态与快照")
    a = ap.parse_args(argv)

    cfg = load_config(a.config)
    until = dt.datetime.now().astimezone()
    since = until - dt.timedelta(days=a.days)
    since_ms, until_ms = int(since.timestamp() * 1000), int(until.timestamp() * 1000)
    state_path = a.out / "state.json"
    state = json.loads(state_path.read_text(encoding="utf-8")) if state_path.exists() else None

    version_file = Path("/opt/lyrabot/VERSION")
    r: dict = {"since": since, "until": until, "since_ms": since_ms, "proactive_quota": cfg["proactive_quota"], "dry_run": a.dry_run}
    r["version"] = version_file.read_text().strip() if version_file.exists() else "?"
    r["units"] = {u: capture(unit_status, u) for u in UNITS}
    r["log"] = capture(lambda: parse_log(read_journal(since, until)))
    r["audit"] = capture(lambda: parse_audit(read_audit(cfg["audit_log"]), since_ms, until_ms)) if cfg["audit_log"] else "未配置审计日志"
    # 修订从“本期开始”与“上次运行”中较早者读起：定时器漏跑一周时，判断记忆改动来源仍能看到其间的整理
    rev_since = min(since_ms, state["last_run_ms"]) if state else since_ms
    r["db"] = capture(read_db, cfg["data_dir"] / "lyrabot.db", since_ms, rev_since, until)
    r["memory"] = capture(lambda: {p.name: p.read_text(encoding="utf-8") for p in sorted(cfg["memory_dir"].glob("*.md"))})

    prev_types = set(state.get("types", [])) if state else None
    cur_types = set() if isinstance(r["log"], str) else set(r["log"]["warns"]) | set(r["log"]["errors"])
    r["new_types"] = cur_types - prev_types if prev_types is not None else set()

    files = r["memory"] if isinstance(r["memory"], dict) else {}
    # 修订表只存主对话角色的 user/memory 两个文件；取上次运行以来（首次取本期）的整理结果
    afters = []
    if isinstance(r["db"], dict):
        afters = [json.loads(after) for _, _, after, _ in r["db"]["revisions"]]
    r["mem_changes"] = classify_memory_changes(state.get("memory") if state else None, files, afters) if files else {}
    r["first_run"] = state is None and bool(files)
    to_snap = sorted(files) if r["first_run"] else sorted(n for n, k in r["mem_changes"].items() if k in ("整理以外", "新文件"))
    r["snapshot"] = None
    if to_snap and not a.dry_run:
        snap = unique_dir(a.out / "memory-snapshots", f"{until:%Y%m%d-%H%M%S}")
        for name in to_snap:
            (snap / name).write_text(files[name], encoding="utf-8")
        r["snapshot"] = str(snap)
    r["hints"] = hints(r)
    report = render(r)

    if a.dry_run:
        print(report)
        return 0
    (a.out / "weekly").mkdir(parents=True, exist_ok=True)
    write_atomic(a.out / "weekly" / f"{until:%Y-%m-%d}.md", report)
    write_atomic(a.out / "latest.md", report)
    new_state = {
        "last_run_ms": until_ms,
        # 读取失败时沿用上次的记录，避免下周把所有类型都当成新出现、或把所有记忆文件都当成改动
        "types": sorted(cur_types) if not isinstance(r["log"], str) else (state or {}).get("types", []),
        "memory": {n: sha(t) for n, t in files.items()} if files else (state or {}).get("memory", {}),
    }
    write_atomic(state_path, json.dumps(new_state, ensure_ascii=False, indent=1))
    prune(a.out / "weekly", KEEP_REPORTS)
    prune(a.out / "memory-snapshots", KEEP_SNAPSHOTS)
    print(f"周报已写入 {a.out / 'weekly' / f'{until:%Y-%m-%d}.md'}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
