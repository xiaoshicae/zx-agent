//! 只有本用户能读的目录。

use std::path::Path;

/// 创建 `directory` 及缺少的上级目录，在 Unix 上只有本用户能读取、列出或进入，
/// 例如存放会话文件的目录：会话文件里有对话与工具输出。已存在的目录保持原有权限。
pub fn create_private_dir(directory: &Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(directory)
}
