//! `find` 工具：用 `rg --files` 或 POSIX find 找出匹配 glob 的文件路径。

use std::sync::Arc;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use zx_core::tools::{Effects, ExecutionMode, Tool, ToolContext, ToolOutput};

use super::{
    VCS_DIRECTORIES, WITHOUT_DOT_SLASH, Wording, alternatives, bracket_len, choose_engine, finish, first_lines,
    glob_of, limit_or, quote, ripgrep_excludes, search, search_path,
};
use crate::builtin::ai::ToolDef;
use crate::builtin::executor::{Executor, LocalExecutor};
use crate::builtin::tools::parse_args;

/// 默认显示的路径数（pi: find 的 `DEFAULT_LIMIT`）。
const DEFAULT_LIMIT: usize = 1000;
/// 在 glob 中表示任意层目录，包括零层。
const ANY_DEPTH: &str = "**/";
/// 在 glob 末尾表示它前面那个目录下的一切。
const EVERYTHING_BELOW: &str = "**";

/// 查找路径匹配 glob 的文件。
pub struct FindTool {
    /// 搜索在哪里运行，因而它不能看到什么：在本机上是 [`LocalExecutor::hidden_env`] 中的变量。
    /// 默认为本机，不隐藏任何东西。
    pub executor: Arc<dyn Executor>,
}

