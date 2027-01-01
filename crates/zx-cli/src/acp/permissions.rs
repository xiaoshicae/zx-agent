//! 把审批转成 `session/request_permission`：客户端以提供的某个选项回答，取消回合后则回答
//! `cancelled`。

use agent_client_protocol::Error;
use agent_client_protocol::v1::schema::{
    PermissionOption, PermissionOptionKind, RequestPermissionOutcome, RequestPermissionRequest, ToolCallContent,
    ToolCallId, ToolCallStatus, ToolCallUpdate, ToolCallUpdateFields,
};
use zx_core::Session;
use zx_core::events::ApprovalRequest;
use zx_core::policy::ApprovalDecision;

use super::tool_kind;
use super::updates::{ClientSession, whole_call};
use crate::render::call_label;

/// 每个权限请求提供的选项 ID，按显示顺序排列。
const ALLOW_ONCE: &str = "allow-once";
const ALLOW_SESSION: &str = "allow-session";
const REJECT_ONCE: &str = "reject-once";

/// 请客户端审批 `session`（客户端打开的 `client`）的 `request`。调用的内容是询问的原因，
/// 接着是完整的调用，因为标题只有它的开头；调用结束后由其结果替换。
/// 客户端的回答不论何时到来，都由一个单独的任务交给 `session`：在此期间回合继续被读取，
/// 所以它的超时与取消立即生效。运行已不再等待的请求，回答了也不会改变什么。
pub(super) fn ask(client: &ClientSession, session: &Session, request: ApprovalRequest) -> Result<(), Error> {
    let call = whole_call(&request.tool_name, &request.args);
    let fields = ToolCallUpdateFields::new()
        .title(call_label(&request.tool_name, &request.args))
        .kind(tool_kind(&request.tool_name))
        .status(ToolCallStatus::Pending)
        .raw_input(request.args)
        .content(vec![ToolCallContent::from(request.reason), call]);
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
        client.id.clone(),
        ToolCallUpdate::new(ToolCallId::new(request.tool_call_id.as_str()), fields),
        options,
    );
    let (session, approval_id) = (session.clone(), request.approval_id);
    client.cx.spawn({
        let cx = client.cx.clone();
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
