use std::collections::BTreeMap;
use std::path::Path;

use zx_ai::Message;
use zx_core::transcript::{Entry, EntryKind, MessageEntry, TRANSCRIPT_VERSION};

use super::test_support::{header, texts};
use super::*;

/// 在 `cwd` 中于 `timestamp` 开始、ID 为 `id` 的会话的头部。
fn header_of(id: &str, cwd: &str, timestamp: u64) -> TranscriptHeader {
    TranscriptHeader {
        id: id.into(),
        timestamp,
        ..TranscriptHeader::new(Path::new(cwd))
    }
}

/// 提示词 `prompt` 的记录，是时间为 `timestamp` 的根条目，与会话记录写出的一样。
fn prompt_record(timestamp: u64, prompt: &str) -> String {
    let entry = Entry {
        id: "e1".into(),
        parent_id: None,
        timestamp,
        kind: EntryKind::Message(MessageEntry {
            message: Message::user(prompt),
            actor: None,
        }),
    };
    serde_json::to_string(&entry).unwrap()
}

/// 在 `store` 中创建 `header` 的会话，写入一条提示词，然后释放它。提示词的时间是会话开始后一毫秒，
/// 而不是当前时间：列出时按这个时间给会话排序，而两条当前时间写的提示词可能落在同一毫秒。
async fn seed(store: &JsonlStore, header: &TranscriptHeader, prompt: &str) {
    store.create(header).await.unwrap();
    let record = prompt_record(header.timestamp + 1, prompt);
    store.append(&header.id, 1, &record).await.unwrap();
    store.close(&header.id);
}

async fn ids(store: &JsonlStore, query: &TranscriptQuery) -> Vec<String> {
    let listed = store.list(query).await.unwrap();
    listed.transcripts.into_iter().map(|listed| listed.id).collect()
}

fn in_cwd(cwd: &str) -> TranscriptQuery {
    TranscriptQuery {
        cwd: Some(cwd.into()),
        ..TranscriptQuery::default()
    }
}

fn ids_of(headers: Vec<TranscriptHeader>) -> Vec<String> {
    headers.into_iter().map(|header| header.id).collect()
}

#[tokio::test]
async fn headers_name_the_sessions_a_query_asks_for_the_most_recently_started_first() {
    let dir = tempfile::tempdir().unwrap();
    let store = JsonlStore::in_directory(dir.path());
    for (id, started) in [("b", 1), ("a", 1), ("c", 2)] {
        seed(&store, &header_of(id, "/w", started), id).await;
    }
    seed(&store, &header_of("elsewhere", "/x", 3), "x").await;

    assert_eq!(ids_of(store.headers(&in_cwd("/w")).await.unwrap()), ["c", "a", "b"]);
    let first = TranscriptQuery {
        limit: Some(1),
        ..in_cwd("/w")
    };
    assert_eq!(ids_of(store.headers(&first).await.unwrap()), ["c"]);
    assert_eq!(
        ids_of(store.headers(&TranscriptQuery::default()).await.unwrap()),
        ["elsewhere", "c", "a", "b"]
    );
    std::fs::remove_file(store.path_of("c").await.unwrap().unwrap()).unwrap();
    assert_eq!(ids_of(store.headers(&in_cwd("/w")).await.unwrap()), ["a", "b"]);
}

#[tokio::test]
async fn headers_read_no_records_and_leave_out_what_cannot_be_opened() {
    let dir = tempfile::tempdir().unwrap();
    let store = JsonlStore::in_directory(dir.path());
    seed(&store, &header_of("a", "/w", 1), "q").await;
    let path = store.path_of("a").await.unwrap().unwrap();
    let bytes = std::fs::read_to_string(&path).unwrap();
    let (header, last) = bytes.split_once('\n').unwrap();
    std::fs::write(&path, format!("{header}\ninvalid interior record\n{last}")).unwrap();
    std::fs::write(path.with_file_name("garbage.jsonl"), "not a header\n").unwrap();
    let older = header
        .replace(&format!("\"version\":{TRANSCRIPT_VERSION}"), "\"version\":1")
        .replace("\"id\":\"a\"", "\"id\":\"older\"");
    std::fs::write(path.with_file_name("older.jsonl"), older + "\n").unwrap();

    let headers = store.headers(&in_cwd("/w")).await.unwrap();

    assert_eq!(
        ids_of(headers),
        ["a"],
        "damage past the header shows when the session is opened"
    );
    let list = store.list(&in_cwd("/w")).await.unwrap();
    assert!(list.transcripts.is_empty());
    assert_eq!(list.unreadable.len(), 3, "{:?}", list.unreadable);
}