impl Default for FindTool {
    fn default() -> Self {
        Self {
            executor: Arc::new(LocalExecutor::default()),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Args {
    pattern: String,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    limit: Option<usize>,
}

impl Args {
    /// 检查过的调用参数，以及调用最多显示的路径数。
    fn parse(args: &Value) -> Result<(Self, usize), String> {
        let args: Self = parse_args(args)?;
        if glob_of(&args.pattern).is_empty() {
            return Err("pattern is empty".into());
        }
        let limit = limit_or(args.limit, DEFAULT_LIMIT)?;
        Ok((args, limit))
    }

    /// 在搜索目录中运行的 shell 脚本：装有 `rg --files` 时用它，否则用 `find`，排序，最多
    /// `limit + 1` 个路径。环境中的 `CDPATH` 会让带相对路径的 `cd` 跳到别处，并打印出跳到了哪里。
    fn script(&self, limit: usize) -> Result<String, String> {
        let directory = quote(search_path(self.path.as_deref()));
        let glob = glob_of(&self.pattern);
        Ok(format!(
            "unset CDPATH; cd -- {directory} || exit 2; {} | LC_ALL=C sort | {}",
            choose_engine(&ripgrep(glob), "find", &posix_find(glob)?),
            first_lines(limit)
        ))
    }
}

/// 用 `rg --files` 找出 `glob` 匹配的路径。
fn ripgrep(glob: &str) -> String {
    format!(
        "rg --no-config --files --hidden --color=never --glob {} {}",
        quote(glob),
        ripgrep_excludes()
    )
}

/// 用 POSIX find 找出 `glob` 匹配的路径，按 ripgrep 的方式打印，不带 `./`。
fn posix_find(glob: &str) -> Result<String, String> {
    let globs = alternatives(glob)?;
    // find 把不含斜杠的模式与文件名匹配。它的 `-path` 会让 `*` 也匹配 `/`，
    // 所以含斜杠的模式改为事后逐个路径匹配，与管道中的 sed 一样按字节读取。
    let (test, filter) = if glob.contains('/') {
        let regexes: Vec<String> = globs.iter().map(|glob| path_regex(glob)).collect();
        (
            String::new(),
            format!(" | LC_ALL=C grep -E {}", quote(&regexes.join("|"))),
        )
    } else {
        (format!("{} ", any_name(&globs)), String::new())
    };
    let prune = any_name(&VCS_DIRECTORIES);
    Ok(format!(
        "find . {prune} -prune -o {test}-type f -print | {WITHOUT_DOT_SLASH}{filter}"
    ))
}

/// find 的条件：名字匹配 `globs` 中的任一个。
fn any_name(globs: &[impl AsRef<str>]) -> String {
    let names: Vec<String> = globs
        .iter()
        .map(|glob| format!("-name {}", quote(glob.as_ref())))
        .collect();
    format!("\\( {} \\)", names.join(" -o "))
}

/// 从搜索目录起、`glob` 按 ripgrep 的方式所匹配路径的扩展正则表达式：`*` 与 `?` 不跨出一个名字，
/// 方括号表达式匹配集合中的一个字符（`[!…]` 匹配集合外的），[`ANY_DEPTH`] 表示任意层目录，末尾的
/// [`EVERYTHING_BELOW`] 表示其下的一切，`\` 让下一个字符按字面处理。
fn path_regex(glob: &str) -> String {
    let mut regex = String::from("^");
    let mut rest = glob;
    // `rest` 是否位于一个名字的开头：glob 的开头以及 `/` 之后。
    let mut name_starts = true;
    while let Some(next) = rest.chars().next() {
        let (piece, taken) = if name_starts && rest.starts_with(ANY_DEPTH) {
            ("(.*/)?".to_string(), ANY_DEPTH.len())
        } else if name_starts && rest == EVERYTHING_BELOW {
            (".*".to_string(), EVERYTHING_BELOW.len())
        } else {
            match next {
                '*' => ("[^/]*".to_string(), 1),
                '?' => ("[^/]".to_string(), 1),
                '[' => bracket(rest).unwrap_or_else(|| (plain('['), 1)),
                '\\' => rest[1..]
                    .chars()
                    .next()
                    .map_or((plain('\\'), 1), |escaped| (plain(escaped), 1 + escaped.len_utf8())),
                other => (plain(other), other.len_utf8()),
            }
        };
        name_starts = rest[..taken].ends_with('/');
        regex.push_str(&piece);
        rest = &rest[taken..];
    }
    regex.push('$');
    regex
}

/// `glob` 开头的方括号表达式转成的正则表达式及其长度；没有闭合时为 `None`。
fn bracket(glob: &str) -> Option<(String, usize)> {
    let len = bracket_len(glob)?;
    let regex = match glob[..len].strip_prefix("[!") {
        Some(others) => format!("[^{others}"),
        None => glob[..len].to_string(),
    };
    Some((regex, len))
}

/// 只匹配 `character` 本身的正则表达式。
fn plain(character: char) -> String {
    if "^.[$()|*+?{\\".contains(character) {
        format!("\\{character}")
    } else {
        character.to_string()
    }
}

#[async_trait]
impl Tool for FindTool {
    fn name(&self) -> &str {
        crate::builtin::tools::FIND
    }

    fn definition(&self) -> ToolDef {
        ToolDef {
            name: crate::builtin::tools::FIND.to_string(),
            description: format!(
                "Find files by glob, such as '*.rs', '**/*.json' or 'src/**/*.spec.ts'; returns paths relative to the \
                 searched directory, sorted. A pattern without '/' matches file names at any depth. Respects .gitignore \
                 when ripgrep is installed. Shows at most {DEFAULT_LIMIT} paths by default. Read-only."
            ),
            parameters: json!({
                "type": "object",
                "properties": {
                    "pattern": { "type": "string", "description": "Glob for the file paths" },
                    "path": { "type": "string", "description": "Directory to search (default: working directory)" },
                    "limit": { "type": "integer", "minimum": 1, "description": format!("Most paths to show (default: {DEFAULT_LIMIT})") }
                },
                "required": ["pattern"],
                "additionalProperties": false
            }),
        }
    }

    fn execution_mode(&self) -> ExecutionMode {
        self.executor.execution_mode()
    }

    fn effects(&self) -> Effects {
        Effects::ReadOnly
    }

    fn validate_arguments(&self, args: &Value) -> Result<(), String> {
        Args::parse(args).map(|_| ())
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput, String> {
        let (args, limit) = Args::parse(&args)?;
        let searched = search(self.executor.as_ref(), &args.script(limit)?, ctx).await?;
        finish(
            &searched,
            limit,
            Wording {
                empty: "No files found.",
                more: "more files match",
                advice: "narrow the pattern or path, or raise limit",
                long_lines: "long paths were truncated",
                also_not_applied: None,
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn find_matches_a_glob_with_a_slash_against_the_whole_path() {
        let script = |pattern: &str| {
            let (args, _) = Args::parse(&json!({"pattern": pattern})).unwrap();
            args.script(10).unwrap()
        };
        assert!(script("*.rs").contains("-name '*.rs'"));
        assert!(script("src/**/*.ts").contains(r"grep -E '^src/(.*/)?[^/]*\.ts$'"));
    }

    #[test]
    fn a_glob_that_starts_at_the_search_directory_reaches_both_programs_without_the_dot() {
        let (args, _) = Args::parse(&json!({"pattern": "./a/*.txt"})).unwrap();
        let script = args.script(10).unwrap();
        assert!(script.contains("--glob 'a/*.txt'"), "{script}");
        assert!(script.contains(r"grep -E '^a/[^/]*\.txt$'"), "{script}");
    }

    #[test]
    fn the_regex_of_a_glob_takes_its_other_characters_as_they_are() {
        assert_eq!(path_regex(r"a.b/c+(1)/\*[x"), r"^a\.b/c\+\(1\)/\*\[x$");
    }

    /// 在含有 `files` 的目录中，POSIX find 对 `glob` 打印的路径，已排序。
    #[cfg(unix)]
    fn found_by_find(files: &[&str], glob: &str) -> Vec<String> {
        let dir = tempfile::tempdir().unwrap();
        for file in files {
            let path = dir.path().join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "").unwrap();
        }
        let output = std::process::Command::new("sh")
            .args(["-c", &format!("{} | LC_ALL=C sort", posix_find(glob).unwrap())])
            .current_dir(dir.path())
            .output()
            .unwrap();
        assert!(output.stderr.is_empty(), "{output:?}");
        String::from_utf8(output.stdout)
            .unwrap()
            .lines()
            .map(String::from)
            .collect()
    }

    #[cfg(unix)]
    #[test]
    fn find_matches_a_name_under_any_number_of_directories() {
        let files = ["b.txt", "a/b.txt", "a/x/b.txt", "a/x/c.txt", "z/b.txt"];
        assert_eq!(
            found_by_find(&files, "**/b.txt"),
            ["a/b.txt", "a/x/b.txt", "b.txt", "z/b.txt"]
        );
        assert_eq!(found_by_find(&files, "a/**/b.txt"), ["a/b.txt", "a/x/b.txt"]);
        assert_eq!(found_by_find(&files, "a/**/x/**/*.txt"), ["a/x/b.txt", "a/x/c.txt"]);
        assert_eq!(found_by_find(&files, "**/**/c.txt"), ["a/x/c.txt"]);
    }

    #[cfg(unix)]
    #[test]
    fn a_star_in_a_path_stays_within_one_name_as_with_ripgrep() {
        let files = ["src/a.ts", "src/x/b.ts", "pkg/src/c.ts"];
        assert_eq!(found_by_find(&files, "src/*.ts"), ["src/a.ts"]);
        assert_eq!(found_by_find(&files, "src/?.ts"), ["src/a.ts"]);
    }

    #[cfg(unix)]
    #[test]
    fn a_final_any_depth_takes_everything_below() {
        let files = ["src/a.ts", "src/x/b.ts", "top.ts"];
        assert_eq!(found_by_find(&files, "src/**"), ["src/a.ts", "src/x/b.ts"]);
    }

    #[cfg(unix)]
    #[test]
    fn a_bracket_expression_is_one_character_of_its_set_or_of_the_others() {
        let files = ["d/a1.txt", "d/b1.txt", "d/x1.txt"];
        assert_eq!(found_by_find(&files, "d/[ab]1.txt"), ["d/a1.txt", "d/b1.txt"]);
        assert_eq!(found_by_find(&files, "d/[!ab]1.txt"), ["d/x1.txt"]);
    }

    #[cfg(unix)]
    #[test]
    fn braces_match_any_of_their_alternatives_as_with_ripgrep() {
        let files = ["src/a.ts", "src/b.tsx", "src/x/c.js", "tests/d.ts"];
        assert_eq!(
            found_by_find(&files, "*.{ts,tsx}"),
            ["src/a.ts", "src/b.tsx", "tests/d.ts"]
        );
        assert_eq!(
            found_by_find(&files, "{src,tests}/*.{ts,js}"),
            ["src/a.ts", "tests/d.ts"]
        );
        assert_eq!(found_by_find(&files, "src/{*.tsx,x/*.js}"), ["src/b.tsx", "src/x/c.js"]);
    }

    #[test]
    fn version_control_is_excluded_after_the_models_glob() {
        let (args, _) = Args::parse(&json!({"pattern": "*"})).unwrap();
        let script = args.script(10).unwrap();
        let model = script.find("--glob '*'").unwrap();
        let excluded = script.find("--glob '!.git'").unwrap();
        assert!(model < excluded, "{script}");
    }

    #[test]
    fn a_blank_pattern_is_refused() {
        assert!(Args::parse(&json!({"pattern": " "})).is_err());
        assert!(Args::parse(&json!({"pattern": "./"})).is_err());
        assert!(Args::parse(&json!({"pattern": "*.rs", "limit": 0})).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_relative_path_is_below_the_working_directory_whatever_cdpath_says() {
        let (work, elsewhere) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        for path in [work.path().join("src/here.rs"), elsewhere.path().join("src/there.rs")] {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "").unwrap();
        }
        let args = Args::parse(&json!({"pattern": "*.rs", "path": "src"})).unwrap().0;
        let output = std::process::Command::new("sh")
            .args(["-c", &args.script(10).unwrap()])
            .current_dir(work.path())
            .env("CDPATH", elsewhere.path())
            .output()
            .unwrap();
        assert_eq!(String::from_utf8(output.stdout).unwrap(), "here.rs\n");
    }
}
