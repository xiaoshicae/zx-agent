//! 收到消息的回执，以及状态卡片：工作每走一步更新一次，至少隔 3 秒；结束时回答另发一条，卡片收起，没有走过一步的删除；
//! 上面的停止按钮只停它所说的那项工作。

use zx_ai::ContentBlock;

use super::*;

/// 更新同一张卡片至少隔的时间。
const REDRAW_EVERY: Duration = Duration::from_secs(3);

/// 模型说了 `said`，接着用不必审批的工具看一眼。
fn looks(said: &str) -> FauxStep {
    let FauxStep::Respond { mut blocks, stop } = FauxStep::tool_call("c1", "mention", json!({"text": "looked"})) else {
        unreachable!("a tool call is a response")
    };
    blocks.insert(0, ContentBlock::Text { text: said.into() });
    FauxStep::Respond { blocks, stop }
}

fn step(title: &str) -> WorkStep {
    WorkStep {
        title: title.into(),
        details: r#"mention {"text":"looked"}"#.into(),
    }
}

#[tokio::test(start_paused = true)]
async fn the_card_shows_each_step_and_is_folded_up_below_it_comes_the_answer() {
    let mut h = start(answering(vec![looks("Check the **nodes**:"), FauxStep::Hang]));
    h.say("m1", None, "how is the cluster?").await;
    let posted = h.posted(&thread("m1"), h.replies.working.clone()).await;
    let since = tokio::time::Instant::now();

    let card = h.redrawn(&posted).await;

    assert_eq!(since.elapsed(), REDRAW_EVERY);
    let working = WorkCard {
        title: h.replies.working.clone(),
        steps: vec![step("Check the nodes")],
        state: WorkState::Running,
    };
    assert_eq!(card, working);
    h.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn the_work_does_not_wait_until_the_platform_took_the_receipt_of_the_message() {
    let pace = Duration::from_secs(5);
    let mut h = start(Setup {
        pace: Some(pace),
        ..answering(vec![FauxStep::text("hello")])
    });
    let since = tokio::time::Instant::now();
    h.say("m1", None, "hi").await;
    h.posted(&thread("m1"), h.replies.working.clone()).await;
    h.posted(&thread("m1"), "hello").await;
    // 回答之前只等了状态卡片，它与回执同时发出。
    assert_eq!(since.elapsed(), pace);
    // 开出线程的消息本身不在线程里。
    let chat = Destination {
        thread: None,
        ..thread("m1")
    };
    h.acknowledged(&chat, "m1").await;
    h.stop().await.unwrap();
}

#[tokio::test]
async fn work_that_took_steps_keeps_them_on_its_card_when_it_is_answered() {
    let mut h = start(answering(vec![
        looks("Check the nodes"),
        looks("Check the pods"),
        FauxStep::text("all is well"),
    ]));
    h.say("m1", None, "how is the cluster?").await;
    let posted = h.posted(&thread("m1"), h.replies.working.clone()).await;

    // 先是回答，它会提醒人；再收起卡片。
    h.posted(&thread("m1"), "all is well").await;
    let card = h.redrawn(&posted).await;
    assert_eq!(card.state, WorkState::Done);
    assert_eq!(card.steps, [step("Check the nodes"), step("Check the pods")]);
    assert_eq!(card.title, format!("{} · 0s", h.replies.finished));
    h.stop_with_nothing_left().await;
}

#[tokio::test]
async fn a_platform_that_deletes_nothing_keeps_the_card_as_a_note() {
    let mut h = start(Setup {
        deletes: false,
        ..answering(vec![FauxStep::text("hello")])
    });
    h.say("m1", None, "hi").await;
    let posted = h.posted(&thread("m1"), h.replies.working.clone()).await;
    h.posted(&thread("m1"), "hello").await;
    assert_eq!(h.next().await, Sent::Deleted(posted.clone()));
    let card = h.redrawn(&posted).await;
    assert_eq!((card.state, card.steps.len()), (WorkState::Done, 0));
    h.stop().await.unwrap();
}

#[tokio::test]
async fn a_card_that_cannot_be_changed_is_reported_and_the_answer_is_posted_all_the_same() {
    let mut h = start(Setup {
        updates: Updates::Refused,
        ..answering(vec![looks("Check the nodes"), FauxStep::text("all is well")])
    });
    h.say("m1", None, "how is the cluster?").await;
    let posted = h.posted(&thread("m1"), h.replies.working.clone()).await;
    h.answered_below(&posted, "all is well").await;
    assert_eq!(
        h.event().await,
        ServerEvent::Failed {
            key: Some(key("m1")),
            error: format!("cannot update message {}: update refused", posted.id),
        }
    );
    h.stop_with_nothing_left().await;
}

#[tokio::test]
async fn the_stop_button_ends_the_work_of_its_card_and_no_other() {
    let mut h = start(answering(vec![
        FauxStep::text("first"),
        looks("Check the nodes"),
        FauxStep::Hang,
    ]));
    h.say("m1", None, "one").await;
    h.answered(&thread("m1"), "first").await;
    let ended = h.last_work();
    h.say("m2", Some("m1"), "two").await;
    let posted = h.posted(&thread("m1"), h.replies.working.clone()).await;
    h.requested(3).await;

    // 迟到的点击：那项工作已经结束。
    h.press_stop("m1", &ended).await;
    h.press_stop("m1", &h.last_work()).await;

    let card = h.redrawn(&posted).await;
    assert_eq!(
        (card.title, card.state),
        (h.replies.cancelled.clone(), WorkState::Stopped)
    );
    assert_eq!(card.steps, [step("Check the nodes")]);
    h.stop_with_nothing_left().await;
}

#[tokio::test]
async fn a_stop_after_the_last_work_ended_does_nothing() {
    let mut h = start(answering(vec![FauxStep::text("first")]));
    h.say("m1", None, "one").await;
    h.answered(&thread("m1"), "first").await;
    h.press_stop("m1", &h.last_work()).await;
    h.routed_so_far().await;
    let (sent, events) = h.stop_and_take().await;
    assert_eq!(sent, []);
    assert!(
        matches!(events.as_slice(), [ServerEvent::Unauthorized { .. }]),
        "{events:?}"
    );
}
