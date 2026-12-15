//! 运行时：持有配置、存储、内核与主对话角色会话，按 Pacer 节奏处理入站消息和命令。
//!
//! 主对话角色会话的阶段机（决策见 lyrabot_persona::pacer）：
//! Idle/Debouncing/Delivering 收到消息 → 进缓冲，去抖结束后合并为一轮；
//! Generating（尚未调用工具、尚未发出内容）收到消息 → 取消本轮，合并重来；
//! Tools 收到消息 → 作为插话注入当前轮。

use anyhow::{Context, Result};
use lyrabot_agent::{Kernel, KernelConfig, Queues, Tool, ToolRegistry, TurnOutcome, TurnSpec};
use lyrabot_command::{LearnCmd, ParseError};
use lyrabot_config::{Config, ConfigHandle, ModelInfo};
use lyrabot_core::card::{self, Card};
use lyrabot_core::{AgentEvent, Effort, Message, Role, SessionId, StopReason, Usage};
use lyrabot_orchestra::{AgentCtlTool, DelegateTool, Notify, Supervisor, WorkerKind, WorkerReport};
use lyrabot_persona::Persona;
use lyrabot_persona::learner::{self, Index};
use lyrabot_persona::pacer::{self, Disposition, PacerConfig, Phase};
use lyrabot_platform::{Delivery, Inbound, Outbound, Platform};
use lyrabot_store::{NewSession, SessionKind, SessionRow, Store};
use lyrabot_tools::{Memory, MemoryTarget};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

mod commands;
mod learning;
mod tasks;
#[cfg(test)]
mod test_support;

const KV_PERSONA_SESSION: &str = "persona_session";
const KV_LEARN_ENABLED: &str = "learn:enabled";

/// 表达学习在某会话中已处理到的条目 id。
fn kv_learn_ckpt(id: SessionId) -> String {
    format!("learn_ckpt:{id}")
}

/// 会话冻结的 S2 记忆快照键。
fn kv_snapshot(id: SessionId) -> String {
    format!("persona_s2:{id}")
}

/// 一次装载得到的人格及其专属工具；/reload 时整体替换。
struct PersonaKit {
    persona: Persona,
    tools: Vec<Arc<dyn Tool>>,
}

impl PersonaKit {
    fn load(c: &Config, sup: &Supervisor, memory_lock: &Arc<tokio::sync::Mutex<()>>) -> Result<Self> {
        let pc = &c.persona;
        let persona = Persona::load(&pc.assets_dir).context("装载人格资产")?;
        let uname = persona.user_name();
        let memory = Memory::new(
            vec![
                MemoryTarget { name: "user".into(), file: pc.memory_dir.join("user.md"), about: format!("关于{uname}的事实与偏好") },
                MemoryTarget { name: "memory".into(), file: pc.memory_dir.join("memory.md"), about: "你自己的备忘（你们之间的约定、没做完的事与重要时刻）".into() },
            ],
            &format!("只在{uname}明确让你记住、或纠正你记错的事时写；日常聊到的事实与约定会在后台自动整理进记忆，不必每次都写。"),
        )
        .with_lock(memory_lock.clone());
        let mut tools: Vec<Arc<dyn Tool>> = Vec::new();
        if let Some(notes) = persona.notes_tool() {
            tools.push(Arc::new(notes));
        }
        tools.push(Arc::new(DelegateTool::new(sup.clone(), c)));
        tools.push(Arc::new(AgentCtlTool::new(sup.clone())));
        tools.push(Arc::new(memory));
        // 库为空也注册：收藏进来的表情包随即可用
        tools.push(Arc::new(lyrabot_persona::Sticker::new(pc.stickers_dir.clone(), c.qq.as_ref().map(|q| q.inbox_dir.clone()))));
        Ok(Self { persona, tools })
    }
}

pub struct Runtime {
    cfg: Arc<ConfigHandle>,
    store: Store,
    kernel: Kernel,
    tools: ToolRegistry,
    sup: Supervisor,
    reports: Mutex<Option<mpsc::UnboundedReceiver<WorkerReport>>>,
    /// 抖音外部服务（配置了 [douyin] 时）
    douyin: Option<Arc<lyrabot_douyin::Douyin>>,
    kit: Mutex<Arc<PersonaKit>>,
    /// 表达/黑话检索索引；学习或删除后整体替换
    index: Mutex<Arc<Index>>,
    learning: AtomicBool,
    /// 后台学习因额度用尽暂停到此刻（只在内存中，重启即恢复）；`/learn now` 不受影响
    learn_paused_until: Mutex<Option<Instant>>,
    /// 主对话角色记忆文件（user.md / memory.md）的写锁：memory 工具、后台整理、/learn forget 与 undo 共用
    memory_lock: Arc<tokio::sync::Mutex<()>>,
    state: Mutex<State>,
    queues: Arc<Queues>,
    platform: OnceLock<Arc<dyn Platform>>,
    started: Instant,
}

/// 一条待交给主对话角色的后台汇报。
#[derive(Debug, Clone, PartialEq)]
struct Relay {
    /// 信箱信件 id；0 表示落库失败、无需确认
    id: i64,
    msg: Message,
    notify: Notify,
}

impl State {
    /// 有需要开一轮的内容：用户的消息，或需要立即转述的后台汇报。
    fn has_work(&self) -> bool {
        !self.pending.is_empty() || self.mail.iter().any(|r| r.notify == Notify::Relay)
    }

    /// 取消正在进行的保活请求、自增保活代次并重置计数；`clear_timer` 为真时一并清空上次模型请求时间（会话/模型切换或 /stop 后需等新对话再开始保活）。
    fn reset_keepalive(&mut self, clear_timer: bool) {
        if let Some(c) = self.keepalive_cancel.take() {
            c.cancel();
        }
        self.keepalive_count = 0;
        self.keepalive_epoch += 1;
        if clear_timer {
            self.last_llm_at = None;
        }
    }
}

/// 一轮结束时处理带上的汇报：输入已落库则全部确认；否则放回队首，
/// `quiet` 时（出错或 /stop）改为静默，等用户下次说话再带上，避免对同一错误反复重试。
fn settle(inflight: Vec<Relay>, saved: bool, quiet: bool, queue: &mut Vec<Relay>) -> Vec<i64> {
    if saved {
        return inflight.into_iter().map(|r| r.id).filter(|&id| id != 0).collect();
    }
    let back = inflight.into_iter().map(|r| if quiet { Relay { notify: Notify::Silent, ..r } } else { r });
    let rest = std::mem::take(queue);
    queue.extend(back);
    queue.extend(rest);
    Vec::new()
}

