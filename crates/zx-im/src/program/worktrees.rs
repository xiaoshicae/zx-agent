//! im.toml 的 `[worktrees]`：每个对话在自己的 git worktree 里工作（[`Worktrees`]），
//! 以及告诉 agent 怎么用它的提示词段落。没有这一段时，这里的函数什么都不做。

use std::num::NonZeroU32;
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use zx_app::{Application, SessionPlace};
use zx_util::fs::create_private_dir;

use super::config_file::WorktreesSection;
use super::{SERVER_AGENT, build_agent};
use crate::Worktrees;

const WORKTREE_SECTION: &str = "worktree";
const SECS_PER_DAY: u64 = 24 * 60 * 60;

/// `app`，加上告诉 agent 怎么用它的 worktree 的提示词段落。段落写出目录的真实路径，所以先创建目录。
pub(super) fn explain(section: Option<&WorktreesSection>, app: Application) -> Result<Application> {
    let Some(section) = section else {
        return Ok(app);
    };
    let dir = &section.dir;
    // 启动时的两次少量同步读写。
    let dir = create_private_dir(dir)
        .and_then(|()| dir.canonicalize())
        .with_context(|| format!("[worktrees]: cannot use the directory {}", dir.display()))?;
    Ok(app.add_prompt_section(WORKTREE_SECTION, &prompt(&dir, section.max_age_days())))
}

/// 提示词段落：worktree 在 `dir` 下，`days` 天没有人说话后删掉。
///
/// 写成“工作目录在其中时”：所有会话共用这一段，而用上 worktree 之前开始的会话仍在共用的工作目录里。
fn prompt(dir: &Path, days: Option<NonZeroU32>) -> String {
    let mut prompt = format!(
        "When your working directory is under {}, it is a git worktree of this conversation's own; other conversations \
         work on the same repository in theirs. It starts on the commit that was checked out in the repository, on no \
         branch, and without the files git ignores, such as installed dependencies. Fetch when you need the latest \
         code, and create a branch before you commit. Do not use git stash: all worktrees share it.",
        dir.display()
    );
    if let Some(days) = days {
        prompt.push_str(&format!(
            " When nobody has written here for {days} days it is deleted, unless it has uncommitted changes, and made \
             anew when the conversation goes on, again on no branch. So check git status before you go on with earlier \
             work; your branches are still in the repository."
        ));
    }
    prompt
}

/// 各对话的 worktree，建自新会话的工作目录所在的仓库。
///
/// `app` 的命令在隔离环境里执行时失败：那里只有会话的工作目录，而 worktree 的 git 数据在仓库里。
/// 其余同 [`Worktrees::open`]。
pub(super) async fn open(
    section: Option<&WorktreesSection>,
    app: &Application,
    place: &SessionPlace,
) -> Result<Option<Worktrees>> {
    let Some(section) = section else {
        return Ok(None);
    };
    // 只问它的设置，不准备会话：命令在容器里执行时，在启动容器之前就拒绝。
    let agent = build_agent(app, SERVER_AGENT.name(), place)?;
    ensure!(
        !agent.isolates_commands(),
        "[worktrees] needs commands to run on this machine (execution = \"local\" in config.toml): an isolated environment sees only the working directory, and the git data of a worktree is in the repository"
    );
    let max_age = section
        .max_age_days()
        .map(|days| Duration::from_secs(u64::from(days.get()) * SECS_PER_DAY));
    let cwd = agent.new_session_cwd(None)?;
    Worktrees::open(&cwd, &section.dir, max_age, agent.hidden_env().to_vec())
        .await
        .map(Some)
        .map_err(|error| anyhow::anyhow!("[worktrees]: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_agent_is_told_where_its_worktree_is_and_when_it_goes() {
        let dir = Path::new("/data/worktrees");
        let kept = prompt(dir, None);
        assert!(
            kept.starts_with("When your working directory is under /data/worktrees, it is a git worktree"),
            "{kept}"
        );
        assert!(!kept.contains("deleted"), "{kept}");
        let expiring = prompt(dir, NonZeroU32::new(14));
        assert!(
            expiring.contains("nobody has written here for 14 days it is deleted"),
            "{expiring}"
        );
    }
}
