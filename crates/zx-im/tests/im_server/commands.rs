//! 对话的命令 `/new`、`/cancel` 与 `/compact`，分别在没有运行时、运行中与摘要中发出。

use super::*;

#[tokio::test]
async fn cancel_in_the_thread_stops_the_run_and_closes_its_card() {
    let mut h = start(answering(vec![echo_call(), FauxStep::text("unused")]));
    h.say("m1", None, "run echo").await;
    let status = h.posted(&thread("m1"), h.replies.working.clone()).await;
    let (_, card) = h.card(&thread("m1")).await;
    h.say("m2", Some("m1"), " /cancel ").await;
    h.closed(&card, None, ApprovalResult::Cancelled).await;
    h.halted(&status, h.replies.cancelled.clone()).await;
    assert_eq!(h.sessions.echo.calls.load(Ordering::SeqCst), 0);
    assert_eq!(h.requests().len(), 1);
    h.stop().await.unwrap();
}

#[tokio::test]
async fn compact_summarizes_the_earlier_talk_as_work_of_its_own() {
    let mut h = start(Setup {
        // 最新提问之前的所有内容都足够旧，可以摘要。
        keep_recent_bytes: Some(1),
        ..answering(vec![
            FauxStep::text("first"),
            FauxStep::text("second"),
            FauxStep::compute(|request| FauxStep::text(zx_testing::summary_of_the_source(request))),
            FauxStep::text("third"),
        ])
    });
    for (id, prompt, answer) in [("d1", "one", "first"), ("d2", "two", "second")] {
        h.say_directly(id, prompt).await;
        h.answered(&direct(), answer).await;
    }

    h.say_directly("d3", " /compact ").await;

    let status = h.posted(&direct(), h.replies.working.clone()).await;
    h.noticed(&status, h.replies.compacted.clone()).await;
    h.say_directly("d4", "three").await;
    h.answered(&direct(), "third").await;
    // 命令没有作为提问发给模型，下一个回答读到的是摘要，而不是第一个回合。
    let requests = h.requests();
    assert_eq!(requests.len(), 4);
    let read = requests[3].join("\n");
    assert!(!read.contains("user:one") && !read.contains("/compact"), "{read}");
    assert!(read.contains("user:two") && read.contains("Old observation"), "{read}");
    h.stop().await.unwrap();
}

#[tokio::test]
async fn compact_says_when_there_is_nothing_to_summarize() {
    let mut h = start(answering(vec![FauxStep::text("first")]));
    let nothing = h.replies.nothing_to_compact.clone();
    // 没有会话的对话不会为这条命令得到会话。
    h.say("m1", None, "/compact").await;
    h.posted(&thread("m1"), nothing).await;
    assert_eq!(h.sessions.opened.load(Ordering::SeqCst), 0);
    h.say_directly("d1", "one").await;
    h.answered(&direct(), "first").await;

    h.say_directly("d2", "/compact").await;

    // 只有一个回合，就是最近的对话内容，摘要会原样保留它：不发请求。
    let status = h.posted(&direct(), h.replies.working.clone()).await;
    h.noticed(&status, h.replies.nothing_to_compact.clone()).await;
    assert_eq!(h.requests().len(), 1);
    h.stop().await.unwrap();
}

/// 两个回合的私聊，其 `/compact` 在 `gate` 处等摘要：返回服务器，以及进行中的摘要的状态消息。
async fn compacting(gate: &Arc<Gate>, more: Vec<FauxStep>) -> (Harness, MessageRef) {
    let mut steps = vec![FauxStep::text("first"), FauxStep::text("second")];
    steps.extend(more);
    let mut h = start(Setup {
        keep_recent_bytes: Some(1),
        summary_gate: Some(gate.clone()),
        ..answering(steps)
    });
    let working = h.replies.working.clone();
    for (id, prompt, answer) in [("d1", "one", "first"), ("d2", "two", "second")] {
        h.say_directly(id, prompt).await;
        h.answered(&direct(), answer).await;
    }
    h.say_directly("d3", "/compact").await;
    let status = h.posted(&direct(), working).await;
    gate.reached().await;
    (h, status)
}

