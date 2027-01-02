//! 对接假 Slack 的 Slack 通道：Socket Mode 的消息与点击、其他机器人的消息、确认、去重、重连、
//! 凭据与地址的错误；发消息、@ 同伴、审批、状态与提问卡片、限频；读线程与频道，发言人的名字；消息中的图片、发出的文件、
//! 经代理的连接，以及停机。

mod common;

use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;
use zx_ai::{Proxies, Proxy};
use zx_core::events::ApprovalResult;
use zx_im::{
    Addressee, ApprovalCard, ApprovalId, Attachment, ChatKind, Choice, Destination, ImChannel, ImError, ImageRef,
    Inbound, MessageId, MessageRef, Received, Said, SenderKind, SlackChannel, SlackConfig, UserId, WorkCard, WorkId,
    WorkState, WorkStep,
};
use zx_testing::WAIT;
use zx_testing::fake_proxy::FakeProxy;
use zx_testing::fake_slack::{Answer, BOT_TOKEN, FakeSlack};
use zx_testing::http::{read_request, response};

use self::common::im::{FullBacklog, Reports, at, earlier, printed, run_channel, run_channel_with};

const APP_TOKEN: &str = "xapp-test";

fn config(slack: &FakeSlack) -> SlackConfig {
    let mut config = SlackConfig::new(APP_TOKEN.into(), BOT_TOKEN.into(), printed());
    config.api_base = slack.api_base.clone();
    config.post_interval = Duration::ZERO;
    config
}

fn channel_with(slack: &FakeSlack, post_interval: Duration) -> Arc<SlackChannel> {
    let mut config = config(slack);
    config.post_interval = post_interval;
    Arc::new(SlackChannel::new(config).unwrap())
}

fn channel(slack: &FakeSlack) -> Arc<SlackChannel> {
    channel_with(slack, Duration::ZERO)
}

/// 为 `config` 建的通道，以及它报告的错误。
fn reporting(mut config: SlackConfig) -> (Arc<SlackChannel>, Reports) {
    let (on_error, reports) = Reports::new();
    config.on_error = on_error;
    (Arc::new(SlackChannel::new(config).unwrap()), reports)
}

fn envelope(id: &str, kind: &str, payload: &Value) -> Value {
    json!({"envelope_id": id, "type": kind, "payload": payload, "accepts_response_payload": false})
}

fn event(event: &Value) -> Value {
    json!({"type": "event_callback", "event_id": "Ev1", "event": event})
}

fn mention(ts: &str, thread: Option<&str>, text: &str) -> Value {
    let mut mention =
        json!({"type": "app_mention", "user": "U1", "text": text, "ts": ts, "channel": "C1", "event_ts": ts});
    if let Some(thread) = thread {
        mention["thread_ts"] = json!(thread);
    }
    event(&mention)
}

fn direct(ts: &str, extra: Value) -> Value {
    let mut message =
        json!({"type": "message", "channel_type": "im", "channel": "D1", "user": "U1", "text": "hi", "ts": ts});
    if let (Value::Object(message), Value::Object(extra)) = (&mut message, extra) {
        message.extend(extra);
    }
    event(&message)
}

/// U1 在频道里发的、@ 了机器人的消息。
fn message(ts: &str, at: Destination, text: &str) -> Inbound {
    said(ts, at, ChatKind::Group, Addressee::Bot, text)
}

/// U1 在私聊 D1 中发的消息。
fn direct_message(ts: &str, text: &str) -> Inbound {
    said(ts, at("D1", None), ChatKind::Direct, Addressee::Bot, text)
}

/// U1 在 `at` 发出的消息 `ts`，位于 `chat` 类的聊天中，发给 `addressee`。
fn said(ts: &str, at: Destination, chat_kind: ChatKind, addressee: Addressee, text: &str) -> Inbound {
    Inbound::Message(Received {
        id: MessageId(ts.into()),
        at,
        chat_kind,
        addressee,
        sender: UserId("U1".into()),
        sender_kind: SenderKind::Person,
        text: text.into(),
        images: Vec::new(),
        picked: None,
    })
}

/// 机器人 `sender` 在频道 C1 的 `at` 发出的消息 `ts`，发给 `addressee`。
fn said_by_bot(sender: &str, ts: &str, at: Destination, addressee: Addressee, text: &str) -> Inbound {
    Inbound::Message(Received {
        id: MessageId(ts.into()),
        at,
        chat_kind: ChatKind::Group,
        addressee,
        sender: UserId(sender.into()),
        sender_kind: SenderKind::Bot,
        text: text.into(),
        images: Vec::new(),
        picked: None,
    })
}

#[tokio::test]
async fn a_mention_is_acknowledged_and_passed_on_without_the_bot_mention() {
    let mut slack = FakeSlack::start().await;
    let mut running = run_channel(channel(&slack));
    let mut socket = slack.socket().await;
    socket.send(json!({"type": "hello", "num_connections": 1})).await;
    let text = "<@UBOT> pods in &lt;ns&gt; &amp; logs";
    socket
        .send(envelope("e1", "events_api", &mention("1.000100", None, text)))
        .await;
    assert_eq!(socket.receive().await, json!({"envelope_id": "e1"}));
    assert_eq!(
        running.next().await,
        message("1.000100", at("C1", None), "pods in <ns> & logs")
    );
    assert_eq!(slack.calls("auth.test")[0].authorization, format!("Bearer {BOT_TOKEN}"));
    assert_eq!(
        slack.calls("apps.connections.open")[0].authorization,
        format!("Bearer {APP_TOKEN}")
    );
}

#[tokio::test]
async fn the_web_api_and_the_socket_mode_connection_go_through_the_proxy_with_its_credentials() {
    let mut slack = FakeSlack::start().await;
    let proxy = FakeProxy::start().await;
    let mut config = config(&slack);
    config.proxy = Proxy::Through(Proxies {
        http: Some(proxy.url(Some("bot:p%40ss"))),
        ..Proxies::default()
    });
    let mut running = run_channel(Arc::new(SlackChannel::new(config).unwrap()));
    let mut socket = slack.socket().await;
    socket
        .send(envelope("e1", "events_api", &mention("1.000100", None, "<@UBOT> hi")))
        .await;
    assert_eq!(running.next().await, message("1.000100", at("C1", None), "hi"));

    // `bot:p@ss`，代理 URL 中的用户名与密码，已解码。
    let credentials = Some("Basic Ym90OnBAc3M=".to_string());
    let asked = proxy.asked();
    let api_call = format!("POST {}/auth.test", slack.api_base);
    assert!(
        asked
            .iter()
            .any(|asked| asked.line == api_call && asked.authorization == credentials),
        "{asked:?}"
    );
    assert!(
        asked
            .iter()
            .any(|asked| asked.line.starts_with("CONNECT 127.0.0.1:") && asked.authorization == credentials),
        "{asked:?}"
    );
}

#[tokio::test]
async fn a_mention_in_a_thread_names_the_thread() {
    let mut slack = FakeSlack::start().await;
    let mut running = run_channel(channel(&slack));
    let mut socket = slack.socket().await;
    socket
        .send(envelope(
            "e1",
            "events_api",
            &mention("1.000200", Some("1.000100"), "<@UBOT> more"),
        ))
        .await;
    assert_eq!(
        running.next().await,
        message("1.000200", at("C1", Some("1.000100")), "more")
    );
}

