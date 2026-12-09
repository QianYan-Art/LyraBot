//! 学习与记忆（docs/04-persona-memory.md 第 3 节）：后台一次调用同时学习说法与记忆候选，空闲时把候选整理进
//! `user.md` / `memory.md`（整理前后全文存为修订，可撤销），以及 `/learn` 命令。
//! 学习与整理只在主对话角色空闲时进行，不占聊天路径；记忆快照按会话冻结，改动在新会话生效。

use super::*;
use lyrabot_command::LearnScope;
use lyrabot_core::memory_file::read_memory_file;
use lyrabot_persona::consolidate::{self, Candidate, TARGETS};
use std::collections::BTreeMap;

/// 记忆候选攒到这个数量，或最早的候选超过一天时整理。
const CONSOLIDATE_AT: usize = 5;
const CONSOLIDATE_AFTER_MS: i64 = 86_400_000;
/// 后台学习遇到额度用尽后暂停这么久再试：否则每分钟重试一次，额度窗口内日志被同一条失败刷满。
const QUOTA_PAUSE: Duration = Duration::from_secs(30 * 60);
/// 同一批对话的学习输出连续解析失败达到该次数后跳过这批（只推进进度，不衰减说法库）。
const MAX_PARSE_FAILURES: u32 = 3;
/// 最近一次学习/整理的结果（时间与说明），在 `/learn` 总览中展示。
const KV_LEARN_LAST: &str = "learn_last";
/// 已完整写入记忆文件的最大修订号。启动补写只针对比它新的修订：只比文件内容的话，
/// 人工把文件改回整理前的样子会被误判成“写到一半”，重启后又被覆盖（2026-12-08 线上发生过）。
const KV_REV_APPLIED: &str = "learn:rev_applied";

/// 启动时是否要对最近一次修订做补写检查：只有它比“已写完”的记录更新时才需要。
/// 没有记录（本机制上线前的修订）一律视为已写完，不再按内容猜测。
fn needs_repair_check(rev_id: i64, applied: Option<i64>) -> bool {
    applied.is_some_and(|a| rev_id > a)
}

pub(super) fn kv_learn_fail(session: SessionId) -> String {
    format!("learn_fail:{session}")
}

fn now_ms() -> i64 {
    jiff::Timestamp::now().as_millisecond()
}

fn when(ms: i64) -> String {
    let tz = jiff::tz::TimeZone::get("Asia/Shanghai").unwrap_or(jiff::tz::TimeZone::fixed(jiff::tz::offset(8)));
    jiff::Timestamp::from_millisecond(ms).map(|t| t.to_zoned(tz).strftime("%m-%d %H:%M").to_string()).unwrap_or_default()
}

/// 变更说明的计数摘要，例如“新增 2 条、修改 1 条”；因字数上限没能写入的单独说明，不被“没有改动”吞掉。
fn tally(changes: &[String]) -> String {
    let n = |p: &str| changes.iter().filter(|c| c.starts_with(p)).count();
    let parts: Vec<String> =
        [("新增", n("新增")), ("修改", n("修改")), ("删除", n("删除"))].into_iter().filter(|(_, k)| *k > 0).map(|(l, k)| format!("{l} {k} 条")).collect();
    let mut s = if parts.is_empty() { "没有改动".to_owned() } else { parts.join("、") };
    // 单条超长（模型写得太长，原句保留）与整份文件快满是两回事，处理办法不同，分开说明
    let too_long = changes.iter().filter(|c| c.contains(consolidate::TOO_LONG)).count();
    let file_full = changes.iter().filter(|c| (c.starts_with("未新增") && !c.contains(consolidate::TOO_LONG)) || c.contains("保持原样")).count();
    if too_long > 0 {
        s.push_str(&format!("；{too_long} 项因单条超过 {} 字没有写入（原句保留）", consolidate::ENTRY_CHARS));
    }
    if file_full > 0 {
        s.push_str(&format!("；{file_full} 项因记忆文件接近字数上限没有写入，可用 /learn list 记忆 查看后删掉旧条目"));
    }
    s
}

impl Runtime {
    fn memory_path(&self, name: &str) -> PathBuf {
        self.cfg.get().persona.memory_dir.join(format!("{name}.md"))
    }

    /// 读取全部记忆文件；不存在的文件视为空，其他读取错误直接返回，不会被当成空文件再覆盖。
    fn read_memory(&self) -> Result<BTreeMap<String, Vec<String>>> {
        TARGETS
            .iter()
            .map(|(name, _)| {
                let path = self.memory_path(name);
                let text = read_memory_file(&path).with_context(|| format!("读取记忆文件 {}", path.display()))?;
                Ok((name.to_string(), consolidate::entries(&text)))
            })
            .collect()
    }

