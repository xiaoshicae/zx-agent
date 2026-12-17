//! 在记录工具输出之前从中脱敏已知密钥的钩子。它只匹配确切的值；不会发现未知的凭据，
//! 也不过滤输入（边界见 docs/SECURITY.md）。

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use async_trait::async_trait;
use serde_json::Value;
use zx_core::hooks::{Hook, HookContext, HookResult, HookStage};
use zx_core::tools::ToolOutput;

use crate::builtin::ai::ToolCall;
use crate::builtin::files::{Links, Unreadable, read_regular_blocking};
use crate::builtin::sync::lock;

/// 读取的密钥文件（例如 token）的最大大小：更大的就不是单个密钥了，
/// 而且在内置工具有上限的输出中也永远无法完整匹配。
pub const MAX_SECRET_FILE_BYTES: u64 = 64 * 1024;

/// 短于这么多字符的值仍会脱敏，但同样的文本无论出现在哪里，每一处都会被替换。GitLab 只掩盖至少 8
/// 个字符的值（<https://docs.gitlab.com/ci/variables/>）。
pub const MIN_SECRET_CHARS: usize = 8;

/// 密钥文件变化后仍保持脱敏的、从中读到的旧值，最旧的先丢弃；当前值总是脱敏。轮换的凭据（例如
/// ServiceAccount token）在过期前仍然有效，所以被它替换的值也必须继续隐藏；
/// 这个上限让长时间运行的进程不会一直增长。
const MAX_FILE_SECRETS: usize = 32;

/// 在持久化之前，从工具输出中脱敏配置的密钥的确切出现：包括内容，以及详情中的字符串与对象键。
/// 只差一个密钥的两个键会合并为一个，详情中的数字不脱敏。
///
/// 空密钥会被忽略。较长的匹配先处理，这样相互重叠的密钥不会留下可见的后缀。
pub struct RedactSecrets {
    secrets: Vec<String>,
    files: Vec<PathBuf>,
    /// 从 `files` 读到的值：最多 [`MAX_FILE_SECRETS`] 个旧值，最旧的在前，然后是当前值。
    file_secrets: Mutex<Vec<String>>,
}

impl RedactSecrets {
    /// 脱敏给定值的钩子；空值会被忽略。
    pub fn new(secrets: impl IntoIterator<Item = String>) -> Self {
        Self {
            secrets: secrets.into_iter().filter(|secret| !secret.is_empty()).collect(),
            files: Vec::new(),
            file_secrets: Mutex::new(Vec::new()),
        }
    }

    /// 另外脱敏 `files` 的内容，每个文件存放一个密钥，例如 Kubernetes ServiceAccount 的 token。
    ///
    /// 目录代表其中直接包含的、名字不以点开头的每个文件，所以可以给出整个 Kubernetes Secret 卷，
    /// 之后加进去的键也会被涵盖。每次脱敏都会在阻塞线程上重新读取它们，所以轮换后的值会被涵盖，
    /// 旧值仍然脱敏；首尾空白会被忽略。不是 UTF-8 的内容按内置工具打印它的方式匹配，
    /// 即有损解码后的样子。不存在或这个进程无权读取的文件会被跳过：
    /// 以同一用户运行的命令同样读不到它。其他任何失败，例如文件超过 [`MAX_SECRET_FILE_BYTES`]
    /// 或不是普通文件，都会让钩子失败，从而扣下工具输出；使用前用 [`check_secret_files`]
    /// 检查这些文件，以便在启动时报告这类问题。
    pub fn with_secret_files(mut self, files: impl IntoIterator<Item = PathBuf>) -> Self {
        self.files.extend(files);
        self
    }

    /// 密钥文件的当前值，以及 [`MAX_FILE_SECRETS`] 以内的旧值。
    async fn file_secrets(&self) -> Result<Vec<String>, String> {
        if self.files.is_empty() {
            return Ok(Vec::new());
        }
        // 列出目录与读取文件都会阻塞，钩子不能在 async 线程上这样做：那期间它的超时无法触发（见
        // `Hook`）。路径的副本归这个阻塞任务自己所有。
        let files = self.files.clone();
        let current = tokio::task::spawn_blocking(move || current_values(&files))
            .await
            .map_err(|error| format!("cannot read the secret files to redact tool output: {error}"))??;
        let mut seen = lock(&self.file_secrets);
        // 当前值放在最后，这样不再是当前值的那个就成为最新的旧值，而最旧的旧值最先丢弃。
        seen.retain(|value| !current.contains(value));
        let excess = seen.len().saturating_sub(MAX_FILE_SECRETS);
        seen.drain(..excess);
        for value in current {
            if !seen.contains(&value) {
                seen.push(value);
            }
        }
        // 复制一份，这样改写输出时不持有锁。
        Ok(seen.clone())
    }
}

