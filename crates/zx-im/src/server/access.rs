//! 谁可以使用服务端：它在其中回答的聊天，以及其点击能决定审批的用户，
//! 宿主可以在服务端运行期间替换（[`Access`]）。

use std::sync::{Arc, Mutex};

use zx_util::sync::lock;

use crate::{ChatId, UserId};

/// 各名单，每项连同它的平台。都很短，查找时逐个比较。
#[derive(Default)]
struct Lists {
    served_chats: Vec<(String, ChatId)>,
    approvers: Vec<(String, UserId)>,
}

/// 谁可以使用服务端（[`ServerConfig::access`]）：它在其中回答的聊天，以及在没有自己审批人的聊天里
/// 其点击能决定审批的用户。它的克隆共用这些名单：宿主留一份，在服务端运行前和运行中替换它们
/// （[`replace`](Self::replace)）。
///
/// [`ServerConfig::access`]: super::ServerConfig::access
#[derive(Clone, Default)]
pub struct Access(Arc<Mutex<Lists>>);

impl Access {
    /// 在 `served_chats` 中回答，接受 `approvers` 的点击，都按平台区分。来自其他聊天的消息只得到
    /// [`Replies::unauthorized`]；其他人点击只得到 [`Replies::not_approver`]，不决定任何事。
    ///
    /// [`Replies::unauthorized`]: super::Replies::unauthorized
    /// [`Replies::not_approver`]: super::Replies::not_approver
    pub fn new(served_chats: Vec<(String, ChatId)>, approvers: Vec<(String, UserId)>) -> Self {
        let access = Self::default();
        access.replace(served_chats, approvers);
        access
    }

    /// 从现在起在 `served_chats` 中回答，接受 `approvers` 的点击，取代此前的名单。正在运行的工作继续。
    /// 聊天自己的设置（[`ServerConfig::chats`]）保持创建服务端时的样子，也不对照新名单检查：
    /// 不再服务的聊天，其设置在之后的名单重新服务它之前不会用到。
    /// 新名单开始服务的聊天按那些设置服务，没有设置的就按没有自己设置的聊天服务：
    /// 配置给它另一套设置的宿主，要等重新创建服务端时才把它放进名单，程序 `zx-im` 就是这样做的。
    ///
    /// [`ServerConfig::chats`]: super::ServerConfig::chats
    pub fn replace(&self, served_chats: Vec<(String, ChatId)>, approvers: Vec<(String, UserId)>) {
        *lock(&self.0) = Lists {
            served_chats,
            approvers,
        };
    }

    /// 服务端是否在 `platform` 上的聊天 `chat` 里回答。程序也会问，用来区分哪些聊天是 im.toml
    /// 重读后新加服务的。
    pub(crate) fn serves(&self, platform: &str, chat: &ChatId) -> bool {
        let lists = lock(&self.0);
        lists
            .served_chats
            .iter()
            .any(|(on, served)| on == platform && served == chat)
    }

    /// `platform` 上的 `user` 点击能否在没有自己审批人的聊天里决定审批。
    pub(super) fn approves(&self, platform: &str, user: &UserId) -> bool {
        let lists = lock(&self.0);
        lists
            .approvers
            .iter()
            .any(|(on, approver)| on == platform && approver == user)
    }
}
