use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use super::*;
use crate::ai::faux::{FauxProvider, FauxStep};
use crate::ai::{AssistantMessage, Deltas, Message, ModelCost, Request, ToolDef};
use crate::compaction::{Summarized, SummarySource};
use crate::events::RunOutcome;
use crate::hooks::{Hook, HookContext, HookResult};
use crate::session::SessionError;
use crate::tools::{ToolContext, ToolOutput};
use crate::transcript::{LoadedTranscript, TranscriptList};

fn cwd() -> &'static Path {
    Path::new(".")
}

/// 用 `steps` 回答的 agent，以及它的存储与 provider。
fn agent(steps: impl IntoIterator<Item = FauxStep>) -> (Agent, Arc<MemoryStore>, Arc<FauxProvider>) {
    let provider = Arc::new(FauxProvider::new(steps));
    let store = Arc::new(MemoryStore::default());
    let agent = Agent::new(AgentConfig {
        store: store.clone(),
        ..AgentConfig::new(provider.clone(), "m")
    })
    .unwrap();
    (agent, store, provider)
}

/// `store` 保存的会话的 ID。
async fn kept(store: &MemoryStore) -> Vec<String> {
    let list = store.list(&TranscriptQuery::default()).await.unwrap();
    list.transcripts.into_iter().map(|listed| listed.id).collect()
}

/// 以创建时给的名字被调用、回答 "ran" 的工具。
struct Named(&'static str);

#[async_trait]
impl Tool for Named {
    fn name(&self) -> &str {
        self.0
    }

    fn definition(&self) -> ToolDef {
        ToolDef {
            name: self.0.to_string(),
            description: "Answers".to_string(),
            parameters: json!({"type": "object"}),
        }
    }

    async fn execute(&self, _args: Value, _ctx: &ToolContext) -> Result<ToolOutput, String> {
        Ok(ToolOutput::ok("ran"))
    }
}

/// 给每个会话一个它自己的工具和一个写明其工作目录的提示词段落，统计它设置过的会话数；
/// 有 `gate` 时在那里等待，有 `fail` 时以 `fail` 失败。
#[derive(Default)]
struct Setup {
    calls: AtomicUsize,
    gate: Option<Arc<Notify>>,
    fail: Option<&'static str>,
}

#[async_trait]
impl SessionSetup for Setup {
    async fn setup(&self, header: &TranscriptHeader) -> Result<SessionParts> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if let Some(gate) = &self.gate {
            gate.notified().await;
        }
        if let Some(reason) = self.fail {
            anyhow::bail!(reason);
        }
        Ok(SessionParts {
            tools: vec![Arc::new(Named("own"))],
            prompt_sections: vec![("place".into(), header.cwd.clone())],
            ..SessionParts::default()
        })
    }
}

/// 带工具 `shared` 与 `setup` 的 agent，以及它的存储与 provider。
fn agent_with(
    setup: Arc<Setup>,
    steps: impl IntoIterator<Item = FauxStep>,
) -> (Agent, Arc<MemoryStore>, Arc<FauxProvider>) {
    let provider = Arc::new(FauxProvider::new(steps));
    let store = Arc::new(MemoryStore::default());
    let agent = Agent::new(AgentConfig {
        tools: vec![Arc::new(Named("shared"))],
        store: store.clone(),
        session_setup: Some(setup),
        ..AgentConfig::new(provider.clone(), "m")
    })
    .unwrap();
    (agent, store, provider)
}

