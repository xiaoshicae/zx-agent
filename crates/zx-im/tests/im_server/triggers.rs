//! 服务器不经消息发起的对话：触发开出线程、在其中回答它的提问，此后照常接着聊；
//! 开不出线程时报告原因。

use super::*;

/// 聊天本身，触发的标题在这里开出它的线程。
fn the_chat() -> Destination {
    Destination {
        chat: ChatId(CHAT.into()),
        thread: None,
    }
}

/// 服务的聊天中每小时一次的定时触发。
fn hourly() -> Trigger {
    Trigger {
        id: "9am".into(),
        place: TriggerPlace::NewThread {
            chat: On::new(PLATFORM, ChatId(CHAT.into())),
            title: "Hourly check".into(),
        },
        prompt: "look around".into(),
        source: "schedule:hourly".into(),
        standing: false,
    }
}

/// `chat` 中的同一个触发。
fn hourly_in(chat: On<ChatId>) -> Trigger {
    Trigger {
        place: TriggerPlace::NewThread {
            chat,
            title: "Hourly check".into(),
        },
        ..hourly()
    }
}

#[tokio::test]
async fn a_trigger_opens_a_thread_with_its_title_and_answers_its_prompt_there() {
    let mut h = start(answering(vec![FauxStep::text("all is well")]));
    assert_eq!(h.triggers.start(hourly()).await, Ok(Kept::New));
    let root = h.posted(&the_chat(), "Hourly check").await;
    h.answered(&thread(&root.id.0), "all is well").await;
    assert_eq!(
        h.event().await,
        ServerEvent::Triggered {
            key: key(&root.id.0),
            source: "schedule:hourly".into()
        }
    );
    // 提问属于来源，署它自己的名字：不属于平台上的任何人。
    assert_eq!(h.requests()[0], ["user:schedule:hourly: look around"]);
    h.stop().await.unwrap();
}

#[tokio::test]
async fn a_mention_in_a_triggered_thread_goes_on_in_its_session() {
    let mut h = start(answering(vec![
        FauxStep::text("all is well"),
        FauxStep::text("nothing new"),
    ]));
    h.triggers.start(hourly()).await.unwrap();
    let root = h.posted(&the_chat(), "Hourly check").await;
    h.answered(&thread(&root.id.0), "all is well").await;
    h.say("m2", Some(&root.id.0), "anything else?").await;
    h.answered(&thread(&root.id.0), "nothing new").await;
    assert_eq!(
        h.requests()[1],
        [
            "user:schedule:hourly: look around",
            "assistant:all is well",
            "user:U-asker: anything else?"
        ]
    );
    h.stop().await.unwrap();
}

#[tokio::test]
async fn a_call_that_needs_approval_is_denied_at_once_when_a_trigger_started_the_run() {
    let mut h = start(answering(vec![echo_call(), FauxStep::text("echo has to be approved")]));
    h.triggers.start(hourly()).await.unwrap();
    let root = h.posted(&the_chat(), "Hourly check").await;
    // 不发卡片：状态之后直接是回答。
    h.answered(&thread(&root.id.0), "echo has to be approved").await;
    let read = h.requests()[1].join("\n");
    assert!(read.contains("nobody is there to approve it"), "{read}");
    assert!(matches!(h.event().await, ServerEvent::Triggered { .. }));
    let ServerEvent::Approval(record) = h.event().await else {
        panic!("expected the record of the approval")
    };
    assert_eq!(
        (record.result, record.approval_id, record.user),
        (ApprovalResult::Denied, None, None)
    );
    h.stop().await.unwrap();
}

#[tokio::test]
async fn a_person_who_joins_the_run_of_a_trigger_is_asked_to_approve() {
    let gate = Gate::new();
    let mut h = start(Setup {
        answer_gate: Some(gate.clone()),
        ..answering(vec![
            FauxStep::text("all is well"),
            echo_call(),
            FauxStep::text("echoed"),
        ])
    });
    h.triggers.start(hourly()).await.unwrap();
    let root = h.posted(&the_chat(), "Hourly check").await;
    let there = thread(&root.id.0);
    let first = h.posted(&there, h.replies.working.clone()).await;
    gate.reached().await;
    h.say("m1", Some(&root.id.0), "run echo").await;
    h.acknowledged(&there, "m1").await;
    gate.release.cancel();
    h.updated(&first, "all is well").await;
    let status = h.posted(&there, h.replies.working.clone()).await;
    let (id, card) = h.card(&there).await;
    h.click(&root.id.0, APPROVER, &id, Choice::AllowOnce).await;
    h.closed(&card, Some(APPROVER), ApprovalResult::AllowOnce).await;
    h.posted(&there, "echoed").await;
    h.updated(&status, h.replies.answer_below.clone()).await;
    h.stop().await.unwrap();
}

