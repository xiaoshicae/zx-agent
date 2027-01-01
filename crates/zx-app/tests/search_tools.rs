//! 本机上的 grep、find 与 ls 工具。装了 ripgrep 时用它，否则用系统的 grep 与 find；
//! 断言对两者都成立。

#![cfg(unix)]

use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use zx_app::builtin::executor::{CommandOutput, Executor, LocalExecutor, ShellCommand};
use zx_app::builtin::tools::{FindTool, GrepTool, LsTool};
use zx_core::tools::{Tool, ToolContext, ToolOutput};
use zx_testing::tool_context;

/// 一个小项目：两层深度的源文件、一个点文件，以及一个版本控制目录。
fn project() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::create_dir_all(root.join("src/nested")).unwrap();
    std::fs::create_dir_all(root.join(".git")).unwrap();
    std::fs::write(root.join("src/main.rs"), "fn main() {\n    println!(\"Hello\");\n}\n").unwrap();
    std::fs::write(root.join("src/nested/util.rs"), "pub fn hello() {}\n// a.b and axb\n").unwrap();
    std::fs::write(root.join("README.md"), "hello world\n").unwrap();
    std::fs::write(root.join(".env.example"), "KEY=hello\n").unwrap();
    std::fs::write(root.join(".git/config"), "hello from git\n").unwrap();
    dir
}

/// 没有装 ripgrep 的本机：脚本找不到它，改用系统的程序。
struct WithoutRipgrep;

#[async_trait]
impl Executor for WithoutRipgrep {
    async fn run(&self, command: &ShellCommand<'_>, cancel: &CancellationToken) -> Result<CommandOutput, String> {
        let script = format!("command() {{ return 1; }}; {}", command.command);
        let command = ShellCommand {
            command: &script,
            ..*command
        };
        LocalExecutor::default().run(&command, cancel).await
    }

    async fn read_file(&self, path: &Path, max_bytes: u64) -> Result<Vec<u8>, String> {
        LocalExecutor::default().read_file(path, max_bytes).await
    }

    async fn write_file(&self, path: &Path, contents: Vec<u8>) -> Result<(), String> {
        LocalExecutor::default().write_file(path, contents).await
    }
}

async fn grep(dir: &Path, args: Value) -> Result<ToolOutput, String> {
    GrepTool::default().execute(args, &tool_context(dir)).await
}

async fn find(dir: &Path, args: Value) -> Result<ToolOutput, String> {
    FindTool::default().execute(args, &tool_context(dir)).await
}

async fn ls(dir: &Path, args: Value) -> Result<ToolOutput, String> {
    LsTool::default().execute(args, &tool_context(dir)).await
}

/// 去掉方括号里的说明后的结果行。
fn lines(output: &ToolOutput) -> Vec<&str> {
    output.content.lines().filter(|line| !line.starts_with('[')).collect()
}

#[tokio::test]
async fn grep_returns_matching_lines_with_paths_and_line_numbers() {
    let dir = project();

    let output = grep(dir.path(), json!({"pattern": "hello", "path": "src"}))
        .await
        .unwrap();

    assert_eq!(lines(&output), ["src/nested/util.rs:1:pub fn hello() {}"]);
    let engine = output.details.unwrap()["engine"].as_str().unwrap().to_string();
    assert!(["rg", "grep"].contains(&engine.as_str()), "{engine}");
    if engine == "grep" {
        assert!(
            output.content.contains("ripgrep is not installed"),
            "{}",
            output.content
        );
    }
}

#[tokio::test]
async fn grep_options_change_what_matches() {
    let dir = project();
    let insensitive = grep(
        dir.path(),
        json!({"pattern": "HELLO", "path": "src", "ignoreCase": true}),
    )
    .await
    .unwrap();
    assert_eq!(lines(&insensitive).len(), 2, "{}", insensitive.content);
    let regex = grep(dir.path(), json!({"pattern": "a.b", "path": "src/nested"}))
        .await
        .unwrap();
    assert_eq!(lines(&regex), ["src/nested/util.rs:2:// a.b and axb"]);
    let literal = grep(
        dir.path(),
        json!({"pattern": "a.b", "path": "src/nested/util.rs", "literal": true}),
    )
    .await
    .unwrap();
    assert_eq!(lines(&literal), ["src/nested/util.rs:2:// a.b and axb"]);
    let glob = grep(dir.path(), json!({"pattern": "hello", "glob": "*.md"}))
        .await
        .unwrap();
    assert_eq!(lines(&glob), ["README.md:1:hello world"]);
}

