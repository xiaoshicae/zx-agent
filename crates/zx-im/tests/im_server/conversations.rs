//! 消息属于哪个对话、何时得到回答：线程、私聊、不 @ 也接着对话、人与人之间的闲谈，
//! 以及机器人在线程里的第一个会话之前那里说过的话。

use super::*;

#[tokio::test]
async fn a_message_in_the_chat_is_answered_in_a_thread_under_it() {
    let mut h = start(answering(vec![FauxStep::text("answer")]));
    h.say("m1", None, "hello").await;
    h.answered(&thread("m1"), "answer").await;
    assert_eq!(h.requests(), [["user:U-asker: hello"]]);
    h.stop().await.unwrap();
}

#[tokio::test]
async fn a_reply_in_the_thread_continues_its_session() {
    let mut h = start(answering(vec![FauxStep::text("one"), FauxStep::text("two")]));
    h.say("m1", None, "first").await;
    h.answered(&thread("m1"), "one").await;
    h.say("m2", Some("m1"), "second").await;
    h.answered(&thread("m1"), "two").await;
    assert_eq!(
        h.requests()[1],
        ["user:U-asker: first", "assistant:one", "user:U-asker: second"]
    );
    assert_eq!(h.sessions.opened.load(Ordering::SeqCst), 1);
    h.stop().await.unwrap();
}

#[tokio::test]
async fn each_thread_has_a_session_of_its_own() {
    let mut h = start(answering(vec![FauxStep::text("one"), FauxStep::text("two")]));
    h.say("m1", None, "first").await;
    h.answered(&thread("m1"), "one").await;
    h.say("m2", None, "unrelated").await;
    h.answered(&thread("m2"), "two").await;
    assert_eq!(h.requests()[1], ["user:U-asker: unrelated"]);
    assert_eq!(h.sessions.opened.load(Ordering::SeqCst), 2);
    h.stop().await.unwrap();
}

#[tokio::test]
async fn the_operator_hears_where_a_refused_message_came_from_and_who_wrote_it() {
    let mut h = start(Setup::default());
    let refused = |root: &str| Destination {
        chat: ChatId("C2".into()),
        thread: Some(ThreadId(root.into())),
    };
    h.say_in("C2", "m1", None, "hello").await;
    h.posted(&refused("m1"), h.replies.unauthorized.clone()).await;
    // 那里人与人之间的闲谈不会被拒绝，所以运维人员不会得知；路由按顺序接收消息，
    // 所以之后那条消息被拒绝，说明这条闲谈已被略过。
    let talk = group_message("C2", "m2", Some("m1"), "U-other", Addressee::Nobody, "lunch?");
    h.inject.send(talk).await.unwrap();
    h.say_in("C2", "m3", None, "again").await;
    h.posted(&refused("m3"), h.replies.unauthorized.clone()).await;
    assert_eq!(h.sessions.opened.load(Ordering::SeqCst), 0);
    assert!(h.requests().is_empty());
    let (_, events) = h.stop_and_take().await;
    let unauthorized = |root: &str| ServerEvent::Unauthorized {
        key: SessionKey {
            platform: PLATFORM.into(),
            at: refused(root),
        },
        user: UserId(ASKER.into()),
    };
    assert_eq!(events, [unauthorized("m1"), unauthorized("m3")]);
}

#[tokio::test]
async fn a_direct_chat_is_one_conversation_answered_in_the_chat() {
    let mut h = start(answering(vec![FauxStep::text("one"), FauxStep::text("two")]));
    h.say_directly("d1", "first").await;
    h.answered(&direct(), "one").await;
    h.say_directly("d2", "second").await;
    h.answered(&direct(), "two").await;
    // 只有一个人：话语前不加名字。
    assert_eq!(h.requests()[1], ["user:first", "assistant:one", "user:second"]);
    assert_eq!(h.sessions.opened.load(Ordering::SeqCst), 1);
    h.stop().await.unwrap();
}

