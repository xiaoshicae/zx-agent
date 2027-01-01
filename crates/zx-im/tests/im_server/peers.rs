//! 可以互相 @ 的其他 agent：它们的消息何时得到回答、回答 @ 谁、没有人说话时往来多久，
//! 以及不能用的同伴名单。

use zx_ai::ProviderErrorKind;

use super::*;

/// 唯一的同伴。
const REVIEWER: &str = "U-reviewer";
/// 不是同伴的机器人，例如一个集成。
const ALERTS: &str = "U-alerts";

fn reviewer() -> Peer {
    Peer {
        user: On::new(PLATFORM, UserId(REVIEWER.into())),
        name: "reviewer".into(),
        description: "reviews changes".into(),
    }
}

/// 以 reviewer 为同伴的服务器，模型按 `steps` 回答。
fn with_reviewer(steps: Vec<FauxStep>) -> Setup {
    Setup {
        config: ServerConfig {
            peers: vec![reviewer()],
            ..Setup::default().config
        },
        ..answering(steps)
    }
}

/// 同上，没有人说话时最多接下同伴的 `turns` 条消息。
fn with_reviewer_up_to(turns: usize, steps: Vec<FauxStep>) -> Setup {
    let mut setup = with_reviewer(steps);
    setup.config.max_peer_turns = NonZeroUsize::new(turns).unwrap();
    setup
}

/// @ 了 reviewer 的 `mention` 调用的参数。
fn mention_reviewer() -> serde_json::Value {
    json!({"text": "mentioned", "details": reviewer().mention_details()})
}

/// 模型用工具 @ reviewer 一次。
fn asks_reviewer() -> FauxStep {
    FauxStep::tool_call("c1", "mention", mention_reviewer())
}

impl Harness {
    /// 机器人 `sender` 在线程 m1 里写给 `addressee`。
    async fn bot_says(&self, sender: &str, id: &str, addressee: Addressee, text: &str) {
        let mut message = group_message(CHAT, id, Some("m1"), sender, addressee, text);
        if let Inbound::Message(message) = &mut message {
            message.sender_kind = SenderKind::Bot;
        }
        self.inject.send(message).await.unwrap();
    }

    /// reviewer 在线程 m1 里 @ 本机器人。
    async fn reviewer_says(&self, id: &str, text: &str) {
        self.bot_says(REVIEWER, id, Addressee::Bot, text).await;
    }

    /// 期望线程 m1 里的一条消息 @ 了 reviewer，写着 `text`。
    async fn mentioned_reviewer(&mut self, text: &str) {
        let expected = Sent::Mention {
            to: thread("m1"),
            user: UserId(REVIEWER.into()),
            text: text.into(),
        };
        assert_eq!(self.next().await, expected);
    }

    /// 期望线程 m1 里的一次运行以 `answer` 回答人：回答是单独的一条消息，状态说明它在下面。
    async fn answers_people(&mut self, answer: &str) {
        let status = self.posted(&thread("m1"), self.replies.working.clone()).await;
        self.posted(&thread("m1"), answer).await;
        self.updated(&status, self.replies.answer_below.clone()).await;
    }

    /// 期望线程 m1 里的一次运行以 `answer` 回答 reviewer，并 @ 它。
    async fn answers_reviewer(&mut self, answer: &str) {
        let status = self.posted(&thread("m1"), self.replies.working.clone()).await;
        self.mentioned_reviewer(answer).await;
        self.updated(&status, self.replies.answer_below.clone()).await;
    }
}

#[tokio::test]
async fn a_peer_that_asks_is_mentioned_with_the_answer() {
    let mut h = start(with_reviewer(vec![FauxStep::text("fix-login")]));
    h.reviewer_says("m2", "which branch?").await;
    h.answers_reviewer("fix-login").await;
    // 它以配置里的名字称呼，不管平台给它什么名字。
    assert_eq!(h.requests(), [["user:reviewer: which branch?"]]);
    h.stop().await.unwrap();
}