#[tokio::test]
async fn grep_includes_dotfiles_and_skips_version_control() {
    let dir = project();

    let output = grep(dir.path(), json!({"pattern": "hello"})).await.unwrap();

    let mut found = lines(&output);
    found.sort();
    assert_eq!(
        found,
        [
            ".env.example:1:KEY=hello",
            "README.md:1:hello world",
            "src/nested/util.rs:1:pub fn hello() {}"
        ]
    );
}

#[tokio::test]
async fn braces_in_a_glob_match_any_of_their_alternatives() {
    let dir = project();

    let found = find(dir.path(), json!({"pattern": "*.{rs,md}"})).await.unwrap();
    assert_eq!(lines(&found), ["README.md", "src/main.rs", "src/nested/util.rs"]);

    let matches = grep(
        dir.path(),
        json!({"pattern": "hello", "glob": "**/{util.rs,README.md}"}),
    )
    .await
    .unwrap();
    let mut matches = lines(&matches);
    matches.sort();
    assert_eq!(
        matches,
        ["README.md:1:hello world", "src/nested/util.rs:1:pub fn hello() {}"]
    );
}

#[tokio::test]
async fn grep_reports_no_matches_and_errors() {
    let dir = project();
    let none = grep(dir.path(), json!({"pattern": "absent-text"})).await.unwrap();
    assert_eq!(lines(&none), ["No matches found."]);
    let missing = grep(dir.path(), json!({"pattern": "x", "path": "no/such/dir"}))
        .await
        .unwrap_err();
    assert!(!missing.is_empty());
    let invalid = grep(dir.path(), json!({"pattern": "(unclosed"})).await.unwrap_err();
    assert!(!invalid.is_empty());
}

#[tokio::test]
async fn grep_shows_at_most_the_limit() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("many.txt"), "match\n".repeat(10)).unwrap();

    let output = grep(dir.path(), json!({"pattern": "match", "limit": 3})).await.unwrap();

    assert_eq!(lines(&output).len(), 3, "{}", output.content);
    assert!(output.content.contains("more matches exist"), "{}", output.content);
}

#[tokio::test]
async fn grep_notes_more_matches_when_just_over_the_limit() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("many.txt"), "match\n".repeat(5)).unwrap();

    let output = grep(dir.path(), json!({"pattern": "match", "limit": 3})).await.unwrap();

    assert_eq!(lines(&output).len(), 3, "{}", output.content);
    assert!(output.content.contains("more matches exist"), "{}", output.content);
}

#[tokio::test]
async fn hostile_patterns_and_paths_are_searched_for_not_run() {
    let dir = project();
    for value in [
        "$(touch pwned)",
        "`touch pwned`",
        "'; touch pwned; '",
        "-e x; touch pwned",
    ] {
        // 这些搜索是否成功无关紧要，重要的是什么都没有运行。
        let _ = grep(dir.path(), json!({"pattern": value, "path": value})).await;
        let _ = find(dir.path(), json!({"pattern": value, "path": value})).await;
        let _ = ls(dir.path(), json!({"path": value})).await;
        assert!(!dir.path().join("pwned").exists(), "{value:?} ran a command");
    }
}

#[tokio::test]
async fn find_matches_names_at_any_depth_and_paths_with_a_slash() {
    let dir = project();

    let by_name = find(dir.path(), json!({"pattern": "*.rs"})).await.unwrap();
    let by_path = find(dir.path(), json!({"pattern": "src/**/*.rs"})).await.unwrap();
    let in_directory = find(dir.path(), json!({"pattern": "*.rs", "path": "src/nested"}))
        .await
        .unwrap();

    assert_eq!(lines(&by_name), ["src/main.rs", "src/nested/util.rs"]);
    assert_eq!(lines(&by_path), ["src/main.rs", "src/nested/util.rs"]);
    assert_eq!(lines(&in_directory), ["util.rs"]);
}