#[tokio::test]
async fn a_created_session_runs_and_is_kept_in_the_store_with_its_labels() {
    let (agent, store, _) = agent([FauxStep::text("done")]);
    let options = SessionOptions {
        labels: [("tenant".to_string(), "a".to_string())].into(),
        ..SessionOptions::new("/work")
    };

    let session = agent.create_session(options).await.unwrap();
    let report = session.send("go").unwrap().wait().await;

    assert_eq!(
        (report.outcome, report.final_text.as_str()),
        (RunOutcome::Completed, "done")
    );
    let list = store.list(&TranscriptQuery::default()).await.unwrap();
    let [stored] = list.transcripts.as_slice() else {
        panic!("one session is kept: {:?}", list.transcripts);
    };
    assert_eq!(
        (stored.id.as_str(), stored.cwd.as_str(), stored.message_count),
        (session.id(), "/work", 2)
    );
    assert_eq!(stored.labels.get("tenant").map(String::as_str), Some("a"));
}

#[tokio::test]
async fn a_relative_working_directory_is_recorded_as_the_absolute_one() {
    let (agent, store, _) = agent([]);

    let session = agent.create_session(SessionOptions::new(".")).await.unwrap();

    // 创建会话时取自进程的当前目录，这样会话无论何时再次打开，都在那里工作。
    let current = std::env::current_dir().unwrap();
    assert_eq!(session.cwd(), current);
    let list = store.list(&TranscriptQuery::default()).await.unwrap();
    assert_eq!(list.transcripts[0].cwd, current.display().to_string());
}

#[tokio::test]
async fn an_open_session_is_found_and_opened_as_the_same_one() {
    let (agent, _, _) = agent([FauxStep::Hang]);
    let session = agent.create_session(SessionOptions::new(cwd())).await.unwrap();

    let found = agent.session(session.id()).unwrap();
    let opened = agent.open_session(session.id()).await.unwrap();

    // 同一个对话：一个句柄上的运行让其他句柄都处于忙碌状态。
    let run = session.send("go").unwrap();
    assert_eq!(found.send("too").err(), Some(SessionError::Busy));
    assert_eq!(opened.send("too").err(), Some(SessionError::Busy));
    drop(run);
    assert!(agent.session("another").is_none());
}

#[tokio::test]
async fn a_closed_session_refuses_its_handles_and_opens_again_from_the_store() {
    let (agent, _, _) = agent([FauxStep::text("one"), FauxStep::text("two")]);
    let session = agent.create_session(SessionOptions::new(cwd())).await.unwrap();
    session.send("first").unwrap().wait().await;
    let id = session.id().to_string();

    assert!(agent.close_session(&id));

    assert_eq!(session.send("again").err(), Some(SessionError::Closed));
    assert_eq!(session.with_transcript(|_| ()).err(), Some(SessionError::Closed));
    assert!(!session.cancel());
    assert!(agent.session(&id).is_none());
    assert!(!agent.close_session(&id), "closed already");
    let reopened = agent.open_session(&id).await.unwrap();
    let report = reopened.send("second").unwrap().wait().await;
    assert_eq!(report.final_text, "two");
    let messages = reopened
        .with_transcript(|transcript| transcript.messages().len())
        .unwrap();
    assert_eq!(messages, 4);
}

/// 把会话记录保存在内存中，但在会话记录再次打开之前，追加从不应答：
/// 这是调用方在一条记录正发往存储时丢弃运行会遇到的情况。再次打开的会话记录照常写入。
#[derive(Default)]
struct Stalling {
    kept: MemoryStore,
    /// 会话记录是否已再次打开；打开之后追加会应答。
    reopened: AtomicBool,
    /// 一条记录交给一次不会应答的追加时得到通知。
    writing: Notify,
}

#[async_trait]
impl TranscriptStore for Stalling {
    async fn create(&self, header: &TranscriptHeader) -> Result<()> {
        self.kept.create(header).await
    }

    async fn open(&self, id: &str) -> Result<LoadedTranscript> {
        self.reopened.store(true, Ordering::SeqCst);
        self.kept.open(id).await
    }

    async fn append(&self, id: &str, seq: u64, json: &str) -> Result<()> {
        if !self.reopened.load(Ordering::SeqCst) {
            self.writing.notify_one();
            std::future::pending::<()>().await;
        }
        self.kept.append(id, seq, json).await
    }

