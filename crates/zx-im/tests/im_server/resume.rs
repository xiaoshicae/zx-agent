//! 重启后接着做没做完的工作：停机打断的、进程被杀时进行中的、只差送出回答的，以及不能再接着做的。

use super::*;

impl Harness {
    /// 期望对话 `key` 的工作第 `times` 次接着做。
    pub(super) async fn resumed(&mut self, key: SessionKey, times: u32) {
        assert_eq!(self.event().await, ServerEvent::Resumed { key, times });
    }

    /// 停止服务器，它没有留下任何没处理完的东西。
    pub(super) async fn stop_with_nothing_left(self) {
        let backlog = self.backlog.clone();
        self.stop().await.unwrap();
        assert!(pending(&backlog).await.is_empty(), "{:?}", pending(&backlog).await);
    }
}

/// 不用审批的一次调用。
fn free_call() -> FauxStep {
    FauxStep::tool_call("c1", "mention", json!({"text": "looked"}))
}

#[tokio::test]
async fn a_run_cut_off_by_the_stop_goes_on_in_its_status_at_the_next_start() {
    let mut h = start(answering(vec![free_call(), FauxStep::Hang]));
    h.say("m1", None, "check the cluster").await;
    let status = h.posted(&thread("m1"), h.replies.working.clone()).await;
    h.requested(2).await;
    let left = h.stopped(vec![FauxStep::text("all well")]).await;

    let mut h = start(left);

    h.updated(&status, h.replies.working.clone()).await;
    h.updated(&status, "all well").await;
    h.resumed(key("m1"), 1).await;
    // 模型读到它做过的，不再读一遍提问。
    assert_eq!(
        h.requests(),
        [[
            "user:U-asker: check the cluster",
            "assistant:calls[c1]",
            "tool:c1=looked"
        ]]
    );
    h.stop_with_nothing_left().await;
}

#[tokio::test]
async fn a_run_of_a_killed_process_goes_on_without_running_its_calls_again() {
    let mut first = start(answering(vec![echo_call()]));
    first.say("m1", None, "run echo").await;
    let status = first.posted(&thread("m1"), first.replies.working.clone()).await;
    let (id, _) = first.card(&thread("m1")).await;
    // worker 记下了卡片，才回应这次点击。
    first.click("m1", OTHER, &id, Choice::AllowOnce).await;
    first.posted(&thread("m1"), first.replies.not_approver.clone()).await;

    let mut h = start(first.killed(vec![FauxStep::text("it never ran")]).await);

    h.updated(&status, h.replies.working.clone()).await;
    // 状态之后发过卡片，所以回答发在下面。
    h.posted(&thread("m1"), "it never ran").await;
    h.updated(&status, h.replies.answer_below.clone()).await;
    let read = h.requests().remove(0);
    assert!(read[2].starts_with("tool:c1=Not executed"), "{read:?}");
    assert_eq!(h.sessions.echo.calls.load(Ordering::SeqCst), 0);
    h.stop_with_nothing_left().await;
}

#[tokio::test]
async fn an_answer_written_but_not_delivered_is_delivered_without_asking_the_model_again() {
    let mut first = start(Setup {
        updates: Updates::Hang,
        ..answering(vec![FauxStep::text("the answer")])
    });
    first.say("m1", None, "hello").await;
    let status = first.posted(&thread("m1"), first.replies.working.clone()).await;
    // 平台还没有收下它。
    first.updated(&status, "the answer").await;

    let mut h = start(first.killed(Vec::new()).await);

    h.updated(&status, "the answer").await;
    assert!(h.requests().is_empty());
    h.stop_with_nothing_left().await;
}

#[tokio::test]
async fn a_question_the_killed_process_had_not_recorded_is_answered_once_below() {
    let gate = Gate::new();
    let mut first = start(Setup {
        prompt_gate: Some(gate.clone()),
        ..answering(vec![FauxStep::text("never asked")])
    });
    first.say("m1", None, "hello").await;
    let status = first.posted(&thread("m1"), first.replies.working.clone()).await;
    gate.reached().await;
    assert_eq!(pending(&first.backlog).await, ["m1", WORK]);

    let mut h = start(first.killed(vec![FauxStep::text("the answer")]).await);

    h.updated(&status, h.replies.answer_below.clone()).await;
    h.answered(&thread("m1"), "the answer").await;
    assert_eq!(h.requests(), [["user:U-asker: hello"]]);
    h.stop_with_nothing_left().await;
}