#[tokio::test]
async fn the_reply_of_a_peer_is_answered_for_people() {
    let mut h = start(with_reviewer(vec![
        asks_reviewer(),
        FauxStep::text("asked the reviewer"),
        FauxStep::text("added the limit the reviewer missed"),
    ]));
    h.say("m1", None, "fix the login").await;
    h.answers_people("asked the reviewer").await;
    h.reviewer_says("m2", "retries have no limit").await;
    h.answers_people("added the limit the reviewer missed").await;
    h.stop().await.unwrap();
}

#[tokio::test]
async fn a_peer_asked_twice_replies_twice_before_what_it_writes_is_a_question() {
    let twice = vec![
        ("c1", "mention", mention_reviewer()),
        ("c2", "mention", mention_reviewer()),
    ];
    let mut h = start(with_reviewer(vec![
        FauxStep::tool_calls(twice),
        FauxStep::text("asked both"),
        FauxStep::text("one of two"),
        FauxStep::text("two of two"),
        FauxStep::text("yes"),
    ]));
    h.say("m1", None, "have both branches reviewed").await;
    h.answers_people("asked both").await;
    h.reviewer_says("m2", "the first is fine").await;
    h.answers_people("one of two").await;
    h.reviewer_says("m3", "the second, too").await;
    h.answers_people("two of two").await;
    h.reviewer_says("m4", "shall I merge them?").await;
    h.answers_reviewer("yes").await;
    h.stop().await.unwrap();
}

#[tokio::test]
async fn a_peer_answered_with_the_tool_is_not_mentioned_again() {
    let mut h = start(with_reviewer(vec![
        asks_reviewer(),
        FauxStep::text("told the reviewer"),
        FauxStep::text("it is"),
    ]));
    h.reviewer_says("m2", "which branch?").await;
    h.answers_people("told the reviewer").await;
    // 那次 @ 是回答，不是提问，所以它接着写的也是提问。
    h.reviewer_says("m3", "is it pushed?").await;
    h.answers_reviewer("it is").await;
    h.stop().await.unwrap();
}

#[tokio::test]
async fn a_reply_is_known_as_one_after_a_restart() {
    let store = Arc::new(MemoryStore::default());
    let mut h = start(Setup {
        store: Some(store.clone()),
        ..with_reviewer(vec![asks_reviewer(), FauxStep::text("asked the reviewer")])
    });
    h.say("m1", None, "fix the login").await;
    h.answers_people("asked the reviewer").await;
    h.stop().await.unwrap();

    let mut h = start(Setup {
        store: Some(store),
        ..with_reviewer(vec![FauxStep::text("fixed and reviewed")])
    });
    h.reviewer_says("m2", "looks fine").await;
    h.answers_people("fixed and reviewed").await;
    h.stop().await.unwrap();
}

#[tokio::test]
async fn only_a_peer_that_mentions_the_bot_is_answered() {
    let mut h = start(with_reviewer(vec![FauxStep::text("hello"), FauxStep::text("the disk")]));
    h.say("m1", None, "hi").await;
    h.answers_people("hello").await;
    h.bot_says(ALERTS, "m2", Addressee::Bot, "the disk is full").await;
    h.bot_says(REVIEWER, "m3", Addressee::Nobody, "looking at it").await;
    h.say("m4", Some("m1"), "what happened?").await;
    h.answers_people("the disk").await;
    assert_eq!(
        h.requests()[1],
        [
            "user:U-asker: hi",
            "assistant:hello",
            "user:U-alerts: the disk is full",
            "user:reviewer: looking at it",
            "user:U-asker: what happened?",
        ]
    );
    h.stop().await.unwrap();
}

