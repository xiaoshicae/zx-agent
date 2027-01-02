//! 服务器的生命周期：空闲释放、停机、重启后回答的 backlog、自行关闭或打不开的会话，
//! 以及失败或配置了两次的通道。

use super::*;

/// 走过 `steps` 的工作被停机打断时，它的状态卡片 `status` 的样子。
fn stopped(status: &MessageRef, replies: &Replies, steps: Vec<WorkStep>) -> Sent {
    Sent::Work {
        posted: status.clone(),
        card: WorkCard {
            title: replies.stopped.clone(),
            steps,
            state: WorkState::Stopped,
        },
    }
}

/// 像通道 `PLATFORM` 收到 `event` 时那样把它存进 `backlog`：
/// 这就是还没处理就结束的服务器留下的东西。
async fn kept_before(backlog: &Arc<MemoryBacklog>, event: &Inbound) {
    let (unread, _) = mpsc::channel(1);
    let inlet = Inlet::new(PLATFORM, unread, backlog.clone());
    deliver(&inlet, event.clone(), async {}).await;
}

#[tokio::test]
async fn an_idle_conversation_releases_its_session_and_reopens_it() {
    let mut h = start(Setup {
        config: ServerConfig {
            idle: Duration::from_millis(20),
            ..Setup::default().config
        },
        ..answering(vec![FauxStep::text("one"), FauxStep::text("two")])
    });
    h.say("m1", None, "first").await;
    h.answered(&thread("m1"), "one").await;
    assert_eq!(h.event().await, ServerEvent::Released { key: key("m1") });
    h.say("m2", Some("m1"), "second").await;
    h.answered(&thread("m1"), "two").await;
    assert_eq!(h.sessions.opened.load(Ordering::SeqCst), 2);
    assert_eq!(
        h.requests()[1],
        ["user:U-asker: first", "assistant:one", "user:U-asker: second"]
    );
    h.stop().await.unwrap();
}

#[tokio::test]
async fn a_run_cancelled_by_the_stop_says_the_server_is_stopping() {
    let mut h = start(answering(vec![FauxStep::Hang]));
    h.say("m1", None, "wait forever").await;
    let status = h.posted(&thread("m1"), h.replies.working.clone()).await;
    h.cancel.cancel();
    h.halted(&status, h.replies.stopped.clone()).await;
    h.server.await.unwrap().unwrap();
}

#[tokio::test]
async fn stopping_leaves_a_message_waiting_for_a_run_slot_in_the_backlog() {
    let mut h = start(Setup {
        config: ServerConfig {
            max_running: NonZeroUsize::MIN,
            ..Setup::default().config
        },
        ..answering(vec![FauxStep::Hang])
    });
    let replies = h.replies.clone();
    let backlog = h.backlog.clone();
    h.say("a", None, "task a").await;
    let status_a = h.posted(&thread("a"), &replies.working).await;
    h.say("b", None, "task b").await;
    h.posted(&thread("b"), &replies.queued).await;
    let (sent, events) = h.stop_and_take().await;
    // 线程 a 得知停机打断了它的工作；线程 b 从未运行。两者都等下次启动。
    assert_eq!(sent, [stopped(&status_a, &replies, Vec::new())]);
    assert!(events.is_empty(), "{events:?}");
    assert_eq!(pending(&backlog).await, [WORK, "b"]);
}

