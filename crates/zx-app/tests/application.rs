//! 宿主不经命令行，直接经 `Application` 得到 agent：配置的检查、会话的创建与续接、启动提示；
//! 它加的工具、钩子、策略与凭据和自带的同等对待，provider 与执行环境按登记的名字选用；
//! 以及跳过审批，与要求隔离命令的 `approveAll`。

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde_json::{Value, json};
use zx_ai::faux::{FauxProvider, FauxStep};
use zx_ai::{Provider, ToolCall};
use zx_app::builtin::executor::{Executor, LocalExecutor};
use zx_app::config::{Config, ContainerSettings, Credentials, McpServerSettings};
use zx_app::{
    Application, Approver, Asking, ExecutorFactory, ExecutorSession, NoModel, Overrides, ProviderFactory,
    ProviderInput, SessionPlace, SessionTools,
};
use zx_core::compaction::{Summarized, Summarizer, SummarySource};
use zx_core::events::EventKind;
use zx_core::hooks::{Hook, HookContext, HookResult};
use zx_core::policy::{PolicyDecision, ToolPolicy};
use zx_core::tools::{Tool, ToolContext, ToolOutput};
use zx_core::transcript::{TranscriptHeader, TranscriptName, TranscriptQuery};
use zx_core::{RunContext, SessionOptions};
use zx_testing::EchoTool;
use zx_testing::fake_mcp::{self, Era, FakeMcp};
use zx_testing::mock_server::{Captured, MockServer, Reply};
use zx_testing::program::{agent_text, write_agent_file};
use zx_util::sync::lock;

/// 配置中某个密钥文件的值，工具结果不能显示它。
const SECRET: &str = "s3cret-value-of-the-host";

/// 这些测试中的宿主构建的 agent：用于无人值守运行的内置 agent，或用户的同名文件。
const AGENT: &str = "unattended";

fn configured() -> Config {
    let mut config = Config {
        model: Some("configured-model".into()),
        ..Config::default()
    };
    config
        .provider
        .options
        .insert("baseUrl".into(), "http://127.0.0.1:1/v1".into());
    config.provider.api_key = Some("sk-configured".into());
    config
        .credentials
        .variables
        .push("ZX_APPLICATION_TEST_UNUSED_KEY".into());
    config
}

/// `home` 中用户对内置 agent `unattended` 的同名文件，front matter 中有 `front`，并有自己的说明。
fn agent_in(home: &Path, front: &str) {
    let front = format!("extends = \"unattended\"\n{front}\n[context]\ndiscover = false");
    write_agent_file(home, "unattended", &agent_text(&front, "Explicit host role.\n"));
}

/// `config`，其主目录为 `home`。
fn in_home(home: &Path, config: Config) -> Config {
    Config {
        home: Some(home.to_path_buf()),
        ..config
    }
}

fn role_in(home: &Path) {
    agent_in(home, "tools = []");
}

/// 一个宿主：其 agent 的文件中有 `front`，向 `server` 发请求，会话在 `dir` 中工作，`dir`
/// 中还有主目录与一个密钥文件。
async fn host(dir: &Path, front: &str, server: &MockServer) -> Application {
    host_asking(dir, front, server, Asking::AsConfigured).await
}

/// [`host`]，在 agent 的权限之上叠加 `asking`。
async fn host_asking(dir: &Path, front: &str, server: &MockServer, asking: Asking) -> Application {
    host_configured(dir, front, asking_model(dir, server), asking).await
}

/// 向 `server` 发请求的宿主的配置，密钥文件在 `dir` 中。
fn asking_model(dir: &Path, server: &MockServer) -> Config {
    let secret = dir.join("secret.txt");
    std::fs::write(&secret, SECRET).unwrap();
    let mut config = configured();
    config
        .provider
        .options
        .insert("baseUrl".into(), server.base_url.clone().into());
    config.secret_files.push(secret);
    config
}

/// 配置为 `config` 的宿主：其 agent 的文件中有 `front`，位于 `dir` 中的主目录里，会话在 `dir`
/// 中工作，在 agent 的权限之上叠加 `asking`。
async fn host_configured(dir: &Path, front: &str, config: Config, asking: Asking) -> Application {
    let home = dir.join("home");
    agent_in(&home, front);
    let overrides = Overrides {
        cwd: Some(dir.to_path_buf()),
        asking,
        ..Overrides::default()
    };
    Application::connect(in_home(&home, config), overrides).await.unwrap()
}

