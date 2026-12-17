//! 会话的一个回合：启动它的提示词，把它的运行读到结束、将事件发给客户端，以及回答 `session/prompt`
//! 的停止原因。

use std::borrow::Cow;
use std::sync::Arc;

use agent_client_protocol::v1::schema::{ContentBlock, PromptResponse, StopReason};
use anyhow::Result;
use tokio_util::sync::CancellationToken;
use zx_agent::ai::{Image, Message};
use zx_agent::builtin::images;
use zx_agent::compaction::{self, Outcome};
use zx_agent::events::{Budget, EventKind, RunOutcome, RunReport};
use zx_agent::input::Input;
use zx_agent::{Run, Session};
use zx_app::shutdown::next_event;

use super::models::Models;
use super::updates::Updates;
use super::{permissions, usage};

/// 回合运行的内容：提示词启动的任务，或 `/compact` 启动的摘要。
pub(super) enum Running {
    Task(Run),
    Compaction(Run<compaction::Report>),
}

/// 会话的一个回合：对话，以及它向之报告、向之询问的客户端。
pub(super) struct Turn {
    session: Session,
    /// 客户端与它所知道的会话，以及客户端能展示什么。
    updates: Updates,
    /// 进程被要求停止时取消。
    stop: CancellationToken,
    /// config.toml 列出的模型，用于查每个回答所用模型的上下文窗口。
    models: Arc<Models>,
}

impl Turn {
    /// `session` 的回合，经 `updates` 向客户端报告；进程被要求停止时取消 `stop`，`models`
    /// 给出上下文窗口。
    pub(super) fn new(session: Session, updates: Updates, stop: CancellationToken, models: Arc<Models>) -> Self {
        Self {
            session,
            updates,
            stop,
            models,
        }
    }

    /// 回合 `running` 结束后对 `session/prompt` 的响应：它的停止原因或错误。摘要找不到足够旧、
    /// 可以摘要的内容时会说明这一点，因为没有别的东西能表明它运行过。发送响应之前，
    /// 先告诉客户端此刻（加上回合的工具结果或摘要之后）上下文用了多少。
    pub(super) async fn answer(mut self, running: Running) -> Result<PromptResponse> {
        let reason = match running {
            Running::Task(mut run) => {
                self.read(&mut run).await?;
                stop_reason(&run.wait().await)
            }
            Running::Compaction(mut run) => {
                self.read(&mut run).await?;
                let report = run.wait().await;
                if report.outcome == Outcome::Noop {
                    self.updates.nothing_to_compact();
                }
                compaction_stop(&report)
            }
        };
        usage::of_session(
            self.updates.cx(),
            self.updates.session_id(),
            &self.session,
            &self.models,
        );
        Ok(PromptResponse::new(reason?))
    }

    /// 把 `run` 读到结束：它的事件作为会话更新发给客户端，等待审批的调用变成权限请求。
    /// 进程被要求停止时取消运行，但仍把它读到结束。
    async fn read<T>(&mut self, run: &mut Run<T>) -> Result<()> {
        while let Some(event) = next_event(run, &self.session, &self.stop).await {
            self.updates.emit(&event);
            if let EventKind::MessageEnd {
                message: Message::Assistant(answer),
                ..
            } = &event.event
            {
                usage::after_answer(self.updates.cx(), self.updates.session_id(), answer, &self.models);
            }
            if let EventKind::ApprovalRequested {
                approval_id,
                tool_call_id,
                tool_name,
                args,
                reason,
            } = event.event
            {
                let request = permissions::Request {
                    approval_id,
                    tool_call_id,
                    tool_name,
                    args,
                    reason,
                };
                permissions::ask(self.updates.cx(), self.updates.session_id(), &self.session, request)?;
            }
        }
        Ok(())
    }
}

/// 提示词交给模型的内容：它的文本，以及适配到模型 API 限制的图片。agent 声明支持图片，
/// 不支持音频与嵌入上下文，所以客户端除了文本与所有 agent 都接受的资源链接，不会发送别的内容。
pub(super) struct Prompt {
    pub(super) text: String,
    pub(super) images: Vec<Image>,
}