#[tokio::test]
async fn direct_messages_are_passed_on_but_not_the_bots_own_or_edits() {
    let mut slack = FakeSlack::start().await;
    let mut running = run_channel(channel(&slack));
    let mut socket = slack.socket().await;
    let ignored = [
        direct("2.1", json!({"bot_id": "BBOT"})),
        direct("2.2", json!({"user": "UBOT"})),
        direct("2.3", json!({"subtype": "message_changed"})),
        event(
            &json!({"type": "message", "channel_type": "channel", "channel": "C1", "user": "U1", "text": "chatter", "ts": "2.4"}),
        ),
    ];
    for (n, payload) in ignored.into_iter().enumerate() {
        let id = format!("ignored{n}");
        socket.send(envelope(&id, "events_api", &payload)).await;
        assert_eq!(socket.receive().await, json!({ "envelope_id": id }));
    }
    socket
        .send(envelope("e1", "events_api", &direct("2.5", json!({}))))
        .await;
    assert_eq!(running.next().await, direct_message("2.5", "hi"));
}

#[tokio::test]
async fn a_redelivered_message_is_passed_on_once() {
    let mut slack = FakeSlack::start().await;
    let mut running = run_channel(channel(&slack));
    let mut socket = slack.socket().await;
    socket
        .send(envelope("e1", "events_api", &mention("3.1", None, "<@UBOT> once")))
        .await;
    socket
        .send(envelope("e2", "events_api", &mention("3.1", None, "<@UBOT> once")))
        .await;
    socket
        .send(envelope("e3", "events_api", &mention("3.2", None, "<@UBOT> next")))
        .await;
    for id in ["e1", "e2", "e3"] {
        assert_eq!(socket.receive().await, json!({ "envelope_id": id }));
    }
    assert_eq!(running.next().await, message("3.1", at("C1", None), "once"));
    assert_eq!(running.next().await, message("3.2", at("C1", None), "next"));
}

#[tokio::test]
async fn a_message_that_cannot_be_kept_is_reported_and_left_unacknowledged() {
    let mut slack = FakeSlack::start().await;
    let (channel, mut reports) = reporting(config(&slack));
    let mut running = run_channel_with(channel, Arc::new(FullBacklog));
    let mut socket = slack.socket().await;
    socket
        .send(envelope("e1", "events_api", &mention("5.1", None, "<@UBOT> keep me")))
        .await;
    // 没有消息要保存的信封也会确认；第一个信封没有确认。
    socket
        .send(envelope("e2", "events_api", &direct("5.2", json!({"bot_id": "BBOT"}))))
        .await;
    assert_eq!(socket.receive().await, json!({ "envelope_id": "e2" }));
    let report = reports.next().await;
    assert!(
        report.contains("cannot keep message 5.1: no space left on device"),
        "{report}"
    );
    assert!(running.nothing_passed());
}

#[tokio::test]
async fn a_button_click_becomes_a_decision_in_the_cards_thread() {
    let mut slack = FakeSlack::start().await;
    let mut running = run_channel(channel(&slack));
    let mut socket = slack.socket().await;
    let click = |action: &str| {
        json!({
            "type": "block_actions",
            "user": {"id": "U2"},
            "channel": {"id": "C1"},
            "container": {"type": "message", "message_ts": "4.2", "channel_id": "C1", "thread_ts": "4.1"},
            "message": {"ts": "4.2", "thread_ts": "4.1"},
            "actions": [{"action_id": action, "value": "4.1/A1", "type": "button"}],
        })
    };
    socket
        .send(envelope("i0", "interactive", &click("something_else")))
        .await;
    socket.send(envelope("i1", "interactive", &click("zx_deny"))).await;
    assert_eq!(socket.receive().await, json!({"envelope_id": "i0"}));
    assert_eq!(socket.receive().await, json!({"envelope_id": "i1"}));
    assert_eq!(
        running.next().await,
        Inbound::Decision {
            at: at("C1", Some("4.1")),
            user: UserId("U2".into()),
            approval: ApprovalId("A1".into()),
            choice: Choice::Deny,
        }
    );
}

#[tokio::test]
async fn a_click_finds_its_thread_in_the_button_value() {
    let mut slack = FakeSlack::start().await;
    let mut running = run_channel(channel(&slack));
    let mut socket = slack.socket().await;
    // 只有 block_actions 参考文档记载的字段：除了值以外，哪里都没有线程。
    let click = json!({
        "type": "block_actions",
        "user": {"id": "U2"},
        "container": {"type": "message", "message_ts": "4.2", "channel_id": "C1"},
        "message": {"ts": "4.2"},
        "actions": [{"action_id": "zx_allow_once", "value": "4.1/A2", "type": "button"}],
    });
    socket.send(envelope("i1", "interactive", &click)).await;
    assert_eq!(
        running.next().await,
        Inbound::Decision {
            at: at("C1", Some("4.1")),
            user: UserId("U2".into()),
            approval: ApprovalId("A2".into()),
            choice: Choice::AllowOnce,
        }
    );
}

#[tokio::test]
async fn a_click_on_a_direct_message_card_that_was_replied_to_is_of_the_direct_message() {
    let mut slack = FakeSlack::start().await;
    let mut running = run_channel(channel(&slack));
    let mut socket = slack.socket().await;
    // 有人回复了卡片，所以它现在是一个线程的第一条消息；卡片属于私聊，值里没有线程。
    let click = json!({
        "type": "block_actions",
        "user": {"id": "U1"},
        "channel": {"id": "D1"},
        "container": {"type": "message", "message_ts": "4.2", "channel_id": "D1", "thread_ts": "4.2"},
        "message": {"ts": "4.2", "thread_ts": "4.2"},
        "actions": [{"action_id": "zx_allow_once", "value": "/A3", "type": "button"}],
    });
    socket.send(envelope("i1", "interactive", &click)).await;
    assert_eq!(
        running.next().await,
        Inbound::Decision {
            at: at("D1", None),
            user: UserId("U1".into()),
            approval: ApprovalId("A3".into()),
            choice: Choice::AllowOnce,
        }
    );
}

#[tokio::test]
async fn a_click_on_the_stop_button_says_which_work_to_stop() {
    let mut slack = FakeSlack::start().await;
    let mut running = run_channel(channel(&slack));
    let mut socket = slack.socket().await;
    let click = json!({
        "type": "block_actions",
        "user": {"id": "U2"},
        "container": {"type": "message", "message_ts": "4.2", "channel_id": "C1"},
        "message": {"ts": "4.2"},
        "actions": [{"action_id": "zx_stop", "value": "4.1/w1", "type": "button"}],
    });
    socket.send(envelope("i1", "interactive", &click)).await;
    let stop = Inbound::Stop {
        at: at("C1", Some("4.1")),
        work: WorkId("w1".into()),
    };
    assert_eq!(running.next().await, stop);
}

/// 提问卡片的 block，以及点选之后的。
fn question_blocks() -> (Value, Value) {
    let option = |at: usize, label: &str| {
        json!({
            "type": "button",
            "text": {"type": "plain_text", "text": label},
            "action_id": format!("zx_choose_{at}"),
            "value": format!("4.1/{label}"),
        })
    };
    let question = json!({"type": "markdown", "text": "Restart **a<b**?"});
    let chosen = json!({"type": "section", "text": {"type": "mrkdwn", "text": "✅ now/later (<@U2>)"}});
    (
        json!([question, {"type": "actions", "elements": [option(0, "now/later"), option(1, "No")]}]),
        json!([question, chosen]),
    )
}

