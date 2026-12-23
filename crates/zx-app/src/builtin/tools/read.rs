//! `read_file` 工具：分页读取文本文件，或整体读取图片。

use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use zx_core::tools::{Effects, ExecutionMode, Tool, ToolContext, ToolOutput};

use super::truncate::{MAX_BYTES, MAX_LINES, head_within};
use super::{DEFAULT_MAX_FILE_BYTES, READ_CANCELLED, looks_binary, parse_args, path_text, resolve, unless_cancelled};
use crate::builtin::ai::ToolDef;
use crate::builtin::executor::{Executor, LocalExecutor};
use crate::builtin::images;

/// 按大小有限的页读取文本文件；图片整体读取，并按模型 API 的限制调整。
pub struct ReadFileTool {
    /// 更大的文件会被拒绝；模型应该用 `bash` 配合 head、tail 或 grep。默认为
    /// [`DEFAULT_MAX_FILE_BYTES`](super::DEFAULT_MAX_FILE_BYTES)。
    pub max_file_bytes: u64,
    /// 读取文件的地方。默认为本机。
    pub executor: Arc<dyn Executor>,
}

impl Default for ReadFileTool {
    fn default() -> Self {
        Self {
            max_file_bytes: DEFAULT_MAX_FILE_BYTES,
            executor: Arc::new(LocalExecutor::default()),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Args {
    path: String,
    /// 起始行，从 1 开始。
    #[serde(default)]
    offset: Option<usize>,
    #[serde(default)]
    limit: Option<usize>,
}

impl Args {
    /// 检查过的调用参数。
    fn parse(args: &Value) -> Result<Self, String> {
        let args: Self = parse_args(args)?;
        path_text(&args.path)?;
        if args.offset == Some(0) {
            return Err("offset must be at least 1: lines are numbered from 1".into());
        }
        if args.limit == Some(0) {
            return Err("limit must be at least 1; omit it to read as many lines as one call shows".into());
        }
        Ok(args)
    }
}

#[async_trait]
impl Tool for ReadFileTool {
    fn name(&self) -> &str {
        super::READ_FILE
    }

    fn definition(&self) -> ToolDef {
        ToolDef {
            name: super::READ_FILE.to_string(),
            description: format!(
                "Read a regular text file up to {} bytes, or an image (PNG, JPEG, GIF or WebP), which is returned as an image. \
                 Returns at most {MAX_LINES} lines or {}KB of text per call; use offset (1-based line number) and limit to \
                 page through larger files. Relative paths resolve against the working directory. Read-only.",
                self.max_file_bytes,
                MAX_BYTES / 1024
            ),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "File path" },
                    "offset": { "type": "integer", "minimum": 1, "description": "First line to read (1-based)" },
                    "limit": { "type": "integer", "minimum": 1, "description": "Maximum number of lines" }
                },
                "required": ["path"],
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
        let args = Args::parse(&args)?;
        let path = resolve(&ctx.cwd, &args.path)?;
        let read = unless_cancelled(ctx, self.executor.read_file(&path, self.max_file_bytes)).await;
        let bytes = read.ok_or(READ_CANCELLED)??;
        if images::is_image(&bytes) {
            return read_image(&path, bytes, ctx).await;
        }
        if looks_binary(&bytes) {
            return Err(format!(
                "{} looks like a binary file; use bash with `file`, `xxd` or `strings` to inspect it",
                path.display()
            ));
        }

        let text = String::from_utf8_lossy(&bytes);
        let lines: Vec<&str> = text.split_inclusive('\n').collect();
        let total = lines.len();
        if total == 0 {
            return Ok(ToolOutput::ok("(empty file)"));
        }
        let start = args.offset.unwrap_or(1);
        if start > total {
            return Err(format!("offset {start} is beyond the end of the file ({total} lines)"));
        }
        let end = args
            .limit
            .map_or(total, |limit| (start - 1).saturating_add(limit).min(total));
        let selected = lines[start - 1..end].concat();
        let shown = head_within(&selected, MAX_LINES, MAX_BYTES);
        let shown_lines = shown.lines().count();
        let shown_end = start - 1 + shown_lines;
        // 超过字节上限的第一行会被截成前缀，但仍算作已保留。翻页按行进行，
        // 所以说明里必须指出这一行不完整。
        let first_line = lines[start - 1].strip_suffix('\n').unwrap_or(lines[start - 1]);
        let cut_line = shown_lines == 1 && shown.len() < first_line.len();
        let next = if shown_end < total {
            format!("; use offset={} to continue", shown_end + 1)
        } else {
            String::new()
        };
        let note = if cut_line {
            Some(format!(
                "[line {start} of {total} was truncated to {} of its {} bytes; read_file cannot page within a \
                 line, so read the rest with another tool, such as bash{next}]",
                shown.len(),
                first_line.len()
            ))
        } else if shown_end < total {
            Some(format!("[showing lines {start}-{shown_end} of {total}{next}]"))
        } else {
            None
        };

        let mut content = shown.to_string();
        if let Some(note) = note {
            if !content.ends_with('\n') {
                content.push('\n');
            }
            content.push_str(&note);
        }
        Ok(ToolOutput::ok(content))
    }
}

/// 从 `path` 读到的图片文件 `bytes`，按模型 API 的限制调整，附一行写明其类型与缩放方式（pi:
/// `Read image file [<type>]`）。
async fn read_image(path: &Path, bytes: Vec<u8>, ctx: &ToolContext) -> Result<ToolOutput, String> {
    let fitted = unless_cancelled(ctx, images::fit(bytes))
        .await
        .ok_or(READ_CANCELLED)?
        .map_err(|reason| {
            format!(
                "{} is an image that cannot be shown: {reason}; use bash to convert it or to make it smaller",
                path.display()
            )
        })?;
    let mut text = format!("Read image file [{}]", fitted.image.mime_type);
    if let Some(note) = fitted.scaling_note() {
        text.push('\n');
        text.push_str(&note);
    }
    Ok(ToolOutput::ok(text).with_images(vec![fitted.image]))
}

#[cfg(test)]
mod tests;
