//! 会话准备时读取的项目说明：从最近的 Git 根目录到工作目录的 AGENTS.md 文件，以及其 agent
//! 指名的文件。

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};

use super::read_text;

/// 项目说明所有文件加起来最多占用的字节数：它们会进入每个请求的系统提示词。超出是错误；不做截断。
const MAX_CONTEXT_BYTES: usize = 256 * 1024;

/// 会话准备时读取哪些项目说明。显式给出的路径在加载后是绝对路径。
#[derive(Debug, Default)]
pub(crate) struct ProjectContext {
    /// 发现从根目录到 cwd 的 AGENTS.md 文件，以最近的 Git 根目录为界。
    pub(crate) discover: bool,
    /// 额外的说明文件，加载时相对于 agent 文件解析。
    pub(crate) files: Vec<PathBuf>,
}

impl ProjectContext {
    /// 在总字节预算之内，读取从根目录到 cwd 的项目指引与显式给出的文件。
    pub(crate) fn section(&self, cwd: &Path) -> Result<String> {
        let mut files = if self.discover { discover(cwd)? } else { Vec::new() };
        files.extend_from_slice(&self.files);
        let mut seen = HashSet::new();
        let mut section = String::new();
        for path in files {
            let path = path
                .canonicalize()
                .with_context(|| format!("cannot locate context {}", path.display()))?;
            if !seen.insert(path.clone()) {
                continue;
            }
            let text = read_text(&path)?;
            let header = format!("\n# Project instructions from {path:?}\n");
            ensure!(
                section
                    .len()
                    .saturating_add(header.len())
                    .saturating_add(text.len())
                    .saturating_add(1)
                    <= MAX_CONTEXT_BYTES,
                "project context exceeds {MAX_CONTEXT_BYTES} bytes"
            );
            section.push_str(&header);
            section.push_str(&text);
            section.push('\n');
        }
        Ok(section)
    }
}

