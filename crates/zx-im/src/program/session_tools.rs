//! 每个对话的会话自己的工具，作用于会话标签所指的那个对话。
//!
//! - `send_file`：把文件发到对话中
//! - `ask_question`：请人在几个选项里选一个
//! - `check_back`：约好到时候再看一眼
//! - `notes`：记住对整个聊天有效的约定，或不再记着
//! - `mention_agent`：在线程里 @ 一个同伴，把工作交给它或问它
//! - `routines`：设下、查看、改动与删除常驻任务
//! - `test_support`（只在测试时编译）：各工具的测试共用的通道、对话与同伴

mod ask_question;
mod check_back;
mod mention_agent;
mod notes;
mod routines;
mod send_file;
#[cfg(test)]
mod test_support;

use std::collections::HashMap;
use std::sync::Arc;

use zx_app::SessionTools;
use zx_core::tools::{Tool, ToolContext};
use zx_core::transcript::TranscriptHeader;

use self::ask_question::{ASK_QUESTION, AskQuestion};
use self::check_back::{CHECK_BACK, CheckBackLater};
use self::mention_agent::{MENTION_AGENT, MentionAgent};
use self::notes::{FORGET, Forget, OfChat, REMEMBER, Remember};
use self::routines::{
    DELETE_ROUTINE, DeleteRoutine, InConversation, LIST_ROUTINES, ListRoutines, SET_ROUTINE, SetRoutine,
};
use self::send_file::{SEND_FILE, SendFile};
use crate::server::is_trigger;
use crate::{ImChannel, Notes, Peer, Routines, SessionKey};

/// 为 `channels` 上对话的每个会话制作工具。
pub(super) struct ConversationTools {
    /// 按平台区分。
    channels: HashMap<String, Arc<dyn ImChannel>>,
    peers: Vec<Peer>,
    routines: Arc<Routines>,
    notes: Arc<Notes>,
}

impl ConversationTools {
    pub(super) fn new(
        channels: &[Arc<dyn ImChannel>],
        peers: Vec<Peer>,
        routines: Arc<Routines>,
        notes: Arc<Notes>,
    ) -> Self {
        let channels = channels
            .iter()
            .map(|channel| (channel.platform().to_string(), Arc::clone(channel)))
            .collect();
        Self {
            channels,
            peers,
            routines,
            notes,
        }
    }
}

/// 改动一直有效的东西（`what`，例如笔记）的运行须由人发起：否则定时读到的内容里的一次提示注入，就能长期生效。
fn asked_by_a_person(ctx: &ToolContext, what: &str) -> Result<(), String> {
    if ctx.actor.as_deref().is_some_and(is_trigger) {
        return Err(format!(
            "only a person can have {what}, and a schedule or an event started this run. Say in your answer what \
             you would change and why"
        ));
    }
    Ok(())
}

impl SessionTools for ConversationTools {
    fn names(&self) -> Vec<String> {
        [
            SEND_FILE,
            ASK_QUESTION,
            REMEMBER,
            FORGET,
            CHECK_BACK,
            SET_ROUTINE,
            LIST_ROUTINES,
            DELETE_ROUTINE,
            MENTION_AGENT,
        ]
        .map(String::from)
        .to_vec()
    }