#[tokio::test]
async fn an_option_of_a_question_comes_back_as_a_message_and_its_card_says_who_chose_it() {
    let mut slack = FakeSlack::start().await;
    let channel = channel(&slack);
    let (asked, settled) = question_blocks();
    let options = ["now/later", "No"].map(String::from);
    channel
        .ask(&at("C1", Some("4.1")), "Restart **a<b**?", &options)
        .await
        .unwrap();
    let body = slack.calls("chat.postMessage").pop().unwrap().body;
    assert_eq!((&body["thread_ts"], &body["blocks"]), (&json!("4.1"), &asked));
    assert_eq!(body["text"], "Restart **a&lt;b**?");

    let mut running = run_channel(channel.clone());
    let mut socket = slack.socket().await;
    let click = json!({
        "type": "block_actions",
        "user": {"id": "U2"},
        "container": {"type": "message", "message_ts": "4.2", "channel_id": "C1"},
        "message": {"ts": "4.2", "text": "Restart **a&lt;b**?", "blocks": asked},
        "actions": [{"action_id": "zx_choose_0", "value": "4.1/now/later", "type": "button"}],
    });
    socket.send(envelope("i1", "interactive", &click)).await;
    let Inbound::Message(pick) = running.next().await else {
        panic!("expected what was chosen as a message")
    };
    assert_eq!((&pick.at, pick.text.as_str()), (&at("C1", Some("4.1")), "now/later"));
    assert_eq!((pick.id.0.as_str(), pick.sender.0.as_str()), ("4.2", "U2"));
    assert_eq!((pick.chat_kind, pick.addressee), (ChatKind::Group, Addressee::Bot));
    assert_eq!(pick.picked.as_ref().unwrap().question, "Restart **a<b**?");

    channel.settle(&pick).await.unwrap();
    let body = slack.calls("chat.update").pop().unwrap().body;
    assert_eq!((&body["ts"], &body["blocks"]), (&json!("4.2"), &settled));
}

#[tokio::test]
async fn what_is_announced_from_a_thread_is_shown_in_the_channel_too() {
    let slack = FakeSlack::start().await;
    let channel = channel(&slack);
    channel.announce(&at("C1", Some("9.1")), "pod down").await.unwrap();
    channel.announce(&at("D1", None), "pod down").await.unwrap();
    channel.send(&at("C1", Some("9.1")), "pod down").await.unwrap();
    let broadcast: Vec<Value> = slack
        .calls("chat.postMessage")
        .iter()
        .map(|call| call.body["reply_broadcast"].clone())
        .collect();
    assert_eq!(broadcast, [json!(true), Value::Null, Value::Null]);
}

#[tokio::test]
async fn an_event_without_its_wrapper_is_passed_on_too() {
    let mut slack = FakeSlack::start().await;
    let mut running = run_channel(channel(&slack));
    let mut socket = slack.socket().await;
    // Socket Mode 页面自己的示例把裸事件放在 payload 里。
    let bare = json!({"type": "app_mention", "user": "U1", "text": "<@UBOT> bare", "ts": "4.5", "channel": "C1"});
    socket.send(envelope("e1", "events_api", &bare)).await;
    assert_eq!(running.next().await, message("4.5", at("C1", None), "bare"));
}

#[tokio::test]
async fn a_disconnect_message_makes_the_channel_reconnect() {
    let mut slack = FakeSlack::start().await;
    let mut running = run_channel(channel(&slack));
    let mut first = slack.socket().await;
    first
        .send(json!({"type": "disconnect", "reason": "refresh_requested"}))
        .await;
    let mut second = slack.socket().await;
    second
        .send(envelope(
            "e1",
            "events_api",
            &mention("5.1", None, "<@UBOT> still here"),
        ))
        .await;
    assert_eq!(running.next().await, message("5.1", at("C1", None), "still here"));
    assert_eq!(slack.calls("apps.connections.open").len(), 2);
}

#[tokio::test]
async fn a_rejected_bot_token_stops_the_channel_with_a_configuration_error() {
    let slack = FakeSlack::start().await;
    slack.script("auth.test", vec![Answer::Error("invalid_auth")]);
    let running = run_channel(channel(&slack));
    match running.ended().await {
        ImError::Config(error) => assert!(error.contains("invalid_auth"), "{error}"),
        other @ ImError::Transport(_) => panic!("expected a configuration error, got {other:?}"),
    }
}

#[tokio::test]
async fn a_rejected_app_token_stops_the_channel_with_a_configuration_error() {
    let slack = FakeSlack::start().await;
    slack.script("apps.connections.open", vec![Answer::Error("not_allowed_token_type")]);
    let running = run_channel(channel(&slack));
    match running.ended().await {
        ImError::Config(error) => assert!(error.contains("not_allowed_token_type"), "{error}"),
        other @ ImError::Transport(_) => panic!("expected a configuration error, got {other:?}"),
    }
}

#[test]
fn a_channel_is_not_made_with_an_api_base_that_calls_cannot_go_to() {
    for (address, expected) in [
        ("example.com/api", "api_base is not a URL"),
        ("localhost:8080/api", "api_base must be an http or https URL"),
        ("https://example.com/api?team=1", "api_base must end with its path"),
    ] {
        let mut config = SlackConfig::new(APP_TOKEN.into(), BOT_TOKEN.into(), printed());
        config.api_base = address.into();
        match SlackChannel::new(config) {
            Err(ImError::Config(error)) => assert!(error.starts_with(expected), "{address}: {error}"),
            Err(other) => panic!("{address}: expected a configuration error, got {other:?}"),
            Ok(_) => panic!("{address}: a channel was made"),
        }
    }
}

#[tokio::test]
async fn text_is_posted_in_the_thread_with_entities_escaped() {
    let slack = FakeSlack::start().await;
    let channel = channel(&slack);
    let to = at("C1", Some("6.1"));
    let posted = channel.send(&to, "a < b & c > d").await.unwrap();
    let call = &slack.calls("chat.postMessage")[0];
    assert_eq!(call.authorization, format!("Bearer {BOT_TOKEN}"));
    assert_eq!(
        call.body,
        json!({
            "channel": "C1",
            "thread_ts": "6.1",
            "text": "a &lt; b &amp; c &gt; d",
            "blocks": [{"type": "markdown", "text": "a < b & c > d"}],
        })
    );
    assert_eq!(posted.at, to);
    assert_eq!(posted.id, MessageId("1700000000.000001".into()));
}

#[tokio::test]
async fn a_message_holds_the_text_that_fits_once_it_is_escaped() {
    let slack = FakeSlack::start().await;
    let channel = channel(&slack);
    // 转义后 `&` 是五个字符，`<` 与 `>` 是四个。
    for (c, fits) in [("&", 800), ("<", 1000), (">", 1000), ("界", 4000)] {
        let text = c.repeat(fits + 1);
        let (first, rest) = channel.split(&text);
        assert_eq!((first.chars().count(), rest), (fits, c));
    }
}

#[tokio::test]
async fn a_mentioned_user_is_named_first_and_the_text_mentions_nobody_else() {
    let slack = FakeSlack::start().await;
    let channel = channel(&slack);
    channel
        .mention(&at("C1", Some("6.1")), &UserId("U2".into()), "ask <@U3> if a < b")
        .await
        .unwrap();
    let posts = slack.calls("chat.postMessage");
    assert_eq!(posts.len(), 1, "{posts:?}");
    assert_eq!(
        posts[0].body,
        json!({"channel": "C1", "thread_ts": "6.1", "text": "<@U2> ask &lt;@U3&gt; if a &lt; b"})
    );
}