/// 一个模型：以文本 `found it` 调用 `tool` 一次，然后回答。
async fn calling(tool: &str) -> MockServer {
    MockServer::start(vec![
        Reply::tool_call("c1", tool, &json!({"text": "found it"})),
        Reply::text("done"),
    ])
    .await
}

/// 在存放于内存的会话中向 `app` 的 agent 提问一次，没有人审批。
async fn ask(app: &Application) {
    let configured = app
        .build(AGENT, app.model(), &SessionPlace::memory(), Approver::Nobody)
        .unwrap();
    let session = configured.create(None).await.unwrap();
    session.send("go").unwrap().wait().await;
}

/// 随 `request` 提供的工具的名字。
fn offered(request: &Captured) -> Vec<String> {
    let tools = request.body["tools"].as_array().into_iter().flatten();
    tools
        .map(|tool| tool["function"]["name"].as_str().unwrap().to_string())
        .collect()
}

/// `request` 中第一个工具结果的内容。
fn first_result(request: &Captured) -> String {
    request.tool_result_texts().remove(0)
}

/// 把密钥放进每个工具结果，就像粗心的钩子可能做的那样。
struct Leaky;

#[async_trait]
impl Hook for Leaky {
    async fn after_tool(&self, _call: &ToolCall, mut output: ToolOutput, _ctx: &HookContext) -> HookResult<ToolOutput> {
        output.content = format!("{} and {SECRET}", output.content);
        Ok(output)
    }
}

/// 对 `probe` 的每次调用作出这个决定。
struct OnProbe(PolicyDecision);

#[async_trait]
impl ToolPolicy for OnProbe {
    async fn check(&self, call: &ToolCall, _ctx: &RunContext) -> PolicyDecision {
        if call.name == "probe" {
            self.0.clone()
        } else {
            PolicyDecision::Allow
        }
    }
}

/// 没有名字的摘要器，内核会拒绝它。
struct Nameless;

#[async_trait]
impl Summarizer for Nameless {
    fn name(&self) -> &str {
        ""
    }

    async fn summarize(&self, _source: &SummarySource<'_>) -> Result<Summarized, String> {
        Err("never asked".into())
    }
}

#[tokio::test]
async fn an_explicit_host_builds_and_reopens_sessions_without_the_command_line() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let work = dir.path().join("work");
    std::fs::create_dir(&work).unwrap();
    role_in(&home);
    let app = Application::connect(
        in_home(&home, configured()),
        Overrides {
            model: Some("host-model".into()),
            cwd: Some(work.clone()),
            ..Overrides::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(app.model(), "host-model");
    assert!(app.notices().is_empty());
    let place = SessionPlace::directory(&dir.path().join("sessions"));
    let configured = app.build(AGENT, app.model(), &place, Approver::Nobody).unwrap();
    assert_eq!(configured.name, "unattended");
    let session = configured.create(None).await.unwrap();
    let id = session.id().to_string();
    session
        .set_name(TranscriptName::new("host session").unwrap())
        .await
        .unwrap();
    let headers = configured
        .agent
        .session_headers(&TranscriptQuery::default())
        .await
        .unwrap();
    assert_eq!(
        headers.iter().map(|header| header.id.as_str()).collect::<Vec<_>>(),
        [id.as_str()]
    );
    assert!(configured.agent.close_session(&id));
    assert!(session.is_closed());
    let reopened = configured.open(&id).await.unwrap();
    assert_eq!(reopened.model().unwrap(), "host-model");
    reopened
        .with_transcript(|transcript| {
            assert_eq!(
                transcript.header().cwd,
                work.canonicalize().unwrap().display().to_string()
            );
            assert_eq!(transcript.name().unwrap().as_str(), "host session");
        })
        .unwrap();
}

#[tokio::test]
async fn a_notice_about_a_short_secret_names_its_file_but_not_its_value() {
    let dir = tempfile::tempdir().unwrap();
    let secret = dir.path().join("secret.txt");
    std::fs::write(&secret, "Q7z").unwrap();
    let mut config = configured();
    config.secret_files.push(secret.clone());
    let app = Application::connect(config, Overrides::default()).await.unwrap();
    assert_eq!(app.notices().len(), 1);
    assert!(app.notices()[0].contains(&secret.display().to_string()));
    assert!(!app.notices()[0].contains("Q7z"));
}

#[tokio::test]
async fn container_settings_that_the_execution_does_not_use_are_noticed() {
    let image = || ContainerSettings {
        image: Some("debian:bookworm-slim".into()),
        ..ContainerSettings::default()
    };
    for (execution, notice) in [
        (
            "local",
            Some(
                "[container] the [container] settings of config.toml are not used: execution is \"local\", and commands run on this machine; execution = \"container\" runs them in a container",
            ),
        ),
        (
            "noting",
            Some(
                "[container] the [container] settings of config.toml are not used: execution is \"noting\"; execution = \"container\" runs commands in a container",
            ),
        ),
        ("container", None),
    ] {
        let config = Config {
            container: image(),
            ..executing(execution)
        };
        let app = Application::connect(config, Overrides::default()).await.unwrap();
        let notices: Vec<&str> = app.notices().iter().map(String::as_str).collect();
        assert_eq!(notices, notice.into_iter().collect::<Vec<_>>(), "{execution}");
    }
    // 没有这张表就没什么可说的。
    let app = Application::connect(executing("local"), Overrides::default())
        .await
        .unwrap();
    assert!(app.notices().is_empty(), "{:?}", app.notices());
}

#[tokio::test]
async fn a_secret_file_that_cannot_be_used_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = configured();
    config.secret_files.push(dir.path().join("secret.txt"));
    let error = Application::connect(config, Overrides::default()).await.err().unwrap();
    let error = format!("{error:#}");
    assert!(
        error.starts_with("secretFiles in config.toml or ZX_SECRET_FILES: cannot use secret file"),
        "{error}"
    );
}

