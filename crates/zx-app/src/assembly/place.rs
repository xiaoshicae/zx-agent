//! 宿主把一个 agent 的会话存放在哪里。
//!
//! 与 pi（`getDefaultSessionDirPath`）一样，每个工作目录在 zx-agent 主目录下有自己的会话文件目录；
//! `ZX_AGENT_HOME` 可以改变主目录的位置。

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result};
use zx_core::transcript::{MemoryStore, TranscriptList, TranscriptQuery, TranscriptStore};

use crate::builtin::jsonl::JsonlStore;
use crate::config;
use crate::config::HOME_ENV;

/// 在 zx-agent 主目录下：所有工作目录的会话。
const SESSIONS_DIR: &str = "sessions";

/// 已配置的 agent 存放会话的地方。克隆共用同一个存储；构造函数不公开其布局，
/// 这样单文件存储不会与目录混淆。
#[derive(Clone)]
pub struct SessionPlace(Place);

#[derive(Clone)]
enum Place {
    /// 在内存中。会话打开时保留，关闭后即遗忘，这样长时间运行的进程不会留下它进行过的对话。
    Memory(Arc<MemoryStore>),
    /// 会话文件：按存储的建法，是存放一个会话的单个文件，或存放多个会话文件的目录。
    Files(Arc<JsonlStore>),
    /// 宿主自己的存储，例如数据库。
    Store(Arc<dyn TranscriptStore>),
}

impl SessionPlace {
    /// 把打开的会话存在内存中，关闭时遗忘。
    pub fn memory() -> Self {
        Self(Place::Memory(Arc::new(MemoryStore::forgetting())))
    }

    /// 在这个 JSONL 文件中最多存放一个会话：文件不存在时存储中没有会话，创建第二个会话会失败。
    pub fn file(path: &Path) -> Self {
        Self(Place::Files(Arc::new(JsonlStore::file(path))))
    }

    /// 把会话文件存放在这个显式给出的根目录下，按工作目录分组。
    pub fn directory(root: &Path) -> Self {
        Self(Place::Files(Arc::new(JsonlStore::in_directory(root))))
    }

    /// 把会话存放在宿主自己的存储 `store` 中，例如数据库：关闭的会话留在其中，可以再次打开，
    /// 且都没有文件。
    pub fn from_store(store: Arc<dyn TranscriptStore>) -> Self {
        Self(Place::Store(store))
    }

    /// 关闭的会话是否保留、以后能否打开：除内存外都可以。
    pub fn is_persistent(&self) -> bool {
        !matches!(self.0, Place::Memory(_))
    }

    /// zx-agent 主目录（`ZX_AGENT_HOME`，否则 `~/.zx-agent`）中的 `sessions`。不知道主目录时失败。
    pub fn home() -> Result<Self> {
        let home = config::home()?
            .with_context(|| format!("cannot find the home directory for session files; set {HOME_ENV}"))?;
        Ok(Self::directory(&home.join(SESSIONS_DIR)))
    }

    /// 这个地方的存储，供会话存放在这里的 agent 以及列出会话的宿主使用。
    pub fn store(&self) -> Arc<dyn TranscriptStore> {
        match &self.0 {
            Place::Memory(store) => store.clone(),
            Place::Files(store) => store.clone(),
            Place::Store(store) => Arc::clone(store),
        }
    }

    fn files(&self) -> Option<&JsonlStore> {
        match &self.0 {
            Place::Memory(_) | Place::Store(_) => None,
            Place::Files(store) => Some(store),
        }
    }

    /// 在 `cwd` 中开始的会话存放在哪里：会话文件，或该工作目录的会话文件所在的目录；没有文件时为
    /// `None`。
    pub fn location(&self, cwd: &Path) -> Option<PathBuf> {
        self.files().map(|files| files.location(cwd))
    }

    /// 会话 `id` 的文件；没有文件时为 `None`。
    pub async fn path_of(&self, id: &str) -> Result<Option<PathBuf>> {
        match self.files() {
            Some(files) => files.path_of(id).await,
            None => Ok(None),
        }
    }

    /// 存放在这里、在 `cwd` 中开始的对话，最近活动的在前，以及其中发现了却无法读取的。
    /// 会话一打开就存下，什么也没说就结束的也在：其中没有可以继续的，所以不算。
    pub async fn started_in(&self, cwd: &Path) -> Result<TranscriptList> {
        let query = TranscriptQuery {
            cwd: Some(cwd.to_path_buf()),
            ..TranscriptQuery::default()
        };
        let mut list = self.store().list(&query).await?;
        list.transcripts.retain(|listed| listed.message_count > 0);
        Ok(list)
    }

    /// 打开会话 `id` 时得到的 `error`，会话有文件时写明它的文件。
    pub(crate) async fn naming_file(&self, id: &str, error: anyhow::Error) -> anyhow::Error {
        // 现在找不到的路径对眼前的错误没有帮助。
        match self.path_of(id).await.ok().flatten() {
            Some(path) => error.context(format!("cannot open the session in {}", path.display())),
            None => error,
        }
    }
}

