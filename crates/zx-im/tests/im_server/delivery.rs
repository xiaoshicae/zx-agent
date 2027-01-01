//! 送出工作的内容：平台不收时过一会儿再试，几次都不收时放弃；停机或崩溃时还没送出的，由下次启动接着送。

use zx_ai::ProviderErrorKind;

use super::long_answers::answering_in_three_messages;
use super::*;

/// 平台不许换消息，又拒绝发出 `text` 这么多次：内容送不出去。
fn refusing(text: &str, refusals: usize, steps: Vec<FauxStep>) -> Setup {
    Setup {
        updates: Updates::Refused,
        refused: Some(text.into()),
        refusals,
        ..answering(steps)
    }
}

impl Harness {
    /// 期望线程 m1 里试过用 `text` 替换 `status`，又试过另发一条。
    async fn tried(&mut self, status: &MessageRef, text: &str) {
        self.updated(status, text).await;
        self.posted(&thread("m1"), text).await;
    }
}

#[tokio::test(start_paused = true)]
async fn an_answer_the_platform_does_not_take_is_tried_again_until_it_does() {
    let steps = vec![FauxStep::text("the answer"), FauxStep::text("still so")];
    let mut h = start(refusing("the answer", 2, steps));
    h.say("m1", None, "hello").await;
    let status = h.posted(&thread("m1"), h.replies.working.clone()).await;
    let asked = tokio::time::Instant::now();
    h.tried(&status, "the answer").await;
    h.tried(&status, "the answer").await;
    assert_eq!(asked.elapsed().as_secs(), 5);
    // 期间说的话等它送出之后再回答。
    h.say("m2", Some("m1"), "and now?").await;
    tokio::time::sleep(Duration::from_secs(30)).await;
    h.tried(&status, "the answer").await;
    let status = h.posted(&thread("m1"), h.replies.working.clone()).await;
    h.tried(&status, "still so").await;
    h.stop_with_nothing_left().await;
}

#[tokio::test(start_paused = true)]
async fn an_answer_the_platform_never_takes_is_given_up_and_reported() {
    let mut h = start(refusing("the answer", usize::MAX, vec![FauxStep::text("the answer")]));
    h.say("m1", None, "hello").await;
    let status = h.posted(&thread("m1"), h.replies.working.clone()).await;
    // 最后一次再试之后。
    tokio::time::sleep(Duration::from_secs(20 * 60)).await;
    for _ in 0..5 {
        h.tried(&status, "the answer").await;
        // 换不了，也发不出。
        h.event().await;
        h.event().await;
    }
    let given_up = ServerEvent::Failed {
        key: Some(key("m1")),
        error: "gave up delivering the end of the work after 5 attempts".into(),
    };
    assert_eq!(h.event().await, given_up);
    h.stop_with_nothing_left().await;
}

#[tokio::test(start_paused = true)]
async fn what_the_platform_took_of_a_long_answer_is_not_sent_again() {
    let (mut setup, [first, second, third]) = answering_in_three_messages();
    setup.refused = Some(second.clone());
    setup.refusals = 1;
    let mut h = start(setup);
    h.say("m1", None, "report").await;
    h.answered(&thread("m1"), &first).await;
    h.posted(&thread("m1"), second.clone()).await;
    tokio::time::sleep(Duration::from_secs(5)).await;
    h.posted(&thread("m1"), second).await;
    h.posted(&thread("m1"), third).await;
    h.stop_with_nothing_left().await;
}

#[tokio::test(start_paused = true)]
async fn the_file_of_a_long_answer_is_not_posted_again_with_its_notice() {
    let attached = Replies::default().answer_attached;
    let mut setup = refusing(&attached, 1, vec![FauxStep::text("a long answer")]);
    setup.config.long_answer_chars = NonZeroUsize::new(5).unwrap();
    let mut h = start(setup);
    h.say("m1", None, "report").await;
    let status = h.posted(&thread("m1"), h.replies.working.clone()).await;
    assert!(matches!(h.next().await, Sent::File { .. }));
    h.tried(&status, &attached).await;
    tokio::time::sleep(Duration::from_secs(5)).await;
    h.tried(&status, &attached).await;
    h.stop_with_nothing_left().await;
}

#[tokio::test]
async fn an_answer_not_delivered_before_the_stop_is_delivered_at_the_next_start() {
    let mut h = start(refusing("the answer", usize::MAX, vec![FauxStep::text("the answer")]));
    h.say("m1", None, "hello").await;
    let status = h.posted(&thread("m1"), h.replies.working.clone()).await;
    h.tried(&status, "the answer").await;
    // 送出它不必打开会话。
    let left = Setup {
        fail_open: Some("disk full".into()),
        ..h.stopped(Vec::new()).await
    };

    let mut h = start(left);

    h.updated(&status, "the answer").await;
    assert!(h.requests().is_empty());
    h.stop_with_nothing_left().await;
}

