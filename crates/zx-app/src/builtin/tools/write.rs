//! `write_file` 工具：创建或替换整个文件（pi: coding-agent/src/core/tools/write.ts）。

use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use zx_ai::ToolDef;
use zx_core::tools::{ExecutionMode, Tool, ToolContext, ToolOutput};

use super::edit_text::split_bom;
use super::mutation::{CHANGE_CANCELLED, FileMutationQueue, write_locked};
use super::patch::add_patch;
use super::{DEFAULT_MAX_FILE_BYTES, looks_binary, parse_args, path_text, unless_cancelled};
use crate::builtin::executor::{Executor, LocalExecutor};

/// 创建或覆盖文件，并创建缺少的上级目录。替换文本文件时，结果详情中存放改动的补丁，与
/// [`EDIT_FILE`](super::EDIT_FILE) 的一样。
pub struct WriteFileTool {
    /// 写入文件的地方。默认为本机。
    pub executor: Arc<dyn Executor>,
    /// 与 `edit_file` 共用，让对同一文件的改动一次只进行一个。
    pub queue: Arc<FileMutationQueue>,
}

impl Default for WriteFileTool {
    fn default() -> Self {
        Self {
            executor: Arc::new(LocalExecutor::default()),
            queue: Arc::default(),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Args {
    path: String,
    content: String,
}

impl Args {
    /// 检查过的调用参数。
    fn parse(args: &Value) -> Result<Self, String> {
        let args: Self = parse_args(args)?;
        path_text(&args.path)?;
        Ok(args)
    }
}

#[async_trait]
impl Tool for WriteFileTool {
    fn name(&self) -> &str {
        super::WRITE_FILE
    }

    fn definition(&self) -> ToolDef {
        ToolDef {
            name: super::WRITE_FILE.to_string(),
            description:
                "Write content to a file. Creates the file if it does not exist and overwrites it if it does; \
                          creates missing parent directories. Use it for new files or complete rewrites, and edit_file \
                          for changes to part of a file. Relative paths resolve against the working directory."
                    .to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "File path" },
                    "content": { "type": "string", "description": "The whole new content of the file" }
                },
                "required": ["path", "content"],
                "additionalProperties": false
            }),
        }
    }

    fn execution_mode(&self) -> ExecutionMode {
        self.executor.execution_mode()
    }

    fn validate_arguments(&self, args: &Value) -> Result<(), String> {
        Args::parse(args).map(|_| ())
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput, String> {
        let args = Args::parse(&args)?;
        let shown = path_text(&args.path)?;
        let path = ctx.cwd.join(shown);
        let turn = unless_cancelled(ctx, self.queue.turn(&path))
            .await
            .ok_or(CHANGE_CANCELLED)?;
        let replaced = unless_cancelled(ctx, self.replaced_text(&path))
            .await
            .ok_or(CHANGE_CANCELLED)?;
        let bytes = args.content.len();
        let mut details = Map::new();
        details.insert("path".into(), json!(path.display().to_string()));
        details.insert("bytes".into(), json!(bytes));
        if let Some(old) = &replaced {
            add_patch(&mut details, shown, split_bom(old).1, split_bom(&args.content).1);
        }
        write_locked(ctx, self.executor.clone(), path, args.content.into_bytes(), turn).await?;
        Ok(ToolOutput::ok(format!("Wrote {bytes} bytes to {shown}.")).with_details(Value::Object(details)))
    }
}

impl WriteFileTool {
    /// 写入要替换的 `path` 处文件的文本，用于生成改动的补丁；没有可显示的内容时为 `None`：
    /// 文件是新的，或者是二进制、不是 UTF-8、超过 [`DEFAULT_MAX_FILE_BYTES`]，或者读不了。
    /// 这些情况都不会阻止写入。
    async fn replaced_text(&self, path: &Path) -> Option<String> {
        // 失败只意味着没有补丁可显示；写入照常进行。
        let bytes = self.executor.read_file(path, DEFAULT_MAX_FILE_BYTES).await.ok()?;
        if looks_binary(&bytes) {
            return None;
        }
        String::from_utf8(bytes).ok()
    }
}
