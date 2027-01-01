//! 常驻任务的工具：人让 agent 在对话里设下、查看、改动与删除常驻任务。
//!
//! - `set_routine`：设下一个，或改动已有的
//! - `list_routines`：列出这个聊天里的
//! - `delete_routine`：删除一个

use std::sync::Arc;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use zx_core::tools::{Effects, ToolContext, ToolOutput, TypedTool};

use crate::SessionKey;
use crate::server::{Routine, Routines, Settings, is_trigger};

pub(super) const SET_ROUTINE: &str = "set_routine";
pub(super) const LIST_ROUTINES: &str = "list_routines";
pub(super) const DELETE_ROUTINE: &str = "delete_routine";

/// 设好之后告诉模型接下来几次到点的时刻，它由此核对自己写的 cron。
const TIMES_SHOWN: usize = 3;

/// 对话 `conversation` 的会话能做的事；查看与改动的是整个聊天的常驻任务。
#[derive(Clone)]
pub(super) struct InConversation {
    pub(super) routines: Arc<Routines>,
    pub(super) conversation: SessionKey,
}

impl InConversation {
    /// `routine` 的一行说明：称呼、何时做、在哪里做。
    fn line(&self, routine: &Routine) -> String {
        let at = &routine.conversation.at;
        let place = match &at.thread {
            _ if routine.conversation == self.conversation => "in this conversation".to_string(),
            Some(thread) => format!("in thread {}", thread.0),
            None => "in the chat itself".to_string(),
        };
        let times = routine.times().take(TIMES_SHOWN);
        let next = if routine.paused {
            "paused".to_string()
        } else {
            let times: Vec<String> = times.map(|time| routine.timetable.shown(time)).collect();
            format!("next at {}", times.join(", then "))
        };
        format!(
            "{} {:?}, cron {:?} in {}, {place}: {next}",
            routine.id,
            routine.title,
            routine.timetable.cron(),
            routine.timetable.time_zone()
        )
    }
}

/// 改动常驻任务的运行须由人发起：否则定时读到的内容里的一次提示注入，就能留下长期有效的任务。
fn asked_by_a_person(ctx: &ToolContext) -> Result<(), String> {
    if ctx.actor.as_deref().is_some_and(is_trigger) {
        return Err(
            "only a person can have a routine set up, changed or deleted, and a schedule or an event started \
             this run. Say in your answer what you would change and why"
                .into(),
        );
    }
    Ok(())
}

pub(super) struct SetRoutine(pub(super) InConversation);

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(super) struct SetArgs {
    id: Option<String>,
    title: Option<String>,
    prompt: Option<String>,
    cron: Option<String>,
    time_zone: Option<String>,
    paused: Option<bool>,
}

#[async_trait]
impl TypedTool for SetRoutine {
    type Args = SetArgs;

    fn name(&self) -> &str {
        SET_ROUTINE
    }

