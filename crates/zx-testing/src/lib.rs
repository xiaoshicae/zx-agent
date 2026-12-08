//! Helpers shared by the integration tests of the workspace's packages, as a library: a
//! package names it in `[dev-dependencies]` and its tests use it as `zx_testing::…`. A
//! crate's own unit tests do not use it: they would see a second copy of the crate under
//! test. This is the index; how to use each helper is in its own documentation.
//!
//! The modules whose helpers are re-exported here, under the names the tests use. A module
//! uses only modules listed before it, named in brackets where it uses any:
//! - `records`: messages a test writes ([`tool_call_block`], [`tool_call`],
//!   [`tool_call_answer`], [`answer_reporting`], [`note`], [`custom_type`], [`summary_json`],
//!   [`summary_of_the_source`]) and what it reads back: [`summarize`], [`request_ids`],
//!   [`replayed_requests`], [`json_lines`], [`read_lines`]
//! - `stand_ins`: in place of the real thing, [`EchoTool`], [`NotifyingProvider`], which says
//!   when a request starts, and [`hook_context`] and [`tool_context`], to call a hook or a
//!   tool directly
//! - `sessions`: where a test's session comes from ([`Start`], [`Seed`], [`seeded_session`]),
//!   with the records only the kernel writes, such as a crash leaves them
//!   ([`Seed::append_record`], [`Seed::record_tool_call_started`]), and where it is kept:
//!   [`TestStore`] with [`refuse_every_record`], and session files
//!   ([`create_session_file`], [`open_session_file`], [`read_session_file`], [`header`],
//!   [`header_in`])
//! - `runner` (sessions): driving a session: [`RunnerSetup`] with its defaults ([`config`],
//!   [`test_limits`], [`fast_retry`]) gives a [`Driven`], which reads each run to its end,
//!   collects its events ([`Collect`]) and has an [`Approver`] answer what it [`Asked`];
//!   shorthands [`run_prompt`], [`run_prompt_with`], [`run_approved`]; and [`refusal`],
//!   [`take_queued_inputs`]
//!
//! The modules a test names by path, since names repeat among them:
//! - [`mock_server`]: a local fake model service ([`MockServer`](mock_server::MockServer)):
//!   SSE, HTTP errors, a stream that stalls after some data or ends when told, and waiting
//!   for a number of requests
//! - [`http`]: reading and answering one HTTP request, and a listener that never answers
//! - [`fake_mcp`] (http): an MCP server written from the specification, without rmcp; it can
//!   restart, losing its session, and go down for a while
//! - [`fake_slack`], [`fake_feishu`] (http): the fake chat platforms
//! - [`fake_proxy`] (http): an HTTP proxy that forwards requests and opens tunnels, and
//!   records what it was asked for, with the credentials
//! - [`program`]: a program a test runs, such as the compiled `zx-agent` or `zx-im`: the
//!   command that starts it apart from the developer's environment, the zx-agent home a
//!   test gives it, how it ended, and what it leaves behind; its [`stdout`], [`stderr`] and
//!   [`signal`] are re-exported here
//! - [`summary_eval`] (sessions, runner): the summary evaluation, shared by the paid
//!   evaluation and the regular tests
//!
//! Elsewhere: the scripted model `FauxProvider` (`crates/zx-ai/src/faux.rs`; how the tests
//! turn it on is in `docs/TESTS.md`), `MemoryStore` for session storage without files, what
//! only the program's tests can have (`crates/zx-cli/tests/common/`: the compiled `zx-agent`,
//! and a pseudo-terminal in `pty.rs`), running a chat channel
//! (`crates/zx-im/tests/common/im.rs`), and the unit tests' own `test_support` modules:
//! `zx-core`'s in `transcript`, and `zx-builtin`'s at its root (FIFOs) and in `jsonl` and
//! `policy`.

pub mod fake_feishu;
pub mod fake_mcp;
pub mod fake_proxy;
pub mod fake_slack;
pub mod http;
pub mod mock_server;
pub mod program;
mod records;
mod runner;
mod sessions;
mod stand_ins;
pub mod summary_eval;

/// How long a test waits for what only a failure keeps from coming: a request, an event, a
/// message, a fake server's client. Reaching it fails the test.
pub const WAIT: std::time::Duration = std::time::Duration::from_secs(10);

#[cfg(unix)]
pub use self::program::signal;
pub use self::program::{stderr, stdout};
pub use self::records::{
    answer_reporting, custom_type, json_lines, note, read_lines, replayed_requests, request_ids, summarize,
    summary_json, summary_of_the_source, tool_call, tool_call_answer, tool_call_block,
};
pub use self::runner::{
    Approver, Asked, Collect, Driven, RunnerSetup, config, fast_retry, refusal, run_approved, run_prompt,
    run_prompt_with, take_queued_inputs, test_limits,
};
pub use self::sessions::{
    Seed, Start, TestStore, create_session_file, header, header_in, open_session_file, read_session_file,
    refuse_every_record, seeded_session,
};
pub use self::stand_ins::{EchoTool, NotifyingProvider, hook_context, tool_context};
