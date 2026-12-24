//! `grep` 工具：用 ripgrep 或系统的 grep 找出匹配模式的文件内容。

use std::sync::Arc;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use zx_core::tools::{Effects, ExecutionMode, Tool, ToolContext, ToolOutput};

use super::{
    MAX_LINE_BYTES, VCS_DIRECTORIES, WITHOUT_DOT_SLASH, Wording, alternatives, choose_engine, finish, first_lines,
    glob_of, limit_or, quote, ripgrep_excludes, search, search_path,
};
use crate::builtin::ai::ToolDef;
use crate::builtin::executor::{Executor, LocalExecutor};
use crate::builtin::tools::parse_args;
use crate::builtin::tools::truncate::{MAX_BYTES, MAX_LINES};

/// 默认显示的匹配数（pi: grep 的 `DEFAULT_LIMIT`）。
const DEFAULT_LIMIT: usize = 100;
/// 每侧最多的上下文行数。
const MAX_CONTEXT: usize = 10;

/// 在文件内容中搜索模式。
pub struct GrepTool {
    /// 搜索在哪里运行，因而它不能看到什么：在本机上是 [`LocalExecutor::hidden_env`] 中的变量。
    /// 默认为本机，不隐藏任何东西。
    pub executor: Arc<dyn Executor>,
}