    fn description(&self) -> String {
        "Set up a routine: work that you do again and again at set times in this conversation, until somebody \
         stops it. Use it when a person asks for something regular, such as a check every hour or a summary \
         every morning. Each time, prompt reaches you here as a message, after what was said and found before, \
         and your answer is posted here; when nothing has changed that people should know, nothing is posted. \
         Nobody is there to approve anything then, so a call that needs approval is denied. With id, change \
         that routine: what you do not give stays as it is. Afterwards tell people when it runs next."
            .into()
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "id": {"type": "string", "description": "The routine to change; without it, a new one is set up."},
                "title": {"type": "string", "description": "A few words that say what it does."},
                "prompt": {
                    "type": "string",
                    "description": "What to do each time, complete on its own: what to look at, and what is worth telling.",
                },
                "cron": {
                    "type": "string",
                    "description": "When, as a cron expression of five fields in numbers: minute, hour, day of month, month, day of week (0 is Sunday). At most every 5 minutes.",
                },
                "timeZone": {
                    "type": "string",
                    "description": "The time zone that cron is in, by its IANA name, such as Asia/Shanghai. Ask the person when you cannot tell.",
                },
                "paused": {"type": "boolean", "description": "true stops it until it is set to false."},
            },
            "additionalProperties": false,
        })
    }

    fn check(&self, args: &SetArgs) -> Result<(), String> {
        for (what, text) in [("title", &args.title), ("prompt", &args.prompt)] {
            if text.as_ref().is_some_and(|text| text.trim().is_empty()) {
                return Err(format!("{what} is empty"));
            }
        }
        Ok(())
    }

    async fn run(&self, args: SetArgs, ctx: &ToolContext) -> Result<ToolOutput, String> {
        asked_by_a_person(ctx)?;
        let SetArgs {
            id,
            title,
            prompt,
            cron,
            time_zone,
            paused,
        } = args;
        let settings = Settings {
            title,
            prompt,
            cron,
            time_zone,
            paused,
        };
        let InConversation { routines, conversation } = &self.0;
        let routine = match id {
            Some(id) => routines.change(&conversation.chat(), &id, settings).await?,
            None => routines.create(conversation.clone(), settings).await?,
        };
        Ok(ToolOutput::ok(format!("Set routine {}", self.0.line(&routine))))
    }
}

pub(super) struct ListRoutines(pub(super) InConversation);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ListArgs {}

#[async_trait]
impl TypedTool for ListRoutines {
    type Args = ListArgs;

    fn name(&self) -> &str {
        LIST_ROUTINES
    }

    fn description(&self) -> String {
        "List the routines of this chat, whichever of its conversations they were set up in: what each does, when \
         and where. Anybody in the chat may ask to see, change or stop any of them."
            .into()
    }

    fn parameters(&self) -> Value {
        json!({"type": "object", "properties": {}, "additionalProperties": false})
    }

    fn effects(&self) -> Effects {
        Effects::ReadOnly
    }

    async fn run(&self, ListArgs {}: ListArgs, _ctx: &ToolContext) -> Result<ToolOutput, String> {
        let InConversation { routines, conversation } = &self.0;
        let routines = routines.in_chat(&conversation.chat()).await;
        if routines.is_empty() {
            return Ok(ToolOutput::ok("This chat has no routines."));
        }
        let listed: Vec<String> = routines
            .iter()
            .map(|routine| format!("- {}\n  prompt: {}", self.0.line(routine), routine.prompt))
            .collect();
        Ok(ToolOutput::ok(listed.join("\n")))
    }
}

pub(super) struct DeleteRoutine(pub(super) InConversation);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct DeleteArgs {
    id: String,
}

#[async_trait]
impl TypedTool for DeleteRoutine {
    type Args = DeleteArgs;

    fn name(&self) -> &str {
        DELETE_ROUTINE
    }

