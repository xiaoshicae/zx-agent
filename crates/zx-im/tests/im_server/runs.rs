//! 运行等什么、接收什么：运行与对话的上限、插话、等待中与插入的消息的上限，
//! 以及每次结束的运行的记录。

use super::*;

#[tokio::test]
async fn each_run_that_ends_is_recorded_with_what_it_used() {
    let mut h = start(answering(vec![FauxStep::text("answer")]));
    h.say("m1", None, "hello").await;
    h.answered(&thread("m1"), "answer").await;
    let record = h.ran().await;
    // 脚本化模型的一次回答：输入 10、输出 5 个 token。
    assert_eq!(
        (
            record.key,
            record.end,
            record.model_requests,
            record.usage.input,
            record.usage.output
        ),
        (key("m1"), RunEnd::Prompt(RunOutcome::Completed), 1, 10, 5)
    );
    h.stop().await.unwrap();
}

#[tokio::test]
async fn the_run_limit_makes_other_threads_wait_their_turn() {
    let mut h = start(Setup {
        config: ServerConfig {
            max_running: NonZeroUsize::MIN,
            ..Setup::default().config
        },
        ..answering(vec![echo_call(), FauxStep::text("a done"), FauxStep::text("b done")])
    });
    let working = h.replies.working.clone();
    h.say("a", None, "task a").await;
    let status_a = h.posted(&thread("a"), working.clone()).await;
    // 线程 a 现在持有唯一的运行名额，在等审批。
    let (id, card) = h.card(&thread("a")).await;
    h.say("b", None, "task b").await;
    h.posted(&thread("b"), h.replies.queued.clone()).await;
    h.click("a", APPROVER, &id, Choice::AllowOnce).await;
    h.closed(&card, Some(APPROVER), ApprovalResult::AllowOnce).await;
    h.posted(&thread("a"), "a done").await;
    h.updated(&status_a, h.replies.answer_below.clone()).await;
    h.answered(&thread("b"), "b done").await;
    assert_eq!(h.requests()[2], ["user:U-asker: task b"]);
    h.stop().await.unwrap();
}

#[tokio::test]
async fn a_message_during_a_run_is_steered_into_it() {
    let mut h = start(answering(vec![echo_call(), FauxStep::text("final")]));
    h.say("m1", None, "run echo").await;
    let status = h.posted(&thread("m1"), h.replies.working.clone()).await;
    let (id, card) = h.card(&thread("m1")).await;
    h.say("m2", Some("m1"), "also check the logs").await;
    h.acknowledged(&thread("m1"), "m2").await;
    h.click("m1", APPROVER, &id, Choice::AllowOnce).await;
    h.closed(&card, Some(APPROVER), ApprovalResult::AllowOnce).await;
    h.posted(&thread("m1"), "final").await;
    h.updated(&status, h.replies.answer_below.clone()).await;
    assert_eq!(
        h.requests()[1],
        [
            "user:U-asker: run echo",
            "assistant:calls[c1]",
            "tool:c1=done",
            "user:U-asker: also check the logs"
        ]
    );
    h.stop().await.unwrap();
}

#[tokio::test]
async fn an_answer_the_run_goes_on_from_is_posted_before_the_next_one() {
    let gate = Gate::new();
    let mut h = start(Setup {
        answer_gate: Some(gate.clone()),
        ..answering(vec![FauxStep::text("first answer"), FauxStep::text("second answer")])
    });
    h.say("m1", None, "write it").await;
    let first = h.posted(&thread("m1"), h.replies.working.clone()).await;
    gate.reached().await;
    // 在模型完成回答之后插入：运行会接着把这条也回答了。
    h.say("m2", Some("m1"), "and one more thing").await;
    h.acknowledged(&thread("m1"), "m2").await;
    gate.release.cancel();
    h.updated(&first, "first answer").await;
    h.answered(&thread("m1"), "second answer").await;
    assert_eq!(
        h.requests()[1],
        [
            "user:U-asker: write it",
            "assistant:first answer",
            "user:U-asker: and one more thing"
        ]
    );
    h.stop().await.unwrap();
}

#[tokio::test]
async fn a_slow_session_setup_does_not_block_another_conversations_messages() {
    let gate = Gate::new();
    let mut h = start(Setup {
        setup_gate: Some(gate.clone()),
        ..answering(vec![FauxStep::text("hi")])
    });
    h.say_as(ASKER, "m2", "slow-thread", Addressee::Bot, "please").await;
    gate.reached().await;
    h.say_directly("d1", "hello").await;
    // 线程的会话设置仍被挡住时，私聊得到回答。限制这次等待的只有测试框架的失败上限 WAIT；
    // 不需要对调度速度做任何假设。
    h.answered(&direct(), "hi").await;
    gate.release.cancel();
    h.stop().await.unwrap();
}