#[tokio::test]
async fn an_approval_card_has_two_buttons_that_carry_the_approval_id() {
    let slack = FakeSlack::start().await;
    let channel = channel(&slack);
    let card = ApprovalCard {
        tool: "bash".into(),
        summary: "kubectl delete pod x".into(),
        reason: "needs approval".into(),
    };
    channel
        .send_card(&at("C1", Some("7.1")), &ApprovalId("A1".into()), &card)
        .await
        .unwrap();
    let body = &slack.calls("chat.postMessage")[0].body;
    let request = body["blocks"][0]["text"]["text"].as_str().unwrap();
    assert!(
        request.contains("kubectl delete pod x") && request.contains("needs approval"),
        "{request}"
    );
    let buttons: Vec<(&str, &str)> = body["blocks"][1]["elements"]
        .as_array()
        .unwrap()
        .iter()
        .map(|button| (button["action_id"].as_str().unwrap(), button["value"].as_str().unwrap()))
        .collect();
    // 值里也带着线程，因为点击的 payload 文档没有记载线程。
    assert_eq!(buttons, [("zx_allow_once", "7.1/A1"), ("zx_deny", "7.1/A1")]);
}

#[tokio::test]
async fn a_closed_card_keeps_its_request_and_shows_who_decided() {
    let slack = FakeSlack::start().await;
    let channel = channel(&slack);
    let card = ApprovalCard {
        tool: "bash".into(),
        summary: "kubectl delete pod x".into(),
        reason: "needs approval".into(),
    };
    let posted = channel
        .send_card(&at("C1", Some("8.1")), &ApprovalId("A1".into()), &card)
        .await
        .unwrap();
    let request = slack.calls("chat.postMessage")[0].body["blocks"][0].clone();
    let user = UserId("U2".into());
    channel
        .close_card(&posted, &card, Some(&user), ApprovalResult::AllowOnce)
        .await
        .unwrap();
    let body = &slack.calls("chat.update")[0].body;
    assert_eq!((&body["channel"], &body["ts"]), (&json!("C1"), &json!(posted.id.0)));
    let blocks = body["blocks"].as_array().unwrap();
    assert_eq!(blocks.len(), 2, "no buttons are left: {blocks:?}");
    assert_eq!(blocks[0], request);
    assert_eq!(blocks[1]["text"]["text"], json!("Allowed (<@U2>)"));
}

#[tokio::test]
async fn a_status_update_replaces_the_text_and_what_is_shown() {
    let slack = FakeSlack::start().await;
    let channel = channel(&slack);
    let posted = channel.send(&at("C1", Some("9.1")), "working").await.unwrap();
    channel.update(&posted, "**done**").await.unwrap();
    assert_eq!(
        slack.calls("chat.update")[0].body,
        json!({
            "channel": "C1",
            "ts": posted.id.0,
            "text": "**done**",
            "blocks": [{"type": "markdown", "text": "**done**"}],
        })
    );
}

#[tokio::test]
async fn what_the_model_writes_is_shown_as_markdown_and_mentions_nobody() {
    let slack = FakeSlack::start().await;
    let channel = channel(&slack);
    let text = "**<@U2>** <#C1> <!here> `a <b> && c` <!DOCTYPE html> <!-- x --> <https://a.b> <";

    channel.send(&at("C1", None), text).await.unwrap();

    let body = &slack.calls("chat.postMessage")[0].body;
    let shown = body["blocks"][0]["text"].as_str().unwrap();
    // 看起来没有变，只是不再是 @；其余原样，代码里的也不写成实体。
    assert_eq!(shown.replace('\u{200b}', ""), text);
    for control in ["<@", "<#", "<!here"] {
        assert!(!shown.contains(control), "{shown}");
    }
    assert!(
        shown.contains("`a <b> && c` <!DOCTYPE html> <!-- x --> <https://a.b> <"),
        "{shown}"
    );
}

/// 走了两步的工作的卡片。
fn work_card(state: WorkState) -> WorkCard {
    let step = |title: &str, details: &str| WorkStep {
        title: title.into(),
        details: details.into(),
    };
    WorkCard {
        title: "Working <…>".into(),
        steps: vec![
            step("Check the nodes", "kubectl get nodes"),
            step("Check the pods", "kubectl get pods"),
        ],
        state,
    }
}

#[tokio::test]
async fn a_work_card_shows_its_steps_as_a_plan_with_a_stop_button_while_it_runs() {
    let slack = FakeSlack::start().await;
    let channel = channel(&slack);
    let (to, id) = (at("C1", Some("9.1")), WorkId("w1".into()));
    let started = WorkCard {
        steps: Vec::new(),
        ..work_card(WorkState::Running)
    };
    let posted = channel.show_work(&to, &id, &started).await.unwrap();
    let body = &slack.calls("chat.postMessage")[0].body;
    assert_eq!(body["blocks"][0]["text"]["text"], "Working &lt;…&gt;");
    let stop = json!([{
        "type": "button",
        "text": {"type": "plain_text", "text": "Stop"},
        "action_id": "zx_stop",
        "value": "9.1/w1",
    }]);
    assert_eq!(body["blocks"][1]["elements"], stop);

    for (state, last) in [
        (WorkState::Running, "in_progress"),
        (WorkState::Done, "complete"),
        (WorkState::Stopped, "error"),
    ] {
        channel.update_work(&posted, &id, &work_card(state)).await.unwrap();
        let body = slack.calls("chat.update").pop().unwrap().body;
        let plan = &body["blocks"][0];
        assert_eq!((&plan["type"], &plan["title"]), (&json!("plan"), &json!("Working <…>")));
        assert_eq!(plan["tasks"][0]["status"], "complete");
        assert_eq!(
            (&plan["tasks"][1]["status"], &plan["tasks"][1]["title"]),
            (&json!(last), &json!("Check the pods"))
        );
        assert!(plan["tasks"][1]["details"].to_string().contains("kubectl get pods"));
        let buttons = body["blocks"].as_array().unwrap().len() - 1;
        assert_eq!(buttons, usize::from(state == WorkState::Running), "{state:?}");
    }

    assert!(channel.delete(&posted).await.unwrap());
    assert_eq!(
        slack.calls("chat.delete")[0].body,
        json!({"channel": "C1", "ts": posted.id.0})
    );
}

#[tokio::test]
async fn a_refused_edit_fails_and_posts_nothing() {
    let slack = FakeSlack::start().await;
    slack.script("chat.update", vec![Answer::Error("message_not_found")]);
    let channel = channel(&slack);
    let posted = channel.send(&at("C1", Some("9.1")), "working").await.unwrap();
    let error = channel.update(&posted, "done").await.unwrap_err();
    assert_eq!(error.to_string(), "slack chat.update: message_not_found");
    assert_eq!(slack.calls("chat.postMessage").len(), 1);
}

#[tokio::test]
async fn a_rate_limited_post_waits_and_is_retried() {
    let slack = FakeSlack::start().await;
    slack.script("chat.postMessage", vec![Answer::RateLimited { retry_after_secs: 0 }]);
    let channel = channel(&slack);
    channel.send(&at("C1", Some("10.1")), "hello").await.unwrap();
    assert_eq!(slack.calls("chat.postMessage").len(), 2);
}

#[tokio::test]
async fn a_post_rate_limited_for_longer_than_a_call_waits_fails_at_once_as_rate_limited() {
    let slack = FakeSlack::start().await;
    slack.script("chat.postMessage", vec![Answer::RateLimited { retry_after_secs: 45 }]);
    let channel = channel(&slack);
    let error = tokio::time::timeout(WAIT, channel.send(&at("C1", Some("10.1")), "hello"))
        .await
        .expect("the post waited out a rate limit longer than a call waits")
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "slack chat.postMessage: rate limited, for 45s: longer than a call waits (20s in all)"
    );
    assert_eq!(slack.calls("chat.postMessage").len(), 1);
}