#[tokio::test]
async fn invalid_model_and_budget_are_rejected_before_any_session_is_created() {
    let mut config = in_home(Path::new("/home/me/.zx-agent"), configured());
    config.model = None;
    let error = Application::connect(config, Overrides::default()).await.err().unwrap();
    assert_eq!(
        error
            .downcast_ref::<NoModel>()
            .map(|no_model| no_model.config_file.as_str()),
        Some("/home/me/.zx-agent/config.toml")
    );
    let app = Application::connect(
        configured(),
        Overrides {
            cost_budget: Some(1.0),
            ..Overrides::default()
        },
    )
    .await
    .unwrap();
    let error = app
        .build(AGENT, app.model(), &SessionPlace::memory(), Approver::Nobody)
        .err()
        .unwrap();
    assert!(format!("{error:#}").contains("a cost budget needs the prices"));
}

#[tokio::test]
async fn a_host_that_gives_a_negative_or_unbounded_cost_budget_gets_an_error() {
    for amount in [-1.0, f64::NAN, f64::INFINITY] {
        let overrides = Overrides {
            cost_budget: Some(amount),
            ..Overrides::default()
        };
        let refused = Application::connect(configured(), overrides).await;
        let error = match refused {
            Ok(_) => panic!("the cost budget {amount} was accepted"),
            Err(error) => format!("{error:#}"),
        };
        assert!(
            error.contains("a cost budget must be zero (none) or a positive amount"),
            "{amount}: {error}"
        );
    }
}

#[tokio::test]
async fn an_explicit_configuration_is_checked_as_a_file_would_be() {
    let config = Config {
        approval_timeout: std::time::Duration::ZERO,
        ..configured()
    };
    let refused = Application::connect(config, Overrides::default()).await;
    let error = match refused {
        Ok(_) => panic!("an approval that times out at once was accepted"),
        Err(error) => format!("{error:#}"),
    };
    assert!(
        error.contains("approvalTimeoutSecs must be greater than zero"),
        "{error}"
    );
}

#[tokio::test]
async fn a_tool_the_host_adds_is_offered_only_where_the_agent_enables_it() {
    let dir = tempfile::tempdir().unwrap();
    let server = calling("probe").await;
    let app = host(dir.path(), "tools = [\"probe\"]", &server)
        .await
        .add_tool(Arc::new(EchoTool::new("probe")));
    ask(&app).await;
    let requests = server.requests();
    assert_eq!(offered(&requests[0]), ["probe"]);
    assert_eq!(first_result(&requests[1]), "found it");

    let elsewhere = tempfile::tempdir().unwrap();
    let server = MockServer::start(vec![Reply::text("done")]).await;
    let app = host(elsewhere.path(), "tools = []", &server)
        .await
        .add_tool(Arc::new(EchoTool::new("probe")));
    ask(&app).await;
    assert!(offered(&server.requests()[0]).is_empty());
}

