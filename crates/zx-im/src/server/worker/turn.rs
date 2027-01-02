//! 下一次运行回答什么：人的消息合在一起回答，触发与同伴的消息各自单独回答；没有人说话时，
//! 接下的同伴消息有上限。

use zx_core::Session;
use zx_core::input::{Input, PendingInput};

use super::outlet::Outlet;
use crate::SenderKind;
use crate::server::peers::Exchange;
use crate::server::talk::{Asked, Asker, said};

/// 一次运行回答的内容。
pub(super) struct Turn {
    pub(super) prompt: PendingInput,
    pub(super) asker: Asker,
}

impl Turn {
    /// 从 `asked` 中取出接下来在 `out` 的会话 `session` 里运行的内容：人的消息合成一个提示词；没有人的消息时，
    /// 是最早的一条；其余的留在 `asked` 里。没有可以运行的时为 `None`：`asked` 为空，
    /// 或者没有人说话时接下的同伴消息已到上限（[`ServerConfig::max_peer_turns`](crate::ServerConfig::max_peer_turns)）。
    pub(super) async fn next(out: &Outlet, session: &Session, asked: &mut Vec<Asked>) -> Option<Self> {
        let by_people: Vec<Asked> = asked.extract_if(.., |asked| asked.asker.is_person()).collect();
        let asker = by_people
            .iter()
            .map(|asked| asked.asker.clone())
            .reduce(Asker::joined_by);
        if let Some(asker) = asker {
            return Some(Self {
                prompt: Asked::joined(by_people),
                asker,
            });
        }
        asked.first()?;
        let exchange = Exchange::of(session, |user| out.is_peer(user));
        if exchange.turns >= out.shared.config.max_peer_turns.get() {
            let by_peers: Vec<Asked> = asked
                .extract_if(.., |asked| matches!(asked.asker, Asker::Peer(_)))
                .collect();
            if !by_peers.is_empty() {
                pause(out, session, by_peers).await;
            }
            asked.first()?;
        }
        let Asked { input, asker, .. } = asked.remove(0);
        Some(Self {
            prompt: input,
            asker: match asker {
                // 它答复的是 agent 的提问：接下来的回答是给人的。
                Asker::Peer(peer) if !exchange.asks(&peer) => Asker::Person,
                asker => asker,
            },
        })
    }
}

/// 不回答同伴的消息 `asked`：写进 `session`，供有人让对话继续时使用，并在对话中说明在等人。
async fn pause(out: &Outlet, session: &Session, asked: Vec<Asked>) {
    for Asked { input, .. } in asked {
        let (input, hold) = input.into_parts();
        // 图片不留：听到的话在会话记录里只有文字。
        if let Input::User { text, .. } = input {
            out.record(session, said(text, Some(SenderKind::Bot))).await;
        }
        drop(hold);
    }
    out.post(&out.replies().peer_limit).await;
}
