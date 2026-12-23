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
        platform: PLATFORM.into(),
        chat: ChatId(CHAT.into()),
        title: "Hourly check".into(),
        prompt: "look around".into(),
        source: "schedule:hourly".into(),
    }
}

#[tokio::test]
async fn a_trigger_opens_a_thread_with_its_title_and_answers_its_prompt_there() {
    let mut h = start(Setup {
        steps: vec![FauxStep::text("all is well")],
        ..Setup::default()
    });
    assert!(h.triggers.start(hourly()).await);
    let root = h.posted(&the_chat(), text("Hourly check")).await;
    let status = h.posted(&thread(&root.id.0), text(&h.replies.working)).await;
    h.updated(&status, text("all is well")).await;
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
    let mut h = start(Setup {
        steps: vec![FauxStep::text("all is well"), FauxStep::text("nothing new")],
        ..Setup::default()
    });
    h.triggers.start(hourly()).await;
    let root = h.posted(&the_chat(), text("Hourly check")).await;
    let status = h.posted(&thread(&root.id.0), text(&h.replies.working)).await;
    h.updated(&status, text("all is well")).await;
    h.say("m2", Some(&root.id.0), "anything else?").await;
    let status = h.posted(&thread(&root.id.0), text(&h.replies.working)).await;
    h.updated(&status, text("nothing new")).await;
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
async fn a_trigger_for_a_chat_not_served_posts_nothing_and_is_reported() {
    let mut h = start(Setup::default());
    let elsewhere = Trigger {
        chat: ChatId("C-other".into()),
        ..hourly()
    };
    h.triggers.start(elsewhere).await;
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
    let elsewhere = Trigger {
        platform: "other".into(),
        ..hourly()
    };
    h.triggers.start(elsewhere).await;
    match h.event().await {
        ServerEvent::Failed { key: None, error } => assert!(error.contains("no channel serves"), "{error}"),
        other => panic!("expected a failure, got {other:?}"),
    }
    let (sent, _) = h.stop_and_take().await;
    assert!(sent.is_empty(), "{sent:?}");
}

#[tokio::test]
async fn a_trigger_once_the_day_s_usage_is_used_up_opens_no_thread_and_is_reported() {
    let mut setup = Setup {
        steps: vec![FauxStep::text("first")],
        ..Setup::default()
    };
    setup.config.daily = DailyLimit::new(Some(NonZeroU64::MIN), None).unwrap();
    let mut h = start(setup);
    h.say("m1", None, "hello").await;
    let status = h.posted(&thread("m1"), text(&h.replies.working)).await;
    h.updated(&status, text("first")).await;
    h.triggers.start(hourly()).await;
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
        steps: vec![FauxStep::Hang],
        config: ServerConfig {
            max_conversations: NonZeroUsize::new(1).unwrap(),
            ..Setup::default().config
        },
        ..Setup::default()
    });
    h.say("m1", None, "run").await;
    h.posted(&thread("m1"), text(&h.replies.working)).await;
    h.triggers.start(hourly()).await;
    match h.event().await {
        ServerEvent::Failed { key: None, error } => assert!(error.contains("max_conversations"), "{error}"),
        other => panic!("expected a failure, got {other:?}"),
    }
    let (sent, _) = h.stop_and_take().await;
    let title = text("Hourly check");
    assert!(
        !sent
            .iter()
            .any(|sent| matches!(sent, Sent::Post { message, .. } if *message == title)),
        "{sent:?}"
    );
}

#[tokio::test]
async fn a_trigger_whose_title_cannot_be_posted_is_reported_and_dropped() {
    let mut h = start(Setup {
        refused_post: Some("Hourly check".into()),
        ..Setup::default()
    });
    h.triggers.start(hourly()).await;
    h.posted(&the_chat(), text("Hourly check")).await;
    match h.event().await {
        ServerEvent::Failed { key: None, error } => assert!(error.contains("open a thread in C1"), "{error}"),
        other => panic!("expected a failure, got {other:?}"),
    }
    // 开不出线程时，触发什么都不问。
    assert!(h.requests().is_empty());
    let (sent, _) = h.stop_and_take().await;
    assert!(sent.is_empty(), "{sent:?}");
}

#[tokio::test]
async fn a_trigger_is_refused_once_the_server_has_stopped() {
    let h = start(Setup::default());
    let triggers = h.triggers.clone();
    h.stop().await.unwrap();
    assert!(!triggers.start(hourly()).await);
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
    let held = h.posted(&direct(), text(&h.replies.working)).await;
    assert!(h.triggers.start(hourly()).await);
    let root = h.posted(&the_chat(), text("Hourly check")).await;
    h.posted(&thread(&root.id.0), text(&h.replies.queued)).await;
    h.say_as(OTHER, "m9", &root.id.0, Addressee::Nobody, "looking").await;
    h.say_directly("d2", "/cancel").await;
    h.updated(&held, text(&h.replies.cancelled)).await;
    let status = h.posted(&thread(&root.id.0), text(&h.replies.working)).await;
    h.updated(&status, text("all is well")).await;
    assert_eq!(
        h.requests()[1],
        ["user:U-other: looking", "user:schedule:hourly: look around"]
    );
    h.stop().await.unwrap();
}
