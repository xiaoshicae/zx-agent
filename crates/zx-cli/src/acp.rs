//! ACP agent：编辑器或终端客户端经 stdio 用 Agent Client Protocol（JSON-RPC，每行一条消息）
//! 驱动会话。界面全由客户端渲染，所以本模块只在协议与 `Session` 之间做映射；它处理以下请求：
//!
//! - `sessions`：客户端加载、恢复与列出的会话
//! - `turn`：一个提示词的回合：它启动的运行，一直读到结束
//! - `updates`：把运行事件转成会话更新，以及重放加载的会话
//! - `permissions`：把审批转成权限请求
//! - `commands`：agent 的斜杠命令，以命令开头的提示词会运行它
//! - `options`：会话的配置选项，即模型与推理级别
//! - `usage`：模型的上下文用了多少
//!
//! 会话保存为文件，每个会话一个，放在 chat 为同一工作目录使用的目录里，这样客户端能列出它们，
//! 并在之后的进程里再次加载：`session/load` 先把对话重放给客户端再继续，`session/resume`
//! 不重放直接继续。会话在创建时所在的目录里工作，再次加载后也一样。`session/close` 关闭会话：
//! 它若有回合，则取消该回合；它的文件随之关闭，供其他进程打开：会话空闲时立即关闭，
//! 否则在被取消的回合结束时关闭。文件保留下来，以便再次加载或恢复。
//!
//! SIGINT 与 SIGTERM 让 agent 停止：取消进行中的回合并读到结束，会话在进程退出时关闭。
//!
//! stdout 是协议通道：本进程的其他部分都不能向它输出。

mod commands;
mod options;
mod permissions;
mod sessions;
mod turn;
mod updates;
mod usage;

use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

use agent_client_protocol::v1::ConnectionTo;
use agent_client_protocol::v1::schema::{
    AgentCapabilities, CancelNotification, CloseSessionRequest, CloseSessionResponse, Implementation,
    InitializeRequest, InitializeResponse, ListSessionsRequest, ListSessionsResponse, LoadSessionRequest,
    LoadSessionResponse, NewSessionRequest, NewSessionResponse, PromptCapabilities, PromptRequest, PromptResponse,
    ResumeSessionRequest, ResumeSessionResponse, SessionCapabilities, SessionCloseCapabilities, SessionConfigOption,
    SessionId, SessionListCapabilities, SessionResumeCapabilities, SetSessionConfigOptionRequest,
    SetSessionConfigOptionResponse, ToolKind,
};
use agent_client_protocol::{Agent, Client, Error, ErrorCode, JsonRpcResponse, Responder, Stdio, V1};
use anyhow::{Context, Result};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use zx_ai::ModelMeta;
use zx_app::builtin::tools::{BASH, EDIT_FILE, FIND, GREP, LS, READ_FILE, READ_OUTPUT, WRITE_FILE};
use zx_app::config::{Builtin, Config, READ_SKILL};
use zx_app::otel::{Telemetry, TraceHook};
use zx_app::{Approvals, ConfiguredAgent, SessionPlace};
use zx_core::Session;
use zx_util::stdio::eprint_line;

use self::commands::Command;
use self::turn::{Prompt, Running, Turn};
use self::updates::{ClientSession, ClientSupport, Updates};
use crate::application::connect;
use crate::cli::AcpArgs;
use crate::process::{EXIT_COMPLETED, cancel_on_signals, with_telemetry};

struct Host {
    /// 所有会话的 agent，客户端打开的会话也由它持有：其中的调用要征求客户端的审批。
    /// 与之一起的还有会话的保存位置：与 chat 相同的会话文件，或在 `--no-session` 时保存在内存里。
    configured: ConfiguredAgent,
    /// config.toml 列出的模型，与各回合共享，因为回合在各自的任务里运行。
    models: Arc<HashMap<String, ModelMeta>>,
    /// 进程被要求停止时取消：此时每个回合都取消自己的运行。
    stop: CancellationToken,
    /// 每个回合运行时持有这个通道的一个发送端，通道里从不发送任何东西：
    /// 停止时丢弃那个比所有回合都活得久的发送端，通道关闭时就说明已等到所有回合结束。
    turns: mpsc::WeakSender<()>,
    /// 客户端在 `initialize` 中声明的能力：agent 只能向声明过的客户端发送相应内容。
    client: OnceLock<ClientSupport>,
}