/// 在 `paths` 注册的密钥文件现在存放的值，同步读取：少量、有界的本地读取，
/// 在脱敏需要时放在阻塞线程上进行。
fn current_values(paths: &[PathBuf]) -> Result<Vec<String>, String> {
    let mut current = Vec::new();
    for path in paths {
        for file in secret_files_at(path)? {
            match read_regular_blocking(&file, MAX_SECRET_FILE_BYTES, Links::Follow) {
                // 内置工具以同样的方式解码输出，所以不是 UTF-8 的值在它们的输出里正是这个样子。
                Ok(bytes) => current.push(String::from_utf8_lossy(&bytes).trim().to_string()),
                Err(unreadable) if is_missing_or_forbidden(&unreadable) => {}
                Err(unreadable) => {
                    return Err(format!(
                        "cannot read a secret file to redact tool output: {}",
                        unreadable.describe(&file, MAX_SECRET_FILE_BYTES)
                    ));
                }
            }
        }
    }
    current.retain(|value| !value.is_empty());
    Ok(current)
}

/// 一个注册路径要读取的文件：路径本身，或者对目录来说，其中直接包含的、名字不以点开头的条目。
/// 这样会跳过 Kubernetes 在 Secret 卷里保留的 `..data` 链接；子目录也会被跳过。
/// 不存在或这个进程无权列出的目录不产生任何文件，与读不了的文件一样。
///
/// `current_values`、`check_secret_files` 与 `short_secret_files` 都遍历并读取这些文件；
/// 它们对失败的处理不同，所以各自保留自己的循环。
fn secret_files_at(path: &Path) -> Result<Vec<PathBuf>, String> {
    if !path.is_dir() {
        // 一个文件，或者什么也没有：由读取它的结果决定，规则与文件相同。
        return Ok(vec![path.to_path_buf()]);
    }
    let entries = match std::fs::read_dir(path) {
        Ok(entries) => entries,
        Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::PermissionDenied) => {
            return Ok(Vec::new());
        }
        Err(error) => return Err(format!("cannot list secret files in {}: {error}", path.display())),
    };
    let mut files = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|error| format!("cannot list secret files in {}: {error}", path.display()))?;
        if entry.file_name().to_string_lossy().starts_with('.') {
            continue;
        }
        let file = entry.path();
        // is_dir 会跟随链接，因为 Secret 卷的条目是指向数据的链接。
        if !file.is_dir() {
            files.push(file);
        }
    }
    files.sort();
    Ok(files)
}

#[async_trait]
impl Hook for RedactSecrets {
    /// 在默认层级的所有钩子都改过输出之后运行，这样它们都不会把密钥带回来。
    fn stage(&self) -> HookStage {
        HookStage::Redaction
    }

    async fn after_tool(&self, _call: &ToolCall, mut output: ToolOutput, _ctx: &HookContext) -> HookResult<ToolOutput> {
        let file_secrets = self.file_secrets().await?;
        let mut secrets: Vec<&str> = self.secrets.iter().chain(&file_secrets).map(String::as_str).collect();
        secrets.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
        secrets.dedup();
        output.content = redact_text(&output.content, &secrets);
        if let Some(details) = &mut output.details {
            redact_json(details, &secrets);
        }
        Ok(output)
    }
}

/// 把 `secrets` 中的每一个（已按给定顺序从长到短排列）替换为一个标记。
fn redact_text(text: &str, secrets: &[&str]) -> String {
    let mut text = text.to_string();
    for secret in secrets {
        if text.contains(secret) {
            text = text.replace(secret, "[REDACTED]");
        }
    }
    text
}