#[tokio::test]
async fn a_run_stopped_before_its_question_is_recorded_asks_for_it_again() {
    let gate = Gate::new();
    let mut h = start(Setup {
        prompt_gate: Some(gate.clone()),
        ..answering(vec![FauxStep::text("never asked")])
    });
    h.say("m1", None, "hello").await;
    let status = h.posted(&thread("m1"), h.replies.working.clone()).await;
    gate.reached().await;
    h.cancel.cancel();
    h.updated(&status, h.replies.interrupted.clone()).await;
    h.stop_with_nothing_left().await;
}

#[tokio::test]
async fn what_was_said_during_the_run_joins_it_when_it_goes_on() {
    let mut h = start(answering(vec![FauxStep::Hang]));
    h.say("m1", None, "check the cluster").await;
    let status = h.posted(&thread("m1"), h.replies.working.clone()).await;
    h.requested(1).await;
    h.say("m2", Some("m1"), "the logs too").await;
    h.acknowledged(&thread("m1"), "m2").await;
    let left = h.stopped(vec![free_call(), FauxStep::text("both are fine")]).await;
    assert_eq!(pending(&left.backlog).await, [WORK, "m2"]);

    let mut h = start(left);

    h.updated(&status, h.replies.working.clone()).await;
    h.acknowledged(&thread("m1"), "m2").await;
    h.updated(&status, "both are fine").await;
    let read = h.requests()[1].join("\n");
    assert!(
        read.contains("check the cluster") && read.contains("the logs too"),
        "{read}"
    );
    h.stop_with_nothing_left().await;
}

#[tokio::test]
async fn a_run_that_answered_once_goes_on_in_its_latest_status() {
    let gate = Gate::new();
    let mut h = start(Setup {
        answer_gate: Some(gate.clone()),
        ..answering(vec![FauxStep::text("first"), FauxStep::Hang])
    });
    h.say("m1", None, "check the cluster").await;
    let first = h.posted(&thread("m1"), h.replies.working.clone()).await;
    gate.reached().await;
    h.say("m2", Some("m1"), "the logs too").await;
    h.acknowledged(&thread("m1"), "m2").await;
    gate.release.cancel();
    h.updated(&first, "first").await;
    let second = h.posted(&thread("m1"), h.replies.working.clone()).await;
    h.requested(2).await;

    let mut h = start(h.stopped(vec![FauxStep::text("second")]).await);

    h.updated(&second, h.replies.working.clone()).await;
    h.updated(&second, "second").await;
    h.stop_with_nothing_left().await;
}

#[tokio::test]
async fn a_run_cancelled_by_a_person_is_over_though_the_stop_came_right_after() {
    let gate = Gate::new();
    let mut setup = answering(vec![FauxStep::Hang]);
    setup.config.usage_store = Some(Arc::new(SlowUsage(gate.clone())));
    let mut h = start(setup);
    h.say("m1", None, "wait").await;
    let status = h.posted(&thread("m1"), h.replies.working.clone()).await;
    h.requested(1).await;
    h.say("m2", Some("m1"), "/cancel").await;
    // 运行已经取消，worker 正在记它的用量：这时停机。
    gate.reached().await;
    h.cancel.cancel();
    gate.release.cancel();
    h.updated(&status, h.replies.cancelled.clone()).await;
    h.stop_with_nothing_left().await;
}

#[tokio::test]
async fn work_beyond_the_run_limit_waits_for_a_slot_without_saying_so() {
    let mut h = start(answering(vec![FauxStep::Hang, FauxStep::Hang]));
    let mut statuses = Vec::new();
    for (count, root) in [(1, "a"), (2, "b")] {
        h.say(root, None, "wait").await;
        statuses.push(h.posted(&thread(root), h.replies.working.clone()).await);
        h.requested(count).await;
    }
    let mut left = h.stopped(vec![FauxStep::text("done"), FauxStep::text("done")]).await;
    left.config.max_running = NonZeroUsize::MIN;

    let mut h = start(left);

    let mut answered = Vec::new();
    for _ in 0..statuses.len() {
        let Sent::Update { posted, text } = h.next().await else {
            panic!("expected a status to say that the work goes on")
        };
        assert_eq!(text, h.replies.working);
        h.updated(&posted, "done").await;
        answered.push(posted);
    }
    answered.sort_by(|a, b| a.id.0.cmp(&b.id.0));
    assert_eq!(answered, statuses);
    h.stop_with_nothing_left().await;
}

