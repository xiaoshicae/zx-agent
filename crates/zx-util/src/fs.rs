//! Directories that only this user may read.

use std::path::Path;

/// Create `directory` and its missing parents so that on Unix only this user may read, list
/// or enter them, as for session files, which hold the conversation and tool output. A
/// directory that exists keeps its permissions.
pub fn create_private_dir(directory: &Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(directory)
}