#[tokio::test]
async fn cancel_stops_a_compaction_like_a_run() {
    let gate = Gate::new();
    let (mut h, status) = compacting(&gate, Vec::new()).await;

    h.say_directly("d4", "/cancel").await;

    h.halted(&status, h.replies.cancelled.clone()).await;
    // 什么都没摘要：下一个回答读到的对话内容保持原样。
    assert_eq!(h.requests().len(), 2);
    h.stop().await.unwrap();
}

#[tokio::test]
async fn a_compaction_cancelled_by_the_stop_says_the_server_is_stopping() {
    let gate = Gate::new();
    let (mut h, status) = compacting(&gate, Vec::new()).await;
    h.cancel.cancel();
    h.halted(&status, h.replies.stopped.clone()).await;
    h.server.await.unwrap().unwrap();
}

#[tokio::test]
async fn a_message_sent_during_a_compaction_is_answered_after_it() {
    let gate = Gate::new();
    let (mut h, status) = compacting(&gate, vec![FauxStep::text("third")]).await;

    h.say_directly("d4", "three").await;

    h.acknowledged(&direct(), "d4").await;
    gate.release.cancel();
    h.noticed(&status, h.replies.compacted.clone()).await;
    h.answered(&direct(), "third").await;
    let read = h.requests()[2].join("\n");
    assert!(read.contains("user:three") && !read.contains("user:one"), "{read}");
    h.stop().await.unwrap();
}

#[tokio::test]
async fn compact_during_a_run_says_that_the_conversation_is_busy() {
    let mut h = start(answering(vec![echo_call(), FauxStep::text("unused")]));
    h.say("m1", None, "run echo").await;
    let status = h.posted(&thread("m1"), h.replies.working.clone()).await;
    let (_, _card) = h.card(&thread("m1")).await;

    h.say("m2", Some("m1"), "/compact").await;

    h.posted(&thread("m1"), h.replies.busy.clone()).await;
    // 运行照旧继续：仍由 `/cancel` 结束。
    h.say("m3", Some("m1"), "/cancel").await;
    loop {
        match h.next().await {
            Sent::Work { posted, card } if posted == status => {
                assert_eq!(card.title, h.replies.cancelled);
                break;
            }
            Sent::Closed { .. } => {}
            other => panic!("expected the run to be cancelled, got {other:?}"),
        }
    }
    h.stop().await.unwrap();
}

#[tokio::test]
async fn cancel_with_nothing_running_says_so() {
    let mut h = start(Setup::default());
    h.say("m1", None, "/cancel").await;
    h.posted(&thread("m1"), h.replies.nothing_to_cancel.clone()).await;
    assert_eq!(h.sessions.opened.load(Ordering::SeqCst), 0);
    h.stop().await.unwrap();
}

#[tokio::test]
async fn new_starts_a_new_session_and_keeps_the_earlier_one() {
    let mut h = start(answering(vec![FauxStep::text("one"), FauxStep::text("two")]));
    h.say_directly("d1", "first").await;
    h.answered(&direct(), "one").await;
    h.say_directly("d2", " /new ").await;
    h.posted(&direct(), h.replies.new_session.clone()).await;
    h.say_directly("d3", "second").await;
    h.answered(&direct(), "two").await;
    assert_eq!(h.requests()[1], ["user:second"]);
    assert_eq!(h.sessions.of(&direct_key()).await.unwrap().len(), 2);
    h.stop().await.unwrap();
}

