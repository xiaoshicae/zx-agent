//! zx-agent: a minimal, general-purpose agent kernel for interactive, unattended, and
//! embedded use, as the library a program imports. Scenario choices such as prompts and
//! limits belong outside the kernel; the plan is in docs/ROADMAP.md.
//!
//! Layering follows pi (<https://github.com/earendil-works/pi>). This crate has no code of
//! its own: it gives the kernel and what ships with it one name.
//!
//! - The kernel, `zx-core`, at the root, one module per domain. An [`Agent`] is made from an
//!   [`AgentConfig`] and creates or opens [`Session`]s; each prompt returns a [`Run`], which
//!   its caller reads. The interfaces a host may implement are in their modules, and the
//!   `AgentConfig` field named in brackets takes an implementation:
//!   - [`tools`]: the tool interface, [`tools::Tool`] (`tools`)
//!   - [`policy`]: [`policy::ToolPolicy`], which decides whether a tool call may run
//!     (`policies`), and approval
//!   - [`hooks`]: [`hooks::Hook`], the extension points around the loop (`hooks`)
//!   - [`transcript`]: the append-only record tree of a session and its projection, and where
//!     sessions are kept, [`transcript::SessionStorage`] with its [`transcript::SessionLog`]
//!     (`storage`) (pi: SessionManager)
//!   - [`compaction`]: the bounded summary of a conversation, and
//!     [`compaction::Summarizer`], which makes it (`summarizer`)
//!   - [`agent`]: [`agent::SessionSetup`], the tools, hooks and prompt sections of one
//!     session (`session_setup`)
//!
//!   and what a run takes and gives is in [`input`], [`events`] and [`session`], its limits in
//!   [`agent::RunLimits`].
//! - [`ai`]: message types, the streaming event protocol and the provider contract,
//!   [`ai::Provider`] (`provider`), of `zx-ai` (pi: packages/ai), with the providers of
//!   `zx-ai-openai` as `ai::openai` and of `zx-ai-anthropic` as `ai::anthropic`
//! - [`builtin`]: the implementations of `zx-builtin`: the built-in tools (`builtin::tools`),
//!   where they run commands (`builtin::executor`, whose [`builtin::executor::Executor`] a
//!   host may implement), the policies (`builtin::policy`), the hooks that continue a cut-off
//!   answer, redact known secrets and save long results (`builtin::continuation`,
//!   `builtin::redact`, `builtin::output_store`), sessions kept as JSONL files
//!   (`builtin::jsonl`), and the tools of external MCP servers (`builtin::mcp`)
//!
//! What brings an agent to people is built on this library and is not part of it: the
//! configuration the programs share with other hosts (`zx-app`), the command line (`zx-cli`,
//! the program `zx-agent`) and the IM service with its chat platforms (`zx-im`, the program
//! `zx-im`). A host that needs only part of the library can depend on `zx-core`,
//! `zx-ai`, a provider crate (`zx-ai-openai`, `zx-ai-anthropic`) or `zx-builtin` directly.

/// The model layer: the types and the provider contract of `zx-ai`, the OpenAI-compatible
/// provider of `zx-ai-openai` as `openai`, and the Messages API provider of
/// `zx-ai-anthropic` as `anthropic`.
pub mod ai {
    pub use zx_ai::*;
    pub use zx_ai_anthropic as anthropic;
    pub use zx_ai_openai as openai;
}
/// The implementations that ship with zx-agent: the `zx-builtin` crate.
pub use zx_builtin as builtin;
pub use zx_core::*;
