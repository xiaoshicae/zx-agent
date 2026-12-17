//! 把审批转成 `session/request_permission`：客户端以提供的某个选项回答，取消回合后则回答
//! `cancelled`。

use agent_client_protocol::v1::ConnectionTo;
use agent_client_protocol::v1::schema::{
    PermissionOption, PermissionOptionKind, RequestPermissionOutcome, RequestPermissionRequest, SessionId,
    ToolCallContent, ToolCallId, ToolCallStatus, ToolCallUpdate, ToolCallUpdateFields,
};
use agent_client_protocol::{Client, Error};
use serde_json::Value;
use zx_agent::Session;
use zx_agent::policy::ApprovalDecision;

use super::tool_kind;
use crate::render::call_label;

/// 每个权限请求提供的选项 ID，按显示顺序排列。
const ALLOW_ONCE: &str = "allow-once";
const ALLOW_SESSION: &str = "allow-session";
const REJECT_ONCE: &str = "reject-once";

/// 等待审批的调用，即运行所宣告的那个。
pub(super) struct Request {
    /// 请求在运行中的 ID，回答里会指明它。
    pub(super) approval_id: String,
    pub(super) tool_call_id: String,
    pub(super) tool_name: String,
    /// 调用将要使用的参数。
    pub(super) args: Value,
    /// 调用为什么要询问，例如是什么让一条命令不能自动批准。
    pub(super) reason: String,
}

/// 请客户端审批会话 `session_id` 的 `request`，以询问的原因作为调用的内容，调用结束后由其结果替换。
/// 客户端的回答不论何时到来，都由一个单独的任务交给 `session`：在此期间回合继续被读取，
/// 所以它的超时与取消立即生效。运行已不再等待的请求，回答了也不会改变什么。
pub(super) fn ask(
    cx: &ConnectionTo<Client>,
    session_id: &SessionId,
    session: &Session,
    request: Request,
) -> Result<(), Error> {
    let fields = ToolCallUpdateFields::new()
        .title(call_label(&request.tool_name, &request.args))
        .kind(tool_kind(&request.tool_name))
        .status(ToolCallStatus::Pending)
        .raw_input(request.args)
        .content(vec![ToolCallContent::from(request.reason)]);
    let options = vec![
        PermissionOption::new(ALLOW_ONCE, "Allow once", PermissionOptionKind::AllowOnce),
        PermissionOption::new(
            ALLOW_SESSION,
            "Allow identical calls in this session",
            PermissionOptionKind::AllowAlways,
        ),
        PermissionOption::new(REJECT_ONCE, "Reject", PermissionOptionKind::RejectOnce),
    ];
    let permission = RequestPermissionRequest::new(
        session_id.clone(),
        ToolCallUpdate::new(ToolCallId::new(request.tool_call_id.as_str()), fields),
        options,
    );
    let (session, approval_id) = (session.clone(), request.approval_id);
    cx.spawn({
        let cx = cx.clone();
        async move {
            let decision = match cx.send_request(permission).block_task().await {
                Ok(response) => decision(&response.outcome),
                Err(error) => ApprovalDecision::Deny(format!("the permission request failed: {error}")),
            };
            // 运行可能已不再等待：已超时，或回合被取消。
            drop(session.resolve_approval(&approval_id, decision));
            Ok(())
        }
    })
}

/// 客户端的回答对调用意味着什么。
fn decision(outcome: &RequestPermissionOutcome) -> ApprovalDecision {
    match outcome {
        RequestPermissionOutcome::Cancelled => ApprovalDecision::Deny("the client cancelled the turn".into()),
        RequestPermissionOutcome::Selected(selected) => match &*selected.option_id.0 {
            ALLOW_ONCE => ApprovalDecision::AllowOnce,
            ALLOW_SESSION => ApprovalDecision::AllowSession,
            REJECT_ONCE => ApprovalDecision::Deny("rejected by the user".into()),
            // agent 没有提供的选项同样永远不会批准调用。
            _ => ApprovalDecision::Deny("the client answered with an option it was not offered".into()),
        },
        // 协议可能增加新的结果：这个枚举是 non-exhaustive 的，未知的结果永远不会批准调用。
        _ => ApprovalDecision::Deny("the client answered with an unknown outcome".into()),
    }
}
