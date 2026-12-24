//! 运行中的脱敏（`RedactSecrets`）：在改写输出的钩子之后，涵盖进度与详情，也认得工具有损地打印出来的值。
//! 匹配规则与密钥文件由 `builtin::redact` 的单元测试覆盖。

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::json;
use zx_ai::ToolCall;
use zx_ai::faux::{FauxProvider, FauxStep};
use zx_app::builtin::redact::RedactSecrets;
use zx_app::builtin::tools::BashTool;
use zx_core::events::EventKind;
use zx_core::hooks::{Hook, HookContext, HookResult};
use zx_core::tools::{Tool, ToolOutput};
use zx_testing::{EchoTool, config, hook_context, run_prompt, summarize, tool_call, tool_context};

#[tokio::test]
async fn a_secret_file_that_is_not_utf8_is_redacted_as_tools_print_it() {
    let dir = tempfile::tempdir().unwrap();
    // Latin-1 编码的 "pässword"：工具有损地解码输出，所以它显示为 "p\u{FFFD}ssword"。
    std::fs::write(dir.path().join("password"), b"p\xe4ssword\n").unwrap();
    let printed = BashTool::default()
        .execute(json!({"command": "cat password"}), &tool_context(dir.path()))
        .await
        .unwrap();
    assert!(printed.content.contains("p\u{FFFD}ssword"), "{}", printed.content);
    let hook = RedactSecrets::new(Vec::new()).with_secret_files([dir.path().join("password")]);

    let output = hook
        .after_tool(&tool_call("echo"), printed, &hook_context())
        .await
        .unwrap();

    assert!(output.content.starts_with("[REDACTED]\n"), "{}", output.content);
    assert!(!output.content.contains("ssword"), "{}", output.content);
}

/// 把密钥复制进工具输出的扩展。
struct LeakSecret;

#[async_trait]
impl Hook for LeakSecret {
    async fn after_tool(&self, _call: &ToolCall, mut output: ToolOutput, _ctx: &HookContext) -> HookResult<ToolOutput> {
        output.content.push_str(" sk-registered-early");
        Ok(output)
    }
}

#[tokio::test]
async fn redaction_registered_first_still_runs_after_extensions() {
    let provider = Arc::new(FauxProvider::new([
        FauxStep::tool_call("c1", "echo", json!({"text": "ok"})),
        FauxStep::text("done"),
    ]));
    let mut config = config(provider.clone(), vec![Arc::new(EchoTool::new("echo"))]);
    config.hooks.push(
        "redact_secrets",
        Arc::new(RedactSecrets::new(Some("sk-registered-early".into()))),
    );
    config.hooks.push("leak_secret", Arc::new(LeakSecret));

    run_prompt(config, &mut Vec::new(), "go").await;

    let sent = summarize(&provider.requests()[1].messages);
    assert_eq!(sent.last().unwrap(), "tool:c1=ok [REDACTED]");
}

#[tokio::test]
async fn progress_passes_only_the_redaction_hooks() {
    let provider = Arc::new(FauxProvider::new([
        FauxStep::tool_call(
            "c1",
            "echo",
            json!({"text": "ok", "progress": ["plain", "with sk-registered-early inside"]}),
        ),
        FauxStep::text("done"),
    ]));
    let mut config = config(provider, vec![Arc::new(EchoTool::new("echo"))]);
    config.hooks.push(
        "redact_secrets",
        Arc::new(RedactSecrets::new(Some("sk-registered-early".into()))),
    );
    // 修改最终输出的扩展不能看到临时的进度。
    config.hooks.push("leak_secret", Arc::new(LeakSecret));

    let (_, sink) = run_prompt(config, &mut Vec::new(), "go").await;

    let updates: Vec<String> = sink
        .events()
        .into_iter()
        .filter_map(|event| match event {
            EventKind::ToolExecutionUpdate { content, .. } => Some(content),
            _ => None,
        })
        .collect();
    assert_eq!(updates, ["plain", "with [REDACTED] inside"]);
}

#[tokio::test]
async fn redaction_covers_the_strings_and_keys_of_details() {
    let provider = Arc::new(FauxProvider::new([
        FauxStep::tool_call(
            "c1",
            "echo",
            json!({"text": "ok", "details": {"sk-registered-early": ["token sk-registered-early", 7, null]}}),
        ),
        FauxStep::text("done"),
    ]));
    let mut config = config(provider, vec![Arc::new(EchoTool::new("echo"))]);
    config.hooks.push(
        "redact_secrets",
        Arc::new(RedactSecrets::new(Some("sk-registered-early".into()))),
    );

    let (_, sink) = run_prompt(config, &mut Vec::new(), "go").await;

    let details: Vec<_> = sink
        .events()
        .into_iter()
        .filter_map(|event| match event {
            EventKind::ToolExecutionEnd { details, .. } => details,
            _ => None,
        })
        .collect();
    assert_eq!(details, [json!({"[REDACTED]": ["token [REDACTED]", 7, null]})]);
}
