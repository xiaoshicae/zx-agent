//! 对话的一项工作怎样结束（[`Finished`]），以及结束后取代它状态消息的文字（[`Ending`]）。

use zx_ai::Usage;
use zx_core::compaction;
use zx_core::events::{Budget, RunOutcome, RunReport};

use crate::server::{Replies, RunEnd, RunRecord, SessionKey};

/// 运行中的对话的任务如何结束：提示词的运行，或 `/compact` 的。
pub(super) enum Finished {
    Run(RunReport),
    Compaction(compaction::Report),
}

impl Finished {
    /// 是否因为被取消而结束：被 `/cancel`、`/new` 或停机取消。
    pub(super) fn cancelled(&self) -> bool {
        match self {
            Self::Run(report) => report.outcome == RunOutcome::Cancelled,
            Self::Compaction(report) => report.outcome == compaction::Outcome::Cancelled,
        }
    }

    /// 它的各次回应的用量，包括失败的尝试与摘要的回应。
    pub(super) fn usage(&self) -> &Usage {
        match self {
            Self::Run(report) => &report.usage,
            Self::Compaction(report) => &report.usage,
        }
    }

    /// 运维人员的指标对它统计的内容：对话 `key` 的一次运行，用时 `duration_ms`。
    pub(super) fn record(&self, key: &SessionKey, duration_ms: u64) -> RunRecord {
        let (end, model_requests) = match self {
            Self::Run(report) => (RunEnd::Prompt(report.outcome), report.model_requests),
            Self::Compaction(report) => (RunEnd::Compaction(report.outcome), report.requests),
        };
        RunRecord {
            key: key.clone(),
            end,
            model_requests,
            usage: self.usage().clone(),
            duration_ms,
        }
    }
}

/// 对话中一项工作结束时的内容。
#[derive(Debug, PartialEq)]
pub(super) enum Ending {
    /// 模型的回答，运行没能把它完成时附上说明。
    Answer(String),
    /// 工作没有给出回答时的结束方式：被取消、超时、失败、没有文本，或摘要的结果。
    Notice(String),
}

/// 以 `ended` 结束的工作的结束内容：它的回答，或它为什么没有回答。
pub(super) fn ending_of(ended: Result<Finished, String>, replies: &Replies) -> Ending {
    match ended {
        Ok(Finished::Run(report)) => render(&report, replies),
        Ok(Finished::Compaction(report)) => Ending::Notice(render_compaction(&report, replies)),
        Err(error) => Ending::Notice(failure(Some(&error), replies)),
    }
}

/// 以回答 `answer` 完成的运行结束时的内容。
pub(super) fn answered(answer: &str, replies: &Replies) -> Ending {
    match answer.trim() {
        "" => Ending::Notice(replies.no_answer.clone()),
        answer => Ending::Answer(answer.to_string()),
    }
}

/// 一次运行结束时的内容。
fn render(report: &RunReport, replies: &Replies) -> Ending {
    let answer = report.final_text.trim();
    let noted = |note: &str| {
        if answer.is_empty() {
            Ending::Notice(note.to_string())
        } else {
            Ending::Answer(format!("{answer}\n\n{note}"))
        }
    };
    match report.outcome {
        RunOutcome::Completed => answered(answer, replies),
        RunOutcome::Truncated => noted(&replies.truncated),
        RunOutcome::BudgetExhausted { budget, truncated } => {
            let reached = match budget {
                Budget::ModelRequests => &replies.model_request_limit,
                Budget::Tokens => &replies.token_budget,
                Budget::Cost => &replies.cost_budget,
            };
            if truncated {
                noted(&format!("{}\n{reached}", replies.truncated))
            } else {
                noted(reached)
            }
        }
        // 会话里的最后一个回答可能属于更早的运行，所以不重复它。
        RunOutcome::TimedOut => Ending::Notice(replies.timed_out.clone()),
        RunOutcome::Cancelled => Ending::Notice(replies.cancelled.clone()),
        RunOutcome::Failed => Ending::Notice(failure(report.error.as_deref(), replies)),
    }
}

/// `/compact` 结束时替换状态消息的文字。
fn render_compaction(report: &compaction::Report, replies: &Replies) -> String {
    match report.outcome {
        compaction::Outcome::Completed => replies.compacted.clone(),
        compaction::Outcome::Noop => replies.nothing_to_compact.clone(),
        compaction::Outcome::Cancelled => replies.cancelled.clone(),
        compaction::Outcome::Failed => failure(report.error.as_deref(), replies),
    }
}