#[tokio::test]
async fn posts_to_one_chat_are_spaced_out() {
    let slack = FakeSlack::start().await;
    let interval = Duration::from_millis(300);
    let channel = channel_with(&slack, interval);
    let to = at("C1", Some("11.1"));
    let started = tokio::time::Instant::now();
    channel.send(&to, "one").await.unwrap();
    channel.send(&to, "two").await.unwrap();
    assert!(started.elapsed() >= interval, "{:?}", started.elapsed());
}

#[tokio::test]
async fn a_failed_connection_attempt_is_reported_and_retried() {
    let mut slack = FakeSlack::start().await;
    slack.script("apps.connections.open", vec![Answer::Error("internal_error")]);
    let (channel, mut reports) = reporting(config(&slack));
    let _running = run_channel(channel);
    let report = reports.next().await;
    assert!(report.contains("internal_error"), "{report}");
    // 下一次尝试连上了。
    slack.socket().await;
}

/// `wss://` 要经过 rustls 进程级的加密 provider。启用了两个 provider 的构建会让连接 panic
/// 而不是失败，而只有 `wss://` 地址会走到这一步；假服务自己的 socket 是普通的 `ws://`。
#[tokio::test]
async fn a_failed_tls_handshake_is_reported_and_retried() {
    let tls = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let tls_url = format!("wss://{}/link", tls.local_addr().unwrap());
    // 接受连接后立即关闭，因此握手失败。
    tokio::spawn(async move {
        while let Ok((stream, _)) = tls.accept().await {
            drop(stream);
        }
    });
    let mut slack = FakeSlack::start().await;
    slack.script(
        "apps.connections.open",
        vec![Answer::Json(json!({"ok": true, "url": tls_url}))],
    );
    let (channel, mut reports) = reporting(config(&slack));
    let _running = run_channel(channel);
    let report = reports.next().await;
    assert!(report.contains("cannot open the Socket Mode connection"), "{report}");
    // 下一次尝试拿到假服务的普通 socket。
    slack.socket().await;
}

#[tokio::test]
async fn stopping_closes_the_connection() {
    let mut slack = FakeSlack::start().await;
    let running = run_channel(channel(&slack));
    let mut socket = slack.socket().await;
    running.stop().await;
    assert!(socket.closed_by_client().await);
}

#[tokio::test]
async fn a_silent_connection_is_reported_and_opened_again() {
    let mut slack = FakeSlack::start().await;
    let mut config = config(&slack);
    config.ping_interval = Duration::from_millis(100);
    let (channel, mut reports) = reporting(config);
    let _running = run_channel(channel);
    // 什么都不回，连 ping 也不回。
    let first = slack.socket().await;
    let report = reports.next().await;
    assert!(report.contains("silent"), "{report}");
    let second = slack.socket().await;
    assert_eq!(slack.calls("apps.connections.open").len(), 2);
    drop((first, second));
}

#[tokio::test]
async fn a_lost_connection_is_reported_and_opened_again() {
    let mut slack = FakeSlack::start().await;
    let (channel, mut reports) = reporting(config(&slack));
    let _running = run_channel(channel);
    // 没有发关闭帧就断开了。
    drop(slack.socket().await);
    let report = reports.next().await;
    assert!(report.contains("was lost"), "{report}");
    let second = slack.socket().await;
    assert_eq!(slack.calls("apps.connections.open").len(), 2);
    drop(second);
}

#[tokio::test]
async fn a_message_without_text_is_not_passed_on() {
    let mut slack = FakeSlack::start().await;
    let mut running = run_channel(channel(&slack));
    let mut socket = slack.socket().await;
    socket
        .send(envelope("e1", "events_api", &direct("2.6", json!({"text": null}))))
        .await;
    socket
        .send(envelope("e2", "events_api", &direct("2.7", json!({}))))
        .await;
    assert_eq!(running.next().await, direct_message("2.7", "hi"));
}

#[tokio::test]
async fn a_message_that_only_shares_a_file_that_is_no_image_is_not_passed_on() {
    let mut slack = FakeSlack::start().await;
    let mut running = run_channel(channel(&slack));
    let mut socket = slack.socket().await;
    let shared = json!({
        "subtype": "file_share",
        "text": "",
        "files": [{"mimetype": "application/pdf", "name": "report.pdf", "url_private": "https://files.slack.com/r.pdf"}],
    });
    socket.send(envelope("e1", "events_api", &direct("2.6", shared))).await;
    socket
        .send(envelope("e2", "events_api", &direct("2.7", json!({}))))
        .await;
    assert_eq!(running.next().await, direct_message("2.7", "hi"));
}

/// U1 在频道 C1 中发的消息，给出 `thread` 时位于该线程中。
fn channel_message(ts: &str, thread: Option<&str>, text: &str) -> Value {
    let mut message =
        json!({"type": "message", "channel_type": "channel", "channel": "C1", "user": "U1", "text": text, "ts": ts});
    if let Some(thread) = thread {
        message["thread_ts"] = json!(thread);
    }
    event(&message)
}

#[tokio::test]
async fn replies_in_a_thread_are_passed_on_with_whom_they_mention() {
    let mut slack = FakeSlack::start().await;
    let mut running = run_channel(channel(&slack));
    let mut socket = slack.socket().await;
    let thread = Some("6.0");
    let frames = [
        channel_message("6.1", None, "chatter in the channel"),
        channel_message("6.2", thread, "and then?"),
        channel_message("6.3", thread, "<@U2> over to you"),
        channel_message("6.4", thread, "<@UBOT> you too"),
    ];
    for (n, frame) in frames.iter().enumerate() {
        socket.send(envelope(&format!("e{n}"), "events_api", frame)).await;
    }
    let at = at("C1", thread);
    let group = |ts, addressee, text| said(ts, at.clone(), ChatKind::Group, addressee, text);
    assert_eq!(running.next().await, group("6.2", Addressee::Nobody, "and then?"));
    assert_eq!(
        running.next().await,
        group("6.3", Addressee::Others, "<@U2> over to you")
    );
    assert_eq!(running.next().await, group("6.4", Addressee::Bot, "you too"));
}

#[tokio::test]
async fn a_thread_reply_also_sent_to_the_channel_is_passed_on() {
    let mut slack = FakeSlack::start().await;
    let mut running = run_channel(channel(&slack));
    let mut socket = slack.socket().await;
    let mut broadcast = channel_message("6.2", Some("6.0"), "and then?");
    broadcast["event"]["subtype"] = json!("thread_broadcast");

    socket.send(envelope("e1", "events_api", &broadcast)).await;

    let at = at("C1", Some("6.0"));
    assert_eq!(
        running.next().await,
        said("6.2", at, ChatKind::Group, Addressee::Nobody, "and then?")
    );
}