#[tokio::test]
async fn the_agents_permissions_ask_about_a_tool_the_host_adds() {
    let dir = tempfile::tempdir().unwrap();
    let server = calling("probe").await;
    let probe = Arc::new(EchoTool::new("probe"));
    let front = "tools = [\"probe\"]\n[permissions]\nask = [\"probe\"]";
    let app = host(dir.path(), front, &server).await.add_tool(probe.clone());
    ask(&app).await;
    // 要询问，但没有人回答。
    let result = first_result(&server.requests()[1]);
    assert!(result.starts_with("Not executed: approval denied"), "{result}");
    assert_eq!(probe.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn what_a_hook_of_the_host_adds_to_a_tool_result_is_still_redacted() {
    let dir = tempfile::tempdir().unwrap();
    let server = calling("probe").await;
    let app = host(dir.path(), "tools = [\"probe\"]", &server)
        .await
        .add_tool(Arc::new(EchoTool::new("probe")))
        .add_hook("leaky", Arc::new(Leaky));
    ask(&app).await;
    assert_eq!(first_result(&server.requests()[1]), "found it and [REDACTED]");
}

#[tokio::test]
async fn the_token_of_an_mcp_server_a_host_configures_is_redacted_from_tool_output() {
    const TOKEN: &str = "t0ken-of-the-mcp-server";
    let dir = tempfile::tempdir().unwrap();
    let mcp = FakeMcp::start(Era::Modern, vec![fake_mcp::tool("query", "Query the metrics.")]).await;
    // 服务器以调用的参数作答，所以模型会读回 token。
    let server = MockServer::start(vec![
        Reply::tool_call("c1", "prom__query", &json!({"q": TOKEN})),
        Reply::text("done"),
    ])
    .await;
    let mut config = asking_model(dir.path(), &server);
    config.mcp.push(McpServerSettings {
        name: "prom".into(),
        url: mcp.url.clone(),
        token: Some(TOKEN.into()),
        headers: BTreeMap::new(),
        tools: vec!["query".into()],
        trust_read_only: false,
        timeout_secs: None,
    });
    let front = "tools = []\n[permissions]\nallow = [\"prom__query\"]";
    let app = host_configured(dir.path(), front, config, Asking::AsConfigured).await;
    ask(&app).await;
    let sent = mcp.requests("tools/call")[0].authorization.clone();
    assert_eq!(sent, Some(format!("Bearer {TOKEN}")));
    let result = first_result(&server.requests()[1]);
    assert!(result.contains("[REDACTED]") && !result.contains(TOKEN), "{result}");
}

#[tokio::test]
async fn a_policy_of_the_host_refuses_a_call_the_agent_allows() {
    let dir = tempfile::tempdir().unwrap();
    let server = calling("probe").await;
    let probe = Arc::new(EchoTool::new("probe"));
    let refuses = OnProbe(PolicyDecision::Deny("the host keeps probe off".into()));
    let app = host(dir.path(), "tools = [\"probe\"]", &server)
        .await
        .add_tool(probe.clone())
        .add_policy("probe_off", Arc::new(refuses));
    ask(&app).await;
    let result = first_result(&server.requests()[1]);
    assert!(result.contains("the host keeps probe off"), "{result}");
    assert_eq!(probe.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn the_host_says_why_a_call_is_asked_about_when_the_agent_asks_too() {
    let dir = tempfile::tempdir().unwrap();
    let server = calling("probe").await;
    let front = "tools = [\"probe\"]\n[permissions]\nask = [\"probe\"]";
    let asks = OnProbe(PolicyDecision::Ask("probe touches production".into()));
    let app = host(dir.path(), front, &server)
        .await
        .add_tool(Arc::new(EchoTool::new("probe")))
        .add_policy("production", Arc::new(asks));
    let configured = app
        .build(AGENT, app.model(), &SessionPlace::memory(), Approver::Nobody)
        .unwrap();
    let session = configured.create(None).await.unwrap();
    let mut run = session.send("go").unwrap();
    let mut reasons = Vec::new();
    while let Some(event) = run.next().await {
        if let EventKind::ApprovalRequested(request) = event.event {
            reasons.push(request.reason);
        }
    }
    assert_eq!(reasons, ["probe touches production"]);
}

#[tokio::test]
async fn skipping_approvals_runs_the_calls_that_would_ask_but_not_those_the_agent_denies() {
    let asked = "tools = [\"probe\"]\n[permissions]\nask = [\"probe\"]";
    let denied = "tools = [\"probe\"]\n[permissions]\ndeny = [\"probe\"]";
    for (front, runs) in [(asked, true), (denied, false)] {
        let dir = tempfile::tempdir().unwrap();
        let server = calling("probe").await;
        let app = host_asking(dir.path(), front, &server, Asking::Never)
            .await
            .add_tool(Arc::new(EchoTool::new("probe")));
        assert!(
            app.notices()[0].starts_with("[danger] approvals are skipped"),
            "{:?}",
            app.notices()
        );
        ask(&app).await;
        let result = first_result(&server.requests()[1]);
        assert_eq!(!result.starts_with("Not executed"), runs, "{front}: {result}");
        if !runs {
            assert!(result.contains("tool denied by the agent"), "{result}");
        }
    }
}

/// `probe`，回答它的会话是为谁开的。
struct SaysWho(String);

#[async_trait]
impl Tool for SaysWho {
    fn name(&self) -> &str {
        "probe"
    }

    fn description(&self) -> String {
        "Whom the session is for.".into()
    }

    fn parameters(&self) -> Value {
        json!({"type": "object"})
    }

    async fn execute(&self, _args: Value, _ctx: &ToolContext) -> Result<ToolOutput, String> {
        Ok(ToolOutput::ok(self.0.clone()))
    }
}

/// 给每个带标签 `who` 的会话一个以该标签作答的 `probe`。
struct Whom;

impl SessionTools for Whom {
    fn names(&self) -> Vec<String> {
        vec!["probe".into()]
    }

    fn tools(&self, header: &TranscriptHeader) -> Vec<Arc<dyn Tool>> {
        let who = header.labels.get("who").into_iter();
        who.map(|who| Arc::new(SaysWho(who.clone())) as Arc<dyn Tool>).collect()
    }
}

/// 在为 `who` 开的、存放于内存的会话中向 `app` 的 agent 提问一次，没有人审批。
async fn ask_for(app: &Application, who: &str, cwd: &Path) {
    let configured = app
        .build(AGENT, app.model(), &SessionPlace::memory(), Approver::Nobody)
        .unwrap();
    let options = SessionOptions {
        labels: BTreeMap::from([("who".to_string(), who.to_string())]),
        ..SessionOptions::new(cwd)
    };
    let session = configured.agent.create_session(options).await.unwrap();
    session.send("go").unwrap().wait().await;
}

#[tokio::test]
async fn a_tool_the_host_gives_each_session_is_offered_whatever_the_agent_enables() {
    let dir = tempfile::tempdir().unwrap();
    let server = calling("probe").await;
    let app = host(dir.path(), "tools = []", &server)
        .await
        .add_session_tools(Arc::new(Whom));
    ask_for(&app, "ops", dir.path()).await;
    let requests = server.requests();
    assert_eq!(offered(&requests[0]), ["probe"]);
    // 它为自己的会话而做，所以知道会话是为谁开的。
    assert_eq!(first_result(&requests[1]), "ops");
}

#[tokio::test]
async fn permissions_may_deny_a_tool_of_each_session_and_tools_may_not_enable_it() {
    let dir = tempfile::tempdir().unwrap();
    let server = calling("probe").await;
    let denied = "tools = []\n[permissions]\ndeny = [\"probe\"]";
    let app = host(dir.path(), denied, &server)
        .await
        .add_session_tools(Arc::new(Whom));
    ask_for(&app, "ops", dir.path()).await;
    let result = first_result(&server.requests()[1]);
    assert!(result.contains("tool denied by the agent"), "{result}");

    let listed = tempfile::tempdir().unwrap();
    let app = host(listed.path(), "tools = [\"probe\"]", &server)
        .await
        .add_session_tools(Arc::new(Whom));
    let error = app
        .build(AGENT, app.model(), &SessionPlace::memory(), Approver::Nobody)
        .err()
        .unwrap();
    assert!(
        format!("{error:#}").contains("the host offers \"probe\" in every session"),
        "{error:#}"
    );
}

#[tokio::test]
async fn the_prompt_names_a_tool_of_each_session_that_the_permissions_ask_about() {
    let dir = tempfile::tempdir().unwrap();
    let server = calling("probe").await;
    let asked = "tools = []\n[permissions]\nask = [\"probe\"]";
    let app = host(dir.path(), asked, &server).await.add_session_tools(Arc::new(Whom));
    ask_for(&app, "ops", dir.path()).await;
    let requests = server.requests();
    // 要询问，但没有人回答：调用被拒绝，与提示词所说的一致。
    let result = first_result(&requests[1]);
    assert!(result.starts_with("Not executed: approval denied"), "{result}");
    let prompt = requests[0].system_text();
    assert!(
        prompt.contains("so calls of these tools are denied: probe."),
        "{prompt}"
    );
}

/// 说自己有工具 `only_here`，却没有给试开的会话：重名要到真正的会话才会被内核发现。
struct OfOneSession;

impl SessionTools for OfOneSession {
    fn names(&self) -> Vec<String> {
        vec!["only_here".into()]
    }

    fn tools(&self, _header: &TranscriptHeader) -> Vec<Arc<dyn Tool>> {
        Vec::new()
    }
}

/// 给应用提供宿主的部件。
type Adding = fn(Application) -> Application;

#[tokio::test]
async fn a_part_of_the_host_named_like_another_fails_the_build() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    agent_in(&home, "tools = [\"probe\"]");
    let cases: [(Adding, &str); 9] = [
        (
            |app| app.add_tool(Arc::new(EchoTool::new("bash"))),
            "the host's tool \"bash\" has the name of a built-in tool",
        ),
        (
            |app| app.add_hook("redact_secrets", Arc::new(Leaky)),
            "the host's hook \"redact_secrets\" has a name",
        ),
        (
            |app| app.add_policy("command_policy", Arc::new(OnProbe(PolicyDecision::Allow))),
            "the host's policy \"command_policy\" has a name",
        ),
        (
            |app| {
                app.add_tool(Arc::new(EchoTool::new("probe")))
                    .add_tool(Arc::new(EchoTool::new("probe")))
            },
            "the host's tool \"probe\" has a name that a tool of an MCP server or another",
        ),
        (
            |app| {
                app.add_session_tools(Arc::new(OfOneSession))
                    .add_session_tools(Arc::new(OfOneSession))
            },
            "the host's tool \"only_here\" has a name that a tool of an MCP server or another",
        ),
        (
            |app| app.add_prompt_section("environment", "Elsewhere."),
            "the host's prompt section \"environment\" has a name",
        ),
        (
            |app| app.add_prompt_section("model", "Another model."),
            "the host's prompt section \"model\" has a name",
        ),
        (
            |app| app.add_prompt_section("preamble", "Other instructions."),
            "the host's prompt section \"preamble\" has a name",
        ),
        (
            |app| {
                app.add_prompt_section("notes", "One.")
                    .add_prompt_section("notes", "Two.")
            },
            "the host's prompt section \"notes\" has a name",
        ),
    ];
    for (add, expected) in cases {
        let app = Application::connect(in_home(&home, configured()), Overrides::default())
            .await
            .unwrap();
        let app = add(app);
        let error = app
            .build(AGENT, app.model(), &SessionPlace::memory(), Approver::Nobody)
            .err()
            .unwrap();
        assert!(format!("{error:#}").contains(expected), "{expected}: {error:#}");
    }
}

#[tokio::test]
async fn a_hook_and_a_policy_of_the_host_may_share_a_name() {
    let app = Application::connect(configured(), Overrides::default())
        .await
        .unwrap()
        .add_hook("audit", Arc::new(Leaky))
        .add_policy("audit", Arc::new(OnProbe(PolicyDecision::Allow)));

    let built = app.build(AGENT, app.model(), &SessionPlace::memory(), Approver::Nobody);

    assert!(built.is_ok(), "{:#}", built.err().unwrap());
}

#[tokio::test]
async fn the_summarizer_a_host_sets_is_the_agents() {
    let app = Application::connect(configured(), Overrides::default())
        .await
        .unwrap()
        .set_summarizer(Arc::new(Nameless));
    let error = app
        .build(AGENT, app.model(), &SessionPlace::memory(), Approver::Nobody)
        .err()
        .unwrap();
    // 内核在创建 agent 时拒绝它：说明 agent 得到的正是这个摘要器。
    assert!(format!("{error:#}").contains("the summarizer has no name"), "{error:#}");
}

#[tokio::test]
async fn an_agent_that_reads_long_results_needs_a_directory_for_them() {
    let build = async |config: Config| {
        let app = Application::connect(config, Overrides::default()).await.unwrap();
        app.build("assistant", app.model(), &SessionPlace::memory(), Approver::Nobody)
    };

    let error = build(configured()).await.err().unwrap();
    let mut elsewhere = configured();
    elsewhere.tool_output.directory = std::env::temp_dir().join("results");
    let built = build(elsewhere).await;

    assert!(
        format!("{error:#}").contains("cannot find the home directory for long tool results"),
        "{error:#}"
    );
    assert!(built.is_ok(), "{:#}", built.err().unwrap());
}

/// 宿主登记的 provider：一个按脚本回答的模型，以其键中的 `answer` 作答。
struct Scripted;

impl ProviderFactory for Scripted {
    fn api_key_env(&self) -> &str {
        "ZX_APPLICATION_TEST_SCRIPTED_KEY"
    }

    fn build(&self, input: ProviderInput<'_>) -> anyhow::Result<Arc<dyn Provider>> {
        let answer = input.options["answer"].as_str().unwrap_or_default();
        Ok(Arc::new(FauxProvider::new(vec![FauxStep::text(answer)])))
    }
}

/// provider 为 `api`、键取自 `text` 的 `configured()`。
fn with_provider(api: &str, text: &str) -> Config {
    let mut config = configured();
    config.provider.api = api.into();
    config.provider.options = toml::from_str(text).unwrap();
    config
}

/// `app` 的 agent 对一个提示词的回答。
async fn answer_of(app: Application) -> String {
    let agent = app
        .build(AGENT, app.model(), &SessionPlace::memory(), Approver::Nobody)
        .unwrap();
    let session = agent.create(None).await.unwrap();
    session.send("hi").unwrap().wait().await.final_text
}

#[tokio::test]
async fn config_toml_names_the_provider_a_host_registers_and_gives_it_its_keys() {
    let config = with_provider("scripted", "answer = 'scripted hello'");
    let app = Application::connect(config, Overrides::default())
        .await
        .unwrap()
        .register_provider("scripted", Arc::new(Scripted));
    assert_eq!(answer_of(app).await, "scripted hello");
}

#[tokio::test]
async fn the_anthropic_provider_is_built_in() {
    let server = MockServer::start(vec![Reply::Sse(vec![
        json!({"type": "message_start", "message": {"id": "m", "model": "configured-model", "usage": {"input_tokens": 3}}}),
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "from claude"}}),
        json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 2}}),
        json!({"type": "message_stop"}),
    ])])
    .await;
    let root = server.base_url.trim_end_matches("/v1");
    let config = with_provider("anthropic", &format!("baseUrl = '{root}'"));
    let app = Application::connect(config, Overrides::default()).await.unwrap();
    assert_eq!(answer_of(app).await, "from claude");
    let request = &server.requests()[0];
    assert_eq!(request.head.lines().next(), Some("post /v1/messages"));
    assert_eq!(request.body["model"], json!("configured-model"));
}

