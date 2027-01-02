//! 人在聊天里设下、删除之前一直有效的东西的存取（[`ChatStore`]），常驻任务与笔记共用。
//!
//! 每一个是 backlog 里的一个事件，从设下到删除一直待处理，所以重启之后还在。

use std::collections::BTreeMap;
use std::sync::Arc;

use serde::Serialize;
use tokio::sync::{Mutex, MutexGuard};
use zx_util::random::random_u64;

use super::timed;
use crate::{Backlog, ChatId, EventKey, Kept, On};

/// 属于一个聊天的一个东西。
pub(super) trait ChatItem: Clone + Serialize {
    /// 对模型与运维人员的称呼，也是它在 backlog 里的 ID 的开头。
    const WHAT: &'static str;
    /// 一个聊天里最多有多少个。
    const MAX_IN_CHAT: usize;

    /// 人与模型对它的称呼，在服务端中唯一。
    fn id(&self) -> &str;

    fn chat(&self) -> On<ChatId>;
}

/// 服务端全部聊天里的 `T`。
pub(super) struct ChatStore<T> {
    backlog: Arc<dyn Backlog>,
    /// 按 ID。写入 backlog 期间一直锁着，所以两处改动不会互相覆盖。
    all: Mutex<BTreeMap<String, T>>,
}

impl<T: ChatItem> ChatStore<T> {
    /// 存在 `backlog` 中；早先的由服务端启动时读出（[`load`](Self::load)）。
    pub(super) fn new(backlog: Arc<dyn Backlog>) -> Self {
        Self {
            backlog,
            all: Mutex::default(),
        }
    }

    /// 在聊天 `chat` 里设下 `make` 以新的 ID 做出的那个。错误写给模型看。
    pub(super) async fn add(&self, chat: &On<ChatId>, make: impl FnOnce(String) -> T) -> Result<T, String> {
        let mut all = self.all.lock().await;
        if in_chat(&all, chat).count() >= T::MAX_IN_CHAT {
            return Err(format!(
                "this chat has {} {}s already; delete one first",
                T::MAX_IN_CHAT,
                T::WHAT
            ));
        }
        let item = make(new_id(&all));
        let (key, record) = (key(&item), record(&item));
        let keep = self.backlog.keep(&key, &record);
        match timed(&format!("keep the {}", T::WHAT), keep).await? {
            Kept::New => {}
            Kept::Again => {
                return Err(format!("cannot keep the {}: its id is taken; try again", T::WHAT));
            }
        }
        all.insert(item.id().to_string(), item.clone());
        Ok(item)
    }

    /// 以 `change` 改动聊天 `chat` 里的 `id`，返回它改动后的样子。
    pub(super) async fn change(
        &self,
        chat: &On<ChatId>,
        id: &str,
        change: impl FnOnce(&mut T) -> Result<(), String>,
    ) -> Result<T, String> {
        let mut all = self.all.lock().await;
        let item = find(&mut all, chat, id)?;
        let mut changed = item.clone();
        change(&mut changed)?;
        self.amend(&changed).await?;
        *item = changed.clone();
        Ok(changed)
    }

    /// 删除聊天 `chat` 里的 `id`，返回它原来的样子。
    pub(super) async fn delete(&self, chat: &On<ChatId>, id: &str) -> Result<T, String> {
        let mut all = self.all.lock().await;
        let item = find(&mut all, chat, id)?.clone();
        let key = key(&item);
        let delete = self.backlog.complete(&key);
        timed(&format!("delete the {}", T::WHAT), delete).await?;
        all.remove(id);
        Ok(item)
    }

    /// 聊天 `chat` 里的，按 ID。
    pub(super) async fn in_chat(&self, chat: &On<ChatId>) -> Vec<T> {
        in_chat(&*self.all.lock().await, chat).cloned().collect()
    }

    /// 登记早先的进程留在 backlog 里的 `item`。
    pub(super) async fn load(&self, item: T) {
        self.all.lock().await.insert(item.id().to_string(), item);
    }

    /// 全部的，持有期间别处改动不了。在这里改了的，要用 [`amend`](Self::amend) 存下。
    pub(super) async fn lock(&self) -> MutexGuard<'_, BTreeMap<String, T>> {
        self.all.lock().await
    }

    /// 去掉 `all`（[`lock`](Self::lock)）中已经没有用的 `id`。没能从 backlog 去掉时返回原因，重启后它还在。
    pub(super) async fn retire(&self, all: &mut BTreeMap<String, T>, id: &str) -> Result<(), String> {
        let Some(item) = all.remove(id) else {
            return Ok(());
        };
        let key = key(&item);
        timed(&format!("delete the {}", T::WHAT), self.backlog.complete(&key)).await
    }

    /// 存下 `item` 现在的样子。
    pub(super) async fn amend(&self, item: &T) -> Result<(), String> {
        let act = format!("keep the change of {} {}", T::WHAT, item.id());
        timed(&act, self.backlog.amend(&key(item), &record(item))).await
    }
}

fn key<T: ChatItem>(item: &T) -> EventKey {
    let On { platform, id } = item.chat();
    EventKey {
        platform,
        chat: id,
        event: format!("{}:{}", T::WHAT, item.id()),
    }
}

fn record<T: ChatItem>(item: &T) -> String {
    serde_json::to_string(item).expect("strings and numbers always encode as JSON")
}

fn in_chat<'a, T: ChatItem>(all: &'a BTreeMap<String, T>, chat: &'a On<ChatId>) -> impl Iterator<Item = &'a T> {
    all.values().filter(|item| item.chat() == *chat)
}

/// 聊天 `chat` 里的 `id`；别的聊天里的当作没有，错误写给模型看。
fn find<'a, T: ChatItem>(all: &'a mut BTreeMap<String, T>, chat: &On<ChatId>, id: &str) -> Result<&'a mut T, String> {
    all.get_mut(id)
        .filter(|item| item.chat() == *chat)
        .ok_or_else(|| format!("this chat has no {} {id:?}", T::WHAT))
}

/// `all` 中还没有的 ID，短得人能照着打。
fn new_id<T>(all: &BTreeMap<String, T>) -> String {
    loop {
        let id = format!("{:06x}", random_u64() >> 40);
        if !all.contains_key(&id) {
            return id;
        }
    }
}