/// 说明工作失败，有 `error` 时带上它。
fn failure(error: Option<&str>, replies: &Replies) -> String {
    match error {
        Some(error) => format!("{}{error}", replies.failed),
        // 回复文案后面引出错误；没有错误时，不管回复是什么语言，都去掉它结尾的分隔符。
        None => replies
            .failed
            .trim_end_matches(|c: char| c.is_whitespace() || c == ':' || c == '\u{ff1a}')
            .to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn report(outcome: RunOutcome, final_text: &str, error: Option<&str>) -> RunReport {
        RunReport {
            outcome,
            final_text: final_text.into(),
            model_requests: 1,
            retries: 0,
            usage: Usage::default(),
            tool_usage: std::collections::BTreeMap::new(),
            denied_calls: 0,
            error: error.map(String::from),
            session_id: "session".into(),
        }
    }

    #[test]
    fn a_completed_run_posts_its_answer() {
        let replies = Replies::default();
        assert_eq!(
            render(&report(RunOutcome::Completed, " done \n", None), &replies),
            Ending::Answer("done".into())
        );
        assert_eq!(
            render(&report(RunOutcome::Completed, "", None), &replies),
            Ending::Notice(replies.no_answer.clone())
        );
    }

    #[test]
    fn an_unfinished_answer_says_why_it_stopped() {
        let replies = Replies::default();
        assert_eq!(
            render(&report(RunOutcome::Truncated, "part", None), &replies),
            Ending::Answer(format!("part\n\n{}", replies.truncated))
        );
        let exhausted = |budget, truncated| RunOutcome::BudgetExhausted { budget, truncated };
        assert_eq!(
            render(&report(exhausted(Budget::ModelRequests, false), "", None), &replies),
            Ending::Notice(replies.model_request_limit.clone())
        );
        assert_eq!(
            render(&report(exhausted(Budget::Tokens, false), "part", None), &replies),
            Ending::Answer(format!("part\n\n{}", replies.token_budget))
        );
        // 同时也被截断了：两者都要说明。
        assert_eq!(
            render(&report(exhausted(Budget::Cost, true), "part", None), &replies),
            Ending::Answer(format!("part\n\n{}\n{}", replies.truncated, replies.cost_budget))
        );
    }

    #[test]
    fn a_run_that_did_not_finish_does_not_repeat_an_earlier_answer() {
        let replies = Replies::default();
        assert_eq!(
            render(&report(RunOutcome::TimedOut, "earlier", None), &replies),
            Ending::Notice(replies.timed_out.clone())
        );
        assert_eq!(
            render(&report(RunOutcome::Cancelled, "earlier", None), &replies),
            Ending::Notice(replies.cancelled.clone())
        );
        assert_eq!(
            render(&report(RunOutcome::Failed, "earlier", Some("HTTP 500")), &replies),
            Ending::Notice(format!("{}HTTP 500", replies.failed))
        );
    }

    #[test]
    fn a_compaction_says_how_it_ended() {
        use compaction::Outcome;

        let replies = Replies::default();
        let ended = |outcome, error: Option<&str>| compaction::Report {
            outcome,
            requests: 1,
            usage: Usage::default(),
            input_bytes: 10,
            output_bytes: 5,
            entry_id: None,
            error: error.map(String::from),
        };
        let shown = |outcome, error| render_compaction(&ended(outcome, error), &replies);
        assert_eq!(shown(Outcome::Completed, None), replies.compacted);
        assert_eq!(shown(Outcome::Noop, None), replies.nothing_to_compact);
        assert_eq!(shown(Outcome::Cancelled, None), replies.cancelled);
        assert_eq!(
            shown(Outcome::Failed, Some("no summary")),
            format!("{}no summary", replies.failed)
        );
        // 没有错误时，回复不以引出错误的分隔符结尾。
        assert_eq!(shown(Outcome::Failed, None), "The run failed");
        // 被取消的摘要与被取消的运行一样说明：服务端停止时说是停机取消的。
        assert!(Finished::Compaction(ended(Outcome::Cancelled, None)).cancelled());
        assert!(!Finished::Compaction(ended(Outcome::Completed, None)).cancelled());
        assert!(Finished::Run(report(RunOutcome::Cancelled, "", None)).cancelled());
    }
}