#[tokio::test]
async fn a_conversation_released_after_new_goes_on_in_the_new_session() {
    let mut h = start(Setup {
        config: ServerConfig {
            idle: Duration::from_millis(20),
            ..Setup::default().config
        },
        ..answering(vec![FauxStep::text("one"), FauxStep::text("two")])
    });
    let released = ServerEvent::Released { key: direct_key() };
    h.say_directly("d1", "first").await;
    h.answered(&direct(), "one").await;
    // `/new` 之前先过了空闲时间，所以新会话比第一个会话的最后一条记录晚，差距超过时钟的精度。
    assert_eq!(h.event().await, released);
    h.say_directly("d2", "/new").await;
    h.posted(&direct(), h.replies.new_session.clone()).await;
    // 再次释放后，对话什么都不记得：只有它一直持有到现在的新会话说明曾经要求过 `/new`。
    assert_eq!(h.event().await, released);
    h.say_directly("d3", "second").await;
    h.answered(&direct(), "two").await;
    assert_eq!(h.requests()[1], ["user:second"]);
    assert_eq!(h.sessions.of(&direct_key()).await.unwrap().len(), 2);
    h.stop().await.unwrap();
}

#[tokio::test]
async fn new_reports_a_session_it_cannot_create() {
    let mut h = start(Setup {
        fail_open: Some("disk full".into()),
        ..Setup::default()
    });
    h.say_directly("d1", "/new").await;
    let refused = format!("{}cannot set up the session: disk full", h.replies.cannot_open);
    h.posted(&direct(), &refused).await;
    match h.event().await {
        ServerEvent::Failed { key: Some(key), error } => {
            assert_eq!(key, direct_key());
            assert!(error.contains("disk full"), "{error}");
        }
        other => panic!("expected a failure, got {other:?}"),
    }
    assert!(h.sessions.of(&direct_key()).await.unwrap().is_empty());
    h.stop().await.unwrap();
}

#[tokio::test]
async fn the_stop_does_not_wait_for_the_session_new_is_making() {
    let gate = Gate::new();
    let h = start(Setup {
        setup_gate: Some(gate.clone()),
        ..Setup::default()
    });
    let backlog = h.backlog.clone();
    // 新会话的设置在关口处等待，关口一直不开。
    h.say_as(ASKER, "m1", "slow-thread", Addressee::Bot, "/new").await;
    gate.reached().await;
    tokio::time::timeout(WAIT, h.stop()).await.unwrap().unwrap();
    // 什么都没建：命令等下次启动。
    assert_eq!(pending(&backlog).await, ["m1"]);
}

#[tokio::test]
async fn new_during_a_run_cancels_it_and_then_starts_over() {
    let mut h = start(answering(vec![echo_call(), FauxStep::text("fresh")]));
    h.say_directly("d1", "run echo").await;
    let status = h.posted(&direct(), h.replies.working.clone()).await;
    // 卡片显示运行正在等待，其请求已得到回答。
    let (_, card) = h.card(&direct()).await;
    h.say_directly("d2", "/new").await;
    h.closed(&card, None, ApprovalResult::Cancelled).await;
    h.halted(&status, h.replies.cancelled.clone()).await;
    h.posted(&direct(), h.replies.new_session.clone()).await;
    h.say_directly("d3", "again").await;
    h.answered(&direct(), "fresh").await;
    assert_eq!(h.requests()[1], ["user:again"]);
    h.stop().await.unwrap();
}

#[tokio::test]
async fn a_message_that_arrives_while_new_cancels_a_run_is_answered_in_the_new_session() {
    let release = CancellationToken::new();
    let mut h = start(Setup {
        updates: Updates::Held(release.clone()),
        ..answering(vec![echo_call(), FauxStep::text("fresh")])
    });
    let replies = h.replies.clone();
    h.say_directly("d1", "run echo").await;
    let status = h.posted(&direct(), &replies.working).await;
    let (_, card) = h.card(&direct()).await;
    h.say_directly("d2", "/new").await;
    // 被取消的运行关闭它的卡片，平台压着这个更新不回：对话因此正忙，还没看到运行结束。
    h.closed(&card, None, ApprovalResult::Cancelled).await;
    h.say_directly("d3", "again").await;
    h.routed_so_far().await;
    release.cancel();
    h.acknowledged(&direct(), "d3").await;
    h.halted(&status, &replies.cancelled).await;
    h.posted(&direct(), &replies.new_session).await;
    let status = h.posted(&direct(), &replies.working).await;
    h.answered_below(&status, "fresh").await;
    assert_eq!(h.requests()[1], ["user:again"]);
    assert_eq!(h.sessions.of(&direct_key()).await.unwrap().len(), 2);
    h.stop().await.unwrap();
}

