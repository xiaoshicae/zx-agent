//! 每个对话自己的 git worktree，让同时改一个仓库的几个对话互不影响。
//!
//! 对话第一次打开会话时建它的 worktree，停在仓库当时检出的提交上；拉取最新代码与建分支由 agent
//! 自己做。过期且没有要留的东西时删掉（[`sweep`]），对话再继续时在原路径重建。

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use tokio::process::Command;
use tokio::sync::{OwnedRwLockReadGuard, RwLock};
use zx_util::fs::create_private_dir;
use zx_util::sync::lock;
use zx_util::text::clip;

use super::{ServerEvent, SessionKey, Shared};
use crate::files::{blocking, segment};

/// 目录里放正在建的（[`Place::new`]）与正在删的（[`Place::old`]）的子目录。
/// 对话的目录名都不以 `.` 开头。
const NEW: &str = ".new";
const OLD: &str = ".old";
/// 一条 git 命令的时限：检出一个大仓库可能要几分钟，更久多半是卡住了。
const GIT_TIMEOUT: Duration = Duration::from_secs(5 * 60);
/// 多久找一遍过期的 worktree：期限以天计，差一小时没有关系。
const SWEEP_INTERVAL: Duration = Duration::from_secs(60 * 60);
/// 错误最多引用多少字符的 git 输出：错误会发进聊天，而 git 可能为每个文件报一行。
const MAX_QUOTED_CHARS: usize = 1000;

/// 给每个对话一个自己的 git worktree，新会话在其中工作
/// （[`ServerConfig::worktrees`](super::ServerConfig::worktrees)）。
///
/// - 对话第一次打开会话时建，停在仓库当时检出的提交上，不在任何分支上；仓库忽略的文件不在其中。
///   一个线程或私聊一个，`/new` 之后仍用原来的。
/// - 超过期限没有打开过其中的会话时删掉，连同被忽略的文件；对话再继续时在原路径重建。
///   有只此一份的东西时不删：未提交的改动、不在任何分支或标签上的提交、检出的子模块；用
///   `git worktree lock` 锁住的也不删。
/// - 为此运行的 git 看不到凭据的变量，不运行仓库的 hook；仓库配置的 filter（例如 Git LFS）照常运行。
///
/// 目录由一个服务端独用，只放一个仓库的 worktree：几个服务端共用时，它们在同一个线程里会用到同一个
/// worktree。
pub struct Worktrees {
    /// 服务端的工作目录：worktree 建自它所在的仓库。
    cwd: PathBuf,
    /// `cwd` 在仓库里的位置，会话在 worktree 里的同一位置工作；`cwd` 是仓库的根目录时为空。
    prefix: PathBuf,
    /// 放 worktree 的目录，真实路径。
    dir: PathBuf,
    /// 多久没有打开过其中的会话算过期；`None` 时从不过期。
    max_age: Option<Duration>,
    git: Git,
    /// 每个对话的 worktree 一把锁：对话持有会话期间拿着读锁，删它要拿到写锁。
    /// 数量与机器人参与过的对话数相同。
    locks: Mutex<HashMap<SessionKey, Arc<RwLock<()>>>>,
}

/// 对话正用着它的 worktree：期间不删。
pub(super) struct Lease {
    /// 会话在其中工作的目录。
    pub(super) cwd: PathBuf,
    _in_use: OwnedRwLockReadGuard<()>,
}