#[test]
fn a_file_name_gives_the_start_as_utc_without_colons() {
    let named = |ms| file_name(&header_of("0b7c", "/w", ms));
    assert_eq!(named(1_762_300_000_123).unwrap(), "2025-11-04T23-46-40-123Z_0b7c.jsonl");
    assert!(named(u64::MAX).is_err());
}

#[cfg(unix)]
#[tokio::test]
async fn a_directory_that_cannot_be_read_is_reported_and_keeps_no_other_session_from_its_store() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let store = JsonlStore::in_directory(dir.path());
    seed(&store, &header_of("kept", "/w", 1), "kept").await;
    // 另一个工作目录的目录，本用户无法读取。
    let locked = store.location(Path::new("/locked"));
    std::fs::create_dir_all(&locked).unwrap();
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
    if std::fs::read_dir(&locked).is_ok() {
        // root 能读取所有目录，所以没有什么可演示的。
        eprintln!("skipped: this user reads every directory");
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();
        return;
    }

    let created = store.create(&header_of("new", "/w", 2)).await;
    let opened = store.open("kept").await.map(|_| ());
    let listed = store.list(&TranscriptQuery::default()).await;
    let in_locked = store.list(&in_cwd("/locked")).await;
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();

    assert!(created.is_ok(), "{created:?}");
    assert!(opened.is_ok(), "{opened:?}");
    for listed in [listed.unwrap(), in_locked.unwrap()] {
        assert_eq!(listed.unreadable.len(), 1, "{:?}", listed.unreadable);
        assert_eq!(listed.unreadable[0].location, locked.display().to_string());
    }
}

#[cfg(unix)]
#[tokio::test]
async fn a_session_that_cannot_be_looked_at_is_reported_rather_than_missing() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let store = JsonlStore::in_directory(dir.path());
    let header = header_of("a", "/w", 1);
    seed(&store, &header, "a").await;
    let kept_in = store.location(Path::new("/w"));
    let single = JsonlStore::file(kept_in.join(file_name(&header).unwrap()));
    // 没有执行权限的目录能列出名字，却看不了里面的东西：会话的目录如此，它们所在的目录也如此。
    for closed in [kept_in.as_path(), dir.path()] {
        std::fs::set_permissions(closed, std::fs::Permissions::from_mode(0o600)).unwrap();
        // root 不受权限限制，没有什么可演示的。
        let unrestricted = closed.join(".").exists();
        let all = store.list(&TranscriptQuery::default()).await;
        let one = single.list(&TranscriptQuery::default()).await;
        std::fs::set_permissions(closed, std::fs::Permissions::from_mode(0o700)).unwrap();
        if unrestricted {
            eprintln!("skipped: this user looks into every directory");
            return;
        }
        for listed in [all.unwrap(), one.unwrap()] {
            assert_eq!(listed.unreadable.len(), 1, "{:?}", listed.unreadable);
            assert!(
                listed.unreadable[0].error.contains("Permission denied"),
                "{:?}",
                listed.unreadable
            );
        }
    }
}

#[tokio::test]
async fn a_session_is_kept_in_the_directory_of_its_working_directory() {
    let dir = tempfile::tempdir().unwrap();
    let store = JsonlStore::in_directory(dir.path());
    let header = header_of("0b7c", "/Users/me/work:repo", 1_762_300_000_123);

    seed(&store, &header, "q").await;

    let directory = dir.path().join("--Users-me-work-repo--");
    let path = directory.join("2025-11-04T23-46-40-123Z_0b7c.jsonl");
    assert!(
        path.is_file(),
        "{:?}",
        std::fs::read_dir(dir.path()).unwrap().collect::<Vec<_>>()
    );
    assert_eq!(store.location(Path::new("/Users/me/work:repo")), directory);
    assert_eq!(store.path_of("0b7c").await.unwrap(), Some(path));
    assert_eq!(store.path_of("other").await.unwrap(), None);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&directory).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
    }
}

