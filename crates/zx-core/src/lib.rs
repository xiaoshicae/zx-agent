//! zx-agent 的内核：agent 与它的会话、运行器与步骤循环，
//! 以及内核为所有场景相关的部分定义的接口（工具、策略、钩子、摘要器、会话记录存储、会话设置）。
//!
//! 每个领域一个模块，从最底层往上列。一个模块只使用排在它之前的模块，用到时在括号中写明；
//! crate 的测试按这份列表检查源码：
//!
//! - [`transcript`]：会话只追加的记录树、每种记录的格式与规则、模型看到的投影，
//!   以及会话记录存在哪里（pi: `SessionManager`）
//! - `guard`：宿主代码看到的运行（[`RunContext`]）与它的取消（[`CancelSignal`]），
//!   以及对钩子、策略与摘要器调用的约束
//! - [`tools`]：工具接口、会话的工具，以及一次运行提供其中哪些
//! - [`input`]（transcript）：给一次运行的消息，以及运行期间保存它们的队列
//! - [`policy`]（guard）：决定工具调用能否运行的接口，以及对策略询问的调用的审批
//! - [`events`]（policy）：运行发出什么，以及每个事件的信封
//! - [`compaction`]（transcript、events、guard）：对对话执行一次有界、可审计的摘要，
//!   由内核请求模型或宿主的摘要器做出
//! - [`hooks`]（transcript、events、guard、tools、input）：循环周围的扩展点，以及运行它们的链
//! - `runner`（以上全部）：一次只进行一个运行：每次尝试的步骤循环，围绕它的重试、上限、摘要与恢复，
//!   以及事件的投递（pi: packages/agent）
//! - [`session`]（以上全部）：由前端共用的对话，以及每次提示、续跑或摘要返回的运行：它的事件与结果
//! - [`agent`]（以上全部）：每个会话扮演的角色、宿主为单个会话做的设置，以及打开着的会话
//! - `test_support`，只在测试时编译：几个模块的单元测试共用的东西
//! - `tests`，只在测试时编译：检查这份列表列出了每个模块，并且每个模块只使用列表为它写明的模块
//!
//! # 每个功能在哪里
//!
//! 会话记录负责一个功能记录什么：格式、记录在追加时与会话加载时都要通过的检查，
//! 以及投影与恢复需要的查询。上面的层据此行动。所以一个功能横跨几个模块。下面每个功能中，
//! “记录”指会话记录在哪里保存它的记录与规则，“行动”指上层据此行动的代码：
//!
//! - **摘要**（compaction；它产出的文本是 summary）
//!   - 记录：`transcript/compaction.rs`（类型与上限）、
//!     `transcript/compaction/records.rs`（追加与检查记录）、
//!     `transcript/compaction/source.rs`（摘要读什么）、
//!     `transcript/projection.rs`（上下文中的摘要，以及哪个回答的用量仍能测量它）
//!   - 行动：`compaction.rs`（预算、token 估算与报告）、`compaction/compactor.rs`（一次摘要）、
//!     `compaction/answer.rs`（模型的回答）、`runner/step_loop/context.rs`（请求之前何时摘要）、
//!     `runner/run_scope.rs`（发起摘要，付费失败之后暂停）
//! - **中断的工具调用**
//!   - 记录：`transcript/recovery.rs`（开始记录、没有结果的调用）
//!   - 行动：`runner/step_loop/tools.rs`（记录有副作用调用的开始）、
//!     `runner/interrupted.rs`（记录它们的结果）
//! - **请求审计**
//!   - 记录：`transcript/request.rs`（请求配置与每次请求的检查点）
//!   - 行动：`runner/step_loop/model.rs`（任务请求）、`compaction/compactor.rs`（摘要请求）
//! - **上下文修正**
//!   - 记录：`transcript.rs`（修正的规则）、`transcript/projection.rs`（应用修正）
//!   - 行动：`hooks.rs`（在记录任何修正之前检查钩子的修正计划）、
//!     `runner/step_loop/context.rs`（输入与钩子的修正）、
//!     `runner/failure.rs`（在下一次尝试或续跑之前省略失败的回答）
//! - **会话名称**
//!   - 记录：`transcript/name.rs`（`name` 记录、最近的名称）、
//!     `transcript/store.rs`（列表显示的名称）
//!   - 行动：`session.rs`（空闲时给会话命名）
//! - **工具策略与审批**
//!   - 记录：无；决定与审批都不记录
//!   - 行动：`policy.rs`（策略接口及其决定）、`policy/chain.rs`（逐个询问策略，各自有界）、
//!     `policy/approval.rs`（调用等待宿主回答的关口，以及会话的授权）、
//!     `runner/step_loop/tools.rs`（检查调用并在关口等待）、`session.rs`（宿主的回答）
//! - **事件**
//!   - 记录：无
//!   - 行动：`events.rs`（事件及其信封）、`runner/trace.rs`（为运行的事件编号，
//!     并投递给运行的读取方与观察的钩子）、`session/run.rs`（读取方的一端：运行事件的流）
//!
//! [`Agent`] 创建并打开会话。会话在多次运行之间保存一段对话。
//! 每次 [`Session::send`] 启动一个 [`Run`]，它处理一条提示，
//! 并可能把失败的 provider 响应作为循环的又一次尝试来重试。一个任务步骤是一次任务响应及其工具调用；
//! 模型请求也可能是摘要请求，它消耗请求预算，但不构成单独的任务步骤。
//! 重试与摘要请求都消耗运行的模型请求预算。
//!
//! 宿主由 [`AgentConfig`] 创建 [`Agent`]，向它要 [`Session`]，再读取每次提示返回的 [`Run`]。
//! 扩展接口是 [`tools::Tool`]、[`policy::ToolPolicy`]、[`hooks::Hook`]、
//! [`compaction::Summarizer`]、[`agent::SessionSetup`] 与 [`transcript::TranscriptStore`]；
//! 审批经由会话回答。内存中的存储随内核提供；会话文件的存储、内置工具、执行环境、
//! 策略与钩子在 `zx-app` 的 `builtin` 中，provider 在 `zx-ai` 的 `openai` 与 `anthropic` 中。

// 各模块经这些 crate 根路径称呼模型层与共用的辅助代码。
use zx_ai as ai;
use zx_util::{sync, text, time};

pub mod agent;
pub mod compaction;
pub mod events;
mod guard;
pub mod hooks;
pub mod input;
pub mod policy;
mod runner;
pub mod session;
#[cfg(test)]
mod test_support;
#[cfg(test)]
mod tests;
pub mod tools;
pub mod transcript;

pub use self::agent::{Agent, AgentConfig};
pub use self::guard::{CancelSignal, RunContext};
pub use self::session::{Run, Session, SessionOptions};