impl Default for GrepTool {
    fn default() -> Self {
        Self {
            executor: Arc::new(LocalExecutor::default()),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Args {
    pattern: String,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    glob: Option<String>,
    #[serde(default)]
    ignore_case: bool,
    #[serde(default)]
    literal: bool,
    #[serde(default)]
    context: usize,
    #[serde(default)]
    limit: Option<usize>,
}

impl Args {
    /// 检查过的调用参数，以及调用最多显示的匹配数。
    fn parse(args: &Value) -> Result<(Self, usize), String> {
        let args: Self = parse_args(args)?;
        if args.pattern.is_empty() {
            return Err("pattern is empty".into());
        }
        if args.context > MAX_CONTEXT {
            return Err(format!("context must be at most {MAX_CONTEXT}"));
        }
        let limit = limit_or(args.limit, DEFAULT_LIMIT)?;
        Ok((args, limit))
    }

    /// 模型给出的 glob（如果有），转成两个程序都接受的形式。匹配一切的等于没有给：ripgrep 的
    /// `--glob` 优先于 `.gitignore`，会带着搜索进入它列出的目录。
    fn glob(&self) -> Option<&str> {
        let everything = |glob: &str| matches!(glob, "" | "*" | "**" | "**/*");
        self.glob.as_deref().map(glob_of).filter(|glob| !everything(glob))
    }

    /// shell 脚本：装有 ripgrep 时用它，否则用系统的 grep；路径不带 `./`，每行截短，最多 `lines`
    /// 行。
    fn script(&self, lines: usize) -> Result<String, String> {
        let path = quote(search_path(self.path.as_deref()));
        let pattern = quote(&self.pattern);
        let mut rg =
            vec!["rg --no-config --line-number --with-filename --no-heading --color=never --hidden".to_string()];
        let mut grep = vec!["grep -rnHI".to_string()];
        if self.ignore_case {
            rg.push("--ignore-case".into());
            grep.push("-i".into());
        }
        if self.literal {
            rg.push("--fixed-strings".into());
            grep.push("-F".into());
        } else {
            grep.push("-E".into());
        }
        if let Some(glob) = self.glob() {
            rg.push(format!("--glob {}", quote(glob)));
            for glob in alternatives(glob)? {
                // grep 的 --include 只与文件名匹配。
                let name = glob.rsplit('/').next().unwrap_or(&glob);
                grep.push(format!("--include={}", quote(name)));
            }
        }
        if self.context > 0 {
            rg.push(format!("--context {}", self.context));
            grep.push(format!("-C {}", self.context));
        }
        for directory in VCS_DIRECTORIES {
            grep.push(format!("--exclude-dir={directory}"));
        }
        rg.push(ripgrep_excludes());
        rg.push(format!("-- {pattern} {path}"));
        grep.push(format!("-e {pattern} -- {path}"));
        Ok(format!(
            "{} | {WITHOUT_DOT_SLASH} | {}",
            choose_engine(&rg.join(" "), "grep", &grep.join(" ")),
            first_lines(lines)
        ))
    }
}

#[async_trait]
impl Tool for GrepTool {
    fn name(&self) -> &str {
        crate::builtin::tools::GREP
    }

    fn definition(&self) -> ToolDef {
        ToolDef {
            name: crate::builtin::tools::GREP.to_string(),
            description: format!(
                "Search file contents for a pattern; returns matching lines as path:line:text. Searches the working \
                 directory unless path names a directory or file. The pattern is a regular expression unless literal \
                 is true; respects .gitignore when ripgrep is installed. Shows at most {DEFAULT_LIMIT} matches by default \
                 and {MAX_LINES} lines or {}KB; lines over {MAX_LINE_BYTES} bytes are cut. Read-only.",
                MAX_BYTES / 1024
            ),
            parameters: json!({
                "type": "object",
                "properties": {
                    "pattern": { "type": "string", "description": "Regular expression, or text when literal is true" },
                    "path": { "type": "string", "description": "Directory or file to search (default: working directory)" },
                    "glob": { "type": "string", "description": "Only files matching this glob, such as '*.rs' or 'src/**/*.ts'" },
                    "ignoreCase": { "type": "boolean", "description": "Match regardless of case (default: false)" },
                    "literal": { "type": "boolean", "description": "Treat the pattern as plain text (default: false)" },
                    "context": { "type": "integer", "minimum": 0, "maximum": MAX_CONTEXT, "description": "Lines to show before and after each match (default: 0)" },
                    "limit": { "type": "integer", "minimum": 1, "description": format!("Most matches to show (default: {DEFAULT_LIMIT})") }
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
        // 没有上下文时每一行都是匹配；有上下文时，匹配带着它的上下文，组与组之间有分隔符。
        let lines = if args.context == 0 {
            limit
        } else {
            limit.saturating_mul(2 * args.context + 2).min(MAX_LINES)
        };
        let searched = search(self.executor.as_ref(), &args.script(lines)?, ctx).await?;
        finish(
            &searched,
            lines,
            Wording {
                empty: "No matches found.",
                more: "more matches exist",
                advice: "narrow the pattern, path or glob, or raise limit",
                long_lines: "long lines were truncated",
                // grep 的 --include 只接受文件名。
                also_not_applied: args
                    .glob()
                    .is_some_and(|glob| glob.contains('/'))
                    .then_some("the directories of the glob"),
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_control_is_excluded_after_the_models_glob() {
        let (args, _) = Args::parse(&json!({"pattern": "x", "glob": "*.rs"})).unwrap();
        let script = args.script(10).unwrap();
        let model = script.find("--glob '*.rs'").unwrap();
        let excluded = script.find("--glob '!.git'").unwrap();
        assert!(model < excluded, "{script}");
    }

    #[test]
    fn a_glob_that_starts_at_the_search_directory_reaches_ripgrep_without_the_dot() {
        let (args, _) = Args::parse(&json!({"pattern": "x", "glob": "./src/*.rs"})).unwrap();
        let script = args.script(10).unwrap();
        assert!(script.contains("--glob 'src/*.rs'"), "{script}");
    }

    #[test]
    fn limits_and_context_are_checked() {
        assert!(Args::parse(&json!({"pattern": "x", "limit": 0})).is_err());
        assert!(Args::parse(&json!({"pattern": "x", "context": MAX_CONTEXT + 1})).is_err());
        assert!(Args::parse(&json!({"pattern": ""})).is_err());
        assert!(Args::parse(&json!({"pattern": "x", "ignoreCase": true, "context": 2})).is_ok());
    }
}