impl Host {
    /// 客户端能展示什么：它声明过的能力；`initialize` 之前则什么都没有。
    fn client(&self) -> ClientSupport {
        self.client.get().copied().unwrap_or_default()
    }

    /// 客户端已打开的会话 `id`。
    fn session(&self, id: &SessionId) -> Option<Session> {
        self.configured.agent().session(&id.0)
    }

    /// 请求涉及的会话 `id` 未被客户端打开时的错误：从未打开、被客户端关闭，
    /// 或因记录无法再写入而自行关闭。
    fn not_open(&self, id: &SessionId) -> Error {
        let why = if self.keeps_files() {
            "it is not open; session/load or session/resume opens it"
        } else {
            "it is not open, and nothing is kept of a closed session (--no-session)"
        };
        sessions::unknown_session(&id.0, why)
    }

    /// 会话是否保存为文件，让之后的请求或进程能再找到：`--no-session` 时不保存。
    fn keeps_files(&self) -> bool {
        self.configured.place().is_persistent()
    }

    /// `initialize`：agent 能做什么；会话保存为文件时，可以加载、列出与恢复会话。
    fn initialize(
        &self,
        request: &InitializeRequest,
        responder: Responder<InitializeResponse, V1>,
    ) -> Result<(), Error> {
        if self
            .client
            .set(ClientSupport::of(&request.client_capabilities))
            .is_err()
        {
            eprint_line("[acp] a second initialize: the client capabilities of the first stay");
        }
        responder.respond(
            InitializeResponse::new(request.protocol_version)
                .agent_capabilities(agent_capabilities(self.keeps_files()))
                .agent_info(Implementation::new("zx-agent", env!("CARGO_PKG_VERSION"))),
        )
    }

    /// `session/new`：为客户端的项目目录建一个会话，不管 `--cwd` 是什么。
    async fn new_session(
        &self,
        request: &NewSessionRequest,
        responder: Responder<NewSessionResponse, V1>,
        cx: &ConnectionTo<Client>,
    ) -> Result<(), Error> {
        let result = self.configured.create(Some(request.cwd.as_path())).await;
        opened(responder, cx, &self.models, result, |id, options| {
            NewSessionResponse::new(id).config_options(options)
        })
    }

    /// `session/load`：按协议的规定，先发送重放，再发送响应。
    async fn load_session(
        &self,
        request: &LoadSessionRequest,
        responder: Responder<LoadSessionResponse, V1>,
        cx: &ConnectionTo<Client>,
    ) -> Result<(), Error> {
        let result = sessions::load(&self.configured, cx, self.client(), request).await;
        opened(responder, cx, &self.models, result, |_, options| {
            LoadSessionResponse::new().config_options(options)
        })
    }

    /// `session/resume`：会话从它的文件接着进行，不重放任何内容。
    async fn resume_session(
        &self,
        request: &ResumeSessionRequest,
        responder: Responder<ResumeSessionResponse, V1>,
        cx: &ConnectionTo<Client>,
    ) -> Result<(), Error> {
        let result = sessions::resume(&self.configured, &request.session_id, &request.cwd).await;
        opened(responder, cx, &self.models, result, |_, options| {
            ResumeSessionResponse::new().config_options(options)
        })
    }

    /// `session/list`：为某个工作目录保存的会话。
    async fn list_sessions(
        &self,
        request: &ListSessionsRequest,
        responder: Responder<ListSessionsResponse, V1>,
    ) -> Result<(), Error> {
        let result = sessions::list(&self.configured, request).await;
        responder.respond_with_result(result.map(ListSessionsResponse::new).map_err(protocol_error))
    }