/// 被打断的一轮：未得到回应的输入、内核队列里没来得及注入的消息、期间新到的消息，按到达顺序排回缓冲。
/// `skip` 为输入开头那几条后台汇报的条数（它们经 [`settle`] 放回汇报队列，这里去掉以免重复）。
fn requeue(mut unconsumed: Vec<Message>, skip: usize, mut leftover: Vec<Message>, mut pending: Vec<Message>) -> Vec<Message> {
    unconsumed.drain(..skip.min(unconsumed.len()));
    unconsumed.append(&mut leftover);
    unconsumed.append(&mut pending);
    unconsumed
}

#[derive(Default)]
struct State {
    session: SessionId,
    phase: Phase,
    /// 当前进行中的一轮
    running: Option<CancellationToken>,
    /// 当前正在分段投递的回复；/stop 时取消，停掉尚未发出的分段与媒体（已发出的保留）
    delivering: Option<CancellationToken>,
    /// 等待合并进下一轮的消息
    pending: Vec<Message>,
    first_pending: Option<Instant>,
    /// 去抖计时器代号；新消息或 /stop 使旧计时器失效
    timer_gen: u64,
    /// 最近一次收到用户消息的时间（空闲学习判断）
    last_activity: Option<Instant>,
    /// 后台结果附带的媒体，随下一轮主对话角色回复一起发出
    relay_media: Vec<PathBuf>,
    /// 当前这一轮正在发送的后台媒体（发完前不被媒体清理删除）
    media_inflight: Vec<PathBuf>,
    /// 等待交给主对话角色的后台汇报（信箱中尚未确认）；只在一轮开始时整体取用，不走插话通道
    mail: Vec<Relay>,
    /// 当前这一轮带上的汇报；该轮输入落库后确认，否则放回 `mail`
    inflight: Vec<Relay>,
    /// /stop 发出后为真：被取消那一轮未处理的输入直接丢弃，而不是重新排队
    discard_unconsumed: bool,
    /// 主会话最近一次完成模型请求（正式对话或保活）的时刻
    last_llm_at: Option<Instant>,
    /// 自用户上次说话以来已连续保活的次数
    keepalive_count: u32,
    /// 保活状态代次；切换会话/模型、重载或 /stop 时自增，使进行中的旧轮次或旧保活无法写回新状态
    keepalive_epoch: u64,
    /// 当前进行中的保活请求取消令牌
    keepalive_cancel: Option<CancellationToken>,
    /// 最早一条没能及时送达（被平台暂存待补发）的回复时刻（毫秒）；下一轮告诉主对话角色后清空
    undelivered_since: Option<i64>,
    last_usage: Usage,
    total_usage: Usage,
}

impl Runtime {
    pub async fn open(cfg: ConfigHandle) -> Result<Self> {
        let cfg = Arc::new(cfg);
        let c = cfg.get();
        let store = Store::open(&c.data_dir.join("lyrabot.db")).context("打开数据库")?;
        let kernel = Kernel::new(store.clone(), KernelConfig::from(&c.agent));
        let mut tools = ToolRegistry::default();
        let mut names = lyrabot_tools::register_builtin(&mut tools, &c, &store);
        names.extend(lyrabot_plugins::register(&mut tools, &lyrabot_plugins::Host::new(cfg.clone())));
        let douyin = c.douyin.as_ref().map(lyrabot_douyin::Douyin::new);
        if let Some(dy) = &douyin {
            tools.register(Arc::new(lyrabot_douyin::DouyinLogin::new(dy.clone())));
            tools.register(Arc::new(lyrabot_douyin::DouyinContent::new(dy.clone())));
            tools.register(Arc::new(lyrabot_douyin::DouyinVerification::new(dy.clone())));
            names.extend(["douyin_login", "douyin_content", "douyin_verification"].map(str::to_owned));
        }
        tracing::info!(tools = %names.join(","), "已注册工具");
        let (tx, reports) = mpsc::unbounded_channel();
        let sup = Supervisor::new(cfg.clone(), kernel.clone(), tools.clone(), tx, lyrabot_orchestra::default_providers())
            .with_extras(Arc::new(specialist_memory));
        let memory_lock = Arc::new(tokio::sync::Mutex::new(()));
        let kit = Arc::new(PersonaKit::load(&c, &sup, &memory_lock)?);
        let index = Arc::new(Index::build(store.expressions().await?));
        let rt = Self {
            cfg,
            store,
            kernel,
            tools,
            sup,
            reports: Mutex::new(Some(reports)),
            douyin,
            kit: Mutex::new(kit),
            index: Mutex::new(index),
            learning: AtomicBool::new(false),
            learn_paused_until: Mutex::new(None),
            memory_lock,
            state: Mutex::new(State::default()),
            queues: Arc::new(Queues::default()),
            platform: OnceLock::new(),
            started: Instant::now(),
        };
        let session = match rt.store.kv_get(KV_PERSONA_SESSION).await?.and_then(|s| s.parse().ok()) {
            Some(id) if rt.store.session(id).await.is_ok() => id,
            _ => rt.new_persona_session().await?,
        };
        rt.state().session = session;
        // 续用的会话若记着已下架（已从配置删除）的模型，启动时就改回默认模型，不等第一条消息
        let row = rt.store.session(session).await?;
        rt.session_model(&rt.cfg.get(), &row).await?;
        // 在平台接入、定时任务启动之前：把上次被中断的任务转成汇报，并装载所有未确认的汇报
        let recovered = rt.sup.recover().await.map_err(anyhow::Error::msg).context("恢复被中断的后台任务")?;
        // 上次记忆整理若在写文件途中退出，补写完整（修订已记下）
        if let Some(rev) = rt.repair_interrupted_consolidation().await? {
            tracing::warn!(revision = rev, "补写了上次中断的记忆整理");
        }
        let mail = rt.store.pending_mail().await?;
        {
            let uname = rt.kit().persona.user_name().to_owned();
            let mut st = rt.state();
            for m in &mail {
                match WorkerReport::from_mail(m) {
                    Some(r) => {
                        Self::queue_report(&mut st, r, &uname);
                    }
                    None => tracing::warn!(mail = m.id, "无法解析的后台汇报，已跳过"),
                }
            }
        }
        if recovered > 0 || !mail.is_empty() {
            tracing::info!(recovered, pending = mail.len(), "已装载未确认的后台汇报");
        }
        Ok(rt)
    }