#[tokio::test]
async fn a_person_goes_on_without_a_mention_after_a_peer_spoke() {
    let mut h = start(with_reviewer(vec![
        asks_reviewer(),
        FauxStep::text("asked the reviewer"),
        FauxStep::text("fixed and reviewed"),
        FauxStep::text("opened"),
    ]));
    h.say("m1", None, "fix the login").await;
    h.answers_people("asked the reviewer").await;
    h.bot_says(REVIEWER, "m2", Addressee::Nobody, "Working…").await;
    h.reviewer_says("m3", "looks fine").await;
    h.answers_people("fixed and reviewed").await;
    h.say_as(ASKER, "m4", "m1", Addressee::Nobody, "then open a pull request")
        .await;
    h.answers_people("opened").await;
    h.stop().await.unwrap();
}

#[tokio::test]
async fn what_a_peer_writes_is_no_command() {
    let mut h = start(with_reviewer(vec![FauxStep::text("no")]));
    h.reviewer_says("m2", "/new").await;
    h.answers_reviewer("no").await;
    assert_eq!(h.requests(), [["user:reviewer: /new"]]);
    h.stop().await.unwrap();
}

#[tokio::test]
async fn what_a_peer_writes_during_a_run_is_answered_after_it() {
    let gate = Gate::new();
    let mut h = start(Setup {
        answer_gate: Some(gate.clone()),
        ..with_reviewer(vec![FauxStep::text("fixed"), FauxStep::text("fix-login")])
    });
    h.say("m1", None, "fix the login").await;
    let status = h.posted(&thread("m1"), h.replies.working.clone()).await;
    gate.reached().await;
    h.reviewer_says("m2", "which branch?").await;
    h.acknowledged(&thread("m1"), "m2").await;
    gate.release.cancel();
    h.posted(&thread("m1"), "fixed").await;
    h.updated(&status, h.replies.answer_below.clone()).await;
    h.answers_reviewer("fix-login").await;
    h.stop().await.unwrap();
}

#[tokio::test]
async fn a_peer_gets_the_last_answer_of_a_run_that_a_person_joined() {
    let gate = Gate::new();
    let mut h = start(Setup {
        answer_gate: Some(gate.clone()),
        ..with_reviewer(vec![
            FauxStep::text("fix-login"),
            FauxStep::text("fix-login, tests pass"),
        ])
    });
    h.reviewer_says("m2", "which branch?").await;
    let status = h.posted(&thread("m1"), h.replies.working.clone()).await;
    gate.reached().await;
    h.say("m3", Some("m1"), "say whether the tests pass, too").await;
    h.acknowledged(&thread("m1"), "m3").await;
    gate.release.cancel();
    h.posted(&thread("m1"), "fix-login").await;
    h.updated(&status, h.replies.answer_below.clone()).await;
    h.answers_reviewer("fix-login, tests pass").await;
    h.stop().await.unwrap();
}

#[tokio::test]
async fn people_are_answered_before_a_peer_that_wrote_first() {
    let mut setup = with_reviewer(vec![
        FauxStep::Hang,
        FauxStep::text("for the asker"),
        FauxStep::text("for the reviewer"),
    ]);
    setup.config.max_running = NonZeroUsize::MIN;
    let mut h = start(setup);
    let replies = h.replies.clone();
    // 私聊的运行持有唯一的名额，线程里的提问都在等它。
    h.say_directly("d1", "wait").await;
    let running = h.posted(&direct(), &replies.working).await;
    h.reviewer_says("m2", "which branch?").await;
    h.posted(&thread("m1"), &replies.queued).await;
    h.say("m3", Some("m1"), "is it done?").await;
    // 线程按顺序处理消息：答复了这条命令，就已经收下了前一条。
    h.say("m4", Some("m1"), "/compact").await;
    h.posted(&thread("m1"), &replies.busy).await;
    h.say_directly("d2", "/cancel").await;
    h.updated(&running, &replies.cancelled).await;
    h.answers_people("for the asker").await;
    h.answers_reviewer("for the reviewer").await;
    h.stop().await.unwrap();
}

