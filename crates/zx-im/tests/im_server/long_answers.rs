//! 一条消息放不下的回答：拆成几条消息，其余的在线程里；太长、不便作为消息阅读时作为 Markdown 文件发出，
//! 平台发不了时作为文本发出。

use super::*;

/// 服务器的模型以 `answer` 回答，超过十个字符的回答作为文件发出，`refused` 除外。
fn long_answers(answer: &str, refused: Option<&str>) -> Harness {
    let mut setup = Setup {
        refused: refused.map(String::from),
        ..answering(vec![FauxStep::text(answer)])
    };
    setup.config.long_answer_chars = NonZeroUsize::new(10).unwrap();
    start(setup)
}

/// 内容为 `answer` 的文件 `answer.md`。
fn answer_file(answer: &str) -> Attachment {
    Attachment {
        name: "answer.md".into(),
        bytes: answer.as_bytes().to_vec(),
    }
}

#[tokio::test]
async fn a_long_answer_is_posted_as_a_file_and_the_status_says_so() {
    let answer = "a report of more than ten characters";
    let mut h = long_answers(answer, None);
    h.say("m1", None, "report").await;
    let status = h.posted(&thread("m1"), h.replies.working.clone()).await;
    match h.next().await {
        Sent::File { to, file } => assert_eq!((to, file), (thread("m1"), answer_file(answer))),
        other => panic!("expected the answer as a file, got {other:?}"),
    }
    h.updated(&status, h.replies.answer_attached.clone()).await;
    h.stop().await.unwrap();
}

#[tokio::test]
async fn a_short_answer_stays_text() {
    let mut h = long_answers("ten chars!", None);
    h.say("m1", None, "hello").await;
    h.answered(&thread("m1"), "ten chars!").await;
    h.stop().await.unwrap();
}

#[tokio::test]
async fn a_long_answer_the_platform_cannot_post_as_a_file_is_posted_as_text() {
    let answer = "a report of more than ten characters";
    let mut h = long_answers(answer, Some("answer.md"));
    h.say("m1", None, "report").await;
    let status = h.posted(&thread("m1"), h.replies.working.clone()).await;
    match h.next().await {
        Sent::File { file, .. } => assert_eq!(file.name, "answer.md"),
        other => panic!("expected an attempt to post the file, got {other:?}"),
    }
    h.updated(&status, answer).await;
    match h.event().await {
        ServerEvent::Failed { key: failed_in, error } => {
            assert_eq!(failed_in, Some(key("m1")));
            assert!(error.contains("cannot post the answer as answer.md"), "{error}");
        }
        other => panic!("expected the failure, got {other:?}"),
    }
    h.stop().await.unwrap();
}

/// 模型以三条消息才放得下的文本回答，这么长还不作为文件发出；连同回答的三段。
fn answering_in_three_messages() -> (Setup, [String; 3]) {
    let parts = ["a".repeat(4000), "b".repeat(4000), "c".repeat(10)];
    let mut setup = answering(vec![FauxStep::text(parts.concat())]);
    setup.config.long_answer_chars = NonZeroUsize::new(10_000).unwrap();
    (setup, parts)
}

#[tokio::test]
async fn an_answer_longer_than_a_message_goes_on_in_the_thread() {
    let (setup, [first, second, third]) = answering_in_three_messages();
    let mut h = start(setup);
    h.say("m1", None, "report").await;
    h.answered(&thread("m1"), &first).await;
    h.posted(&thread("m1"), second).await;
    h.posted(&thread("m1"), third).await;
    h.stop().await.unwrap();
}

#[tokio::test]
async fn the_rest_of_a_long_answer_in_a_direct_chat_goes_into_a_thread_of_its_first_message() {
    let (setup, [first, second, third]) = answering_in_three_messages();
    let mut h = start(setup);
    h.say_directly("d1", "report").await;
    let status = h.posted(&direct(), h.replies.working.clone()).await;
    h.updated(&status, first).await;
    h.posted(&status.thread(), second).await;
    h.posted(&status.thread(), third).await;
    h.stop().await.unwrap();
}

#[tokio::test]
async fn a_long_answer_that_cannot_replace_its_status_is_posted_whole() {
    let (mut setup, [first, second, third]) = answering_in_three_messages();
    setup.updates = Updates::Refused;
    let mut h = start(setup);
    h.say("m1", None, "report").await;
    h.answered(&thread("m1"), &first).await;
    for part in [first, second, third] {
        h.posted(&thread("m1"), part).await;
    }
    h.stop().await.unwrap();
}

#[tokio::test]
async fn a_message_of_a_long_answer_that_is_refused_is_tried_once_more_and_the_answer_ends_there() {
    let (mut setup, [first, second, _]) = answering_in_three_messages();
    setup.refused = Some(second.clone());
    let mut h = start(setup);
    h.say("m1", None, "report").await;
    h.answered(&thread("m1"), &first).await;
    for _ in 0..2 {
        h.posted(&thread("m1"), second.clone()).await;
        let error = "cannot post: post refused".into();
        assert_eq!(
            h.event().await,
            ServerEvent::Failed {
                key: Some(key("m1")),
                error
            }
        );
    }
    let (sent, _) = h.stop_and_take().await;
    assert_eq!(sent, []);
}

#[tokio::test(start_paused = true)]
async fn each_message_of_a_long_answer_has_the_time_limit_to_itself() {
    let (mut setup, [first, second, third]) = answering_in_three_messages();
    // 平台收下两条就超过一次调用的时限，30 秒。
    setup.pace = Some(Duration::from_secs(16));
    let mut h = start(setup);
    h.say("m1", None, "report").await;
    h.answered(&thread("m1"), &first).await;
    h.posted(&thread("m1"), second).await;
    h.posted(&thread("m1"), third).await;
    let (_, events) = h.stop_and_take().await;
    assert!(events.is_empty(), "{events:?}");
}