fn redact_json(value: &mut Value, secrets: &[&str]) {
    match value {
        Value::String(text) => *text = redact_text(text, secrets),
        Value::Array(items) => items.iter_mut().for_each(|item| redact_json(item, secrets)),
        Value::Object(map) => {
            *map = std::mem::take(map)
                .into_iter()
                .map(|(key, mut item)| {
                    redact_json(&mut item, secrets);
                    (redact_text(&key, secrets), item)
                })
                .collect();
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

/// 使用前检查在 `paths` 注册的密钥文件（给法与 [`RedactSecrets::with_secret_files`] 相同）
/// 能否脱敏。
///
/// 每个都必须是不超过 [`MAX_SECRET_FILE_BYTES`] 的普通文件。
/// 更大的文件在内置工具的输出中永远无法完整匹配，而且通常存放结构化数据，应该改为注册其中的单个值。
/// 不是 UTF-8 的内容没有问题。不存在或这个进程无权读取的文件在这里不算错误：脱敏时会跳过它们。
/// 返回一条列出所有不能使用的文件的消息；之后才变得不能用的文件则会让脱敏失败。
pub fn check_secret_files(paths: &[PathBuf]) -> Result<(), String> {
    let mut problems = Vec::new();
    for path in paths {
        for file in secret_files_at(path)? {
            match read_regular_blocking(&file, MAX_SECRET_FILE_BYTES, Links::Follow) {
                Ok(_) => {}
                Err(unreadable) if is_missing_or_forbidden(&unreadable) => {}
                Err(unreadable) => problems.push(unreadable.describe(&file, MAX_SECRET_FILE_BYTES)),
            }
        }
    }
    if problems.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "cannot redact these secret files from tool output: {}; register files that each hold a single value of at most {MAX_SECRET_FILE_BYTES} bytes",
            problems.join("; ")
        ))
    }
}

/// 在 `paths`（给法与 [`RedactSecrets::with_secret_files`] 相同）中，值短于 [`MIN_SECRET_CHARS`]
/// 个字符的文件，用于在启动时提示。
///
/// 这样的值仍会脱敏，工具输出中同样文本的其他每一处也会。空白的值不脱敏任何东西，不列入；
/// 读不了的文件也不列入：它们由 [`check_secret_files`] 报告。
pub fn short_secret_files(paths: &[PathBuf]) -> Vec<PathBuf> {
    let mut short = Vec::new();
    for path in paths {
        // 无法列出的目录没有可报告的值；check_secret_files 会报告这个失败。
        let Ok(files) = secret_files_at(path) else {
            continue;
        };
        for file in files {
            // 读不了的文件也一样。
            let Ok(bytes) = read_regular_blocking(&file, MAX_SECRET_FILE_BYTES, Links::Follow) else {
                continue;
            };
            let chars = String::from_utf8_lossy(&bytes).trim().chars().count();
            if chars > 0 && chars < MIN_SECRET_CHARS {
                short.push(file);
            }
        }
    }
    short
}

/// 密钥文件是否不存在或这个进程无权读取。
fn is_missing_or_forbidden(unreadable: &Unreadable) -> bool {
    matches!(unreadable, Unreadable::Io(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::PermissionDenied))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_value_that_stops_being_current_outlasts_older_earlier_values() {
        let dir = tempfile::tempdir().unwrap();
        let (steady, rotating) = (dir.path().join("steady"), dir.path().join("rotating"));
        std::fs::write(&steady, "steady-0").unwrap();
        let hook = RedactSecrets::new(Vec::new()).with_secret_files([steady.clone(), rotating.clone()]);
        // 一个文件轮换的次数多于旧值保留的个数，另一个保持不变。
        for round in 0..=MAX_FILE_SECRETS {
            std::fs::write(&rotating, format!("rotating-{round}")).unwrap();
            hook.file_secrets().await.unwrap();
        }
        std::fs::write(&steady, "steady-1").unwrap();

        let secrets = hook.file_secrets().await.unwrap();

        let kept = |value: &str| secrets.iter().any(|secret| secret == value);
        assert!(kept("steady-0") && !kept("rotating-0"), "{secrets:?}");
        assert!(
            kept("steady-1") && kept(&format!("rotating-{MAX_FILE_SECRETS}")),
            "{secrets:?}"
        );
        assert_eq!(secrets.len(), MAX_FILE_SECRETS + 2, "{secrets:?}");
    }
}
