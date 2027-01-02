//! 反复做的事（`TriggerKind::Standing`）：在已有的对话里提问，没有人在等，所以不发状态消息；
//! 没有新内容时不说话，接连失败只说第一次，上一次还在排队时并入它。

use zx_ai::ProviderErrorKind;

use super::*;

/// 模型照约定说没有新内容。
const NOTHING_NEW: &str = "NOTHING_NEW";

/// 线程 `root` 里反复做的一件事，第 `id` 次。
fn check(root: &str, id: &str) -> Trigger {
    Trigger {
        id: id.into(),
        place: TriggerPlace::Conversation(key(root)),
        prompt: "check the cluster".into(),
        source: "routine".into(),
        kind: TriggerKind::Standing,
    }
}

/// 在线程 m1 里聊过一句的服务器，接下来按 `steps` 回答。
async fn talked_to(steps: Vec<FauxStep>) -> Harness {
    let mut all = vec![FauxStep::text("I will")];
    all.extend(steps);
    let mut h = start(answering(all));
    h.say("m1", None, "check the cluster every hour").await;
    h.answered(&thread("m1"), "I will").await;
    h
}

impl Harness {
    /// 等到此为止的触发都处理完，此后没有发出任何东西，也没有留下任何东西；报告的事件交给调用方。
    async fn ends_silently(self) -> Vec<ServerEvent> {
        let backlog = self.backlog.clone();
        let (sent, events) = self.stop_and_take().await;
        assert_eq!(sent, []);
        assert!(pending(&backlog).await.is_empty(), "{:?}", pending(&backlog).await);
        events
    }
}

#[tokio::test]
async fn what_is_new_is_posted_in_the_conversation_without_a_status() {
    let mut h = talked_to(vec![FauxStep::text("pod api-1 restarted")]).await;

    h.triggers.start(check("m1", "9am")).await.unwrap();

    h.announced(&thread("m1"), "pod api-1 restarted").await;
    let read = h.requests().pop().unwrap();
    assert_eq!(read[1], "assistant:I will", "it goes on in the session: {read:?}");
    assert!(read[2].starts_with("user:routine: check the cluster\n"), "{read:?}");
    assert!(read[2].contains(NOTHING_NEW), "{read:?}");
    let events = h.ends_silently().await;
    assert!(
        matches!(events.as_slice(), [ServerEvent::Triggered { .. }]),
        "{events:?}"
    );
}

#[tokio::test]
async fn nothing_is_posted_when_nothing_is_new() {
    let mut h = talked_to(vec![FauxStep::text(NOTHING_NEW), FauxStep::text("hello")]).await;
    h.triggers.start(check("m1", "9am")).await.unwrap();
    h.requested(2).await;
    h.ran().await;
    h.ran().await;
    // 此后的对话里，第一条发出的就是对人的回答。
    h.say("m2", Some("m1"), "anybody here?").await;
    h.answered(&thread("m1"), "hello").await;
    h.ends_silently().await;
}

#[tokio::test]
async fn a_failure_is_told_once_until_it_works_again() {
    let down = || FauxStep::fail(ProviderErrorKind::Other, "HTTP 500");
    let steps = vec![down(), down(), FauxStep::text("pod api-1 restarted"), down()];
    let mut h = talked_to(steps).await;
    h.ran().await;
    for id in ["1", "2", "3", "4"] {
        h.triggers.start(check("m1", id)).await.unwrap();
        h.ran().await;
    }
    let failed = format!("{}HTTP 500", h.replies.failed);
    h.announced(&thread("m1"), failed.clone()).await;
    h.announced(&thread("m1"), "pod api-1 restarted").await;
    h.announced(&thread("m1"), failed).await;
    h.ends_silently().await;
}