#[tokio::test]
async fn stopping_leaves_steering_its_run_did_not_take_in_in_the_backlog() {
    let mut h = start(answering(vec![echo_call()]));
    let replies = h.replies.clone();
    let backlog = h.backlog.clone();
    h.say("m1", None, "run echo").await;
    let status = h.posted(&thread("m1"), &replies.working).await;
    let (id, card) = h.card(&thread("m1")).await;
    h.say("m2", Some("m1"), "also check the logs").await;
    h.acknowledged(&thread("m1"), "m2").await;
    // worker 先把这次点击之前的消息插进运行，才回应这次点击。
    h.click("m1", OTHER, &id, Choice::AllowOnce).await;
    h.posted(&thread("m1"), &replies.not_approver).await;
    let (sent, events) = h.stop_and_take().await;
    assert_eq!(
        sent,
        [
            closing(&card, None, ApprovalResult::Cancelled),
            stopped(&status, &replies, vec![echo_step()]),
        ]
    );
    assert!(matches!(events.as_slice(), [ServerEvent::Approval(_)]), "{events:?}");
    // 运行记下了它的提问，没来得及接收插话：两者各等下次启动。
    assert_eq!(pending(&backlog).await, [WORK, "m2"]);
}

#[tokio::test]
async fn a_message_received_as_the_server_stops_stays_in_the_backlog() {
    let gate = Gate::new();
    let h = start(Setup {
        acknowledge_gate: Some(gate.clone()),
        ..Setup::default()
    });
    h.say("m1", None, "hello").await;
    // 平台再也收不到确认：停机不等它。
    gate.reached().await;
    let sessions = Arc::clone(&h.sessions);
    let backlog = h.backlog.clone();
    let (sent, events) = h.stop_and_take().await;
    assert!(sent.is_empty(), "{sent:?}");
    assert!(events.is_empty(), "{events:?}");
    assert_eq!(
        sessions.opened.load(Ordering::SeqCst),
        0,
        "nothing runs during the stop"
    );
    assert_eq!(pending(&backlog).await, ["m1"]);
}

#[tokio::test]
async fn a_message_an_earlier_server_left_in_the_backlog_is_answered() {
    let backlog = Arc::new(MemoryBacklog::default());
    kept_before(&backlog, &message(CHAT, "m1", None, "left behind")).await;
    let mut h = start(Setup {
        backlog: backlog.clone(),
        ..answering(vec![FauxStep::text("answer"), FauxStep::text("answer")])
    });
    // 平台重投时能认出它，不会回答两次。
    h.say("m1", None, "left behind").await;
    h.say("m2", None, "new").await;
    // 两个线程可以同时运行。
    let mut answers = 0;
    let mut cards = 0;
    while (answers, cards) != (2, 2) {
        let sent = h.next().await;
        cards += usize::from(matches!(sent, Sent::Deleted(_)));
        answers += usize::from(matches!(sent, Sent::Post { text, .. } if text == "answer"));
    }
    let mut requests = h.requests();
    requests.sort();
    assert_eq!(requests, [["user:U-asker: left behind"], ["user:U-asker: new"]]);
    let (sent, events) = h.stop_and_take().await;
    assert!(sent.is_empty(), "{sent:?}");
    assert!(events.is_empty(), "{events:?}");
    assert!(pending(&backlog).await.is_empty());
}

#[tokio::test]
async fn messages_an_earlier_server_left_within_the_pending_limit_are_all_taken() {
    // 一个对话里的消息多于对话收件箱过去能容纳的数量，但都在 max_pending_messages 之内：
    // 在对话取走其中任何一条之前就一次性重放。
    let count = 40;
    let backlog = Arc::new(MemoryBacklog::default());
    kept_before(&backlog, &message(CHAT, "m0", None, "first")).await;
    for n in 1..count {
        kept_before(&backlog, &message(CHAT, &format!("m{n}"), Some("m0"), "more")).await;
    }
    let h = start(Setup {
        config: ServerConfig {
            max_pending_messages: NonZeroUsize::new(count).unwrap(),
            ..Setup::default().config
        },
        backlog,
        ..answering(vec![FauxStep::Hang])
    });
    let (_, events) = h.stop_and_take().await;
    let dropped = events
        .iter()
        .filter(|event| matches!(event, ServerEvent::Failed { error, .. } if error.contains("message not accepted")));
    assert_eq!(dropped.count(), 0, "{events:?}");
}

