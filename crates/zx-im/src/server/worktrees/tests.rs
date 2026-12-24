//! [`Worktrees`](super::Worktrees) 对真实的 git：建、重建、删除与保留，以及怎样运行 git。

#[path = "../../../tests/common/git.rs"]
mod git;

use self::git::{GIT_ENV, git, repository};
use super::*;
use crate::{ChatId, Destination, ThreadId};

const DAY: Duration = Duration::from_secs(24 * 60 * 60);

/// 以 `root` 开始的线程的对话。
fn thread(root: &str) -> SessionKey {
    SessionKey {
        platform: "slack".into(),
        at: Destination {
            chat: ChatId("C1".into()),
            thread: Some(ThreadId(root.into())),
        },
    }
}

/// 一个仓库，以及它旁边放 worktree 的目录。
struct Fixture {
    root: tempfile::TempDir,
    repository: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let files = [("app.txt", "v1\n"), ("sub/lib.txt", "v1\n"), (".gitignore", "build/\n")];
        let repository = repository(&root.path().join("repository"), &files);
        Self { root, repository }
    }

    fn dir(&self) -> PathBuf {
        self.root.path().join("worktrees")
    }

    async fn worktrees(&self, max_age: Option<Duration>) -> Worktrees {
        open(&self.repository, &self.dir(), max_age).await.unwrap()
    }
}

async fn open(cwd: &Path, dir: &Path, max_age: Option<Duration>) -> Result<Worktrees, String> {
    Worktrees::open(cwd, dir, max_age, GIT_ENV.map(String::from).to_vec()).await
}

fn read(path: &Path) -> String {
    fs::read_to_string(path).unwrap()
}

/// 在 `at` 中把 `app.txt` 改成 `text` 并提交。
fn commit(at: &Path, text: &str) {
    fs::write(at.join("app.txt"), text).unwrap();
    git(at, &["commit", "--quiet", "--all", "--message=change"]);
}

/// 让 `worktree` 看上去在 `ago` 之前用过。
fn used(worktree: &Path, ago: Duration) {
    let file = File::options().write(true).open(worktree.join(".git")).unwrap();
    file.set_modified(SystemTime::now() - ago).unwrap();
}

#[tokio::test]
async fn each_conversation_works_on_files_of_its_own() {
    let fixture = Fixture::new();
    let worktrees = fixture.worktrees(None).await;
    let one = worktrees.lease(&thread("t1")).await.unwrap();
    let other = worktrees.lease(&thread("t2")).await.unwrap();
    fs::write(one.cwd.join("app.txt"), "v2\n").unwrap();
    assert_eq!(read(&other.cwd.join("app.txt")), "v1\n");
    assert_eq!(read(&fixture.repository.join("app.txt")), "v1\n");
    // 停在仓库检出的提交上，不在任何分支上。
    assert_eq!(
        git(&other.cwd, &["status", "--porcelain", "--branch"]),
        "## HEAD (no branch)"
    );
    let head = ["rev-parse", "HEAD"];
    assert_eq!(git(&other.cwd, &head), git(&fixture.repository, &head));
    // 再打开会话时还是原来的，改动还在。
    let again = worktrees.lease(&thread("t1")).await.unwrap();
    assert_eq!(again.cwd, one.cwd);
    assert_eq!(read(&again.cwd.join("app.txt")), "v2\n");
}

#[tokio::test]
async fn a_session_works_where_the_working_directory_is_in_the_repository() {
    let fixture = Fixture::new();
    let worktrees = open(&fixture.repository.join("sub"), &fixture.dir(), None)
        .await
        .unwrap();
    let cwd = worktrees.lease(&thread("t1")).await.unwrap().cwd;
    assert!(cwd.ends_with("slack.C1.t1/sub"), "{}", cwd.display());
    assert_eq!(read(&cwd.join("lib.txt")), "v1\n");
    assert!(worktrees.holds(&thread("t1"), &cwd));
    assert!(!worktrees.holds(&thread("t2"), &cwd));
    assert!(!worktrees.holds(&thread("t1"), &fixture.repository));
}

