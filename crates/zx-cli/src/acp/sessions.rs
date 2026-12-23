//! 客户端再次打开的会话：按 ID 在某个目录的会话文件中查找，加载时重放，以及列出。

use std::path::{Path, PathBuf};

use agent_client_protocol::v1::ConnectionTo;
use agent_client_protocol::v1::schema::{ListSessionsRequest, LoadSessionRequest, SessionId, SessionInfo};
use agent_client_protocol::{Client, Error, ErrorCode};
use anyhow::{Context, Result};
use zx_app::{ConfiguredAgent, resolve_cwd};
use zx_core::Session;
use zx_core::transcript::ListedTranscript;
use zx_util::stdio::eprint_line;

use super::updates::{ClientSession, ClientSupport, Updates};
use crate::application::open_session;
use crate::render::{preview_text, utc_time, visible};

/// `cwd` 的会话 `id`，用来接着进行：本进程已打开的那个，或保存在会话文件中、在 `cwd`
/// 中启动的那个（将其打开）。`session/resume` 按原样接着进行，不重放：客户端保留它已显示的内容；
/// [`load`] 则会重放。
///
/// 保存的会话按 ID 查找：它的文件必须在 `cwd` 的会话之中，才会打开它（打开时装配会话）。
/// 列出目录则要读取其中的每个会话。
pub(super) async fn resume(configured: &ConfiguredAgent, id: &SessionId, cwd: &Path) -> Result<Session> {
    let open = configured.agent().session(&id.0);
    let (id, place) = (&*id.0, configured.place());
    // 解析目录是对其元数据的一次同步读取。
    let cwd = resolve_cwd(Some(cwd))?;
    let directory = place.location(&cwd);
    let unknown = || {
        let searched = directory.as_deref().unwrap_or(&cwd);
        unknown_session(id, &format!("no such session in {}", searched.display()))
    };
    if let Some(session) = open {
        // 即使已在本进程中打开，它也只属于它工作所在的目录。
        return if session.cwd() == cwd {
            Ok(session)
        } else {
            Err(unknown().into())
        };
    }
    let Some(kept) = directory.as_deref() else {
        return Err(unknown_session(id, "the agent keeps no session files (--no-session)").into());
    };
    let kept_there = place.path_of(id).await?.is_some_and(|path| path.parent() == Some(kept));
    if !kept_there {
        return Err(unknown().into());
    }
    let session = open_session(configured, id).await?;
    // 两个目录可能对应同一个会话目录名（`/a-b` 与 `/a/b`）。
    if session.cwd() != cwd {
        // 在别的目录中启动：不是这个目录的会话，也不留着打开，
        // 否则下一个请求不论指明哪个目录都会找到它。
        configured.agent().close_session(id);
        return Err(unknown().into());
    }
    Ok(session)
}

/// 从 `request` 的 `cwd` 对应的会话目录加载它指明的会话，先把对话重放给客户端；`support` 说明客户端能展示什么。
///
/// 本进程已打开的会话按原样重放，不再打开它的文件。
pub(super) async fn load(
    configured: &ConfiguredAgent,
    cx: &ConnectionTo<Client>,
    support: ClientSupport,
    request: &LoadSessionRequest,
) -> Result<Session> {
    let id = &request.session_id;
    let session = resume(configured, id, &request.cwd).await?;
    let updates = Updates::new(ClientSession::new(cx, id), session.cwd().to_path_buf(), support);
    session
        .with_transcript(|transcript| updates.replay(transcript))
        .with_context(|| format!("cannot replay session {}", id.0))?;
    Ok(session)
}

/// 保存的、在 `request.cwd` 中启动的会话（请求没有指明目录时用 `--cwd` 的目录），
/// 最近活动的排在前面；`--no-session` 时不保存会话，所以一个也没有。列出的结果只有一页，
/// 所以游标永远不是我们给出的。
pub(super) async fn list(configured: &ConfiguredAgent, request: &ListSessionsRequest) -> Result<Vec<SessionInfo>> {
    if let Some(cursor) = &request.cursor {
        return Err(Error::new(
            ErrorCode::INVALID_PARAMS,
            format!("unknown cursor {cursor:?}: a listing is one page"),
        )
        .into());
    }
    let cwd = configured.new_session_cwd(request.cwd.as_deref())?;
    if !configured.place().is_persistent() {
        return Ok(Vec::new());
    }
    let kept = configured.place().started_in(&cwd).await?;
    // 客户端得到能读出的部分；其余的由 agent 在 stderr 上报告。
    for unreadable in &kept.unreadable {
        eprint_line(&format!("[acp] {}", visible(&unreadable.error)));
    }
    Ok(kept.transcripts.iter().map(session_info).collect())
}

/// 列出的会话在客户端里的样子：标题是它的名字，没有名字时用它的第一个提示词；
/// 时间是它最后的活动时间。
fn session_info(session: &ListedTranscript) -> SessionInfo {
    // UTC 的 RFC 3339，精确到毫秒，如 `1970-01-01T00:00:02.000Z`。
    let updated_at = utc_time(session.last_activity_ms).map(|time| format!("{time:.3}"));
    SessionInfo::new(SessionId::new(session.id.as_str()), PathBuf::from(&session.cwd))
        .title(session.title().map(preview_text))
        .updated_at(updated_at)
}

/// agent 没有该会话时的错误，附原因。
pub(super) fn unknown_session(id: &str, why: &str) -> Error {
    Error::new(ErrorCode::INVALID_PARAMS, format!("unknown session {id}: {why}"))
}