impl Worktrees {
    /// 在 `dir`（缺少时创建，只有本用户能读）里为每个对话建 `cwd` 所在仓库的 worktree；超过 `max_age`
    /// 没有打开过其中的会话时删掉它，`None` 时从不删。`hidden_env` 是 git 不能看到的变量，
    /// 例如 agent 的凭据（[`ConfiguredAgent::hidden_env`](zx_app::ConfiguredAgent::hidden_env)）。
    ///
    /// `dir` 不能用、不能运行 git、`cwd` 不在仓库里，或不在仓库当前检出的提交里时失败。
    pub async fn open(
        cwd: &Path,
        dir: &Path,
        max_age: Option<Duration>,
        hidden_env: Vec<String>,
    ) -> Result<Self, String> {
        // 启动时的几次少量同步读写。
        let unusable = |error| format!("cannot use the directory {}: {error}", dir.display());
        create_private_dir(dir).map_err(unusable)?;
        let dir = dir.canonicalize().map_err(unusable)?;
        for inside in [NEW, OLD] {
            create_private_dir(&dir.join(inside)).map_err(unusable)?;
        }
        let git = Git { hidden_env };
        let prefix = git
            .run(cwd, &["rev-parse", "--show-prefix"], &[])
            .await
            .map_err(|error| format!("the working directory {}: {error}", cwd.display()))?;
        // 还没有提交的仓库、没有提交过的子目录：建出的 worktree 里都不会有这个目录。
        git.run(cwd, &["rev-parse", "--verify", "HEAD:./"], &[])
            .await
            .map_err(|error| {
                format!(
                    "the working directory {} is not in the commit checked out there: {error}",
                    cwd.display()
                )
            })?;
        Ok(Self {
            cwd: cwd.to_path_buf(),
            prefix: prefix.into(),
            dir,
            max_age,
            git,
            locks: Mutex::default(),
        })
    }

    /// 放 worktree 的目录，真实路径：告诉 agent 怎么用 worktree 的提示词要写它。
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// `cwd` 是否在对话 `key` 的 worktree 里。
    pub(super) fn holds(&self, key: &SessionKey, cwd: &Path) -> bool {
        cwd.starts_with(self.place(key).path)
    }

    /// 用起对话 `key` 的 worktree，没有时先建好；期限从现在重新算起。正在删它时等它删完。
    pub(super) async fn lease(&self, key: &SessionKey) -> Result<Lease, String> {
        let in_use = self.lock_of(key).read_owned().await;
        let place = self.place(key);
        match place.on_disk(Place::last_used).await? {
            Some(_) => place.on_disk(Place::touch).await?,
            None => self
                .make(&place)
                .await
                .map_err(|error| format!("cannot make the worktree {}: {error}", place.path.display()))?,
        }
        Ok(Lease {
            // 逐段拼成，末尾不带分隔符。
            cwd: place.path.join(&self.prefix).components().collect(),
            _in_use: in_use,
        })
    }

    /// 在 `place` 建一个新的 worktree，停在仓库当前检出的提交上。
    async fn make(&self, place: &Place) -> Result<(), String> {
        place.on_disk(|place| remove_dir(&place.new)).await?;
        // 登记与检出分成两条命令：`worktree add` 检出时另起一个进程，停机或超时杀不到它，它会接着写。
        // `-f` 两次：上次中断时登记还在，而且可能锁着。
        let register = ["worktree", "add", "--quiet", "-f", "-f", "--detach", "--no-checkout"];
        self.git.run(&self.cwd, &register, &[&place.new]).await?;
        let check_out = ["reset", "--quiet", "--hard", "--no-recurse-submodules"];
        self.git.run(&place.new, &check_out, &[]).await?;
        // 目录被人手工删掉时，`path` 的登记还在：这里同样顶替它。
        let publish = ["worktree", "move", "-f", "-f"];
        self.git.run(&self.cwd, &publish, &[&place.new, &place.path]).await?;
        Ok(())
    }

    /// 删掉对话 `key` 的 worktree，如果它过期、没有对话在用、也没有要留的东西；返回它的路径。
    async fn remove_expired(&self, key: &SessionKey) -> Result<Option<PathBuf>, String> {
        let Ok(_alone) = self.lock_of(key).try_write_owned() else {
            return Ok(None);
        };
        let place = self.place(key);
        // 先前中断的，或有文件删不掉的。
        place.on_disk(Place::clear).await?;
        let Some(used) = place.on_disk(Place::last_used).await? else {
            return Ok(None);
        };
        // 时钟往回拨过、`used` 在将来的不算过期。
        let expired = self
            .max_age
            .is_some_and(|max_age| used.elapsed().is_ok_and(|age| age > max_age));
        if !expired || self.worth_keeping(&place.path).await? {
            return Ok(None);
        }
        place.on_disk(Place::retire).await?;
        // 去掉登记：留着它，别处就不能检出它停在的分支。
        let unregister = ["worktree", "remove", "-f", "-f"];
        self.git.run(&self.cwd, &unregister, &[&place.path]).await?;
        place.on_disk(Place::clear).await?;
        Ok(Some(place.path))
    }

