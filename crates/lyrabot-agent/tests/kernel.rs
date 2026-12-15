//! 内核行为测试：用脚本化的假 Provider 驱动，覆盖工具并发、steer、取消、循环防护、压缩、尾注入。
use async_trait::async_trait;
use lyrabot_agent::context::SUMMARY_PREFIX;
use lyrabot_agent::{CompactPolicy, Concurrency, Kernel, KernelConfig, Queues, Tool, ToolCtx, ToolOutput, ToolRegistry, TurnSpec};
use lyrabot_core::{Message, Role, StopReason, ToolCall, ToolSpec, Usage};
use lyrabot_llm::{ChatRequest, Completion, EventRx, FinishReason, LlmError, Provider, RemoteModel, StreamEvent};
use lyrabot_store::{EntryKind, NewSession, Store};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

#[derive(Default)]
struct Fake {
    script: Mutex<Vec<Message>>,
    requests: Mutex<Vec<ChatRequest>>,
}
impl Fake {
    fn new(mut script: Vec<Message>) -> Arc<Self> {
        script.reverse();
        Arc::new(Self { script: Mutex::new(script), requests: Mutex::default() })
    }
    fn reqs(&self) -> Vec<ChatRequest> {
        self.requests.lock().unwrap().clone()
    }
}
#[async_trait]
impl Provider for Fake {
    fn id(&self) -> &str {
        "fake"
    }
    async fn stream(&self, req: ChatRequest, _c: CancellationToken) -> Result<EventRx, LlmError> {
        self.requests.lock().unwrap().push(req);
        let m = self.script.lock().unwrap().pop().unwrap_or_else(|| Message::assistant("（脚本耗尽）"));
        let (tx, rx) = tokio::sync::mpsc::channel(8);
        let text = m.text();
        if !text.is_empty() {
            tx.send(Ok(StreamEvent::TextDelta(text))).await.unwrap();
        }
        let finish = if m.tool_calls.is_empty() { FinishReason::Stop } else { FinishReason::ToolCalls };
        let usage = Usage { prompt_tokens: 10, ..Default::default() };
        tx.send(Ok(StreamEvent::Completed(Completion { message: m, usage, finish }))).await.unwrap();
        Ok(rx)
    }
    async fn list_models(&self) -> Result<Vec<RemoteModel>, LlmError> {
        Ok(vec![])
    }
}

fn call(id: &str, name: &str, args: &str) -> ToolCall {
    ToolCall { id: id.into(), name: name.into(), arguments: args.into() }
}
fn calls(cs: Vec<ToolCall>) -> Message {
    let mut m = Message::assistant("");
    m.content.clear();
    m.tool_calls = cs;
    m
}

struct Sleepy {
    spec: ToolSpec,
    ms: u64,
    mode: Concurrency,
    live: Arc<AtomicUsize>,
    peak: Arc<AtomicUsize>,
    steer: Option<Arc<Queues>>,
}
impl Sleepy {
    fn new(name: &str, ms: u64, mode: Concurrency) -> Self {
        Self {
            spec: ToolSpec { name: name.into(), description: "t".into(), parameters: serde_json::json!({"type":"object"}) },
            ms,
            mode,
            live: Arc::default(),
            peak: Arc::default(),
            steer: None,
        }
    }
}
#[async_trait]
impl Tool for Sleepy {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }
    fn concurrency(&self) -> Concurrency {
        self.mode
    }
    async fn call(&self, _ctx: ToolCtx, _args: serde_json::Value) -> ToolOutput {
        let now = self.live.fetch_add(1, Ordering::SeqCst) + 1;
        self.peak.fetch_max(now, Ordering::SeqCst);
        if let Some(q) = &self.steer {
            q.steer(Message::user("插话：改用方案B"));
        }
        tokio::time::sleep(Duration::from_millis(self.ms)).await;
        self.live.fetch_sub(1, Ordering::SeqCst);
        ToolOutput::ok(format!("{} ok", self.spec.name))
    }
}

async fn setup(provider: Arc<Fake>, tools: Vec<Arc<dyn Tool>>, window: u64) -> (Kernel, TurnSpec, i64) {
    let store = Store::in_memory().unwrap();
    let sid = store.create_session(NewSession { model: "m".into(), effort: "low".into(), ..Default::default() }).await.unwrap();
    let kernel = Kernel::new(store, KernelConfig { max_tool_calls: 40 });
    let mut reg = ToolRegistry::default();
    for t in tools {
        reg.register(t);
    }
    let spec = TurnSpec {
        provider,
        model: "m".into(),
        effort: None,
        context_window: window,
        max_output_tokens: 100,
        system: vec!["sys".into()],
        tools: reg.all(),
        tail: None,
        compaction: CompactPolicy { keep_tokens: 30, ..Default::default() },
        strip_video: false,
    };
    (kernel, spec, sid)
}

fn go() -> Vec<Message> {
    vec![Message::user("go")]
}