#[tokio::test]
async fn the_session_records_the_sender_of_each_message_it_answers_as_its_actor() {
    let mut h = start(answering(vec![FauxStep::text("one"), FauxStep::text("two")]));
    h.say("m1", None, "first").await;
    h.answered(&thread("m1"), "one").await;
    h.say_as(OTHER, "m2", "m1", Addressee::Bot, "second").await;
    h.answered(&thread("m1"), "two").await;

    let id = h.sessions.of(&key("m1")).await.unwrap().remove(0);
    let stored = Transcript::snapshot(h.sessions.store.read(&id).await.unwrap()).unwrap();
    let actors: Vec<Option<&str>> = stored
        .entries()
        .iter()
        .filter_map(|entry| match &entry.kind {
            EntryKind::Message(entry) if matches!(entry.message, Message::User(_)) => Some(entry.actor.as_deref()),
            _ => None,
        })
        .collect();
    assert_eq!(actors, [Some(ASKER), Some(OTHER)]);
    h.stop().await.unwrap();
}

#[tokio::test]
async fn talk_in_a_thread_the_bot_never_joined_reaches_neither_a_worker_nor_the_store() {
    let mut h = start(answering(vec![FauxStep::text("hi")]));
    for id in ["m2", "m3", "m4"] {
        h.say_as(OTHER, id, "m1", Addressee::Nobody, "talk among people").await;
    }
    // 私聊中的 @，在路由略过闲谈之后得到回答：路由按到达顺序分派。
    h.say_directly("d1", "hello").await;
    h.answered(&direct(), "hi").await;

    assert_eq!(h.sessions.indexed.load(Ordering::SeqCst), 1, "read once, at the start");
    assert_eq!(h.sessions.listed.load(Ordering::SeqCst), 0);
    assert_eq!(h.sessions.opened.load(Ordering::SeqCst), 1, "the direct chat's session");
    h.stop().await.unwrap();
}

#[tokio::test]
async fn a_conversation_of_an_earlier_process_is_followed_without_a_mention() {
    let mut h = start(answering(vec![FauxStep::text("first")]));
    h.say_as(ASKER, "m2", "m1", Addressee::Bot, "first").await;
    h.answered(&thread("m1"), "first").await;
    let store = Arc::clone(&h.sessions.store);
    h.stop().await.unwrap();

    // 基于同一存储的新服务器，如同重启之后。
    let mut h = start(Setup {
        store: Some(store),
        ..answering(vec![FauxStep::text("second")])
    });
    h.say_as(OTHER, "m3", "m1", Addressee::Nobody, "said while the bot was away")
        .await;
    h.say_as(ASKER, "m4", "m1", Addressee::Bot, "again").await;
    h.answered(&thread("m1"), "second").await;
    let request = &h.requests()[0];
    assert!(
        request
            .iter()
            .any(|message| message.contains("said while the bot was away")),
        "{request:?}"
    );
    h.stop().await.unwrap();
}

#[tokio::test]
async fn a_thread_the_bot_joins_after_talk_it_passed_by_is_followed_from_then_on() {
    let mut h = start(Setup {
        config: ServerConfig {
            idle: Duration::from_millis(20),
            ..Setup::default().config
        },
        ..answering(vec![FauxStep::text("one"), FauxStep::text("two")])
    });
    h.say_as(OTHER, "m2", "m1", Addressee::Nobody, "before the bot").await;
    h.say_as(ASKER, "m3", "m1", Addressee::Bot, "first").await;
    h.answered(&thread("m1"), "one").await;
    while h.event().await != (ServerEvent::Released { key: key("m1") }) {}

    // 机器人现在已参与进来：那里没有 @ 它的闲谈也会进入对话，作为它下一次回答读到的上下文，
    // 无论路由仍持有该线程的 worker，还是重新查找该线程。
    h.say_as(OTHER, "m4", "m1", Addressee::Nobody, "the cache was flushed")
        .await;
    h.say_as(ASKER, "m5", "m1", Addressee::Bot, "second").await;
    h.answered(&thread("m1"), "two").await;
    let request = &h.requests()[1];
    assert!(
        request.iter().any(|message| message.contains("the cache was flushed")),
        "{request:?}"
    );
    h.stop().await.unwrap();
}