#[tokio::test]
async fn a_compaction_cut_off_by_the_stop_is_done_at_the_next_start() {
    let gate = Gate::new();
    let mut h = start(Setup {
        keep_recent_bytes: Some(1),
        summary_gate: Some(gate.clone()),
        ..answering(vec![FauxStep::text("first"), FauxStep::text("second")])
    });
    for (id, answer) in [("d1", "first"), ("d2", "second")] {
        h.say_directly(id, "go on").await;
        h.answered(&direct(), answer).await;
    }
    h.say_directly("d3", "/compact").await;
    let status = h.posted(&direct(), h.replies.working.clone()).await;
    gate.reached().await;
    let left = h.stopped(Vec::new()).await;
    gate.release.cancel();

    let mut h = start(Setup {
        keep_recent_bytes: Some(1),
        summary_gate: Some(gate),
        ..left
    });

    h.updated(&status, h.replies.working.clone()).await;
    h.updated(&status, h.replies.compacted.clone()).await;
    h.stop_with_nothing_left().await;
}

#[tokio::test]
async fn work_cut_off_every_time_is_given_up_after_it_was_resumed_five_times() {
    let mut h = start(answering(vec![FauxStep::Hang]));
    h.say("m1", None, "restart the service").await;
    let status = h.posted(&thread("m1"), h.replies.working.clone()).await;
    h.requested(1).await;
    for times in 1..=5 {
        h = start(h.stopped(vec![FauxStep::Hang]).await);
        h.resumed(key("m1"), times).await;
        h.requested(1).await;
    }

    let mut h = start(h.stopped(vec![FauxStep::text("never asked")]).await);

    h.updated(&status, h.replies.interrupted.clone()).await;
    assert_eq!(
        h.event().await,
        ServerEvent::Failed {
            key: Some(key("m1")),
            error: "unfinished work was given up: the service ended every time it was resumed".into(),
        }
    );
    assert!(h.requests().is_empty());
    h.stop_with_nothing_left().await;
}

#[tokio::test]
async fn of_two_pieces_of_work_left_in_a_conversation_the_later_goes_on() {
    let mut h = start(answering(vec![FauxStep::Hang]));
    h.say("m1", None, "check the cluster").await;
    let earlier = h.posted(&thread("m1"), h.replies.working.clone()).await;
    h.requested(1).await;
    let left = h.stopped(vec![FauxStep::text("all well")]).await;
    // worker panic 之后，对话在另一个状态下又开始了一项工作。
    let (mut key, record) = left.backlog.pending().await.unwrap().remove(0).unwrap();
    let record = record
        .replace(key.event.strip_prefix("work:").unwrap(), "later")
        .replace(&earlier.id.0, "out-later");
    key.event = "work:later".into();
    left.backlog.keep(&key, &record).await.unwrap();

    let mut h = start(left);

    let later = MessageRef {
        id: MessageId("out-later".into()),
        ..earlier.clone()
    };
    let updates = [h.next().await, h.next().await, h.next().await];
    let in_order = |status: &MessageRef| -> Vec<&str> {
        let of_status = updates.iter().filter_map(|sent| match sent {
            Sent::Update { posted, text } if posted == status => Some(text.as_str()),
            _ => None,
        });
        of_status.collect()
    };
    assert_eq!(in_order(&earlier), [h.replies.interrupted.as_str()]);
    assert_eq!(in_order(&later), [h.replies.working.as_str(), "all well"]);
    h.stop_with_nothing_left().await;
}

#[tokio::test]
async fn work_whose_session_is_gone_is_given_up() {
    let mut h = start(answering(vec![FauxStep::Hang]));
    h.say("m1", None, "wait").await;
    let status = h.posted(&thread("m1"), h.replies.working.clone()).await;
    h.requested(1).await;
    let left = h.stopped(vec![FauxStep::text("never asked")]).await;

    let mut h = start(Setup { store: None, ..left });

    h.updated(&status, h.replies.interrupted.clone()).await;
    assert!(h.requests().is_empty());
    h.stop_with_nothing_left().await;
}