#[tokio::test]
async fn an_expired_worktree_is_removed_and_made_again_where_it_was() {
    let fixture = Fixture::new();
    let worktrees = fixture.worktrees(Some(Duration::ZERO)).await;
    let key = thread("t1");
    let cwd = worktrees.lease(&key).await.unwrap().cwd;
    git(&cwd, &["checkout", "--quiet", "-b", "fix-login"]);
    commit(&cwd, "v2\n");
    fs::create_dir(cwd.join("build")).unwrap();
    fs::write(cwd.join("build/out"), "ignored").unwrap();

    assert_eq!(worktrees.remove_expired(&key).await, Ok(Some(cwd.clone())));
    assert!(!cwd.exists());
    // 提交在分支上，仓库里也能检出这个分支了。
    git(&fixture.repository, &["checkout", "--quiet", "fix-login"]);
    assert_eq!(read(&fixture.repository.join("app.txt")), "v2\n");
    git(&fixture.repository, &["checkout", "--quiet", "main"]);

    assert_eq!(worktrees.lease(&key).await.unwrap().cwd, cwd);
    assert_eq!(read(&cwd.join("app.txt")), "v1\n");
    git(&cwd, &["checkout", "--quiet", "fix-login"]);
    assert_eq!(read(&cwd.join("app.txt")), "v2\n");
}

#[tokio::test]
async fn a_worktree_with_something_only_it_has_is_kept() {
    type Change = fn(&Path);
    let cases: [(&str, Change); 5] = [
        ("changed", |at| fs::write(at.join("app.txt"), "v2\n").unwrap()),
        ("untracked", |at| fs::write(at.join("notes.txt"), "new").unwrap()),
        ("on-no-branch", |at| commit(at, "v2\n")),
        // 检出子模块时，git 把它的提交放在这里。
        ("submodule", |at| {
            fs::create_dir(at.join(git(at, &["rev-parse", "--git-path", "modules"]))).unwrap();
        }),
        ("locked", |at| {
            git(at, &["worktree", "lock", "."]);
        }),
    ];
    let fixture = Fixture::new();
    let worktrees = fixture.worktrees(Some(Duration::ZERO)).await;
    for (case, change) in cases {
        let key = thread(case);
        let cwd = worktrees.lease(&key).await.unwrap().cwd;
        change(&cwd);
        assert_eq!(worktrees.remove_expired(&key).await, Ok(None), "{case}");
        assert!(cwd.join("app.txt").exists(), "{case}");
    }
}

#[tokio::test]
async fn a_worktree_is_kept_while_it_is_in_use_or_was_lately() {
    let fixture = Fixture::new();
    let worktrees = fixture.worktrees(Some(DAY)).await;
    let key = thread("t1");
    let in_use = worktrees.lease(&key).await.unwrap();
    let cwd = in_use.cwd.clone();
    used(&cwd, 2 * DAY);
    assert_eq!(worktrees.remove_expired(&key).await, Ok(None));
    drop(in_use);
    // 再次打开时期限重新算起。
    drop(worktrees.lease(&key).await.unwrap());
    assert_eq!(worktrees.remove_expired(&key).await, Ok(None));
    used(&cwd, 2 * DAY);
    assert_eq!(fixture.worktrees(None).await.remove_expired(&key).await, Ok(None));
    assert_eq!(worktrees.remove_expired(&key).await, Ok(Some(cwd)));
}

#[tokio::test]
async fn what_was_interrupted_or_removed_by_hand_is_made_anew() {
    let fixture = Fixture::new();
    let worktrees = fixture.worktrees(None).await;
    let key = thread("t1");
    let place = worktrees.place(&key);
    // 建到一半时被杀：目录里是半个检出，它的登记还锁着。
    let half = place.new.to_str().unwrap();
    let add = [
        "worktree",
        "add",
        "--quiet",
        "--lock",
        "--detach",
        "--no-checkout",
        half,
    ];
    git(&fixture.repository, &add);
    fs::write(place.new.join("app.txt"), "ha").unwrap();
    let cwd = worktrees.lease(&key).await.unwrap().cwd;
    assert_eq!(read(&cwd.join("app.txt")), "v1\n");
    assert!(!place.new.exists());

    fs::remove_dir_all(&cwd).unwrap();
    assert_eq!(worktrees.lease(&key).await.unwrap().cwd, cwd);
    assert_eq!(read(&cwd.join("app.txt")), "v1\n");

    // 删到一半时被杀：剩下的下次清掉。
    fs::create_dir_all(place.old.join("build")).unwrap();
    assert_eq!(worktrees.remove_expired(&key).await, Ok(None));
    assert!(!place.old.exists());
    assert!(cwd.exists());
}

#[cfg(unix)]
#[tokio::test]
async fn files_that_cannot_be_deleted_do_not_keep_a_conversation_from_going_on() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = Fixture::new();
    let worktrees = fixture.worktrees(Some(Duration::ZERO)).await;
    let key = thread("t1");
    let cwd = worktrees.lease(&key).await.unwrap().cwd;
    let set_mode = |path: &Path, mode| fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    fs::create_dir(cwd.join("build")).unwrap();
    fs::write(cwd.join("build/out"), "ignored").unwrap();
    set_mode(&cwd.join("build"), 0o555);

    let removed = worktrees.remove_expired(&key).await;
    let again = worktrees.lease(&key).await.map(|lease| lease.cwd);
    // 恢复可写，以便删除临时目录。
    let left = worktrees.place(&key).old;
    set_mode(&left.join("build"), 0o755);
    assert!(
        removed.as_ref().is_err_and(|error| error.contains("cannot remove")),
        "{removed:?}"
    );
    assert_eq!(again, Ok(cwd));
    worktrees.remove_expired(&key).await.unwrap();
    assert!(!left.exists());
}

