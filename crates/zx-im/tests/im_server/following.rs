//! 机器人参与过的线程里没点名的话：由模型决定回不回。它动手之前不显示任何东西，不必回的就什么都没有。

use zx_ai::ProviderErrorKind;

use super::*;

/// 不必说话时模型写的回答，与服务的约定一样。
const NOTHING_NEW: &str = "NOTHING_NEW";

/// 机器人在线程 m1 里回答过 `first`，之后依次以 `steps` 作答。
async fn answered_once(steps: Vec<FauxStep>) -> Harness {
    let steps = [FauxStep::text("first")].into_iter().chain(steps).collect();
    let mut h = start(answering(steps));
    h.say("m1", None, "why is checkout slow?").await;
    h.answered(&thread("m1"), "first").await;
    h.ran().await;
    h
}

/// 动手查一下。
fn looks() -> FauxStep {
    FauxStep::tool_call("c1", "mention", json!({"text": "looked"}))
}

#[tokio::test]
async fn anybody_goes_on_without_a_mention_after_a_release_or_a_restart_too() {
    let mut h = start(Setup {
        config: ServerConfig {
            idle: Duration::from_millis(20),
            ..Setup::default().config
        },
        ..answering(vec![FauxStep::text("first"), FauxStep::text("an hour ago")])
    });
    h.say("m1", None, "why is checkout slow?").await;
    h.answered(&thread("m1"), "first").await;
    while h.event().await != (ServerEvent::Released { key: key("m1") }) {}
    h.say_as(OTHER, "m2", "m1", Addressee::Nobody, "since when?").await;
    // 没有用工具就回答了：只有回答。
    h.posted(&thread("m1"), "an hour ago").await;
    assert_eq!(
        h.requests()[1],
        [
            "user:U-asker: why is checkout slow?".to_string(),
            "assistant:first".to_string(),
            unnamed("U-other: since when?"),
        ]
    );
    h.stop_with_nothing_left().await;
}

#[tokio::test]
async fn what_a_routine_reports_can_be_answered_without_a_mention() {
    let mut h = start(answering(vec![
        FauxStep::text("checkout is down"),
        looks(),
        FauxStep::text("add the ConfigMap"),
    ]));
    let check = Trigger {
        id: "9am".into(),
        place: TriggerPlace::Conversation(key("m1")),
        prompt: "check the cluster".into(),
        source: "routine".into(),
        kind: TriggerKind::Standing,
    };
    h.triggers.start(check).await.unwrap();
    h.announced(&thread("m1"), "checkout is down").await;
    h.say_as(OTHER, "m2", "m1", Addressee::Nobody, "how do I fix it?").await;
    // 它动手了，才有状态卡片。
    let status = h.posted(&thread("m1"), h.replies.working.clone()).await;
    h.answered_below(&status, "add the ConfigMap").await;
    h.stop_with_nothing_left().await;
}

#[tokio::test]
async fn what_needs_no_answer_leaves_no_trace() {
    let mut h = answered_once(vec![FauxStep::text(NOTHING_NEW), FauxStep::text("second")]).await;
    h.say_as(ASKER, "m2", "m1", Addressee::Nobody, "thanks").await;
    h.ran().await;
    h.say("m3", Some("m1"), "and then?").await;
    // 没有状态卡片，也没有回答；第一个回执是下一句点名的。
    assert_eq!(h.acknowledged.recv().await.unwrap().id.0, "m1");
    assert_eq!(h.acknowledged.recv().await.unwrap().id.0, "m3");
    h.answered(&thread("m1"), "second").await;
    h.stop_with_nothing_left().await;
}

#[tokio::test]
async fn a_failure_is_told_only_once_people_saw_it_work() {
    let down = || FauxStep::fail(ProviderErrorKind::Other, "HTTP 500");
    let mut h = answered_once(vec![down(), looks(), down()]).await;
    h.say_as(OTHER, "m2", "m1", Addressee::Nobody, "the cache was flushed")
        .await;
    h.ran().await;
    let why = format!("{}HTTP 500", h.replies.failed);
    let only_reported = ServerEvent::Failed {
        key: Some(key("m1")),
        error: why,
    };
    assert_eq!(h.event().await, only_reported);
    h.say_as(OTHER, "m3", "m1", Addressee::Nobody, "was it?").await;
    let status = h.posted(&thread("m1"), h.replies.working.clone()).await;
    h.failed(&status, "HTTP 500").await;
    h.stop_with_nothing_left().await;
}

#[tokio::test]
async fn somebody_who_names_the_bot_while_it_thinks_sees_it_work() {
    let mut h = answered_once(vec![FauxStep::Hang]).await;
    h.say_as(OTHER, "m2", "m1", Addressee::Nobody, "the cache was flushed")
        .await;
    h.requested(2).await;
    h.say("m3", Some("m1"), "is that so?").await;
    let status = h.posted(&thread("m1"), h.replies.working.clone()).await;
    h.acknowledged(&thread("m1"), "m3").await;
    h.say_as(OTHER, "m4", "m1", Addressee::Nobody, "/cancel").await;
    h.halted(&status, h.replies.cancelled.clone()).await;
    h.stop_with_nothing_left().await;
}

#[tokio::test]
async fn what_is_said_meanwhile_does_not_replace_the_answer_that_is_due() {
    let gate = Gate::new();
    let mut h = start(Setup {
        answer_gate: Some(gate.clone()),
        ..answering(vec![FauxStep::text("the disk"), FauxStep::text(NOTHING_NEW)])
    });
    h.say("m1", None, "why is checkout slow?").await;
    let status = h.posted(&thread("m1"), h.replies.working.clone()).await;
    gate.reached().await;
    h.say_as(OTHER, "m2", "m1", Addressee::Nobody, "thanks").await;
    h.routed_so_far().await;
    gate.release.cancel();
    h.answered_below(&status, "the disk").await;
    // 那句话不必回：没有新的卡片，也不说没有回答。
    h.ran().await;
    let read = h.requests().pop().unwrap().pop().unwrap();
    let meanwhile = "[If you have not yet answered what you were asked before this, answer that instead.]";
    assert_eq!(read, format!("{}\n{meanwhile}", unnamed("U-other: thanks")));
    h.stop_with_nothing_left().await;
}
