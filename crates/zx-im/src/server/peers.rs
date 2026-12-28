//! 同伴：与本服务端的 agent 在同一些线程里工作、可以互相 @ 的其他 agent，以及会话记录里与它们的往来。
//!
//! 往来不另外保存：会话记录里已有每条提示词是谁发的、听到的话是不是人说的，以及工具 @ 过谁，
//! 所以重启之后、会话释放又打开之后，读出的结果都一样。

use std::collections::HashSet;

use serde_json::{Value, json};
use zx_ai::{Message, StopReason};
use zx_core::Session;
use zx_core::transcript::{Entry, EntryKind};

use super::talk::said_by_a_person;
use super::timed;
use crate::{Destination, ImChannel, UserId};

/// 工具结果的 `details` 中写明它 @ 了谁的键。
const MENTIONED: &str = "mentioned";

/// 另一个 agent：在平台上是另一个机器人，有自己的进程、凭据与会话，与本服务端的 agent
/// 可以互相 @（[`ServerConfig::peers`](super::ServerConfig::peers)）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Peer {
    pub platform: String,
    /// 它在平台上的用户 ID：它以此发消息，别人以此 @ 它。
    pub user: UserId,
    /// 本服务端的 agent 对它的称呼，也写在它的消息前面，代替平台给的名字。
    pub name: String,
    /// 它负责什么，供 agent 判断把什么交给它。
    pub description: String,
}

impl Peer {
    /// 工具 @ 了这个同伴后，放进其结果 [`details`](zx_core::tools::ToolOutput::details) 的内容：
    /// 服务端由此知道 agent 在等它，它接着发来的是答复，不必再回答。
    pub fn mention_details(&self) -> Value {
        json!({MENTIONED: self.user.0})
    }
}

/// 拒绝不能用的 `peers`：名字、说明或用户为空，或者同一个平台上有两个同伴的用户或名字相同。
pub(crate) fn check(peers: &[Peer]) -> Result<(), String> {
    let mut seen = HashSet::new();
    for peer in peers {
        let Peer {
            platform,
            user,
            name,
            description,
        } = peer;
        for (what, text) in [("user", &user.0), ("name", name), ("description", description)] {
            if text.trim().is_empty() {
                return Err(format!("the peer {platform}:{user} has an empty {what}"));
            }
        }
        for (what, text) in [("user", &user.0), ("name", name)] {
            if !seen.insert((platform, what, text)) {
                return Err(format!("more than one peer on {platform} has the {what} {text:?}"));
            }
        }
    }
    Ok(())
}

/// 在 `to` 说 `text` 并 @ `user`：一条消息放不下时逐条发出，@ 在最后一条里，对方被叫到时全文都已经在那里。
/// 每条各有时限（[`timed`]），错误把整件事称作 `act`。
pub(crate) async fn mention(
    channel: &dyn ImChannel,
    to: &Destination,
    user: &UserId,
    act: &str,
    mut text: &str,
) -> Result<(), String> {
    loop {
        let (first, rest) = channel.split(text);
        if rest.is_empty() {
            return timed(act, channel.mention(to, user, first)).await;
        }
        timed(act, channel.send(to, first)).await?;
        text = rest;
    }
}

/// 到此刻为止，会话记录里与同伴的往来。
#[derive(Default)]
pub(super) struct Exchange {
    /// 最近一次有人说话之后，接下的同伴消息数。
    pub(super) turns: usize,
    /// agent 提了问、还没有答复的同伴，每个提问记一次：连问两次，就会有两个答复。
    awaited: Vec<String>,
    /// 提了问、agent 还没有回答的同伴：这时 @ 它就是回答，不是提问。
    owed: HashSet<String>,
    /// 读了多少个条目。
    entries: usize,
}