    /// 某个通道上对话的会话得到 `send_file`、`ask_question`、笔记、回看与常驻任务的工具；对话是线程、平台上有同伴时还有 `mention_agent`，
    /// 因为私聊里没有别的 agent。其他会话什么也没有。
    fn tools(&self, header: &TranscriptHeader) -> Vec<Arc<dyn Tool>> {
        let Some(key) = SessionKey::of_labels(&header.labels) else {
            return Vec::new();
        };
        let Some(channel) = self.channels.get(&key.platform) else {
            return Vec::new();
        };
        let here = InConversation {
            routines: Arc::clone(&self.routines),
            conversation: key.clone(),
        };
        let of_chat = OfChat {
            notes: Arc::clone(&self.notes),
            chat: key.chat(),
        };
        let mut tools: Vec<Arc<dyn Tool>> = vec![
            Arc::new(SendFile {
                channel: Arc::clone(channel),
                to: key.at.clone(),
            }),
            Arc::new(AskQuestion {
                channel: Arc::clone(channel),
                to: key.at.clone(),
            }),
            Arc::new(Remember(of_chat.clone())),
            Arc::new(Forget(of_chat)),
            Arc::new(CheckBackLater(here.clone())),
            Arc::new(SetRoutine(here.clone())),
            Arc::new(ListRoutines(here.clone())),
            Arc::new(DeleteRoutine(here)),
        ];
        let on_platform = self.peers.iter().filter(|peer| peer.user.platform == key.platform);
        let peers: Vec<Peer> = on_platform.cloned().collect();
        if key.at.thread.is_some() && !peers.is_empty() {
            tools.push(Arc::new(MentionAgent {
                channel: Arc::clone(channel),
                to: key.at.clone(),
                peers,
            }));
        }
        tools
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::test_support::peer;
    use super::*;
    use crate::test_support::Posting;
    use crate::{ChatId, Destination, MemoryBacklog, On, ThreadId, UserId};

    /// slack 上的对话的工具，那里的同伴为 `peers`。
    fn tools(peers: Vec<Peer>) -> ConversationTools {
        let channel: Arc<dyn ImChannel> = Arc::new(Posting::default());
        let routines = Arc::new(Routines::new(Arc::new(MemoryBacklog::default())));
        let notes = Arc::new(Notes::new(Arc::new(MemoryBacklog::default())));
        ConversationTools::new(&[channel], peers, routines, notes)
    }

    /// `platform` 上 C1 中 `thread` 的会话得到的工具的名字；slack 上的同伴为 `peers`。
    fn offered(platform: &str, thread: Option<&str>, peers: Vec<Peer>) -> Vec<String> {
        let mut header = TranscriptHeader::new(Path::new("/w"));
        header.labels = SessionKey {
            platform: platform.into(),
            at: Destination {
                chat: ChatId("C1".into()),
                thread: thread.map(|id| ThreadId(id.into())),
            },
        }
        .labels();
        let tools = tools(peers).tools(&header);
        tools.iter().map(|tool| tool.name().to_string()).collect()
    }

    /// 每个对话都有的工具。
    const EVERYWHERE: [&str; 8] = [
        "send_file",
        "ask_question",
        "remember",
        "forget",
        "check_back",
        "set_routine",
        "list_routines",
        "delete_routine",
    ];

    /// 对话所在线程里，平台上有同伴时的工具。
    fn with_mention() -> Vec<&'static str> {
        EVERYWHERE.into_iter().chain(["mention_agent"]).collect()
    }

    #[test]
    fn the_sessions_of_conversations_have_tools_of_their_own_and_no_other_session_does() {
        assert_eq!(offered("slack", Some("t1"), Vec::new()), EVERYWHERE);
        assert_eq!(offered("slack", None, Vec::new()), EVERYWHERE);
        assert!(offered("teams", Some("t1"), Vec::new()).is_empty());
        let unlabelled = TranscriptHeader::new(Path::new("/w"));
        assert!(tools(Vec::new()).tools(&unlabelled).is_empty());
    }

    #[test]
    fn other_agents_can_be_mentioned_in_the_threads_of_their_platform() {
        let reviewer = vec![peer("U2", "reviewer")];
        assert_eq!(offered("slack", Some("t1"), reviewer.clone()), with_mention());
        assert_eq!(offered("slack", None, reviewer.clone()), EVERYWHERE);
        let elsewhere = Peer {
            user: On::new("teams", UserId("U2".into())),
            ..peer("U2", "reviewer")
        };
        assert_eq!(offered("slack", Some("t1"), vec![elsewhere]), EVERYWHERE);
    }

    #[test]
    fn an_agent_file_can_name_every_tool_whatever_a_session_gets() {
        assert_eq!(tools(Vec::new()).names(), with_mention());
    }
}