#[tokio::test]
async fn new_starts_its_session_also_when_the_one_it_leaves_was_closed_meanwhile() {
    let release = CancellationToken::new();
    let mut h = start(Setup {
        updates: Updates::Held(release.clone()),
        ..answering(vec![echo_call(), FauxStep::text("fresh")])
    });
    let replies = h.replies.clone();
    h.say_directly("d1", "run echo").await;
    let status = h.posted(&direct(), &replies.working).await;
    let (_, card) = h.card(&direct()).await;
    h.say_directly("d2", "/new").await;
    h.closed(&card, None, ApprovalResult::Cancelled).await;
    // 在被取消的运行结束期间，会话在对话不知情时被关闭，就像会话无法再写入记录时自行关闭那样。
    let left = h.sessions.of(&direct_key()).await.unwrap().remove(0);
    assert!(h.agent.close_session(&left));
    release.cancel();
    h.halted(&status, &replies.cancelled).await;
    h.posted(&direct(), &replies.new_session).await;
    h.say_directly("d3", "again").await;
    let status = h.posted(&direct(), &replies.working).await;
    h.answered_below(&status, "fresh").await;
    assert_eq!(h.requests()[1], ["user:again"]);
    h.stop().await.unwrap();
}

#[tokio::test]
async fn a_message_that_arrives_while_cancel_stops_a_run_is_answered_after_it() {
    let release = CancellationToken::new();
    let mut h = start(Setup {
        updates: Updates::Held(release.clone()),
        ..answering(vec![echo_call(), FauxStep::text("fresh")])
    });
    let replies = h.replies.clone();
    h.say_directly("d1", "run echo").await;
    let status = h.posted(&direct(), &replies.working).await;
    let (_, card) = h.card(&direct()).await;
    h.say_directly("d2", "/cancel").await;
    // 被取消的运行关闭它的卡片，平台压着这个更新不回：对话因此正忙，还没看到运行结束。
    h.closed(&card, None, ApprovalResult::Cancelled).await;
    h.say_directly("d3", "again").await;
    h.routed_so_far().await;
    release.cancel();
    h.acknowledged(&direct(), "d3").await;
    h.halted(&status, &replies.cancelled).await;
    let status = h.posted(&direct(), &replies.working).await;
    h.answered_below(&status, "fresh").await;
    let second = &h.requests()[1];
    assert_eq!(second.last().map(String::as_str), Some("user:again"), "{second:?}");
    h.stop().await.unwrap();
}

#[tokio::test]
async fn a_cancel_that_arrives_while_the_run_is_being_started_stops_it() {
    let gate = Gate::new();
    let mut h = start(Setup {
        platform_gate: Some(gate.clone()),
        ..answering(vec![FauxStep::Hang])
    });
    h.say_directly("d1", "do it").await;
    // worker 正在发状态消息，运行接着就开始。命令到收件箱只差几次调度，没有别的要等。
    gate.reached().await;
    h.say_directly("d2", "/cancel").await;
    for _ in 0..50 {
        tokio::task::yield_now().await;
    }
    gate.release.cancel();

    let status = h.posted(&direct(), h.replies.working.clone()).await;
    // 命令被吞掉时，运行一直挂着，这里等不到。
    h.halted(&status, h.replies.cancelled.clone()).await;
    h.stop().await.unwrap();
}

/// 一次正在等审批的运行，刚被 `d3` 的 `/cancel` 取消，平台压着它卡片的更新直到放行：对话因此正忙，
/// 还没看到运行结束。`d2` 在取消之前插进了运行。返回服务器与运行的状态消息。
async fn cancelled_but_not_ended(release: &CancellationToken) -> (Harness, MessageRef) {
    let mut h = start(Setup {
        updates: Updates::Held(release.clone()),
        ..answering(vec![echo_call(), FauxStep::text("fresh")])
    });
    h.say_directly("d1", "run echo").await;
    let status = h.posted(&direct(), h.replies.working.clone()).await;
    let (_, card) = h.card(&direct()).await;
    h.say_directly("d2", "also this").await;
    h.acknowledged(&direct(), "d2").await;
    h.say_directly("d3", "/cancel").await;
    h.closed(&card, None, ApprovalResult::Cancelled).await;
    (h, status)
}