    /// `session/prompt`：回合在分派循环之外运行，这样取消与权限回答能继续到达；回合结束时发送响应。
    /// 既无文本也无图片的提示词被拒绝，与 `run` 拒绝空提示词一样；含有无法适配模型 API
    /// 限制的图片的提示词也被拒绝。提示词是 agent 的命令时改为运行该命令，命令不接受图片；
    /// `/compact` 自成一个回合，与提示词的回合一样被接管和取消。
    ///
    /// 适配图片与为回合接管会话都在这里、在分派循环里完成：紧跟在提示词之后的 `session/cancel`
    /// 因此能找到这个回合（尽管它还没开始运行），而循环只在适配提示词的图片时等待。
    /// 会话忙碌或已关闭时立即回答这个提示词。
    async fn prompt(
        &self,
        request: &PromptRequest,
        responder: Responder<PromptResponse, V1>,
        cx: &ConnectionTo<Client>,
    ) -> Result<(), Error> {
        let Some(session) = self.session(&request.session_id) else {
            return responder.respond_with_error(self.not_open(&request.session_id));
        };
        let prompt = match Prompt::of(&request.prompt).await {
            Ok(prompt) => prompt,
            Err(why) => return responder.respond_with_error(Error::new(ErrorCode::INVALID_PARAMS, why)),
        };
        // 内核接受任何输入；空输入会作为一条消息发到模型。
        if prompt.is_empty() {
            return responder.respond_with_error(Error::new(ErrorCode::INVALID_PARAMS, "the prompt is empty"));
        }
        let client = ClientSession::new(cx, &request.session_id);
        let command = commands::parse(&prompt.text);
        if command.is_some() && !prompt.images.is_empty() {
            return responder.respond_with_error(Error::new(ErrorCode::INVALID_PARAMS, "a command takes no images"));
        }
        let started = match command {
            Some(Command::Name(name)) => {
                return cx.spawn(async move {
                    let answer = commands::name(&client, &session, name).await;
                    responder.respond_with_result(answer.map_err(protocol_error))
                });
            }
            Some(Command::Invalid(hint)) => {
                return responder.respond_with_error(Error::new(ErrorCode::INVALID_PARAMS, hint));
            }
            Some(Command::Compact) => session.compact().map(Running::Compaction),
            None => session.send(prompt.into_input()).map(Running::Task),
        };
        let running = match started {
            Ok(running) => running,
            Err(error) => return responder.respond_with_error(protocol_error(error.into())),
        };
        let updates = Updates::new(client, session.cwd().to_path_buf(), self.client());
        let turn = Turn::new(session, updates, self.stop.clone(), Arc::clone(&self.models));
        // 停止过程已等到所有回合结束时为 None：此时这个回合随进程一起结束。
        let in_progress = self.turns.upgrade();
        cx.spawn(async move {
            let answer = turn.answer(running).await;
            let answered = responder.respond_with_result(answer.map_err(protocol_error));
            drop(in_progress);
            answered
        })
    }

    /// `session/set_config_option`：修改空闲会话的模型或推理级别；响应里是修改后的全部选项。
    /// 新模型的上下文窗口可能不同，所以随后发送用量。
    fn set_config_option(
        &self,
        request: &SetSessionConfigOptionRequest,
        responder: Responder<SetSessionConfigOptionResponse, V1>,
        cx: &ConnectionTo<Client>,
    ) -> Result<(), Error> {
        let Some(session) = self.session(&request.session_id) else {
            return responder.respond_with_error(self.not_open(&request.session_id));
        };
        match options::set(&session, self.configured.provider(), &self.models, request) {
            Ok(options) => {
                responder.respond(SetSessionConfigOptionResponse::new(options))?;
                let client = ClientSession::new(cx, &request.session_id);
                usage::of_session(&client, &session, &self.models);
                Ok(())
            }
            Err(error) => responder.respond_with_error(protocol_error(error)),
        }
    }

    /// `session/cancel`：中止会话的回合（如果有）。
    fn cancel(&self, notification: &CancelNotification) {
        if let Some(session) = self.session(&notification.session_id) {
            session.cancel();
        }
    }