    /// 原子写入记忆文件（先写临时文件再改名），进程在任何时刻退出都不会留下半个文件。
    fn write_memory(&self, name: &str, list: &[String]) -> Result<()> {
        let path = self.memory_path(name);
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = path.with_extension("md.tmp");
        std::fs::write(&tmp, consolidate::render(list))?;
        std::fs::rename(&tmp, &path)?;
        Ok(())
    }

    /// 启动时调用：最近一次修订比“已写完”的记录新时，检查并补写；之后把它记为已写完。返回补写的修订号。
    pub(super) async fn repair_interrupted_consolidation(&self) -> Result<Option<i64>> {
        let Some(rev) = self.store.last_memory_revision().await? else { return Ok(None) };
        let applied = self.store.kv_get(KV_REV_APPLIED).await?.and_then(|s| s.parse().ok());
        let repaired = needs_repair_check(rev.id, applied) && self.finish_interrupted_consolidation(&rev)?;
        self.store.kv_set(KV_REV_APPLIED, &rev.id.to_string()).await?;
        Ok(repaired.then_some(rev.id))
    }

    /// 上次整理在写文件途中退出时（修订已记下，文件停在整理前或只写了一半），把整理结果补写完整。
    /// 只在每个文件都等于整理前或整理后时才动手；文件被手动改过则不碰。返回是否补写。
    fn finish_interrupted_consolidation(&self, rev: &lyrabot_store::MemoryRevision) -> Result<bool> {
        let before: BTreeMap<String, String> = serde_json::from_str(&rev.before)?;
        let after: BTreeMap<String, String> = serde_json::from_str(&rev.after)?;
        let current = self.read_memory()?;
        let mut incomplete = false;
        for (name, list) in &current {
            let is = |m: &BTreeMap<String, String>| m.get(name).map(|t| consolidate::entries(t)).unwrap_or_default() == *list;
            match (is(&after), is(&before)) {
                (true, _) => {}
                (false, true) => incomplete = true,
                (false, false) => return Ok(false),
            }
        }
        if incomplete {
            for (name, text) in &after {
                self.write_memory(name, &consolidate::entries(text))?;
            }
        }
        Ok(incomplete)
    }

    pub(super) async fn learning_enabled(&self) -> Result<bool> {
        Ok(self.cfg.get().persona.learner.enabled && self.store.kv_get(KV_LEARN_ENABLED).await?.as_deref() != Some("off"))
    }