#[tokio::test]
async fn a_handled_message_delivered_again_is_not_answered_again() {
    let mut h = start(answering(vec![FauxStep::text("one"), FauxStep::text("two")]));
    h.say("m1", None, "first").await;
    h.answered(&thread("m1"), "one").await;
    h.say("m1", None, "first").await;
    h.say("m2", Some("m1"), "second").await;
    h.answered(&thread("m1"), "two").await;
    assert_eq!(h.requests().len(), 2);
    let backlog = h.backlog.clone();
    h.stop().await.unwrap();
    assert!(pending(&backlog).await.is_empty());
}

#[tokio::test]
async fn messages_answered_without_a_run_leave_the_backlog() {
    let mut h = start(Setup::default());
    let replies = h.replies.clone();
    h.say("m1", None, "/cancel").await;
    h.posted(&thread("m1"), &replies.nothing_to_cancel).await;
    h.say_in("C-other", "m2", None, "hello").await;
    let elsewhere = Destination {
        chat: ChatId("C-other".into()),
        thread: Some(ThreadId("m2".into())),
    };
    h.posted(&elsewhere, &replies.unauthorized).await;
    let backlog = h.backlog.clone();
    h.stop().await.unwrap();
    assert!(pending(&backlog).await.is_empty());
}

#[tokio::test]
async fn a_failing_channel_stops_the_server_with_its_error() {
    let h = start(Setup {
        fail_channel: Some("token rejected".into()),
        ..Setup::default()
    });
    match h.server.await.unwrap() {
        Err(ImError::Config(error)) => assert_eq!(error, "token rejected"),
        other => panic!("expected the channel's error, got {other:?}"),
    }
}

#[tokio::test]
async fn a_conversation_whose_session_is_gone_goes_on_in_a_new_one() {
    let mut h = start(Setup {
        config: ServerConfig {
            idle: Duration::from_millis(20),
            ..Setup::default().config
        },
        ..answering(vec![FauxStep::text("one"), FauxStep::text("two")])
    });
    h.say_directly("d1", "hello").await;
    h.answered(&direct(), "one").await;
    assert_eq!(h.event().await, ServerEvent::Released { key: direct_key() });
    let gone = h.sessions.of(&direct_key()).await.unwrap().remove(0);
    h.sessions.forget(&gone);

    h.say_directly("d2", "again").await;

    match h.event().await {
        ServerEvent::Failed { error, .. } => assert!(error.contains(&gone), "{error}"),
        other => panic!("expected the lost session to be reported, got {other:?}"),
    }
    h.answered(&direct(), "two").await;
    assert_eq!(h.requests()[1], ["user:again"]);
    h.stop().await.unwrap();
}

#[tokio::test]
async fn a_session_that_cannot_be_opened_is_reported_and_tried_again() {
    let mut h = start(Setup {
        fail_open: Some("disk full".into()),
        ..Setup::default()
    });
    let refused = format!("{}cannot set up the session: disk full", h.replies.cannot_open);
    h.say("m1", None, "hello").await;
    h.posted(&thread("m1"), &refused).await;
    match h.event().await {
        ServerEvent::Failed { key: Some(key), error } => {
            assert_eq!(key.at.thread, Some(ThreadId("m1".into())));
            assert!(error.contains("disk full"), "{error}");
        }
        other => panic!("expected a failure, got {other:?}"),
    }
    h.say("m2", Some("m1"), "again").await;
    h.posted(&thread("m1"), &refused).await;
    assert_eq!(h.sessions.opened.load(Ordering::SeqCst), 2);
    h.stop().await.unwrap();
}