#[tokio::test]
async fn a_session_is_opened_by_its_id_whatever_its_file_is_called() {
    let dir = tempfile::tempdir().unwrap();
    let directory = dir.path().join("--w--");
    std::fs::create_dir_all(&directory).unwrap();
    let line = |id: &str| {
        format!(r#"{{"type":"session","version":{TRANSCRIPT_VERSION},"id":"{id}","timestamp":1,"cwd":"/w"}}"#)
    };
    std::fs::write(directory.join("renamed.jsonl"), format!("{}\n", line("abc"))).unwrap();
    std::fs::write(directory.join("abd.jsonl"), format!("{}\n", line("abd"))).unwrap();
    std::fs::write(directory.join("broken.jsonl"), "not json\n").unwrap();
    // 每次都用新的存储：在请求会话之前什么都不知道。
    for id in ["abc", "abd"] {
        let store = JsonlStore::in_directory(dir.path());

        let loaded = store.open(id).await.unwrap();

        assert_eq!(loaded.header.id, id);
    }

    let store = JsonlStore::in_directory(dir.path());
    for error in [
        store.open("ab").await.err().unwrap(),
        store.read("ab").await.err().unwrap(),
    ] {
        let expected = format!("no session ab in {}", dir.path().display());
        assert_eq!(error.to_string(), expected);
    }
}

#[tokio::test]
async fn a_listing_asks_by_working_directory_and_label_and_reports_what_it_cannot_read() {
    let dir = tempfile::tempdir().unwrap();
    let store = JsonlStore::in_directory(dir.path());
    let chat = |value: &str| BTreeMap::from([("chat".to_string(), value.to_string())]);
    let first = TranscriptHeader {
        labels: chat("a"),
        ..header_of("first", "/w", 1)
    };
    let second = TranscriptHeader {
        labels: chat("a"),
        ..header_of("second", "/w", 2)
    };
    let other = TranscriptHeader {
        labels: chat("b"),
        ..header_of("other", "/w", 3)
    };
    for header in [&first, &second, &other] {
        seed(&store, header, &header.id).await;
    }
    seed(&store, &header_of("elsewhere", "/x", 4), "elsewhere").await;
    let broken = store.location(Path::new("/w")).join("broken.jsonl");
    std::fs::write(&broken, "not json\n").unwrap();

    assert_eq!(ids(&store, &in_cwd("/w")).await.len(), 3);
    assert_eq!(ids(&store, &in_cwd("/nowhere")).await, [""; 0]);
    assert_eq!(ids(&store, &TranscriptQuery::default()).await.len(), 4);
    let latest_of_chat = TranscriptQuery {
        labels: chat("a"),
        limit: Some(1),
        ..TranscriptQuery::default()
    };
    let listed = store.list(&latest_of_chat).await.unwrap();
    assert_eq!(listed.transcripts.len(), 1);
    let session = &listed.transcripts[0];
    assert_eq!(
        (session.id.as_str(), session.first_prompt.as_deref()),
        ("second", Some("second"))
    );
    assert_eq!(session.labels, chat("a"));
    assert_eq!(listed.unreadable.len(), 1, "{:?}", listed.unreadable);
    assert_eq!(listed.unreadable[0].location, broken.display().to_string());
    assert!(listed.unreadable[0].error.contains("invalid session header"));
}

#[tokio::test]
async fn a_listing_shows_what_a_session_recorded_since_it_was_last_listed() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(JsonlStore::in_directory(dir.path()));
    let header = header_of("grows", "/w", 1);
    let mut session = Transcript::create(store.clone(), header).await.unwrap();
    session.append_message(Message::user("first")).await.unwrap();
    let listed = store.list(&in_cwd("/w")).await.unwrap().transcripts;
    assert_eq!(
        (listed[0].message_count, listed[0].first_prompt.as_deref()),
        (1, Some("first"))
    );
    // 未改动时再列出一次，读出的内容相同。
    assert_eq!(store.list(&in_cwd("/w")).await.unwrap().transcripts, listed);

    session.append_message(Message::user("second")).await.unwrap();

    let again = store.list(&in_cwd("/w")).await.unwrap().transcripts;
    assert_eq!(again[0].message_count, 2);
    assert!(again[0].last_activity_ms >= listed[0].last_activity_ms);
}

#[tokio::test]
async fn sessions_another_store_created_are_found_and_deleted_ones_are_not_listed() {
    let dir = tempfile::tempdir().unwrap();
    let store = JsonlStore::in_directory(dir.path());
    seed(&store, &header_of("mine", "/w", 1), "q").await;
    assert_eq!(ids(&store, &in_cwd("/w")).await, ["mine"]);

    // 在这个存储看来是另一个进程。
    seed(
        &JsonlStore::in_directory(dir.path()),
        &header_of("theirs", "/w", 2),
        "q",
    )
    .await;
    assert_eq!(ids(&store, &in_cwd("/w")).await, ["theirs", "mine"]);
    assert!(store.read("theirs").await.is_ok());

    std::fs::remove_file(store.path_of("mine").await.unwrap().unwrap()).unwrap();
    assert_eq!(ids(&store, &in_cwd("/w")).await, ["theirs"]);
    assert_eq!(store.path_of("mine").await.unwrap(), None);
}