#[cfg(test)]
mod tests {
    use zx_ai::Message;
    use zx_core::transcript::{Transcript, TranscriptHeader};

    use super::*;

    /// 在 `place` 中以 `header` 新建的会话，已打开、可以追加。
    async fn create(place: &SessionPlace, header: &TranscriptHeader) -> Transcript {
        Transcript::create(place.store(), header.clone()).await.unwrap()
    }

    /// 同 [`create`]，其中已有一条提示。
    async fn create_asked(place: &SessionPlace, header: &TranscriptHeader) -> Transcript {
        let mut transcript = create(place, header).await;
        transcript.append_message(Message::user("q")).await.unwrap();
        transcript
    }

    #[tokio::test]
    async fn a_single_file_is_where_its_session_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("run.jsonl");
        let place = SessionPlace::file(&path);
        assert_eq!(place.location(Path::new("/w")), Some(path.clone()));

        let header = TranscriptHeader::new(Path::new("/w"));
        drop(create(&place, &header).await);

        assert_eq!(place.path_of(&header.id).await.unwrap(), Some(path));
    }

    #[tokio::test]
    async fn an_error_of_opening_a_session_names_the_file_the_session_has() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("run.jsonl");
        let place = SessionPlace::file(&path);
        let header = TranscriptHeader::new(Path::new("/w"));
        drop(create(&place, &header).await);

        let error = place
            .naming_file(&header.id, anyhow::anyhow!("record 1: no parent"))
            .await;
        assert_eq!(
            format!("{error:#}"),
            format!("cannot open the session in {}: record 1: no parent", path.display())
        );

        let kept_in_memory = SessionPlace::memory()
            .naming_file(&header.id, anyhow::anyhow!("no such session"))
            .await;
        assert_eq!(format!("{kept_in_memory:#}"), "no such session");
    }

    #[tokio::test]
    async fn memory_has_no_location() {
        let place = SessionPlace::memory();
        let header = TranscriptHeader::new(Path::new("/w"));
        let _open = create_asked(&place, &header).await;

        assert_eq!(place.location(Path::new("/w")), None);
        assert_eq!(place.path_of(&header.id).await.unwrap(), None);
        assert_eq!(place.started_in(Path::new("/w")).await.unwrap().transcripts.len(), 1);
    }

    #[tokio::test]
    async fn the_hosts_own_store_keeps_the_sessions_and_has_no_files() {
        let store = Arc::new(MemoryStore::default());
        let place = SessionPlace::from_store(store.clone());
        let header = TranscriptHeader::new(Path::new("/w"));
        drop(create_asked(&place, &header).await);

        assert!(place.is_persistent());
        assert_eq!(place.location(Path::new("/w")), None);
        assert_eq!(place.path_of(&header.id).await.unwrap(), None);
        let kept = store.list(&TranscriptQuery::default()).await.unwrap();
        assert_eq!(kept.transcripts.len(), 1);
        assert_eq!(place.started_in(Path::new("/w")).await.unwrap().transcripts.len(), 1);
    }

    #[tokio::test]
    async fn memory_keeps_nothing_of_a_session_that_was_closed() {
        // 长时间运行的宿主在客户端关闭会话时所依赖的行为。
        let place = SessionPlace::memory();
        let header = TranscriptHeader::new(Path::new("/w"));

        drop(create_asked(&place, &header).await);

        assert!(place.started_in(Path::new("/w")).await.unwrap().transcripts.is_empty());
        assert!(place.store().open(&header.id).await.is_err());
    }

    #[tokio::test]
    async fn the_sessions_started_in_a_directory_are_those_whose_header_names_it() {
        let dir = tempfile::tempdir().unwrap();
        let place = SessionPlace::directory(dir.path());
        let here = TranscriptHeader::new(Path::new("/w"));
        let elsewhere = TranscriptHeader::new(Path::new("/w/nested"));
        drop(create_asked(&place, &here).await);
        drop(create_asked(&place, &elsewhere).await);

        let started = |cwd: &'static str| async {
            let list = place.started_in(Path::new(cwd)).await.unwrap();
            list.transcripts.into_iter().map(|listed| listed.id).collect::<Vec<_>>()
        };

        assert_eq!(started("/w").await, [here.id.as_str()]);
        assert_eq!(started("/w/nested").await, [elsewhere.id.as_str()]);
        assert!(started("/other").await.is_empty());
    }

    #[tokio::test]
    async fn a_session_in_which_nothing_was_said_is_kept_but_not_listed() {
        let dir = tempfile::tempdir().unwrap();
        let place = SessionPlace::directory(dir.path());
        let header = TranscriptHeader::new(Path::new("/w"));
        drop(create(&place, &header).await);

        assert!(place.started_in(Path::new("/w")).await.unwrap().transcripts.is_empty());
        assert!(place.path_of(&header.id).await.unwrap().is_some());
    }
}