/// 从最近的 Git 根目录到 `cwd` 的 AGENTS.md 文件，上级目录在前；没有 Git 根目录时只看 `cwd`。
/// 发现的文件可以是链接，但必须解析到该根目录之内：仓库内容不能让 agent 读取本机上的其他文件。
fn discover(cwd: &Path) -> Result<Vec<PathBuf>> {
    let mut ancestors = Vec::new();
    let mut root = None;
    for directory in cwd.ancestors() {
        ancestors.push(directory);
        match directory.join(".git").try_exists() {
            Ok(true) => {
                root = Some(directory);
                break;
            }
            Ok(false) => {}
            Err(error) => return Err(error).with_context(|| format!("cannot inspect {}", directory.display())),
        }
    }
    let root = match root {
        Some(root) => root,
        None => {
            ancestors.truncate(1);
            cwd
        }
    };
    // 比较解析后的路径：根目录本身可能经链接到达。
    let root = root
        .canonicalize()
        .with_context(|| format!("cannot resolve {}", root.display()))?;
    let mut files = Vec::new();
    for directory in ancestors.into_iter().rev() {
        let path = directory.join("AGENTS.md");
        if path
            .try_exists()
            .with_context(|| format!("cannot inspect {}", path.display()))?
        {
            let resolved = path
                .canonicalize()
                .with_context(|| format!("cannot locate context {}", path.display()))?;
            ensure!(
                resolved.starts_with(&root),
                "{} resolves to {}, outside the project root {}",
                path.display(),
                resolved.display(),
                root.display()
            );
            files.push(resolved);
        }
    }
    Ok(files)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> ProjectContext {
        ProjectContext {
            discover: true,
            files: Vec::new(),
        }
    }

    #[test]
    fn discovery_stays_within_the_nearest_git_root_and_orders_parents_first() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("project");
        let cwd = root.join("nested/leaf");
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::write(dir.path().join("AGENTS.md"), "private parent").unwrap();
        // worktree 的 .git 是文件，不是目录。
        std::fs::write(root.join(".git"), "gitdir: elsewhere").unwrap();
        std::fs::write(root.join("AGENTS.md"), "root marker").unwrap();
        std::fs::write(cwd.join("AGENTS.md"), "leaf marker").unwrap();
        let text = config().section(&cwd).unwrap();
        assert!(!text.contains("private parent"));
        assert!(text.find("root marker").unwrap() < text.find("leaf marker").unwrap());
    }

    #[test]
    fn outside_a_git_repo_only_the_cwd_is_discovered() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("nested");
        std::fs::create_dir(&cwd).unwrap();
        std::fs::write(dir.path().join("AGENTS.md"), "parent marker").unwrap();
        std::fs::write(cwd.join("AGENTS.md"), "cwd marker").unwrap();
        let text = config().section(&cwd).unwrap();
        assert!(!text.contains("parent marker"));
        assert!(text.contains("cwd marker"));
    }

    #[cfg(unix)]
    #[test]
    fn discovered_instructions_cannot_link_outside_the_git_root() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("project");
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::write(dir.path().join("secret.txt"), "OUTSIDE SECRET").unwrap();
        std::os::unix::fs::symlink("../secret.txt", root.join("AGENTS.md")).unwrap();
        let error = format!("{:#}", config().section(&root).unwrap_err());
        assert!(error.contains("outside the project root"), "{error}");
        assert!(!error.contains("OUTSIDE SECRET"), "{error}");
    }

    #[cfg(unix)]
    #[test]
    fn without_a_git_root_discovered_instructions_cannot_link_outside_the_cwd() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("work");
        std::fs::create_dir(&cwd).unwrap();
        std::fs::write(dir.path().join("secret.txt"), "OUTSIDE SECRET").unwrap();
        std::os::unix::fs::symlink(dir.path().join("secret.txt"), cwd.join("AGENTS.md")).unwrap();
        assert!(config().section(&cwd).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn discovered_instructions_may_link_inside_the_project() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("project");
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::create_dir(root.join("docs")).unwrap();
        std::fs::write(root.join("docs/agents.md"), "LINKED CONTEXT").unwrap();
        std::os::unix::fs::symlink("docs/agents.md", root.join("AGENTS.md")).unwrap();
        assert!(config().section(&root).unwrap().contains("LINKED CONTEXT"));
    }

    #[test]
    fn discovery_can_be_disabled_while_explicit_files_are_deduplicated() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("AGENTS.md"), "automatic").unwrap();
        let explicit = dir.path().join("extra.md");
        std::fs::write(&explicit, "explicit marker").unwrap();
        let config = ProjectContext {
            discover: false,
            files: vec![explicit.clone(), explicit],
        };
        let text = config.section(dir.path()).unwrap();
        assert!(!text.contains("automatic"));
        assert_eq!(text.matches("explicit marker").count(), 1);
    }

    #[test]
    fn combined_context_has_a_budget_including_its_generated_headers() {
        let dir = tempfile::tempdir().unwrap();
        let files: Vec<_> = (0..5)
            .map(|index| {
                let path = dir.path().join(format!("{index}.md"));
                std::fs::write(&path, "x".repeat(64 * 1024)).unwrap();
                path
            })
            .collect();
        let error = ProjectContext { discover: false, files }
            .section(dir.path())
            .unwrap_err();
        assert!(error.to_string().contains("context exceeds"));
    }

    #[test]
    fn a_missing_explicit_file_reports_its_path() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("missing.md");
        let error = ProjectContext {
            discover: false,
            files: vec![path],
        }
        .section(dir.path())
        .unwrap_err();
        assert!(error.to_string().contains("missing.md"));
    }

    #[test]
    fn the_exact_total_budget_is_accepted_but_its_final_separator_cannot_exceed_it() {
        let dir = tempfile::tempdir().unwrap();
        let mut files = Vec::new();
        for index in 0..4 {
            let path = dir.path().join(format!("{index}.md"));
            std::fs::write(
                &path,
                if index < 3 {
                    "x".repeat(64 * 1024)
                } else {
                    String::new()
                },
            )
            .unwrap();
            files.push(path);
        }
        let last = files.last().unwrap().clone();
        let config = ProjectContext { discover: false, files };
        let remaining = MAX_CONTEXT_BYTES - config.section(dir.path()).unwrap().len();
        std::fs::write(&last, "x".repeat(remaining)).unwrap();
        assert_eq!(config.section(dir.path()).unwrap().len(), MAX_CONTEXT_BYTES);
        std::fs::write(&last, "x".repeat(remaining + 1)).unwrap();
        assert!(
            config.section(dir.path()).is_err(),
            "the final separator exceeded the context budget"
        );
    }
}