#[tokio::test]
async fn shared_tools_run_in_parallel_and_results_ordered() {
    let a = Sleepy::new("a", 150, Concurrency::Shared);
    let peak = a.peak.clone();
    let b = Sleepy { live: a.live.clone(), peak: a.peak.clone(), ..Sleepy::new("b", 150, Concurrency::Shared) };
    let p = Fake::new(vec![calls(vec![call("1", "a", "{}"), call("2", "b", "{}")]), Message::assistant("done")]);
    let (k, spec, sid) = setup(p.clone(), vec![Arc::new(a), Arc::new(b)], 100_000).await;
    let out = k.run_turn(&spec, sid, go(), &Queues::default(), CancellationToken::new()).await.unwrap();
    assert_eq!((out.reason, out.text.as_str()), (StopReason::Done, "done"));
    assert_eq!(peak.load(Ordering::SeqCst), 2, "两个 Shared 工具应并行");
    let roles: Vec<Role> = k
        .store()
        .branch(sid)
        .await
        .unwrap()
        .iter()
        .map(|e| serde_json::from_value::<Message>(e.payload.clone()).unwrap().role)
        .collect();
    assert_eq!(roles, vec![Role::User, Role::Assistant, Role::Tool, Role::Tool, Role::Assistant]);
    let second = &p.reqs()[1];
    assert_eq!(second.messages[2].tool_call_id.as_deref(), Some("1"));
    assert_eq!(second.messages[3].text(), "b ok");
}

