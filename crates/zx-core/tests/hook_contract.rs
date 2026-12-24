//! 钩子输入与输出的 JSON 契约：钩子进程或审批中继读写的内容。改动这里的格式会破坏这些程序。

use std::path::PathBuf;

use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use zx_ai::{AssistantMessage, Message, Reasoning, StopReason, ToolCall, Usage};
use zx_core::RunContext;
use zx_core::hooks::{
    ContextEdit, FinishedStep, HookContext, RequestPlan, RequestSettings, StepDecision, StepDisposition,
};
use zx_core::policy::{ApprovalDecision, PolicyDecision};
use zx_core::tools::ToolOutput;

/// `value` 序列化为 `expected`，读回后不变。
fn round_trip<T: Serialize + DeserializeOwned + PartialEq + std::fmt::Debug>(value: &T, expected: Value) {
    assert_eq!(serde_json::to_value(value).unwrap(), expected);
    assert_eq!(serde_json::from_value::<T>(expected).unwrap(), *value);
}

#[test]
fn decisions_are_named_and_give_a_reason_to_deny_or_ask() {
    round_trip(&PolicyDecision::Allow, json!({"decision": "allow"}));
    round_trip(
        &PolicyDecision::Deny("not on the list".into()),
        json!({"decision": "deny", "reason": "not on the list"}),
    );
    round_trip(
        &PolicyDecision::Ask("writes files".into()),
        json!({"decision": "ask", "reason": "writes files"}),
    );
}

#[test]
fn request_settings_name_the_model_and_omit_an_unset_reasoning_level() {
    round_trip(
        &RequestSettings {
            model: "small-model".into(),
            reasoning: None,
        },
        json!({"model": "small-model"}),
    );
    round_trip(
        &RequestSettings {
            model: "big-model".into(),
            reasoning: Some(Reasoning::Xhigh),
        },
        json!({"model": "big-model", "reasoning": "xhigh"}),
    );
}

#[test]
fn step_decisions_carry_the_text_of_a_continuation_or_follow_up() {
    round_trip(&StepDecision::Default, json!({"decision": "default"}));
    round_trip(&StepDecision::Stop, json!({"decision": "stop"}));
    round_trip(
        &StepDecision::ContinueAnswer("continue".into()),
        json!({"decision": "continue_answer", "text": "continue"}),
    );
    round_trip(
        &StepDecision::FollowUp("now summarize".into()),
        json!({"decision": "follow_up", "text": "now summarize"}),
    );
}

#[test]
fn context_edits_name_the_edit_and_its_fields() {
    let message = Message::user("note");
    let message_json = serde_json::to_value(&message).unwrap();
    round_trip(
        &ContextEdit::Append { message },
        json!({"edit": "append", "message": message_json}),
    );
    round_trip(
        &ContextEdit::ReplaceText {
            index: 2,
            text: "shorter".into(),
        },
        json!({"edit": "replace_text", "index": 2, "text": "shorter"}),
    );
    round_trip(&ContextEdit::Omit { index: 3 }, json!({"edit": "omit", "index": 3}));
}

#[test]
fn approvals_name_their_scope_and_give_a_reason_to_deny() {
    round_trip(&ApprovalDecision::AllowOnce, json!({"approval": "allow_once"}));
    round_trip(&ApprovalDecision::AllowSession, json!({"approval": "allow_session"}));
    round_trip(
        &ApprovalDecision::Deny("not now".into()),
        json!({"approval": "deny", "reason": "not now"}),
    );
}

#[test]
fn tool_output_flags_default_to_false() {
    round_trip(
        &ToolOutput {
            content: "done".into(),
            images: Vec::new(),
            is_error: true,
            terminate: false,
            details: None,
            usage: None,
        },
        json!({"content": "done", "isError": true, "terminate": false}),
    );
    assert_eq!(
        serde_json::from_value::<ToolOutput>(json!({"content": "done"})).unwrap(),
        ToolOutput::ok("done")
    );
}

