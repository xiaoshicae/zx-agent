//! 程序 `zx-im`：读取 im.toml，连接其中配置的平台，回答它们的消息，每个对话一个会话，
//! 直到收到信号或某个平台失败而结束。服务端本身是 [`Server`]；agent 与命令行的一样来自 `zx-app`。
//! [`Program`] 是加上宿主所添内容的程序：内置平台之外的平台，以及宿主自己的应用部件。
//!
//! - `args`：命令行
//! - `config_file`：im.toml
//! - `log`：stdout 上的操作日志
//! - `reload`：收到 SIGHUP 时重读 im.toml 的名单（仅 Unix）
//! - `scheduler`：im.toml 的定时任务，各自向服务端请求开始它的对话
//! - `session_tools`：每个对话的会话自己的工具：把文件发到对话中，以及 @ 其他 agent
//! - `stores`：会话与程序的各存储放在哪里，一个目录或 Postgres
//! - `worktrees`：im.toml 的 `[worktrees]`，每个对话自己的 git worktree

mod args;
mod config_file;
mod log;
#[cfg(unix)]
mod reload;
mod scheduler;
mod session_tools;
mod stores;
mod worktrees;

use std::collections::HashMap;
use std::path::Path;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use clap::Parser;
use tokio_util::sync::CancellationToken;
use zx_ai::Proxy;
use zx_app::config::{Builtin, Config, Credentials};
use zx_app::otel::{Telemetry, TraceHook};
use zx_app::shutdown::spawn_signal_handler;
use zx_app::{Application, Approvals, ConfiguredAgent, NoModel, Overrides, SessionPlace, otel};
use zx_core::Agent;
use zx_util::registry::Registry;
use zx_util::stdio::eprint_line;

pub(crate) use self::args::Args;
use self::config_file::{ConfigFile, OwnChat, ServerSections, read_file, server_config};
use self::log::{Log, failure_log};
use self::session_tools::ConversationTools;
use self::stores::{LeadLost, Stores, Turn};
use crate::platform::{PlatformFactory, PlatformInput};
use crate::{Access, ChatConfig, DailyLimit, ImChannel, ImError, Server, ServerConfig, Trigger, Triggers, platform};

/// 退出码，让监管进程不必解析输出就能做出反应：服务按要求结束、服务中某个平台失败，或配置、
/// 凭据被拒绝。
const EXIT_COMPLETED: u8 = 0;
const EXIT_ERROR: u8 = 1;
const EXIT_USAGE: u8 = 2;
/// 环境没有指定服务名时追踪用的 `service.name`：程序的名字。
const SERVICE_NAME: &str = "zx-im";
/// 所有没有自己的 agent 的聊天里，对话所用的 agent。
const SERVER_AGENT: Builtin = Builtin::Assistant;

/// 告诉模型它在服务端运行的对话中看不到的情况的提示词段落：一条消息是谁说的，
/// 以及它写的所有内容中只有回答会发出，工具调用前的文字不会。agent 的指令不提任何宿主，所以由构建
/// agent 的宿主加上这一段。
const CONVERSATION_SECTION: &str = "conversation";
const CONVERSATION: &str = "You talk with people through a chat platform. In a group several people write, \
     and each message starts with its sender's name. Only your final answer to a message is posted there, not the \
     text you write before a tool call nor a tool's output, so the final answer must be complete on its own.";

/// 宿主交给程序的应用的内容（[`Program::customize`]）。
type Customization = Box<dyn FnOnce(Application) -> Application + Send>;

/// 宿主自己的、不经消息开始对话的来源（[`Program::on_triggers`]）。
type TriggerSource = Box<dyn FnOnce(Triggers) + Send>;

/// 不经消息开始对话的来源：im.toml 的定时任务（每个触发带着它的间隔），以及宿主的来源。
struct Unprompted {
    schedules: Vec<(Duration, Trigger)>,
    sources: Vec<TriggerSource>,
}

/// 加上宿主所添内容的程序 `zx-im`：Slack 与飞书之外的平台、构建 agent 所用应用里宿主自己的部件，
/// 以及宿主自己的、不经消息开始对话的来源。宿主自己的程序在它的 `main` 里运行它，就像 `zx-im` 经
/// [`main`](crate::main) 运行一样。
pub struct Program {
    platforms: Registry<dyn PlatformFactory>,
    customizations: Vec<Customization>,
    trigger_sources: Vec<TriggerSource>,
}