    /// 后台学习循环：每分钟检查一次是否达到触发条件。
    pub(super) fn spawn_learner(self: Arc<Self>) {
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(60));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tick.tick().await;
                self.learner_tick().await;
            }
        });
    }

    /// 后台学习的一次检查。额度用尽时只作记录并暂停 `QUOTA_PAUSE`，期间不再请求模型。
    async fn learner_tick(&self) {
        if self.learn_paused() {
            return;
        }
        match self.learn_once(false).await {
            Ok(Some(msg)) => tracing::info!(%msg, "学习完成"),
            Ok(None) => {}
            Err(e) if self.learn_paused() => tracing::info!(error = %e, "学习遇到额度用尽，暂停 30 分钟后再试"),
            Err(e) => tracing::warn!(error = %e, "学习失败"),
        }
    }

    fn learn_paused(&self) -> bool {
        self.learn_paused_until.lock().expect("learn_paused_until 锁中毒").is_some_and(|t| Instant::now() < t)
    }

    /// 学习或整理的模型请求遇到额度用尽时，暂停后台学习（手动 `/learn now` 不受影响）。
    fn pause_learning_on_quota(&self, e: &anyhow::Error) {
        if quota_exhausted(e) {
            *self.learn_paused_until.lock().expect("learn_paused_until 锁中毒") = Some(Instant::now() + QUOTA_PAUSE);
        }
    }

    /// 执行一次学习与整理。`force` 时忽略开关、阈值与空闲要求（/learn now）。未执行返回 `None`。
    pub(super) async fn learn_once(&self, force: bool) -> Result<Option<String>> {
        if !force && !self.learning_enabled().await? {
            return Ok(None);
        }
        let (session, phase, idle) = {
            let st = self.state();
            (st.session, st.phase, st.last_activity.map(|t| t.elapsed()))
        };
        // 只在空闲时进行，不与回复抢占
        if !force && phase != Phase::Idle {
            return Ok(None);
        }
        if self.learning.swap(true, Ordering::AcqRel) {
            return Ok(force.then(|| card::warn("后台正在学习中，请稍后再试")));
        }
        let result = self.learn_and_consolidate(session, idle, force).await;
        self.learning.store(false, Ordering::Release);
        // 记下结果供 /learn 总览查看（后台学习的结果原本只进日志）
        let last = match &result {
            Ok(Some(m)) => Some(m.clone()),
            Ok(None) => None,
            Err(e) => Some(format!("失败：{e:#}")),
        };
        if let Some(text) = last {
            let v = serde_json::json!({"at": now_ms(), "text": text}).to_string();
            if let Err(e) = self.store.kv_set(KV_LEARN_LAST, &v).await {
                tracing::warn!(error = %e, "记录学习结果失败");
            }
        }
        result
    }

    async fn learn_and_consolidate(&self, session: SessionId, idle: Option<Duration>, force: bool) -> Result<Option<String>> {
        let lc = self.cfg.get().persona.learner.clone();
        let mut done = Vec::new();
        let mut errors = Vec::new();
        let ckpt: i64 = self.store.kv_get(&kv_learn_ckpt(session)).await?.and_then(|v| v.parse().ok()).unwrap_or(0);
        let count = self.store.count_user_messages_since(session, ckpt).await?;
        let idle_ok = idle.is_some_and(|d| d >= Duration::from_secs(lc.idle_minutes * 60)) && count >= i64::from(lc.min_messages);
        // 学习与整理互不阻断：学习失败时已攒下的记忆候选照常整理
        if count > 0 && (force || count >= i64::from(lc.batch_messages) || idle_ok) {
            match self.learn_batch(session, ckpt, &lc).await {
                Ok(m) => done.push(m),
                Err(e) => {
                    self.pause_learning_on_quota(&e);
                    errors.push(format!("学习失败：{e:#}"));
                }
            }
        }
        match self.consolidate_memory(force, &lc).await {
            Ok(Some(m)) => done.push(m),
            Ok(None) => {}
            Err(e) => {
                self.pause_learning_on_quota(&e);
                errors.push(format!("记忆整理失败：{e:#}"));
            }
        }
        if done.is_empty() && !errors.is_empty() {
            anyhow::bail!(errors.join("；"));
        }
        done.extend(errors.into_iter().map(|e| format!("⚠️ {e}")));
        Ok((!done.is_empty()).then(|| done.join("\n")))
    }

    async fn learn_batch(&self, session: SessionId, ckpt: i64, lc: &lyrabot_config::LearnerSettings) -> Result<String> {
        let c = self.cfg.get();
        // 上次解析失败时固定下来的批次上界与失败次数（"上界:次数"）：重试只学这一批，新消息留到之后
        let fail_key = kv_learn_fail(session);
        let failed: Option<(i64, u32)> = self.store.kv_get(&fail_key).await?.and_then(|v| {
            let (upper, n) = v.split_once(':')?;
            Some((upper.parse().ok()?, n.parse().ok()?))
        });
        let entries = self.store.messages_between(session, ckpt, failed.map(|(upper, _)| upper), 200).await?;
        let last = entries.last().map(|e| e.id).unwrap_or(ckpt);
        let kit = self.kit();
        // 每条消息带上发送日期，供学习器给关系里的重要时刻写日期
        let msgs: Vec<(String, Message)> = entries
            .into_iter()
            .filter_map(|e| Some((kit.persona.date_label(e.created_at), serde_json::from_value(e.payload).ok()?)))
            .collect();
        let text = learner::transcript(&msgs, kit.persona.user_name(), kit.persona.name());
        let pcfg = c.provider(&c.persona.provider).context("persona provider 未配置")?;
        let provider = lyrabot_llm::build(pcfg)?;
        let Some(learned) = learner::learn(provider.as_ref(), &lc.model, lc.effort, &kit.persona, &text, CancellationToken::new()).await? else {
            // 解析失败不等于“没学到东西”：不衰减说法库、不推进进度；同一批连续失败若干次才跳过这批
            let failures = failed.filter(|(upper, _)| *upper == last).map_or(0, |(_, n)| n) + 1;
            if failures < MAX_PARSE_FAILURES {
                self.store.kv_set_for_session(session, &fail_key, &format!("{last}:{failures}")).await?;
                return Ok(format!("学习输出无法解析（第 {failures} 次），这 {} 条消息保留到下次再学", msgs.len()));
            }
            self.store.kv_set_for_session(session, &fail_key, "").await?;
            self.store.kv_set_for_session(session, &kv_learn_ckpt(session), &last.to_string()).await?;
            return Ok(format!("学习输出连续 {failures} 次无法解析，跳过这 {} 条消息（说法库未衰减）", msgs.len()));
        };
        if failed.is_some() {
            self.store.kv_set_for_session(session, &fail_key, "").await?;
        }
        let n = learned.expressions.len();
        let (added, reinforced, removed) = self.store.learn_expressions(learned.expressions, lc.max_items).await?;
        let notes = learned.memories.into_iter().map(|m| (m.target, m.text, m.basis)).collect();
        let queued = self.store.add_memory_candidates(notes).await?;
        // 会话在学习期间被清理时不写回它的进度键
        self.store.kv_set_for_session(session, &kv_learn_ckpt(session), &last.to_string()).await?;
        self.rebuild_index().await?;
        Ok(format!(
            "学习了 {} 条新消息：说法提取 {n} 条（新增 {added}，强化 {reinforced}，淘汰 {removed}），记忆候选 {queued} 条",
            msgs.len()
        ))
    }

    /// 整理记忆候选：攒够或放久了才整理，`force` 时只要有候选就整理。模型失败时候选保留。
    ///
    /// 等待模型期间不持锁：先读快照，模型返回后在锁内重读，文件已被改动（memory 工具、/learn forget）就放弃本轮、候选保留；
    /// 未改动则先写修订再写文件，写文件失败时撤销修订并放回候选。
    async fn consolidate_memory(&self, force: bool, lc: &lyrabot_config::LearnerSettings) -> Result<Option<String>> {
        let cands = self.store.memory_candidates().await?;
        let Some(oldest) = cands.first().map(|c| c.created_at) else { return Ok(None) };
        if !force && cands.len() < CONSOLIDATE_AT && now_ms() - oldest < CONSOLIDATE_AFTER_MS {
            return Ok(None);
        }
        let c = self.cfg.get();
        let before = {
            let _g = self.memory_lock.lock().await;
            self.read_memory()?
        };
        let originals: Vec<(String, String, String)> = cands.iter().map(|c| (c.target.clone(), c.text.clone(), c.basis.clone())).collect();
        let pcfg = c.provider(&c.persona.provider).context("persona provider 未配置")?;
        let provider = lyrabot_llm::build(pcfg)?;
        let n = cands.len();
        let cands = cands.into_iter().map(|c| Candidate { id: c.id, target: c.target, text: c.text, basis: c.basis }).collect();
        let kit = self.kit();
        let out = consolidate::consolidate(provider.as_ref(), &lc.model, lc.effort, &kit.persona, &before, cands, CancellationToken::new()).await?;
        if out.files == before {
            // 文件没变也保留说明：可能是候选因字数上限没能写入，而不是“没有需要改动的”
            self.store.drop_memory_candidates(out.processed).await?;
            return Ok(Some(format!("整理了 {n} 条记忆候选：{}", tally(&out.changes))));
        }
        let _g = self.memory_lock.lock().await;
        if self.read_memory()? != before {
            return Ok(Some("整理期间记忆被修改过，本轮放弃，候选保留到下次".into()));
        }
        let render = |m: &BTreeMap<String, Vec<String>>| {
            serde_json::to_string(&m.iter().map(|(k, v)| (k.clone(), consolidate::render(v))).collect::<BTreeMap<_, _>>())
        };
        // 先记修订（含整理前全文）再写文件：任何时刻退出都不会丢掉撤销所需的原文
        let summary = out.changes.join("\n");
        let rev = self.store.commit_consolidation(out.processed, summary, render(&before)?, render(&out.files)?).await?;
        for (name, list) in &out.files {
            if before.get(name) == Some(list) {
                continue;
            }
            if let Err(e) = self.write_memory(name, list) {
                // 恢复已写的文件、撤销修订、放回候选，保持“修订 = 实际改动”
                for (n2, l2) in &before {
                    let _ = self.write_memory(n2, l2);
                }
                self.store.delete_memory_revision(rev).await?;
                self.store.add_memory_candidates(originals).await?;
                return Err(e.context("写入记忆文件失败，已恢复原状"));
            }
        }
        self.store.kv_set(KV_REV_APPLIED, &rev.to_string()).await?;
        Ok(Some(format!("整理了 {n} 条记忆候选：{}", tally(&out.changes))))
    }

    pub(super) async fn rebuild_index(&self) -> Result<()> {
        let index = Arc::new(Index::build(self.store.expressions().await?));
        *self.index.lock().expect("index 锁中毒") = index;
        Ok(())
    }

    pub(super) async fn learn_command(&self, cmd: LearnCmd) -> Result<String> {
        Ok(match cmd {
            LearnCmd::Overview => self.learn_overview().await?,
            LearnCmd::List(LearnScope::Expressions) => {
                let all = self.store.expressions().await?;
                if all.is_empty() {
                    "💬 还没有学到任何说法".into()
                } else {
                    let mut c = Card::new("💬", "学到的说法");
                    c.line(format!("共 {} 条，按权重显示前 20 条", all.len()));
                    for e in all.iter().take(20) {
                        let kind = if e.kind == "habit" { "习惯" } else { "黑话" };
                        c.section(format!("#{} {}", e.id, e.text)).line(format!("{kind}｜{}", e.meaning.as_deref().unwrap_or("-")));
                    }
                    c.hint("删除：/learn forget 编号").build()
                }
            }
            LearnCmd::List(LearnScope::Memory) => {
                let files = self.read_memory()?;
                let uname = self.kit().persona.user_name().to_owned();
                let mut c = Card::new("📝", "长期记忆");
                for (name, prefix) in TARGETS {
                    c.section(consolidate::target_label(name, &uname));
                    let list = &files[name];
                    if list.is_empty() {
                        c.line("（空）");
                    }
                    for (i, e) in list.iter().enumerate() {
                        c.item(format!("{prefix}{} {e}", i + 1));
                    }
                }
                c.hint("删除：/learn forget u3 或 m2").hint("改动在新会话或 /compact 后生效").build()
            }
            LearnCmd::Forget(id) => self.forget(&id).await?,
            LearnCmd::On => {
                self.store.kv_set(KV_LEARN_ENABLED, "on").await?;
                if self.cfg.get().persona.learner.enabled {
                    card::ok("自动学习已开启（说法与记忆）")
                } else {
                    card::warn("已记录开启，但配置 persona.learner.enabled=false，仍不会自动学习")
                }
            }
            LearnCmd::Off => {
                self.store.kv_set(KV_LEARN_ENABLED, "off").await?;
                Card::new("✅", "自动学习已暂停")
                    .item("不再自动学习说法与整理记忆")
                    .item("已有的说法与记忆不受影响")
                    .hint("恢复开启：/learn on")
                    .build()
            }
            LearnCmd::Now => match self.learn_once(true).await? {
                None => "💤 没有新的消息可学习，也没有待整理的记忆".into(),
                Some(msg) if msg.starts_with("⚠️") => msg,
                Some(msg) => {
                    let mut c = Card::new("✅", "学习与整理完成");
                    for line in msg.lines() {
                        c.item(line);
                    }
                    c.build()
                }
            },
            LearnCmd::Undo => self.undo_consolidation().await?,
        })
    }

    async fn learn_overview(&self) -> Result<String> {
        let on = if self.learning_enabled().await? { "开启" } else { "暂停" };
        let exprs = self.store.expressions().await?.len();
        let files = self.read_memory()?;
        let size = |name: &str| files[name].iter().map(|e| e.chars().count()).sum::<usize>();
        let pending = self.store.memory_candidates().await?.len();
        let mut c = Card::new("🌱", "学习与记忆");
        c.line(format!("自动学习：{on}")).section("现有").item(format!("说法 {exprs} 条"));
        let uname = self.kit().persona.user_name().to_owned();
        for (name, _) in TARGETS {
            let label = consolidate::target_label(name, &uname);
            let used = size(name);
            let near = used * 10 >= lyrabot_persona::MEMORY_FILE_LIMIT * 9;
            c.item(format!("{label} {} 条（{used}/{} 字）{}", files[name].len(), lyrabot_persona::MEMORY_FILE_LIMIT, if near { " ⚠️ 快满了，新记忆可能写不进去" } else { "" }));
        }
        c.item(format!("待整理的记忆候选 {pending} 条"));
        // 最近一次后台学习或整理的结果（含文件未变、解析失败等不产生修订的情况）
        if let Some(last) = self.store.kv_get(KV_LEARN_LAST).await?.and_then(|v| serde_json::from_str::<serde_json::Value>(&v).ok()) {
            c.section(format!("最近一次学习｜{}", when(last["at"].as_i64().unwrap_or(0))));
            for line in last["text"].as_str().unwrap_or_default().lines().take(4) {
                c.line(line);
            }
        }
        match self.store.last_memory_revision().await? {
            Some(r) => {
                let changes: Vec<String> = r.summary.lines().map(str::to_owned).collect();
                c.section(format!("最近一次整理｜{}", when(r.created_at))).line(tally(&changes));
                for line in changes.iter().take(5) {
                    c.item(line);
                }
                if changes.len() > 5 {
                    c.line(format!("…另有 {} 项", changes.len() - 5));
                }
            }
            None => {
                c.section("最近一次整理").line("还没有整理过");
            }
        }
        c.hint("看说法：/learn list 说法").hint("看记忆：/learn list 记忆").hint("撤销最近一次整理：/learn undo");
        Ok(c.build())
    }

    async fn forget(&self, id: &str) -> Result<String> {
        if let Ok(n) = id.parse::<i64>() {
            return Ok(if self.store.forget_expression(n).await? {
                self.rebuild_index().await?;
                card::ok(format!("已删除说法 #{n}"))
            } else {
                card::warn(format!("没有说法 #{n}"))
            });
        }
        let (prefix, idx) = id.split_at(1);
        let Some((name, _)) = TARGETS.iter().find(|(_, p)| p.to_string() == prefix) else { return Ok(card::warn(format!("没有 {id}"))) };
        let Some(i) = idx.parse::<usize>().ok().and_then(|n| n.checked_sub(1)) else { return Ok(card::warn(format!("没有 {id}"))) };
        let _g = self.memory_lock.lock().await;
        let mut list = self.read_memory()?.remove(*name).unwrap_or_default();
        if i >= list.len() {
            let label = consolidate::target_label(name, self.kit().persona.user_name());
            return Ok(card::warn(format!("「{label}」里没有 {id}，发 /learn list 记忆 查看编号")));
        }
        let old = list.remove(i);
        self.write_memory(name, &list)?;
        Ok(Card::new("✅", &format!("已删除记忆 {id}"))
            .item(old)
            .hint("改动在新会话或 /compact 后生效")
            .build())
    }

    /// 撤销最近一次整理：只有记忆文件仍是那次整理的结果时才恢复，避免覆盖之后的手动修改。
    async fn undo_consolidation(&self) -> Result<String> {
        let _g = self.memory_lock.lock().await;
        let Some(rev) = self.store.last_memory_revision().await? else { return Ok("💤 没有可撤销的整理".into()) };
        let before: BTreeMap<String, String> = serde_json::from_str(&rev.before)?;
        let after: BTreeMap<String, String> = serde_json::from_str(&rev.after)?;
        for (name, text) in &after {
            let current = read_memory_file(&self.memory_path(name))?;
            if consolidate::entries(&current) != consolidate::entries(text) {
                return Ok(card::warn("记忆在那次整理之后又被改过，为免覆盖新的改动，没有撤销；可用 /learn list 记忆 查看后按编号删除"));
            }
        }
        for (name, text) in &before {
            self.write_memory(name, &consolidate::entries(text))?;
        }
        self.store.delete_memory_revision(rev.id).await?;
        // 修订号可能被下一次整理复用：把“已写完”退回到剩下的最新修订，复用的号仍会被检查
        let left = self.store.last_memory_revision().await?.map_or(0, |r| r.id);
        self.store.kv_set(KV_REV_APPLIED, &left.to_string()).await?;
        let changes: Vec<String> = rev.summary.lines().map(str::to_owned).collect();
        Ok(Card::new("✅", &format!("已撤销 {} 的整理", when(rev.created_at)))
            .item(tally(&changes))
            .hint("改动在新会话或 /compact 后生效")
            .build())
    }
}