    /// `worktree` 是否要留着：里面有只此一份的东西，删掉就没有了，或者它被锁住。
    async fn worth_keeping(&self, worktree: &Path) -> Result<bool, String> {
        // 写明两个选项：git 的配置可以让 status 不提未跟踪的文件与子模块。
        let status = [
            "status",
            "--porcelain",
            "--untracked-files=normal",
            "--ignore-submodules=none",
        ];
        if !self.git.run(worktree, &status, &[]).await?.is_empty() {
            return Ok(true);
        }
        // 在游离的 HEAD 上提交过、又没有建分支的，git 自己删 worktree 时不会拦。
        let containing = [
            "for-each-ref",
            "--count=1",
            "--contains=HEAD",
            "refs/heads",
            "refs/remotes",
            "refs/tags",
        ];
        if self.git.run(worktree, &containing, &[]).await?.is_empty() {
            return Ok(true);
        }
        // 检出的子模块把提交存在 worktree 自己的 git 目录的 `modules` 里；锁住它的是那里的 `locked`。
        let inside = ["rev-parse", "--git-path", "modules", "--git-path", "locked"];
        let paths = self.git.run(worktree, &inside, &[]).await?;
        Ok(paths.lines().any(|path| worktree.join(path).exists()))
    }

    fn place(&self, key: &SessionKey) -> Place {
        let name = directory_name(key);
        Place {
            path: self.dir.join(&name),
            new: self.dir.join(NEW).join(&name),
            old: self.dir.join(OLD).join(&name),
        }
    }

    fn lock_of(&self, key: &SessionKey) -> Arc<RwLock<()>> {
        Arc::clone(lock(&self.locks).entry(key.clone()).or_default())
    }
}

/// 对话 `key` 的 worktree 的目录名：各部分编码后（[`segment`]，因而不含 `.`）以 `.` 相连。
/// 转义用 `=` 而不是 `%`，shell 对它原样保留：命令开头进入工作目录的 `cd` 只有这样写才不必审批。
fn directory_name(key: &SessionKey) -> String {
    let thread = key.at.thread.as_ref().map(|thread| thread.0.as_str());
    let parts = [key.platform.as_str(), key.at.chat.0.as_str()]
        .into_iter()
        .chain(thread);
    let encoded: Vec<String> = parts.map(|part| segment(part).replace('%', "=")).collect();
    encoded.join(".")
}

/// 一个对话的 worktree 在磁盘上的位置。除 [`on_disk`](Self::on_disk) 外的方法都是同步的文件操作，
/// 经它调用。
#[derive(Clone)]
struct Place {
    /// 建好的 worktree：在这里的总是完整的。
    path: PathBuf,
    /// 正在建的，建好后移到 `path`；中断后留下的可以清掉。
    new: PathBuf,
    /// 从 `path` 移来、正在删的：里面没有要留的东西。与 `new` 分开，有文件删不掉时也不妨碍重建。
    old: PathBuf,
}

