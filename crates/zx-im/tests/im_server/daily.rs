//! 一天的工作可用多少：用完之后（所有聊天合计或单个聊天），那里的消息与 `/compact` 不再启动工作，
//! 并得到说明；有用量存储时，当天从它保存的用量接着计算。

use super::*;

/// 脚本化模型一次回答的用量：输入 10、输出 5 个 token。
const ONE_ANSWER: u64 = 15;

/// 每天 `tokens` 个 token 的上限，不为零。
fn tokens(tokens: u64) -> DailyLimit {
    DailyLimit::new(Some(NonZeroU64::new(tokens).unwrap()), None).unwrap()
}

/// 群里 `tokens` 的工作计入多少。
fn in_the_group(tokens: u64) -> ChatUsage {
    ChatUsage {
        platform: PLATFORM.into(),
        chat: ChatId(CHAT.into()),
        tokens,
        cost: 0.0,
    }
}

/// 用量存储：无论问哪一天都返回 `held`，并记下被问到的日期与加入的用量。
#[derive(Default)]
struct KeptUsage {
    held: Vec<ChatUsage>,
    asked: Mutex<Vec<u64>>,
    added: Mutex<Vec<(u64, ChatUsage)>>,
}

#[async_trait]
impl UsageStore for KeptUsage {
    async fn day(&self, day: u64) -> Result<Vec<ChatUsage>, String> {
        self.asked.lock().unwrap().push(day);
        Ok(self.held.clone())
    }

    async fn add(&self, day: u64, used: &ChatUsage) -> Result<(), String> {
        self.added.lock().unwrap().push((day, used.clone()));
        Ok(())
    }
}

/// 数据库已不存在的用量存储。
struct UnreachableUsage;

#[async_trait]
impl UsageStore for UnreachableUsage {
    async fn day(&self, _day: u64) -> Result<Vec<ChatUsage>, String> {
        Err("the database is gone".into())
    }

    async fn add(&self, _day: u64, _used: &ChatUsage) -> Result<(), String> {
        Err("the database is gone".into())
    }
}

#[tokio::test]
async fn the_day_counts_on_from_what_the_usage_store_kept_and_the_work_is_added_to_it() {
    let store = Arc::new(KeptUsage {
        held: vec![in_the_group(ONE_ANSWER)],
        ..KeptUsage::default()
    });
    let mut setup = answering(vec![FauxStep::text("first")]);
    setup.config.daily = tokens(2 * ONE_ANSWER);
    setup.config.usage_store = Some(store.clone());
    let mut h = start(setup);
    h.say("m1", None, "hello").await;
    h.answered(&thread("m1"), "first").await;

    // 之前的进程已用掉当天的一半：加上这次回答就用完了。
    h.say("m2", None, "again").await;
    h.posted(&thread("m2"), text(&h.replies.daily_limit)).await;
    h.stop().await.unwrap();
    let asked = store.asked.lock().unwrap().clone();
    assert_eq!(asked.len(), 1, "read once, as the server starts");
    assert_eq!(*store.added.lock().unwrap(), [(asked[0], in_the_group(ONE_ANSWER))]);
}

#[tokio::test]
async fn a_usage_store_that_cannot_say_what_the_day_used_stops_the_start() {
    let mut setup = Setup::default();
    setup.config.usage_store = Some(Arc::new(UnreachableUsage));
    let h = start(setup);
    let Err(ImError::Config(error)) = h.stop().await else {
        panic!("the start fails as a configuration problem");
    };
    assert_eq!(error, "cannot read the day's usage: the database is gone");
}

#[tokio::test]
async fn once_the_day_s_usage_is_used_up_a_message_and_compact_start_no_work() {
    let mut setup = answering(vec![FauxStep::text("first")]);
    setup.config.daily = tokens(ONE_ANSWER);
    let mut h = start(setup);
    h.say("m1", None, "hello").await;
    h.answered(&thread("m1"), "first").await;

    // 第一个回答用完了当天的用量，对新对话与第一个对话都一样。
    h.say("m2", None, "again").await;
    h.posted(&thread("m2"), text(&h.replies.daily_limit)).await;
    h.say("m3", Some("m1"), "/compact").await;
    h.posted(&thread("m1"), text(&h.replies.daily_limit)).await;
    assert_eq!(h.requests().len(), 1);
    // 没有等待的：被拒绝的消息已处理完毕。
    let backlog = Arc::clone(&h.backlog);
    h.stop().await.unwrap();
    assert!(pending(&backlog).await.is_empty());
}

#[tokio::test]
async fn a_chat_that_used_up_its_day_leaves_the_other_chats_their_work() {
    let mut setup = answering(vec![FauxStep::text("direct"), FauxStep::text("in the group")]);
    setup.config.chats = vec![ChatConfig {
        platform: PLATFORM.into(),
        chat: ChatId(DIRECT.into()),
        agent: None,
        approvers: None,
        daily: tokens(ONE_ANSWER),
    }];
    let mut h = start(setup);
    h.say_directly("d1", "hello").await;
    h.answered(&direct(), "direct").await;
    h.say_directly("d2", "again").await;
    h.posted(&direct(), text(&h.replies.daily_limit)).await;
    // 群没有自己的上限，服务也没有。
    h.say("m1", None, "hello").await;
    h.answered(&thread("m1"), "in the group").await;
    h.stop().await.unwrap();
}

#[tokio::test]
async fn a_session_made_only_for_what_was_heard_starts_with_the_thread_too() {
    // 线程 a 的两次请求用完当天的用量；线程 b 的第一次 @ 在等它的名额。
    let mut setup = answering(vec![echo_call(), FauxStep::text("a done")]);
    setup.config.max_running = NonZeroUsize::MIN;
    setup.config.daily = tokens(2 * ONE_ANSWER);
    setup.history = vec![Said {
        id: MessageId("b".into()),
        sender: UserId(OTHER.into()),
        text: "the deploy failed".into(),
        addressee: Addressee::Nobody,
    }];
    let mut h = start(setup);
    h.say("a", None, "task a").await;
    let status = h.posted(&thread("a"), text(&h.replies.working)).await;
    let (id, card) = h.card(&thread("a")).await;
    h.say("b1", Some("b"), "why?").await;
    h.posted(&thread("b"), text(&h.replies.queued)).await;
    h.say_as(OTHER, "b2", "b", Addressee::Nobody, "fixed it").await;

    h.click("a", APPROVER, &id, Choice::AllowOnce).await;
    h.closed(&card, id, Some(APPROVER), ApprovalResult::AllowOnce).await;
    h.posted(&thread("a"), text("a done")).await;
    h.updated(&status, text(&h.replies.answer_below)).await;
    h.posted(&thread("b"), text(&h.replies.daily_limit)).await;

    let sessions = h.sessions.clone();
    h.stop().await.unwrap();
    let made = sessions.of(&key("b")).await.unwrap().remove(0);
    let stored = Transcript::snapshot(sessions.store.read(&made).await.unwrap()).unwrap();
    assert_eq!(
        summarize(&stored.messages()),
        ["user:U-other: the deploy failed", "user:U-other: fixed it"]
    );
}
