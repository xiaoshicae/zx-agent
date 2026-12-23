//! 每个对话自己的 git worktree：`/new` 之后、重启与过期之后会话在哪里工作，以及建不成时。

use std::path::PathBuf;
use std::slice;

use zx_im::Worktrees;

use super::git::{GIT_ENV, repository};
use super::*;

/// 一个仓库，以及它旁边放 worktree 的目录。
struct Fixture {
    root: tempfile::TempDir,
    repository: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let repository = repository(&root.path().join("repository"), &[("app.txt", "v1\n")]);
        Self { root, repository }
    }

    /// 在仓库里服务的服务器：对话在共用的目录里工作，会话存在 `store`，模型以 `answers` 回答。
    fn sharing(&self, store: &Arc<MemoryStore>, answers: &[&str]) -> Setup {
        Setup {
            steps: answers.iter().map(|answer| FauxStep::text(*answer)).collect(),
            store: Some(Arc::clone(store)),
            config: ServerConfig {
                cwd: self.repository.clone(),
                ..Setup::default().config
            },
            ..Setup::default()
        }
    }

    /// 像 [`sharing`](Self::sharing)，但每个对话在自己的 worktree 里工作，`max_age` 之后过期。
    async fn separate(&self, store: &Arc<MemoryStore>, answers: &[&str], max_age: Option<Duration>) -> Setup {
        let hidden = GIT_ENV.map(String::from).to_vec();
        let dir = self.root.path().join("worktrees");
        let worktrees = Worktrees::open(&self.repository, &dir, max_age, hidden).await;
        let mut setup = self.sharing(store, answers);
        setup.config.worktrees = Some(worktrees.unwrap());
        setup
    }

    /// 线程 `root` 的 worktree 所在的目录。
    fn worktree(&self, root: &str) -> PathBuf {
        let dir = self.root.path().canonicalize().unwrap().join("worktrees");
        dir.join(format!("{PLATFORM}.{CHAT}.{root}"))
    }
}

impl Harness {
    /// 提问者以消息 `id` 在 `root` 开始的线程里提问，得到 `answer`；`id` 就是 `root` 时开始这个线程。
    async fn answers(&mut self, root: &str, id: &str, answer: &str) {
        self.say(id, (id != root).then_some(root), "go on").await;
        let status = self.posted(&thread(root), text(&self.replies.working)).await;
        self.updated(&status, text(answer)).await;
    }

    /// 线程 `root` 的各会话在哪里工作，最近开始的在前。
    async fn directories(&self, root: &str) -> Vec<PathBuf> {
        let query = TranscriptQuery {
            labels: key(root).labels(),
            ..TranscriptQuery::default()
        };
        let headers = self.sessions.store.headers(&query).await.unwrap();
        headers.into_iter().map(|header| header.cwd.into()).collect()
    }
}

#[tokio::test]
async fn each_thread_works_in_a_worktree_of_its_own_and_keeps_it_after_new() {
    let fixture = Fixture::new();
    let answers = ["one", "two", "three"];
    let mut h = start(fixture.separate(&Arc::default(), &answers, None).await);
    h.answers("m1", "m1", "one").await;
    h.answers("m2", "m2", "two").await;
    h.say("m3", Some("m1"), "/new").await;
    h.posted(&thread("m1"), text(&h.replies.new_session)).await;
    h.answers("m1", "m4", "three").await;
    let (one, two) = (fixture.worktree("m1"), fixture.worktree("m2"));
    assert_eq!(h.directories("m1").await, [one.clone(), one.clone()]);
    assert_eq!(h.directories("m2").await, slice::from_ref(&two));
    assert!(one.join("app.txt").exists() && two.join("app.txt").exists());
    h.stop().await.unwrap();
}

#[tokio::test]
async fn an_expired_worktree_is_removed_and_made_again_when_its_thread_goes_on() {
    let fixture = Fixture::new();
    let store = Arc::default();
    let mut h = start(fixture.separate(&store, &["one"], None).await);
    h.answers("m1", "m1", "one").await;
    h.stop().await.unwrap();

    let mut h = start(fixture.separate(&store, &["two"], Some(Duration::ZERO)).await);
    let (key, path) = (key("m1"), fixture.worktree("m1"));
    let removed = ServerEvent::WorktreeRemoved {
        key,
        path: path.clone(),
    };
    assert_eq!(h.event().await, removed);
    assert!(!path.exists());
    h.answers("m1", "m2", "two").await;
    // 在原来的会话里继续，它仍在原来的路径上工作。
    assert_eq!(h.requests()[0].len(), 3);
    assert_eq!(h.directories("m1").await, slice::from_ref(&path));
    assert!(path.join("app.txt").exists());
    h.stop().await.unwrap();
}

#[tokio::test]
async fn a_thread_begun_in_the_shared_directory_goes_on_there_until_new() {
    let fixture = Fixture::new();
    let store = Arc::default();
    let mut h = start(fixture.sharing(&store, &["one"]));
    h.answers("m1", "m1", "one").await;
    h.stop().await.unwrap();

    let mut h = start(fixture.separate(&store, &["two", "three"], None).await);
    h.answers("m1", "m2", "two").await;
    let shared = fixture.repository.clone();
    assert_eq!(h.directories("m1").await, slice::from_ref(&shared));
    assert!(!fixture.worktree("m1").exists());
    h.say("m3", Some("m1"), "/new").await;
    h.posted(&thread("m1"), text(&h.replies.new_session)).await;
    h.answers("m1", "m4", "three").await;
    assert_eq!(h.directories("m1").await, [fixture.worktree("m1"), shared]);
    h.stop().await.unwrap();
}

#[tokio::test]
async fn a_worktree_that_cannot_be_made_is_reported_and_tried_again() {
    let fixture = Fixture::new();
    let mut h = start(fixture.separate(&Arc::default(), &["one"], None).await);
    let away = fixture.root.path().join("away");
    std::fs::rename(&fixture.repository, &away).unwrap();
    h.say("m1", None, "hello").await;
    match h.next().await {
        Sent::Post {
            message: Post::Text(said),
            ..
        } => {
            assert!(said.starts_with(&h.replies.cannot_open), "{said}");
            assert!(said.contains("cannot make the worktree"), "{said}");
        }
        other => panic!("expected the failure to be posted, got {other:?}"),
    }
    assert!(matches!(h.event().await, ServerEvent::Failed { key: Some(_), .. }));
    std::fs::rename(&away, &fixture.repository).unwrap();
    h.answers("m1", "m2", "one").await;
    h.stop().await.unwrap();
}