#[tokio::test]
async fn a_person_who_goes_on_in_the_thread_of_a_trigger_is_asked_to_approve() {
    let mut h = start(answering(vec![FauxStep::text("all is well"), echo_call()]));
    h.triggers.start(hourly()).await.unwrap();
    let root = h.posted(&the_chat(), "Hourly check").await;
    let there = thread(&root.id.0);
    h.answered(&there, "all is well").await;
    h.say("m1", Some(&root.id.0), "run echo").await;
    h.posted(&there, h.replies.working.clone()).await;
    h.card(&there).await;
    h.stop().await.unwrap();
}

#[tokio::test]
async fn nobody_is_there_either_when_the_run_of_a_trigger_goes_on_after_a_restart() {
    let mut h = start(answering(vec![FauxStep::Hang]));
    h.triggers.start(hourly()).await.unwrap();
    let root = h.posted(&the_chat(), "Hourly check").await;
    let status = h.posted(&thread(&root.id.0), h.replies.working.clone()).await;
    h.requested(1).await;

    let steps = vec![echo_call(), FauxStep::text("echo has to be approved")];
    let mut h = start(h.stopped(steps).await);

    h.updated(&status, h.replies.working.clone()).await;
    h.updated(&status, "echo has to be approved").await;
    h.stop().await.unwrap();
}

#[tokio::test]
async fn a_trigger_for_a_chat_not_served_posts_nothing_and_is_reported() {
    let mut h = start(Setup::default());
    let elsewhere = hourly_in(On::new(PLATFORM, ChatId("C-other".into())));
    h.triggers.start(elsewhere).await.unwrap();
    match h.event().await {
        ServerEvent::Failed { key: None, error } => assert!(error.contains("not served"), "{error}"),
        other => panic!("expected a failure, got {other:?}"),
    }
    let (sent, _) = h.stop_and_take().await;
    assert!(sent.is_empty(), "{sent:?}");
}

#[tokio::test]
async fn a_trigger_for_a_platform_no_channel_serves_posts_nothing_and_is_reported() {
    let mut h = start(Setup::default());
    let elsewhere = hourly_in(On::new("other", ChatId(CHAT.into())));
    h.triggers.start(elsewhere).await.unwrap();
    match h.event().await {
        ServerEvent::Failed { key: None, error } => assert!(error.contains("no channel serves"), "{error}"),
        other => panic!("expected a failure, got {other:?}"),
    }
    let (sent, _) = h.stop_and_take().await;
    assert!(sent.is_empty(), "{sent:?}");
}

#[tokio::test]
async fn a_trigger_once_the_day_s_usage_is_used_up_opens_no_thread_and_is_reported() {
    let mut setup = answering(vec![FauxStep::text("first")]);
    setup.config.daily = DailyLimit::new(Some(NonZeroU64::MIN), None).unwrap();
    let mut h = start(setup);
    h.say("m1", None, "hello").await;
    h.answered(&thread("m1"), "first").await;
    h.triggers.start(hourly()).await.unwrap();
    match h.event().await {
        ServerEvent::Failed { key: None, error } => assert!(error.contains("the day's usage limit"), "{error}"),
        other => panic!("expected a failure, got {other:?}"),
    }
    let (sent, _) = h.stop_and_take().await;
    assert!(sent.is_empty(), "{sent:?}");
}