impl Prompt {
    /// `blocks` 构成的提示词，图片逐个适配。有图片无法适配时提示词失败，
    /// 并用给客户端的文字说明是哪张图片以及原因。
    pub(super) async fn of(blocks: &[ContentBlock]) -> Result<Self, String> {
        let mut fitted = Vec::new();
        for block in blocks {
            if let ContentBlock::Image(image) = block {
                let number = fitted.len() + 1;
                let image = images::fit_base64(&image.data)
                    .await
                    .map_err(|reason| format!("image {number} of the prompt cannot be used: {reason}"))?;
                fitted.push(image.image);
            }
        }
        Ok(Self {
            text: prompt_text(blocks),
            images: fitted,
        })
    }

    /// 提示词是否既无文本也无图片。
    pub(super) fn is_empty(&self) -> bool {
        self.text.trim().is_empty() && self.images.is_empty()
    }

    /// 启动提示词所对应运行的输入。
    pub(super) fn into_input(self) -> Input {
        Input::User {
            text: self.text,
            images: self.images,
            actor: None,
        }
    }
}

/// 提示词的文本：它的文本块，每块一行，每个资源链接再加一行写明。
fn prompt_text(blocks: &[ContentBlock]) -> String {
    blocks
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text(text) => Some(Cow::Borrowed(text.text.as_str())),
            ContentBlock::ResourceLink(link) => Some(Cow::Owned(format!("[resource {} ({})]", link.uri, link.name))),
            // 图片与文本分开放；协议可能增加块的类别，这个枚举是 non-exhaustive 的。
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// 运行结束后如何回答 `session/prompt`。结束回合的上限有对应的停止原因；
/// 运行失败或超时则是请求错误，附运行的消息。
fn stop_reason(report: &RunReport) -> Result<StopReason> {
    match report.outcome {
        RunOutcome::Completed => Ok(StopReason::EndTurn),
        // 协议没有对应成本上限的原因；成本是为 token 支付的。
        RunOutcome::Truncated
        | RunOutcome::BudgetExhausted {
            budget: Budget::Tokens | Budget::Cost,
            ..
        } => Ok(StopReason::MaxTokens),
        RunOutcome::BudgetExhausted {
            budget: Budget::ModelRequests,
            ..
        } => Ok(StopReason::MaxTurnRequests),
        RunOutcome::Cancelled => Ok(StopReason::Cancelled),
        RunOutcome::Failed | RunOutcome::TimedOut => {
            Err(anyhow::Error::msg(report.error.clone().unwrap_or_else(|| {
                format!("the run ended with {}", report.outcome.name())
            })))
        }
    }
}

/// 摘要结束后如何回答请求它的 `/compact`；摘要失败则是请求错误，附其消息。
fn compaction_stop(report: &compaction::Report) -> Result<StopReason> {
    match report.outcome {
        Outcome::Completed | Outcome::Noop => Ok(StopReason::EndTurn),
        Outcome::Cancelled => Ok(StopReason::Cancelled),
        Outcome::Failed => Err(anyhow::Error::msg(
            report
                .error
                .clone()
                .unwrap_or_else(|| "the compaction failed".to_string()),
        )),
    }
}

#[cfg(test)]
mod tests {
    use agent_client_protocol::v1::schema::{ImageContent, ResourceLink, TextContent};
    use zx_agent::ai::Usage;

    use super::*;
    use crate::acp::protocol_error;
    use crate::test_support;

    fn report(outcome: RunOutcome, error: Option<&str>) -> RunReport {
        RunReport {
            error: error.map(str::to_string),
            ..test_support::report(outcome)
        }
    }

    /// 停止原因，或客户端收到的请求错误的消息。
    fn answer(report: &RunReport) -> Result<StopReason, String> {
        stop_reason(report).map_err(|error| protocol_error(error).message)
    }

    #[test]
    fn outcomes_map_to_stop_reasons_and_failures_to_request_errors() {
        assert_eq!(answer(&report(RunOutcome::Completed, None)), Ok(StopReason::EndTurn));
        assert_eq!(answer(&report(RunOutcome::Truncated, None)), Ok(StopReason::MaxTokens));
        let exhausted = |budget, truncated| RunOutcome::BudgetExhausted { budget, truncated };
        assert_eq!(
            answer(&report(exhausted(Budget::Tokens, false), None)),
            Ok(StopReason::MaxTokens)
        );
        // 决定结果的是哪个预算让回合停止，而不是最后一个回答是否被截断。
        assert_eq!(
            answer(&report(exhausted(Budget::ModelRequests, true), None)),
            Ok(StopReason::MaxTurnRequests)
        );
        assert_eq!(answer(&report(RunOutcome::Cancelled, None)), Ok(StopReason::Cancelled));
        assert_eq!(
            answer(&report(RunOutcome::Failed, Some("boom"))),
            Err("boom".to_string())
        );
        assert_eq!(
            answer(&report(RunOutcome::TimedOut, None)),
            Err("the run ended with timed_out".to_string())
        );
    }

    #[test]
    fn a_compaction_ends_its_turn_and_a_failed_one_is_a_request_error() {
        let ended = |outcome, error: Option<&str>| {
            let report = compaction::Report {
                outcome,
                requests: 0,
                usage: Usage::default(),
                input_bytes: 0,
                output_bytes: 0,
                entry_id: None,
                error: error.map(str::to_string),
            };
            compaction_stop(&report).map_err(|error| error.to_string())
        };
        assert_eq!(ended(Outcome::Completed, None), Ok(StopReason::EndTurn));
        assert_eq!(ended(Outcome::Noop, None), Ok(StopReason::EndTurn));
        assert_eq!(ended(Outcome::Cancelled, Some("cancelled")), Ok(StopReason::Cancelled));
        assert_eq!(
            ended(Outcome::Failed, Some("invalid summary JSON")),
            Err("invalid summary JSON".to_string())
        );
    }

    #[test]
    fn a_prompt_is_the_text_of_its_text_blocks() {
        let blocks = vec![
            ContentBlock::Text(TextContent::new("one")),
            ContentBlock::Text(TextContent::new("two")),
        ];
        assert_eq!(prompt_text(&blocks), "one\ntwo");
        assert_eq!(prompt_text(&[]), "");
    }

    /// 一个透明像素的 PNG，base64 编码。
    const ONE_PIXEL_PNG: &str =
        "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==";

    #[tokio::test]
    async fn a_prompt_takes_the_images_beside_its_text() {
        let blocks = vec![
            ContentBlock::Text(TextContent::new("what is this?")),
            ContentBlock::Image(ImageContent::new(ONE_PIXEL_PNG, "image/png")),
        ];
        let prompt = Prompt::of(&blocks).await.unwrap();
        assert_eq!(prompt.text, "what is this?");
        assert_eq!(prompt.images.len(), 1);
        assert_eq!(prompt.images[0].mime_type, "image/png");
        assert_eq!(prompt.images[0].data, ONE_PIXEL_PNG);

        let alone = Prompt::of(&[ContentBlock::Image(ImageContent::new(ONE_PIXEL_PNG, "image/png"))])
            .await
            .unwrap();
        assert!(!alone.is_empty(), "an image alone is a prompt");
        assert!(Prompt::of(&[]).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn an_image_that_cannot_be_used_fails_the_prompt_saying_which() {
        let blocks = vec![
            ContentBlock::Image(ImageContent::new(ONE_PIXEL_PNG, "image/png")),
            ContentBlock::Image(ImageContent::new("not base64!", "image/png")),
        ];
        let error = Prompt::of(&blocks).await.err().unwrap();
        assert!(
            error.starts_with("image 2 of the prompt cannot be used: the image is not valid base64"),
            "{error}"
        );
    }

    #[test]
    fn a_resource_link_in_a_prompt_reaches_the_model_as_a_line_naming_it() {
        let blocks = vec![
            ContentBlock::Text(TextContent::new("review this")),
            ContentBlock::ResourceLink(ResourceLink::new("main.rs", "file:///work/src/main.rs")),
        ];
        assert_eq!(
            prompt_text(&blocks),
            "review this\n[resource file:///work/src/main.rs (main.rs)]"
        );
    }
}