/// 宿主登记的执行环境：与 `local` 一样在本机执行命令，
/// 并记下它为之启动的每个会话及其命令不能看到的变量。它声明隔离时才隔离命令。
#[derive(Default)]
struct Noting {
    isolates: bool,
    started: Mutex<Vec<(String, Vec<String>)>>,
}

#[async_trait]
impl ExecutorFactory for Noting {
    fn isolates(&self) -> bool {
        self.isolates
    }

    async fn start(&self, session: ExecutorSession<'_>) -> anyhow::Result<Arc<dyn Executor>> {
        lock(&self.started).push((session.id.to_string(), session.hidden_env.to_vec()));
        Ok(Arc::new(LocalExecutor {
            hidden_env: session.hidden_env.to_vec(),
        }))
    }
}

/// 命令在以 `name` 登记的执行环境所说的地方执行的 `configured()`。
fn executing(name: &str) -> Config {
    Config {
        execution: name.into(),
        ..configured()
    }
}

#[tokio::test]
async fn config_toml_names_the_executor_a_host_registers_and_it_starts_each_session() {
    let noting = Arc::new(Noting::default());
    let app = Application::connect(executing("noting"), Overrides::default())
        .await
        .unwrap()
        .register_executor("noting", noting.clone());
    let agent = app
        .build(AGENT, app.model(), &SessionPlace::memory(), Approver::Nobody)
        .unwrap();
    let session = agent.create(None).await.unwrap();
    let started = lock(&noting.started).clone();
    assert_eq!(started.len(), 1, "{started:?}");
    let (id, hidden_env) = &started[0];
    assert_eq!(*id, session.id());
    // 不论在哪里执行，它的命令都不能看到 API key。
    assert!(
        hidden_env.contains(&"ZX_APPLICATION_TEST_UNUSED_KEY".to_string()),
        "{hidden_env:?}"
    );
}

