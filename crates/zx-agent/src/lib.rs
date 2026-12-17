//! zx-agent：一个最小的通用 agent 内核，用于交互、无人值守与嵌入的场景，是程序引入的库。提示词、
//! 上限等场景选择不属于内核；计划见 docs/ROADMAP.md。
//!
//! 分层沿用 pi（<https://github.com/earendil-works/pi>）。本 crate 没有自己的代码：
//! 它给内核及随附的实现一个统一的名字。
//!
//! - 内核 `zx-core` 在根上，每个领域一个模块。[`Agent`] 由 [`AgentConfig`] 构造，创建或打开
//!   [`Session`]；每次发出提示词都返回一个 [`Run`]，由调用方读取。
//!   宿主可以实现的接口在各自的模块里，括号里是接收实现的 `AgentConfig` 字段：
//!   - [`tools`]：工具接口 [`tools::Tool`]（`tools`）
//!   - [`policy`]：决定工具调用能否执行的 [`policy::ToolPolicy`]（`policies`），以及审批
//!   - [`hooks`]：[`hooks::Hook`]，循环周围的扩展点（`hooks`）
//!   - [`transcript`]：会话只追加的记录树及其投影，以及会话记录保存在哪里，即
//!     [`transcript::TranscriptStore`]（`store`）（pi: `SessionManager`）
//!   - [`compaction`]：对话的有界摘要，以及生成摘要的 [`compaction::Summarizer`]（`summarizer`）
//!   - [`agent`]：[`agent::SessionSetup`]，单个会话的工具、钩子与提示词段落（`session_setup`）
//!
//!   运行接收与给出的内容在 [`input`]、[`events`] 与 [`session`] 里，
//!   运行的上限在 [`agent::RunLimits`] 里。
//! - [`ai`]：`zx-ai`（pi: packages/ai）的消息类型、流式事件协议与 provider 契约
//!   [`ai::Provider`]（`provider`），以及 `zx-ai-openai` 的 provider（`ai::openai`）与
//!   `zx-ai-anthropic` 的 provider（`ai::anthropic`）
//! - [`builtin`]：`zx-builtin` 的实现：内置工具（`builtin::tools`）、
//!   运行命令的执行环境（`builtin::executor`，宿主可以实现其中的
//!   [`builtin::executor::Executor`]）、策略（`builtin::policy`）、续写被截断的回答、
//!   对已知密钥脱敏与保存长结果的钩子（`builtin::continuation`、`builtin::redact`、
//!   `builtin::output_store`）、保存为 JSONL 文件的会话（`builtin::jsonl`），以及外部 MCP
//!   服务器的工具（`builtin::mcp`）
//!
//! 把 agent 交到人手里的部分建立在本库之上，不属于本库：程序与其他宿主共用的配置（`zx-app`）、
//! 命令行（`zx-cli`，即程序 `zx-agent`），以及 IM 服务与它的聊天平台（`zx-im`，即程序 `zx-im`）。
//! 只需要库的一部分的宿主可以直接依赖 `zx-core`、`zx-ai`、某个 provider 的 crate（`zx-ai-openai`、
//! `zx-ai-anthropic`）或 `zx-builtin`。

/// 模型层：`zx-ai` 的类型与 provider 契约，`zx-ai-openai` 的 OpenAI 兼容 provider（即 `openai`），
/// 以及 `zx-ai-anthropic` 的 Messages API provider（即 `anthropic`）。
pub mod ai {
    pub use zx_ai::*;
    pub use zx_ai_anthropic as anthropic;
    pub use zx_ai_openai as openai;
}
/// 随 zx-agent 附带的实现：`zx-builtin` crate。
pub use zx_builtin as builtin;
pub use zx_core::*;