#[tokio::test]
async fn exclusive_tools_are_serial() {
    let a = Sleepy::new("w", 50, Concurrency::Exclusive);
    let peak = a.peak.clone();
    let p = Fake::new(vec![calls(vec![call("1", "w", "{}"), call("2", "w", r#"{"x":1}"#)]), Message::assistant("ok")]);
    let (k, spec, sid) = setup(p, vec![Arc::new(a)], 100_000).await;
    k.run_turn(&spec, sid, go(), &Queues::default(), CancellationToken::new()).await.unwrap();
    assert_eq!(peak.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn steer_is_injected_within_turn() {
    let q = Arc::new(Queues::default());
    let t = Sleepy { steer: Some(q.clone()), ..Sleepy::new("t", 10, Concurrency::Exclusive) };
    let p = Fake::new(vec![calls(vec![call("1", "t", "{}")]), Message::assistant("好的，用B")]);
    let (k, spec, sid) = setup(p.clone(), vec![Arc::new(t)], 100_000).await;
    k.run_turn(&spec, sid, vec![Message::user("做A")], &q, CancellationToken::new()).await.unwrap();
    let last_req = p.reqs().pop().unwrap();
    assert_eq!(last_req.messages.last().unwrap().text(), "插话：改用方案B");
}

#[tokio::test]
async fn follow_up_runs_after_stop() {
    let q = Queues::default();
    q.follow_up(Message::user("还有一件事"));
    let p = Fake::new(vec![Message::assistant("第一件"), Message::assistant("第二件")]);
    let (k, spec, sid) = setup(p.clone(), vec![], 100_000).await;
    let out = k.run_turn(&spec, sid, vec![Message::user("hi")], &q, CancellationToken::new()).await.unwrap();
    assert_eq!(out.text, "第二件");
    assert_eq!(p.reqs().len(), 2);
}

#[tokio::test]
async fn cancel_during_tool_keeps_structure_valid() {
    let t = Sleepy::new("slow", 10_000, Concurrency::Exclusive); // 不响应取消，超过宽限期
    let p = Fake::new(vec![calls(vec![call("1", "slow", "{}"), call("2", "slow", "{}")])]);
    let (k, spec, sid) = setup(p, vec![Arc::new(t)], 100_000).await;
    let cancel = CancellationToken::new();
    let c2 = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(100)).await;
        c2.cancel();
    });
    let out = k.run_turn(&spec, sid, go(), &Queues::default(), cancel).await.unwrap();
    assert_eq!(out.reason, StopReason::Cancelled);
    assert!(out.inputs_saved, "模型已回应（发起了工具调用），输入已落库");
    let msgs: Vec<Message> =
        k.store().branch(sid).await.unwrap().iter().map(|e| serde_json::from_value(e.payload.clone()).unwrap()).collect();
    assert_eq!(msgs.len(), 4, "每个工具调用都要有结果");
    assert!(msgs[2].is_error && msgs[3].is_error);
}

#[tokio::test]
async fn loop_guard_stops_repeats() {
    let t = Sleepy::new("t", 1, Concurrency::Exclusive);
    let same = || calls(vec![call("x", "t", r#"{"q":1}"#)]);
    let p = Fake::new(vec![same(), same(), same(), same()]);
    let (k, spec, sid) = setup(p.clone(), vec![Arc::new(t)], 100_000).await;
    let out = k.run_turn(&spec, sid, go(), &Queues::default(), CancellationToken::new()).await.unwrap();
    assert_eq!(out.reason, StopReason::LoopGuard);
    assert_eq!(p.reqs().len(), 3);
}

#[tokio::test]
async fn bad_args_and_unknown_tool_reported_to_model() {
    let t = Sleepy::new("t", 1, Concurrency::Exclusive);
    let p = Fake::new(vec![calls(vec![call("1", "t", "{oops"), call("2", "nope", "{}")]), Message::assistant("ok")]);
    let (k, spec, sid) = setup(p.clone(), vec![Arc::new(t)], 100_000).await;
    k.run_turn(&spec, sid, go(), &Queues::default(), CancellationToken::new()).await.unwrap();
    let r = &p.reqs()[1].messages;
    assert!(r[2].is_error && r[2].text().contains("JSON"));
    assert!(r[3].is_error && r[3].text().contains("nope"));
}

#[tokio::test]
async fn compaction_triggers_and_context_uses_summary() {
    let p = Fake::new(vec![
        Message::assistant("一"),
        Message::assistant("二"),
        Message::assistant("摘要内容"),
        Message::assistant("三"),
    ]);
    let (k, mut spec, sid) = setup(p.clone(), vec![], 100_000).await;
    let q = Queues::default();
    k.run_turn(&spec, sid, vec![Message::user("甲".repeat(200))], &q, CancellationToken::new()).await.unwrap();
    k.run_turn(&spec, sid, vec![Message::user("乙".repeat(200))], &q, CancellationToken::new()).await.unwrap();
    spec.context_window = 300; // 人为缩小窗口触发压缩
    let out = k.run_turn(&spec, sid, vec![Message::user("丙")], &q, CancellationToken::new()).await.unwrap();
    assert_eq!(out.text, "三");
    let branch = k.store().branch(sid).await.unwrap();
    assert!(branch.iter().any(|e| e.kind == EntryKind::Compaction));
    let last = p.reqs().pop().unwrap();
    assert!(last.messages[0].text().starts_with(SUMMARY_PREFIX));
    assert!(last.messages.iter().all(|m| !m.text().contains(&"甲".repeat(200))));
}

#[tokio::test]
async fn tail_merges_into_last_user_message_and_is_persisted_separately() {
    let t = Sleepy::new("t", 1, Concurrency::Shared);
    let p = Fake::new(vec![calls(vec![call("1", "t", "{}")]), Message::assistant("嗯")]);
    let (k, mut spec, sid) = setup(p.clone(), vec![Arc::new(t)], 100_000).await;
    spec.tail = Some("【现在 12:00】".into());
    k.run_turn(&spec, sid, vec![Message::user("在吗")], &Queues::default(), CancellationToken::new()).await.unwrap();
    let reqs = p.reqs();
    assert_eq!(reqs.len(), 2);
    // 第 1 步（以 user 结尾）：尾注入合并进同一个 Text ContentPart，且带会话级 cache_key
    assert_eq!(reqs[0].cache_key.as_deref(), Some(format!("lyrabot-s-{sid}").as_str()));
    assert_eq!(reqs[0].messages[0].content.len(), 1, "尾注入应合并进文本段，不拆成多个 ContentPart");
    assert_eq!(reqs[0].messages[0].text(), "在吗\n\n【现在 12:00】");
    // 第 2 步（工具结果回填）：末尾保持为 tool 消息（不在 tool 后追加 user），且本轮最后一条 user 仍保留相同的 tail
    assert_eq!(reqs[1].messages.last().unwrap().role, Role::Tool);
    assert_eq!(reqs[1].messages[0].text(), "在吗\n\n【现在 12:00】");
    let stored: Message = serde_json::from_value(k.store().branch(sid).await.unwrap()[0].payload.clone()).unwrap();
    assert_eq!(stored.text(), "在吗", "原话不含尾注入（学习器与检索看到的仍是原话）");
    assert_eq!(stored.tail.as_deref(), Some("【现在 12:00】"), "尾注入随消息落库");
}

#[tokio::test]
async fn frozen_tail_keeps_prefix_identical_across_turns() {
    let p = Fake::new(vec![Message::assistant("在呢"), Message::assistant("一直在")]);
    let (k, mut spec, sid) = setup(p.clone(), vec![], 100_000).await;
    spec.tail = Some("【现在 12:00】".into());
    k.run_turn(&spec, sid, vec![Message::user("在吗")], &Queues::default(), CancellationToken::new()).await.unwrap();
    spec.tail = Some("【现在 12:05】".into());
    k.run_turn(&spec, sid, vec![Message::user("还在吗")], &Queues::default(), CancellationToken::new()).await.unwrap();
    let reqs = p.reqs();
    // 第二轮的前缀与第一轮发出的消息逐字一致：上一轮的 user 仍带它自己的尾注入
    assert_eq!(reqs[1].messages[0], reqs[0].messages[0]);
    assert_eq!(reqs[1].messages[0].text(), "在吗\n\n【现在 12:00】");
    assert_eq!(reqs[1].messages.last().unwrap().text(), "还在吗\n\n【现在 12:05】");
    assert!(reqs.iter().flat_map(|r| &r.messages).all(|m| m.tail.is_none()), "发给模型的消息已合并尾注入");
    // 保活与正式请求共用组装逻辑：以已落库历史组装的前缀等于下一轮请求的前缀
    let wired = lyrabot_agent::wire_messages(k.context(sid).await.unwrap(), None);
    assert_eq!(wired[..3], reqs[1].messages[..3]);
}

#[tokio::test]
async fn requeued_inputs_carry_only_the_new_tail() {
    let p = Fake::new(vec![Message::assistant("好")]);
    let (k, mut spec, sid) = setup(p.clone(), vec![], 100_000).await;
    spec.tail = Some("【新】".into());
    // 模拟被取消后重新排队的输入：第一条还带着上一次的尾注入
    let mut old = Message::user("一");
    old.tail = Some("【旧】".into());
    k.run_turn(&spec, sid, vec![old, Message::user("二")], &Queues::default(), CancellationToken::new()).await.unwrap();
    let texts: Vec<String> = p.reqs()[0].messages.iter().map(Message::text).collect();
    assert_eq!(texts, ["一", "二\n\n【新】"]);
}

/// 慢速 Provider：响应前可被取消。
struct Slow;
#[async_trait]
impl Provider for Slow {
    fn id(&self) -> &str {
        "slow"
    }
    async fn stream(&self, _req: ChatRequest, c: CancellationToken) -> Result<EventRx, LlmError> {
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(5)) => {}
            _ = c.cancelled() => return Err(LlmError::new(lyrabot_llm::ErrorKind::Cancelled, "cancel")),
        }
        unreachable!("测试中总会被取消")
    }
    async fn list_models(&self) -> Result<Vec<RemoteModel>, LlmError> {
        Ok(vec![])
    }
}

#[tokio::test]
async fn cancel_before_reply_returns_unconsumed_inputs() {
    let (k, mut spec, sid) = setup(Fake::new(vec![]), vec![], 100_000).await;
    spec.provider = Arc::new(Slow);
    let cancel = CancellationToken::new();
    let c2 = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        c2.cancel();
    });
    let out = k.run_turn(&spec, sid, vec![Message::user("一"), Message::user("二")], &Queues::default(), cancel).await.unwrap();
    assert_eq!(out.reason, StopReason::Cancelled);
    assert_eq!(out.unconsumed.iter().map(Message::text).collect::<Vec<_>>(), vec!["一", "二"]);
    assert!(!out.inputs_saved);
    assert!(k.store().branch(sid).await.unwrap().is_empty(), "未得到回应的输入不落库");
}

#[tokio::test]
async fn tool_budget_checked_before_execution() {
    let t = Sleepy::new("t", 1, Concurrency::Shared);
    let live = t.peak.clone();
    let many: Vec<ToolCall> = (0..45).map(|i| call(&i.to_string(), "t", &format!(r#"{{"i":{i}}}"#))).collect();
    let p = Fake::new(vec![calls(many), Message::assistant("不应到达")]);
    let (k, spec, sid) = setup(p.clone(), vec![Arc::new(t)], 100_000).await;
    let out = k.run_turn(&spec, sid, go(), &Queues::default(), CancellationToken::new()).await.unwrap();
    assert_eq!(out.reason, StopReason::LoopGuard);
    assert!(live.load(Ordering::SeqCst) <= 40);
    let msgs: Vec<Message> =
        k.store().branch(sid).await.unwrap().iter().map(|e| serde_json::from_value(e.payload.clone()).unwrap()).collect();
    let results: Vec<&Message> = msgs.iter().filter(|m| m.role == Role::Tool).collect();
    assert_eq!(results.len(), 45, "每个调用都要有结果");
    assert_eq!(results.iter().filter(|m| m.is_error && m.text().contains("超过本轮工具调用上限")).count(), 5);
}

/// 流式正常、压缩（complete）时阻塞直到取消。
struct SlowCompact(Arc<Fake>);
#[async_trait]
impl Provider for SlowCompact {
    fn id(&self) -> &str {
        "slow-compact"
    }
    async fn stream(&self, req: ChatRequest, c: CancellationToken) -> Result<EventRx, LlmError> {
        if req.tools.is_empty() && req.system.first().is_some_and(|s| s.contains("压缩")) {
            c.cancelled().await;
            return Err(LlmError::new(lyrabot_llm::ErrorKind::Cancelled, "cancel"));
        }
        self.0.stream(req, c).await
    }
    async fn list_models(&self) -> Result<Vec<RemoteModel>, LlmError> {
        Ok(vec![])
    }
}

#[tokio::test]
async fn cancel_during_compaction_returns_unconsumed_inputs() {
    let p = Fake::new(vec![Message::assistant("一"), Message::assistant("二")]);
    let (k, mut spec, sid) = setup(p.clone(), vec![], 100_000).await;
    let q = Queues::default();
    k.run_turn(&spec, sid, vec![Message::user("甲".repeat(200))], &q, CancellationToken::new()).await.unwrap();
    k.run_turn(&spec, sid, vec![Message::user("乙".repeat(200))], &q, CancellationToken::new()).await.unwrap();
    spec.context_window = 300;
    spec.provider = Arc::new(SlowCompact(p));
    let cancel = CancellationToken::new();
    let c2 = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        c2.cancel();
    });
    let out = k.run_turn(&spec, sid, vec![Message::user("丙")], &q, cancel).await.unwrap();
    assert_eq!(out.reason, StopReason::Cancelled);
    assert_eq!(out.unconsumed.iter().map(Message::text).collect::<Vec<_>>(), vec!["丙"]);
}

#[test]
fn queues_take_all_drains_both() {
    let q = Queues::default();
    q.steer(Message::user("插话"));
    q.follow_up(Message::user("追问"));
    assert_eq!(q.take_all().iter().map(Message::text).collect::<Vec<_>>(), vec!["插话", "追问"]);
    assert_eq!(q.pending(), 0);
}

/// 总是返回额度用尽的 Provider。
struct Broken;
#[async_trait]
impl Provider for Broken {
    fn id(&self) -> &str {
        "broken"
    }
    async fn stream(&self, _req: ChatRequest, _c: CancellationToken) -> Result<EventRx, LlmError> {
        Err(LlmError::new(lyrabot_llm::ErrorKind::QuotaExhausted, "quota"))
    }
    async fn list_models(&self) -> Result<Vec<RemoteModel>, LlmError> {
        Ok(vec![])
    }
}

#[tokio::test]
async fn model_error_is_reported_with_inputs_saved() {
    let (k, mut spec, sid) = setup(Fake::new(vec![]), vec![], 100_000).await;
    spec.provider = Arc::new(Broken);
    let out = k.run_turn(&spec, sid, vec![Message::user("在吗")], &Queues::default(), CancellationToken::new()).await.unwrap();
    assert_eq!(out.reason, StopReason::Error);
    assert!(out.inputs_saved, "出错时输入已落库保留记录");
    assert_eq!(out.error.map(|e| e.kind), Some(lyrabot_llm::ErrorKind::QuotaExhausted));
    assert_eq!(k.store().branch(sid).await.unwrap().len(), 1);
}

/// 返回固定长文本的工具。
struct Big(ToolSpec);
#[async_trait]
impl Tool for Big {
    fn spec(&self) -> &ToolSpec {
        &self.0
    }
    async fn call(&self, _ctx: ToolCtx, _args: serde_json::Value) -> ToolOutput {
        ToolOutput::ok("长".repeat(1000))
    }
}

#[tokio::test]
async fn folding_old_tool_results_avoids_a_summary_call() {
    let big = Big(ToolSpec { name: "big".into(), description: "t".into(), parameters: serde_json::json!({"type":"object"}) });
    let p = Fake::new(vec![calls(vec![call("1", "big", "{}")]), Message::assistant("好"), Message::assistant("嗯"), Message::assistant("继续好")]);
    let (k, mut spec, sid) = setup(p.clone(), vec![Arc::new(big)], 100_000).await;
    let q = Queues::default();
    k.run_turn(&spec, sid, vec![Message::user("查一下")], &q, CancellationToken::new()).await.unwrap();
    // 第二轮正常聊天，保证切分点之后保留一段尾部
    k.run_turn(&spec, sid, vec![Message::user("说".repeat(60))], &q, CancellationToken::new()).await.unwrap();
    spec.context_window = 900; // 旧工具结果约占 750 token，合计超过 90%；折叠后远低于 60%
    let out = k.run_turn(&spec, sid, vec![Message::user("继续")], &q, CancellationToken::new()).await.unwrap();
    assert_eq!(out.text, "继续好");
    let reqs = p.reqs();
    assert_eq!(reqs.len(), 4, "只有四次对话请求，没有额外的摘要调用");
    let last = reqs.last().unwrap();
    assert!(last.messages.iter().any(|m| m.text() == lyrabot_agent::context::FOLDED_TOOL), "旧工具结果已折叠");
    let branch = k.store().branch(sid).await.unwrap();
    assert!(branch.iter().any(|e| e.kind == EntryKind::Fold));
    assert!(branch.iter().any(|e| e.payload.to_string().contains(&"长".repeat(1000))), "原文仍在记录里");
}

#[tokio::test]
async fn task_stops_when_over_window_and_nothing_to_compact() {
    // 单条超长输入：没有可压缩的前缀，后台任务应明确停止并保存输入，而不是带着超长上下文去请求
    let p = Fake::new(vec![Message::assistant("不该被请求")]);
    let (k, spec, sid) = setup(p.clone(), vec![], 50).await;
    let out = k.run_turn(&spec, sid, vec![Message::user("甲".repeat(200))], &Queues::default(), CancellationToken::new()).await.unwrap();
    assert_eq!(out.reason, StopReason::Error);
    assert_eq!(out.error.as_ref().map(|e| e.kind), Some(lyrabot_llm::ErrorKind::ContextOverflow));
    assert!(out.inputs_saved && p.reqs().is_empty(), "输入落库，且没有发出请求");
    assert_eq!(k.store().branch(sid).await.unwrap().len(), 1);
}

#[tokio::test]
async fn chat_continues_when_nothing_to_compact() {
    let p = Fake::new(vec![Message::assistant("好")]);
    let (k, mut spec, sid) = setup(p.clone(), vec![], 50).await;
    spec.compaction.style = lyrabot_agent::CompactStyle::Chat;
    let out = k.run_turn(&spec, sid, vec![Message::user("甲".repeat(200))], &Queues::default(), CancellationToken::new()).await.unwrap();
    assert_eq!((out.reason, out.text.as_str()), (StopReason::Done, "好"));
}

#[tokio::test]
async fn empty_summary_backs_off_further_auto_compaction() {
    let p = Fake::new(vec![
        Message::assistant("一"),
        Message::assistant("二"),
        Message::assistant("{\"capsule\": {"), // 压缩输出残缺且没有 summary：没压成
        Message::assistant("三"),
        Message::assistant("四"),
    ]);
    let (k, mut spec, sid) = setup(p.clone(), vec![], 100_000).await;
    // 聊天风格：没压成时照常回复（任务风格在超出窗口时会直接停止，另有测试覆盖）
    spec.compaction.style = lyrabot_agent::CompactStyle::Chat;
    let q = Queues::default();
    k.run_turn(&spec, sid, vec![Message::user("甲".repeat(200))], &q, CancellationToken::new()).await.unwrap();
    k.run_turn(&spec, sid, vec![Message::user("乙".repeat(200))], &q, CancellationToken::new()).await.unwrap();
    spec.context_window = 300;
    assert_eq!(k.run_turn(&spec, sid, vec![Message::user("丙")], &q, CancellationToken::new()).await.unwrap().text, "三");
    // 上下文只增长了一点：处于退避期，不再调用压缩模型
    assert_eq!(k.run_turn(&spec, sid, vec![Message::user("丁")], &q, CancellationToken::new()).await.unwrap().text, "四");
    let compact_reqs = p.reqs().iter().filter(|r| r.system.iter().any(|s| s.contains("压缩"))).count();
    assert_eq!(compact_reqs, 1, "退避期内只尝试过一次压缩");
    assert!(!k.store().branch(sid).await.unwrap().iter().any(|e| e.kind == EntryKind::Compaction));
}

#[tokio::test]
async fn task_overflow_check_still_applies_during_backoff() {
    // 第一次超窗停止后进入退避；再次运行同样超窗的上下文时不能因退避而直接去请求
    let p = Fake::new(vec![Message::assistant("不该被请求")]);
    let (k, spec, sid) = setup(p.clone(), vec![], 50).await;
    let q = Queues::default();
    let first = k.run_turn(&spec, sid, vec![Message::user("甲".repeat(200))], &q, CancellationToken::new()).await.unwrap();
    assert_eq!(first.reason, StopReason::Error);
    let again = k.run_turn(&spec, sid, vec![Message::user("再试")], &q, CancellationToken::new()).await.unwrap();
    assert_eq!(again.error.as_ref().map(|e| e.kind), Some(lyrabot_llm::ErrorKind::ContextOverflow));
    assert!(p.reqs().is_empty(), "两次都没有发出请求");
}

#[tokio::test]
async fn padded_placeholder_is_not_counted_as_fold_savings() {
    // 历史：用户 → 没有结果的调用（执行期间重启）→ 用户。补上的占位不是记录条目，折叠不了，不能返回 Folded
    let p = Fake::new(vec![Message::assistant("{\"capsule\": {")]);
    let (k, mut spec, sid) = setup(p.clone(), vec![], 100_000).await;
    spec.compaction.keep_tokens = 1;
    let mut call = Message::assistant("");
    call.tool_calls.push(ToolCall { id: "lost".into(), name: "t".into(), arguments: "{}".into() });
    for m in [Message::user("查一下"), call, Message::user("怎么样了")] {
        k.store().append(sid, EntryKind::Message, serde_json::to_value(&m).unwrap(), 1).await.unwrap();
    }
    let ctx = k.context(sid).await.unwrap();
    assert_eq!(ctx.iter().filter(|m| m.message.role == Role::Tool).count(), 1, "请求时补上了占位结果");
    let out = k.compact(&spec, sid, &ctx, 100, &CancellationToken::new()).await.unwrap();
    assert_ne!(out, lyrabot_agent::CompactOutcome::Folded);
    assert!(!k.store().branch(sid).await.unwrap().iter().any(|e| e.kind == EntryKind::Fold));
}

#[tokio::test]
async fn compaction_counts_fixed_system_prefix() {
    // 固定前缀（系统段 + 工具定义）本身已接近窗口时，压缩阈值必须把它算进去：
    // 否则历史消息还很短时永远不触发压缩，直到请求真的超窗被模型拒绝。
    let p = Fake::new(vec![Message::assistant("摘要内容"), Message::assistant("回答")]);
    let (k, spec, sid) = setup(p.clone(), vec![], 1000).await;
    let mut spec = TurnSpec { system: vec!["长".repeat(4000)], ..spec };
    // 聊天风格：压不下来时照常回复（任务风格在固定前缀本身超窗时会直接停止，另有测试覆盖）
    spec.compaction.style = lyrabot_agent::CompactStyle::Chat;
    // 先攒出可切分的历史（user → assistant → user）
    for m in [Message::user("甲"), Message::assistant("好"), Message::user("乙")] {
        k.append_messages(sid, &[m]).await.unwrap();
    }
    let out = k.run_turn(&spec, sid, vec![Message::user("丙")], &Queues::default(), CancellationToken::new()).await.unwrap();
    assert_eq!(out.text, "回答");
    let compact_reqs = p.reqs().iter().filter(|r| r.system.iter().any(|s| s.contains("负责压缩"))).count();
    assert_eq!(compact_reqs, 1, "固定前缀占窗口 90% 以上时必须先压缩");
    let last = p.reqs().pop().unwrap();
    assert!(last.messages[0].text().starts_with(SUMMARY_PREFIX), "压缩后的请求应带摘要");
}

/// 按参数返回表情包或普通媒体的工具。
struct Emits(ToolSpec);
#[async_trait]
impl Tool for Emits {
    fn spec(&self) -> &ToolSpec {
        &self.0
    }
    async fn call(&self, _ctx: ToolCtx, args: serde_json::Value) -> ToolOutput {
        let path = std::path::PathBuf::from(args["path"].as_str().unwrap_or_default());
        if args["sticker"].as_bool() == Some(true) {
            ToolOutput { text: "ok".into(), sticker: Some(path), ..Default::default() }
        } else {
            ToolOutput { text: "ok".into(), media: vec![path], ..Default::default() }
        }
    }
}

#[tokio::test]
async fn sticker_is_kept_apart_from_media_and_last_one_wins() {
    let tool = Emits(ToolSpec { name: "emit".into(), description: "t".into(), parameters: serde_json::json!({"type":"object"}) });
    let p = Fake::new(vec![
        calls(vec![call("1", "emit", r#"{"sticker":true,"path":"shy.gif"}"#), call("2", "emit", r#"{"path":"photo.png"}"#)]),
        calls(vec![call("3", "emit", r#"{"sticker":true,"path":"cry.gif"}"#)]),
        Message::assistant("done"),
    ]);
    let (k, spec, sid) = setup(p, vec![Arc::new(tool)], 100_000).await;
    let out = k.run_turn(&spec, sid, go(), &Queues::default(), CancellationToken::new()).await.unwrap();
    assert_eq!(out.media, [std::path::PathBuf::from("photo.png")], "表情包不混进普通媒体");
    assert_eq!(out.sticker, Some(std::path::PathBuf::from("cry.gif")), "一轮只发一张表情包，以最后一次为准");
}

fn reasoning_only(thought: &str) -> Message {
    let mut m = Message::with_parts(Role::Assistant, Vec::new());
    m.reasoning = Some(thought.into());
    m
}

#[tokio::test]
async fn empty_reply_retries_once_without_persisting_junk_reasoning() {
    // 复现模型在思考里陷入复读后返回空正文：应自动重试一次，且废思考不得写进会话或带进第二次请求
    let p = Fake::new(vec![reasoning_only("循环复读的废思考"), Message::assistant("答出来了")]);
    let (k, spec, sid) = setup(p.clone(), vec![], 100_000).await;
    let out = k.run_turn(&spec, sid, go(), &Queues::default(), CancellationToken::new()).await.unwrap();
    assert_eq!((out.reason, out.text.as_str()), (StopReason::Done, "答出来了"));
    assert_eq!(p.reqs().len(), 2, "首次空回复应自动重试一次");
    assert!(
        p.reqs()[1].messages.iter().all(|m| m.reasoning.is_none()),
        "废思考不得污染重试请求"
    );
    let msgs: Vec<Message> = k
        .store()
        .branch(sid)
        .await
        .unwrap()
        .into_iter()
        .map(|e| serde_json::from_value(e.payload).unwrap())
        .collect();
    assert_eq!(msgs.len(), 2, "库里只保留用户消息与最终正常回复");
    assert_eq!(msgs[0].role, Role::User);
    assert_eq!(msgs[1].text(), "答出来了");
}

#[tokio::test]
async fn consecutive_empty_replies_fail_cleanly_and_keep_user_input() {
    let p = Fake::new(vec![reasoning_only("第一次废思考"), reasoning_only("第二次废思考")]);
    let (k, spec, sid) = setup(p.clone(), vec![], 100_000).await;
    let out = k.run_turn(&spec, sid, go(), &Queues::default(), CancellationToken::new()).await.unwrap();
    assert_eq!(out.reason, StopReason::Error);
    assert!(out.inputs_saved, "连续空回复失败时仍需保留用户输入");
    assert!(out.error.as_ref().is_some_and(|e| e.message.contains("空回复")), "{:?}", out.error);
    assert_eq!(p.reqs().len(), 2, "只重试一次，不能陷入死循环");
    let msgs: Vec<Message> = k
        .store()
        .branch(sid)
        .await
        .unwrap()
        .into_iter()
        .map(|e| serde_json::from_value(e.payload).unwrap())
        .collect();
    assert_eq!(msgs.len(), 1, "只保留用户消息，不落库空助手记录");
    assert_eq!(msgs[0].role, Role::User);
}

#[tokio::test]
async fn empty_reply_after_media_tool_keeps_media_and_drops_empty_assistant() {
    let tool = Emits(ToolSpec { name: "emit".into(), description: "t".into(), parameters: serde_json::json!({"type":"object"}) });
    let p = Fake::new(vec![
        calls(vec![call("1", "emit", r#"{"path":"photo.png"}"#)]),
        reasoning_only("收尾空思考"),
    ]);
    let (k, spec, sid) = setup(p.clone(), vec![Arc::new(tool)], 100_000).await;
    let out = k.run_turn(&spec, sid, go(), &Queues::default(), CancellationToken::new()).await.unwrap();
    assert_eq!(out.reason, StopReason::Done);
    assert_eq!(out.media, [std::path::PathBuf::from("photo.png")]);
    assert_eq!(p.reqs().len(), 2, "前面已有可交付媒体时不再额外重试");
    let msgs: Vec<Message> = k
        .store()
        .branch(sid)
        .await
        .unwrap()
        .into_iter()
        .map(|e| serde_json::from_value(e.payload).unwrap())
        .collect();
    assert!(msgs.iter().all(|m| m.reasoning.as_deref() != Some("收尾空思考")), "空收尾思考不落库");
}

#[tokio::test]
async fn follow_up_empty_reply_still_retries_after_previous_answer() {
    // 第一批输入正常回答后，追问遇到空思考仍必须重试，不能被上一条正文掩盖
    let p = Fake::new(vec![
        Message::assistant("第一答"),
        reasoning_only("追问空思考"),
        Message::assistant("追问已答"),
    ]);
    let (k, spec, sid) = setup(p.clone(), vec![], 100_000).await;
    let q = Queues::default();
    q.follow_up(Message::user("追问"));
    let out = k.run_turn(&spec, sid, go(), &q, CancellationToken::new()).await.unwrap();
    assert_eq!((out.reason, out.text.as_str()), (StopReason::Done, "追问已答"));
    assert_eq!(p.reqs().len(), 3, "追问的空回复必须触发重试");
}

#[tokio::test]
async fn whitespace_tool_text_does_not_mask_empty_reply_and_resets_retry() {
    // 空回复 → 重试后调用工具（附带纯空白正文）→ 工具后再空回复 → 再次重试成功
    let tool = Sleepy::new("ping", 1, Concurrency::Shared);
    let mut call_with_ws = calls(vec![call("1", "ping", "{}")]);
    call_with_ws.content.push(lyrabot_core::ContentPart::text(" \n\t "));
    let p = Fake::new(vec![
        reasoning_only("首次空思考"),
        call_with_ws,
        reasoning_only("工具后空思考"),
        Message::assistant("最终答复"),
    ]);
    let (k, spec, sid) = setup(p.clone(), vec![Arc::new(tool)], 100_000).await;
    let out = k.run_turn(&spec, sid, go(), &Queues::default(), CancellationToken::new()).await.unwrap();
    assert_eq!((out.reason, out.text.as_str()), (StopReason::Done, "最终答复"));
    assert_eq!(p.reqs().len(), 4, "有效工具调用应复位连续空回复计数，且空白正文不得跳过重试");
}

#[tokio::test]
async fn compaction_resets_last_prompt_tokens_before_empty_reply_retry() {
    // 第一步工具调用把 last_prompt_tokens 推高（远超窗口），压缩成功后模型先回空思考再回正文；
    // 重试时不能把压缩前的高 last_prompt_tokens 捡回来再次压缩或误报 ContextOverflow。
    struct BigUsage(Mutex<Vec<(Message, u64)>>);
    #[async_trait]
    impl Provider for BigUsage {
        fn id(&self) -> &str {
            "big"
        }
        async fn stream(&self, _req: ChatRequest, _c: CancellationToken) -> Result<EventRx, LlmError> {
            let (m, pt) = self.0.lock().unwrap().remove(0);
            let (tx, rx) = tokio::sync::mpsc::channel(8);
            let finish = if m.tool_calls.is_empty() { FinishReason::Stop } else { FinishReason::ToolCalls };
            tx.send(Ok(StreamEvent::Completed(Completion {
                message: m,
                usage: Usage { prompt_tokens: pt, ..Default::default() },
                finish,
            })))
            .await
            .unwrap();
            Ok(rx)
        }
        async fn list_models(&self) -> Result<Vec<RemoteModel>, LlmError> {
            Ok(vec![])
        }
    }

    let tool = Sleepy::new("ping", 1, Concurrency::Shared);
    let provider = Arc::new(BigUsage(Mutex::new(vec![
        (calls(vec![call("1", "ping", "{}")]), 900), // 推高 last_prompt_tokens，触发下一步压缩
        (Message::assistant("紧凑摘要"), 100),       // 压缩摘要响应
        (reasoning_only("压缩后空思考"), 100),       // 首次空回复 → 重试
        (Message::assistant("恢复正常"), 100),       // 重试成功
    ])));
    let store = Store::in_memory().unwrap();
    let sid = store.create_session(NewSession { model: "m".into(), effort: "low".into(), ..Default::default() }).await.unwrap();
    let k = Kernel::new(store, KernelConfig { max_tool_calls: 40 });
    for m in [Message::user("旧问题"), Message::assistant("旧回答")] {
        k.append_messages(sid, &[m]).await.unwrap();
    }
    let mut reg = ToolRegistry::default();
    reg.register(Arc::new(tool));
    let spec = TurnSpec {
        provider,
        model: "m".into(),
        effort: None,
        context_window: 500,
        max_output_tokens: 100,
        system: vec!["sys".into()],
        tools: reg.all(),
        tail: None,
        compaction: CompactPolicy { keep_tokens: 20, style: lyrabot_agent::CompactStyle::Task, ..Default::default() },
        strip_video: false,
    };
    let out = k.run_turn(&spec, sid, go(), &Queues::default(), CancellationToken::new()).await.unwrap();
    assert_eq!((out.reason, out.text.as_str()), (StopReason::Done, "恢复正常"));
}

#[tokio::test]
async fn steer_during_tool_resets_batch_output_for_empty_reply() {
    // 工具产出媒体期间用户插话，模型针对插话先回空思考再回正文：
    // 工具阶段的插话必须重置当前批次产出标志，不得被之前的媒体掩盖掉重试。
    struct EmitAndSteer {
        spec: ToolSpec,
        queues: Arc<Queues>,
    }
    #[async_trait]
    impl Tool for EmitAndSteer {
        fn spec(&self) -> &ToolSpec {
            &self.spec
        }
        async fn call(&self, _ctx: ToolCtx, _args: serde_json::Value) -> ToolOutput {
            self.queues.steer(Message::user("插话：顺便总结一下"));
            ToolOutput { text: "ok".into(), media: vec![std::path::PathBuf::from("chart.png")], ..Default::default() }
        }
    }

    let q = Arc::new(Queues::default());
    let tool = EmitAndSteer {
        spec: ToolSpec { name: "emit_steer".into(), description: "t".into(), parameters: serde_json::json!({"type":"object"}) },
        queues: q.clone(),
    };
    let p = Fake::new(vec![
        calls(vec![call("1", "emit_steer", "{}")]),
        reasoning_only("插话后空思考"),
        Message::assistant("已按插话总结"),
    ]);
    let (k, spec, sid) = setup(p.clone(), vec![Arc::new(tool)], 100_000).await;
    let out = k.run_turn(&spec, sid, go(), &q, CancellationToken::new()).await.unwrap();
    assert_eq!((out.reason, out.text.as_str()), (StopReason::Done, "已按插话总结"));
    assert_eq!(out.media, [std::path::PathBuf::from("chart.png")]);
    assert!(
        p.reqs().last().unwrap().messages.iter().any(|m| m.text() == "插话：顺便总结一下"),
        "重试请求应携带工具期间的插话"
    );
    let msgs: Vec<Message> = k
        .store()
        .branch(sid)
        .await
        .unwrap()
        .into_iter()
        .map(|e| serde_json::from_value(e.payload).unwrap())
        .collect();
    assert!(msgs.iter().all(|m| m.reasoning.as_deref() != Some("插话后空思考")), "空思考不得落库");
    assert_eq!(msgs.last().unwrap().text(), "已按插话总结");
}