impl Default for Program {
    fn default() -> Self {
        Self::new()
    }
}

impl Program {
    /// 带内置平台的程序：Slack，以及构建中包含时的飞书。
    pub fn new() -> Self {
        Self {
            platforms: platform::built_in(),
            customizations: Vec::new(),
            trigger_sources: Vec::new(),
        }
    }

    /// 服务开始时把服务端的 [`Triggers`] 交给 `source`：宿主自己的来源经它请求不经消息开始的对话，
    /// 作为 im.toml 定时任务之外的补充，例如宿主的某个端点每收到一条告警就开一个。
    /// 每次调用多加一个。
    pub fn on_triggers(mut self, source: impl FnOnce(Triggers) + Send + 'static) -> Self {
        self.trigger_sources.push(Box::new(source));
        self
    }

    /// 以 `name` 登记 `factory`，`name` 是配置它的 im.toml 段；它的通道就用这个名字。
    /// 名字已被另一个平台使用时启动失败。
    pub fn register_platform(mut self, name: &str, factory: Arc<dyn PlatformFactory>) -> Self {
        self.platforms.register(name, factory);
        self
    }

    /// 让 `customize` 用 [`Application`] 的那些方法，给构建每个对话的 agent
    /// 所用的应用加上宿主自己的部件：工具、钩子、策略与提示词段落、凭据，以及 config.toml
    /// 按名字选用的 provider 与执行环境。程序自己的部件排在它们之后：
    /// 平台的凭据（加在宿主的凭据旁边）、属于程序的追踪导出，以及说明回答如何送达人的提示词段落。
    /// 每次调用多加一个，按顺序应用。
    pub fn customize(mut self, customize: impl FnOnce(Application) -> Application + Send + 'static) -> Self {
        self.customizations.push(Box::new(customize));
        self
    }

    /// 以进程启动时的命令行运行，返回退出码。服务开始前发现的配置问题写到 stderr，
    /// 并以用法错误的退出码结束。
    pub async fn run(self) -> ExitCode {
        match run(Args::parse(), self).await {
            Ok(code) => ExitCode::from(code),
            Err(error) => {
                eprint_line(&format!("zx-im: {error:#}"));
                ExitCode::from(EXIT_USAGE)
            }
        }
    }
}

/// 服务到收到 SIGINT 或 SIGTERM，或某个平台失败为止，返回退出码。`Err`
/// 表示服务开始前发现的配置问题。
///
/// 环境指定了 OTLP 端点时导出追踪（[`otel`]）；没能全部导出时在服务结束后于 stderr 上说明原因，
/// 从不改变退出码。
async fn run(args: Args, program: Program) -> Result<u8> {
    let Program {
        platforms: registered,
        customizations,
        trigger_sources,
    } = program;
    let (path, overrides) = args.into_parts();
    let file = read_file(&path)?;
    let config = Config::from_environment()?;
    let (channels, credentials) = build_channels(&file, &registered, &path, &config.proxy)?;
    let ServerSections {
        served_chats,
        approvers,
        chats,
        peers,
        daily,
        schedules,
        sessions,
    } = file.server_sections()?;
    let unprompted = Unprompted {
        schedules,
        sources: trigger_sources,
    };
    let (code, exported) = otel::with_telemetry(
        SERVICE_NAME,
        &config.proxy.clone(),
        async move |telemetry: Option<&Telemetry>| -> Result<u8> {
            if telemetry.is_some() {
                eprint_line(otel::EXPORT_NOTICE);
            }
            let Stores {
                place,
                statuses,
                backlog,
                usage_store,
                shown,
                turn,
            } = stores::open(&sessions).await?;
            // 整个进程只做一次：每个对话的会话共用这些连接。
            let app = assemble(
                connect(config, overrides).await?,
                customizations,
                credentials,
                telemetry.map(Telemetry::hook),
                ConversationTools::new(&channels, peers.clone()),
            );
            let app = worktrees::explain(file.worktrees.as_ref(), app)?;
            priced_for_daily_cost(&app, daily, &chats)?;
            let worktrees = worktrees::open(file.worktrees.as_ref(), &app, &place).await?;
            // 一个对话的会话是存放处中带着它的标签的那些。聊天自己的设置在这里构建进服务端，
            // 另外按文件给出的原样保留一份，供把重读的文件与它比较的任务使用。
            let (agent, built_chats) = conversations_agents(&app, &place, chats.clone()).await?;
            let config = ServerConfig {
                cwd: agent.new_session_cwd(None)?,
                worktrees,
                statuses: Some(statuses),
                backlog,
                usage_store,
                chats: built_chats,
                peers,
                daily,
                ..server_config(&file.limits, file.replies, Access::new(served_chats, approvers))
            };
            let files = Files {
                im_toml: &path,
                own_chats: chats,
                stores_shown: &shown,
            };
            let serving = Serving {
                channels,
                unprompted,
                turn,
            };
            serve(config, &agent, serving, files).await
        },
    )
    .await?;
    if let Err(error) = exported {
        eprint_line(&format!("[otel] {error:#}"));
    }
    code
}