#[tokio::test]
async fn what_another_bot_writes_in_a_channel_is_passed_on_as_a_bots() {
    let mut slack = FakeSlack::start().await;
    let mut running = run_channel(channel(&slack));
    let mut socket = slack.socket().await;
    let by_bot = |ts: &str, extra: Value| {
        let mut message = json!({"type": "message", "channel_type": "channel", "channel": "C1", "ts": ts});
        if let (Value::Object(message), Value::Object(extra)) = (&mut message, extra) {
            message.extend(extra);
        }
        event(&message)
    };
    let frames = [
        // 集成发的消息没有用户，以它的机器人 ID 称呼。
        by_bot(
            "9.1",
            json!({"subtype": "bot_message", "bot_id": "B9", "text": "resolved", "thread_ts": "9.0"}),
        ),
        // 机器人自己发的消息，按 Slack 发回的样子，带用户与不带用户的都有。
        by_bot(
            "9.2",
            json!({"subtype": "bot_message", "bot_id": "BBOT", "text": "mine", "thread_ts": "9.0"}),
        ),
        by_bot(
            "9.3",
            json!({"user": "UBOT", "bot_id": "BBOT", "text": "mine too", "thread_ts": "9.0"}),
        ),
        // 应用的机器人有用户，它 @ 本机器人与人 @ 一样；私聊里不接收机器人的消息。
        event(
            &json!({"type": "app_mention", "user": "UB9", "bot_id": "B9", "text": "<@UBOT> please review", "ts": "9.4", "thread_ts": "9.0", "channel": "C1"}),
        ),
        direct("9.5", json!({"bot_id": "B9"})),
        // 没有 `app_mention` 事件时，从正文认出 @。
        by_bot(
            "9.6",
            json!({"user": "UB9", "bot_id": "B9", "text": "<@UBOT> and the tests", "thread_ts": "9.0"}),
        ),
        channel_message("9.7", Some("9.0"), "anyone?"),
    ];
    for (n, frame) in frames.iter().enumerate() {
        socket.send(envelope(&format!("e{n}"), "events_api", frame)).await;
    }
    let at = at("C1", Some("9.0"));
    assert_eq!(
        running.next().await,
        said_by_bot("B9", "9.1", at.clone(), Addressee::Nobody, "resolved")
    );
    assert_eq!(
        running.next().await,
        said_by_bot("UB9", "9.4", at.clone(), Addressee::Bot, "please review")
    );
    assert_eq!(
        running.next().await,
        said_by_bot("UB9", "9.6", at.clone(), Addressee::Bot, "and the tests")
    );
    assert_eq!(
        running.next().await,
        said("9.7", at, ChatKind::Group, Addressee::Nobody, "anyone?")
    );
}

#[tokio::test]
async fn a_mention_that_arrives_as_both_events_is_passed_on_once() {
    let mut slack = FakeSlack::start().await;
    let mut running = run_channel(channel(&slack));
    let mut socket = slack.socket().await;
    socket
        .send(envelope("e1", "events_api", &mention("7.1", None, "<@UBOT> once")))
        .await;
    socket
        .send(envelope(
            "e2",
            "events_api",
            &channel_message("7.1", None, "<@UBOT> once"),
        ))
        .await;
    socket
        .send(envelope("e3", "events_api", &mention("7.2", None, "<@UBOT> next")))
        .await;
    assert_eq!(running.next().await, message("7.1", at("C1", None), "once"));
    assert_eq!(running.next().await, message("7.2", at("C1", None), "next"));
}

/// 在 `ts` 发在 C1 的线程 8.0 里、@ 了机器人的消息。
fn reply_at(ts: &str) -> MessageRef {
    MessageRef {
        at: at("C1", Some("8.0")),
        id: MessageId(ts.into()),
    }
}

#[tokio::test]
async fn a_thread_is_read_without_the_bots_own_messages_or_edits() {
    let slack = FakeSlack::start().await;
    slack.script(
        "conversations.replies",
        vec![Answer::Json(json!({"ok": true, "messages": [
            {"type": "message", "user": "U1", "text": "root &amp; all", "ts": "8.0", "thread_ts": "8.0"},
            {"type": "message", "bot_id": "BBOT", "text": "an earlier answer", "ts": "8.1"},
            {"type": "message", "subtype": "channel_join", "user": "U3", "text": "joined", "ts": "8.2"},
            {"type": "message", "subtype": "file_share", "user": "U2", "text": "", "ts": "8.25"},
            {"type": "message", "user": "U2", "text": "me too", "ts": "8.3"},
        ]}))],
    );
    let read = channel(&slack).history(&reply_at("9.5"), 50).await.unwrap();
    assert_eq!(
        read,
        [
            earlier("8.0", "U1", "root & all", Addressee::Nobody),
            earlier("8.3", "U2", "me too", Addressee::Nobody)
        ]
    );
    let calls = slack.calls("conversations.replies");
    assert_eq!(calls.len(), 1, "an answer without a cursor is the thread's last page");
    // 一页包含 Slack 建议请求的消息数，无论最后保留多少。
    assert_eq!(
        (calls[0].arg("channel"), calls[0].arg("ts"), calls[0].arg("limit")),
        (Some("C1"), Some("8.0"), Some("200"))
    );
    assert_eq!((calls[0].arg("latest"), calls[0].arg("cursor")), (Some("9.5"), None));
    assert_eq!(calls[0].authorization, format!("Bearer {BOT_TOKEN}"));
}

#[tokio::test]
async fn a_thread_read_before_the_channel_connects_has_what_other_bots_said() {
    let slack = FakeSlack::start().await;
    slack.script(
        "conversations.replies",
        vec![Answer::Json(json!({"ok": true, "messages": [
            // 集成发出的告警：自身没有正文，内容在附件里。
            {"type": "message", "subtype": "bot_message", "bot_id": "B9", "text": "", "ts": "8.0", "thread_ts": "8.0",
             "attachments": [
                {"fallback": "[FIRING:1] DiskFull | http://alerts", "title": "[FIRING:1] DiskFull", "text": "node-3 at 97% &amp; rising"},
                {"fallback": "silence it at http://alerts/silence"},
             ]},
            {"type": "message", "subtype": "bot_message", "bot_id": "BBOT", "text": "Working…", "ts": "8.1"},
            {"type": "message", "user": "UBOT", "bot_id": "BBOT", "text": "an earlier answer", "ts": "8.2"},
            {"type": "message", "user": "UB7", "bot_id": "B7", "text": "deploy 42 finished", "ts": "8.3"},
            {"type": "message", "user": "U2", "text": "what is this?", "ts": "8.4"},
        ]}))],
    );
    // 服务启动时一边重放上次留下的消息，一边连接，所以历史可能在连接之前读取。
    let read = channel(&slack).history(&reply_at("9.5"), 50).await.unwrap();

    assert_eq!(
        read,
        [
            earlier(
                "8.0",
                "B9",
                "[FIRING:1] DiskFull\nnode-3 at 97% & rising\nsilence it at http://alerts/silence",
                Addressee::Others
            ),
            earlier("8.3", "UB7", "deploy 42 finished", Addressee::Others),
            earlier("8.4", "U2", "what is this?", Addressee::Nobody),
        ]
    );
}

#[tokio::test]
async fn slack_is_asked_who_the_bot_is_once_for_all_that_needs_it() {
    let mut slack = FakeSlack::start().await;
    let channel = channel(&slack);
    channel.history(&reply_at("9.5"), 50).await.unwrap();
    let _running = run_channel(channel.clone());
    let _socket = slack.socket().await;
    channel.history(&mention_at("9.0"), 50).await.unwrap();
    assert_eq!(slack.calls("auth.test").len(), 1);
}

/// 在 `ts` 直接发在 C1 里（不在线程中）、@ 了机器人的消息。
fn mention_at(ts: &str) -> MessageRef {
    MessageRef {
        at: at("C1", None),
        id: MessageId(ts.into()),
    }
}