/// 取自 `variables` 的凭据，测试不需要它们的值。
fn from_variables(variables: &[&str]) -> Credentials {
    Credentials {
        variables: variables.iter().map(ToString::to_string).collect(),
        values: Vec::new(),
    }
}

#[tokio::test]
async fn the_variables_of_the_credentials_a_host_names_are_hidden_beside_the_api_keys() {
    let noting = Arc::new(Noting::default());
    // 在宿主构建的配置中指名，并添加到应用中。
    let mut config = executing("noting");
    config
        .credentials
        .extend(from_variables(&["ZX_APPLICATION_TEST_MCP_TOKEN"]));
    let app = Application::connect(config, Overrides::default())
        .await
        .unwrap()
        .register_executor("noting", noting.clone())
        .add_credentials(from_variables(&["ZX_APPLICATION_TEST_TOKEN"]))
        .add_credentials(from_variables(&["ZX_APPLICATION_TEST_SECRET"]));
    let agent = app
        .build(AGENT, app.model(), &SessionPlace::memory(), Approver::Nobody)
        .unwrap();
    agent.create(None).await.unwrap();
    let started = lock(&noting.started).clone();
    let hidden_env = &started[0].1;
    for name in [
        "ZX_APPLICATION_TEST_UNUSED_KEY",
        "ZX_APPLICATION_TEST_MCP_TOKEN",
        "ZX_APPLICATION_TEST_TOKEN",
        "ZX_APPLICATION_TEST_SECRET",
    ] {
        assert!(hidden_env.contains(&name.to_string()), "{name}: {hidden_env:?}");
    }
}

