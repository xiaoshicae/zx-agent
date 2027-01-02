//! zx-im：zx-agent 的 IM 服务，即程序 `zx-im`。[`Server`] 用 agent
//! 的独立会话回答聊天平台上的每个对话（一个私聊或一个线程），agent 与命令行一样由 `zx-app` 根据
//! config.toml 和 agent 文件配置；im.toml 说明用哪些平台、谁可以使用、哪些聊天有自己的 agent
//! 或审批人，以及同时运行与每天运行多少。程序本身（`src/main.rs`）只调用 [`main`]。
//!
//! 通道只负责搬运消息；路由、会话、运行上限与审批归服务。支持新平台，就是在 `platform`
//! 下与其他平台并列的模块里实现 [`ImChannel`] 的方法，用那里的共用件完成每个平台都有的职责，
//! 再写一个由 im.toml 中该平台的段建出通道的 [`PlatformFactory`]。宿主自己的程序用
//! [`Program::register_platform`] 在本 crate 之外添加平台。
//!
//! - `message`：通道与服务之间传递的东西：谁与在哪里、收到的与发出的，以及审批卡片的文案
//! - `backlog`：每条消息从到达到处理完的保存（[`Backlog`]）
//! - `channel`：一个平台为服务做的事（[`ImChannel`]），以及它放置收到内容的地方（[`Inlet`]）
//! - `server`：服务、它的配置，以及它向运维人员报告的内容
//! - `platform`：各平台（Slack，以及开启 feature `feishu` 时的飞书）、它们共用的部分，以及由
//!   im.toml 建出它们的工厂
//! - `files`：每个文件一条记录，程序在磁盘上的存储这样写入
//! - `postgres`（feature `postgres`）：程序在 Postgres 中的存储，供一个部署的各副本共用
//! - `program`：程序（[`Program`]）：im.toml、命令行、它配置的平台、操作日志与退出码
//! - `test_support`（只在测试时编译）：多个模块的单元测试共用的部分

mod backlog;
mod channel;
mod files;
mod message;
mod platform;
#[cfg(feature = "postgres")]
mod postgres;
mod program;
mod server;
#[cfg(test)]
mod test_support;

use std::process::ExitCode;

pub use self::backlog::{Backlog, EventKey, Kept, MemoryBacklog};
pub use self::channel::{ErrorReport, ImChannel, ImError, Inlet};
pub use self::message::{
    Addressee, ApprovalCard, ApprovalId, Attachment, CardLabels, ChatId, ChatKind, Choice, Destination, ImageRef,
    Inbound, MessageId, MessageRef, On, Picked, Received, Said, SenderKind, ThreadId, UserId, WorkCard, WorkId,
    WorkState, WorkStep,
};
pub use self::platform::{BuiltChannel, PlatformFactory, PlatformInput, SlackChannel, SlackConfig};
#[cfg(feature = "feishu")]
pub use self::platform::{FeishuChannel, FeishuConfig};
pub use self::program::Program;
pub use self::server::{
    Access, ApprovalRecord, ChatConfig, ChatUsage, DailyLimit, InvalidDailyLimit, Notes, Peer, Replies, Routines,
    RunEnd, RunRecord, Server, ServerConfig, ServerEvent, ServerSink, SessionKey, Trigger, TriggerError, TriggerKind,
    TriggerPlace, Triggers, UsageStore, Worktrees,
};

/// 运行带内置平台的程序（[`Program::run`]）。
pub async fn main() -> ExitCode {
    Program::new().run().await
}