/// 进程共用的部分，以环境的配置 `config` 只连接一次，启动提示写到 stderr。没有模型时，
/// 错误说明程序给出模型的几种方式。zx-agent 的子命令以同样的方式连接：zx-app 既不打印，
/// 也不提程序的选项，两个程序也不共用代码。
async fn connect(config: Config, overrides: Overrides) -> Result<Application> {
    let app = Application::connect(config, overrides).await.map_err(with_model_hint)?;
    for notice in app.notices() {
        eprint_line(notice);
    }
    Ok(app)
}

/// 加上宿主部件（由 `customizations` 按顺序给出）、再加上程序自己部件的 `app`：平台与 im.toml 的
/// `credentials`，与宿主的凭据一样被隐藏和脱敏；`traces` 导出；说明回答如何送达人的提示词段落；
/// 以及每个对话的会话自己的工具 `tools`。
fn assemble(
    app: Application,
    customizations: Vec<Customization>,
    credentials: Credentials,
    traces: Option<TraceHook>,
    tools: ConversationTools,
) -> Application {
    customizations
        .into_iter()
        .fold(app, |app, customize| customize(app))
        .add_credentials(credentials)
        .set_traces(traces)
        .add_prompt_section(CONVERSATION_SECTION, CONVERSATION)
        .add_session_tools(Arc::new(tools))
}

/// `error`；没有给出模型时，改为说明给出模型的方式：`--model` 优先于应用读取的 `ZX_MODEL`，
/// 后者优先于 config.toml。
fn with_model_hint(error: anyhow::Error) -> anyhow::Error {
    match error.downcast_ref::<NoModel>() {
        Some(no_model) => anyhow::anyhow!(
            "no model: pass --model, set ZX_MODEL, or set model in {}",
            no_model.config_file
        ),
        None => error,
    }
}

/// 模型没有价格时，拒绝每日成本上限（所有聊天的或单个聊天的）：没有东西能计入它。每个 agent 都用
/// `app` 的模型来问。
fn priced_for_daily_cost(app: &Application, daily: DailyLimit, chats: &[OwnChat]) -> Result<()> {
    let costs = daily.cost().is_some() || chats.iter().any(|chat| chat.daily.cost().is_some());
    ensure!(
        !costs || app.has_prices(app.model()),
        "dailyCost needs the prices of the model {:?}: add them to [[models]] in config.toml",
        app.model()
    );
    Ok(())
}

/// 所有没有自己的 agent 的聊天里对话所用的 agent，以及 `chats` 自己的设置，各带着它指定的 agent。
/// 每个 agent 都把会话存在 `place`，并且在用它的设置准备好一个会话之后才构建，只构建一次。
async fn conversations_agents(
    app: &Application,
    place: &SessionPlace,
    chats: Vec<OwnChat>,
) -> Result<(ConfiguredAgent, Vec<ChatConfig>)> {
    let server = conversations_agent(app, place, SERVER_AGENT.name()).await?;
    let mut built = HashMap::from([(SERVER_AGENT.name().to_string(), server.agent().clone())]);
    let mut configs = Vec::with_capacity(chats.len());
    for OwnChat {
        platform,
        chat,
        agent,
        approvers,
        daily,
    } in chats
    {
        let agent = match agent {
            Some(name) => {
                let named = named_agent(app, place, &mut built, name).await;
                Some(named.with_context(|| format!("chats \"{platform}:{chat}\""))?)
            }
            None => None,
        };
        configs.push(ChatConfig {
            platform,
            chat,
            agent,
            approvers,
            daily,
        });
    }
    Ok((server, configs))
}

