//! 聊天的笔记：每个对话在开始运行前读到它现在的样子，只在变了的时候写进会话。

use super::*;

const HEADING: &str = "user:[Notes of this chat. People here asked you to keep them, and they hold in all its \
                       conversations. This list replaces any above. Follow them without mentioning them.]";

/// 早先的进程在聊天 C1 里记下的笔记 `id`。
fn note(id: &str, text: &str) -> (EventKey, String) {
    let key = EventKey {
        platform: PLATFORM.into(),
        chat: ChatId(CHAT.into()),
        event: format!("note:{id}"),
    };
    let record = json!({"id": id, "chat": {"platform": PLATFORM, "id": CHAT}, "text": text});
    (key, record.to_string())
}

/// 有这条笔记的服务器，依次以 `steps` 作答。
async fn noted(steps: Vec<FauxStep>) -> Setup {
    let backlog = Arc::new(MemoryBacklog::default());
    let (key, record) = note("abc", "search is for tests");
    backlog.keep(&key, &record).await.unwrap();
    let mut setup = answering(steps);
    setup.config.notes = Some(Arc::new(Notes::new(backlog.clone())));
    setup.backlog = backlog;
    setup
}

#[tokio::test]
async fn every_conversation_of_the_chat_reads_its_notes_once() {
    let steps = ["one", "two", "three", "four"].map(FauxStep::text).into();
    let mut h = start(noted(steps).await);
    let notes = format!("{HEADING}\n- abc: search is for tests");
    h.say("m1", None, "first").await;
    h.answered(&thread("m1"), "one").await;
    h.say("m2", Some("m1"), "second").await;
    h.answered(&thread("m1"), "two").await;
    assert_eq!(
        h.requests()[1],
        [
            notes.as_str(),
            "user:U-asker: first",
            "assistant:one",
            "user:U-asker: second"
        ]
    );
    h.say("m3", None, "elsewhere").await;
    h.answered(&thread("m3"), "three").await;
    assert_eq!(h.requests()[2], [notes.as_str(), "user:U-asker: elsewhere"]);
    // 别的聊天没有这些笔记。
    h.say_directly("d1", "hi").await;
    h.answered(&direct(), "four").await;
    assert_eq!(h.requests()[3], ["user:hi"]);
    h.stop().await.unwrap();
}

#[tokio::test]
async fn a_server_that_keeps_no_notes_reports_them_and_leaves_them() {
    let mut setup = noted(Vec::new()).await;
    setup.config.notes = None;
    let mut h = start(setup);
    assert_eq!(
        h.event().await,
        ServerEvent::Failed {
            key: None,
            error: "note abc stays in the backlog: this server keeps no notes".into(),
        }
    );
    let backlog = h.backlog.clone();
    h.stop().await.unwrap();
    assert_eq!(pending(&backlog).await, ["note:abc"]);
}