#[tokio::test]
async fn the_person_just_answered_goes_on_without_a_mention() {
    let mut h = start(answering(vec![FauxStep::text("one"), FauxStep::text("two")]));
    h.say("m1", None, "first").await;
    h.answered(&thread("m1"), "one").await;
    h.say_as(ASKER, "m2", "m1", Addressee::Nobody, "and then?").await;
    h.answered(&thread("m1"), "two").await;
    assert_eq!(
        h.requests()[1],
        ["user:U-asker: first", "assistant:one", "user:U-asker: and then?"]
    );
    h.stop().await.unwrap();
}

#[tokio::test]
async fn talk_between_people_in_the_thread_is_recorded_but_not_answered() {
    let mut h = start(Setup {
        names: HashMap::from([(OTHER.to_string(), "Li".to_string())]),
        ..answering(vec![FauxStep::text("one"), FauxStep::text("two")])
    });
    h.say("m1", None, "why is checkout slow?").await;
    h.answered(&thread("m1"), "one").await;
    // 提问者转向别人，对方回答；然后提问者不 @ 机器人就说话。
    h.say_as(ASKER, "m2", "m1", Addressee::Others, "@Li any idea?").await;
    h.say_as(OTHER, "m3", "m1", Addressee::Nobody, "the cache was flushed")
        .await;
    h.say_as(ASKER, "m4", "m1", Addressee::Nobody, "makes sense").await;
    // 只有 @ 才能让机器人回来；它没回答的内容在它的上下文里。
    h.say("m5", Some("m1"), "so what now?").await;
    h.answered(&thread("m1"), "two").await;
    assert_eq!(
        h.requests()[1],
        [
            "user:U-asker: why is checkout slow?",
            "assistant:one",
            "user:U-asker: @Li any idea?",
            "user:Li: the cache was flushed",
            "user:U-asker: makes sense",
            "user:U-asker: so what now?",
        ]
    );
    h.stop().await.unwrap();
}

#[tokio::test]
async fn talk_where_the_bot_never_took_part_is_left_alone() {
    let mut h = start(answering(vec![FauxStep::text("one")]));
    h.say_as(OTHER, "m1", "t1", Addressee::Nobody, "lunch?").await;
    let elsewhere = group_message("C2", "m2", Some("t2"), OTHER, Addressee::Nobody, "lunch?");
    h.inject.send(elsewhere).await.unwrap();
    h.say("m3", None, "hello").await;
    // 服务器做的第一件事就是回答这次 @：之前没有拒绝，也没有运行。
    h.answered(&thread("m3"), "one").await;
    assert_eq!(h.sessions.opened.load(Ordering::SeqCst), 1);
    h.stop().await.unwrap();
}

/// `sender` 在机器人被 @ 之前发的、不针对特定人的消息。
fn earlier(id: &str, sender: &str, text: &str) -> Said {
    Said {
        id: MessageId(id.into()),
        sender: UserId(sender.into()),
        text: text.into(),
        addressee: Addressee::Nobody,
    }
}

/// [`earlier`]，发给 `addressee`。
fn earlier_to(addressee: Addressee, id: &str, sender: &str, text: &str) -> Said {
    Said {
        addressee,
        ..earlier(id, sender, text)
    }
}

#[tokio::test]
async fn the_first_mention_in_a_thread_reads_only_what_was_said_before_it() {
    let mut h = start(Setup {
        // 等有空闲运行名额时才读取：到那时线程在 @ 之后已经有了新消息。
        history: vec![
            earlier("t1", OTHER, "the deploy failed"),
            earlier("m2", ASKER, "why?"),
            earlier("m3", OTHER, "any news?"),
        ],
        names: HashMap::from([(OTHER.to_string(), "Li".to_string())]),
        ..answering(vec![FauxStep::text("one")])
    });
    h.say("m2", Some("t1"), "why?").await;
    h.answered(&thread("t1"), "one").await;
    assert_eq!(h.requests()[0], ["user:Li: the deploy failed", "user:U-asker: why?"]);
    h.stop().await.unwrap();
}