#[tokio::test]
async fn input_left_by_a_run_waits_behind_a_conversation_that_queued_first() {
    let mut h = start(Setup {
        config: ServerConfig {
            max_running: NonZeroUsize::MIN,
            ..Setup::default().config
        },
        ..answering(vec![echo_call(), FauxStep::text("b done"), FauxStep::text("a done")])
    });
    let replies = h.replies.clone();
    h.say_directly("d1", "run echo").await;
    h.posted(&direct(), &replies.working).await;
    // 运行在等审批，持有唯一的名额。
    h.card(&direct()).await;
    h.say("b1", None, "the other thread").await;
    h.posted(&thread("b1"), &replies.queued).await;
    h.say_directly("d2", "more").await;
    h.acknowledged(&direct(), "d2").await;
    // 关闭会话会结束运行，把 "more" 留到重新打开的会话里回答。
    let session = h.sessions.of(&direct_key()).await.unwrap().remove(0);
    assert!(h.agent.close_session(&session));
    while !matches!(h.next().await, Sent::Update { text, .. } if text == "a done") {}

    let requests = h.requests();
    assert!(
        requests[1].iter().any(|message| message.contains("the other thread")),
        "the thread that queued first runs first: {requests:?}"
    );
    assert!(
        requests[2].iter().any(|message| message.contains("more")),
        "{requests:?}"
    );
    h.stop().await.unwrap();
}

#[tokio::test]
async fn talk_after_a_release_waits_for_a_run_slot_to_open_the_session() {
    let gate = Gate::disarmed();
    let mut h = start(Setup {
        config: ServerConfig {
            max_running: NonZeroUsize::MIN,
            idle: Duration::from_millis(20),
            ..Setup::default().config
        },
        setup_gate: Some(gate.clone()),
        ..answering(vec![FauxStep::text("first"), FauxStep::Hang, FauxStep::text("second")])
    });
    let replies = h.replies.clone();
    let released = ServerEvent::Released {
        key: key("slow-thread"),
    };
    // 机器人参与了这个线程，随后该线程的会话被释放。
    h.say_as(ASKER, "m2", "slow-thread", Addressee::Bot, "first").await;
    let status = h.posted(&thread("slow-thread"), &replies.working).await;
    h.updated(&status, "first").await;
    while h.event().await != released {}
    gate.arm();
    // 私聊的运行持有唯一的名额。
    h.say_directly("d1", "run").await;
    let running = h.posted(&direct(), &replies.working).await;

    // 线程里的闲谈等名额，而不是立即设置会话，因此其间线程的 worker 仍能回应命令。
    h.say_as(OTHER, "m3", "slow-thread", Addressee::Nobody, "said meanwhile")
        .await;
    h.say_as(ASKER, "m4", "slow-thread", Addressee::Bot, "/cancel").await;
    h.posted(&thread("slow-thread"), &replies.nothing_to_cancel).await;
    // 接着的提问得知自己在排队，虽然线程早已在等名额。
    h.say_as(ASKER, "m5", "slow-thread", Addressee::Bot, "second").await;
    h.posted(&thread("slow-thread"), &replies.queued).await;

    // 名额空出后，设置会话、记下说过的话，再回答提问。
    h.say_directly("d2", "/cancel").await;
    h.updated(&running, &replies.cancelled).await;
    gate.reached().await;
    gate.release.cancel();
    h.answered(&thread("slow-thread"), "second").await;
    while h.event().await != released {}
    let id = h.sessions.of(&key("slow-thread")).await.unwrap().remove(0);
    let records = h.sessions.store.read(&id).await.unwrap().records;
    assert!(
        records.iter().any(|record| record.contains("said meanwhile")),
        "{records:?}"
    );
    h.stop().await.unwrap();
}

#[tokio::test]
async fn the_conversation_limit_refuses_new_workers_before_session_setup() {
    let mut h = start(Setup {
        config: ServerConfig {
            max_conversations: NonZeroUsize::new(1).unwrap(),
            ..Setup::default().config
        },
        ..answering(vec![FauxStep::Hang])
    });
    h.say("m1", None, "run").await;
    h.posted(&thread("m1"), h.replies.working.clone()).await;
    h.say_directly("d1", "another conversation").await;
    h.posted(&direct(), h.replies.overloaded.clone()).await;
    assert_eq!(h.sessions.opened.load(Ordering::SeqCst), 1);
    h.stop().await.unwrap();
}

