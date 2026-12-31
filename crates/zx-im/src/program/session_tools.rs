//! 每个对话的会话自己的工具，作用于会话标签所指的那个对话。
//!
//! - `send_file`：把文件发到对话中
//! - `mention_agent`：在线程里 @ 一个同伴，把工作交给它或问它
//! - `test_support`（只在测试时编译）：各工具的测试共用的通道、对话与同伴

mod mention_agent;
mod send_file;
#[cfg(test)]
mod test_support;

use std::collections::HashMap;
use std::sync::Arc;

use zx_app::SessionTools;
use zx_core::tools::Tool;
use zx_core::transcript::TranscriptHeader;

use self::mention_agent::{MENTION_AGENT, MentionAgent};
use self::send_file::{SEND_FILE, SendFile};
use crate::{ImChannel, Peer, SessionKey};

/// 为 `channels` 上对话的每个会话制作工具。
pub(super) struct ConversationTools {
    /// 按平台区分。
    channels: HashMap<String, Arc<dyn ImChannel>>,
    peers: Vec<Peer>,
}

impl ConversationTools {
    pub(super) fn new(channels: &[Arc<dyn ImChannel>], peers: Vec<Peer>) -> Self {
        let channels = channels
            .iter()
            .map(|channel| (channel.platform().to_string(), Arc::clone(channel)))
            .collect();
        Self { channels, peers }
    }
}

impl SessionTools for ConversationTools {
    fn names(&self) -> Vec<String> {
        vec![SEND_FILE.into(), MENTION_AGENT.into()]
    }

    /// 某个通道上对话的会话得到 `send_file`；对话是线程、平台上有同伴时还有 `mention_agent`，
    /// 因为私聊里没有别的 agent。其他会话什么也没有。
    fn tools(&self, header: &TranscriptHeader) -> Vec<Arc<dyn Tool>> {
        let Some(key) = SessionKey::of_labels(&header.labels) else {
            return Vec::new();
        };
        let Some(channel) = self.channels.get(&key.platform) else {
            return Vec::new();
        };
        let mut tools: Vec<Arc<dyn Tool>> = vec![Arc::new(SendFile {
            channel: Arc::clone(channel),
            to: key.at.clone(),
        })];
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
    use crate::{ChatId, Destination, On, ThreadId, UserId};

    /// `platform` 上 C1 中 `thread` 的会话得到的工具的名字；slack 上的同伴为 `peers`。
    fn offered(platform: &str, thread: Option<&str>, peers: Vec<Peer>) -> Vec<String> {
        let channel: Arc<dyn ImChannel> = Arc::new(Posting::default());
        let mut header = TranscriptHeader::new(Path::new("/w"));
        header.labels = SessionKey {
            platform: platform.into(),
            at: Destination {
                chat: ChatId("C1".into()),
                thread: thread.map(|id| ThreadId(id.into())),
            },
        }
        .labels();
        let tools = ConversationTools::new(&[channel], peers).tools(&header);
        tools.iter().map(|tool| tool.name().to_string()).collect()
    }

    #[test]
    fn the_sessions_of_conversations_can_send_files_and_no_other_session_can() {
        assert_eq!(offered("slack", Some("t1"), Vec::new()), ["send_file"]);
        assert_eq!(offered("slack", None, Vec::new()), ["send_file"]);
        assert!(offered("teams", Some("t1"), Vec::new()).is_empty());
        let channel: Arc<dyn ImChannel> = Arc::new(Posting::default());
        let unlabelled = TranscriptHeader::new(Path::new("/w"));
        assert!(
            ConversationTools::new(&[channel], Vec::new())
                .tools(&unlabelled)
                .is_empty()
        );
    }

    #[test]
    fn other_agents_can_be_mentioned_in_the_threads_of_their_platform() {
        let reviewer = vec![peer("U2", "reviewer")];
        assert_eq!(
            offered("slack", Some("t1"), reviewer.clone()),
            ["send_file", "mention_agent"]
        );
        assert_eq!(offered("slack", None, reviewer.clone()), ["send_file"]);
        let elsewhere = Peer {
            user: On::new("teams", UserId("U2".into())),
            ..peer("U2", "reviewer")
        };
        assert_eq!(offered("slack", Some("t1"), vec![elsewhere]), ["send_file"]);
    }

    #[test]
    fn an_agent_file_can_name_both_tools_whatever_a_session_gets() {
        assert_eq!(
            ConversationTools::new(&[], Vec::new()).names(),
            ["send_file", "mention_agent"]
        );
    }
}
