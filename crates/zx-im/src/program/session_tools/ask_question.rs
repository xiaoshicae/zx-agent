//! `ask_question`：在对话里请人做选择的工具。问题连同各个选项的按钮发出后，运行就此结束，不占着名额等人；
//! 选中的那一项作为一条新消息到来，与人写的一样。

use std::collections::HashSet;
use std::sync::Arc;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use zx_app::builtin::tools::unless_cancelled;
use zx_core::tools::{ToolContext, ToolOutput, TypedTool};

use crate::server::{question_details, timed};
use crate::{Destination, ImChannel};

pub(super) const ASK_QUESTION: &str = "ask_question";

/// 一个问题可以有几个选项：一个不成选择，太多了看不过来。
const MIN_OPTIONS: usize = 2;
const MAX_OPTIONS: usize = 4;
/// 一个选项的最大字符数：Slack 按钮的文字至多 75 个（Block Kit，button element）。
const MAX_OPTION_CHARS: usize = 75;

/// 在 `channel` 上的 `to` 提问。
pub(super) struct AskQuestion {
    pub(super) channel: Arc<dyn ImChannel>,
    pub(super) to: Destination,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Args {
    question: String,
    options: Vec<String>,
}

#[async_trait]
impl TypedTool for AskQuestion {
    type Args = Args;

    fn name(&self) -> &str {
        ASK_QUESTION
    }

    fn description(&self) -> String {
        format!(
            "Ask the people here to choose, when you cannot go on without a decision that is theirs to make. \
             The question is posted with a button for each option, {MIN_OPTIONS} to {MAX_OPTIONS} of them, and \
             your work ends there: call it alone, once everything else is done. What they choose, or write \
             instead, comes later as a new message to you. Put into the question all that is needed to decide: \
             what you found, what each option leads to, and which one you would take. Do not ask what you can \
             find out yourself. A choice says what people want; it does not replace the approval of a tool call."
        )
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "question": {
                    "type": "string",
                    "description": "The question, complete on its own, in the language people use here. Markdown.",
                },
                "options": {
                    "type": "array",
                    "items": {"type": "string", "maxLength": MAX_OPTION_CHARS},
                    "minItems": MIN_OPTIONS,
                    "maxItems": MAX_OPTIONS,
                    "description": "What people can choose, each in a few words; the one you would take first.",
                },
            },
            "required": ["question", "options"],
            "additionalProperties": false,
        })
    }

    fn check(&self, Args { question, options }: &Args) -> Result<(), String> {
        let (_, rest) = self.channel.split(question);
        if question.trim().is_empty() {
            return Err("question is empty".into());
        }
        if !rest.is_empty() {
            return Err("question is too long for one message: shorten it".into());
        }
        if !(MIN_OPTIONS..=MAX_OPTIONS).contains(&options.len()) {
            return Err(format!("give {MIN_OPTIONS} to {MAX_OPTIONS} options"));
        }
        let mut seen = HashSet::new();
        for option in options {
            if option.trim().is_empty() || option.chars().count() > MAX_OPTION_CHARS {
                return Err(format!(
                    "the option {option:?} does not have 1 to {MAX_OPTION_CHARS} characters"
                ));
            }
            if !seen.insert(option) {
                return Err(format!("the option {option:?} is there twice"));
            }
        }
        Ok(())
    }

    async fn run(&self, Args { question, options }: Args, ctx: &ToolContext) -> Result<ToolOutput, String> {
        let asked = timed("ask", self.channel.ask(&self.to, &question, &options));
        match unless_cancelled(ctx, asked).await {
            None => Err("the question was cancelled".into()),
            Some(Err(error)) => Err(error),
            Some(Ok(())) => {
                let asked = "Asked. What they choose will come as a new message; do not wait for it.";
                let mut output = ToolOutput::ok(asked).with_details(question_details());
                output.terminate = true;
                Ok(output)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use tokio_util::sync::CancellationToken;
    use zx_core::tools::Tool;

    use super::super::test_support::thread;
    use super::*;
    use crate::test_support::Posting;

    async fn ask(channel: &Arc<Posting>, args: Value) -> Result<ToolOutput, String> {
        let channel: Arc<dyn ImChannel> = channel.clone();
        let tool: Arc<dyn Tool> = Arc::new(AskQuestion { channel, to: thread() });
        let ctx = ToolContext::new(PathBuf::from("/w"), CancellationToken::new());
        tool.execute(args, &ctx).await
    }

    #[tokio::test]
    async fn a_question_is_posted_with_its_options_and_ends_the_run() {
        let channel = Arc::new(Posting::default());
        let output = ask(
            &channel,
            json!({"question": "Restart payment?", "options": ["Restart", "Leave it"]}),
        )
        .await
        .unwrap();
        assert!(output.terminate);
        assert_eq!(output.details, Some(question_details()));
        let options = vec!["Restart".to_string(), "Leave it".to_string()];
        assert_eq!(
            channel.questions.lock().unwrap().as_slice(),
            [(thread(), "Restart payment?".to_string(), options)]
        );
    }

    #[tokio::test]
    async fn a_question_that_cannot_be_asked_is_said_to_the_model() {
        let channel = Arc::new(Posting::default());
        let long = "x".repeat(MAX_OPTION_CHARS + 1);
        let cases = [
            (json!({"question": " ", "options": ["a", "b"]}), "question is empty"),
            (
                json!({"question": "x".repeat(5000), "options": ["a", "b"]}),
                "too long for one message",
            ),
            (json!({"question": "q", "options": ["a"]}), "give 2 to 4 options"),
            (
                json!({"question": "q", "options": ["a", "b", "c", "d", "e"]}),
                "give 2 to 4 options",
            ),
            (
                json!({"question": "q", "options": ["a", ""]}),
                "the option \"\" does not have",
            ),
            (
                json!({"question": "q", "options": ["a", long]}),
                "does not have 1 to 75 characters",
            ),
            (
                json!({"question": "q", "options": ["a", "a"]}),
                "the option \"a\" is there twice",
            ),
        ];
        for (args, expected) in cases {
            let error = ask(&channel, args.clone()).await.unwrap_err();
            assert!(error.contains(expected), "{args}: {error}");
        }
        assert!(channel.questions.lock().unwrap().is_empty());

        let refusing = Arc::new(Posting {
            refusal: Some("slack chat.postMessage: not_in_channel".into()),
            ..Posting::default()
        });
        let error = ask(&refusing, json!({"question": "q", "options": ["a", "b"]}))
            .await
            .unwrap_err();
        assert_eq!(error, "cannot ask: slack chat.postMessage: not_in_channel");
    }
}