#[cfg(test)]
mod tests {
    use super::{CONSOLIDATE_AT, KV_REV_APPLIED, consolidate, needs_repair_check, tally};
    use std::time::Instant;
    use crate::runtime::test_support::{FakeLlm, test_runtime};
    use lyrabot_command::LearnCmd;

    #[test]
    fn startup_repair_only_checks_revisions_newer_than_applied() {
        // 已写完的修订（含人工把文件改回旧样子之后重启）不再补写
        assert!(!needs_repair_check(4, Some(4)));
        assert!(!needs_repair_check(3, Some(4)), "撤销后剩下的旧修订");
        // 写文件途中退出：修订已记下但没记为写完
        assert!(needs_repair_check(5, Some(4)));
        // 上线前的修订没有记录：不按内容猜测
        assert!(!needs_repair_check(4, None));
    }

    #[test]
    fn tally_counts_change_kinds() {
        let changes = vec!["新增（关于用户）：甲".to_owned(), "修改 u1：乙 → 丙".to_owned(), "新增（约定、没做完的事与重要时刻）：丁".to_owned(), "未新增（user 已接近上限）：戊".to_owned()];
        assert_eq!(tally(&changes), "新增 2 条、修改 1 条；1 项因记忆文件接近字数上限没有写入，可用 /learn list 记忆 查看后删掉旧条目");
        assert_eq!(tally(&[]), "没有改动");
        // 只有超限项、文件没有变化时也要说明，不能显示成“没有改动”了事
        let only = vec!["记忆 整理后会超过 2000 字，本次保持原样".to_owned()];
        assert!(tally(&only).starts_with("没有改动；1 项因记忆文件接近字数上限"), "{}", tally(&only));
        // 单条超长被放弃：与“文件快满”分开说明，且不计入修改
        // 用 apply 产生的真实说明，避免测试与实际文案脱节
        let files = std::collections::BTreeMap::from([("user".to_owned(), vec!["丙".to_owned()]), ("memory".to_owned(), vec!["甲".to_owned()])]);
        let ops = vec![
            consolidate::Op::Update { id: "m1".into(), text: "长".repeat(consolidate::ENTRY_CHARS + 1) },
            consolidate::Op::Add { target: "memory".into(), text: "长".repeat(consolidate::ENTRY_CHARS + 1) },
            consolidate::Op::Update { id: "u1".into(), text: "丁".into() },
        ];
        let (_, rejected) = consolidate::apply(&files, ops, "用户");
        assert_eq!(tally(&rejected), "修改 1 条；2 项因单条超过 80 字没有写入（原句保留）");
    }