    pub fn store(&self) -> &Store {
        &self.store
    }

    pub fn config(&self) -> Arc<Config> {
        self.cfg.get()
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().expect("state 锁中毒")
    }

    fn kit(&self) -> Arc<PersonaKit> {
        self.kit.lock().expect("kit 锁中毒").clone()
    }

    fn platform(&self) -> &Arc<dyn Platform> {
        self.platform.get().expect("平台尚未接入")
    }

    fn pacer_cfg(&self) -> PacerConfig {
        let p = self.cfg.get().persona.pacer;
        PacerConfig {
            debounce: Duration::from_millis(p.debounce_ms),
            max_wait: Duration::from_millis(p.max_wait_ms),
            max_segments: p.max_segments,
        }
    }

    async fn new_persona_session(&self) -> Result<SessionId> {
        let c = self.cfg.get();
        let name = self.kit().persona.name().to_owned();
        let id = self
            .store
            .create_session(NewSession {
                kind: Some(SessionKind::Persona),
                name: Some(name),
                model: c.persona.model.clone(),
                effort: c.persona.effort.to_string(),
                ..Default::default()
            })
            .await?;
        self.refresh_snapshot(id).await?;
        self.store.kv_set(KV_PERSONA_SESSION, &id.to_string()).await?;
        Ok(id)
    }

    /// 重新生成并冻结某会话的 S2 记忆快照（新会话、压缩后调用）。
    async fn refresh_snapshot(&self, id: SessionId) -> Result<String> {
        let s2 = self.kit().persona.snapshot(&self.cfg.get().persona.memory_dir);
        self.store.kv_set(&kv_snapshot(id), &s2).await?;
        Ok(s2)
    }

    async fn snapshot(&self, id: SessionId) -> Result<String> {
        match self.store.kv_get(&kv_snapshot(id)).await? {
            Some(s) => Ok(s),
            None => self.refresh_snapshot(id).await,
        }
    }

    fn session(&self) -> SessionId {
        self.state().session
    }

    /// 接入平台并订阅内核事件：流式转发文本、跟踪工具阶段、压缩后刷新记忆快照。
    pub fn attach(self: Arc<Self>, platform: Arc<dyn Platform>) {
        let streaming = platform.caps().streaming;
        if self.platform.set(platform.clone()).is_err() {
            tracing::warn!("平台已接入，忽略重复 attach");
            return;
        }
        self.clone().spawn_learner();
        self.clone().spawn_keepalive();
        self.clone().spawn_report_consumer();
        self.clone().spawn_cron();
        self.clone().spawn_media_gc();
        self.clone().spawn_weekly_gc();
        let mut rx = self.kernel.subscribe();
        tokio::spawn(async move {
            loop {
                match rx.recv().await {
                    Ok(ev) if ev.session() != self.session() => {}
                    Ok(AgentEvent::Compacted { session, summarized: true, .. }) => {
                        if let Err(e) = self.refresh_snapshot(session).await {
                            tracing::warn!(error = %e, "压缩后刷新记忆快照失败");
                        }
                    }
                    Ok(AgentEvent::ToolStart { name, .. }) => {
                        {
                            let mut st = self.state();
                            if st.phase == Phase::Generating {
                                st.phase = Phase::Tools;
                            }
                        }
                        if streaming {
                            platform.stream_delta(&format!("\n[工具 {name}]\n")).await;
                        }
                    }
                    Ok(AgentEvent::TextDelta { text, .. }) if streaming => platform.stream_delta(&text).await,
                    Ok(_) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => tracing::warn!(n, "事件滞后，丢弃"),
                    Err(_) => break,
                }
            }
        });
    }

    pub async fn handle(self: Arc<Self>, msg: Inbound) {
        let text = msg.text();
        // 抖音前置拦截：发布确认与短信验证码由程序接管，原文不进入模型、日志或会话记录
        if let Some(dy) = &self.douyin {
            let images: Vec<PathBuf> = msg
                .parts
                .iter()
                .filter_map(|p| match p {
                    lyrabot_core::ContentPart::Image { url } => url.strip_prefix("file://").map(PathBuf::from),
                    _ => None,
                })
                .collect();
            if let lyrabot_douyin::Intercept::Handled { notice, work } = dy.intercept(&text, &images) {
                let _ = self.platform().send(Outbound::text(notice)).await;
                if let Some(work) = work {
                    let me = self.clone();
                    tokio::spawn(async move {
                        let out = work.await;
                        if let Some(n) = out.user_notice {
                            let _ = me.platform().send(Outbound::text(n)).await;
                        }
                        if let Some(note) = out.persona_note {
                            me.on_chat(Message::user(note), false);
                        }
                    });
                }
                return;
            }
        }
        match lyrabot_command::parse(&text) {
            Some(Ok(cmd)) => {
                let reply = self.command(cmd).await.unwrap_or_else(|e| card::warn(format!("命令失败：{e:#}")));
                let _ = self.platform().send(Outbound::text(reply)).await;
                let resume = {
                    let st = self.state();
                    st.phase == Phase::Idle && st.has_work()
                };
                if resume {
                    self.arm_timer();
                }
            }
            Some(Err(ParseError::BadArgs(n))) => {
                let _ = self.platform().send(Outbound::text(format!("{}\n\n{}", card::warn("参数不对"), lyrabot_command::help(Some(&n))))).await;
            }
            None => self.on_chat(Message::with_parts(Role::User, msg.parts), true),
        }
    }

    /// 按当前阶段处置一条消息。`from_user` 为假时（后台结果）不计入用户的活跃时间。
    fn on_chat(self: Arc<Self>, msg: Message, from_user: bool) {
        let mut st = self.state();
        if let Some(c) = st.keepalive_cancel.take() {
            c.cancel();
        }
        if from_user {
            st.last_activity = Some(Instant::now());
            st.keepalive_count = 0;
        }
        match pacer::on_message(st.phase) {
            Disposition::Steer => self.queues.steer(msg),
            Disposition::CancelAndMerge => {
                tracing::debug!("生成中收到新消息，取消本轮合并重来");
                st.pending.push(msg);
                if let Some(c) = st.running.take() {
                    c.cancel();
                }
                // 本轮结束后由 finish_turn 重新开始去抖
            }
            Disposition::Buffer => {
                st.pending.push(msg);
                if matches!(st.phase, Phase::Idle | Phase::Debouncing) {
                    drop(st);
                    self.arm_timer();
                }
            }
        }
    }

