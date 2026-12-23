//! 下一次运行回答什么：人的消息合在一起回答，同伴的消息各自单独回答；没有人说话时，
//! 接下的同伴消息有上限。

use std::iter;

use zx_core::Session;
use zx_core::input::{Input, PendingInput};

use crate::SenderKind;
use crate::server::outlet::Outlet;
use crate::server::peers::{Asker, Exchange};
use crate::server::talk::{Asked, said};

/// 一次运行回答的内容。
pub(super) struct Turn {
    pub(super) prompt: PendingInput,
    /// 提示词是同伴的提问时，提问的同伴。
    pub(super) asker: Option<Asker>,
    /// 留给之后的运行的同伴消息。
    pub(super) later: Vec<Asked>,
}

impl Turn {
    /// `asked` 中接下来在 `out` 的会话 `session` 里运行的内容：人的消息合成一个提示词；没有人的消息时，
    /// 是最早的一条同伴消息。没有可以运行的时为 `None`：`asked` 为空，或者没有人说话时接下的同伴消息
    /// 已到上限（[`ServerConfig::max_peer_turns`](crate::ServerConfig::max_peer_turns)）。
    pub(super) async fn next(out: &Outlet, session: &Session, asked: Vec<Asked>) -> Option<Self> {
        let by_peer = |asked: &Asked| asked.sender().is_some_and(|user| out.is_peer(user));
        let (by_peers, by_people): (Vec<Asked>, Vec<Asked>) = asked.into_iter().partition(by_peer);
        if !by_people.is_empty() {
            return Some(Self {
                prompt: Asked::joined(by_people),
                asker: None,
                later: by_peers,
            });
        }
        let mut by_peers = by_peers.into_iter();
        let first = by_peers.next()?;
        let exchange = Exchange::of(session, |user| out.is_peer(user));
        if exchange.turns >= out.shared.max_peer_turns.get() {
            pause(out, session, iter::once(first).chain(by_peers)).await;
            return None;
        }
        Some(Self {
            asker: first.sender().and_then(|user| exchange.asker(user)),
            prompt: first.0,
            later: by_peers.collect(),
        })
    }
}

/// 不回答同伴的消息 `asked`：写进 `session`，供有人让对话继续时使用，并在对话中说明在等人。
async fn pause(out: &Outlet, session: &Session, asked: impl Iterator<Item = Asked>) {
    for Asked(pending) in asked {
        let (input, hold) = pending.into_parts();
        // 图片不留：听到的话在会话记录里只有文字。
        if let Input::User { text, .. } = input {
            out.record(session, said(text, Some(SenderKind::Bot))).await;
        }
        drop(hold);
    }
    out.post(out.replies().peer_limit.clone()).await;
}
