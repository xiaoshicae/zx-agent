//! 聊天自己的设置：回答其对话的 agent（重启后也是）、只有他们能在那里作决定的审批人、
//! 服务器构建时没有的设置，以及名单不再含这样的聊天后服务器照常运行。

use super::*;

/// 聊天自己的 agent：用自己的模型以 `steps` 回答，会话存在 `store` 中，与服务器的 agent
/// 存放会话的地方相同。
fn own_agent(store: &Arc<MemoryStore>, steps: Vec<FauxStep>) -> (Agent, Arc<FauxProvider>) {
    let provider = Arc::new(FauxProvider::new(steps));
    let mut config = config(provider.clone(), Vec::new());
    config.retry = fast_retry(0);
    config.limits = test_limits();
    config.store = store.clone();
    (Agent::new(config).unwrap(), provider)
}

/// 假平台上 `chat` 自己的设置：`agent`，以及作为唯一审批人的 `approver`。
fn own_settings(chat: &str, agent: Option<Agent>, approver: Option<&str>) -> ChatConfig {
    ChatConfig {
        platform: PLATFORM.into(),
        chat: ChatId(chat.into()),
        agent,
        approvers: approver.map(|user| vec![UserId(user.into())]),
        daily: DailyLimit::default(),
    }
}

/// 基于 `store` 的服务器，其模型以 `steps` 回答，私聊有自己的 agent `own`。
fn start_with_own_agent(store: &Arc<MemoryStore>, steps: Vec<FauxStep>, own: Agent) -> Harness {
    let mut setup = Setup {
        steps,
        store: Some(Arc::clone(store)),
        ..Setup::default()
    };
    setup.config.chats = vec![own_settings(DIRECT, Some(own), None)];
    start(setup)
}

#[tokio::test]
async fn a_chat_with_an_agent_of_its_own_is_answered_by_it() {
    let store = Arc::new(MemoryStore::default());
    let (own, provider) = own_agent(&store, vec![FauxStep::text("from the chat's agent")]);
    let mut h = start_with_own_agent(&store, vec![FauxStep::text("from the server's agent")], own);
    h.say_directly("d1", "hello").await;
    let status = h.posted(&direct(), text(&h.replies.working)).await;
    h.updated(&status, text("from the chat's agent")).await;
    // 另一个聊天仍用服务器的 agent。
    h.say("m1", None, "hello").await;
    let status = h.posted(&thread("m1"), text(&h.replies.working)).await;
    h.updated(&status, text("from the server's agent")).await;
    assert_eq!(provider.requests().len(), 1);
    assert_eq!(h.requests(), [["user:U-asker: hello"]]);
    h.stop().await.unwrap();
}

#[tokio::test]
async fn a_conversation_with_a_chat_s_own_agent_goes_on_in_its_session_after_a_restart() {
    let store = Arc::new(MemoryStore::default());
    let (own, _) = own_agent(&store, vec![FauxStep::text("one")]);
    let mut h = start_with_own_agent(&store, Vec::new(), own);
    h.say_directly("d1", "first").await;
    let status = h.posted(&direct(), text(&h.replies.working)).await;
    h.updated(&status, text("one")).await;
    h.stop().await.unwrap();

    // 基于同一存储的新服务器，如同重启之后：聊天的 agent 建的会话，在服务器的 agent
    // 查找的地方就能找到。
    let (own, provider) = own_agent(&store, vec![FauxStep::text("two")]);
    let mut h = start_with_own_agent(&store, Vec::new(), own);
    h.say_directly("d2", "second").await;
    let status = h.posted(&direct(), text(&h.replies.working)).await;
    h.updated(&status, text("two")).await;
    assert_eq!(
        summarize(&provider.requests()[0].messages),
        ["user:first", "assistant:one", "user:second"]
    );
    h.stop().await.unwrap();
}

#[tokio::test]
async fn in_a_chat_with_approvers_of_its_own_only_they_decide() {
    let mut setup = Setup {
        steps: vec![echo_call(), FauxStep::text("finished")],
        ..Setup::default()
    };
    setup.config.chats = vec![own_settings(CHAT, None, Some(OTHER))];
    let mut h = start(setup);
    h.say("m1", None, "run echo").await;
    let status = h.posted(&thread("m1"), text(&h.replies.working)).await;
    let (id, card) = h.card(&thread("m1")).await;
    // 服务器的审批人不是这个聊天的审批人。
    h.click("m1", APPROVER, &id, Choice::AllowOnce).await;
    h.posted(&thread("m1"), text(&h.replies.not_approver)).await;
    h.click("m1", OTHER, &id, Choice::AllowOnce).await;
    h.updated(
        &card,
        Replacement::ApprovalResolved {
            card: echo_card(),
            id,
            user: Some(UserId(OTHER.into())),
            result: ApprovalResult::AllowOnce,
        },
    )
    .await;
    h.posted(&thread("m1"), text("finished")).await;
    h.updated(&status, text(&h.replies.answer_below)).await;
    h.stop().await.unwrap();
}

#[tokio::test]
async fn a_server_runs_after_a_chat_with_settings_of_its_own_left_its_lists() {
    let mut setup = Setup {
        steps: vec![FauxStep::text("still serving")],
        ..Setup::default()
    };
    setup.config.chats = vec![own_settings(DIRECT, None, Some(OTHER))];
    // 在服务器运行前替换，就像等待轮到自己服务的副本收到重载时那样：
    // 名单不再含服务器构建时带有设置的那个聊天。
    let mut h = start_after(setup, |access| {
        access.replace(
            vec![(PLATFORM.into(), ChatId(CHAT.into()))],
            vec![(PLATFORM.into(), UserId(APPROVER.into()))],
        );
    });
    h.say("m1", None, "hello").await;
    let status = h.posted(&thread("m1"), text(&h.replies.working)).await;
    h.updated(&status, text("still serving")).await;
    h.stop().await.unwrap();
}

#[test]
fn a_server_is_not_made_with_settings_of_a_chat_not_served_or_given_twice() {
    let cases = [
        (
            vec![own_settings("C9", None, Some(OTHER))],
            "the chat fake:C9 has settings of its own but is not served",
        ),
        (
            vec![
                own_settings(CHAT, None, Some(OTHER)),
                own_settings(CHAT, None, Some(APPROVER)),
            ],
            "the chat fake:C1 has settings of its own more than once",
        ),
    ];
    let (agent, _) = own_agent(&Arc::default(), Vec::new());
    for (chats, expected) in cases {
        let config = ServerConfig {
            chats,
            ..Setup::default().config
        };
        let Err(error) = Server::new(config, agent.clone(), Arc::new(NullServerSink)) else {
            panic!("a server was made, expected: {expected}");
        };
        assert!(matches!(&error, ImError::Config(text) if text == expected), "{error:?}");
    }
}

#[test]
fn a_server_is_not_made_with_an_idle_time_of_zero() {
    let (agent, _) = own_agent(&Arc::default(), Vec::new());
    let config = ServerConfig {
        idle: Duration::ZERO,
        ..Setup::default().config
    };

    let Err(error) = Server::new(config, agent, Arc::new(NullServerSink)) else {
        panic!("a server was made with an idle time of zero");
    };

    assert!(
        matches!(&error, ImError::Config(text) if text.contains("idle")),
        "{error:?}"
    );
}