impl Place {
    /// 在运行时之外对这个位置执行 `work`。
    async fn on_disk<T: Send + 'static>(
        &self,
        work: impl FnOnce(&Self) -> Result<T, String> + Send + 'static,
    ) -> Result<T, String> {
        let place = self.clone();
        blocking("worktrees", move || work(&place)).await
    }

    /// 上次用到 worktree 是什么时候；没有建好的 worktree 时为 `None`。
    fn last_used(&self) -> Result<Option<SystemTime>, String> {
        let path = self.path.display();
        if !self
            .path
            .try_exists()
            .map_err(|error| format!("cannot look at {path}: {error}"))?
        {
            return Ok(None);
        }
        fs::metadata(self.git_file())
            .and_then(|file| file.modified())
            .map(Some)
            .map_err(|error| format!("{path} is not a git worktree: {error}"))
    }

    /// 记下现在用到了 worktree。
    fn touch(&self) -> Result<(), String> {
        let file = self.git_file();
        File::options()
            .write(true)
            .open(&file)
            .and_then(|open| open.set_modified(SystemTime::now()))
            .map_err(|error| format!("cannot set the time of {}: {error}", file.display()))
    }

    /// worktree 里指向仓库的 `.git` 文件。git 建好之后不再改它，所以用它的修改时间记上次用到的时间。
    fn git_file(&self) -> PathBuf {
        self.path.join(".git")
    }

    /// 把 worktree 移到 `old`：一次改名，中断时它要么还完整，要么已是可以清掉的。
    fn retire(&self) -> Result<(), String> {
        fs::rename(&self.path, &self.old).map_err(|error| format!("cannot move {}: {error}", self.path.display()))
    }

    /// 清掉没建成的与没删完的。
    fn clear(&self) -> Result<(), String> {
        remove_dir(&self.new)?;
        remove_dir(&self.old)
    }
}

/// 删除目录 `dir` 与其中的一切；不存在的视为已删除。
fn remove_dir(dir: &Path) -> Result<(), String> {
    match fs::remove_dir_all(dir) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("cannot remove {}: {error}", dir.display())),
    }
}

/// 如何运行 git。
struct Git {
    hidden_env: Vec<String>,
}

impl Git {
    /// 在 `at` 中运行 `git <args> <paths>` 的输出，去掉末尾的换行。不能运行、失败，或超过
    /// [`GIT_TIMEOUT`]（随即杀掉它）时返回错误。
    async fn run(&self, at: &Path, args: &[&str], paths: &[&Path]) -> Result<String, String> {
        let mut command = Command::new("git");
        command
            // agent 能改写仓库的 hook 与 fsmonitor 程序：在这里运行它们就绕过了审批。
            .args(["-c", "core.hooksPath=/dev/null", "-c", "core.fsmonitor=false"])
            .args(args)
            .args(paths)
            .current_dir(at)
            .stdin(Stdio::null())
            .kill_on_drop(true);
        for name in &self.hidden_env {
            command.env_remove(name);
        }
        // 在自己的进程组里，这样终端发给前台进程组的信号只到达服务端，由它决定停止什么。
        #[cfg(unix)]
        command.process_group(0);
        let shown = format!("git {}", args.join(" "));
        let output = match tokio::time::timeout(GIT_TIMEOUT, command.output()).await {
            Ok(Ok(output)) => output,
            Ok(Err(error)) => return Err(format!("cannot run git: {error}")),
            Err(_) => return Err(format!("{shown} took longer than {GIT_TIMEOUT:?}")),
        };
        if !output.status.success() {
            let said = String::from_utf8_lossy(&output.stderr);
            return Err(format!("{shown} failed: {}", clip(said.trim(), MAX_QUOTED_CHARS)));
        }
        let printed = String::from_utf8_lossy(&output.stdout);
        Ok(printed.trim_end_matches('\n').to_string())
    }
}

/// 每隔 [`SWEEP_INTERVAL`] 删掉过期的 worktree，第一次在启动时。不会自己结束，由服务端停止时中止：
/// 正在删的目录仍会删完，进程退出前等它；其余的下次再删。没有 worktree 时立即返回。
///
/// 只看机器人参与过的对话的 worktree：同一目录里的其他东西不是服务端的。
pub(super) async fn sweep(shared: Arc<Shared>) {
    let Some(worktrees) = &shared.config.worktrees else {
        return;
    };
    let mut due = tokio::time::interval(SWEEP_INTERVAL);
    loop {
        due.tick().await;
        for key in shared.conversations() {
            match worktrees.remove_expired(&key).await {
                Ok(None) => {}
                Ok(Some(path)) => shared.sink.emit(&ServerEvent::WorktreeRemoved { key, path }),
                Err(error) => shared.failed(Some(&key), format!("cannot remove an expired worktree: {error}")),
            }
        }
    }
}

#[cfg(test)]
mod tests;