#[tokio::test]
async fn agents_go_back_and_forth_as_often_as_allowed_and_then_wait_for_a_person() {
    let mut h = start(with_reviewer_up_to(
        2,
        vec![
            FauxStep::text("one"),
            FauxStep::text("two"),
            FauxStep::text("going on"),
            FauxStep::text("four"),
        ],
    ));
    h.reviewer_says("m2", "first").await;
    h.answers_reviewer("one").await;
    h.reviewer_says("m3", "second").await;
    h.answers_reviewer("two").await;
    h.reviewer_says("m4", "third").await;
    h.posted(&thread("m1"), h.replies.peer_limit.clone()).await;
    h.say("m5", Some("m1"), "go on").await;
    h.answers_people("going on").await;
    // 没得到回答的那条留在会话里。
    assert_eq!(h.requests()[2][4..], ["user:reviewer: third", "user:U-asker: go on"]);
    h.reviewer_says("m6", "fourth").await;
    h.answers_reviewer("four").await;
    h.stop().await.unwrap();
}

#[tokio::test]
async fn a_person_speaking_to_anyone_lets_agents_go_on() {
    let mut h = start(with_reviewer_up_to(
        1,
        vec![FauxStep::text("one"), FauxStep::text("two")],
    ));
    h.reviewer_says("m2", "first").await;
    h.answers_reviewer("one").await;
    h.say_as(OTHER, "m3", "m1", Addressee::Others, "carry on, both of you")
        .await;
    h.reviewer_says("m4", "second").await;
    h.answers_reviewer("two").await;
    h.stop().await.unwrap();
}

#[tokio::test]
async fn another_bot_speaking_does_not_let_agents_go_on() {
    let mut h = start(with_reviewer_up_to(1, vec![FauxStep::text("one")]));
    h.reviewer_says("m2", "first").await;
    h.answers_reviewer("one").await;
    h.bot_says(ALERTS, "m3", Addressee::Others, "deployed").await;
    h.reviewer_says("m4", "second").await;
    h.posted(&thread("m1"), h.replies.peer_limit.clone()).await;
    h.stop().await.unwrap();
}

#[tokio::test]
async fn a_run_that_fails_or_is_cancelled_mentions_nobody() {
    let mut h = start(with_reviewer(vec![
        FauxStep::fail(ProviderErrorKind::AccessDenied, "no key"),
        FauxStep::Hang,
    ]));
    h.reviewer_says("m2", "which branch?").await;
    h.answered(&thread("m1"), &format!("{}no key", h.replies.failed)).await;
    h.reviewer_says("m3", "which branch, then?").await;
    let status = h.posted(&thread("m1"), h.replies.working.clone()).await;
    h.say("m4", Some("m1"), "/cancel").await;
    h.updated(&status, h.replies.cancelled.clone()).await;
    let (sent, _) = h.stop_and_take().await;
    assert!(sent.is_empty(), "{sent:?}");
}

#[tokio::test]
async fn cancel_and_new_drop_what_a_peer_wrote_during_the_run() {
    for command in ["/cancel", "/new"] {
        let mut h = start(with_reviewer(vec![FauxStep::Hang, FauxStep::text("hello")]));
        h.say("m1", None, "wait").await;
        let status = h.posted(&thread("m1"), h.replies.working.clone()).await;
        h.reviewer_says("m2", "which branch?").await;
        h.acknowledged(&thread("m1"), "m2").await;
        h.say("m3", Some("m1"), command).await;
        h.updated(&status, h.replies.cancelled.clone()).await;
        if command == "/new" {
            h.posted(&thread("m1"), h.replies.new_session.clone()).await;
        }
        h.say("m4", Some("m1"), "hi").await;
        h.answers_people("hello").await;
        let asked = h.requests().pop().unwrap();
        assert!(
            !asked.iter().any(|message| message.contains("which branch?")),
            "{command}: {asked:?}"
        );
        h.stop().await.unwrap();
    }
}