#[tokio::test]
async fn a_waiting_conversation_bounds_its_messages_and_still_accepts_cancel() {
    let mut h = start(Setup {
        config: ServerConfig {
            max_running: NonZeroUsize::new(1).unwrap(),
            max_pending_messages: NonZeroUsize::new(1).unwrap(),
            ..Setup::default().config
        },
        ..answering(vec![FauxStep::Hang])
    });
    h.say("m1", None, "run").await;
    h.posted(&thread("m1"), h.replies.working.clone()).await;
    h.say_directly("d1", "wait").await;
    h.posted(&direct(), h.replies.queued.clone()).await;
    h.say_directly("d2", "too much").await;
    h.posted(&direct(), h.replies.overloaded.clone()).await;
    h.say_directly("d3", "/cancel").await;
    h.posted(&direct(), h.replies.cancelled.clone()).await;
    h.say_directly("d4", "wait again").await;
    h.posted(&direct(), h.replies.queued.clone()).await;
    assert_eq!(
        h.sessions.opened.load(Ordering::SeqCst),
        1,
        "a queued conversation must not start a container or hold a session"
    );
    h.stop().await.unwrap();
}

#[tokio::test]
async fn talk_refused_for_capacity_gets_no_reply_and_a_request_does() {
    let gate = Gate::new();
    let mut h = start(Setup {
        config: ServerConfig {
            max_pending_messages: NonZeroUsize::new(1).unwrap(),
            ..Setup::default().config
        },
        setup_gate: Some(gate.clone()),
        ..Setup::default()
    });
    let overloaded = h.replies.overloaded.clone();
    h.say_as(ASKER, "m1", "slow-thread", Addressee::Bot, "first").await;
    // 设置会话期间，第一条消息仍占着它的预算份额。
    gate.reached().await;
    h.say_as(OTHER, "m2", "slow-thread", Addressee::Nobody, "among people")
        .await;
    h.say_as(ASKER, "m3", "slow-thread", Addressee::Bot, "second").await;
    // 第一条回复是对请求的回复：之前的闲谈没有得到回复。
    h.posted(&thread("slow-thread"), overloaded.clone()).await;
    gate.release.cancel();
    let (sent, events) = h.stop_and_take().await;

    assert!(
        !sent
            .iter()
            .any(|sent| matches!(sent, Sent::Post { text, .. } if *text == overloaded)),
        "{sent:?}"
    );
    let refused = events
        .iter()
        .filter(|event| matches!(event, ServerEvent::Failed { error, .. } if error.contains("max_pending_messages")))
        .count();
    assert_eq!(refused, 2, "the operator hears of both: {events:?}");
}

#[tokio::test]
async fn steering_is_bounded_by_utf8_bytes_without_acknowledging_rejected_messages() {
    let mut h = start(Setup {
        config: ServerConfig {
            max_pending_bytes: NonZeroUsize::new(6).unwrap(),
            ..Setup::default().config
        },
        ..answering(vec![FauxStep::Hang])
    });
    h.say_directly("d1", "run").await;
    let status = h.posted(&direct(), h.replies.working.clone()).await;
    h.say_directly("d2", "中文").await;
    h.acknowledged(&direct(), "d2").await;
    h.say_directly("d3", "x").await;
    h.posted(&direct(), h.replies.overloaded.clone()).await;
    h.say_directly("d4", "/cancel").await;
    h.updated(&status, h.replies.cancelled.clone()).await;
    h.stop().await.unwrap();
}

#[tokio::test]
async fn an_oversized_message_is_refused_without_opening_a_session() {
    let mut h = start(Setup {
        config: ServerConfig {
            max_pending_bytes: NonZeroUsize::new(5).unwrap(),
            ..Setup::default().config
        },
        ..Setup::default()
    });
    h.say_directly("d1", "中文").await;
    h.posted(&direct(), h.replies.overloaded.clone()).await;
    assert_eq!(h.sessions.opened.load(Ordering::SeqCst), 0);
    h.stop().await.unwrap();
}

#[tokio::test]
async fn an_oversized_message_leaves_the_place_of_its_conversation_to_another() {
    let mut h = start(Setup {
        config: ServerConfig {
            max_conversations: NonZeroUsize::MIN,
            max_pending_bytes: NonZeroUsize::new(5).unwrap(),
            ..Setup::default().config
        },
        ..answering(vec![FauxStep::text("hello")])
    });
    h.say("m1", None, "too long").await;
    h.posted(&thread("m1"), h.replies.overloaded.clone()).await;
    h.say_directly("d1", "hi").await;
    h.answered(&direct(), "hello").await;
    h.stop().await.unwrap();
}