#[tokio::test]
async fn find_matches_a_name_below_any_number_of_directories() {
    let dir = project();

    let anywhere = find(dir.path(), json!({"pattern": "**/util.rs"})).await.unwrap();
    let below = find(dir.path(), json!({"pattern": "src/**/util.rs"})).await.unwrap();

    assert_eq!(lines(&anywhere), ["src/nested/util.rs"]);
    assert_eq!(lines(&below), ["src/nested/util.rs"]);
}

#[tokio::test]
async fn a_glob_with_directories_may_start_at_the_path_it_is_given_with() {
    let dir = project();
    for (path, glob) in [
        ("src", "nested/*.rs"),
        ("./src", "/nested/*.rs"),
        ("src", "src/nested/*.rs"),
    ] {
        let args = json!({"pattern": "hello", "path": path, "glob": glob});
        let matched = grep(dir.path(), args).await.unwrap();
        assert_eq!(
            lines(&matched),
            ["src/nested/util.rs:1:pub fn hello() {}"],
            "{path} {glob}"
        );
    }
}

#[tokio::test]
async fn grep_finds_the_same_without_ripgrep_and_says_who_searched() {
    let dir = project();
    let tool = GrepTool {
        executor: Arc::new(WithoutRipgrep),
    };
    for (args, expected) in [
        (
            json!({"pattern": "hello", "path": "src"}),
            ["src/nested/util.rs:1:pub fn hello() {}"].as_slice(),
        ),
        (
            json!({"pattern": "HELLO", "ignoreCase": true, "glob": "*.{rs,toml}"}),
            &[
                "src/main.rs:2:    println!(\"Hello\");",
                "src/nested/util.rs:1:pub fn hello() {}",
            ],
        ),
        (
            json!({"pattern": "a.b", "literal": true}),
            &["src/nested/util.rs:2:// a.b and axb"],
        ),
        (json!({"pattern": "from git"}), &["No matches found."]),
    ] {
        let found = tool.execute(args.clone(), &tool_context(dir.path())).await.unwrap();
        let mut found_lines = lines(&found);
        found_lines.sort_unstable();
        assert_eq!(found_lines, expected, "{args}");
        assert_eq!(found.details.as_ref().unwrap()["engine"], "grep");
        assert!(found.content.contains("ripgrep is not installed"), "{}", found.content);
    }
}

#[tokio::test]
async fn a_glob_may_start_at_the_search_directory() {
    let dir = project();

    let found = find(dir.path(), json!({"pattern": "./src/**/*.rs"})).await.unwrap();
    let matched = grep(dir.path(), json!({"pattern": "hello", "glob": "./src/**/*.rs"}))
        .await
        .unwrap();

    assert_eq!(lines(&found), ["src/main.rs", "src/nested/util.rs"]);
    assert_eq!(lines(&matched), ["src/nested/util.rs:1:pub fn hello() {}"]);
}

#[tokio::test]
async fn find_includes_dotfiles_skips_version_control_and_shows_at_most_the_limit() {
    let dir = project();
    let all = find(dir.path(), json!({"pattern": "*"})).await.unwrap();
    assert_eq!(
        lines(&all),
        [".env.example", "README.md", "src/main.rs", "src/nested/util.rs"]
    );
    let limited = find(dir.path(), json!({"pattern": "*", "limit": 2})).await.unwrap();
    assert_eq!(lines(&limited), [".env.example", "README.md"]);
    assert!(limited.content.contains("more files match"), "{}", limited.content);
    let none = find(dir.path(), json!({"pattern": "*.go"})).await.unwrap();
    assert_eq!(lines(&none), ["No files found."]);
    let missing = find(dir.path(), json!({"pattern": "*", "path": "no/such/dir"}))
        .await
        .unwrap_err();
    assert!(!missing.is_empty());
}

/// 一个 git 仓库，`.gitignore` 列出了它的构建目录与日志；每个文件的内容都是一行 `hello`。
fn project_with_ignored_files() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let git = std::process::Command::new("git")
        .args(["init", "-q"])
        .current_dir(dir.path())
        .status();
    assert!(git.unwrap().success());
    std::fs::write(dir.path().join(".gitignore"), "/target/\n*.log\n").unwrap();
    for file in ["src/main.rs", "target/debug/built.rs", "run.log"] {
        let path = dir.path().join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "hello\n").unwrap();
    }
    dir
}