#[tokio::test]
async fn an_answer_not_delivered_is_delivered_however_often_its_run_was_resumed() {
    let mut h = start(refusing("the answer", usize::MAX, vec![FauxStep::text("the answer")]));
    h.say("m1", None, "hello").await;
    let status = h.posted(&thread("m1"), h.replies.working.clone()).await;
    h.tried(&status, "the answer").await;
    let left = h.stopped(Vec::new()).await;
    let (key, record) = left.backlog.pending().await.unwrap().remove(0).unwrap();
    let often = record.replace(r#""resumed":0"#, r#""resumed":5"#);
    assert_ne!(often, record);
    left.backlog.amend(&key, &often).await.unwrap();

    let mut h = start(left);

    h.updated(&status, "the answer").await;
    h.stop_with_nothing_left().await;
}

#[tokio::test]
async fn an_answer_not_delivered_is_not_sent_to_a_chat_no_longer_served() {
    let mut h = start(refusing("the answer", usize::MAX, vec![FauxStep::text("the answer")]));
    h.say("m1", None, "hello").await;
    let status = h.posted(&thread("m1"), h.replies.working.clone()).await;
    h.tried(&status, "the answer").await;
    let mut left = h.stopped(Vec::new()).await;
    left.config.access = Access::default();

    let mut h = start(left);

    h.updated(&status, h.replies.interrupted.clone()).await;
    let (sent, _) = h.stop_and_take().await;
    assert_eq!(sent, []);
}

#[tokio::test]
async fn the_rest_of_a_long_answer_is_sent_at_the_next_start() {
    let (mut setup, [first, second, third]) = answering_in_three_messages();
    setup.refused = Some(second.clone());
    let mut h = start(setup);
    h.say("m1", None, "report").await;
    h.answered(&thread("m1"), &first).await;
    h.posted(&thread("m1"), second.clone()).await;

    let mut h = start(h.stopped(Vec::new()).await);

    h.posted(&thread("m1"), second).await;
    h.posted(&thread("m1"), third).await;
    h.stop_with_nothing_left().await;
}

#[tokio::test]
async fn how_a_run_failed_is_told_at_the_next_start_and_the_run_is_not_done_again() {
    let failure = format!("{}HTTP 400: bad request", Replies::default().failed);
    let mut first = start(Setup {
        updates: Updates::Hang,
        ..answering(vec![FauxStep::fail(ProviderErrorKind::Other, "HTTP 400: bad request")])
    });
    first.say("m1", None, "hello").await;
    let status = first.posted(&thread("m1"), first.replies.working.clone()).await;
    // 平台还没有收下它。
    first.updated(&status, &failure).await;

    let mut h = start(first.killed(vec![FauxStep::text("never asked")]).await);

    h.updated(&status, failure).await;
    assert!(h.requests().is_empty());
    h.stop_with_nothing_left().await;
}

/// 回答了一次、又因插话接着运行的对话：在第一个回答之后有人插了话，随即放行。
async fn answering_twice(setup: Setup) -> (Harness, MessageRef) {
    let gate = Gate::new();
    let mut h = start(Setup {
        answer_gate: Some(gate.clone()),
        ..setup
    });
    h.say("m1", None, "check the cluster").await;
    let status = h.posted(&thread("m1"), h.replies.working.clone()).await;
    gate.reached().await;
    h.say("m2", Some("m1"), "the logs too").await;
    h.acknowledged(&thread("m1"), "m2").await;
    gate.release.cancel();
    (h, status)
}

#[tokio::test]
async fn an_answer_on_the_way_that_is_not_taken_is_sent_before_the_last_one() {
    let steps = vec![FauxStep::text("first"), FauxStep::text("second")];
    let (mut h, status) = answering_twice(refusing("first", 1, steps)).await;
    h.tried(&status, "first").await;
    // 状态还在原处，所以没有发新的。
    h.tried(&status, "first").await;
    h.posted(&thread("m1"), "second").await;
    h.stop_with_nothing_left().await;
}

#[tokio::test]
async fn an_answer_on_the_way_that_a_killed_process_did_not_deliver_is_delivered_first() {
    let (mut first, status) = answering_twice(Setup {
        updates: Updates::Hang,
        ..answering(vec![FauxStep::text("first"), FauxStep::Hang])
    })
    .await;
    // 平台还没有收下它。
    first.updated(&status, "first").await;

    let mut h = start(first.killed(vec![FauxStep::text("second")]).await);

    h.updated(&status, "first").await;
    h.answered(&thread("m1"), "second").await;
    h.stop_with_nothing_left().await;
}