    /// （重新）启动去抖计时器。
    fn arm_timer(self: Arc<Self>) {
        let (gen_, wait) = {
            let mut st = self.state();
            st.phase = Phase::Debouncing;
            let first = *st.first_pending.get_or_insert_with(Instant::now);
            st.timer_gen += 1;
            (st.timer_gen, self.pacer_cfg().wait(first.elapsed()))
        };
        tokio::spawn(async move {
            tokio::time::sleep(wait).await;
            let (inputs, media, cancel, turn_session, turn_epoch) = {
                let mut st = self.state();
                if st.timer_gen != gen_ || st.phase != Phase::Debouncing || !st.has_work() {
                    return;
                }
                st.first_pending = None;
                st.phase = Phase::Generating;
                let c = CancellationToken::new();
                st.running = Some(c.clone());
                st.inflight = std::mem::take(&mut st.mail);
                let mut inputs: Vec<Message> = st.inflight.iter().map(|r| r.msg.clone()).collect();
                inputs.append(&mut st.pending);
                let media = std::mem::take(&mut st.relay_media);
                st.media_inflight = media.clone();
                (inputs, media, c, st.session, st.keepalive_epoch)
            };
            // 单独的任务里跑：即使本轮 panic，也能回到 finish_turn 复位状态，而不是永远卡在“回复中”
            let me = self.clone();
            let result = match tokio::spawn(async move { me.run_persona_turn(inputs, cancel).await }).await {
                Ok(r) => r,
                Err(e) => Err(anyhow::anyhow!("本轮异常中止：{e}")),
            };
            self.finish_turn(result, media, turn_session, turn_epoch).await;
        });
    }

    /// 一轮结束：投递结果，然后回到空闲；期间积累的消息开始新一轮去抖。
    async fn finish_turn(
        self: Arc<Self>,
        mut result: Result<TurnOutcome>,
        relay_media: Vec<PathBuf>,
        turn_session: SessionId,
        turn_epoch: u64,
    ) {
        let stop_delivery = CancellationToken::new();
        let acked = {
            let mut st = self.state();
            st.phase = Phase::Delivering;
            st.running = None;
            st.delivering = Some(stop_delivery.clone());
            let discard = std::mem::take(&mut st.discard_unconsumed);
            // 内核队列里还没来得及注入的插话/追问：被打断时并回缓冲，/stop 时一并丢弃
            let mut leftover = self.queues.take_all();
            match &mut result {
                // 被打断的一轮不投递：未得到回应的输入排回缓冲最前面，后台媒体留给下一轮
                Ok(o) if o.reason == StopReason::Cancelled => {
                    if !discard {
                        let unconsumed = std::mem::take(&mut o.unconsumed);
                        let skip = if o.inputs_saved { 0 } else { st.inflight.len() };
                        let pending = std::mem::take(&mut st.pending);
                        st.pending = requeue(unconsumed, skip, std::mem::take(&mut leftover), pending);
                    }
                    st.relay_media.extend(relay_media);
                }
                // 出错的一轮不投递本轮未完成的工具产物；但若输入（含后台汇报）已落库并确认信箱，
                // 仅将待转交的后台附件随错误提示投递（无通道时进发件箱持久化），避免信箱已删而附件滞留内存。
                Ok(o) if o.reason == StopReason::Error => {
                    if o.inputs_saved {
                        o.media = relay_media;
                    } else {
                        o.media.clear();
                        st.relay_media.extend(relay_media);
                    }
                }
                Ok(o) => o.media.extend(relay_media),
                Err(_) => st.relay_media.extend(relay_media),
            }
            // 正常结束后才到达队列的消息（错过了最后一次检查）排在缓冲最前，下一轮处理
            if !discard && !leftover.is_empty() {
                leftover.append(&mut st.pending);
                st.pending = leftover;
            }
            if let Ok(o) = &result {
                st.last_usage = o.usage;
                st.total_usage.add(&o.usage);
                if !discard
                    && st.session == turn_session
                    && st.keepalive_epoch == turn_epoch
                    && o.usage.prompt_tokens > 0
                {
                    st.last_llm_at = self.kernel.session_last_req(turn_session).or_else(|| Some(Instant::now()));
                }
            }
            let saved = matches!(&result, Ok(o) if o.inputs_saved);
            let failed = !matches!(&result, Ok(o) if o.reason != StopReason::Error);
            let inflight = std::mem::take(&mut st.inflight);
            settle(inflight, saved, discard || failed, &mut st.mail)
        };
        if let Err(e) = self.store.ack_mail(acked).await {
            tracing::warn!(error = %e, "确认后台汇报失败，重启后可能重复转述");
        }
        self.deliver(result, &stop_delivery).await;
        let has_pending = {
            let mut st = self.state();
            st.phase = Phase::Idle;
            st.delivering = None;
            st.media_inflight.clear();
            st.has_work()
        };
        if has_pending {
            self.arm_timer();
        }
    }

