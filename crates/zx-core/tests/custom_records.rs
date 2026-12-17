//! 扩展追加到会话的记录：`custom` 条目不进入模型上下文，`custom_message` 条目在模型看来是用户消息。

use serde_json::json;
use zx_ai::{Message, UserMessage, UserMessageKind};
use zx_core::transcript::Transcript;
use zx_testing::{Seed, custom_type, header, note, summarize};

#[tokio::test]
async fn custom_messages_join_the_projection_as_user_messages_and_custom_entries_stay_out() {
    let mut transcript = Transcript::in_memory(header());
    transcript.append_message(Message::user("first")).await.unwrap();
    transcript
        .append_custom_entry(custom_type("state"), json!({"n": 1}))
        .await
        .unwrap();
    let id = transcript.append_custom_message(note("remember")).await.unwrap();

    assert_eq!(summarize(&transcript.messages()), ["user:first", "user:remember"]);
    let projected = transcript.projection();
    assert_eq!(projected[1].entry_id, id);
    assert!(matches!(
        &projected[1].message,
        Message::User(UserMessage {
            kind: UserMessageKind::Custom,
            ..
        })
    ));
    // 上下文修正像对待任何用户消息一样针对这条记录。
    transcript.append_context_edit(&id, None).await.unwrap();
    assert_eq!(summarize(&transcript.messages()), ["user:first"]);
    assert_eq!(transcript.entries().len(), 4);
}

#[tokio::test]
async fn custom_records_are_written_with_camel_case_fields_and_reopen() {
    let mut seed = Seed::in_memory(header()).await;
    let stored = seed.stored();
    seed.append_message(Message::user("first")).await.unwrap();
    seed.append_custom_entry(custom_type("state"), json!(1)).await.unwrap();
    seed.append_custom_message(note("remember")).await.unwrap();
    drop(seed);

    let records = stored.records().await;
    assert_eq!(records[1]["type"], "custom");
    assert_eq!(
        (records[1]["customType"].as_str(), records[1]["data"].as_u64()),
        (Some("state"), Some(1))
    );
    assert_eq!(records[2]["type"], "custom_message");
    assert_eq!(
        (
            records[2]["customType"].as_str(),
            records[2]["content"].as_str(),
            records[2]["display"].as_bool(),
            records[2]["details"]["n"].as_u64()
        ),
        (Some("note"), Some("remember"), Some(true), Some(1))
    );
    assert_eq!(records[2]["parentId"], records[1]["id"]);
    let reopened = stored.open().await.unwrap();
    assert_eq!(summarize(&reopened.messages()), ["user:first", "user:remember"]);
}
