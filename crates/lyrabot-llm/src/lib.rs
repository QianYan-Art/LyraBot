//! 模型提供方抽象与实现。
//!
//! 内核只依赖 [`Provider`]：给出规范化的 [`ChatRequest`]，拿回增量事件流，
//! 流结束时得到组装好的 assistant [`Message`]。各家接口差异封装在传输实现里。

mod chat_completions;
mod error;
pub mod media;

pub use chat_completions::ChatCompletionsProvider;
pub use error::{ErrorKind, LlmError};

use async_trait::async_trait;
use lyrabot_core::{Effort, Message, ToolSpec, Usage};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, OnceLock};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

pub type Result<T> = std::result::Result<T, LlmError>;

#[derive(Debug, Clone, Default)]
pub struct ChatRequest {
    pub model: String,
    /// 系统段按顺序发送；越靠前越稳定，便于命中前缀缓存。
    pub system: Vec<String>,
    pub messages: Vec<Message>,
    pub tools: Vec<ToolSpec>,
    pub effort: Option<Effort>,
    pub max_tokens: Option<u32>,
    /// 可选：会话级前缀缓存亲和键（编码为 `prompt_cache_key`）。
    pub cache_key: Option<String>,
    /// 为 `true` 时视频一律不内联（无论模型是否支持），改为一句提示，由调用方另行代看。
    pub strip_video: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FinishReason {
    Stop,
    ToolCalls,
    Length,
    Other(String),
}

impl FinishReason {
    pub fn as_str(&self) -> &str {
        match self {
            Self::Stop => "stop",
            Self::ToolCalls => "tool_calls",
            Self::Length => "length",
            Self::Other(s) => s.as_str(),
        }
    }
}

impl std::fmt::Display for FinishReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone)]
pub struct Completion {
    pub message: Message,
    pub usage: Usage,
    pub finish: FinishReason,
}

#[derive(Debug, Clone)]
pub enum StreamEvent {
    TextDelta(String),
    ReasoningDelta(String),
    /// 流的最后一个事件
    Completed(Completion),
}

#[derive(Debug, Clone, serde::Deserialize)]
pub struct RemoteModel {
    pub id: String,
    #[serde(default)]
    pub context_length: Option<u64>,
    #[serde(default)]
    pub display_name: Option<String>,
}

pub type EventRx = mpsc::Receiver<Result<StreamEvent>>;

#[async_trait]
pub trait Provider: Send + Sync {
    fn id(&self) -> &str;
    /// 发起流式请求。返回前已完成连接与重试；之后的错误经流传递。
    async fn stream(&self, req: ChatRequest, cancel: CancellationToken) -> Result<EventRx>;
    async fn list_models(&self) -> Result<Vec<RemoteModel>>;

    /// 便捷方法：等待完整结果（压缩、后台学习等非交互场景）。
    async fn complete(&self, req: ChatRequest, cancel: CancellationToken) -> Result<Completion> {
        let mut rx = self.stream(req, cancel).await?;
        while let Some(ev) = rx.recv().await {
            if let StreamEvent::Completed(c) = ev? {
                return Ok(c);
            }
        }
        Err(LlmError::new(ErrorKind::Transient, "流提前结束"))
    }
}

/// 按配置构造或复用提供方（相同 `ProviderConfig` 共享底层 HTTP/TLS 连接池，`/reload` 改动后自动重建）。
pub fn build(cfg: &lyrabot_config::ProviderConfig) -> Result<Arc<dyn Provider>> {
    type Cache = Mutex<BTreeMap<String, (lyrabot_config::ProviderConfig, Arc<dyn Provider>)>>;
    static POOL: OnceLock<Cache> = OnceLock::new();
    let pool = POOL.get_or_init(|| Mutex::new(BTreeMap::new()));
    let mut guard = pool.lock().expect("provider pool 锁中毒");
    if let Some((saved_cfg, p)) = guard.get(&cfg.id)
        && saved_cfg == cfg
    {
        return Ok(p.clone());
    }
    let p: Arc<dyn Provider> = match cfg.transport {
        lyrabot_config::Transport::ChatCompletions => Arc::new(ChatCompletionsProvider::new(cfg.clone())?),
    };
    guard.insert(cfg.id.clone(), (cfg.clone(), p.clone()));
    Ok(p)
}

/// 安装进程级 TLS 加密后端（ring）。重复调用无害。
pub fn install_crypto() {
    // rustls 0.23.48 起因 ring 不支持后量子密钥交换而标记弃用；换 aws-lc-rs 要在交叉编译中多编一套 C 库，暂不值得
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
}