    /// `session/close`：中止会话的回合（如果有）并关闭会话：会话空闲时它的文件立即释放，
    /// 否则在被中止的回合结束时释放。本进程没有打开的会话没有什么需要释放，所以关闭它也算成功。
    fn close_session(
        &self,
        request: &CloseSessionRequest,
        responder: Responder<CloseSessionResponse, V1>,
    ) -> Result<(), Error> {
        self.configured.agent().close_session(&request.session_id.0);
        responder.respond(CloseSessionResponse::new())
    }
}

pub(crate) async fn run(args: AcpArgs) -> Result<u8> {
    with_telemetry(async move |config, telemetry| serve(args, config, telemetry.map(Telemetry::hook)).await).await
}

/// 经 stdio 为客户端服务，直到客户端关闭连接，或收到 SIGINT 或 SIGTERM。
///
/// 收到信号时取消进行中的回合，并继续服务连接直到这些回合结束，让每个会话记录下回合如何结束；
/// 不等待客户端是否还在读取回答。退出时丢弃连接与 agent，会话随之关闭，之后才导出剩余的追踪数据。
async fn serve(args: AcpArgs, config: Config, traces: Option<TraceHook>) -> Result<u8> {
    let app = connect(config, args.agent.overrides()).await?.set_traces(traces);
    let place = if args.no_session {
        SessionPlace::memory()
    } else {
        SessionPlace::home()?
    };
    // 由客户端回答：每个审批请求变成一个 `session/request_permission`。
    let approvals = Approvals::Person;
    let configured = app.build(Builtin::Assistant.name(), app.model(), &place, approvals)?;
    let models = Arc::new(app.models().clone());
    let stop = CancellationToken::new();
    cancel_on_signals(stop.clone());
    let (turns, mut turns_ended) = mpsc::channel::<()>(1);
    let connection = client_connection(Arc::new(Host {
        configured,
        models,
        stop: stop.clone(),
        turns: turns.downgrade(),
        client: OnceLock::new(),
    }));
    tokio::pin!(connection);
    tokio::select! {
        served = &mut connection => served.context("the ACP connection failed")?,
        () = stop.cancelled() => {
            // 现在每个回合都取消自己的运行（`Turn::answer`）。没有了这个发送端，
            // 最后一个回合结束时通道就关闭。
            drop(turns);
            tokio::select! {
                served = &mut connection => served.context("the ACP connection failed")?,
                _ = turns_ended.recv() => {}
            }
        }
    }
    Ok(EXIT_COMPLETED)
}