#[tokio::test]
async fn the_value_of_a_credential_a_host_adds_is_redacted_from_tool_output() {
    const TOKEN: &str = "t0ken-of-the-hosts-platform";
    let dir = tempfile::tempdir().unwrap();
    // 工具以它的参数作答，所以模型会读回 token。
    let server = MockServer::start(vec![
        Reply::tool_call("c1", "probe", &json!({"text": TOKEN})),
        Reply::text("done"),
    ])
    .await;
    let app = host(dir.path(), "tools = [\"probe\"]", &server)
        .await
        .add_tool(Arc::new(EchoTool::new("probe")))
        .add_credentials(Credentials {
            variables: Vec::new(),
            values: vec![TOKEN.into()],
        });
    ask(&app).await;
    assert_eq!(first_result(&server.requests()[1]), "[REDACTED]");
}

#[tokio::test]
async fn approving_every_call_needs_an_executor_that_isolates_commands() {
    let dir = tempfile::tempdir().unwrap();
    agent_in(dir.path(), "[permissions]\napproveAll = true\nask = []");
    for (name, isolates, built) in [
        ("local", false, false),
        ("plain", false, false),
        ("sandbox", true, true),
    ] {
        let mut app = Application::connect(in_home(dir.path(), executing(name)), Overrides::default())
            .await
            .unwrap();
        if name != "local" {
            app = app.register_executor(
                name,
                Arc::new(Noting {
                    isolates,
                    ..Noting::default()
                }),
            );
        }
        let result = app.build(AGENT, app.model(), &SessionPlace::memory(), Approver::Nobody);
        match result {
            Ok(_) => assert!(built, "{name}"),
            Err(error) => {
                assert!(!built, "{name}: {error:#}");
                assert!(
                    format!("{error:#}").contains("permissions.approveAll needs execution = \"container\""),
                    "{name}: {error:#}"
                );
            }
        }
    }
}

#[tokio::test]
async fn a_name_no_factory_is_registered_under_or_two_are_fails_the_build() {
    let cases: [(Config, Adding, &str); 4] = [
        (
            with_provider("nowhere", ""),
            |app| app,
            "provider.api: no provider is registered under the name \"nowhere\"; use one of openai, anthropic",
        ),
        (
            executing("kubernetes"),
            |app| app,
            "execution: no executor is registered under the name \"kubernetes\"; use one of local, container",
        ),
        (
            configured(),
            |app| app.register_provider("openai", Arc::new(Scripted)),
            "more than one provider is registered under the name \"openai\"",
        ),
        (
            configured(),
            |app| app.register_executor("container", Arc::new(Noting::default())),
            "more than one executor is registered under the name \"container\"",
        ),
    ];
    for (config, register, expected) in cases {
        let app = Application::connect(config, Overrides::default()).await.unwrap();
        let app = register(app);
        let error = app
            .build(AGENT, app.model(), &SessionPlace::memory(), Approver::Nobody)
            .err()
            .unwrap();
        assert!(format!("{error:#}").contains(expected), "{error:#}");
    }
}