#[tokio::test]
async fn a_channel_is_read_before_a_mention_oldest_first_with_whom_each_message_was_for() {
    let mut slack = FakeSlack::start().await;
    slack.script(
        "conversations.history",
        vec![Answer::Json(json!({"ok": true, "messages": [
            // 最新的在前，与 Slack 返回频道消息的顺序相同。
            {"type": "message", "user": "U2", "text": "me &amp; too", "ts": "9.4"},
            {"type": "message", "user": "UBOT", "bot_id": "BBOT", "text": "an earlier answer", "ts": "9.3"},
            {"type": "message", "subtype": "channel_join", "user": "U3", "text": "joined", "ts": "9.2"},
            {"type": "message", "user": "U1", "text": "<@UBOT> is it done?", "ts": "9.1", "thread_ts": "9.1"},
            {"type": "message", "user": "UB7", "bot_id": "B7", "text": "<@UBOT> deploy 42 finished", "ts": "9.0"},
        ]}))],
    );
    let channel = channel(&slack);
    // 连上之后，通道已经向 Slack 问过自己是谁。
    let _running = run_channel(channel.clone());
    let _socket = slack.socket().await;

    let read = channel.history(&mention_at("9.5"), 50).await.unwrap();

    // 另一个机器人的 @ 不会开始任何东西；机器人自己的回答与加入频道的消息被略去。
    assert_eq!(
        read,
        [
            earlier("9.0", "UB7", "<@UBOT> deploy 42 finished", Addressee::Others),
            earlier("9.1", "U1", "<@UBOT> is it done?", Addressee::Bot),
            earlier("9.4", "U2", "me & too", Addressee::Nobody),
        ]
    );
    let calls = slack.calls("conversations.history");
    assert_eq!(calls.len(), 1);
    assert_eq!(
        (calls[0].arg("channel"), calls[0].arg("latest"), calls[0].arg("limit")),
        (Some("C1"), Some("9.5"), Some("200"))
    );
    assert_eq!(calls[0].authorization, format!("Bearer {BOT_TOKEN}"));
}

#[tokio::test]
async fn a_channel_read_before_a_mention_gives_its_latest_messages_up_to_the_limit() {
    let slack = FakeSlack::start().await;
    slack.script(
        "conversations.history",
        vec![Answer::Json(json!({"ok": true, "has_more": true, "messages": [
            {"type": "message", "user": "U1", "text": "third", "ts": "9.2"},
            {"type": "message", "user": "U1", "text": "second", "ts": "9.1"},
            {"type": "message", "user": "U1", "text": "first", "ts": "9.0"},
        ]}))],
    );
    let read = channel(&slack).history(&mention_at("9.5"), 2).await.unwrap();
    assert_eq!(timestamps(&read), ["9.1", "9.2"]);
}

/// `conversations.replies` 的一页：U1 的、带这些时间戳的消息，按 Slack 返回的顺序最旧的在前，
/// 以及下一页的游标，最后一页为空。
fn replies_page(timestamps: &[&str], next_cursor: &str) -> Answer {
    let messages: Vec<Value> = timestamps
        .iter()
        .map(|ts| json!({"type": "message", "user": "U1", "text": format!("said at {ts}"), "ts": ts}))
        .collect();
    Answer::Json(json!({
        "ok": true,
        "messages": messages,
        "has_more": !next_cursor.is_empty(),
        "response_metadata": {"next_cursor": next_cursor},
    }))
}

/// 读到的消息的时间戳，按顺序。
fn timestamps(read: &[Said]) -> Vec<&str> {
    read.iter().map(|said| said.id.0.as_str()).collect()
}

#[tokio::test]
async fn a_thread_of_several_pages_is_read_to_its_end_for_its_latest_messages() {
    let slack = FakeSlack::start().await;
    slack.script(
        "conversations.replies",
        vec![
            replies_page(&["8.0", "8.1", "8.2"], "page-2"),
            replies_page(&["8.3", "8.4"], ""),
        ],
    );
    let read = channel(&slack).history(&reply_at("9.5"), 3).await.unwrap();
    assert_eq!(timestamps(&read), ["8.2", "8.3", "8.4"]);
    let calls = slack.calls("conversations.replies");
    let cursors: Vec<Option<&str>> = calls.iter().map(|call| call.arg("cursor")).collect();
    assert_eq!(cursors, [None, Some("page-2")]);
    assert_eq!((calls[1].arg("channel"), calls[1].arg("ts")), (Some("C1"), Some("8.0")));
}

#[tokio::test]
async fn a_later_page_that_cannot_be_read_leaves_the_messages_read_so_far() {
    let slack = FakeSlack::start().await;
    slack.script(
        "conversations.replies",
        vec![
            replies_page(&["8.0", "8.1"], "page-2"),
            // 等它过去会永远等不完：因此立即放弃后面的页。
            Answer::RateLimited {
                retry_after_secs: 100_000,
            },
        ],
    );
    let (channel, mut reports) = reporting(config(&slack));
    let read = tokio::time::timeout(WAIT, channel.history(&reply_at("9.5"), 50))
        .await
        .expect("the rate limit of a later page was waited out")
        .unwrap();
    assert_eq!(timestamps(&read), ["8.0", "8.1"]);
    let report = reports.next().await;
    assert!(
        report.contains("conversations.replies") && report.contains("8.0") && report.contains("C1"),
        "{report}"
    );
}

#[tokio::test]
async fn a_thread_of_too_many_pages_gives_the_latest_messages_of_those_read() {
    let slack = FakeSlack::start().await;
    // 比通道读取一个线程时所读的页数多一页。
    let pages = ["8.0", "8.1", "8.2", "8.3", "8.4", "8.5"]
        .iter()
        .map(|ts| replies_page(&[ts], "more"))
        .collect();
    slack.script("conversations.replies", pages);
    let (channel, mut reports) = reporting(config(&slack));
    let read = channel.history(&reply_at("9.5"), 2).await.unwrap();
    assert_eq!(timestamps(&read), ["8.3", "8.4"]);
    assert_eq!(slack.calls("conversations.replies").len(), 5);
    let report = reports.next().await;
    assert!(report.contains("5 pages"), "{report}");
}

#[tokio::test]
async fn a_name_is_the_display_name_or_else_the_real_name() {
    let slack = FakeSlack::start().await;
    slack.script(
        "users.info",
        vec![
            Answer::Json(json!({"ok": true, "user": {"profile": {"display_name": "ann", "real_name": "Ann Lee"}}})),
            Answer::Json(json!({"ok": true, "user": {"profile": {"display_name": "", "real_name": "Bob Ray"}}})),
        ],
    );
    let channel = channel(&slack);
    let [ann, bob, nameless] = ["U1", "U2", "U3"].map(|user| UserId(user.into()));
    assert_eq!(channel.display_name(&ann).await.unwrap().as_deref(), Some("ann"));
    assert_eq!(channel.display_name(&bob).await.unwrap().as_deref(), Some("Bob Ray"));
    // 假服务自己的应答完全没有名字。
    assert_eq!(channel.display_name(&nameless).await.unwrap(), None);
    assert_eq!(slack.calls("users.info")[0].arg("user"), Some("U1"));
}

#[tokio::test]
async fn an_integration_without_a_user_is_named_by_its_bot_record() {
    let slack = FakeSlack::start().await;
    slack.script("users.info", vec![Answer::Error("user_not_found")]);
    slack.script(
        "bots.info",
        vec![Answer::Json(
            json!({"ok": true, "bot": {"id": "B9", "deleted": false, "name": "alerts"}}),
        )],
    );
    let channel = channel(&slack);

    let name = channel.display_name(&UserId("B9".into())).await.unwrap();

    assert_eq!(name.as_deref(), Some("alerts"));
    assert_eq!(slack.calls("bots.info")[0].arg("bot"), Some("B9"));
}

#[tokio::test]
async fn an_acknowledgement_is_a_reaction_and_a_repeated_one_is_no_error() {
    let slack = FakeSlack::start().await;
    slack.script("reactions.add", vec![Answer::Error("already_reacted")]);
    let channel = channel(&slack);
    let steered = MessageRef {
        at: at("C1", Some("9.0")),
        id: MessageId("9.1".into()),
    };
    channel.acknowledge(&steered).await.unwrap();
    channel.acknowledge(&steered).await.unwrap();
    let calls = slack.calls("reactions.add");
    assert_eq!(calls.len(), 2);
    assert_eq!(
        calls[1].body,
        json!({"channel": "C1", "timestamp": "9.1", "name": "eyes"})
    );
}