/// `built` 中名为 `name` 的 agent，在某个聊天第一次指定它时构建并保存在那里。
async fn named_agent(
    app: &Application,
    place: &SessionPlace,
    built: &mut HashMap<String, Agent>,
    name: String,
) -> Result<Agent> {
    if let Some(agent) = built.get(&name) {
        return Ok(agent.clone());
    }
    let agent = conversations_agent(app, place, &name).await?.agent().clone();
    built.insert(name, agent.clone());
    Ok(agent)
}

/// 对话所用的 agent `name`，会话存在 `place`，在用它的设置准备好一个会话之后才返回：否则模型、agent
/// 或工具设置写错了，要到第一条消息时才在聊天里暴露出来。那个会话从不存储。
async fn conversations_agent(app: &Application, place: &SessionPlace, name: &str) -> Result<ConfiguredAgent> {
    build_agent(app, name, &SessionPlace::memory())?
        .create(None)
        .await
        .context("cannot prepare a session with these settings")?;
    build_agent(app, name, place)
}

/// 对话所用的 agent `name`，会话与 chat 子命令的一样存在 `place`，审批在对话里进行：
/// 服务端为每个请求发一张卡片，审批人点击后解决该请求。
fn build_agent(app: &Application, name: &str, place: &SessionPlace) -> Result<ConfiguredAgent> {
    let approvals = Approvals::Person;
    app.build(name, app.model(), place, approvals)
}

/// 程序的文件在哪里：im.toml（SIGHUP 时重读），以及各存储，按启动行显示的样子。
struct Files<'a> {
    im_toml: &'a Path,
    /// 启动时 im.toml 的 `[[chats]]` 给各聊天的自己的设置，重启前一直生效：SIGHUP
    /// 读到的文件与它比较。
    own_chats: Vec<OwnChat>,
    stores_shown: &'a str,
}

/// 服务端在配置与 agent 之外要服务的东西：平台的通道、不经消息开始的对话，以及本进程何时可以服务。
struct Serving {
    channels: Vec<Arc<dyn ImChannel>>,
    unprompted: Unprompted,
    turn: Turn,
}

/// 按 `config` 服务，用 `agent` 的会话（存放在 `files` 指定的地方）和 `serving` 给出的内容，
/// 等轮到本进程时开始，直到收到信号、某个平台失败或失去主的身份；退出码说明是哪一种。
/// 等待轮到自己期间也响应信号：SIGINT 与 SIGTERM 结束等待，SIGHUP 重读名单。服务端拒绝 `config`
/// 时返回 `Err`；等待期间断开数据库与主断开数据库一样，是服务开始后的失败。
async fn serve(config: ServerConfig, agent: &ConfiguredAgent, serving: Serving, files: Files<'_>) -> Result<u8> {
    let Serving {
        channels,
        unprompted,
        turn,
    } = serving;
    let names: Vec<String> = channels.iter().map(|channel| channel.platform().to_string()).collect();
    let cancel = CancellationToken::new();
    // 没有监听器时服务照样继续，每次运行仍受它自己的上限约束。
    if let Err(error) = spawn_signal_handler(cancel.clone()) {
        eprint_line(&format!("zx-im: cannot listen for shutdown signals: {error}"));
    }
    // 会话文件是每个对话的记录；操作日志记录审批、触发与失败（Log），导出时追踪记录时间线。
    // 在轮到本进程之前就创建，这样期间的 SIGHUP 也能更新它的名单；
    // 聊天自己的设置在这里对照启动时的名单检查，而不是轮到时才检查。
    #[cfg(unix)]
    let access = config.access.clone();
    let server = Server::new(config, agent.agent().clone(), Arc::new(Log))?;
    #[cfg(unix)]
    let reloading = reload::on_hangup(
        reload::Started {
            path: files.im_toml.to_path_buf(),
            chats: files.own_chats,
        },
        access,
        cancel.clone(),
    );
    let turn = tokio::select! {
        biased;
        () = cancel.cancelled() => None,
        turn = turn => Some(turn),
    };
    let served = match turn {
        Some(Ok(lead_lost)) => {
            eprint_line(&format!(
                "[im] platforms={}; sessions in {}; schedules: {}",
                names.join(","),
                files.stores_shown,
                unprompted.schedules.len()
            ));
            Ok(serve_turn(server, channels, unprompted, &cancel, lead_lost).await)
        }
        // 信号先到了。
        None => Ok(EXIT_COMPLETED),
        Some(Err(error)) => {
            eprint_line(&format!("zx-im: {error}"));
            Ok(EXIT_ERROR)
        }
    };
    #[cfg(unix)]
    if let Some(reloading) = reloading {
        reloading.abort();
    }
    served
}

