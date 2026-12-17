//! agent 的 skills：显式给出的目录，其元数据进入提示词；正文只由装配注册的工具（`read_skill`）
//! 读取。

use std::collections::HashSet;
use std::path::PathBuf;

use anyhow::{Context, Result, ensure};
use serde::Deserialize;

use super::MAX_CONFIG_FILE_BYTES;

/// 读取 skill 正文的工具的名字，agent 像启用内置工具一样启用它。
pub(crate) const READ_SKILL: &str = "read_skill";

/// agent 最多登记的 skill 数：每个 skill 的名字与描述都进入每个请求。
const MAX_SKILLS: usize = 64;
/// skill 名字的最大长度，单位字节。
const MAX_SKILL_NAME_BYTES: usize = 64;
/// skill 描述的最大长度，单位字节。
const MAX_DESCRIPTION_BYTES: usize = 1024;

/// agent 提供的元数据。`path` 在解析之前相对于 agent 文件。
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Skill {
    /// read_skill 接受的唯一名字，由小写字母、数字与连字符组成。
    pub(crate) name: String,
    /// 放进初始目录的简短选用指引。
    pub(crate) description: String,
    /// 正文文件；脚本与辅助文件都不会被自动执行。
    pub(crate) path: PathBuf,
}

/// 检查 `skills` 的登记，不读取正文：最多 [`MAX_SKILLS`] 个，名字唯一且由小写字母、
/// 数字与连字符组成，每个都有描述，且是 `MAX_CONFIG_FILE_BYTES` 以内的普通文件。
pub(crate) fn validate_skills(skills: &[Skill]) -> Result<()> {
    ensure!(
        skills.len() <= MAX_SKILLS,
        "at most {MAX_SKILLS} skills may be registered"
    );
    let mut names = HashSet::new();
    for skill in skills {
        ensure!(
            !skill.name.is_empty()
                && skill.name.len() <= MAX_SKILL_NAME_BYTES
                && skill
                    .name
                    .bytes()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-'),
            "invalid skill name {:?}; use 1-{MAX_SKILL_NAME_BYTES} lowercase letters, digits or hyphens",
            skill.name
        );
        ensure!(names.insert(&skill.name), "duplicate skill {:?}", skill.name);
        ensure!(
            !skill.description.trim().is_empty() && skill.description.len() <= MAX_DESCRIPTION_BYTES,
            "skill {:?} needs a description up to {MAX_DESCRIPTION_BYTES} bytes",
            skill.name
        );
        let meta =
            std::fs::metadata(&skill.path).with_context(|| format!("cannot inspect skill {}", skill.path.display()))?;
        ensure!(meta.is_file(), "skill {} is not a regular file", skill.path.display());
        ensure!(
            meta.len() <= MAX_CONFIG_FILE_BYTES,
            "skill {} exceeds {MAX_CONFIG_FILE_BYTES} bytes",
            skill.path.display()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn skill(path: PathBuf) -> Skill {
        Skill {
            name: "review".into(),
            description: "Review code".into(),
            path,
        }
    }

    #[test]
    fn invalid_metadata_and_duplicate_names_are_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("SKILL.md");
        std::fs::write(&path, "body").unwrap();
        assert!(validate_skills(&[skill(path.clone()), skill(path.clone())]).is_err());
        let mut invalid = skill(path.clone());
        invalid.name = "../escape".into();
        assert!(validate_skills(&[invalid]).is_err());
        let mut invalid = skill(path);
        invalid.description.clear();
        assert!(validate_skills(&[invalid]).is_err());
    }
}
