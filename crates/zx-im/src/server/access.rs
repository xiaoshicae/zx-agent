//! 谁可以使用服务端：它在其中回答的聊天，以及其点击能决定审批的用户，
//! 宿主可以在服务端运行期间替换（[`Access`]）。

use std::collections::{HashMap, HashSet};
use std::hash::Hash;
use std::sync::{Arc, Mutex};

use zx_util::sync::lock;

use crate::{ChatId, UserId};

/// 各名单，按平台区分，供服务端查找。
struct Lists {
    served_chats: HashMap<String, HashSet<ChatId>>,
    approvers: HashMap<String, HashSet<UserId>>,
}

impl Lists {
    /// `served_chats` 与 `approvers`，按平台区分。
    fn new(served_chats: Vec<(String, ChatId)>, approvers: Vec<(String, UserId)>) -> Self {
        Self {
            served_chats: group(served_chats),
            approvers: group(approvers),
        }
    }
}

/// 宿主在这里替换谁可以使用服务端，服务端运行前和运行中都可以（[`Server::access`]）：
/// 它在其中回答的聊天，以及在没有自己审批人的聊天里其点击能决定审批的用户。它的克隆共用这些名单。
///
/// [`Server::access`]: super::Server::access
#[derive(Clone)]
pub struct Access(Arc<Mutex<Lists>>);

impl Access {
    pub(super) fn new(served_chats: Vec<(String, ChatId)>, approvers: Vec<(String, UserId)>) -> Self {
        Self(Arc::new(Mutex::new(Lists::new(served_chats, approvers))))
    }

    /// 从现在起在 `served_chats` 中回答，接受 `approvers` 的点击，取代此前的名单，格式与
    /// [`ServerConfig::served_chats`] 和 [`ServerConfig::approvers`] 相同。正在运行的工作继续。
    /// 来自不再服务的聊天的消息得到 [`Replies::unauthorized`]，不再在名单中的用户点击不决定任何事。
    /// 聊天自己的设置（[`ServerConfig::chats`]）保持创建服务端时的样子，也不对照新名单检查：
    /// 不再服务的聊天，其设置在之后的名单重新服务它之前不会用到。
    /// 新名单开始服务的聊天按那些设置服务，没有设置的就按没有自己设置的聊天服务：
    /// 配置给它另一套设置的宿主，要等重新创建服务端时才把它放进名单，程序 `zx-im` 就是这样做的。
    ///
    /// [`ServerConfig::served_chats`]: super::ServerConfig::served_chats
    /// [`ServerConfig::approvers`]: super::ServerConfig::approvers
    /// [`ServerConfig::chats`]: super::ServerConfig::chats
    /// [`Replies::unauthorized`]: super::Replies::unauthorized
    pub fn replace(&self, served_chats: Vec<(String, ChatId)>, approvers: Vec<(String, UserId)>) {
        let lists = Lists::new(served_chats, approvers);
        *lock(&self.0) = lists;
    }

    /// 服务端是否在 `platform` 上的聊天 `chat` 里回答。程序也会问，用来区分哪些聊天是 im.toml
    /// 重读后新加服务的。
    pub(crate) fn serves(&self, platform: &str, chat: &ChatId) -> bool {
        lock(&self.0)
            .served_chats
            .get(platform)
            .is_some_and(|chats| chats.contains(chat))
    }

    /// `platform` 上的 `user` 点击能否在没有自己审批人的聊天里决定审批。
    pub(super) fn approves(&self, platform: &str, user: &UserId) -> bool {
        lock(&self.0)
            .approvers
            .get(platform)
            .is_some_and(|users| users.contains(user))
    }
}

/// 按平台区分的 `pairs`。
fn group<T: Eq + Hash>(pairs: Vec<(String, T)>) -> HashMap<String, HashSet<T>> {
    let mut grouped: HashMap<String, HashSet<T>> = HashMap::new();
    for (platform, item) in pairs {
        grouped.entry(platform).or_default().insert(item);
    }
    grouped
}
