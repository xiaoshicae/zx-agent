//! 向人提问：提问之后运行就此结束，选中的一项作为那个人的消息到来；失败的运行下面有“重试”。

use zx_ai::ProviderErrorKind;

use super::*;

/// 提了问的工具调用，与 `ask_question` 留下的一样。
fn asks() -> FauxStep {
    let asked = json!({"text": "asked", "terminate": true, "details": {"quiet": true}});
    FauxStep::tool_call("c1", "mention", asked)
}

/// 有人在线程 m1 里的提问卡片 `card` 上选了 `option`。
fn pick(card: &str, option: &str) -> Inbound {
    let Inbound::Message(mut message) = message(CHAT, card, Some("m1"), option) else {
        unreachable!("it is a message")
    };
    message.picked = Some(Picked {
        question: "Restart payment?".into(),
        card: json!([]),
    });
    Inbound::Message(message)
}

#[tokio::test]
async fn a_run_that_asked_says_nothing_more_and_what_is_chosen_goes_on_in_the_conversation() {
    let mut h = start(answering(vec![asks(), FauxStep::text("restarted")]));
    h.say("m1", None, "payment is down").await;
    let status = h.posted(&thread("m1"), h.replies.working.clone()).await;
    h.closed_status(&status, WorkState::Done).await;

    h.inject.send(pick("q1", "Restart")).await.unwrap();
    // 卡片说明选了什么，代替回执。
    assert_eq!(h.next().await, Sent::Settled("Restart".into()));
    h.answered(&thread("m1"), "restarted").await;
    // 同一张卡片只有第一次点击算数。
    h.inject.send(pick("q1", "Leave it")).await.unwrap();
    h.routed_so_far().await;
    let asked = h.requests()[1].last().unwrap().clone();
    assert_eq!(
        asked,
        "user:U-asker: Restart\n[chosen for the question: Restart payment?]"
    );
    assert_eq!(h.requests().len(), 2);
}

#[tokio::test]
async fn an_option_that_reads_like_a_command_is_not_one() {
    let mut h = start(answering(vec![FauxStep::text("one"), FauxStep::text("two")]));
    h.say("m1", None, "hi").await;
    h.answered(&thread("m1"), "one").await;
    h.inject.send(pick("q1", "/new")).await.unwrap();
    assert_eq!(h.next().await, Sent::Settled("/new".into()));
    h.answered(&thread("m1"), "two").await;
    h.stop_with_nothing_left().await;
}

#[tokio::test]
async fn a_run_that_asked_before_the_process_was_killed_is_not_done_again() {
    let mut first = start(Setup {
        updates: Updates::Hang,
        ..answering(vec![asks()])
    });
    first.say("m1", None, "payment is down").await;
    let status = first.posted(&thread("m1"), first.replies.working.clone()).await;
    first.closed_status(&status, WorkState::Done).await;

    let mut h = start(first.killed(vec![FauxStep::text("never asked")]).await);

    h.closed_status(&status, WorkState::Done).await;
    assert!(h.requests().is_empty());
    h.stop_with_nothing_left().await;
}

#[tokio::test]
async fn a_summary_after_a_question_says_how_it_went() {
    let mut h = start(answering(vec![asks()]));
    h.say_directly("d1", "payment is down").await;
    let status = h.posted(&direct(), h.replies.working.clone()).await;
    h.closed_status(&status, WorkState::Done).await;
    h.say_directly("d2", "/compact").await;
    let status = h.posted(&direct(), h.replies.working.clone()).await;
    h.noticed(&status, h.replies.nothing_to_compact.clone()).await;
    h.stop().await.unwrap();
}

#[tokio::test]
async fn a_failed_run_can_be_tried_again_with_a_click() {
    let steps = vec![
        FauxStep::fail(ProviderErrorKind::Other, "HTTP 500"),
        FauxStep::text("hello"),
    ];
    let mut h = start(answering(steps));
    h.say("m1", None, "hi").await;
    let status = h.posted(&thread("m1"), h.replies.working.clone()).await;
    h.failed(&status, "HTTP 500").await;
    h.inject.send(pick("q1", "Retry")).await.unwrap();
    assert_eq!(h.next().await, Sent::Settled("Retry".into()));
    h.answered(&thread("m1"), "hello").await;
    h.stop_with_nothing_left().await;
}
