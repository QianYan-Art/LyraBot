//! lyrabot 内核：pi 式 agent 循环、工具抽象、会话上下文与压缩。

pub mod context;
mod kernel;
mod tool;

pub use kernel::{
    AgentError, CompactOutcome, CompactPolicy, CompactStyle, Kernel, KernelConfig, Queues, Result, TurnOutcome, TurnSpec,
    is_empty_reply_error, wire_messages,
};
pub use tool::{Concurrency, Tool, ToolCtx, ToolOutput, ToolRegistry, Toolset};