#[tokio::test]
async fn work_in_a_chat_no_longer_served_is_given_up() {
    let mut h = start(answering(vec![FauxStep::Hang]));
    h.say("m1", None, "wait").await;
    let status = h.posted(&thread("m1"), h.replies.working.clone()).await;
    h.requested(1).await;
    let mut left = h.stopped(Vec::new()).await;
    left.config.access = Access::default();

    let mut h = start(left);

    h.updated(&status, h.replies.interrupted.clone()).await;
    assert_eq!(
        h.event().await,
        ServerEvent::Failed {
            key: Some(key("m1")),
            error: "unfinished work was given up: its chat is no longer served".into(),
        }
    );
    h.stop_with_nothing_left().await;
}

#[tokio::test]
async fn work_on_a_platform_not_served_stays_for_a_start_that_serves_it() {
    let mut h = start(answering(vec![FauxStep::Hang]));
    h.say("m1", None, "wait").await;
    h.posted(&thread("m1"), h.replies.working.clone()).await;
    h.requested(1).await;
    let left = h.stopped(Vec::new()).await;
    let moved = Arc::new(MemoryBacklog::default());
    for kept in left.backlog.pending().await.unwrap() {
        let (key, record) = kept.unwrap();
        let gone = record.replace(r#""platform":"fake""#, r#""platform":"gone""#);
        assert_ne!(gone, record);
        moved.keep(&key, &gone).await.unwrap();
    }

    let mut h = start(Setup {
        backlog: moved.clone(),
        ..left
    });

    let gone = SessionKey {
        platform: "gone".into(),
        ..key("m1")
    };
    assert_eq!(
        h.event().await,
        ServerEvent::Failed {
            key: Some(gone),
            error: "unfinished work stays in the backlog: no channel serves its platform".into(),
        }
    );
    h.stop().await.unwrap();
    assert_eq!(pending(&moved).await, [WORK]);
}

#[tokio::test]
async fn work_whose_session_does_not_open_says_why_and_is_done_with() {
    let mut h = start(answering(vec![FauxStep::Hang]));
    h.say("m1", None, "wait").await;
    let status = h.posted(&thread("m1"), h.replies.working.clone()).await;
    h.requested(1).await;
    let left = h.stopped(Vec::new()).await;

    let mut h = start(Setup {
        fail_open: Some("disk full".into()),
        ..left
    });

    let Sent::Update { posted, text } = h.next().await else {
        panic!("expected a notice in place of the status")
    };
    assert_eq!(posted, status);
    assert!(
        text.starts_with(&h.replies.cannot_open) && text.ends_with("disk full"),
        "{text}"
    );
    h.stop_with_nothing_left().await;
}

#[tokio::test]
async fn work_goes_on_though_the_day_s_usage_is_used_up() {
    let mut h = start(answering(vec![free_call(), FauxStep::Hang]));
    h.say("m1", None, "check the cluster").await;
    let status = h.posted(&thread("m1"), h.replies.working.clone()).await;
    h.requested(2).await;
    let mut left = h.stopped(vec![FauxStep::text("all well")]).await;
    left.config.daily = DailyLimit::new(Some(NonZeroU64::MIN), None).unwrap();
    left.config.usage_store = Some(Arc::new(UsedUp));

    let mut h = start(left);

    h.updated(&status, h.replies.working.clone()).await;
    h.updated(&status, "all well").await;
    h.say("m2", None, "hello").await;
    h.posted(&thread("m2"), h.replies.daily_limit.clone()).await;
    h.stop_with_nothing_left().await;
}

/// 当天已经用掉一些的用量存储。
struct UsedUp;

#[async_trait]
impl UsageStore for UsedUp {
    async fn day(&self, _day: u64) -> Result<Vec<ChatUsage>, String> {
        Ok(vec![ChatUsage {
            chat: On::new(PLATFORM, ChatId(CHAT.into())),
            tokens: 1,
            cost: 0.0,
        }])
    }

    async fn add(&self, _day: u64, _used: &ChatUsage) -> Result<(), String> {
        Ok(())
    }
}
