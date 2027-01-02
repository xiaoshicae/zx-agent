//! 说好到时候再看一眼的事（`TriggerKind::CheckBack`）：有人在等结果，所以做不成也要说；还没有结果时不打扰。

use zx_ai::ProviderErrorKind;

use super::*;

/// 到点了：在线程 m1 里再看一眼。
fn due() -> Trigger {
    Trigger {
        id: "9am".into(),
        place: TriggerPlace::Conversation(key("m1")),
        prompt: "is payment running?".into(),
        source: "check_back:0:abc".into(),
        kind: TriggerKind::CheckBack,
    }
}

#[tokio::test]
async fn the_result_is_posted_in_the_conversation_and_nowhere_else() {
    let looks = FauxStep::tool_call("c1", "mention", json!({"text": "looked"}));
    let mut h = start(answering(vec![looks, FauxStep::text("payment is running")]));
    h.triggers.start(due()).await.unwrap();
    // 没有状态卡片，也不显示在聊天本身。
    h.posted(&thread("m1"), "payment is running").await;
    h.stop_with_nothing_left().await;
}

#[tokio::test]
async fn nothing_is_said_while_there_is_no_result() {
    // 与 `check_back` 在回看时留下的一样。
    let again = json!({"text": "set", "terminate": true, "details": {"quiet": true}});
    let mut h = start(answering(vec![
        FauxStep::tool_call("c1", "mention", again),
        FauxStep::text("hello"),
    ]));
    h.triggers.start(due()).await.unwrap();
    h.ran().await;
    h.say("m2", Some("m1"), "anybody here?").await;
    h.answered(&thread("m1"), "hello").await;
    h.stop_with_nothing_left().await;
}

#[tokio::test]
async fn whoever_counts_on_it_hears_when_it_cannot_be_done() {
    let mut h = start(answering(vec![FauxStep::fail(ProviderErrorKind::Other, "HTTP 500")]));
    h.triggers.start(due()).await.unwrap();
    let asked = Sent::Asked {
        to: thread("m1"),
        question: format!("{}HTTP 500", h.replies.failed),
        options: vec![h.replies.retry.clone()],
    };
    assert_eq!(h.next().await, asked);
    h.stop_with_nothing_left().await;

    let mut setup = answering(vec![FauxStep::text("used up")]);
    setup.config.daily = DailyLimit::new(Some(NonZeroU64::MIN), None).unwrap();
    let mut h = start(setup);
    h.say("m1", None, "hi").await;
    h.answered(&thread("m1"), "used up").await;
    h.ran().await;
    h.triggers.start(due()).await.unwrap();
    h.posted(&thread("m1"), h.replies.daily_limit.clone()).await;
    h.stop().await.unwrap();
}