#[tokio::test]
async fn stopping_leaves_what_a_peer_wrote_during_the_run_in_the_backlog() {
    let mut h = start(with_reviewer(vec![FauxStep::Hang]));
    let backlog = h.backlog.clone();
    h.say("m1", None, "wait").await;
    h.posted(&thread("m1"), h.replies.working.clone()).await;
    h.reviewer_says("m2", "which branch?").await;
    h.acknowledged(&thread("m1"), "m2").await;
    h.stop().await.unwrap();
    assert_eq!(pending(&backlog).await, [WORK, "m2"]);
}

#[tokio::test]
async fn an_answer_that_may_not_have_reached_a_peer_is_sent_to_it_again() {
    let mut first = start(Setup {
        updates: Updates::Hang,
        ..with_reviewer(vec![FauxStep::text("main")])
    });
    first.reviewer_says("m1", "which branch?").await;
    first.answers_reviewer("main").await;

    let mut h = start(Setup {
        config: with_reviewer(Vec::new()).config,
        ..first.killed(Vec::new()).await
    });

    h.mentioned_reviewer("main").await;
    assert!(h.requests().is_empty());
    h.stop().await.unwrap();
}

#[tokio::test]
async fn a_peer_s_question_is_still_answered_to_it_after_a_restart() {
    let mut h = start(with_reviewer(vec![FauxStep::Hang]));
    h.reviewer_says("m1", "which branch?").await;
    let status = h.posted(&thread("m1"), h.replies.working.clone()).await;
    h.requested(1).await;
    let left = h.stopped(vec![FauxStep::text("main")]).await;

    let mut h = start(Setup {
        config: with_reviewer(Vec::new()).config,
        ..left
    });

    h.updated(&status, h.replies.working.clone()).await;
    h.mentioned_reviewer("main").await;
    h.updated(&status, h.replies.answer_below.clone()).await;
    h.stop().await.unwrap();
}

#[tokio::test]
async fn an_answer_in_a_direct_chat_still_replaces_its_status() {
    let mut h = start(with_reviewer(vec![FauxStep::text("hello")]));
    h.say_directly("d1", "hi").await;
    h.answered(&direct(), "hello").await;
    h.stop().await.unwrap();
}

#[tokio::test]
async fn a_long_answer_to_a_peer_is_text_that_it_can_read() {
    let mut setup = with_reviewer(vec![FauxStep::text("a report of more than ten characters")]);
    setup.config.long_answer_chars = NonZeroUsize::new(10).unwrap();
    let mut h = start(setup);
    h.reviewer_says("m2", "what did you change?").await;
    h.answers_reviewer("a report of more than ten characters").await;
    h.stop().await.unwrap();
}