#[tokio::test]
async fn new_after_cancel_does_not_bring_back_what_the_cancel_dropped() {
    let release = CancellationToken::new();
    let (mut h, status) = cancelled_but_not_ended(&release).await;
    h.say_directly("d4", "/new").await;
    h.routed_so_far().await;
    release.cancel();
    h.halted(&status, h.replies.cancelled.clone()).await;
    h.posted(&direct(), h.replies.new_session.clone()).await;

    h.say_directly("d5", "again").await;

    h.answered(&direct(), "fresh").await;
    assert_eq!(h.requests()[1], ["user:again"]);
    h.stop().await.unwrap();
}

#[tokio::test]
async fn a_second_cancel_drops_what_was_asked_after_the_first() {
    let release = CancellationToken::new();
    let (mut h, status) = cancelled_but_not_ended(&release).await;
    h.say_directly("d4", "do this instead").await;
    h.say_directly("d5", "/cancel").await;
    h.routed_so_far().await;
    release.cancel();
    h.acknowledged(&direct(), "d4").await;
    h.halted(&status, h.replies.cancelled.clone()).await;

    h.say_directly("d6", "again").await;

    h.answered(&direct(), "fresh").await;
    let second = h.requests()[1].join("\n");
    assert!(second.ends_with("user:again"), "{second}");
    assert!(
        !second.contains("do this instead") && !second.contains("also this"),
        "{second}"
    );
    h.stop().await.unwrap();
}

#[tokio::test]
async fn cancel_drops_what_was_steered_into_the_run_it_cancels() {
    let mut h = start(answering(vec![FauxStep::Hang]));
    let replies = h.replies.clone();
    h.say_directly("d1", "run").await;
    let status = h.posted(&direct(), &replies.working).await;
    h.say_directly("d2", "also this").await;
    h.acknowledged(&direct(), "d2").await;
    h.say_directly("d3", "/cancel").await;
    h.halted(&status, &replies.cancelled).await;

    let (sent, _) = h.stop_and_take().await;

    assert!(
        !sent
            .iter()
            .any(|sent| matches!(sent, Sent::Post { text, .. } if *text == replies.working)),
        "no run for the steering the cancelled run did not take in: {sent:?}"
    );
}

#[tokio::test]
async fn a_question_after_new_waits_for_the_next_start_when_the_server_stops() {
    let gate = Gate::disarmed();
    let release = CancellationToken::new();
    let mut h = start(Setup {
        steps: vec![echo_call()],
        updates: Updates::Held(release.clone()),
        platform_gate: Some(gate.clone()),
        ..Setup::default()
    });
    h.say_directly("d1", "run echo").await;
    h.posted(&direct(), h.replies.working.clone()).await;
    let (_, card) = h.card(&direct()).await;
    h.say_directly("d2", "/new").await;
    h.closed(&card, None, ApprovalResult::Cancelled).await;
    h.say_directly("d3", "which branch?").await;
    h.routed_so_far().await;
    gate.arm();
    release.cancel();
    h.acknowledged(&direct(), "d3").await;
    // 新会话已建好，worker 正在说明这一点：这时停机。
    gate.reached().await;
    h.cancel.cancel();
    gate.release.cancel();
    let (backlog, working) = (h.backlog.clone(), h.replies.working.clone());
    let (sent, _) = h.stop_and_take().await;
    let started = sent
        .iter()
        .any(|sent| matches!(sent, Sent::Post { text, .. } if *text == working));
    assert!(!started, "work started after the stop: {sent:?}");
    assert_eq!(pending(&backlog).await, ["d3"]);
}