/// 用 `server` 服务，直到信号取消 `cancel`、某个平台失败，或 `lead_lost`
/// 完成（它像信号一样停止服务端）；退出码说明是哪一种。
async fn serve_turn(
    server: Server,
    channels: Vec<Arc<dyn ImChannel>>,
    unprompted: Unprompted,
    cancel: &CancellationToken,
    mut lead_lost: LeadLost,
) -> u8 {
    for source in unprompted.sources {
        source(server.triggers());
    }
    let scheduling = tokio::spawn(scheduler::run(unprompted.schedules, server.triggers(), cancel.clone()));
    let running = server.run(channels, cancel);
    tokio::pin!(running);
    let (served, lost) = tokio::select! {
        served = &mut running => (served, None),
        why = &mut lead_lost => {
            cancel.cancel();
            ((&mut running).await, Some(why))
        }
    };
    // 服务端已经不在了，平台失败后也是如此，尽管平台失败不取消任何东西。
    scheduling.abort();
    let code = serve_exit_code(served);
    match lost {
        Some(why) => {
            eprint_line(&format!("zx-im: lost the lead: {why}"));
            EXIT_ERROR
        }
        None => code,
    }
}

/// `file` 所配置平台的通道，每个由 `registered` 中以其段名登记的工厂构建，经 `proxy` 连接它的平台；
/// 以及它们与 `file` 的凭据，其变量不能让命令看到。没有配置任何平台、某个名字下没有工厂或登记了两个工厂、
/// 某个通道用的名字与其段名不同时返回错误。
fn build_channels(
    file: &ConfigFile,
    registered: &Registry<dyn PlatformFactory>,
    path: &Path,
    proxy: &Proxy,
) -> Result<(Vec<Arc<dyn ImChannel>>, Credentials)> {
    registered.check_names().map_err(anyhow::Error::msg)?;
    let mut channels = Vec::with_capacity(file.platforms.len());
    let mut credentials = file.credentials.clone();
    for (name, section) in &file.platforms {
        let factory = registered
            .get(name)
            .map_err(|error| anyhow::anyhow!("[{name}]: {error}"))?;
        let built = factory
            .build(PlatformInput {
                section,
                labels: &file.card_labels,
                on_error: failure_log(name),
                proxy,
            })
            .with_context(|| format!("[{name}]"))?;
        let platform = built.channel.platform();
        ensure!(
            platform == name,
            "[{name}]: its channel goes by the platform {platform:?}; a channel goes by the name its platform is registered under"
        );
        channels.push(built.channel);
        credentials.extend(built.credentials);
    }
    ensure!(
        !channels.is_empty(),
        "{}: no IM platform is configured; add the section of one, such as [slack]",
        path.display()
    );
    Ok((channels, credentials))
}

/// 服务如何结束，表示为退出码；失败在 stderr 上报告。
fn serve_exit_code(served: Result<(), ImError>) -> u8 {
    let Err(error) = served else {
        return EXIT_COMPLETED;
    };
    eprint_line(&format!("zx-im: {error}"));
    match error {
        ImError::Config(_) => EXIT_USAGE,
        ImError::Transport(_) => EXIT_ERROR,
    }
}

#[cfg(test)]
mod tests {
    use async_trait::async_trait;

    use self::config_file::SERVER;
    use super::*;
    use crate::platform::BuiltChannel;
    use crate::{Destination, Inlet, MessageRef, Post, Replacement};