impl Exchange {
    /// `session` 中的往来；`is_peer` 说明一条消息的发送者是不是同伴。
    pub(super) fn of(session: &Session, is_peer: impl Fn(&str) -> bool) -> Self {
        // 读不到记录的会话已经关闭：接下来的运行会失败，并说明原因。
        session
            .with_transcript(|transcript| Self::read(transcript.entries(), is_peer))
            .unwrap_or_default()
    }

    fn read(entries: &[Entry], is_peer: impl Fn(&str) -> bool) -> Self {
        let mut exchange = Self {
            entries: entries.len(),
            ..Self::default()
        };
        for fact in entries.iter().filter_map(fact) {
            match fact {
                Fact::Took(user) if is_peer(user) => {
                    exchange.turns += 1;
                    if let Some(asked) = exchange.awaited.iter().position(|peer| peer == user) {
                        exchange.awaited.swap_remove(asked);
                    } else {
                        exchange.owed.insert(user.to_string());
                    }
                }
                Fact::Took(_) | Fact::HeardAPerson => exchange.turns = 0,
                Fact::Mentioned(user) => {
                    if !exchange.owed.remove(user) {
                        exchange.awaited.push(user.to_string());
                    }
                }
                Fact::Answered => exchange.owed.clear(),
            }
        }
        exchange
    }

    /// 同伴 `user` 接着发来的消息是提问时的提问者；agent 在等它时为 `None`：那是答复，不用再回答。
    pub(super) fn asker(&self, user: UserId) -> Option<Asker> {
        let since = self.entries;
        (!self.awaited.contains(&user.0)).then_some(Asker { user, since })
    }
}

/// 提了问、正由一次运行回答的同伴：运行的回答要 @ 它。
pub(super) struct Asker {
    pub(super) user: UserId,
    /// 运行开始之前会话已有的条目数。
    since: usize,
}

impl Asker {
    /// 在 `session` 中运行时，agent 是否已经用工具 @ 过它：那就是给它的回答，不再 @ 一次。
    pub(super) fn mentioned_in(&self, session: &Session) -> bool {
        let mentioned = session.with_transcript(|transcript| {
            let run = transcript.entries().iter().skip(self.since);
            run.filter_map(fact)
                .any(|fact| matches!(fact, Fact::Mentioned(user) if user == self.user.0))
        });
        // 读不到记录的会话已经关闭：对方多收到一次 @，总比一直等着好。
        mentioned.unwrap_or(false)
    }
}

/// 会话的一个条目对往来意味着什么。
enum Fact<'a> {
    /// 接下了这个用户的消息，作为提示词或插话。
    Took(&'a str),
    /// 听到有人说话，没有回答。
    HeardAPerson,
    /// 工具 @ 了这个用户（[`Peer::mention_details`]）。
    Mentioned(&'a str),
    /// 模型写完了一个回答。
    Answered,
}

/// `entry` 对往来意味着什么；与往来无关时为 `None`。
fn fact(entry: &Entry) -> Option<Fact<'_>> {
    match &entry.kind {
        EntryKind::Message(entry) => match &entry.message {
            Message::User(_) => entry.actor.as_deref().map(Fact::Took),
            Message::Assistant(answer) => match answer.stop_reason {
                StopReason::Stop | StopReason::Length => Some(Fact::Answered),
                StopReason::ToolUse | StopReason::Error | StopReason::Aborted => None,
            },
            Message::ToolResult(result) => {
                let user = result.details.as_ref()?.get(MENTIONED)?;
                user.as_str().map(Fact::Mentioned)
            }
            Message::System(_) => None,
        },
        EntryKind::CustomMessage(message) => said_by_a_person(message).then_some(Fact::HeardAPerson),
        EntryKind::ContextEdit(_)
        | EntryKind::CompactionStarted(_)
        | EntryKind::Compaction(_)
        | EntryKind::CompactionFailed(_)
        | EntryKind::RequestConfig { .. }
        | EntryKind::RequestStarted(_)
        | EntryKind::ToolCallStarted(_)
        | EntryKind::Custom(_)
        | EntryKind::Name { .. } => None,
    }
}