    fn close(&self, id: &str) {
        self.kept.close(id);
    }

    async fn read(&self, id: &str) -> Result<LoadedTranscript> {
        self.kept.read(id).await
    }

    async fn list(&self, query: &TranscriptQuery) -> Result<TranscriptList> {
        self.kept.list(query).await
    }
}

#[tokio::test]
async fn a_run_dropped_while_a_record_is_written_closes_the_session_which_opens_again() {
    let store = Arc::new(Stalling::default());
    let agent = Agent::new(AgentConfig {
        store: store.clone(),
        ..AgentConfig::new(Arc::new(FauxProvider::new([FauxStep::text("answer")])), "m")
    })
    .unwrap();
    let session = agent.create_session(SessionOptions::new(cwd())).await.unwrap();
    let id = session.id().to_string();
    let mut run = session.send("first").unwrap();
    let writing = store.writing.notified();
    tokio::pin!(writing);
    loop {
        tokio::select! {
            () = &mut writing => break,
            event = run.next() => assert!(event.is_some(), "the run ended before it recorded anything"),
        }
    }

    // 从这里起，存储是否收到了这条记录是未知的。
    drop(run);

    assert_eq!(session.send("again").err(), Some(SessionError::Closed));
    assert!(agent.session(&id).is_none());
    let reopened = agent.open_session(&id).await.unwrap();
    let report = reopened.send("again").unwrap().wait().await;
    assert_eq!(report.outcome, RunOutcome::Completed, "{report:?}");
    assert_eq!(report.final_text, "answer");
}

#[tokio::test]
async fn creating_a_session_clears_the_places_of_no_use() {
    let (agent, _, _) = agent([]);
    assert!(agent.open_session("missing").await.is_err());
    let closed = agent.create_session(SessionOptions::new(cwd())).await.unwrap();
    // 不经过 agent，像记录无法再写入的会话那样自行关闭。
    assert!(closed.close());

    let session = agent.create_session(SessionOptions::new(cwd())).await.unwrap();

    let places: Vec<String> = lock(&agent.shared.sessions).keys().cloned().collect();
    assert_eq!(places, [session.id()]);
}

#[tokio::test]
async fn closing_a_session_cancels_its_run_and_frees_it_once_the_run_ended() {
    let (agent, _, _) = agent([FauxStep::Hang]);
    let session = agent.create_session(SessionOptions::new(cwd())).await.unwrap();
    let id = session.id().to_string();
    let run = session.send("go").unwrap();

    assert!(agent.close_session(&id));
    let report = run.wait().await;

    assert_eq!(report.outcome, RunOutcome::Cancelled);
    assert_eq!(session.send("again").err(), Some(SessionError::Closed));
    // 存储重新有了它唯一的写入者。
    agent.open_session(&id).await.unwrap();
}

#[tokio::test]
async fn a_session_runs_with_the_parts_its_setup_makes() {
    let setup = Arc::new(Setup::default());
    let (agent, _, provider) = agent_with(setup.clone(), [FauxStep::text("done")]);

    let session = agent.create_session(SessionOptions::new("/work")).await.unwrap();
    session.send("go").unwrap().wait().await;

    assert_eq!(session.tool_names(), ["shared", "own"]);
    let request = &provider.requests()[0];
    let declared: Vec<&str> = request.tools.iter().map(|tool| tool.name.as_str()).collect();
    assert_eq!(declared, ["shared", "own"]);
    let Some(Message::System(system)) = request.messages.first() else {
        panic!("the request starts with the system prompt: {:?}", request.messages);
    };
    let sections: Vec<(&str, Option<&str>)> = system
        .sections
        .iter()
        .map(|section| (section.name.as_str(), section.content.as_deref()))
        .collect();
    assert_eq!(sections, [("place", Some("/work"))]);
    assert_eq!(setup.calls.load(Ordering::SeqCst), 1);
}

/// 记住它见过其输入的会话。
struct Remember(Arc<Mutex<Vec<String>>>);