    async fn deliver(&self, result: Result<TurnOutcome>, stop: &CancellationToken) {
        let Some(platform) = self.platform.get() else { return };
        let streaming = platform.caps().streaming;
        let o = match result {
            Ok(o) => o,
            Err(e) => {
                tracing::error!(error = %e, "主对话本轮失败");
                if streaming {
                    platform.stream_end().await;
                }
                self.send_notice(platform, friendly_error(&e), "错误提示发送失败").await;
                return;
            }
        };
        if streaming {
            platform.stream_end().await;
        }
        match o.reason {
            StopReason::Cancelled => return, // 被打断或 /stop：不投递半成品
            StopReason::LoopGuard => {
                self.send_notice(platform, "（工具调用陷入重复，已停下）", "循环防护提示发送失败").await;
            }
            StopReason::Error => {
                // 额度用尽是套餐档位下的预期情况，只作记录，不算告警（周报单独统计，见 docs/08 第 5 节）
                if o.error.as_ref().is_some_and(|e| e.kind == lyrabot_llm::ErrorKind::QuotaExhausted) {
                    tracing::info!(error = ?o.error, "主对话遇到额度用尽，本轮未回复");
                } else {
                    tracing::error!(error = ?o.error, "主对话本轮模型请求失败");
                }
                self.send_notice(platform, friendly(o.error.as_ref().map(|e| e.kind)), "错误提示发送失败").await;
                // 若本轮已确认带附件的后台汇报，继续投递附件（无通道时落发件箱），不发未完成的正文与表情包
                if o.media.is_empty() {
                    return;
                }
            }
            StopReason::Done => {
                if o.text.trim().is_empty() && o.media.is_empty() && o.sticker.is_none() {
                    tracing::warn!("主对话完成但无任何可发送内容");
                    self.send_notice(platform, "（刚才没能生成有效回复，请再说一次。）", "空回复兜底发送失败").await;
                    return;
                }
            }
        }
        if !streaming && o.reason != StopReason::Error {
            let segs = pacer::segments(&o.text, self.pacer_cfg().max_segments);
            for (i, seg) in segs.iter().enumerate() {
                if i > 0 {
                    tokio::select! {
                        _ = tokio::time::sleep(pacer::segment_delay(seg)) => {}
                        _ = stop.cancelled() => return,
                    }
                }
                if stop.is_cancelled() {
                    return;
                }
                match platform.send(Outbound::text(seg.clone())).await {
                    Ok(Delivery::Sent) => {}
                    Ok(Delivery::Deferred) => self.mark_undelivered(),
                    Err(e) => {
                        tracing::warn!(?e, "分段发送失败");
                        break;
                    }
                }
            }
        }
        let sticker = if o.reason == StopReason::Error { None } else { o.sticker };
        if o.media.is_empty() && sticker.is_none() {
            return;
        }
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_millis(500)) => {}
            _ = stop.cancelled() => return,
        }
        // 媒体逐个上传可能较久：/stop 时放弃尚未发出的部分（已发出的保留）；表情包排在媒体之后
        tokio::select! {
            r = platform.send(Outbound { text: String::new(), media: o.media, sticker }) => {
                match r {
                    Ok(Delivery::Sent) => {}
                    Ok(Delivery::Deferred) => self.mark_undelivered(),
                    Err(e) => tracing::warn!(?e, "媒体发送失败"),
                }
            }
            _ = stop.cancelled() => {}
        }
    }

    /// 统一发送系统提示/错误提示，确保暂存（Deferred）与失败都能被记录。
    async fn send_notice(&self, platform: &Arc<dyn Platform>, text: impl Into<String>, label: &str) {
        match platform.send(Outbound::text(text)).await {
            Ok(Delivery::Sent) => {}
            Ok(Delivery::Deferred) => self.mark_undelivered(),
            Err(e) => tracing::warn!(?e, "{label}"),
        }
    }

    /// 回复被平台暂存（如 QQ 被动回复次数用完且主动额度不足）：记下最早的时刻，下一轮如实告诉主对话角色。
    fn mark_undelivered(&self) {
        let mut st = self.state();
        st.undelivered_since.get_or_insert_with(|| jiff::Timestamp::now().as_millisecond());
    }

    /// 主对话角色一轮请求的完整规格：S1+S2 系统段、轻工具、时间尾注入。
    async fn persona_spec(&self, c: &Config, s: &SessionRow, query: &str) -> Result<TurnSpec> {
        let pcfg = c.provider(&c.persona.provider).context("persona provider 未配置")?;
        let model = self.session_model(c, s).await?;
        let info = model_info(c, &model)?;
        let kit = self.kit();
        let s2 = self.snapshot(s.id).await?;
        let mut wanted: Vec<&str> = c.persona.tools.iter().map(String::as_str).filter(|n| self.tools.get(n).is_some()).collect();
        // watch_video 可用时主对话一律不直接收视频，交给 video_model 代看（与主模型是否支持视频无关）；
        // 不可用（未注册，或重载后 video_model 失效）时才按主模型能力内联，避免指向一个用不了的工具
        let delegate_video = self.tools.get("watch_video").is_some() && lyrabot_plugins::video_model_ready(c);
        if delegate_video && !wanted.contains(&"watch_video") {
            wanted.push("watch_video");
        }
        let mut tools = self.tools.select(&wanted).map_err(anyhow::Error::msg)?;
        for t in &kit.tools {
            tools = tools.with(t.clone());
        }
        Ok(TurnSpec {
            provider: lyrabot_llm::build(pcfg)?,
            model,
            effort: s.effort.parse::<Effort>().ok(),
            // 主对话窗口取模型窗口与 persona.context_window（默认 256K）的较小者：换成 1M 模型也不会拖到近百万 token 才压缩
            context_window: info.context_length.min(c.persona.context_window),
            max_output_tokens: info.max_output_tokens,
            system: kit.persona.system(&s2),
            tools,
            tail: Some(self.tail(&kit.persona, c, query)),
            compaction: lyrabot_agent::CompactPolicy {
                ratio: c.agent.compaction_ratio,
                keep_tokens: c.agent.compaction_keep_tokens,
                style: lyrabot_agent::CompactStyle::Chat,
                time_label: Some({
                    let kit = kit.clone();
                    std::sync::Arc::new(move |ms: i64| kit.persona.time_label(ms))
                }),
            },
            strip_video: delegate_video,
        })
    }

    /// 尾注入：当前时间 + 与本轮输入相关的表达提示（本地检索，不调用模型）。
    fn tail(&self, persona: &Persona, c: &Config, query: &str) -> String {
        let mut t = persona.tail(jiff::Timestamp::now());
        let index = self.index.lock().expect("index 锁中毒").clone();
        if let Some(h) = index.hints(query, persona.user_name(), 3, c.persona.learner.inject_max_chars) {
            t.push('\n');
            t.push_str(&h);
        }
        t
    }

    async fn run_persona_turn(&self, inputs: Vec<Message>, cancel: CancellationToken) -> Result<TurnOutcome> {
        let c = self.cfg.get();
        let s = self.store.session(self.session()).await?;
        let query: Vec<String> = inputs.iter().map(Message::text).collect();
        let mut spec = self.persona_spec(&c, &s, &query.join("\n")).await?;
        // 上一轮有回复没能及时送达：这轮如实告知，避免主对话角色以为早已汇报过
        let undelivered = self.state().undelivered_since.take();
        if let Some(at) = undelivered {
            let kit = self.kit();
            let note = format!(
                "〔你在 {} 起的部分回复因发送次数限制没能及时送到{}那里，已暂存并会在{}发消息时补发（注明原定时间）；不要说当时已经汇报过〕",
                kit.persona.time_label(at),
                kit.persona.user_name(),
                kit.persona.user_name()
            );
            spec.tail = Some(match spec.tail.take() {
                Some(t) => format!("{t}\n{note}"),
                None => note,
            });
        }
        tracing::debug!(tail = ?spec.tail, "尾注入");
        Ok(self.kernel.run_turn(&spec, s.id, inputs, &self.queues, cancel).await?)
    }

    /// `--check`：配置、数据库、人格资产、模型连通性自检（不连接聊天平台）。
    pub async fn check(&self) -> Result<()> {
        let c = self.cfg.get();
        let kit = self.kit();
        println!("版本：lyrabot {}", crate::VERSION);
        println!("配置：{}", self.cfg.path().display());
        println!("数据：{}", c.data_dir.display());
        println!("{}会话：#{}", kit.persona.name(), self.session());
        let names: Vec<_> = kit.tools.iter().map(|t| t.spec().name.clone()).collect();
        println!(
            "人格 S1：{} 字符；记忆目录 {}；人格工具 {}",
            kit.persona.identity().chars().count(),
            c.persona.memory_dir.display(),
            names.join(", ")
        );
        for (id, pc) in &c.llm.providers {
            match lyrabot_llm::build(pc)?.list_models().await {
                Ok(list) => {
                    let ids: Vec<_> = list.iter().map(|m| m.id.as_str()).collect();
                    println!("提供方 {id}：可用模型 {}", ids.join(", "));
                    for m in pc.models.keys() {
                        if !ids.contains(&m.as_str()) {
                            println!("  ⚠ 配置中的 {m} 不在当前 key 的可用列表中");
                        }
                    }
                }
                Err(e) => println!("提供方 {id}：连通失败 {e}"),
            }
        }
        let failed = self.probe_models(&c).await?;
        let rss = memory_stats::memory_stats().map(|m| m.physical_mem / 1024 / 1024).unwrap_or(0);
        println!("内存 {rss} MB");
        if !failed.is_empty() {
            anyhow::bail!("以下模型当前不可用：{}", failed.join("、"));
        }
        Ok(())
    }

    /// 自检时对实际要用的模型各发一次 1 token 请求。模型列表只说明模型存在，不说明当前套餐有权使用：
    /// 2026-12-09 k3.1-pro 在列表里，请求却被拒（需更高档套餐），只核对列表时部署后主对话才出错。
    /// 额度用尽只提示无法验证，不算失败。返回请求失败的模型。
    async fn probe_models(&self, c: &Config) -> Result<Vec<String>> {
        let mut used: std::collections::BTreeMap<(String, String), Vec<String>> = Default::default();
        let mut add = |p: &str, m: &str, why: &str| used.entry((p.to_owned(), m.to_owned())).or_default().push(why.to_owned());
        add(&c.persona.provider, &c.persona.model, "主对话");
        if c.persona.learner.enabled {
            add(&c.persona.provider, &c.persona.learner.model, "学习");
        }
        if lyrabot_plugins::video_model_ready(c) {
            add(&c.persona.provider, &c.tools.video_model, "看视频");
        }
        add(&c.orchestra.provider, &c.orchestra.default_model, "后台");
        for (name, s) in &c.orchestra.specialists {
            if let Some(m) = &s.model {
                add(&c.orchestra.provider, m, &format!("专员 {name}"));
            }
        }
        let mut failed = Vec::new();
        for ((pid, model), why) in used {
            let Some(pc) = c.provider(&pid) else { continue };
            let req = lyrabot_llm::ChatRequest {
                model: model.clone(),
                system: Vec::new(),
                messages: vec![Message::user(".")],
                tools: Vec::new(),
                effort: Some(Effort::Low),
                max_tokens: Some(1),
                cache_key: None,
                strip_video: false,
            };
            let why = why.join("、");
            match lyrabot_llm::build(pc)?.complete(req, CancellationToken::new()).await {
                Ok(_) => println!("模型 {model}（{why}）：请求成功"),
                Err(e) if e.kind == lyrabot_llm::ErrorKind::QuotaExhausted => println!("模型 {model}（{why}）：额度用尽，暂时无法验证"),
                Err(e) => {
                    println!("  ✗ 模型 {model}（{why}）：请求失败 {e}");
                    failed.push(model);
                }
            }
        }
        Ok(failed)
    }

    /// 平台不再有输入时（命令行 stdin 读到 EOF）把已缓冲的消息与本轮跑完再退出：
    /// 否则管道送进来的最后一段话会停在去抖缓冲里，一条请求都不发就被丢掉。最多等 `timeout`。
    pub async fn drain(self: &Arc<Self>, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        loop {
            let (phase, busy) = {
                let st = self.state();
                (st.phase, st.has_work())
            };
            if phase == Phase::Idle {
                if !busy {
                    return;
                }
                // 预算之内把缓冲的消息排进一轮
                self.clone().arm_timer();
            }
            if Instant::now() >= deadline {
                tracing::warn!("等待未处理的消息超时，仍有内容未处理即退出");
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// 退出前停下主对话角色当前一轮。后台任务不主动取消：保留运行标记，重启后作为“被中断”汇报交回，
    /// 而不是误报成“被要求停止”；其子进程随服务的 cgroup 一起结束。
    pub async fn shutdown(&self) {
        self.stop_current();
    }
}

impl Runtime {
    /// 主对话会话实际使用的模型：会话记录的模型已不在模型目录（如上游下架后从配置删除）时，
    /// 改用 `persona.model` 并写回会话。启动续用、切换会话与每轮请求都经这里，不会因旧模型名报错。
    async fn session_model(&self, c: &Config, s: &SessionRow) -> Result<String> {
        if model_info(c, &s.model).is_ok() {
            return Ok(s.model.clone());
        }
        tracing::info!(session = s.id, from = %s.model, to = %c.persona.model, "会话模型已不在模型目录，改用默认模型");
        self.store.update_session(s.id, Some(c.persona.model.clone()), None, None).await?;
        Ok(c.persona.model.clone())
    }
}

fn model_info<'a>(c: &'a Config, model: &str) -> Result<&'a ModelInfo> {
    c.provider(&c.persona.provider)
        .and_then(|p| p.models.get(model))
        .with_context(|| format!("模型 {model} 不在模型目录中"))
}