    /// 只用其平台名字的通道。
    struct Named(String);

    #[async_trait]
    impl ImChannel for Named {
        fn platform(&self) -> &str {
            &self.0
        }

        async fn run(&self, _inlet: Inlet) -> ImError {
            std::future::pending().await
        }

        async fn send(&self, _to: &Destination, _message: &Post) -> Result<MessageRef, ImError> {
            Err(ImError::Transport("nothing is sent".into()))
        }

        async fn update(&self, _posted: &MessageRef, _replacement: &Replacement) -> Result<(), ImError> {
            Ok(())
        }
    }

    /// 宿主登记的平台：它的通道用 `teams` 或其段的 `goesBy` 作名字，变量 `TEAMS_TOKEN`
    /// 存放它的凭据。
    struct Teams;

    impl PlatformFactory for Teams {
        fn build(&self, input: PlatformInput<'_>) -> anyhow::Result<BuiltChannel> {
            let name = input.section.get("goesBy").and_then(toml::Value::as_str);
            Ok(BuiltChannel {
                channel: Arc::new(Named(name.unwrap_or("teams").into())),
                credentials: Credentials {
                    variables: vec!["TEAMS_TOKEN".into()],
                    values: Vec::new(),
                },
            })
        }
    }

    /// 内置平台与 `teams`。
    fn with_teams() -> Registry<dyn PlatformFactory> {
        Program::new().register_platform("teams", Arc::new(Teams)).platforms
    }

    /// 用 `registry` 处理文件 `text` 的平台时得到的错误。
    fn platform_error(text: &str, registry: &Registry<dyn PlatformFactory>) -> String {
        let file = ConfigFile::parse(text).unwrap();
        format!(
            "{:#}",
            build_channels(&file, registry, Path::new("im.toml"), &Proxy::Direct)
                .err()
                .unwrap()
        )
    }

    #[test]
    fn a_section_configures_the_platform_registered_under_its_name() {
        let file = ConfigFile::parse(&format!("[teams]\n{SERVER}")).unwrap();
        let (channels, credentials) =
            build_channels(&file, &with_teams(), Path::new("im.toml"), &Proxy::Direct).unwrap();
        let names: Vec<&str> = channels.iter().map(|channel| channel.platform()).collect();
        assert_eq!(names, ["teams"]);
        assert_eq!(credentials.variables, ["TEAMS_TOKEN"]);
    }

    #[test]
    fn a_section_of_no_platform_is_refused() {
        assert_eq!(
            platform_error(&format!("[irc]\n{SERVER}"), &with_teams()),
            "[irc]: no IM platform is registered under the name \"irc\"; use one of slack, feishu, teams"
        );
    }

    #[test]
    fn a_channel_named_otherwise_than_its_section_is_refused() {
        let error = platform_error(&format!("[teams]\ngoesBy = \"msteams\"\n{SERVER}"), &with_teams());
        assert!(
            error.starts_with("[teams]: its channel goes by the platform \"msteams\""),
            "{error}"
        );
    }

    #[test]
    fn a_name_registered_twice_is_refused() {
        let twice = Program::new().register_platform("slack", Arc::new(Teams)).platforms;
        assert_eq!(
            platform_error(&format!("[slack]\n{SERVER}"), &twice),
            "more than one IM platform is registered under the name \"slack\""
        );
    }

    #[cfg(not(feature = "feishu"))]
    #[test]
    fn a_build_without_feishu_refuses_its_section_by_name() {
        let error = platform_error(&format!("[feishu]\n{SERVER}"), &platform::built_in());
        assert!(error.contains("this build of zx-im has no such platform"), "{error}");
        assert!(error.contains("[feishu]"), "{error}");
    }

    #[test]
    fn a_missing_model_names_the_programs_ways_to_give_one() {
        let no_model = NoModel {
            config_file: "/home/me/.zx-agent/config.toml".into(),
        };
        assert_eq!(
            format!("{:#}", with_model_hint(no_model.into())),
            "no model: pass --model, set ZX_MODEL, or set model in /home/me/.zx-agent/config.toml"
        );
        let other = with_model_hint(anyhow::anyhow!("something else"));
        assert_eq!(format!("{other:#}"), "something else");
    }
}
