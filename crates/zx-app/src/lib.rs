//! zx-agent 的应用层：由 `config.toml` 与 agent 文件配置的 agent，供共用这些设置的每个宿主使用，
//! 例如程序 zx-agent、zx-im 或 Web 服务；以及每个这样的程序都需要的收尾。这里的代码不知道命令行、
//! 终端与协议：启动与收尾要说的话返回给宿主，从不打印，任何消息都不提程序的选项。
//!
//! - [`builtin`]：随 zx-agent 发布的内核接口实现：内置工具、执行环境、策略、钩子、JSONL 会话文件与
//!   MCP 客户端
//! - [`Application`]：一个进程里各 agent 共用、只读取和连接一次的东西；它构建 [`ConfiguredAgent`]，
//!   后者把会话存放在 [`SessionPlace`] 中
//! - [`config`]：`config.toml`，即环境：模型、它的 provider 与命令在哪里执行；以及以文件形式存在的
//!   agent：说明、工具、权限与上限
//! - [`otel`]：运行的 OpenTelemetry 追踪，配置了 OTLP 端点时导出
//! - [`shutdown`]：进程怎样结束：信号取消运行，运行仍被读到结束，追踪导出发送剩下的内容
//!
//! 内部的 `assembly` 由 config.toml、agent 文件与宿主在其上的设定（[`Overrides`]）做出 agent，
//! 以及每个会话自己得到的东西；[`Application`] 是它的入口。

mod assembly;
pub mod builtin;
pub mod config;
pub mod otel;
pub mod shutdown;

pub use self::assembly::{
    Application, Approvals, Asking, ConfiguredAgent, ExecutorFactory, ExecutorSession, NoModel, Overrides,
    ProviderFactory, ProviderInput, SessionPlace, SessionTools, resolve_cwd,
};