#[tokio::test]
async fn a_mention_in_the_chat_reads_what_was_said_there_since_the_bot_was_last_mentioned() {
    let mut h = start(Setup {
        chat: vec![
            earlier("c1", OTHER, "lunch?"),
            earlier_to(Addressee::Bot, "c2", ASKER, "is the deploy done?"),
            earlier("c3", OTHER, "the deploy failed"),
            earlier_to(Addressee::Others, "c4", OTHER, "@Wang can you look?"),
        ],
        names: HashMap::from([(OTHER.to_string(), "Li".to_string())]),
        ..answering(vec![FauxStep::text("one")])
    });
    h.say("m5", None, "why?").await;
    h.answered(&thread("m5"), "one").await;
    // 先前的 @ 以及它的对话读过的内容都被略去。
    assert_eq!(
        h.requests()[0],
        [
            "user:Li: the deploy failed",
            "user:Li: @Wang can you look?",
            "user:U-asker: why?"
        ]
    );
    h.stop().await.unwrap();
}

#[tokio::test]
async fn a_mention_in_a_chat_the_bot_was_never_mentioned_in_reads_all_that_the_platform_gives() {
    let mut h = start(Setup {
        chat: vec![
            earlier("c1", OTHER, "lunch?"),
            earlier("c2", OTHER, "the deploy failed"),
        ],
        names: HashMap::from([(OTHER.to_string(), "Li".to_string())]),
        ..answering(vec![FauxStep::text("one")])
    });
    h.say("m3", None, "why?").await;
    h.answered(&thread("m3"), "one").await;
    assert_eq!(
        h.requests()[0],
        ["user:Li: lunch?", "user:Li: the deploy failed", "user:U-asker: why?"]
    );
    h.stop().await.unwrap();
}

#[tokio::test]
async fn a_direct_message_reads_nothing_said_before_it() {
    let mut h = start(Setup {
        chat: vec![earlier("c1", OTHER, "the deploy failed")],
        ..answering(vec![FauxStep::text("one")])
    });
    h.say_directly("m2", "why?").await;
    h.answered(&direct(), "one").await;
    assert_eq!(h.requests()[0], ["user:why?"]);
    h.stop().await.unwrap();
}

#[tokio::test]
async fn a_session_started_by_new_does_not_read_what_was_said_in_the_thread() {
    let mut h = start(Setup {
        config: ServerConfig {
            idle: Duration::from_millis(20),
            ..Setup::default().config
        },
        history: vec![earlier("t1", OTHER, "the deploy failed")],
        ..answering(vec![FauxStep::text("one")])
    });
    h.say("m2", Some("t1"), "/new").await;
    h.posted(&thread("t1"), h.replies.new_session.clone()).await;
    // 释放之后，对话像打开它自己的其他会话一样打开这个会话。
    assert_eq!(h.event().await, ServerEvent::Released { key: key("t1") });
    h.say("m3", Some("t1"), "why?").await;
    h.answered(&thread("t1"), "one").await;
    assert_eq!(h.requests()[0], ["user:U-asker: why?"]);
    h.stop().await.unwrap();
}

#[tokio::test]
async fn talk_in_a_thread_after_its_session_was_released_is_still_recorded() {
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
    h.say_as(OTHER, "m2", "m1", Addressee::Nobody, "fixed it").await;
    h.say("m3", Some("m1"), "confirm?").await;
    h.answered(&thread("m1"), "two").await;
    assert_eq!(
        h.requests()[1],
        [
            "user:U-asker: first",
            "assistant:one",
            "user:U-other: fixed it",
            "user:U-asker: confirm?"
        ]
    );
    h.stop().await.unwrap();
}