/// 专员只能编辑自己的记忆文件。
fn specialist_memory(c: &Config, kind: &WorkerKind) -> Vec<Arc<dyn Tool>> {
    let WorkerKind::Specialist(name) = kind else { return Vec::new() };
    let Some(file) = c.orchestra.specialists.get(name).and_then(|s| s.memory.clone()) else { return Vec::new() };
    let target = MemoryTarget {
        name: name.clone(),
        file: c.persona.memory_dir.join(file),
        about: format!("专员 {name} 的长期工作记忆（固定流程、注意事项、环境事实）"),
    };
    vec![Arc::new(Memory::new(vec![target], "确认是以后还会用到的流程或事实再写。"))]
}

/// 给用户看的错误说明：只说原因类别，原始响应只写日志。
fn friendly_error(e: &anyhow::Error) -> String {
    friendly(llm_kind(e))
}

/// 错误链里的模型错误类别（直接的 `LlmError` 或包在 `AgentError` 里的）。
fn llm_kind(e: &anyhow::Error) -> Option<lyrabot_llm::ErrorKind> {
    e.chain().find_map(|c| match c.downcast_ref::<lyrabot_agent::AgentError>() {
        Some(lyrabot_agent::AgentError::Llm(l)) => Some(l.kind),
        _ => c.downcast_ref::<lyrabot_llm::LlmError>().map(|l| l.kind),
    })
}

