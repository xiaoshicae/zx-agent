//! 下一次运行回答什么：人的消息合在一起回答，同伴的消息各自单独回答；没有人说话时，
//! 接下的同伴消息有上限。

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
}

impl Turn {
    /// 从 `asked` 中取出接下来在 `out` 的会话 `session` 里运行的内容：人的消息合成一个提示词；没有人的消息时，
    /// 是最早的一条同伴消息；其余的留在 `asked` 里。没有可以运行的时为 `None`：`asked` 为空，
    /// 或者没有人说话时接下的同伴消息已到上限（[`ServerConfig::max_peer_turns`](crate::ServerConfig::max_peer_turns)）。
    pub(super) async fn next(out: &Outlet, session: &Session, asked: &mut Vec<Asked>) -> Option<Self> {
        let by_a_person = |asked: &mut Asked| !asked.sender().is_some_and(|user| out.is_peer(user));
        let by_people: Vec<Asked> = asked.extract_if(.., by_a_person).collect();
        if !by_people.is_empty() {
            return Some(Self {
                prompt: Asked::joined(by_people),
                asker: None,
            });
        }
        if asked.is_empty() {
            return None;
        }
        let exchange = Exchange::of(session, |user| out.is_peer(user));
        if exchange.turns >= out.shared.config.max_peer_turns.get() {
            pause(out, session, std::mem::take(asked)).await;
            return None;
        }
        let first = asked.remove(0);
        Some(Self {
            asker: first.sender().and_then(|user| exchange.asker(user)),
            prompt: first.input,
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
    out.post(out.replies().peer_limit.clone()).await;
}