#[async_trait]
impl Hook for Remember {
    async fn on_input(&self, text: String, ctx: &HookContext) -> HookResult<String> {
        lock(&self.0).push(ctx.run.session_id.clone());
        Ok(text)
    }
}

#[tokio::test]
async fn the_hooks_of_the_agent_serve_every_session() {
    let provider = Arc::new(FauxProvider::new([FauxStep::text("one"), FauxStep::text("two")]));
    let seen = Arc::new(Mutex::new(Vec::new()));
    let mut config = AgentConfig::new(provider, "m");
    config.hooks.push("remember", Arc::new(Remember(seen.clone())));
    let agent = Agent::new(config).unwrap();

    let mut sessions = Vec::new();
    for _ in 0..2 {
        let session = agent.create_session(SessionOptions::new(cwd())).await.unwrap();
        session.send("go").unwrap().wait().await;
        sessions.push(session.id().to_string());
    }

    assert_eq!(*lock(&seen), sessions);
}

#[tokio::test]
async fn a_setup_that_fails_leaves_no_session_in_the_store() {
    let setup = Arc::new(Setup {
        fail: Some("no container"),
        ..Setup::default()
    });
    let (agent, store, _) = agent_with(setup, []);

    let error = agent.create_session(SessionOptions::new(cwd())).await.err().unwrap();

    assert_eq!(format!("{error:#}"), "cannot set up the session: no container");
    assert!(kept(&store).await.is_empty());
}

#[tokio::test]
async fn opening_one_session_twice_at_once_gives_the_same_session() {
    let gate = Arc::new(Notify::new());
    let setup = Arc::new(Setup {
        gate: Some(gate.clone()),
        ..Setup::default()
    });
    let (agent, store, _) = agent_with(setup.clone(), [FauxStep::Hang]);
    let header = TranscriptHeader::new(cwd());
    store.create(&header).await.unwrap();
    store.close(&header.id);

    let release = async {
        // 两个调用都已开始，那一次设置才继续。
        tokio::task::yield_now().await;
        gate.notify_one();
    };
    let (first, second, ()) = tokio::join!(agent.open_session(&header.id), agent.open_session(&header.id), release);

    let (first, second) = (first.unwrap(), second.unwrap());
    assert_eq!(setup.calls.load(Ordering::SeqCst), 1);
    let run = first.send("go").unwrap();
    assert_eq!(second.send("too").err(), Some(SessionError::Busy));
    drop(run);
}

#[tokio::test]
async fn an_opening_that_fails_leaves_the_session_to_be_opened_later() {
    let (agent, store, _) = agent([]);
    let header = TranscriptHeader::new(cwd());

    let error = agent.open_session(&header.id).await.err().unwrap();

    assert!(format!("{error:#}").contains("no session"), "{error:#}");
    assert!(agent.session(&header.id).is_none());
    store.create(&header).await.unwrap();
    store.close(&header.id);
    agent.open_session(&header.id).await.unwrap();
}