#[tokio::test]
async fn a_conversation_whose_session_cannot_be_opened_after_waiting_goes_on() {
    let gate = Gate::new();
    let mut h = start(Setup {
        config: ServerConfig {
            max_running: NonZeroUsize::MIN,
            ..Setup::default().config
        },
        setup_gate: Some(gate.clone()),
        fail_open: Some("disk full".into()),
        ..Setup::default()
    });
    let refused = format!("{}cannot set up the session: disk full", h.replies.cannot_open);
    // 第一个对话打开会话时占着唯一的名额，第二个等着它。
    h.say("m1", Some("slow-thread"), "hello").await;
    gate.reached().await;
    h.say("b", None, "task b").await;
    h.posted(&thread("b"), h.replies.queued.clone()).await;
    gate.release.cancel();
    h.posted(&thread("slow-thread"), &refused).await;
    h.posted(&thread("b"), &refused).await;

    h.say("b2", Some("b"), "again").await;
    h.posted(&thread("b"), &refused).await;

    for _ in 0..3 {
        match h.event().await {
            ServerEvent::Failed { error, .. } => assert!(error.contains("disk full"), "{error}"),
            other => panic!("expected a failure, got {other:?}"),
        }
    }
    h.stop().await.unwrap();
}

#[test]
fn a_server_is_not_made_with_an_idle_time_of_zero() {
    let config = ServerConfig {
        idle: Duration::ZERO,
        ..Setup::default().config
    };
    assert_eq!(refused_config(config), "the idle time must be greater than zero");
}

#[test]
fn a_server_is_not_made_with_a_limit_too_large_to_count() {
    let limits: [fn(&mut ServerConfig) -> &mut NonZeroUsize; 3] = [
        |config| &mut config.max_running,
        |config| &mut config.max_pending_messages,
        |config| &mut config.max_pending_bytes,
    ];
    for limit in limits {
        let mut config = Setup::default().config;
        *limit(&mut config) = NonZeroUsize::MAX;
        let error = refused_config(config);
        assert!(error.contains("must each be at most"), "{error}");
    }
}

#[tokio::test]
async fn two_channels_with_one_name_are_a_configuration_error() {
    let channel = || -> Arc<dyn ImChannel> {
        let (sent, _) = mpsc::unbounded_channel();
        let (acknowledged, _) = mpsc::unbounded_channel();
        Arc::new(FakeChannel {
            name: PLATFORM,
            events: Mutex::new(None),
            acknowledge_gate: None,
            sent,
            acknowledged,
            next: AtomicUsize::new(0),
            fail: None,
            updates: Updates::default(),
            refused: None,
            refusals: Mutex::new(0),
            pace: None,
            talks_to_bots: true,
            history: Vec::new(),
            history_gate: None,
            chat: Vec::new(),
            names: HashMap::new(),
            images: HashMap::new(),
            platform_gate: None,
            last_work: Arc::default(),
            deletes: true,
        })
    };
    let h = start(Setup::default());
    let server = Server::new(ServerConfig::default(), h.agent.clone(), Arc::new(NullServerSink)).unwrap();
    let result = server.run(vec![channel(), channel()], &CancellationToken::new()).await;
    assert!(matches!(result, Err(ImError::Config(error)) if error.contains("fake")));
    h.stop().await.unwrap();
}

#[tokio::test]
async fn a_session_closed_under_its_conversation_is_opened_again_for_the_next_message() {
    let mut h = start(answering(vec![FauxStep::text("one"), FauxStep::text("two")]));
    h.say_directly("d1", "first").await;
    h.answered(&direct(), "one").await;
    // 被对话以外的人关闭，而对话仍持有它：会话无法再写入记录时也会这样自行关闭。
    let id = h.sessions.of(&direct_key()).await.unwrap().remove(0);
    assert!(h.agent.close_session(&id));
    h.say_directly("d2", "second").await;
    h.answered(&direct(), "two").await;
    // 发现会话已关闭的那条消息，在重新打开的会话里得到回答。
    assert_eq!(h.requests()[1], ["user:first", "assistant:one", "user:second"]);
    assert_eq!(h.sessions.opened.load(Ordering::SeqCst), 2);
    h.stop().await.unwrap();
}

