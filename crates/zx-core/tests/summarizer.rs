//! 宿主自己的摘要器：由它代替内核向模型发请求来生成摘要，而内核仍然决定何时摘要、记录开始与结果、
//! 检查摘要并限制等待时间。

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use tokio::sync::Notify;
use zx_ai::faux::{FauxProvider, FauxStep};
use zx_ai::{Message, Usage, UserMessage};
use zx_core::agent::RunLimits;
use zx_core::compaction::{Config, DEFAULT_MAX_SUMMARY_TOKENS, Outcome, Summarized, Summarizer, SummarySource};
use zx_core::events::RunOutcome;
use zx_core::transcript::{CompactionSummary, EntryKind, SummarizedBy, SummaryFact, Transcript};
use zx_testing::{Collect, Driven, RunnerSetup, config, refusal, seeded_session};

/// 编排好的摘要器对一次调用的回答。
type Answer = dyn Fn(&SummarySource<'_>) -> Result<Summarized, String> + Send + Sync;

/// 按编排作答并记住被问了什么的摘要器。
struct Scripted {
    name: &'static str,
    answer: Box<Answer>,
    /// 永远等待而不回答。
    hangs: bool,
    /// 每次调用收到的记录的条目 ID，以及给它的 token 预算。
    asked: Mutex<Vec<(Vec<String>, u32)>>,
    /// 调用开始时收到通知。
    began: Notify,
}

impl Scripted {
    fn answering(answer: impl Fn(&SummarySource<'_>) -> Result<Summarized, String> + Send + Sync + 'static) -> Self {
        Self {
            name: "notes",
            answer: Box::new(answer),
            hangs: false,
            asked: Mutex::new(Vec::new()),
            began: Notify::new(),
        }
    }

    /// 一个从不回答的摘要器。
    fn hanging() -> Self {
        Self {
            hangs: true,
            ..Self::answering(citing_first)
        }
    }
}

#[async_trait]
impl Summarizer for Scripted {
    fn name(&self) -> &str {
        self.name
    }

    async fn summarize(&self, source: &SummarySource<'_>) -> Result<Summarized, String> {
        let ids = source.records.iter().map(|record| record.entry_id.clone()).collect();
        self.asked.lock().unwrap().push((ids, source.max_summary_tokens));
        self.began.notify_one();
        if self.hangs {
            std::future::pending::<()>().await;
        }
        (self.answer)(source)
    }
}

/// 只有一个事实、引用 `id` 的摘要，用了 7 个输入 token 与 3 个输出 token。
fn citing(id: &str) -> Summarized {
    Summarized {
        summary: CompactionSummary {
            facts: vec![SummaryFact {
                text: "Old observation".into(),
                source_entry_ids: vec![id.into()],
            }],
            inferences: Vec::new(),
            plans: vec!["Continue".into()],
        },
        usage: Usage {
            input: 7,
            output: 3,
            total_tokens: 10,
            ..Usage::default()
        },
    }
}

/// 引用收到的第一条记录的摘要。
fn citing_first(source: &SummarySource<'_>) -> Result<Summarized, String> {
    Ok(citing(&source.records[0].entry_id))
}

fn budget() -> Config {
    Config {
        keep_recent_bytes: 1,
        timeout: Duration::from_secs(5),
        ..Config::default()
    }
}

/// 一个有一条值得摘要的旧记录的会话：摘要由 `summarizer` 按 `compaction` 的预算生成，模型以 `steps`
/// 作答。返回会话、其运行的事件、模型，以及旧记录的 ID。
async fn summarized_by(
    summarizer: Arc<Scripted>,
    compaction: Config,
    steps: Vec<FauxStep>,
) -> (Driven, Arc<Collect>, Arc<FauxProvider>, String) {
    let (seed, old) = seeded_session().await;
    let provider = Arc::new(FauxProvider::new(steps));
    let mut config = config(provider.clone(), vec![]);
    config.summarizer = Some(summarizer);
    let (session, events) = RunnerSetup {
        session: seed.into(),
        limits: RunLimits {
            max_model_requests: Some(2),
            ..RunLimits::default()
        },
        compaction,
        ..RunnerSetup::new(config)
    }
    .build()
    .await;
    (session, events, provider, old)
}

/// 会话各次摘要的开始记录说由谁生成摘要，以及会话记录了多少个请求。
fn recorded(transcript: &Transcript) -> (Vec<SummarizedBy>, usize) {
    let mut starts = Vec::new();
    let mut requests = 0;
    for entry in transcript.entries() {
        match &entry.kind {
            EntryKind::CompactionStarted(started) => starts.push(started.by.clone()),
            EntryKind::RequestStarted(_) => requests += 1,
            _ => {}
        }
    }
    (starts, requests)
}

#[tokio::test]
async fn a_summarizer_makes_the_summary_and_the_model_is_not_asked() {
    let summarizer = Arc::new(Scripted::answering(citing_first));
    let steps = vec![FauxStep::text("finished")];
    let (session, events, provider, old) = summarized_by(summarizer.clone(), budget(), steps).await;

    let compact = session.compact().await.unwrap();

    assert_eq!(compact.outcome, Outcome::Completed, "{compact:?}");
    assert_eq!((compact.requests, compact.usage.total_tokens), (1, 10));
    assert!(compact.output_bytes < compact.input_bytes);
    assert_eq!(events.kinds(), ["compaction_start", "compaction_end"]);
    assert!(provider.requests().is_empty(), "the model is not asked for the summary");
    assert_eq!(
        *summarizer.asked.lock().unwrap(),
        [(vec![old], DEFAULT_MAX_SUMMARY_TOKENS)]
    );
    // 开始记录指明了摘要器，会话里没有摘要的请求。
    let (starts, requests) = session.with_transcript(recorded).unwrap();
    assert_eq!(starts, [SummarizedBy::Summarizer("notes".into())]);
    assert_eq!(requests, 0);
    // 之后模型看到的是摘要，而不是被摘要的内容。
    let report = session.prompt("continue now").await.unwrap();
    assert_eq!(report.final_text, "finished");
    let seen = &provider.requests()[0].messages;
    assert!(seen.iter().any(
        |message| matches!(message, Message::User(UserMessage { content, .. }) if content.contains("<context_summary>"))
    ));
    assert!(!seen.iter().any(
        |message| matches!(message, Message::User(UserMessage { content, .. }) if content.contains("observed observed"))
    ));
}

#[tokio::test]
async fn an_automatic_summary_by_a_summarizer_counts_as_a_request_and_its_usage_as_the_runs() {
    let summarizer = Arc::new(Scripted::answering(citing_first));
    let compaction = Config {
        trigger_tokens: Some(256),
        ..budget()
    };
    let steps = vec![FauxStep::text("answer")];
    let (session, events, provider, _) = summarized_by(summarizer, compaction, steps).await;

    let report = session.prompt("continue").await.unwrap();

    assert_eq!(report.outcome, RunOutcome::Completed, "{report:?}");
    // 摘要与任务请求：达到两个的上限，但没有超过。
    assert_eq!(report.model_requests, 2);
    assert_eq!(report.usage.total_tokens, 10 + 15);
    assert_eq!(provider.requests().len(), 1);
    let kinds = events.kinds();
    let start = kinds.iter().position(|kind| *kind == "compaction_start").unwrap();
    assert_eq!(kinds[start..start + 2], ["compaction_start", "compaction_end"]);
}

#[tokio::test]
async fn a_summarizer_that_fails_fails_the_compaction_and_the_session_records_why() {
    let summarizer = Arc::new(Scripted::answering(|_| Err("no capacity".into())));
    let (session, events, _, _) = summarized_by(summarizer, budget(), Vec::new()).await;
    let before = session.with_transcript(Transcript::messages).unwrap();

    let compact = session.compact().await.unwrap();

    assert_eq!(compact.outcome, Outcome::Failed);
    assert_eq!(compact.error.as_deref(), Some("summarizer notes failed: no capacity"));
    assert_eq!((compact.requests, compact.output_bytes), (1, compact.input_bytes));
    assert_eq!(events.kinds(), ["compaction_start", "compaction_failed"]);
    let (failure, messages) = session
        .with_transcript(|transcript| {
            let failure = transcript.entries().iter().find_map(|entry| match &entry.kind {
                EntryKind::CompactionFailed(failed) => Some(failed.error.clone()),
                _ => None,
            });
            (failure, transcript.messages())
        })
        .unwrap();
    assert_eq!(failure.as_deref(), Some("summarizer notes failed: no capacity"));
    assert_eq!(messages, before, "the context is as it was");
}

#[tokio::test]
async fn a_summary_that_cites_a_record_the_compaction_did_not_read_is_refused() {
    let summarizer = Arc::new(Scripted::answering(|_| Ok(citing("invented"))));
    let (session, _, _, _) = summarized_by(summarizer, budget(), Vec::new()).await;

    let compact = session.compact().await.unwrap();

    assert_eq!(compact.outcome, Outcome::Failed);
    let error = compact.error.unwrap();
    assert!(error.contains("\"invented\" is not in the source messages"), "{error}");
    // 即便如此，摘要器的花费仍然计入。
    assert_eq!(compact.usage.total_tokens, 10);
}

#[tokio::test]
async fn a_summarizer_that_does_not_answer_is_given_up_after_the_compaction_timeout() {
    let compaction = Config {
        timeout: Duration::from_millis(20),
        ..budget()
    };
    let (session, _, _, _) = summarized_by(Arc::new(Scripted::hanging()), compaction, Vec::new()).await;

    let compact = session.compact().await.unwrap();

    assert_eq!(compact.outcome, Outcome::Failed);
    assert_eq!(compact.error.as_deref(), Some("summarizer notes timed out after 20ms"));
}

#[tokio::test]
async fn cancelling_the_run_stops_waiting_for_the_summarizer() {
    let summarizer = Arc::new(Scripted::hanging());
    let (session, _, _, _) = summarized_by(summarizer.clone(), budget(), Vec::new()).await;

    let cancel_once_asked = async {
        summarizer.began.notified().await;
        session.cancel();
    };
    let (compact, ()) = tokio::join!(session.compact(), cancel_once_asked);

    let compact = compact.unwrap();
    assert_eq!(compact.outcome, Outcome::Cancelled);
    assert_eq!(compact.error.as_deref(), Some("compaction cancelled"));
}

#[tokio::test]
async fn a_summarizer_that_panics_fails_the_compaction_and_not_the_process() {
    let summarizer = Arc::new(Scripted::answering(|_| panic!("summarizer bug")));
    let (session, _, _, _) = summarized_by(summarizer, budget(), Vec::new()).await;

    let compact = session.compact().await.unwrap();

    assert_eq!(compact.outcome, Outcome::Failed);
    assert_eq!(compact.error.as_deref(), Some("summarizer notes panicked"));
}

#[test]
fn a_summarizer_without_a_name_refuses_the_agent() {
    let mut config = config(Arc::new(FauxProvider::new(Vec::new())), vec![]);
    config.summarizer = Some(Arc::new(Scripted {
        name: " ",
        ..Scripted::answering(citing_first)
    }));

    assert_eq!(refusal(config), "the summarizer has no name");
}
