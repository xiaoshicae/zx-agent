//! `check_back`：说好到时候再看一眼的工具。到点时问题回到原来的对话里；查看与取消用常驻任务的工具。

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use zx_core::tools::{ToolContext, ToolOutput, TypedTool};

use super::asked_by_a_person;
use super::routines::InConversation;
use crate::server::{CheckBack, Once, checked_in_a_row, quiet_details};

pub(super) const CHECK_BACK: &str = "check_back";

/// 没给时区时，向人说起钟点用的时区。
const DEFAULT_TIME_ZONE: &str = "UTC";

pub(super) struct CheckBackLater(pub(super) InConversation);

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(super) struct Args {
    title: String,
    prompt: String,
    after_minutes: Option<u32>,
    at: Option<String>,
    time_zone: Option<String>,
}

impl Args {
    /// 给出的是什么时候。错误写给模型看。
    fn once(&self) -> Result<Once, String> {
        let time_zone = self.time_zone.as_deref();
        match (self.after_minutes, &self.at, time_zone) {
            (Some(minutes), None, _) => Once::after_minutes(minutes, time_zone.unwrap_or(DEFAULT_TIME_ZONE)),
            (None, Some(at), Some(time_zone)) => Once::at_local(at, time_zone),
            (None, Some(_), None) => Err("at needs timeZone".into()),
            (Some(_), Some(_), _) | (None, None, _) => Err("give either afterMinutes, or at with timeZone".into()),
        }
    }
}

#[async_trait]
impl TypedTool for CheckBackLater {
    type Args = Args;

    fn name(&self) -> &str {
        CHECK_BACK
    }

    fn description(&self) -> String {
        "Look at something again later, once, in this conversation. Use it when a person asks you to look later, \
         or when work that you were given goes on without you for a while, such as the build of your own change. \
         After a plain question do not set it on your own: answer, and offer it if it would help. At that time \
         prompt reaches you here as a message, and your answer is posted. Nobody is there to approve anything \
         then. For something regular use set_routine. Do not wait in a command instead. Afterwards tell people \
         when you will look. list_routines shows what is due, and delete_routine calls it off."
            .into()
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "title": {"type": "string", "description": "A few words that say what you will look at."},
                "prompt": {
                    "type": "string",
                    "description": "What to look at then, complete on its own: where, and what counts as settled.",
                },
                "afterMinutes": {"type": "integer", "minimum": 1, "description": "In how many minutes. Either this or at."},
                "at": {
                    "type": "string",
                    "description": "When, by the clock in timeZone, such as 2027-01-03T09:00. Look up the date of today first.",
                },
                "timeZone": {
                    "type": "string",
                    "description": "The time zone people here use, by its IANA name, such as Asia/Shanghai.",
                },
            },
            "required": ["title", "prompt"],
            "additionalProperties": false,
        })
    }

    fn check(&self, args: &Args) -> Result<(), String> {
        for (what, text) in [("title", &args.title), ("prompt", &args.prompt)] {
            if text.trim().is_empty() {
                return Err(format!("{what} is empty"));
            }
        }
        args.once().map(drop)
    }

    async fn run(&self, args: Args, ctx: &ToolContext) -> Result<ToolOutput, String> {
        // 回看时可以接着约，别的触发不行。
        let before = ctx.actor.as_deref().and_then(checked_in_a_row);
        if before.is_none() {
            asked_by_a_person(ctx, "you look at something again later")?;
        }
        let once = args.once()?;
        let Args { title, prompt, .. } = args;
        let again = CheckBack {
            title,
            prompt,
            once,
            in_a_row: before.map_or(0, |times| times + 1),
        };
        let InConversation { routines, conversation } = &self.0;
        let routine = routines.check_back(conversation.clone(), again).await?;
        let mut output = ToolOutput::ok(format!("Set {}", self.0.line(&routine)));
        if before.is_some() {
            // 还没有结果：没有可说的，运行就此结束。
            output = output.with_details(quiet_details());
            output.terminate = true;
        }
        Ok(output)
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Arc;

    use tokio_util::sync::CancellationToken;
    use zx_core::tools::Tool;

    use super::*;
    use crate::test_support::conversation;
    use crate::{MemoryBacklog, Routines};

    fn here() -> InConversation {
        InConversation {
            routines: Arc::new(Routines::new(Arc::new(MemoryBacklog::default()))),
            conversation: conversation("t1"),
        }
    }

    async fn call(here: &InConversation, actor: &str, args: Value) -> Result<ToolOutput, String> {
        let mut ctx = ToolContext::new(PathBuf::from("/w"), CancellationToken::new());
        ctx.actor = Some(actor.into());
        CheckBackLater(here.clone()).execute(args, &ctx).await
    }

    fn in_half_an_hour() -> Value {
        json!({"title": "payment", "prompt": "is payment running?", "afterMinutes": 30, "timeZone": "Asia/Shanghai"})
    }

    #[tokio::test]
    async fn a_person_is_told_when_it_will_be_looked_at_and_the_run_goes_on() {
        let here = here();
        let output = call(&here, "U1", in_half_an_hour()).await.unwrap();
        assert!(!output.terminate);
        let set = output.content;
        assert!(
            set.contains(r#""payment", once, in this conversation: next at "#) && set.ends_with("Asia/Shanghai"),
            "{set}"
        );
    }

    #[tokio::test]
    async fn a_look_that_found_nothing_settled_can_be_repeated_quietly_but_not_for_ever() {
        let here = here();
        let again = call(&here, "trigger:check_back:0:abc", in_half_an_hour())
            .await
            .unwrap();
        assert_eq!((again.terminate, again.details), (true, Some(quiet_details())));

        let refused = call(&here, "trigger:check_back:20:abc", in_half_an_hour()).await;
        assert!(refused.unwrap_err().starts_with("you looked 20 times in a row"));
        let refused = call(&here, "trigger:routine:abc", in_half_an_hour()).await;
        assert!(refused.unwrap_err().starts_with("only a person can have you look"));
    }

    #[tokio::test]
    async fn a_time_that_makes_no_sense_is_said_to_the_model() {
        let here = here();
        let when = |when: Value| {
            let mut args = json!({"title": "x", "prompt": "y"});
            args.as_object_mut().unwrap().extend(when.as_object().unwrap().clone());
            args
        };
        for (args, expected) in [
            (when(json!({})), "give either afterMinutes, or at"),
            (
                when(json!({"afterMinutes": 5, "at": "2099-01-01T09:00"})),
                "give either",
            ),
            (when(json!({"at": "2099-01-01T09:00"})), "at needs timeZone"),
            (
                when(json!({"at": "tomorrow", "timeZone": "UTC"})),
                "no time of day on a date",
            ),
            (
                when(json!({"at": "2020-01-01T09:00", "timeZone": "UTC"})),
                "that time has passed",
            ),
            (when(json!({"afterMinutes": 1_000_000})), "more than 90 days ahead"),
            (
                when(json!({"afterMinutes": 5, "timeZone": "Mars/Olympus"})),
                "no time zone known here",
            ),
            (
                json!({"title": " ", "prompt": "y", "afterMinutes": 5}),
                "title is empty",
            ),
        ] {
            let error = call(&here, "U1", args.clone()).await.unwrap_err();
            assert!(error.contains(expected), "{args}: {error}");
        }
    }
}
