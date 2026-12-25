//! 参数不对的工具调用：模型看到的结果说明是哪个参数、错在哪里。

use std::sync::Arc;

use serde_json::{Value, json};
use zx_ai::Message;
use zx_ai::faux::{FauxProvider, FauxStep};
use zx_app::builtin::executor::{Executor, LocalExecutor};
use zx_app::builtin::tools::executor_tools;
use zx_testing::{WAIT, config, run_prompt};

/// 模型在一个回答里依次用 `calls` 调用工具时，各个调用的结果。
async fn results(calls: Vec<(&str, &str, Value)>) -> Vec<String> {
    let provider = Arc::new(FauxProvider::new([FauxStep::tool_calls(calls), FauxStep::text("done")]));
    let executor: Arc<dyn Executor> = Arc::new(LocalExecutor::default());
    let names = ["bash", "edit_file", "read_file"].map(String::from);
    let tools = executor_tools(&names, WAIT, &executor, &Arc::default()).unwrap();
    let mut context = Vec::new();
    run_prompt(config(provider, tools), &mut context, "go").await;
    let results = context.into_iter().filter_map(|message| match message {
        Message::ToolResult(result) => Some(result.content),
        Message::System(_) | Message::User(_) | Message::Assistant(_) => None,
    });
    results.collect()
}

#[tokio::test]
async fn the_result_names_the_argument_that_is_wrong() {
    let results = results(vec![
        ("zero", "bash", json!({"command": "echo hi", "timeoutSecs": 0})),
        ("kind", "bash", json!({"command": "echo hi", "timeoutSecs": "5"})),
        ("offset", "read_file", json!({"path": "a.txt", "offset": 0, "limit": 5})),
        (
            "nested",
            "edit_file",
            json!({"path": "a.txt", "edits": [{"oldText": 1, "newText": "two"}]}),
        ),
        ("extra", "bash", json!({"command": "echo hi", "timeout": 5})),
        ("missing", "bash", json!({"timeoutSecs": 5})),
        ("blank", "read_file", json!({"path": " @ "})),
    ])
    .await;
    let expected = [
        r#"the arguments of "bash" are invalid: timeoutSecs: 0 is less than the minimum of 1"#,
        r#"the arguments of "bash" are invalid: timeoutSecs: "5" is not of type "integer""#,
        r#"the arguments of "read_file" are invalid: offset: 0 is less than the minimum of 1"#,
        r#"the arguments of "edit_file" are invalid: edits/0/oldText: 1 is not of type "string""#,
        r#"the arguments of "bash" are invalid: Additional properties are not allowed ('timeout' was unexpected)"#,
        r#"the arguments of "bash" are invalid: "command" is a required property"#,
        r#"the arguments of "read_file" are invalid: path is empty"#,
    ];
    assert_eq!(results, expected.map(|reason| format!("Not executed: {reason}")));
}