#[tokio::test]
async fn a_store_writes_a_session_from_its_creation_or_opening_until_it_is_closed() {
    let dir = tempfile::tempdir().unwrap();
    let store = JsonlStore::in_directory(dir.path());
    let header = header_of("s", "/w", 1);
    store.create(&header).await.unwrap();
    store.append("s", 1, &prompt_record(2, "first")).await.unwrap();
    store.close("s");

    let error = store.append("s", 2, &prompt_record(3, "late")).await.unwrap_err();
    assert!(error.to_string().contains("not open for writing"), "{error}");
    // 关闭释放了文件的锁，所以这个存储能立即再次打开它。
    let loaded = store.open("s").await.unwrap();
    assert_eq!(loaded.records.len(), 1);
    store.append("s", 2, &prompt_record(3, "second")).await.unwrap();
    let error = format!(
        "{:#}",
        store.append("s", 2, &prompt_record(4, "again")).await.unwrap_err()
    );
    assert!(error.contains("expects record 3"), "{error}");
}

#[tokio::test]
async fn a_session_id_names_one_session_of_the_store() {
    let dir = tempfile::tempdir().unwrap();
    let store = JsonlStore::in_directory(dir.path());
    seed(&store, &header_of("same", "/w", 1), "q").await;

    // 另一个工作目录、另一个时间，所以是另一个文件名。
    let error = store.create(&header_of("same", "/x", 2)).await.err().unwrap();

    assert!(error.to_string().contains("session same exists already"), "{error}");
    assert_eq!(ids(&store, &TranscriptQuery::default()).await, ["same"]);
}

#[tokio::test]
async fn an_id_that_could_name_another_file_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let store = JsonlStore::in_directory(dir.path());
    for id in ["", "../escape", "a/b", "a b", "名"] {
        let error = store.create(&header_of(id, "/w", 1)).await.err().unwrap();

        assert!(
            error.to_string().contains("cannot name a session file"),
            "{id:?}: {error}"
        );
    }
    assert!(
        std::fs::read_dir(dir.path()).unwrap().next().is_none(),
        "nothing was created"
    );
}

#[tokio::test]
async fn one_file_holds_at_most_one_session() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("nested").join("run.jsonl");
    let store = Arc::new(JsonlStore::file(&path));
    assert!(ids(&store, &TranscriptQuery::default()).await.is_empty());
    assert_eq!(store.path_of("any").await.unwrap(), None);
    let header = header();

    seed(&store, &header, "q").await;

    assert_eq!(store.location(Path::new("/anywhere")), path);
    assert_eq!(ids(&store, &TranscriptQuery::default()).await, [header.id.as_str()]);
    assert_eq!(store.path_of(&header.id).await.unwrap(), Some(path.clone()));
    let second = store.create(&super::test_support::header()).await;
    assert!(second.err().unwrap().to_string().contains("cannot create session file"));
    let error = store.open("other").await.err().unwrap();
    assert_eq!(error.to_string(), format!("no session other in {}", path.display()));
    let opened = Transcript::open(store, &header.id).await.unwrap();
    assert_eq!(texts(&opened), ["q"]);
}

#[tokio::test]
async fn a_damaged_file_is_an_error_when_it_is_the_only_candidate() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("run.jsonl");
    std::fs::write(&path, "not json\n").unwrap();
    let store = JsonlStore::file(&path);

    let error = store.open("any").await.err().unwrap();

    assert!(format!("{error:#}").contains("invalid session header"), "{error:#}");
    let listed = store.list(&TranscriptQuery::default()).await.unwrap();
    assert!(listed.transcripts.is_empty());
    assert_eq!(listed.unreadable.len(), 1);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "not json\n");
}

#[tokio::test]
async fn files_of_an_older_or_newer_version_are_refused_and_left_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    for version in [1, TRANSCRIPT_VERSION - 1, TRANSCRIPT_VERSION + 1] {
        let path = dir.path().join(format!("v{version}.jsonl"));
        // 带 model 字段，16 之前的版本就是这样写头部的。
        let header =
            serde_json::json!({"type":"session","version":version,"id":"h","timestamp":1,"cwd":"/","model":"m"});
        let message =
            serde_json::json!({"type":"message","id":"a","parentId":null,"timestamp":2,"message":Message::user("hi")});
        let content = format!("{header}\n{message}\n");
        std::fs::write(&path, &content).unwrap();
        let store = Arc::new(JsonlStore::file(&path));

        assert!(Transcript::open(store.clone(), "h").await.is_err());
        assert!(Transcript::snapshot(store.read("h").await.unwrap()).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), content);
    }
}