/// 私聊 D1 中的一条消息，用于下载它的图片。
fn posted_message() -> MessageRef {
    MessageRef {
        at: at("D1", None),
        id: MessageId("1.000100".into()),
    }
}

#[tokio::test]
async fn a_message_passes_on_its_images_and_no_other_files() {
    let mut slack = FakeSlack::start().await;
    let mut running = run_channel(channel(&slack));
    let mut socket = slack.socket().await;
    let shot = slack.file("shot.png", "image/png", b"png".to_vec());
    let files = json!({"subtype": "file_share", "text": "what is this?", "files": [
        {"id": "F1", "name": "shot.png", "mimetype": "image/png", "url_private": "https://unused.invalid/x", "url_private_download": shot},
        {"id": "F2", "name": "report.pdf", "mimetype": "application/pdf", "url_private": "https://files.slack.com/files-pri/T1-F2/report.pdf"},
        {"id": "F3", "name": "connect.png", "mimetype": "image/png", "file_access": "check_file_info"},
    ]});
    socket
        .send(envelope("e1", "events_api", &direct("1.000100", files)))
        .await;
    socket.receive().await;
    let Inbound::Message(Received { text, images, .. }) = running.next().await else {
        panic!("expected a message");
    };
    assert_eq!(text, "what is this?");
    assert_eq!(
        images,
        [ImageRef {
            key: shot,
            name: "shot.png".into()
        }]
    );
}

#[tokio::test]
async fn an_image_is_fetched_with_the_bot_token() {
    let slack = FakeSlack::start().await;
    let key = slack.file("shot.png", "image/png", b"png bytes".to_vec());
    let image = ImageRef {
        key,
        name: "shot.png".into(),
    };
    let bytes = channel(&slack).image(&posted_message(), &image, 1024).await.unwrap();
    assert_eq!(bytes, b"png bytes");
    let fetched = slack.calls("/files-pri/T1-F1/shot.png");
    assert_eq!(fetched[0].authorization, format!("Bearer {BOT_TOKEN}"));
}

#[tokio::test]
async fn an_image_larger_than_asked_for_is_refused() {
    let slack = FakeSlack::start().await;
    let key = slack.file("big.png", "image/png", vec![0; 100]);
    let image = ImageRef {
        key,
        name: "big.png".into(),
    };
    let error = channel(&slack).image(&posted_message(), &image, 99).await.unwrap_err();
    assert_eq!(
        error.to_string(),
        "slack file big.png: the file is larger than 99 bytes"
    );
}

#[tokio::test]
async fn a_file_slack_does_not_keep_is_refused_without_sending_the_token() {
    let slack = FakeSlack::start().await;
    let image = ImageRef {
        key: "https://example.com/files-pri/T1-F1/shot.png".into(),
        name: "shot.png".into(),
    };
    let error = channel(&slack)
        .image(&posted_message(), &image, 1024)
        .await
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "slack: https://example.com/files-pri/T1-F1/shot.png is not a URL of a file Slack keeps"
    );
    assert!(slack.calls("/files-pri/T1-F1/shot.png").is_empty());
}

#[tokio::test]
async fn a_sign_in_page_in_place_of_the_file_points_at_the_missing_scope() {
    let slack = FakeSlack::start().await;
    let key = slack.file("shot.png", "image/png", b"png".to_vec());
    let mut config = config(&slack);
    config.bot_token = "xoxb-without-files-read".into();
    let channel = SlackChannel::new(config).unwrap();
    let image = ImageRef {
        key,
        name: "shot.png".into(),
    };
    let error = channel.image(&posted_message(), &image, 1024).await.unwrap_err();
    assert!(
        error.to_string().contains("the bot token may lack files:read"),
        "{error}"
    );
}

fn report_file() -> Attachment {
    Attachment {
        name: "report.md".into(),
        bytes: b"# Report".to_vec(),
    }
}

#[tokio::test]
async fn a_file_is_uploaded_then_shared_in_its_thread() {
    let slack = FakeSlack::start().await;
    channel(&slack)
        .send_file(&at("C1", Some("1700000001.000100")), &report_file())
        .await
        .unwrap();
    let ticket = &slack.calls("files.getUploadURLExternal")[0];
    assert_eq!(
        (
            ticket.arg("filename"),
            ticket.arg("length"),
            ticket.authorization.as_str()
        ),
        (Some("report.md"), Some("8"), format!("Bearer {BOT_TOKEN}").as_str())
    );
    // 字节发往 Slack 给出的地址，不带 token。
    let upload = &slack.calls("/upload/v1/F1")[0];
    assert_eq!(
        (upload.bytes.as_slice(), upload.authorization.as_str()),
        (&b"# Report"[..], "")
    );
    let shared = &slack.calls("files.completeUploadExternal")[0];
    assert_eq!(
        shared.body,
        json!({"files": [{"id": "F1", "title": "report.md"}], "channel_id": "C1", "thread_ts": "1700000001.000100"})
    );
}

#[tokio::test]
async fn a_file_slack_refuses_fails_with_the_refusal_and_is_not_shared() {
    let slack = FakeSlack::start().await;
    slack.script("files.getUploadURLExternal", vec![Answer::Error("missing_scope")]);
    let error = channel(&slack)
        .send_file(&at("C1", None), &report_file())
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("files.getUploadURLExternal: missing_scope"),
        "{error}"
    );
    assert!(slack.calls("files.completeUploadExternal").is_empty());
}

/// 上传的地址本身就授权了上传，而报错会进操作日志和模型看到的工具结果。
#[tokio::test]
async fn a_failed_upload_is_reported_without_the_address_that_authorizes_it() {
    let slack = FakeSlack::start().await;
    // 没有服务在这个端口上：监听器随即关闭。
    let closed = TcpListener::bind("127.0.0.1:0").await.unwrap().local_addr().unwrap();
    let ticket = json!({"ok": true, "file_id": "F1", "upload_url": format!("http://{closed}/upload/v1/TICKET")});
    slack.script("files.getUploadURLExternal", vec![Answer::Json(ticket)]);
    let error = channel(&slack)
        .send_file(&at("C1", None), &report_file())
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("slack file upload"), "{error}");
    assert!(!error.contains("TICKET"), "{error}");
}

/// 大文件走慢速链路时，上传比别的调用都久。
#[tokio::test]
async fn an_upload_may_take_longer_than_the_other_calls() {
    let slack = FakeSlack::start().await;
    let request_timeout = Duration::from_secs(1);
    let channel = SlackChannel::new(SlackConfig {
        request_timeout,
        ..config(&slack)
    })
    .unwrap();
    let slow = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ticket = json!({
        "ok": true,
        "file_id": "F1",
        "upload_url": format!("http://{}/upload/v1/F1", slow.local_addr().unwrap()),
    });
    slack.script("files.getUploadURLExternal", vec![Answer::Json(ticket)]);
    let answer_late = async {
        let (mut stream, _) = slow.accept().await.unwrap();
        read_request(&mut stream).await.unwrap();
        tokio::time::sleep(request_timeout * 3 / 2).await;
        stream.write_all(&response("200 OK", &[], "")).await.unwrap();
    };
    let to = at("C1", None);
    let file = report_file();
    let (posted, ()) = tokio::join!(channel.send_file(&to, &file), answer_late);
    posted.unwrap();
    assert_eq!(slack.calls("files.completeUploadExternal").len(), 1);
}