/// 错误是否为套餐额度用尽（普通限流、网络与 5xx 等不算）。保活、学习与主对话据此改为记录而非告警。
fn quota_exhausted(e: &anyhow::Error) -> bool {
    llm_kind(e) == Some(lyrabot_llm::ErrorKind::QuotaExhausted)
}

fn friendly(kind: Option<lyrabot_llm::ErrorKind>) -> String {
    use lyrabot_llm::ErrorKind as K;
    match kind {
        Some(K::QuotaExhausted) => "（我这边的模型额度用完了，要等额度重置后才能好好回你。）".into(),
        Some(K::PlanDenied) => "（现在的套餐用不了这个模型，发 /model 换回能用的模型，或者升级套餐后再找我。）".into(),
        Some(K::RateLimited) => "（模型那边有点忙，过一会儿再找我好吗。）".into(),
        Some(K::Auth) => "（模型认证失败了，需要检查一下 key。）".into(),
        Some(K::Transient) => "（暂时连不上模型，等会儿再试试。）".into(),
        Some(K::ContextOverflow) => "（这段对话太长了，发 /compact 压缩一下或 /new 开个新会话再继续。）".into(),
        _ => "（刚才出了点问题，没能回复，详细原因记在日志里了。）".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::{Notify, Relay, State, requeue, settle};
    use crate::runtime::test_support::{FakeLlm, test_runtime};
    use lyrabot_core::Message;

    /// 套餐无权使用模型时如实说明，不说成 key 认证失败（2026-12-09 k3.1-pro 的真实响应）。
    #[test]
    fn plan_denied_is_not_reported_as_auth_failure() {
        let body = r#"{"error":{"message":"Your current subscription does not have access to k3.1-pro. Upgrade to higher-tier Kimi Code plans.","type":"permission_denied_error"}}"#;
        let msg = super::friendly_error(&anyhow::Error::from(lyrabot_llm::LlmError::from_status(403, body, None)));
        assert!(msg.contains("套餐用不了这个模型") && !msg.contains("认证"), "{msg}");
        let auth = super::friendly_error(&anyhow::Error::from(lyrabot_llm::LlmError::from_status(401, "invalid key", None)));
        assert!(auth.contains("认证失败"), "{auth}");
    }

    /// --check 实际请求一次用到的模型：被拒（如套餐无权使用）时自检失败；额度用尽只提示，不算失败。
    #[tokio::test]
    async fn check_fails_when_a_configured_model_is_rejected() {
        let llm = FakeLlm::start(400);
        let (rt, dir) = test_runtime(&llm.base, "check").await;
        let err = rt.check().await.unwrap_err().to_string();
        assert!(err.contains("不可用") && err.contains('m'), "{err}");
        llm.status.store(429, std::sync::atomic::Ordering::SeqCst);
        assert!(rt.check().await.is_ok(), "额度用尽不阻止部署");
        llm.set_reply("ok");
        assert!(rt.check().await.is_ok());
        std::fs::remove_dir_all(&dir).ok();
    }

    struct CapturePlatform {
        sent: std::sync::Mutex<Vec<lyrabot_platform::Outbound>>,
        deliveries: std::sync::Mutex<std::collections::VecDeque<lyrabot_platform::Delivery>>,
    }

    impl CapturePlatform {
        fn new(deliveries: impl IntoIterator<Item = lyrabot_platform::Delivery>) -> std::sync::Arc<Self> {
            std::sync::Arc::new(Self { sent: Default::default(), deliveries: std::sync::Mutex::new(deliveries.into_iter().collect()) })
        }
    }

    impl lyrabot_platform::Platform for CapturePlatform {
        fn id(&self) -> lyrabot_platform::PlatformId {
            lyrabot_platform::PlatformId::Qq
        }
        fn caps(&self) -> lyrabot_platform::PlatformCaps {
            lyrabot_platform::PlatformCaps { streaming: false }
        }
        fn run<'life0, 'async_trait>(
            &'life0 self,
            _inbox: tokio::sync::mpsc::Sender<lyrabot_platform::Inbound>,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = std::result::Result<(), Box<dyn std::error::Error + Send + Sync>>> + Send + 'async_trait>>
        where
            'life0: 'async_trait,
            Self: 'async_trait,
        {
            Box::pin(async { Ok(()) })
        }
        fn send<'life0, 'async_trait>(
            &'life0 self,
            out: lyrabot_platform::Outbound,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = lyrabot_platform::SendResult> + Send + 'async_trait>>
        where
            'life0: 'async_trait,
            Self: 'async_trait,
        {
            Box::pin(async move {
                self.sent.lock().unwrap().push(out);
                Ok(self.deliveries.lock().unwrap().pop_front().unwrap_or(lyrabot_platform::Delivery::Sent))
            })
        }
    }

    /// 模型连续返回空正文或出现空 Done 时，运行时必须给用户明确提示而不是静默无声。
    #[tokio::test]
    async fn empty_reply_notifies_user_instead_of_dropping_silently() {
        let llm = FakeLlm::start(200);
        llm.set_reply("");
        let (rt, dir) = test_runtime(&llm.base, "empty-reply").await;
        let plat = CapturePlatform::new([]);
        let _ = rt.platform.set(plat.clone());
        let stop = tokio_util::sync::CancellationToken::new();

        let out = rt.run_persona_turn(vec![Message::user("考考你")], stop.clone()).await;
        rt.deliver(out, &stop).await;
        let sent: Vec<_> = plat.sent.lock().unwrap().drain(..).collect();
        assert_eq!(sent.len(), 1, "连续空回复必须向用户发一条明确提示");
        assert!(sent[0].text.contains("没能回复"), "{sent:?}");
        assert_eq!(llm.bodies.lock().unwrap().len(), 2, "内核应对空回复重试一次后收尾");

        // 兜底检查：即便出现全空 Done，运行时也不得静默返回
        let empty_done = lyrabot_agent::TurnOutcome {
            reason: lyrabot_core::StopReason::Done,
            text: String::new(),
            usage: Default::default(),
            media: Vec::new(),
            sticker: None,
            unconsumed: Vec::new(),
            inputs_saved: true,
            error: None,
        };
        rt.deliver(Ok(empty_done), &stop).await;
        let fallback = plat.sent.lock().unwrap().clone();
        assert_eq!(fallback.len(), 1, "全空 Done 也必须触发兜底提示");
        assert!(fallback[0].text.contains("有效回复"), "{fallback:?}");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// 出错轮次（Error + inputs_saved）只投递已确认后台汇报的附件，绝不夹带主对话未完成工具媒体或表情包；
    /// 且错误提示或附件任意一路返回 Deferred 都必须记录 undelivered_since。
    #[tokio::test]
    async fn finish_turn_delivers_only_relay_media_and_marks_undelivered_independently() {
        use lyrabot_platform::Delivery::{Deferred, Sent};
        let llm = FakeLlm::start(200);
        let (rt, dir) = test_runtime(&llm.base, "relay-media-err").await;
        // 第一次：错误提示 Deferred、媒体 Sent；第二次：错误提示 Sent、媒体 Deferred
        let plat = CapturePlatform::new([Deferred, Sent, Sent, Deferred]);
        let _ = rt.platform.set(plat.clone());
        let relay = vec![std::path::PathBuf::from("report.png")];
        let mk_outcome = || lyrabot_agent::TurnOutcome {
            reason: lyrabot_core::StopReason::Error,
            text: String::new(),
            usage: Default::default(),
            media: vec![std::path::PathBuf::from("tool_draft.png")],
            sticker: Some(std::path::PathBuf::from("ignore.gif")),
            unconsumed: Vec::new(),
            inputs_saved: true,
            error: Some(lyrabot_llm::LlmError::new(lyrabot_llm::ErrorKind::Unknown, "模型连续返回空回复")),
        };
        let sid = rt.state().session;

        // 场景 A：提示 Deferred + 媒体 Sent
        rt.clone().finish_turn(Ok(mk_outcome()), relay.clone(), sid, 0).await;
        assert!(rt.state().relay_media.is_empty(), "已确认汇报的附件不应滞留易失内存");
        assert!(rt.state().undelivered_since.is_some(), "错误提示 Deferred 时必须记录未送达时刻");
        let sent: Vec<_> = plat.sent.lock().unwrap().drain(..).collect();
        assert_eq!(sent.len(), 2, "应先后投递错误提示与后台附件");
        assert!(sent[0].text.contains("没能回复"), "{sent:?}");
        assert_eq!(sent[1].media, relay, "Error 分支只能投递后台附件，不能附带本轮工具媒体");
        assert!(sent[1].sticker.is_none(), "出错轮次不附带表情包");

        // 场景 B：清零未送达标记后，验证提示 Sent + 媒体 Deferred 也能独立记账
        rt.state().undelivered_since = None;
        rt.clone().finish_turn(Ok(mk_outcome()), relay.clone(), sid, 0).await;
        assert!(rt.state().undelivered_since.is_some(), "媒体 Deferred 时同样必须记录未送达时刻");
        std::fs::remove_dir_all(&dir).ok();
    }

    fn relay(id: i64, notify: Notify) -> Relay {
        Relay { id, msg: Message::user(format!("〔后台结果 {id}〕")), notify }
    }

    #[test]
    fn requeue_drops_relay_copies_and_keeps_order() {
        let m = |t: &str| Message::user(t);
        // 本轮输入 = [汇报, 用户1]，未落库被打断；插话与新消息依次排在后面
        let out = requeue(vec![m("〔汇报〕"), m("用户1")], 1, vec![m("插话")], vec![m("用户2")]);
        assert_eq!(out.iter().map(Message::text).collect::<Vec<_>>(), vec!["用户1", "插话", "用户2"]);
        // 输入已落库时 unconsumed 只剩之后到的消息，不做截取
        let out = requeue(vec![m("插话")], 0, vec![], vec![]);
        assert_eq!(out.len(), 1);
    }

    #[test]
    fn settle_acks_only_saved_turns() {
        let mut queue = vec![relay(3, Notify::Relay)];
        // 输入已落库：确认（id 0 表示未落库的汇报，不需要确认）
        assert_eq!(settle(vec![relay(1, Notify::Relay), relay(0, Notify::Relay)], true, false, &mut queue), vec![1]);
        assert_eq!(queue.len(), 1);
        // 被新消息打断、尚未落库：原样放回队首
        assert!(settle(vec![relay(2, Notify::Relay)], false, false, &mut queue).is_empty());
        assert_eq!(queue.iter().map(|r| (r.id, r.notify)).collect::<Vec<_>>(), vec![(2, Notify::Relay), (3, Notify::Relay)]);
        // 出错或 /stop：放回并改为静默，不反复重试
        let mut queue = Vec::new();
        settle(vec![relay(4, Notify::Relay)], false, true, &mut queue);
        assert_eq!(queue, vec![relay(4, Notify::Silent)]);
        let st = State { mail: queue, ..Default::default() };
        assert!(!st.has_work(), "静默汇报等用户下次说话");
    }
}