#[tokio::test]
async fn a_session_closed_during_its_run_is_let_go_and_opened_again_for_the_next_message() {
    let mut h = start(answering(vec![echo_call(), FauxStep::text("two")]));
    let replies = h.replies.clone();
    h.say_directly("d1", "run echo").await;
    let status = h.posted(&direct(), &replies.working).await;
    // 运行在等审批，所以会话被关闭时它还在进行。
    let (_, card) = h.card(&direct()).await;
    let session = h.sessions.of(&direct_key()).await.unwrap().remove(0);
    assert!(h.agent.close_session(&session));
    h.closed(&card, None, ApprovalResult::Cancelled).await;
    h.halted(&status, &replies.cancelled).await;
    // 被关闭取消的审批在释放之前报告。
    while h.event().await != (ServerEvent::Released { key: direct_key() }) {}
    h.say_directly("d2", "again").await;
    let status = h.posted(&direct(), &replies.working).await;
    h.answered_below(&status, "two").await;
    assert_eq!(h.requests()[1].last().map(String::as_str), Some("user:again"));
    assert_eq!(h.sessions.opened.load(Ordering::SeqCst), 2);
    h.stop().await.unwrap();
}

#[tokio::test]
async fn what_was_asked_during_a_run_whose_session_closed_is_answered_in_the_session_opened_again() {
    let mut h = start(answering(vec![echo_call(), FauxStep::text("two")]));
    let replies = h.replies.clone();
    h.say_directly("d1", "run echo").await;
    let status = h.posted(&direct(), &replies.working).await;
    let (_, card) = h.card(&direct()).await;
    // 在运行等审批时提问：已确认，并为运行排队。
    h.say_directly("d2", "meanwhile").await;
    h.acknowledged(&direct(), "d2").await;
    // 会话在对话不知情时被关闭，就像会话无法再写入记录时自行关闭那样：运行结束，
    // 没有取走排队的消息。
    let session = h.sessions.of(&direct_key()).await.unwrap().remove(0);
    assert!(h.agent.close_session(&session));
    h.closed(&card, None, ApprovalResult::Cancelled).await;
    h.halted(&status, &replies.cancelled).await;

    let status = h.posted(&direct(), &replies.working).await;
    h.answered_below(&status, "two").await;
    assert_eq!(h.requests()[1].last().map(String::as_str), Some("user:meanwhile"));
    assert_eq!(h.sessions.opened.load(Ordering::SeqCst), 2);
    h.stop().await.unwrap();
}

#[tokio::test]
async fn a_stop_while_the_status_is_posted_leaves_the_work_for_the_next_start() {
    let gate = Gate::new();
    let h = start(Setup {
        steps: vec![FauxStep::Hang],
        platform_gate: Some(gate.clone()),
        ..Setup::default()
    });
    h.say("m1", None, "which branch?").await;
    gate.reached().await;
    h.cancel.cancel();
    gate.release.cancel();
    let (backlog, stopped) = (h.backlog.clone(), h.replies.stopped.clone());
    let (sent, _) = h.stop_and_take().await;
    let told = sent
        .iter()
        .any(|sent| matches!(sent, Sent::Work { card, .. } if card.title == stopped));
    assert!(told, "{sent:?}");
    // 提问已经写进会话，由工作接手。
    assert_eq!(pending(&backlog).await, [WORK]);
}

#[tokio::test]
async fn a_message_steered_into_a_run_stays_pending_when_its_worker_panics() {
    let mut h = start(Setup {
        refused: Some("d2".into()),
        ..answering(vec![FauxStep::Hang])
    });
    h.say_directly("d1", "run").await;
    h.posted(&direct(), h.replies.working.clone()).await;
    // 插进运行之后、确认它时 worker panic：运行在它自己的任务里，这条消息随队列丢弃。
    h.say_directly("d2", "also this").await;
    h.acknowledged(&direct(), "d2").await;
    match h.event().await {
        ServerEvent::Failed { error, .. } => assert!(error.contains("panicked"), "{error}"),
        other => panic!("expected a failure, got {other:?}"),
    }

    let backlog = h.backlog.clone();
    h.stop().await.unwrap();

    assert_eq!(pending(&backlog).await, [WORK, "d2"]);
}