    fn description(&self) -> String {
        "Delete a routine of this chat for good. To stop one for a while, set paused with set_routine.".into()
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {"id": {"type": "string", "description": "The routine to delete."}},
            "required": ["id"],
            "additionalProperties": false,
        })
    }

    async fn run(&self, DeleteArgs { id }: DeleteArgs, ctx: &ToolContext) -> Result<ToolOutput, String> {
        asked_by_a_person(ctx)?;
        let InConversation { routines, conversation } = &self.0;
        let Routine { id, title, .. } = routines.delete(&conversation.chat(), &id).await?;
        Ok(ToolOutput::ok(format!("Deleted routine {id} {title:?}.")))
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use tokio_util::sync::CancellationToken;
    use zx_core::tools::Tool;

    use super::*;
    use crate::MemoryBacklog;
    use crate::test_support::conversation;

    /// 线程 `thread` 的会话，常驻任务与别的线程共用。
    fn here(routines: &Arc<Routines>, thread: &str) -> InConversation {
        InConversation {
            routines: Arc::clone(routines),
            conversation: conversation(thread),
        }
    }

    fn no_routines() -> Arc<Routines> {
        Arc::new(Routines::new(Arc::new(MemoryBacklog::default())))
    }

    /// 在回应 `actor` 的运行里调用 `tool`。
    async fn call(tool: impl Tool, actor: &str, args: Value) -> Result<String, String> {
        let mut ctx = ToolContext::new(PathBuf::from("/w"), CancellationToken::new());
        ctx.actor = Some(actor.into());
        tool.execute(args, &ctx).await.map(|output| output.content)
    }

    fn every_morning() -> Value {
        json!({"title": "Morning check", "prompt": "look at the cluster", "cron": "0 9 * * *", "timeZone": "Asia/Shanghai"})
    }

    #[tokio::test]
    async fn a_person_sets_up_sees_changes_and_deletes_a_routine() {
        let routines = no_routines();
        let set = call(SetRoutine(here(&routines, "t1")), "U1", every_morning())
            .await
            .unwrap();
        // 接下来几次的时刻，供模型核对。
        assert!(
            set.contains(r#""Morning check", cron "0 9 * * *" in Asia/Shanghai, in this conversation: next at "#),
            "{set}"
        );
        assert_eq!(set.matches(" 09:00 Asia/Shanghai").count(), TIMES_SHOWN, "{set}");
        let id = set.split(' ').nth(2).unwrap().to_string();

        // 在同一个聊天的另一个线程里。
        let there = || here(&routines, "t2");
        let pause = json!({"id": id, "paused": true});
        let paused = call(SetRoutine(there()), "U2", pause).await.unwrap();
        assert!(paused.ends_with("in thread t1: paused"), "{paused}");
        let listed = call(ListRoutines(there()), "U2", json!({})).await.unwrap();
        assert!(
            listed.contains(&id) && listed.contains("prompt: look at the cluster"),
            "{listed}"
        );

        let deleted = call(DeleteRoutine(there()), "U2", json!({"id": id})).await.unwrap();
        assert_eq!(deleted, format!("Deleted routine {id} \"Morning check\"."));
        let listed = call(ListRoutines(there()), "U2", json!({})).await.unwrap();
        assert_eq!(listed, "This chat has no routines.");
    }

    #[tokio::test]
    async fn a_run_that_no_person_started_can_only_look() {
        let routines = no_routines();
        call(SetRoutine(here(&routines, "t1")), "U1", every_morning())
            .await
            .unwrap();
        let id = routines.in_chat(&conversation("t1").chat()).await[0].id.clone();
        let trigger = "trigger:routine:abc";

        for refused in [
            call(SetRoutine(here(&routines, "t1")), trigger, every_morning()).await,
            call(
                SetRoutine(here(&routines, "t1")),
                trigger,
                json!({"id": id, "paused": true}),
            )
            .await,
            call(DeleteRoutine(here(&routines, "t1")), trigger, json!({"id": id})).await,
        ] {
            assert!(refused.unwrap_err().starts_with("only a person can have a routine"));
        }
        let listed = call(ListRoutines(here(&routines, "t1")), trigger, json!({}))
            .await
            .unwrap();
        assert!(listed.contains("next at"), "{listed}");
    }

    #[tokio::test]
    async fn what_the_model_gets_wrong_is_said_to_it() {
        let routines = no_routines();
        let cases = [
            (json!({"title": "x"}), "needs title, prompt, cron and timeZone"),
            (json!({"title": " "}), "title is empty"),
            (json!({"id": "abc", "paused": true}), "this chat has no routine \"abc\""),
            (json!({"every": "hour"}), "unknown field `every`"),
        ];
        for (args, expected) in cases {
            let error = call(SetRoutine(here(&routines, "t1")), "U1", args.clone())
                .await
                .unwrap_err();
            assert!(error.contains(expected), "{args}: {error}");
        }
    }
}