/// 经 stdio 与客户端的连接，每个请求与通知都由 `host` 处理，直到客户端关闭连接。
async fn client_connection(host: Arc<Host>) -> Result<(), Error> {
    let on_initialize = Arc::clone(&host);
    let on_new = Arc::clone(&host);
    let on_load = Arc::clone(&host);
    let on_resume = Arc::clone(&host);
    let on_list = Arc::clone(&host);
    let on_prompt = Arc::clone(&host);
    let on_set_option = Arc::clone(&host);
    let on_cancel = Arc::clone(&host);
    let on_close = Arc::clone(&host);
    Agent
        .v1()
        .name("zx-agent")
        .on_receive_request(
            async move |request: InitializeRequest, responder, _cx| on_initialize.initialize(&request, responder),
            agent_client_protocol::on_receive_request!(),
        )
        // 打开会话要装配它，可能耗时较长，例如启动它的容器；列出会话要读取目录里的每个会话。
        // 它们在分派循环之外运行，这样其他会话的消息在此期间能继续到达。
        // 客户端拿到回答之后才使用会话。
        .on_receive_request(
            async move |request: NewSessionRequest, responder, cx| {
                let host = Arc::clone(&on_new);
                cx.spawn({
                    let cx = cx.clone();
                    async move { host.new_session(&request, responder, &cx).await }
                })
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |request: LoadSessionRequest, responder, cx| {
                let host = Arc::clone(&on_load);
                cx.spawn({
                    let cx = cx.clone();
                    async move { host.load_session(&request, responder, &cx).await }
                })
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |request: ResumeSessionRequest, responder, cx| {
                let host = Arc::clone(&on_resume);
                cx.spawn({
                    let cx = cx.clone();
                    async move { host.resume_session(&request, responder, &cx).await }
                })
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |request: ListSessionsRequest, responder, cx| {
                let host = Arc::clone(&on_list);
                cx.spawn(async move { host.list_sessions(&request, responder).await })
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |request: PromptRequest, responder, cx| on_prompt.prompt(&request, responder, &cx).await,
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |request: SetSessionConfigOptionRequest, responder, cx| {
                on_set_option.set_config_option(&request, responder, &cx)
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |request: CloseSessionRequest, responder, _cx| on_close.close_session(&request, responder),
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_notification(
            async move |notification: CancelNotification, _cx| {
                on_cancel.cancel(&notification);
                Ok(())
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .connect_to(Stdio::new())
        .await
}

/// 回答打开了会话的请求，附上会话的配置选项，然后提供会话的命令并告知其上下文用了多少：
/// 客户端从收到回答起才知道这个会话。
fn opened<T: JsonRpcResponse>(
    responder: Responder<T, V1>,
    cx: &ConnectionTo<Client>,
    models: &HashMap<String, ModelMeta>,
    result: Result<Session>,
    response: impl FnOnce(SessionId, Option<Vec<SessionConfigOption>>) -> T,
) -> Result<(), Error> {
    match result {
        Ok(session) => {
            let client = ClientSession::new(cx, &SessionId::new(session.id()));
            // 有回合在运行时为 None，例如客户端加载本进程正在运行的会话：此时读不到它的选项，
            // 响应里不含选项。
            let options = options::of(&session, models).ok();
            responder.respond(response(client.id.clone(), options))?;
            commands::offer(&client);
            usage::of_session(&client, &session, models);
            Ok(())
        }
        Err(error) => responder.respond_with_error(protocol_error(error)),
    }
}

/// 请求失败时回答的错误。协议定义的错误（如未知会话）保留其错误码；其他错误都是内部错误，
/// 消息为完整的原因链。客户端会显示消息：SDK 自带的 `anyhow` 转换只会发送一条笼统的消息，`data`
/// 里也只有最外层的原因。
fn protocol_error(error: anyhow::Error) -> Error {
    error
        .downcast::<Error>()
        .unwrap_or_else(|error| Error::new(ErrorCode::INTERNAL_ERROR, format!("{error:#}")))
}

/// agent 提供的能力：提示词里的图片、关闭会话（同时在内存中释放它），以及在保存会话文件时加载、
/// 列出与恢复会话。
fn agent_capabilities(kept: bool) -> AgentCapabilities {
    let mut sessions = SessionCapabilities::new().close(SessionCloseCapabilities::new());
    if kept {
        sessions = sessions
            .list(SessionListCapabilities::new())
            .resume(SessionResumeCapabilities::new());
    }
    AgentCapabilities::new()
        .load_session(kept)
        .prompt_capabilities(PromptCapabilities::new().image(true))
        .session_capabilities(sessions)
}

/// 内置工具在协议里的类别；其他工具（包括 MCP 工具）都是 `Other`，客户端显示时不带图标。
fn tool_kind(name: &str) -> ToolKind {
    match name {
        BASH => ToolKind::Execute,
        READ_FILE | READ_OUTPUT | READ_SKILL | LS => ToolKind::Read,
        EDIT_FILE | WRITE_FILE => ToolKind::Edit,
        GREP | FIND => ToolKind::Search,
        _ => ToolKind::Other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn built_in_tools_have_protocol_kinds() {
        assert_eq!(tool_kind("bash"), ToolKind::Execute);
        assert_eq!(tool_kind("edit_file"), ToolKind::Edit);
        assert_eq!(tool_kind("grep"), ToolKind::Search);
        assert_eq!(tool_kind("ls"), ToolKind::Read);
        assert_eq!(tool_kind("read_skill"), ToolKind::Read);
        assert_eq!(tool_kind("prom__query"), ToolKind::Other);
    }
}