/// 名为 `name` 的 provider。
struct Called(&'static str);

#[async_trait]
impl Provider for Called {
    fn name(&self) -> &str {
        self.0
    }

    async fn answer(&self, _request: Request, _deltas: &mut Deltas, _cancel: CancellationToken) -> AssistantMessage {
        unreachable!("no session asks it")
    }
}

/// 名字是空白的摘要器。
struct Nameless;

#[async_trait]
impl Summarizer for Nameless {
    fn name(&self) -> &str {
        " "
    }

    async fn summarize(&self, _source: &SummarySource<'_>) -> Result<Summarized, String> {
        unreachable!("no agent has this summarizer")
    }
}

/// 使用模型 `m`、费用预算为 `budget` 的 agent。
fn budgeted(budget: f64) -> AgentConfig {
    AgentConfig {
        limits: RunLimits {
            cost_budget: Some(budget),
            ..RunLimits::default()
        },
        ..AgentConfig::new(Arc::new(FauxProvider::new([])), "m")
    }
}

/// 使用模型 `m` 的 agent，已知该模型的 `meta`。
fn knowing(meta: ModelMeta) -> AgentConfig {
    AgentConfig {
        models: [("m".to_string(), meta)].into(),
        ..AgentConfig::new(Arc::new(FauxProvider::new([])), "m")
    }
}

/// 使用模型 `m`、价格为 `cost` 的 agent。
fn priced(cost: ModelCost) -> AgentConfig {
    knowing(ModelMeta {
        cost: Some(cost),
        ..ModelMeta::default()
    })
}

/// 使用模型 `m`、但没有会话能以之运行的 agent：除了模型名与 provider 名两条规则，每条规则一个，
/// 各自带着它拒绝时报错中的词。
fn unusable() -> Vec<(AgentConfig, &'static str)> {
    let config = || AgentConfig::new(Arc::new(FauxProvider::new([])), "m");
    let free = ModelCost::default();
    vec![
        (
            AgentConfig {
                tools: vec![Arc::new(Named("echo")), Arc::new(Named("echo"))],
                ..config()
            },
            "more than one tool is named \"echo\"",
        ),
        (
            AgentConfig {
                compaction: compaction::Config {
                    keep_recent_bytes: 0,
                    ..compaction::Config::default()
                },
                ..config()
            },
            "keep_recent_bytes must be greater than zero",
        ),
        (
            AgentConfig {
                summarizer: Some(Arc::new(Nameless)),
                ..config()
            },
            "the summarizer has no name",
        ),
        (budgeted(f64::NAN), "the cost budget must be"),
        (budgeted(f64::INFINITY), "the cost budget must be"),
        (budgeted(-1.0), "the cost budget must be"),
        (
            priced(ModelCost {
                input: f64::NAN,
                ..free
            }),
            "model \"m\": prices",
        ),
        (priced(ModelCost { output: -1.0, ..free }), "model \"m\": prices"),
        (
            priced(ModelCost {
                cache_read: f64::INFINITY,
                ..free
            }),
            "model \"m\": prices",
        ),
        (
            priced(ModelCost {
                cache_write: -0.5,
                ..free
            }),
            "model \"m\": prices",
        ),
        (
            knowing(ModelMeta {
                context_window: Some(0),
                ..ModelMeta::default()
            }),
            "model \"m\": the context window must be greater than zero",
        ),
        (
            AgentConfig {
                approval_mode: ApprovalMode::Wait(Duration::ZERO),
                ..config()
            },
            "the wait for an approval must be longer than zero",
        ),
        (
            AgentConfig {
                max_tokens: Some(0),
                ..config()
            },
            "max_tokens must be greater than zero",
        ),
    ]
}

#[test]
fn an_agent_no_session_could_run_with_is_refused() {
    let mut wrong = Vec::new();
    for (config, expected) in unusable() {
        match Agent::new(config) {
            Err(error) if error.to_string().contains(expected) => {}
            Err(error) => wrong.push(format!("refused with {error:?} instead of {expected:?}")),
            Ok(_) => wrong.push(format!("accepted what {expected:?} refuses")),
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
    let provider = Arc::new(FauxProvider::new([]));
    for blank in ["", " \t"] {
        let error = Agent::new(AgentConfig::new(provider.clone(), blank)).err().unwrap();
        assert_eq!(error.downcast_ref(), Some(&SessionError::InvalidModel), "{blank:?}");
        let error = Agent::new(AgentConfig::new(Arc::new(Called(blank)), "m")).err();
        assert_eq!(
            error.as_ref().and_then(|error| error.downcast_ref()),
            Some(&SessionError::InvalidProvider),
            "{blank:?}"
        );
    }
    // 零和其他值一样是预算，也是价格。
    assert!(Agent::new(budgeted(0.0)).is_ok());
    assert!(Agent::new(priced(ModelCost::default())).is_ok());
}
