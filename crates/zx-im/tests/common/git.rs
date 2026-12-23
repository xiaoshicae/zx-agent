//! 测试自己的 git 仓库。`im_server`、`im_cli` 与 `Worktrees` 的单元测试各自经 `#[path]` 引入。

use std::path::{Path, PathBuf};
use std::process::Command;

/// 让 git 去用别处的仓库或开发者的配置的变量。从某个仓库的 hook 里运行测试时，前几个指向那个仓库。
pub(crate) const GIT_ENV: [&str; 7] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_COMMON_DIR",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "HOME",
    "XDG_CONFIG_HOME",
];

/// 在 `at` 中运行 `git <args>` 的输出，去掉两端的空白；它失败时测试失败。
pub(crate) fn git(at: &Path, args: &[&str]) -> String {
    let mut command = Command::new("git");
    command.args(args).current_dir(at).env("GIT_CONFIG_NOSYSTEM", "1");
    for name in GIT_ENV {
        command.env_remove(name);
    }
    let output = command.output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "git {args:?} in {}: {stderr}", at.display());
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

/// 在 `at` 建一个仓库，分支 `main` 上有一个提交，含 `files`（路径与内容）；返回它的真实路径。
pub(crate) fn repository(at: &Path, files: &[(&str, &str)]) -> PathBuf {
    std::fs::create_dir_all(at).unwrap();
    git(at, &["init", "--quiet", "--initial-branch=main"]);
    for (key, value) in [
        ("user.name", "Test"),
        ("user.email", "test@example.com"),
        ("commit.gpgsign", "false"),
    ] {
        git(at, &["config", key, value]);
    }
    for (path, text) in files {
        let path = at.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
    git(at, &["add", "--all"]);
    git(at, &["commit", "--quiet", "--message=first"]);
    at.canonicalize().unwrap()
}