#[tokio::test]
async fn a_time_that_comes_while_the_one_before_waits_is_one_with_it() {
    let mut h = start(Setup {
        config: ServerConfig {
            max_running: NonZeroUsize::MIN,
            ..Setup::default().config
        },
        ..answering(vec![FauxStep::Hang, FauxStep::text("all is well")])
    });
    h.say_directly("d1", "hold the slot").await;
    let held = h.posted(&direct(), h.replies.working.clone()).await;
    for id in ["9am", "10am", "11am"] {
        h.triggers.start(check("m1", id)).await.unwrap();
    }
    h.routed_so_far().await;
    h.say_directly("d2", "/cancel").await;
    h.halted(&held, h.replies.cancelled.clone()).await;
    // 没有说过在排队，三次只做了一次。
    h.announced(&thread("m1"), "all is well").await;
    assert_eq!(h.requests().len(), 2);
    h.ends_silently().await;
}

#[tokio::test]
async fn a_person_who_joins_sees_that_work_goes_on_and_gets_an_answer() {
    let gate = Gate::new();
    let steps = vec![FauxStep::text(NOTHING_NEW), FauxStep::text("it is fine")];
    let mut h = start(Setup {
        answer_gate: Some(gate.clone()),
        ..answering(steps)
    });
    h.triggers.start(check("m1", "9am")).await.unwrap();
    gate.reached().await;
    h.say("m2", Some("m1"), "how is it?").await;
    let status = h.posted(&thread("m1"), h.replies.working.clone()).await;
    h.acknowledged(&thread("m1"), "m2").await;
    gate.release.cancel();
    // 中途的“没有新内容”不发出去。
    h.answered_below(&status, "it is fine").await;
    h.ends_silently().await;
}

#[tokio::test]
async fn a_person_is_never_left_without_an_answer() {
    let mut h = start(answering(vec![FauxStep::text(NOTHING_NEW)]));
    h.say("m1", None, "anything new?").await;
    h.answered(&thread("m1"), &Replies::default().no_answer).await;
    h.ends_silently().await;
}

#[tokio::test]
async fn a_person_who_cancels_it_is_told_so() {
    let down = FauxStep::fail(ProviderErrorKind::Other, "HTTP 500");
    let mut h = talked_to(vec![down, FauxStep::Hang]).await;
    h.triggers.start(check("m1", "9am")).await.unwrap();
    h.announced(&thread("m1"), format!("{}HTTP 500", h.replies.failed))
        .await;
    // 接着又没做成，但这次有人在场。
    h.triggers.start(check("m1", "10am")).await.unwrap();
    h.requested(3).await;
    h.say("m2", Some("m1"), "/cancel").await;
    h.posted(&thread("m1"), h.replies.cancelled.clone()).await;
    h.ends_silently().await;
}

#[tokio::test]
async fn a_restart_in_between_is_not_talked_about() {
    let h = talked_to(vec![FauxStep::Hang]).await;
    h.triggers.start(check("m1", "9am")).await.unwrap();
    h.requested(2).await;
    let left = Setup {
        store: Some(h.sessions.store.clone()),
        backlog: h.backlog.clone(),
        ..answering(vec![FauxStep::text("pod api-1 restarted")])
    };
    let (sent, _) = h.stop_and_take().await;
    assert_eq!(sent, []);
    assert_eq!(pending(&left.backlog).await, [WORK]);

    let mut h = start(left);

    h.announced(&thread("m1"), "pod api-1 restarted").await;
    h.resumed(key("m1"), 1).await;
    h.ends_silently().await;
}

#[tokio::test]
async fn what_there_is_no_room_for_is_only_reported() {
    let mut h = start(Setup {
        config: ServerConfig {
            max_conversations: NonZeroUsize::MIN,
            ..Setup::default().config
        },
        ..answering(vec![FauxStep::text("hello")])
    });
    h.say_directly("d1", "hi").await;
    h.answered(&direct(), "hello").await;
    h.triggers.start(check("m1", "9am")).await.unwrap();
    let ServerEvent::Failed { error, .. } = h.event().await else {
        panic!("expected a failure")
    };
    assert!(error.contains("max_conversations"), "{error}");
    h.ends_silently().await;
}
