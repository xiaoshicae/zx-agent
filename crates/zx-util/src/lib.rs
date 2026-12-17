//! zx-agent 工作区各 crate 共用的小工具，不属于 zx-agent 的 API。
//!
//! 一个辅助放在这里的条件是：在 agent 的领域里没有含义、不止一个 crate 用到、只需要标准库与 tokio。
//! 最后一条让每个 crate（包括内核）都能依赖本 crate；需要更多依赖的辅助，例如读文件时不因 FIFO
//! 阻塞而要用 `libc` 的，留在负责那件事的 crate。
//!
//! - [`sync`]：从中毒中恢复的锁，以及被丢弃时中止的任务
//! - [`text`]：按字符或字节截短、在字符边界切开的文本，以及无论多小都保留首几位有效数字的金额
//! - [`random`]：让重试与重连错开的随机数
//! - [`default`]：[`default::is_default`]，让类型的默认值（例如为零的计数）不写进序列化的记录
//! - [`registry`]：按名字登记的实现，供配置按名字选用
//! - [`stdio`]：写到 stdout 与 stderr、流关闭时不 panic 的行
//! - [`time`]：给记录打时间戳的时钟，以及记录里的时长，单位毫秒
//! - [`fs`]：只有本用户能读的目录

pub mod default;
pub mod fs;
pub mod random;
pub mod registry;
pub mod stdio;
pub mod sync;
pub mod text;
pub mod time;