#[tokio::test]
async fn an_answer_to_a_peer_longer_than_a_message_mentions_it_in_the_last_one() {
    let (first, last) = ("a".repeat(4000), "b".repeat(10));
    let mut h = start(with_reviewer(vec![FauxStep::text(format!("{first}{last}"))]));
    h.reviewer_says("m2", "what did you change?").await;
    let status = h.posted(&thread("m1"), h.replies.working.clone()).await;
    h.posted(&thread("m1"), first).await;
    h.mentioned_reviewer(&last).await;
    h.updated(&status, h.replies.answer_below.clone()).await;
    h.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn each_message_of_a_long_answer_to_a_peer_has_the_time_limit_to_itself() {
    let mut h = start(Setup {
        // 平台收下两条就超过一次调用的时限，30 秒。
        pace: Some(Duration::from_secs(16)),
        ..with_reviewer(vec![FauxStep::text("a".repeat(4010))])
    });
    h.reviewer_says("m2", "what did you change?").await;
    h.posted(&thread("m1"), h.replies.working.clone()).await;
    h.posted(&thread("m1"), "a".repeat(4000)).await;
    h.mentioned_reviewer(&"a".repeat(10)).await;
    let (_, events) = h.stop_and_take().await;
    assert!(events.is_empty(), "{events:?}");
}

#[tokio::test]
async fn a_long_answer_to_a_peer_whose_first_message_is_refused_takes_the_place_of_the_status() {
    let (first, last) = ("a".repeat(4000), "b".repeat(10));
    let mut h = start(Setup {
        refused: Some(first.clone()),
        ..with_reviewer(vec![FauxStep::text(format!("{first}{last}"))])
    });
    h.reviewer_says("m2", "what did you change?").await;
    let status = h.posted(&thread("m1"), h.replies.working.clone()).await;
    h.posted(&thread("m1"), first.clone()).await;
    h.updated(&status, first).await;
    h.posted(&thread("m1"), last).await;
    h.stop().await.unwrap();
}

#[tokio::test]
async fn an_answer_whose_mention_is_refused_takes_the_place_of_the_status() {
    let mut h = start(Setup {
        refused: Some("fix-login".into()),
        ..with_reviewer(vec![FauxStep::text("fix-login")])
    });
    h.reviewer_says("m2", "which branch?").await;
    let status = h.posted(&thread("m1"), h.replies.working.clone()).await;
    h.mentioned_reviewer("fix-login").await;
    h.updated(&status, "fix-login").await;
    assert_eq!(
        h.event().await,
        ServerEvent::Failed {
            key: Some(key("m1")),
            error: "cannot mention U-reviewer: mention refused".into(),
        }
    );
    h.stop().await.unwrap();
}

#[tokio::test]
async fn peers_where_the_channel_talks_to_no_bots_are_a_configuration_error() {
    let h = start(Setup {
        talks_to_bots: false,
        ..with_reviewer(Vec::new())
    });
    match h.server.await.unwrap() {
        Err(ImError::Config(error)) => assert_eq!(
            error,
            "peers are listed on fake, whose channel does not talk to other bots"
        ),
        other => panic!("expected a configuration error, got {other:?}"),
    }
}

#[test]
fn a_server_is_not_made_with_a_peer_given_twice() {
    let config = ServerConfig {
        peers: vec![reviewer(), reviewer()],
        ..Setup::default().config
    };
    assert_eq!(
        refused_config(config),
        "more than one peer on fake has the user \"U-reviewer\""
    );
}

#[tokio::test]
async fn a_stop_while_a_run_is_being_ended_starts_no_other_run() {
    let gate = Gate::new();
    let mut setup = with_reviewer(vec![echo_call(), FauxStep::text("first"), FauxStep::text("second")]);
    setup.config.usage_store = Some(Arc::new(SlowUsage(gate.clone())));
    let mut h = start(setup);
    h.say("m1", None, "run echo").await;
    h.posted(&thread("m1"), h.replies.working.clone()).await;
    let (id, _) = h.card(&thread("m1")).await;
    // 等这次运行结束再单独回答。
    h.reviewer_says("m2", "which branch?").await;
    h.acknowledged(&thread("m1"), "m2").await;
    h.click("m1", APPROVER, &id, Choice::AllowOnce).await;
    // 运行已结束，worker 正在记它的用量：这时停机。
    gate.reached().await;
    h.cancel.cancel();
    gate.release.cancel();
    let (backlog, working) = (h.backlog.clone(), h.replies.working.clone());
    let provider = Arc::clone(&h.sessions);
    let (sent, _) = h.stop_and_take().await;
    let started: Vec<_> = sent
        .iter()
        .filter(|sent| matches!(sent, Sent::Post { text, .. } if *text == working))
        .collect();
    assert_eq!(pending(&backlog).await, ["m2"], "the question waits for the next start");
    assert!(started.is_empty(), "work started after the stop: {sent:?}");
    assert_eq!(provider.provider.requests().len(), 2);
}
