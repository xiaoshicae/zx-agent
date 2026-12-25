//! 对话的工具的单元测试共用的对话与同伴。

use crate::{ChatId, Destination, Peer, ThreadId, UserId};

/// slack:C1 的线程 t1。
pub(super) fn thread() -> Destination {
    Destination {
        chat: ChatId("C1".into()),
        thread: Some(ThreadId("t1".into())),
    }
}

/// slack 上用户为 `user`、名为 `name` 的同伴。
pub(super) fn peer(user: &str, name: &str) -> Peer {
    Peer {
        platform: "slack".into(),
        user: UserId(user.into()),
        name: name.into(),
        description: format!("the work of the {name}"),
    }
}
