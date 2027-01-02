//! 常驻任务：到点时在它的对话里提问，停机时错过的合起来补一次，暂停的不做。

use super::*;

/// 线程 m1 里每小时一次的检查，从 1970 年起没有做过。
const OVERDUE: &str = r#"{"id":"abc","conversation":{"platform":"fake","at":{"chat":"C1","thread":"m1"}},"title":"Hourly check","prompt":"check the cluster","timetable":{"cron":"0 * * * *","timeZone":"UTC"},"paused":false,"afterMs":0}"#;
/// 它第一次到点：1970-01-01 01:00，以毫秒数表示。
const FIRST_DUE: &str = "3600000";

fn event(name: &str) -> EventKey {
    EventKey {
        platform: PLATFORM.into(),
        chat: ChatId(CHAT.into()),
        event: name.into(),
    }
}

/// 早先的进程留下常驻任务 `record` 的服务器，接下来按 `steps` 回答。
async fn left_with(record: &str, steps: Vec<FauxStep>) -> Setup {
    let backlog = Arc::new(MemoryBacklog::default());
    backlog.keep(&event("routine:abc"), record).await.unwrap();
    let mut setup = answering(steps);
    setup.config.routines = Some(Arc::new(Routines::new(backlog.clone())));
    setup.backlog = backlog;
    setup
}

#[tokio::test]
async fn what_was_missed_while_the_service_was_down_is_made_up_for_once() {
    let mut h = start(left_with(OVERDUE, vec![FauxStep::text("pod api-1 restarted")]).await);

    h.announced(&thread("m1"), "pod api-1 restarted").await;

    let asked = h.requests().remove(0).remove(0);
    let said = "user:routine:abc: Hourly check (due 1970-01-01 01:00 UTC, begun late at ";
    assert!(asked.starts_with(said), "{asked}");
    assert!(asked.contains("\ncheck the cluster\n"), "{asked}");
    assert_eq!(
        h.event().await,
        ServerEvent::Triggered {
            key: key("m1"),
            source: "routine:abc".into()
        }
    );
    let backlog = h.backlog.clone();
    let (sent, _) = h.stop_and_take().await;
    assert_eq!(sent, []);
    // 它自己一直留在那里，从这一次之后算起：下次启动不再补。
    let (kept, record) = backlog.pending().await.unwrap().remove(0).unwrap();
    assert_eq!(kept.event, "routine:abc");
    assert!(!record.contains(r#""afterMs":0"#), "{record}");
    assert_eq!(pending(&backlog).await.len(), 1);
}

#[tokio::test]
async fn a_time_begun_before_the_crash_is_not_begun_again() {
    let setup = left_with(OVERDUE, vec![FauxStep::text("never asked")]).await;
    // 已经开始，却没来得及记下：触发自己认得出来。
    let begun = event(&format!("trigger:routine:abc:{FIRST_DUE}"));
    setup.backlog.complete(&begun).await.unwrap();

    let mut h = start(setup);

    h.say_directly("d1", "hi").await;
    h.answered(&direct(), "never asked").await;
    assert_eq!(h.requests(), [["user:hi"]]);
    h.stop().await.unwrap();
}

#[tokio::test]
async fn a_paused_routine_is_not_done() {
    let paused = OVERDUE.replace(r#""paused":false"#, r#""paused":true"#);
    let h = start(left_with(&paused, vec![FauxStep::text("never asked")]).await);
    let requests = Arc::clone(&h.sessions);
    let backlog = h.backlog.clone();
    let (sent, events) = h.stop_and_take().await;
    assert_eq!((sent, events), (vec![], vec![]));
    assert!(requests.provider.requests().is_empty());
    assert_eq!(pending(&backlog).await, ["routine:abc"]);
}

#[tokio::test]
async fn a_server_that_runs_no_routines_reports_them_and_leaves_them() {
    let mut setup = left_with(OVERDUE, Vec::new()).await;
    setup.config.routines = None;
    let mut h = start(setup);
    assert_eq!(
        h.event().await,
        ServerEvent::Failed {
            key: Some(key("m1")),
            error: "routine abc stays in the backlog: this server runs no routines".into(),
        }
    );
    let backlog = h.backlog.clone();
    h.stop().await.unwrap();
    assert_eq!(pending(&backlog).await, ["routine:abc"]);
}