#[test]
fn tool_output_details_are_optional_and_kept_as_given() {
    round_trip(
        &ToolOutput::ok("done").with_details(json!({"exitCode": 0, "lines": [1, 2]})),
        json!({"content": "done", "isError": false, "terminate": false, "details": {"exitCode": 0, "lines": [1, 2]}}),
    );
}

#[test]
fn tool_output_usage_is_optional_and_kept_as_given() {
    let usage = Usage {
        input: 20,
        output: 4,
        cache_read: 0,
        cache_write: 0,
        reasoning: 0,
        total_tokens: 24,
        total_cost: None,
    };
    round_trip(
        &ToolOutput::ok("done").with_usage(usage),
        json!({
            "content": "done", "isError": false, "terminate": false,
            "usage": {"input": 20, "output": 4, "cacheRead": 0, "totalTokens": 24}
        }),
    );
}

#[test]
fn tool_output_without_content_is_rejected() {
    let error = serde_json::from_value::<ToolOutput>(json!({"isError": true})).unwrap_err();

    assert!(error.to_string().contains("missing field `content`"), "{error}");
}

#[test]
fn a_tool_call_names_its_fields_as_in_messages() {
    round_trip(
        &ToolCall {
            id: "c1".into(),
            name: "bash".into(),
            arguments: Value::Null,
            arguments_error: Some("expected value".into()),
        },
        json!({"id": "c1", "name": "bash", "arguments": null, "argumentsError": "expected value"}),
    );
}

#[test]
fn the_hook_context_leaves_out_its_cancellation_token() {
    let ctx = HookContext::new(RunContext::new(
        "s1".into(),
        PathBuf::from("/srv"),
        CancellationToken::new(),
    ));

    let value = serde_json::to_value(&ctx).unwrap();

    assert_eq!(
        value,
        json!({"sessionId": "s1", "runId": ctx.run.run_id, "cwd": "/srv"})
    );
}

#[test]
fn the_hook_context_names_the_labels_and_the_actor_when_it_has_them() {
    let mut ctx = HookContext::new(RunContext::new(
        "s1".into(),
        PathBuf::from("/srv"),
        CancellationToken::new(),
    ));
    ctx.run.labels.insert("tenant".into(), "acme".into());
    ctx.run.actor = Some("alice".into());

    let value = serde_json::to_value(&ctx).unwrap();

    assert_eq!(
        value,
        json!({
            "sessionId": "s1",
            "runId": ctx.run.run_id,
            "cwd": "/srv",
            "labels": {"tenant": "acme"},
            "actor": "alice",
        })
    );
}

#[test]
fn a_request_plan_serializes_for_hook_processes() {
    let messages = vec![Message::user("go")];
    let settings = RequestSettings {
        model: "m".into(),
        reasoning: None,
    };
    let plan = RequestPlan {
        messages: &messages,
        step: 2,
        settings: &settings,
    };

    assert_eq!(
        serde_json::to_value(plan).unwrap(),
        json!({"messages": serde_json::to_value(&messages).unwrap(), "step": 2, "settings": {"model": "m"}})
    );
}

#[test]
fn a_finished_step_serializes_for_hook_processes() {
    let response = AssistantMessage::new("p", "m", StopReason::Stop, Vec::new());
    let messages = vec![Message::user("go")];
    let finished = FinishedStep {
        response: &response,
        messages: &messages,
        step: 2,
        answer_continuations: 1,
        remaining_model_requests: Some(8),
        disposition: StepDisposition::Stop,
    };

    let value = serde_json::to_value(&finished).unwrap();

    assert_eq!(value["response"], serde_json::to_value(&response).unwrap());
    assert_eq!(value["messages"], serde_json::to_value(&messages).unwrap());
    assert_eq!(
        (
            &value["step"],
            &value["answerContinuations"],
            &value["remainingModelRequests"],
            &value["disposition"]
        ),
        (&json!(2), &json!(1), &json!(8), &json!("stop"))
    );
}