#[tokio::test]
async fn talk_in_a_thread_whose_session_closed_is_recorded_in_the_session_opened_again() {
    let mut h = start(answering(vec![FauxStep::text("one"), FauxStep::text("two")]));
    h.say("m1", None, "first").await;
    h.answered(&thread("m1"), "one").await;
    // 会话在对话不知情时被关闭，就像会话无法再写入记录时自行关闭那样。
    let session = h.sessions.of(&key("m1")).await.unwrap().remove(0);
    assert!(h.agent.close_session(&session));
    h.say_as(OTHER, "m2", "m1", Addressee::Nobody, "fixed it").await;
    h.say("m3", Some("m1"), "confirm?").await;
    h.answered(&thread("m1"), "two").await;
    assert_eq!(
        h.requests()[1],
        [
            "user:U-asker: first",
            "assistant:one",
            "user:U-other: fixed it",
            "user:U-asker: confirm?"
        ]
    );
    // 重新打开的会话留给了提问：没有再设置一次。
    assert_eq!(h.sessions.opened.load(Ordering::SeqCst), 2);
    h.stop().await.unwrap();
}

#[tokio::test]
async fn talk_heard_before_a_thread_has_a_session_is_read_with_the_thread_at_the_next_mention() {
    let mut h = start(Setup {
        // 提问时平台给出的线程：其中有听到的闲谈。
        history: vec![
            earlier("t1", OTHER, "the deploy failed"),
            earlier("m3", OTHER, "any news?"),
        ],
        names: HashMap::from([(OTHER.to_string(), "Li".to_string())]),
        ..answering(vec![FauxStep::text("one")])
    });
    // 一次不建会话的 @。
    h.say("m2", Some("t1"), "/cancel").await;
    h.posted(&thread("t1"), h.replies.nothing_to_cancel.clone()).await;
    h.say_as(OTHER, "m3", "t1", Addressee::Nobody, "any news?").await;
    h.say("m4", Some("t1"), "why?").await;
    h.answered(&thread("t1"), "one").await;
    assert_eq!(
        h.requests()[0],
        ["user:Li: the deploy failed", "user:Li: any news?", "user:U-asker: why?"]
    );
    h.stop().await.unwrap();
}

#[tokio::test]
async fn a_first_session_is_made_only_once_its_thread_is_read() {
    let gate = Gate::new();
    let mut h = start(Setup {
        history_gate: Some(gate.clone()),
        ..answering(vec![FauxStep::text("hi")])
    });
    h.say_as(ASKER, "m2", "m1", Addressee::Bot, "please").await;
    gate.reached().await;
    // 提问的人不必等读完才知道消息收到了。
    h.acknowledged(&thread("m1"), "m2").await;
    assert_eq!(
        h.sessions.opened.load(Ordering::SeqCst),
        0,
        "a session that starts before its thread is read could be left without it"
    );
    gate.release.cancel();
    h.answered(&thread("m1"), "hi").await;
    h.stop().await.unwrap();
}

#[tokio::test]
async fn a_stop_while_the_earlier_talk_is_written_leaves_all_of_it_to_the_next_start() {
    let gate = Gate::new();
    let h = start(Setup {
        history: vec![
            earlier("t1", OTHER, "the deploy failed"),
            earlier("t2", OTHER, "since noon"),
        ],
        record_gate: Some(gate.clone()),
        ..answering(Vec::new())
    });
    h.say_as(ASKER, "m2", "m1", Addressee::Bot, "why?").await;
    gate.reached().await;
    h.cancel.cancel();
    // 停机先到，写入才放行。
    for _ in 0..50 {
        tokio::task::yield_now().await;
    }
    gate.release.cancel();
    let (sessions, backlog) = (h.sessions.clone(), h.backlog.clone());
    h.stop().await.unwrap();

    let id = sessions.of(&key("m1")).await.unwrap().remove(0);
    let written = sessions.store.read(&id).await.unwrap().records.join("\n");
    assert!(
        written.contains("the deploy failed") && written.contains("since noon"),
        "{written}"
    );
    assert_eq!(pending(&backlog).await, ["m2"]);
}