    /// 整理、重启补写与撤销走真实的运行时、数据库与记忆文件，只把模型换成本地假服务。
    #[tokio::test]
    async fn consolidation_writes_marks_and_survives_restart_and_undo() {
        let llm = FakeLlm::start(200);
        let (rt, dir) = test_runtime(&llm.base, "learn").await;
        let mem = |rt: &crate::runtime::Runtime| rt.read_memory().unwrap()["memory"].clone();
        let applied = |rt: std::sync::Arc<crate::runtime::Runtime>| async move { rt.store().kv_get(KV_REV_APPLIED).await.unwrap() };
        let cand = |text: &str| vec![("memory".to_owned(), text.to_owned(), "stated".to_owned())];
        rt.write_memory("memory", &["甲".to_owned()]).unwrap();

        // 模型失败：不写文件、不记修订，候选留到下次
        llm.status.store(400, std::sync::atomic::Ordering::SeqCst);
        rt.store().add_memory_candidates(cand("乙")).await.unwrap();
        assert!(rt.learn_once(true).await.is_err());
        assert_eq!(rt.store().memory_candidates().await.unwrap().len(), 1);
        assert!(rt.store().last_memory_revision().await.unwrap().is_none());

        // 正常整理：文件写入新条目，并记为已写完
        llm.set_reply(r#"[{"op":"add","target":"memory","text":"乙"}]"#);
        let out = rt.learn_once(true).await.unwrap().unwrap();
        assert!(out.contains("新增 1 条"), "{out}");
        assert_eq!(mem(&rt), ["甲", "乙"]);
        let rev = rt.store().last_memory_revision().await.unwrap().unwrap().id;
        assert_eq!(applied(rt.clone()).await, Some(rev.to_string()));

        // 人工把文件改回整理前的样子（2026-12-08 线上情形）：重启后不得被写回
        rt.write_memory("memory", &["甲".to_owned()]).unwrap();
        assert_eq!(rt.repair_interrupted_consolidation().await.unwrap(), None);
        assert_eq!(mem(&rt), ["甲"]);

        // 修订已记下、文件还没写就退出：重启时补写完整
        let json = |v: &[&str]| serde_json::json!({"memory": consolidate::render(&v.iter().map(|s| s.to_string()).collect::<Vec<_>>())}).to_string();
        let crashed = rt.store().commit_consolidation(vec![], "新增 丙".into(), json(&["甲"]), json(&["甲", "丙"])).await.unwrap();
        assert_eq!(rt.repair_interrupted_consolidation().await.unwrap(), Some(crashed));
        assert_eq!(mem(&rt), ["甲", "丙"]);

        // 撤销后修订号会被复用：复用的号写到一半退出，仍要补写
        let undo = rt.learn_command(LearnCmd::Undo).await.unwrap();
        assert!(undo.contains("已撤销"), "{undo}");
        assert_eq!(mem(&rt), ["甲"]);
        let reused = rt.store().commit_consolidation(vec![], "新增 丁".into(), json(&["甲"]), json(&["甲", "丁"])).await.unwrap();
        assert_eq!(reused, crashed, "SQLite 复用了被撤销的修订号");
        assert_eq!(rt.repair_interrupted_consolidation().await.unwrap(), Some(reused));
        assert_eq!(mem(&rt), ["甲", "丁"]);

        // 模型给出超长新增：整条放弃，文件不变、候选清掉，结果里说明原因
        rt.store().add_memory_candidates(cand("戊")).await.unwrap();
        llm.set_reply(&format!(r#"[{{"op":"add","target":"memory","text":"{}"}}]"#, "长".repeat(consolidate::ENTRY_CHARS + 1)));
        let out = rt.learn_once(true).await.unwrap().unwrap();
        assert!(out.contains("单条超过 80 字"), "{out}");
        assert_eq!(mem(&rt), ["甲", "丁"]);
        assert!(rt.store().memory_candidates().await.unwrap().is_empty());
        std::fs::remove_dir_all(&dir).ok();
    }

    /// 学习器读真实会话：解析失败不推进进度；成功时进度推进，超长候选丢弃，对话按日期分段交给模型。
    #[tokio::test]
    async fn learner_batch_queues_candidates_and_keeps_progress_on_bad_output() {
        let llm = FakeLlm::start(200);
        let (rt, dir) = test_runtime(&llm.base, "learner").await;
        let session = rt.session();
        for m in [lyrabot_core::Message::user("下周日晚上我们一起复盘第七期吧"), lyrabot_core::Message::assistant("好呀，就这么说定了")] {
            rt.store().append(session, lyrabot_store::EntryKind::Message, serde_json::to_value(m).unwrap(), 0).await.unwrap();
        }
        let lc = rt.cfg.get().persona.learner.clone();
        let ckpt = || async { rt.store().kv_get(&crate::runtime::kv_learn_ckpt(session)).await.unwrap() };

        llm.set_reply("不是 JSON");
        let out = rt.learn_batch(session, 0, &lc).await.unwrap();
        assert!(out.contains("无法解析（第 1 次）"), "{out}");
        assert_eq!(ckpt().await, None, "解析失败不推进进度");

        let long = "长".repeat(consolidate::ENTRY_CHARS + 1);
        llm.set_reply(&format!(
            r#"{{"expressions": [], "memories": [{{"target":"memory","text":"约好下周日晚上一起复盘第七期","basis":"agreed"}},{{"target":"memory","text":"{long}","basis":"stated"}}]}}"#
        ));
        let out = rt.learn_batch(session, 0, &lc).await.unwrap();
        assert!(out.contains("记忆候选 1 条"), "超长候选整条丢弃：{out}");
        let cands = rt.store().memory_candidates().await.unwrap();
        assert_eq!(cands.iter().map(|c| c.text.as_str()).collect::<Vec<_>>(), ["约好下周日晚上一起复盘第七期"]);
        assert!(ckpt().await.is_some(), "成功后推进进度");
        let today = rt.kit().persona.date_label(jiff::Timestamp::now().as_millisecond());
        assert!(llm.bodies.lock().unwrap().last().unwrap().contains(&today), "对话按日期分段交给学习器");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// 额度用尽后后台学习暂停：暂停期间不再请求模型，手动 /learn now 照常；暂停到期后恢复。
    #[tokio::test]
    async fn background_learning_pauses_after_quota_exhausted() {
        let llm = FakeLlm::start(429);
        let (rt, dir) = test_runtime(&llm.base, "learnquota").await;
        let requests = || llm.bodies.lock().unwrap().len();
        let cands = (0..CONSOLIDATE_AT).map(|i| ("memory".to_owned(), format!("候选{i}"), "stated".to_owned())).collect();
        rt.store().add_memory_candidates(cands).await.unwrap();

        rt.learner_tick().await;
        assert_eq!(requests(), 1, "候选已够数，后台整理请求一次模型");
        for _ in 0..3 {
            rt.learner_tick().await;
        }
        assert_eq!(requests(), 1, "额度用尽后暂停期间不再请求模型");

        assert!(rt.learn_once(true).await.is_err());
        assert_eq!(requests(), 2, "手动 /learn now 不受暂停影响");

        *rt.learn_paused_until.lock().unwrap() = Some(Instant::now());
        rt.learner_tick().await;
        assert_eq!(requests(), 3, "暂停到期后恢复");
        assert_eq!(rt.store().memory_candidates().await.unwrap().len(), CONSOLIDATE_AT, "失败不丢候选");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// /learn 的开关、总览、列表与按编号删除。
    #[tokio::test]
    async fn learn_commands_list_forget_and_toggle() {
        use lyrabot_command::LearnScope;
        let (rt, dir) = test_runtime("http://127.0.0.1:9", "learncmd").await;
        let run = |cmd| {
            let rt = rt.clone();
            async move { rt.learn_command(cmd).await.unwrap() }
        };
        rt.write_memory("user", &["喜欢猫".to_owned()]).unwrap();
        rt.write_memory("memory", &["甲".to_owned(), "乙".to_owned()]).unwrap();
        rt.store().add_memory_candidates(vec![("user".into(), "住在杭州".into(), "stated".into())]).await.unwrap();

        let ov = run(LearnCmd::Overview).await;
        assert!(ov.contains("自动学习：开启") && ov.contains("2 条（2/2000 字）") && ov.contains("待整理的记忆候选 1 条") && ov.contains("还没有整理过"), "{ov}");
        let list = run(LearnCmd::List(LearnScope::Memory)).await;
        assert!(list.contains("u1 喜欢猫") && list.contains("m2 乙"), "{list}");
        assert!(run(LearnCmd::List(LearnScope::Expressions)).await.contains("还没有学到任何说法"));

        // 按编号删除：删对那一条；越界与不存在的说法只提示
        assert!(run(LearnCmd::Forget("m1".into())).await.contains("已删除记忆 m1"));
        assert_eq!(rt.read_memory().unwrap()["memory"], ["乙"]);
        assert!(run(LearnCmd::Forget("m5".into())).await.contains("里没有 m5"));
        assert!(run(LearnCmd::Forget("12".into())).await.contains("没有说法 #12"));
        assert_eq!(rt.read_memory().unwrap()["memory"], ["乙"]);
        assert!(run(LearnCmd::Undo).await.contains("没有可撤销的整理"));

        // 暂停后后台学习不再执行，手动 /learn now 不受影响
        assert!(run(LearnCmd::Off).await.contains("自动学习已暂停"));
        assert!(!rt.learning_enabled().await.unwrap());
        assert!(run(LearnCmd::Overview).await.contains("自动学习：暂停"));
        assert_eq!(rt.learn_once(false).await.unwrap(), None);
        assert!(run(LearnCmd::On).await.contains("自动学习已开启"));
        assert!(rt.learning_enabled().await.unwrap());
        std::fs::remove_dir_all(&dir).ok();
    }
}