#[tokio::test]
async fn a_trigger_beyond_the_conversation_limit_opens_no_thread_and_is_reported() {
    let mut h = start(Setup {
        config: ServerConfig {
            max_conversations: NonZeroUsize::new(1).unwrap(),
            ..Setup::default().config
        },
        ..answering(vec![FauxStep::Hang])
    });
    h.say("m1", None, "run").await;
    h.posted(&thread("m1"), h.replies.working.clone()).await;
    h.triggers.start(hourly()).await.unwrap();
    match h.event().await {
        ServerEvent::Failed { key: None, error } => assert!(error.contains("max_conversations"), "{error}"),
        other => panic!("expected a failure, got {other:?}"),
    }
    let (sent, _) = h.stop_and_take().await;
    assert!(
        !sent
            .iter()
            .any(|sent| matches!(sent, Sent::Post { text, .. } if text == "Hourly check")),
        "{sent:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn a_title_the_platform_does_not_take_is_tried_again() {
    let mut h = start(Setup {
        refused: Some("Hourly check".into()),
        refusals: 1,
        ..answering(vec![FauxStep::text("all is well")])
    });
    h.triggers.start(hourly()).await.unwrap();
    h.posted(&the_chat(), "Hourly check").await;
    let root = h.posted(&the_chat(), "Hourly check").await;
    h.answered(&thread(&root.id.0), "all is well").await;
    h.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_trigger_whose_title_is_refused_every_time_is_reported_and_dropped() {
    let mut h = start(Setup {
        refused: Some("Hourly check".into()),
        ..Setup::default()
    });
    h.triggers.start(hourly()).await.unwrap();
    // 最后一次再试之后。
    tokio::time::sleep(Duration::from_secs(20 * 60)).await;
    for _ in 0..5 {
        h.posted(&the_chat(), "Hourly check").await;
        match h.event().await {
            ServerEvent::Failed { key: None, error } => assert!(error.contains("open a thread in C1"), "{error}"),
            other => panic!("expected a failure, got {other:?}"),
        }
    }
    // 开不出线程时，触发什么都不问。
    assert!(h.requests().is_empty());
    let backlog = h.backlog.clone();
    let (sent, _) = h.stop_and_take().await;
    assert!(sent.is_empty(), "{sent:?}");
    assert!(pending(&backlog).await.is_empty());
}

#[tokio::test]
async fn a_trigger_whose_title_was_not_taken_before_the_stop_is_begun_at_the_next_start() {
    let mut h = start(Setup {
        refused: Some("Hourly check".into()),
        ..Setup::default()
    });
    h.triggers.start(hourly()).await.unwrap();
    h.posted(&the_chat(), "Hourly check").await;
    h.event().await;

    let mut h = start(h.stopped(vec![FauxStep::text("all is well")]).await);

    let root = h.posted(&the_chat(), "Hourly check").await;
    h.answered(&thread(&root.id.0), "all is well").await;
    h.stop().await.unwrap();
}

#[tokio::test]
async fn a_trigger_is_refused_once_the_server_has_stopped() {
    let h = start(Setup::default());
    let triggers = h.triggers.clone();
    h.stop().await.unwrap();
    assert_eq!(triggers.start(hourly()).await, Err(TriggerError::Stopped));
}

#[tokio::test]
async fn talk_heard_while_a_trigger_waits_for_a_slot_is_recorded_once() {
    let mut h = start(Setup {
        steps: vec![FauxStep::Hang, FauxStep::text("all is well")],
        config: ServerConfig {
            max_running: NonZeroUsize::MIN,
            ..Setup::default().config
        },
        // 平台上这个线程的历史：等待期间有人说了一句。
        history: vec![Said {
            id: MessageId("m9".into()),
            sender: UserId(OTHER.into()),
            text: "looking".into(),
            addressee: Addressee::Nobody,
        }],
        ..Setup::default()
    });
    h.say_directly("d1", "hold the slot").await;
    let held = h.posted(&direct(), h.replies.working.clone()).await;
    h.triggers.start(hourly()).await.unwrap();
    let root = h.posted(&the_chat(), "Hourly check").await;
    h.posted(&thread(&root.id.0), h.replies.queued.clone()).await;
    h.say_as(OTHER, "m9", &root.id.0, Addressee::Nobody, "looking").await;
    h.say_directly("d2", "/cancel").await;
    h.updated(&held, h.replies.cancelled.clone()).await;
    let status = h.posted(&thread(&root.id.0), h.replies.working.clone()).await;
    h.updated(&status, "all is well").await;
    assert_eq!(
        h.requests()[1],
        ["user:U-other: looking", "user:schedule:hourly: look around"]
    );
    h.stop().await.unwrap();
}

#[tokio::test]
async fn a_person_who_writes_before_the_trigger_had_its_turn_is_answered_first() {
    let mut h = start(Setup {
        steps: vec![FauxStep::Hang, FauxStep::text("hello"), FauxStep::text("all is well")],
        config: ServerConfig {
            max_running: NonZeroUsize::MIN,
            ..Setup::default().config
        },
        ..Setup::default()
    });
    h.say_directly("d1", "hold the slot").await;
    let held = h.posted(&direct(), h.replies.working.clone()).await;
    h.triggers.start(hourly()).await.unwrap();
    let root = h.posted(&the_chat(), "Hourly check").await;
    let there = thread(&root.id.0);
    h.posted(&there, h.replies.queued.clone()).await;
    h.say("m1", Some(&root.id.0), "anybody here?").await;
    h.routed_so_far().await;
    h.say_directly("d2", "/cancel").await;
    h.updated(&held, h.replies.cancelled.clone()).await;
    // 两者各自回答：合在一起的话，说不清有没有人在场。
    h.answered(&there, "hello").await;
    h.answered(&there, "all is well").await;
    assert_eq!(h.requests()[1], ["user:U-asker: anybody here?"]);
    h.stop_with_nothing_left().await;
}

#[tokio::test]
async fn a_trigger_asked_for_again_opens_no_second_thread() {
    let mut h = start(answering(vec![FauxStep::text("all is well")]));
    h.triggers.start(hourly()).await.unwrap();
    let root = h.posted(&the_chat(), "Hourly check").await;
    h.answered(&thread(&root.id.0), "all is well").await;

    assert_eq!(h.triggers.start(hourly()).await, Ok(Kept::Again));

    let (sent, _) = h.stop_and_take().await;
    assert!(sent.is_empty(), "{sent:?}");
}

#[tokio::test]
async fn a_trigger_an_earlier_process_had_not_begun_is_begun_at_the_next_start() {
    let gate = Gate::new();
    let h = start(Setup {
        platform_gate: Some(gate.clone()),
        ..Setup::default()
    });
    // 平台还没应答标题，进程就没了：不知道它发没发出去。
    h.triggers.start(hourly()).await.unwrap();
    gate.reached().await;

    let mut h = start(h.killed(vec![FauxStep::text("all is well")]).await);

    let root = h.posted(&the_chat(), "Hourly check").await;
    h.answered(&thread(&root.id.0), "all is well").await;
    let backlog = h.backlog.clone();
    h.stop().await.unwrap();
    assert!(pending(&backlog).await.is_empty());
}

#[tokio::test]
async fn a_trigger_whose_thread_is_open_goes_on_in_it_at_the_next_start() {
    let gate = Gate::new();
    let mut h = start(Setup {
        prompt_gate: Some(gate.clone()),
        ..answering(vec![FauxStep::text("never asked")])
    });
    // 线程已经开出，提示词还没写进会话。
    h.triggers.start(hourly()).await.unwrap();
    let root = h.posted(&the_chat(), "Hourly check").await;
    let status = h.posted(&thread(&root.id.0), h.replies.working.clone()).await;
    gate.reached().await;
    let left = h.killed(vec![FauxStep::text("all is well")]).await;
    assert_eq!(pending(&left.backlog).await, ["trigger:schedule:hourly:9am", WORK]);

    let mut h = start(left);

    // 不再开一个线程，提示词在原来的线程里提出。
    h.updated(&status, h.replies.answer_below.clone()).await;
    h.answered(&thread(&root.id.0), "all is well").await;
    assert_eq!(h.requests()[0], ["user:schedule:hourly: look around"]);
    let backlog = h.backlog.clone();
    let (sent, events) = h.stop_and_take().await;
    assert!(sent.is_empty(), "{sent:?}");
    assert!(
        matches!(events.as_slice(), [ServerEvent::Triggered { .. }]),
        "{events:?}"
    );
    assert!(pending(&backlog).await.is_empty());
}

#[tokio::test]
async fn a_stop_while_a_thread_is_opened_waits_to_learn_which_thread_it_is() {
    let gate = Gate::new();
    let mut h = start(Setup {
        platform_gate: Some(gate.clone()),
        ..Setup::default()
    });
    h.triggers.start(hourly()).await.unwrap();
    let root = h.posted(&the_chat(), "Hourly check").await;
    gate.reached().await;
    h.cancel.cancel();
    for _ in 0..50 {
        tokio::task::yield_now().await;
    }
    gate.release.cancel();
    let backlog = h.backlog.clone();
    h.stop().await.unwrap();

    let left = backlog.pending().await.unwrap().remove(0).unwrap().1;
    assert!(left.contains(&root.id.0), "{left}");
}