/// 没有 ripgrep 时不应用 `.gitignore`，结果里会这样说明。
#[tokio::test]
async fn find_leaves_out_what_gitignore_lists_whatever_the_glob() {
    let dir = project_with_ignored_files();
    for (glob, expected) in [
        ("*", [".gitignore", "src/main.rs"].as_slice()),
        ("**/*", [".gitignore", "src/main.rs"].as_slice()),
        ("*.log", ["No files found."].as_slice()),
        ("target/**", ["No files found."].as_slice()),
    ] {
        let found = find(dir.path(), json!({"pattern": glob})).await.unwrap();
        if found.details.as_ref().is_some_and(|details| details["engine"] == "rg") {
            assert_eq!(lines(&found), expected, "{glob}");
        }
    }
    let inside = find(dir.path(), json!({"pattern": "*", "path": "target"}))
        .await
        .unwrap();
    assert_eq!(lines(&inside), ["debug/built.rs"]);
}

/// 没有 ripgrep 时不应用 `.gitignore`，结果里会这样说明。
#[tokio::test]
async fn grep_with_a_glob_for_everything_leaves_out_what_gitignore_lists() {
    let dir = project_with_ignored_files();
    for glob in ["*", "**", "**/*"] {
        let found = grep(dir.path(), json!({"pattern": "hello", "glob": glob}))
            .await
            .unwrap();
        if found.details.as_ref().is_some_and(|details| details["engine"] == "rg") {
            assert_eq!(lines(&found), ["src/main.rs:1:hello"], "{glob}");
        }
    }
}

#[tokio::test]
async fn ls_lists_entries_with_directories_marked() {
    let dir = project();

    let output = ls(dir.path(), json!({})).await.unwrap();

    assert_eq!(lines(&output), [".env.example", ".git/", "README.md", "src/"]);
    let limited = ls(dir.path(), json!({"path": "src", "limit": 1})).await.unwrap();
    assert_eq!(lines(&limited), ["main.rs"]);
    assert!(limited.content.contains("more entries exist"), "{}", limited.content);
    std::fs::create_dir(dir.path().join("empty")).unwrap();
    assert_eq!(
        ls(dir.path(), json!({"path": "empty"})).await.unwrap().content,
        "(empty directory)"
    );
    assert!(ls(dir.path(), json!({"path": "missing"})).await.is_err());
}

#[tokio::test]
async fn ls_says_how_many_entries_it_shows_when_the_output_is_cut() {
    let dir = tempfile::tempdir().unwrap();
    // 内容超过一个结果能容纳的量，而条目数少于上限。
    for n in 0..1000 {
        std::fs::write(dir.path().join(format!("{n:04}-{}", "x".repeat(60))), "").unwrap();
    }

    let output = ls(dir.path(), json!({"limit": 2000})).await.unwrap();

    let shown = lines(&output).len();
    assert!(shown < 1000, "{shown}");
    assert!(
        output.content.contains(&format!("showing the first {shown}")),
        "{}",
        output.content.lines().last().unwrap_or_default()
    );
}

#[tokio::test]
async fn long_matching_lines_are_truncated() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("min.js"), format!("needle{}\n", "x".repeat(5000))).unwrap();

    let output = grep(dir.path(), json!({"pattern": "needle"})).await.unwrap();

    let line = output.content.lines().next().unwrap();
    assert!(line.ends_with(" [line truncated]"), "{line}");
    assert!(line.len() < 600, "{}", line.len());
    assert!(
        output.content.contains("[long lines were truncated]"),
        "{}",
        output.content
    );
}

#[tokio::test]
async fn a_cancelled_search_reports_the_cancellation() {
    let dir = project();
    let cancel = CancellationToken::new();
    cancel.cancel();
    let ctx = ToolContext::new(dir.path().to_path_buf(), cancel);

    let error = GrepTool::default()
        .execute(json!({"pattern": "hello"}), &ctx)
        .await
        .unwrap_err();

    assert!(error.contains("cancelled"), "{error}");
}