/// 让仓库在 git 更新引用与查看状态时运行程序，它们经 `ran` 说明自己运行过。
#[cfg(unix)]
fn add_programs(repository: &Path, ran: &Path) {
    use std::os::unix::fs::PermissionsExt;

    let hook = repository.join(".git/hooks/reference-transaction");
    fs::create_dir_all(hook.parent().unwrap()).unwrap();
    fs::write(&hook, format!("#!/bin/sh\ntouch '{}'\n", ran.display())).unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    git(repository, &["config", "core.fsmonitor", hook.to_str().unwrap()]);
}

#[cfg(unix)]
#[tokio::test]
async fn git_runs_no_program_a_hook_or_the_file_monitor_names() {
    let fixture = Fixture::new();
    let ran = fixture.root.path().join("ran");
    add_programs(&fixture.repository, &ran);
    for args in [["branch", "other"], ["status", "--short"]] {
        git(&fixture.repository, &args);
        assert!(ran.exists(), "git {args:?} runs no program of the repository");
        fs::remove_file(&ran).unwrap();
    }

    let worktrees = fixture.worktrees(Some(Duration::ZERO)).await;
    let cwd = worktrees.lease(&thread("t1")).await.unwrap().cwd;
    assert_eq!(worktrees.remove_expired(&thread("t1")).await, Ok(Some(cwd)));
    assert!(!ran.exists());
}

#[cfg(unix)]
#[tokio::test]
async fn a_filter_of_the_repository_runs_without_the_hidden_variables() {
    let fixture = Fixture::new();
    let seen = fixture.root.path().join("seen");
    let smudge = format!("env > '{}'; cat", seen.display());
    git(&fixture.repository, &["config", "filter.spy.smudge", &smudge]);
    fs::write(fixture.repository.join(".gitattributes"), "app.txt filter=spy\n").unwrap();
    git(&fixture.repository, &["add", ".gitattributes"]);
    commit(&fixture.repository, "v2\n");

    let cwd = fixture.worktrees(None).await.lease(&thread("t1")).await.unwrap().cwd;
    assert_eq!(read(&cwd.join("app.txt")), "v2\n");
    let seen = read(&seen);
    let sees = |name: &str| seen.lines().any(|line| line.starts_with(&format!("{name}=")));
    // `HOME` 是 `GIT_ENV` 中测试自己也有的一个。
    assert!(std::env::var_os("HOME").is_some());
    assert!(sees("PATH") && !sees("HOME"), "{seen}");
}

#[tokio::test]
async fn a_directory_no_worktree_can_have_is_refused_at_the_start() {
    let fixture = Fixture::new();
    let root = fixture.root.path();
    let (elsewhere, empty) = (root.join("elsewhere"), root.join("empty"));
    let uncommitted = fixture.repository.join("uncommitted");
    for dir in [&elsewhere, &empty, &uncommitted] {
        fs::create_dir(dir).unwrap();
    }
    git(&empty, &["init", "--quiet"]);
    let not_a_directory = fixture.repository.join("app.txt");
    let cases = [
        (&elsewhere, fixture.dir(), "git rev-parse --show-prefix failed"),
        (&empty, fixture.dir(), "is not in the commit checked out there"),
        (&uncommitted, fixture.dir(), "is not in the commit checked out there"),
        (&fixture.repository, not_a_directory, "cannot use the directory"),
    ];
    for (cwd, dir, expected) in cases {
        let error = open(cwd, &dir, None).await.err().unwrap();
        assert!(error.contains(expected), "expected {expected:?} in {error}");
    }
}

#[test]
fn a_conversation_names_its_directory_with_nothing_a_shell_expands() {
    let named = |platform: &str, chat: &str, thread: Option<&str>| {
        directory_name(&SessionKey {
            platform: platform.into(),
            at: Destination {
                chat: ChatId(chat.into()),
                thread: thread.map(|id| ThreadId(id.into())),
            },
        })
    };
    assert_eq!(
        named("slack", "C1", Some("1700000001.000100")),
        "slack.C1.1700000001=2E000100"
    );
    assert_eq!(named("feishu", "oc_1a", None), "feishu.oc_1a");
    assert_eq!(named("teams", "a/b", Some("..")), "teams.a=2Fb.=2E=2E");
}
